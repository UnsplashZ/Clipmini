//! One clipboard replay task.

use std::sync::atomic::Ordering;

use clipmini::{Capture, Representation, UTI_UTF8_PLAIN_TEXT};

pub use crate::config::PasteOutcome;
use crate::config::{FrontmostApp, TargetSnapshot};
use crate::platform::clipboard::ReplayOrigin;
use crate::platform::formats::{RichTextExtract, capture_text_result};
use crate::platform::{clipboard, process};
use crate::runtime::Runtime;

#[derive(Clone, Copy)]
pub struct Task {
    pub serial: u64,
    pub(crate) epoch: u64,
    pub expected: u32,
}

impl Task {
    pub fn new(runtime: &Runtime) -> Option<Self> {
        Self::for_sources(runtime, &[])
    }

    pub fn for_sources(runtime: &Runtime, source_ids: &[i64]) -> Option<Self> {
        let expected = clipboard::sequence()?;
        let epoch = runtime.paste_epoch.load(Ordering::SeqCst);
        let owner = (!runtime
            .settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .excluded_apps
            .is_empty())
        .then(|| clipboard::notification_owner().0);
        let serial = runtime.begin_paste(source_ids, owner);
        Some(Self {
            serial,
            epoch,
            expected,
        })
    }

    pub fn current(&self, runtime: &Runtime) -> bool {
        self.serial == runtime.paste_serial.load(Ordering::SeqCst)
            && runtime.task_current(self.serial)
            && self.epoch == runtime.paste_epoch.load(Ordering::SeqCst)
            && !runtime.locked.load(Ordering::SeqCst)
            && runtime.session_active.load(Ordering::SeqCst)
            && !runtime.stopped.load(Ordering::SeqCst)
    }

