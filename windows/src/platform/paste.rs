//! One clipboard replay task.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use clipmini::{Capture, Representation, SaveMode, UTI_UTF16_PLAIN_TEXT};

use crate::config::{PasteOutcome, TargetSnapshot};
use crate::platform::{clipboard, process};
use crate::runtime::Runtime;

pub fn run(
    runtime: &Arc<Runtime>,
    id: i64,
    text_only: bool,
    copy_only: bool,
    target: Option<TargetSnapshot>,
    expected: u32,
    _task: u64,
) -> PasteOutcome {
    let Some(history) = runtime.history() else {
        return PasteOutcome::Failed;
    };
    let capture = match history.load(id) {
        Ok(Some(capture)) => capture,
        Ok(None) => return PasteOutcome::CancelStale,
        Err(_) => return PasteOutcome::Failed,
    };
    let representations = select(capture, text_only);
    if representations.is_empty() {
        return PasteOutcome::Failed;
    }
    // Copy-only does not inject input: skip modifier/target waits and focus
    // checks so the clipboard updates immediately after decryption.
    if copy_only {
        return write(runtime, &representations);
    }
    if clipboard::sequence() != Some(expected) {
        return PasteOutcome::CancelClipboardChanged;
    }
    if !process::wait_modifiers_released() {
        return PasteOutcome::CancelModifiersHeld;
    }
    let target = target.filter(|target| process::is_alive(target));
    let Some(target) = target else {
        return PasteOutcome::CancelTargetExited;
    };
    if !process::restore_foreground(&target) {
        return write(runtime, &representations);
    }
    thread::sleep(Duration::from_millis(30));
    if !process::is_foreground(&target) {
        return PasteOutcome::CancelTargetChanged;
    }
    if clipboard::sequence() != Some(expected) {
        return PasteOutcome::CancelClipboardChanged;
    }
    let outcome = write(runtime, &representations);
    if !matches!(outcome, PasteOutcome::Pasted | PasteOutcome::Copied) {
        return outcome;
    }
    if process::target_elevated(&target) && !process::own_elevated() {
        return PasteOutcome::Copied;
    }
    thread::sleep(Duration::from_millis(20));
    if !process::is_foreground(&target) {
        return PasteOutcome::CancelTargetChanged;
    }
    if process::send_paste() {
        PasteOutcome::Pasted
    } else {
        PasteOutcome::Copied
    }
}

fn select(capture: Capture, text_only: bool) -> Vec<Representation> {
    if text_only {
        capture
            .representations
            .into_iter()
            .filter(|rep| rep.uti == UTI_UTF16_PLAIN_TEXT)
            .collect()
    } else {
        capture.representations
    }
}

fn write(runtime: &Runtime, representations: &[Representation]) -> PasteOutcome {
    runtime.begin_self_write();
    match clipboard::write(representations) {
        Ok(sequence) => {
            runtime.note_self_write(sequence);
            PasteOutcome::Copied
        }
        Err(_) => {
            runtime.cancel_self_write();
            PasteOutcome::Failed
        }
    }
}

pub fn write_text(runtime: &Runtime, text: &str) -> PasteOutcome {
    let mut utf16 = Vec::with_capacity(text.len() * 2 + 2);
    for unit in text.encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    let capture = Capture {
        created_at: clipmini::now_millis(),
        source_app: None,
        mode: SaveMode::TextOnly,
        representations: vec![Representation {
            uti: UTI_UTF16_PLAIN_TEXT.to_string(),
            data: utf16,
        }],
    };
    write(runtime, &capture.representations)
}
