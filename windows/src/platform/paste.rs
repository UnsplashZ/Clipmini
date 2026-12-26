//! One clipboard replay task.

use std::sync::atomic::Ordering;

use clipmini::{Capture, Representation, UTI_UTF16_PLAIN_TEXT};

use crate::config::{FrontmostApp, PasteOutcome, TargetSnapshot};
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
        let expected = clipboard::sequence()?;
        Some(Self {
            serial: runtime
                .paste_serial
                .fetch_add(1, Ordering::SeqCst)
                .wrapping_add(1),
            epoch: runtime.paste_epoch.load(Ordering::SeqCst),
            expected,
        })
    }

    pub fn current(&self, runtime: &Runtime) -> bool {
        self.serial == runtime.paste_serial.load(Ordering::SeqCst)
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

pub type Replay = Result<(PasteOutcome, u32), PasteOutcome>;

pub fn run(
    runtime: &Runtime,
    id: i64,
    text_only: bool,
    copy_only: bool,
    target: Option<&TargetSnapshot>,
    task: Task,
) -> Replay {
    task.validate(runtime)?;
    let history = runtime.history().ok_or(PasteOutcome::Failed)?;
    let capture = history
        .load(id)
        .map_err(|_| PasteOutcome::Failed)?
        .ok_or(PasteOutcome::CancelStale)?;
    let representations = select(capture, text_only);
    replay(runtime, &representations, copy_only, target, task)
}

pub fn paste_current_plain_text(
    runtime: &Runtime,
    target: &TargetSnapshot,
    mut task: Task,
) -> Replay {
    task.validate(runtime)?;
    if !process::is_alive(target) {
        return Err(PasteOutcome::CancelTargetExited);
    }
    if !process::is_foreground(target) {
        return Err(PasteOutcome::CancelTargetChanged);
    }
    let settings = runtime.settings();
    if clipboard::excluded_source(&settings, &FrontmostApp::from(target)) {
        return Err(PasteOutcome::TargetExcluded);
    }
    let (text, sequence) = clipboard::read_current_plain_text(&settings, task.expected)?;
    task.expected = sequence;
    replay(runtime, &[text], false, Some(target), task)
}

fn replay(
    runtime: &Runtime,
    representations: &[Representation],
    copy_only: bool,
    target: Option<&TargetSnapshot>,
    mut task: Task,
) -> Replay {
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
    let written = runtime.self_write(|| {
        clipboard::write(representations, || {
            task.validate(runtime)?;
            if target.is_some_and(|target| !process::is_foreground(target)) {
                return Err(PasteOutcome::CancelTargetChanged);
            }
            Ok(())
        })
    })?;
    let Some(target) = target.filter(|_| !copy_only) else {
        return Ok((PasteOutcome::Copied, written));
    };
    if process::target_elevated(target) == Some(true) && !process::own_elevated() {
        return Ok((PasteOutcome::CopiedElevation, written));
    }
    task.expected = written;
    let released = process::wait_modifiers_released();
    task.validate(runtime)?;
    if !process::is_foreground(target) {
        return Err(PasteOutcome::CancelTargetChanged);
    }
    if !released {
        return Ok((PasteOutcome::Copied, written));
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
    Ok((outcome, written))
}

pub fn write_text(
    runtime: &Runtime,
    text: &str,
    target: Option<&TargetSnapshot>,
    task: Task,
) -> Replay {
    let representation = Representation {
        uti: UTI_UTF16_PLAIN_TEXT.to_string(),
        data: text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
    };
    replay(runtime, &[representation], target.is_none(), target, task)
}

pub fn copy_image(runtime: &Runtime, image: Representation, task: Task) -> Replay {
    replay(runtime, &[image], true, None, task)
}

fn select(capture: Capture, text_only: bool) -> Vec<Representation> {
    if text_only {
        capture
            .representations
            .into_iter()
            .filter(|rep| clipmini::is_plain_text_uti(&rep.uti))
            .collect()
    } else {
        capture.representations
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use crate::events::UiSender;

    #[test]
    fn paste_is_cancelled_by_new_tasks_session_changes_and_baseline_resets() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let runtime = Runtime::new(Settings::default(), UiSender::new(tx));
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
