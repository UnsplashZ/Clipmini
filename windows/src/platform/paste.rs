//! One clipboard replay task.

use std::sync::Arc;
use std::sync::atomic::Ordering;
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
    if runtime.locked.load(Ordering::SeqCst) || !runtime.session_active.load(Ordering::SeqCst) {
        return PasteOutcome::CancelStale;
    }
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
        return write(runtime, &representations).0;
    }
    if clipboard::sequence() != Some(expected) {
        return PasteOutcome::CancelClipboardChanged;
    }
    if !process::wait_modifiers_released() {
        return PasteOutcome::CancelModifiersHeld;
    }
    let target = target.filter(process::is_alive);
    let Some(target) = target else {
        return PasteOutcome::CancelTargetExited;
    };
    if !process::restore_foreground(&target) {
        if !process::is_alive(&target) {
            return PasteOutcome::CancelTargetExited;
        }
        return PasteOutcome::CancelTargetChanged;
    }
    thread::sleep(Duration::from_millis(30));
    if !process::is_foreground(&target) {
        return PasteOutcome::CancelTargetChanged;
    }
    if runtime.locked.load(Ordering::SeqCst) || !runtime.session_active.load(Ordering::SeqCst) {
        return PasteOutcome::CancelStale;
    }
    if clipboard::sequence() != Some(expected) {
        return PasteOutcome::CancelClipboardChanged;
    }
    let (outcome, written_sequence) = write(runtime, &representations);
    if !matches!(outcome, PasteOutcome::Pasted | PasteOutcome::Copied) {
        return outcome;
    }
    if process::target_elevated(&target) && !process::own_elevated() {
        return PasteOutcome::CopiedElevation;
    }
    thread::sleep(Duration::from_millis(20));
    if !process::is_foreground(&target) {
        return PasteOutcome::CancelTargetChanged;
    }
    if written_sequence.is_some_and(|seq| clipboard::sequence() != Some(seq)) {
        return PasteOutcome::CancelClipboardChanged;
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
            .filter(|rep| clipmini::is_plain_text_uti(&rep.uti))
            .collect()
    } else {
        capture.representations
    }
}

fn write(runtime: &Runtime, representations: &[Representation]) -> (PasteOutcome, Option<u32>) {
    runtime.begin_self_write();
    match clipboard::write(representations) {
        Ok(sequence) => {
            runtime.note_self_write(sequence);
            (PasteOutcome::Copied, Some(sequence))
        }
        Err(_) => {
            runtime.cancel_self_write();
            (PasteOutcome::Failed, None)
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
    write(runtime, &capture.representations).0
}
