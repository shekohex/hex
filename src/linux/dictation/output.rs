//! What happens to a finished Linux dictation's transcript: processing,
//! live typing or clipboard insertion, Paste last dictation, and History,
//! driven by the shared output policy in `crate::dictation::modes::output`.

use std::sync::{Arc, RwLock};
use std::time::Instant;

use color_eyre::Result;
use color_eyre::eyre::eyre;

use crate::dictation::modes::output::{
    DeliveryInput, DeliveryOutcome, EMPTY_PROCESSED_ERROR, InsertPlan, InsertResult, OutputAdapter,
    OutputTarget, deliver, resolve_paste_last,
};
use crate::dictation::paste_last::LastDictation;
use crate::linux::clipboard::Selection;
use crate::linux::paste::LinuxPaster;

/// What happens to a transcript before and after it is pasted: the modes
/// that process it and the history that keeps it. The host shares it
/// with the listener so saved settings apply without a restart.
#[derive(Clone)]
pub(crate) struct DictationOutput {
    pub(crate) last: Arc<crate::linux_last_dictation::LastDictation>,
    pub(crate) history: Option<crate::history::History>,
    pub(crate) modes: Arc<RwLock<crate::dictation::modes::ModeRuntime>>,
    pub(crate) transformations: Arc<crate::personal_commands::TransformationClient>,
}

/// How a finished dictation is inserted (copy-only or paste + optional Return).
pub(super) type Insert<'a> = &'a mut dyn FnMut(&str, InsertPlan) -> Result<InsertResult>;

/// Paste last dictation: reinsert the remembered text, standing alone when it
/// carries the signature line so the next dictation never joins it.
pub(super) fn paste_last(
    paster: &mut Result<LinuxPaster>,
    last: Option<&LastDictation>,
) -> Result<()> {
    let last = resolve_paste_last(last, None).map_err(|error| eyre!(error))?;
    paster
        .as_mut()
        .map_err(|error| eyre!("{error:#}"))?
        .paste_dictation(last.text(), false, last.standalone())
}

struct LinuxOutputAdapter<'a, 'b> {
    typing: Option<crate::linux::live_typing::Session>,
    insert: Option<Insert<'a>>,
    last_dictation: &'b mut Option<LastDictation>,
    /// The session's clipboard, read for Labs › Clipboard phrase; `None`
    /// when the paster couldn't start.
    clipboard: Option<Selection>,
}

impl OutputAdapter for LinuxOutputAdapter<'_, '_> {
    fn clipboard_text(&mut self) -> Option<String> {
        match self.clipboard?.current().text() {
            Ok(text) => text,
            Err(error) => {
                tracing::info!(
                    error = format!("{error:#}"),
                    "Clipboard phrase could not read the clipboard"
                );
                None
            }
        }
    }

    fn cancel_pending(&mut self) {
        if let Some(session) = self.typing.take() {
            session.cancel();
        }
    }

    fn insert(&mut self, text: &str, plan: InsertPlan) -> Result<InsertResult, String> {
        match plan {
            InsertPlan::CopyOnly => {
                self.cancel_pending();
                let Some(insert) = self.insert.as_mut() else {
                    return Ok(InsertResult {
                        sent: false,
                        copied: true,
                    });
                };
                insert(text, plan).map_err(|error| format!("{error:#}"))
            }
            InsertPlan::Paste { .. } => {
                // Live typing inserts the final text through the input method;
                // a failed or absent session falls back to the clipboard paste.
                if let Some(session) = self.typing.take()
                    && session.finish(text)
                {
                    return Ok(InsertResult::default());
                }
                let Some(insert) = self.insert.as_mut() else {
                    return Ok(InsertResult::default());
                };
                insert(text, plan).map_err(|error| format!("{error:#}"))
            }
        }
    }

    fn remember_last(&mut self, last: LastDictation, _recorded_in_history: bool) {
        *self.last_dictation = Some(last);
    }
}

impl DictationOutput {
    pub(crate) fn from_settings(
        settings: &crate::app_settings::AppSettings,
        history: Option<crate::history::History>,
    ) -> Self {
        Self {
            last: Default::default(),
            history,
            modes: Arc::new(RwLock::new(
                crate::dictation::modes::ModeRuntime::from_settings(settings),
            )),
            transformations: Arc::new(crate::personal_commands::TransformationClient::default()),
        }
    }

    /// Reuses the mode runtime and transformation client the local API's
    /// `process=global` reads, so both see the same settings and personal
    /// commands host.
    pub(crate) fn sharing(mut self, processing: crate::dictation::modes::ProcessingState) -> Self {
        self.modes = processing.modes;
        self.transformations = processing.transformations;
        self
    }

    /// Processes (unless raw) and delivers one transcript according to
    /// `target`, updating Paste last dictation and History through the shared
    /// policy. A failed paste still becomes Paste last dictation's.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn deliver(
        &self,
        raw_text: String,
        target: OutputTarget,
        language: &str,
        insert: Option<Insert<'_>>,
        clipboard: Option<Selection>,
        last_dictation: &mut Option<LastDictation>,
        audio_ms: u64,
        inference_ms: u64,
        started: Instant,
        recording: Option<crate::history::Recording>,
        typing: Option<crate::linux::live_typing::Session>,
        context: crate::dictation::context::ContextSnapshot,
        by_shortcut: bool,
        pipeline: &crate::linux_pipeline::PipelineSettings,
        provider_context: &crate::linux::provider_context::CaptureContext,
        cancelled: &std::sync::atomic::AtomicBool,
        timings: &mut crate::desktop::events::DictationTimings,
        retry: bool,
    ) -> Result<String> {
        let cleanup_started = Instant::now();
        let processed = if target.processes() {
            let modes = self
                .modes
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            let source = crate::dictation::processor::Source::Dictation;
            if *pipeline == Default::default() {
                modes.process_cancellable(
                    &raw_text,
                    language,
                    &context,
                    &self.transformations,
                    cancelled,
                    source,
                )
            } else {
                let (text, observation) = pipeline.process(&raw_text, provider_context, cancelled);
                let mut processed = crate::dictation::processor::Processed {
                    text,
                    observation,
                    nothing: false,
                    transformations: modes.provider_transformations(&context),
                };
                processed.apply_transformations(&self.transformations, &context, cancelled, source);
                processed
            }
        } else {
            crate::dictation::processor::Processed::unchanged(raw_text.trim())
        };
        timings.cleanup_ms = Some(cleanup_started.elapsed().as_millis() as u64);
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(eyre!("Dictation cancelled"));
        }
        if retry {
            return Ok(processed.text);
        }
        let paste_started = Instant::now();
        let input = DeliveryInput {
            target,
            raw_text,
            text: processed.text,
            nothing: processed.nothing,
            application: context.application,
            bundle_name: None,
            processing: processed.observation,
            audio_ms,
            inference_ms,
            total_started: started,
            recording,
            allow_yolo: by_shortcut,
        };
        let mut adapter = LinuxOutputAdapter {
            typing,
            insert,
            last_dictation,
            clipboard,
        };
        let outcome = deliver(input, self.history.as_ref(), &mut adapter);
        timings.paste_ms = Some(paste_started.elapsed().as_millis() as u64);
        match outcome.map_err(|error| eyre!(error))? {
            DeliveryOutcome::VoicePromptNothing => Ok(String::new()),
            DeliveryOutcome::EmptyOutput => Err(eyre!(EMPTY_PROCESSED_ERROR)),
            DeliveryOutcome::Delivered { text, .. } => Ok(text),
        }
    }
}