    fn validate(&self, runtime: &Runtime) -> Result<(), PasteOutcome> {
        if !self.current(runtime) {
            return Err(PasteOutcome::CancelStale);
        }
        if !clipboard::sequence_matches(self.expected) {
            return Err(PasteOutcome::CancelClipboardChanged);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplayReport {
    pub outcome: PasteOutcome,
    pub written_sequence: Option<u32>,
}

impl ReplayReport {
    fn run(operation: impl FnOnce(&mut Option<u32>) -> Result<PasteOutcome, PasteOutcome>) -> Self {
        let mut written_sequence = None;
        let outcome = operation(&mut written_sequence).unwrap_or_else(|e| e);
        Self {
            outcome,
            written_sequence,
        }
    }
}

pub fn run_report(
    runtime: &Runtime,
    id: i64,
    text_only: bool,
    copy_only: bool,
    target: Option<&TargetSnapshot>,
    task: Task,
) -> ReplayReport {
    ReplayReport::run(|receipt| {
        runtime.bind_task_source(task.serial, id);
        task.validate(runtime)?;
        let history = runtime.history().ok_or(PasteOutcome::Failed)?;
        let capture = history
            .load(id)
            .map_err(|_| PasteOutcome::Failed)?
            .ok_or(PasteOutcome::CancelStale)?;
        let (representations, origin) = select(capture, text_only)?;
        replay(
            runtime,
            &representations,
            origin,
            copy_only,
            target,
            task,
            receipt,
        )
    })
}

pub fn paste_current_plain_text_report(
    runtime: &Runtime,
    target: &TargetSnapshot,
    mut task: Task,
) -> ReplayReport {
    ReplayReport::run(|receipt| {
        task.validate(runtime)?;
        if !process::is_alive(target) {
            return Err(PasteOutcome::CancelTargetExited);
        }
        if !process::is_foreground(target) {
            return Err(PasteOutcome::CancelTargetChanged);
        }
        let settings = runtime.settings();
        if !settings.excluded_apps.is_empty()
            && (target.exe.is_none()
                || clipboard::excluded_source(&settings, &FrontmostApp::from(target)))
        {
            return Err(PasteOutcome::TargetExcluded);
        }
        let (text, sequence) = clipboard::read_current_plain_text(
            &settings,
            task.expected,
            runtime.paste_owner(task.serial),
        )?;
        task.expected = sequence;
        replay(
            runtime,
            &[text],
            ReplayOrigin::NativeClipboardUtf16,
            false,
            Some(target),
            task,
            receipt,
        )
    })
}

fn replay(
    runtime: &Runtime,
    representations: &[Representation],
    origin: ReplayOrigin,
    copy_only: bool,
    target: Option<&TargetSnapshot>,
    mut task: Task,
    receipt: &mut Option<u32>,
) -> Result<PasteOutcome, PasteOutcome> {
    task.validate(runtime)?;
    if representations.is_empty() {
        return Err(PasteOutcome::Failed);
    }
    // A sequence remains bound to its target even for manual-copy steps.
    if let Some(target) = target {
        task.validate(runtime)?;
        if !process::is_alive(target) {
            return Err(PasteOutcome::CancelTargetExited);
        }
        if !process::is_foreground(target) {
            return Err(PasteOutcome::CancelTargetChanged);
        }
    } else if !copy_only {
        return Err(PasteOutcome::CancelTargetExited);
    }
    let written = clipboard::write(runtime, representations, origin, || {
        task.validate(runtime)?;
        if target.is_some_and(|target| !process::is_foreground(target)) {
            return Err(PasteOutcome::CancelTargetChanged);
        }
        Ok(())
    })?;
    *receipt = Some(written);
    let Some(target) = target.filter(|_| !copy_only) else {
        return Ok(PasteOutcome::Copied);
    };
    if process::target_elevated(target) == Some(true) && !process::own_elevated() {
        return Ok(PasteOutcome::CopiedElevation);
    }
    task.expected = written;
    let released = process::wait_modifiers_released();
    task.validate(runtime)?;
    if !process::is_foreground(target) {
        return Err(PasteOutcome::CancelTargetChanged);
    }
    if !released {
        return Ok(PasteOutcome::Copied);
    }
    // Wait for the target UI queue to process WM_ACTIVATE / WM_SETFOCUS and
    // restore its focused input control (if lost) before injecting Ctrl+V.
    let ready = process::wait_target_ready_for_paste(target);
    task.validate(runtime)?;
    if !process::is_foreground(target) {
        return Err(PasteOutcome::CancelTargetChanged);
    }
    let outcome = if ready && process::send_paste() {
        PasteOutcome::Pasted
    } else {
        PasteOutcome::Copied
    };
    Ok(outcome)
}

fn synthesized(text: &str) -> Result<Representation, PasteOutcome> {
    if text.contains('\0') {
        return Err(PasteOutcome::UnsupportedNullText);
    }
    Ok(Representation {
        uti: UTI_UTF8_PLAIN_TEXT.to_string(),
        data: text.as_bytes().to_vec(),
    })
}

pub fn write_text_report(
    runtime: &Runtime,
    text: &str,
    target: Option<&TargetSnapshot>,
    task: Task,
) -> ReplayReport {
    ReplayReport::run(|receipt| {
        let representation = synthesized(text)?;
        replay(
            runtime,
            &[representation],
            ReplayOrigin::Synthesized,
            target.is_none(),
            target,
            task,
            receipt,
        )
    })
}

pub fn paste_image(
    runtime: &Runtime,
    image: Representation,
    target: Option<&TargetSnapshot>,
    task: Task,
) -> ReplayReport {
    ReplayReport::run(|receipt| {
        replay(
            runtime,
            &[image],
            ReplayOrigin::History,
            target.is_none(),
            target,
            task,
            receipt,
        )
    })
}

fn select(
    capture: Capture,
    text_only: bool,
) -> Result<(Vec<Representation>, ReplayOrigin), PasteOutcome> {
    if !text_only {
        return Ok((capture.representations, ReplayOrigin::History));
    }
    if capture
        .representations
        .iter()
        .any(|rep| clipmini::is_plain_text_uti(&rep.uti))
    {
        return Ok((
            capture
                .representations
                .into_iter()
                .filter(|rep| clipmini::is_plain_text_uti(&rep.uti))
                .collect(),
            ReplayOrigin::History,
        ));
    }
    match capture_text_result(&capture) {
        RichTextExtract::Text(text) => Ok((vec![synthesized(&text)?], ReplayOrigin::Synthesized)),
        RichTextExtract::NoText => Err(PasteOutcome::NoClipboardText),
        _ => Err(PasteOutcome::Failed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use crate::events::UiSender;

    #[test]
    fn null_and_rich_text_are_validated_before_replay() {
        for value in ["\0", "abc\0def"] {
            assert!(matches!(
                synthesized(value),
                Err(PasteOutcome::UnsupportedNullText)
            ));
        }
        for (uti, data) in [
            (clipmini::UTI_RTF, r"{\rtf1 abc\u0?def}"),
            (clipmini::UTI_WINDOWS_CF_HTML, "<p>abc&#0;def</p>"),
        ] {
            let capture = Capture {
                created_at: 0,
                source_app: None,
                mode: clipmini::SaveMode::Standard,
                representations: vec![Representation {
                    uti: uti.into(),
                    data: data.as_bytes().to_vec(),
                }],
            };
            assert!(matches!(
                select(capture, true),
                Err(PasteOutcome::UnsupportedNullText)
            ));
        }
        let report = ReplayReport::run(|receipt| {
            *receipt = Some(7);
            Err(PasteOutcome::CancelTargetChanged)
        });
        assert_eq!(report.written_sequence, Some(7));
    }

    #[test]
    fn paste_is_cancelled_by_new_tasks_session_changes_and_baseline_resets() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let runtime = Runtime::new(Settings::default(), UiSender::new(tx));
        runtime.register_task(0, &[]);
        runtime.register_task(1, &[]);
        let mut task = Task {
            serial: 0,
            epoch: runtime.paste_epoch.load(Ordering::SeqCst),
            expected: 1,
        };
        assert!(task.current(&runtime));
        runtime.paste_serial.store(1, Ordering::SeqCst);
        assert!(!task.current(&runtime));
        task.serial = 1;
        runtime.locked.store(true, Ordering::SeqCst);
        assert!(!task.current(&runtime));
        runtime.locked.store(false, Ordering::SeqCst);
        runtime.session_active.store(false, Ordering::SeqCst);
        assert!(!task.current(&runtime));
        runtime.session_active.store(true, Ordering::SeqCst);
        assert!(task.current(&runtime));
        runtime.set_paused(true);
        assert!(!task.current(&runtime));
        assert_eq!(runtime.history_version.load(Ordering::SeqCst), 0);
        runtime.set_paused(false);
        let task = Task {
            serial: 1,
            epoch: runtime.paste_epoch.load(Ordering::SeqCst),
            expected: 1,
        };
        assert!(task.current(&runtime));
        runtime.invalidate();
        assert_eq!(runtime.history_version.load(Ordering::SeqCst), 1);
        assert!(task.current(&runtime));
        runtime.set_paused(true);
        assert!(!task.current(&runtime));
    }
}
