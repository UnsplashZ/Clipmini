//! Focus-aware paste coordination.
//!
//! A paste task is identified by a serial generation and the capture epoch.
//! It loads the stored body on its own read connection (never the capture
//! worker), waits for the trigger modifiers to be released, verifies the
//! target and clipboard count immediately before writing, and only then writes
//! the saved representations with `currentHostOnly`. Automatic key events are
//! sent only after a second check; a copy-only result leaves the clipboard for
//! a manual paste.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use clipmini::{
    is_plain_text_uti, now_millis, Capture, Representation, SaveMode, UTI_UTF8_PLAIN_TEXT,
};
use objc2_app_kit::NSPasteboard;

use crate::app::Runtime;
use crate::config::{
    PasteOutcome, TargetSnapshot, UiEvent, MODIFIER_POLL_INTERVAL, MODIFIER_RELEASE_TIMEOUT,
};
use crate::macos::{keys, pasteboard, system, window};

/// Stored history content or explicit in-memory OCR text. OCR text is never
/// written to history or disk; it only lives in this request until the paste
/// task writes the plain-text representation.
#[derive(Debug)]
pub enum PasteSource {
    History(i64),
    Text(String),
}

#[derive(Debug)]
pub struct PasteRequest {
    pub source: PasteSource,
    pub task_generation: u64,
    pub capture_epoch: u64,
    pub expected_change_count: i64,
    pub text_only: bool,
    pub copy_only: bool,
    pub auto_paste: bool,
    pub target: Option<TargetSnapshot>,
}

pub fn start(runtime: Arc<Runtime>, request: PasteRequest) {
    let _ = thread::Builder::new()
        .name("clipmini-paste".into())
        .spawn(move || run(runtime, request));
}

fn run(runtime: Arc<Runtime>, request: PasteRequest) {
    let board = runtime.board();
    run_with_board(&runtime, &request, &board);
}

/// Runs one replay against the selected board. Production uses the general
/// board; the isolated harness passes a unique named board while the same
/// history load, generation, focus, count and write checks run.
pub fn run_with_board(runtime: &Runtime, request: &PasteRequest, board: &NSPasteboard) {
    let capture = match &request.source {
        PasteSource::History(id) => {
            let Some(history) = runtime.history.get().cloned() else {
                send_outcome(runtime, PasteOutcome::Failed);
                return;
            };
            match history.load(*id) {
                Ok(Some(capture)) => capture,
                Ok(None) => {
                    send_outcome(runtime, PasteOutcome::CancelStale);
                    return;
                }
                Err(_) => {
                    send_outcome(runtime, PasteOutcome::Failed);
                    return;
                }
            }
        }
        PasteSource::Text(text) => Capture {
            created_at: now_millis(),
            source_app: None,
            mode: SaveMode::TextOnly,
            representations: vec![Representation {
                uti: UTI_UTF8_PLAIN_TEXT.to_owned(),
                data: text.as_bytes().to_vec(),
            }],
        },
    };

    if !base_state_current(runtime, request) {
        send_outcome(runtime, PasteOutcome::CancelStale);
        return;
    }

    let wants_keys = key_events_allowed(
        request.auto_paste,
        request.copy_only,
        runtime.allows_auto_paste(),
        pasteboard::is_general(board),
    );
    if wants_keys && request.target.is_some() {
        match wait_until_target_ready(runtime, request, board) {
            Ok(()) => {}
            Err(outcome) => {
                send_outcome(runtime, outcome);
                return;
            }
        }
    }

    let represented = select_representations(capture, request.text_only);
    if represented.is_empty() {
        send_outcome(runtime, PasteOutcome::Failed);
        return;
    }

    if !base_state_current(runtime, request) {
        send_outcome(runtime, PasteOutcome::CancelStale);
        return;
    }
    if request.copy_only || !wants_keys {
        write_clipboard(runtime, request, represented, board);
        return;
    }

    let Some(target) = request.target.as_ref() else {
        send_outcome(runtime, PasteOutcome::CopiedForManualPaste);
        return;
    };
    match target_state(target) {
        TargetState::Gone => {
            send_outcome(runtime, PasteOutcome::CancelTargetExited);
            return;
        }
        TargetState::WindowGone => {
            send_outcome(runtime, PasteOutcome::CancelTargetChanged);
            return;
        }
        TargetState::Available => {}
    }
    if !target_is_frontmost(target) {
        send_outcome(runtime, PasteOutcome::CancelTargetChanged);
        return;
    }
    if !clipboard_count_matches(board, request.expected_change_count) {
        send_outcome(runtime, PasteOutcome::CancelClipboardChanged);
        return;
    }

    // Permission can disappear while content loads; in that case copy is the
    // only safe action and the user gets a manual-paste hint.
    if !keys::can_send_keys() {
        write_clipboard(runtime, request, represented, board);
        return;
    }

    let written = match write_clipboard_internal(runtime, request, represented, true, board) {
        WriteResult::Written(count) => count,
        WriteResult::Cancel(outcome) => {
            send_outcome(runtime, outcome);
            return;
        }
        WriteResult::Failed => {
            send_outcome(runtime, PasteOutcome::Failed);
            return;
        }
    };

    // Post-write, pre-key validation. The clipboard already holds the saved
    // formats (no restoration is attempted); any failure here simply skips the
    // synthetic Command-V and tells the user to paste manually.
    if !base_state_current(runtime, request) {
        send_outcome(runtime, PasteOutcome::CancelStale);
        return;
    }
    if !clipboard_count_matches(board, written) {
        send_outcome(runtime, PasteOutcome::CancelClipboardChanged);
        return;
    }
    if !target_is_frontmost(target)
        || !system::app_is_alive(target.pid)
        || !target_window_available(target)
        || !keys::can_send_keys()
    {
        send_outcome(runtime, PasteOutcome::CopiedForManualPaste);
        return;
    }
    if !keys::post_command_v(target.pid) {
        send_outcome(runtime, PasteOutcome::CopiedForManualPaste);
        return;
    }
    send_outcome(runtime, PasteOutcome::AutoPasted);
}

fn send_outcome(runtime: &Runtime, outcome: PasteOutcome) {
    let _ = runtime.ui.send(UiEvent::PasteOutcome(outcome));
}

fn base_state_current(runtime: &Runtime, request: &PasteRequest) -> bool {
    let serial = runtime.paste_serial.load(Ordering::SeqCst);
    let epoch = runtime.epoch.load(Ordering::SeqCst);
    state_matches(
        serial == request.task_generation,
        epoch == request.capture_epoch,
        runtime.storage_ready.load(Ordering::SeqCst),
    )
}

fn state_matches(generation_current: bool, epoch_current: bool, storage_ready: bool) -> bool {
    generation_current && epoch_current && storage_ready
}

fn clipboard_count_matches(board: &NSPasteboard, expected: i64) -> bool {
    pasteboard::change_count(board) == Some(expected)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TargetState {
    Available,
    WindowGone,
    Gone,
}

fn target_state(target: &TargetSnapshot) -> TargetState {
    if !system::app_is_alive(target.pid) {
        return TargetState::Gone;
    }
    if target_window_available(target) {
        TargetState::Available
    } else {
        TargetState::WindowGone
    }
}

fn target_window_available(target: &TargetSnapshot) -> bool {
    match target.window_id {
        Some(window_id) => match window::front_window(target.pid) {
            Some(info) => window_identity_matches(Some(window_id), Some(info.id), None),
            None => {
                let exists = window::window_still_exists(target.pid, window_id);
                window_identity_matches(Some(window_id), None, exists)
            }
        },
        None => true,
    }
}

fn window_identity_matches(
    original: Option<u32>,
    frontmost: Option<u32>,
    still_exists: Option<bool>,
) -> bool {
    let Some(original) = original else {
        return true;
    };
    match frontmost {
        Some(frontmost) => frontmost == original,
        None => still_exists != Some(false),
    }
}

fn key_events_allowed(
    auto_paste: bool,
    copy_only: bool,
    runtime_general_board: bool,
    replay_board_general: bool,
) -> bool {
    auto_paste && !copy_only && runtime_general_board && replay_board_general
}

fn target_is_frontmost(target: &TargetSnapshot) -> bool {
    system::frontmost_app()
        .map(|app| app.pid == target.pid)
        .unwrap_or(false)
}

fn wait_until_target_ready(
    runtime: &Runtime,
    request: &PasteRequest,
    board: &NSPasteboard,
) -> Result<(), PasteOutcome> {
    let Some(target) = request.target.as_ref() else {
        return Err(PasteOutcome::CancelTargetChanged);
    };
    let deadline = Instant::now() + MODIFIER_RELEASE_TIMEOUT;
    let own_pid = runtime.own_pid;
    loop {
        if !base_state_current(runtime, request) {
            return Err(PasteOutcome::CancelStale);
        }
        if !clipboard_count_matches(board, request.expected_change_count) {
            return Err(PasteOutcome::CancelClipboardChanged);
        }
        match target_state(target) {
            TargetState::Gone => return Err(PasteOutcome::CancelTargetExited),
            TargetState::WindowGone => return Err(PasteOutcome::CancelTargetChanged),
            TargetState::Available => {}
        }
        let frontmost = system::frontmost_app();
        let frontmost_pid = frontmost.as_ref().map(|app| app.pid);
        if let Some(pid) = frontmost_pid {
            if pid != target.pid && pid != own_pid {
                // The user explicitly moved to a third application while the
                // body was loading; do not steal focus back.
                return Err(PasteOutcome::CancelTargetChanged);
            }
        }
        let ready = frontmost_pid == Some(target.pid);
        let modifiers = keys::modifiers_held();
        if ready && !modifiers {
            return Ok(());
        }
        if Instant::now() >= deadline {
            if modifiers {
                return Err(PasteOutcome::CancelModifiersHeld);
            }
            return Err(PasteOutcome::CancelTargetChanged);
        }
        thread::sleep(MODIFIER_POLL_INTERVAL);
    }
}

fn select_representations(capture: Capture, text_only: bool) -> Vec<Representation> {
    capture
        .representations
        .into_iter()
        .filter(|representation| !text_only || is_plain_text_uti(&representation.uti))
        .collect()
}

enum WriteResult {
    Written(i64),
    Cancel(PasteOutcome),
    Failed,
}

fn write_clipboard(
    runtime: &Runtime,
    request: &PasteRequest,
    represented: Vec<Representation>,
    board: &NSPasteboard,
) {
    match write_clipboard_internal(runtime, request, represented, false, board) {
        WriteResult::Written(_) => {
            send_outcome(runtime, PasteOutcome::CopiedForManualPaste);
        }
        WriteResult::Cancel(outcome) => send_outcome(runtime, outcome),
        WriteResult::Failed => send_outcome(runtime, PasteOutcome::Failed),
    }
}

fn apply_pasteboard_write(
    coord: &mut crate::app::CoordInner,
    outcome: pasteboard::PasteboardWrite,
) -> WriteResult {
    match outcome {
        pasteboard::PasteboardWrite::Written(count) => {
            coord.last_seen = count;
            coord.self_write = Some(count);
            WriteResult::Written(count)
        }
        pasteboard::PasteboardWrite::Partial(count) => {
            coord.last_seen = count;
            coord.self_write = Some(count);
            WriteResult::Failed
        }
        pasteboard::PasteboardWrite::NotWritten => WriteResult::Failed,
    }
}

fn write_clipboard_internal(
    runtime: &Runtime,
    request: &PasteRequest,
    represented: Vec<Representation>,
    require_full_validation: bool,
    board: &NSPasteboard,
) -> WriteResult {
    if !base_state_current(runtime, request) {
        return WriteResult::Cancel(PasteOutcome::CancelStale);
    }
    if !clipboard_count_matches(board, request.expected_change_count) {
        return WriteResult::Cancel(PasteOutcome::CancelClipboardChanged);
    }
    if require_full_validation && !keys::can_send_keys() {
        return WriteResult::Cancel(PasteOutcome::CopiedForManualPaste);
    }

    // Keep metadata observation serialized across prepare + setData so the
    // monitor never observes a half-written pasteboard as an external copy.
    let mut coord = runtime.coord.lock();
    if !base_state_current(runtime, request) {
        return WriteResult::Cancel(PasteOutcome::CancelStale);
    }
    if require_full_validation {
        let Some(target) = request.target.as_ref() else {
            return WriteResult::Cancel(PasteOutcome::CancelTargetChanged);
        };
        match target_state(target) {
            TargetState::Gone => return WriteResult::Cancel(PasteOutcome::CancelTargetExited),
            TargetState::WindowGone => {
                return WriteResult::Cancel(PasteOutcome::CancelTargetChanged)
            }
            TargetState::Available => {}
        }
        if !target_is_frontmost(target) {
            return WriteResult::Cancel(PasteOutcome::CancelTargetChanged);
        }
    }
    if pasteboard::change_count(board) != Some(request.expected_change_count) {
        return WriteResult::Cancel(PasteOutcome::CancelClipboardChanged);
    }
    let owned: Vec<(String, Vec<u8>)> = represented
        .into_iter()
        .map(|representation| (representation.uti, representation.data))
        .collect();
    apply_pasteboard_write(&mut coord, pasteboard::write_representations(board, owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture_with(representations: Vec<Representation>) -> Capture {
        Capture {
            created_at: 0,
            source_app: None,
            mode: clipmini::SaveMode::Standard,
            representations,
        }
    }

    fn rep(uti: &str, data: &[u8]) -> Representation {
        Representation {
            uti: uti.to_owned(),
            data: data.to_vec(),
        }
    }

    #[test]
    fn stale_generation_epoch_or_storage_blocks_a_paste_task() {
        assert!(state_matches(true, true, true));
        assert!(!state_matches(false, true, true));
        assert!(!state_matches(true, false, true));
        assert!(!state_matches(true, true, false));
    }

    #[test]
    fn text_only_selection_uses_stored_plain_text_utis() {
        let capture = capture_with(vec![
            rep("public.rtf", b"rtf"),
            rep("public.utf8-plain-text", b"plain"),
            rep("public.html", b"html"),
        ]);
        let selected = select_representations(capture, true);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].uti, "public.utf8-plain-text");
        assert_eq!(selected[0].data, b"plain");

        let capture = capture_with(vec![
            rep("public.rtf", b"rtf"),
            rep("public.utf8-plain-text", b"plain"),
            rep("public.html", b"html"),
        ]);
        let selected = select_representations(capture, false);
        assert_eq!(selected.len(), 3);
        assert_eq!(selected[0].uti, "public.rtf");
        assert_eq!(selected[2].uti, "public.html");
    }

    #[test]
    fn same_pid_window_change_cancels_even_when_original_still_exists() {
        assert!(!window_identity_matches(Some(7), Some(9), Some(true)));
        assert!(window_identity_matches(Some(7), Some(7), Some(true)));
        assert!(window_identity_matches(Some(7), None, Some(true)));
        assert!(window_identity_matches(Some(7), None, None));
        assert!(!window_identity_matches(Some(7), None, Some(false)));
        assert!(window_identity_matches(None, Some(9), Some(true)));
    }

    #[test]
    fn named_boards_never_send_paste_keys() {
        assert!(!key_events_allowed(true, false, true, false));
        assert!(!key_events_allowed(true, false, false, true));
        assert!(!key_events_allowed(true, true, true, true));
        assert!(key_events_allowed(true, false, true, true));
    }

    #[test]
    fn partial_write_suppresses_only_its_prepared_count() {
        let mut coord = crate::app::CoordInner {
            last_seen: 4,
            self_write: None,
            baseline_generation: 0,
        };
        assert!(matches!(
            apply_pasteboard_write(&mut coord, pasteboard::PasteboardWrite::Partial(8)),
            WriteResult::Failed
        ));
        assert_eq!(coord.last_seen, 8);
        assert_eq!(coord.self_write, Some(8));

        coord.self_write = None;
        coord.last_seen = 8;
        assert!(matches!(
            apply_pasteboard_write(&mut coord, pasteboard::PasteboardWrite::NotWritten),
            WriteResult::Failed
        ));
        assert_eq!(coord.last_seen, 8);
        assert_eq!(coord.self_write, None);
    }

    #[test]
    fn target_window_absence_is_supplemental_not_a_reason_to_switch_to_copy() {
        let target = TargetSnapshot {
            pid: 42,
            bundle_id: Some("com.example.app".to_owned()),
            name: Some("App".to_owned()),
            window_id: None,
            window_frame: None,
        };
        assert!(target_window_available(&target));
    }
}
