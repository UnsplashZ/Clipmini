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
use std::time::{Duration, Instant};

use clipmini::{
    is_plain_text_uti, now_millis, Capture, Representation, SaveMode, UTI_HTML, UTI_RTF,
    UTI_UTF8_PLAIN_TEXT,
};
use objc2_app_kit::NSPasteboard;

use crate::app::Runtime;
use crate::config::{
    PasteOutcome, TargetSnapshot, UiEvent, MODIFIER_POLL_INTERVAL, MODIFIER_RELEASE_TIMEOUT,
};
use crate::macos::{bridge, keys, pasteboard, system, window};

#[derive(Debug)]
pub enum PasteSource {
    CurrentText,
    History(i64),
    Sequence(i64),
    Ocr(i64, String),
    Selection(Vec<i64>, String),
    Image(
        i64,
        objc2_core_foundation::CFRetained<objc2_core_graphics::CGImage>,
    ),
}

impl PasteSource {
    fn history_ids(&self) -> &[i64] {
        match self {
            Self::CurrentText => &[],
            Self::History(id) | Self::Sequence(id) | Self::Ocr(id, _) | Self::Image(id, _) => {
                std::slice::from_ref(id)
            }
            Self::Selection(ids, _) => ids,
        }
    }

    fn requires_exact_window(&self) -> bool {
        matches!(self, Self::Sequence(_) | Self::CurrentText)
    }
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
    pub focus_restored: bool,
    pub target: Option<TargetSnapshot>,
}

pub fn start(runtime: Arc<Runtime>, request: PasteRequest) -> std::io::Result<()> {
    thread::Builder::new()
        .name("clipmini-paste".into())
        .spawn(move || bridge::pool(|| run(runtime, request)))?;
    Ok(())
}

fn run(runtime: Arc<Runtime>, request: PasteRequest) {
    let board = runtime.board();
    run_with_board(&runtime, &request, &board);
    crate::app::wake_ui(&runtime);
}

/// Runs one replay against the selected board. Production uses the general
/// board; the isolated harness passes a unique named board while the same
/// history load, generation, focus, count and write checks run.
pub fn run_with_board(runtime: &Runtime, request: &PasteRequest, board: &NSPasteboard) {
    let report = |outcome| {
        let _ = runtime
            .ui
            .send(UiEvent::PasteOutcome(request.task_generation, outcome));
    };
    let history = runtime.history.get().map(Arc::as_ref);
    if matches!(
        request.source,
        PasteSource::Selection(..) | PasteSource::Image(..)
    ) {
        if let Err(outcome) = validate_sources(history, &request.source) {
            return report(outcome);
        }
    }
    let capture = match &request.source {
        PasteSource::CurrentText => {
            if !base_state_current(runtime, request) {
                return report(PasteOutcome::CancelStale);
            }
            if let Err(outcome) = checked_target(request, false) {
                return report(outcome);
            }
            let limit = runtime
                .settings
                .read()
                .map(|settings| {
                    settings
                        .max_entry_bytes()
                        .max(clipmini::constants::MAX_CONFIGURABLE_CAPTURE_BYTES)
                })
                .unwrap_or(clipmini::constants::MAX_CONFIGURABLE_CAPTURE_BYTES);
            match current_text(board, request.expected_change_count, limit) {
                Ok(text) => Capture {
                    created_at: now_millis(),
                    source_app: None,
                    mode: SaveMode::TextOnly,
                    representations: vec![text],
                },
                Err(outcome) => return report(outcome),
            }
        }
        PasteSource::History(id) | PasteSource::Sequence(id) => {
            let Some(history) = history else {
                report(PasteOutcome::Failed);
                return;
            };
            let loaded = if request.text_only {
                history.load_first_matching(*id, crate::app::PLAIN_TEXT_UTIS)
            } else {
                history.load(*id)
            };
            match loaded {
                Ok(Some(capture)) => capture,
                Ok(None) => {
                    report(PasteOutcome::CancelStale);
                    return;
                }
                Err(_) => {
                    report(PasteOutcome::Failed);
                    return;
                }
            }
        }
        PasteSource::Image(_, image) => {
            let Some(data) = crate::macos::image::encode_png(image) else {
                return report(PasteOutcome::Failed);
            };
            Capture {
                created_at: now_millis(),
                source_app: None,
                mode: SaveMode::Standard,
                representations: vec![Representation {
                    uti: clipmini::UTI_PNG.into(),
                    data,
                }],
            }
        }
        PasteSource::Ocr(_, text) | PasteSource::Selection(_, text) => Capture {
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
        report(PasteOutcome::CancelStale);
        return;
    }

    let wants_keys = key_events_allowed(
        request.auto_paste,
        request.copy_only,
        runtime.allows_auto_paste(),
        pasteboard::is_general(board),
    );
    let target = match checked_target(request, wants_keys) {
        Ok(target) => target,
        Err(outcome) => return report(outcome),
    };
    if let Some(target) = target {
        match wait_until_target_ready(runtime, request, target, board, wants_keys) {
            Ok(()) => {}
            Err(outcome) => {
                report(outcome);
                return;
            }
        }
    }

    let represented = select_representations(capture, request.text_only);
    if represented.is_empty() {
        report(PasteOutcome::Failed);
        return;
    }

    let written = match write_clipboard(runtime, request, represented, target, board) {
        WriteResult::Written(count) => count,
        WriteResult::Cancel(outcome) => {
            report(outcome);
            return;
        }
        WriteResult::Failed => {
            report(PasteOutcome::Failed);
            return;
        }
    };

    let key_target = target.filter(|target| {
        wants_keys
            && system::ax_trusted()
            && keys::can_send_keys()
            && validate_foreground_target(target, request.source.requires_exact_window()).is_ok()
    });
    let clipboard_current = clipboard_count_matches(board, written);
    if !base_state_current(runtime, request) {
        report(PasteOutcome::CancelStale);
        return;
    }
    if !clipboard_current {
        report(PasteOutcome::CancelClipboardChanged);
        return;
    }
    if let Some(target) = key_target {
        if !keys::modifiers_held() && keys::post_command_v(target.pid) {
            return report(PasteOutcome::AutoPasted(written));
        }
    }
    report(PasteOutcome::CopiedForManualPaste(written));
}

fn check_current_text_access(board: &NSPasteboard) -> Result<(), PasteOutcome> {
    if system::secure_input_enabled() {
        return Err(PasteOutcome::SecureInput);
    }
    if !pasteboard::access_behavior(board).allows_automatic_capture() {
        return Err(PasteOutcome::ClipboardDenied);
    }
    Ok(())
}

fn current_text(
    board: &NSPasteboard,
    expected: i64,
    limit: u64,
) -> Result<Representation, PasteOutcome> {
    check_current_text_access(board)?;
    read_current_text_with_limit(board, expected, limit)
}

#[cfg(test)]
fn read_current_text(board: &NSPasteboard, expected: i64) -> Result<Representation, PasteOutcome> {
    read_current_text_with_limit(
        board,
        expected,
        clipmini::constants::MAX_CONFIGURABLE_CAPTURE_BYTES,
    )
}

fn read_current_text_with_limit(
    board: &NSPasteboard,
    expected: i64,
    limit: u64,
) -> Result<Representation, PasteOutcome> {
    let (meta, item) = pasteboard::read_meta_for_capture(board).ok_or(PasteOutcome::NoPlainText)?;
    if meta.change_count != expected {
        return Err(PasteOutcome::CancelClipboardChanged);
    }
    let Some(item) = item else {
        return Err(PasteOutcome::NoPlainText);
    };
    if pasteboard::has_sensitive_marker(&meta.types) {
        return Err(PasteOutcome::NoPlainText);
    }
    let uti = crate::clipboard::TYPED_TEXT_ORDER
        .iter()
        .copied()
        .find(|uti| meta.types.iter().any(|kind| kind == uti))
        .ok_or(PasteOutcome::NoPlainText)?;
    let bytes = pasteboard::read_type_bytes_from_item(&item, uti, limit);
    if !clipboard_count_matches(board, expected) {
        return Err(PasteOutcome::CancelClipboardChanged);
    }
    match bytes {
        pasteboard::ReadBytes::Data(data) if !data.is_empty() => Ok(Representation {
            uti: uti.to_owned(),
            data,
        }),
        pasteboard::ReadBytes::Data(_) => Err(PasteOutcome::NoPlainText),
        pasteboard::ReadBytes::Missing | pasteboard::ReadBytes::OverBudget => {
            Err(PasteOutcome::Failed)
        }
    }
}

fn validate_sources(
    history: Option<&clipmini::History>,
    source: &PasteSource,
) -> Result<(), PasteOutcome> {
    let ids = source.history_ids();
    if ids.is_empty() {
        return Ok(());
    }
    match history.map(|history| history.contains_all(ids)) {
        Some(Ok(true)) => Ok(()),
        Some(Ok(false)) => Err(PasteOutcome::CancelStale),
        _ => Err(PasteOutcome::Failed),
    }
}

fn base_state_current(runtime: &Runtime, request: &PasteRequest) -> bool {
    if !runtime.session_active.load(Ordering::SeqCst) || runtime.locked.load(Ordering::SeqCst) {
        return false;
    }
    let serial = runtime.paste_serial.load(Ordering::SeqCst);
    let epoch = runtime.epoch.load(Ordering::SeqCst);
    state_matches(
        serial == request.task_generation,
        epoch == request.capture_epoch,
        matches!(request.source, PasteSource::CurrentText)
            || runtime.storage_ready.load(Ordering::SeqCst),
    )
}

fn state_matches(generation_current: bool, epoch_current: bool, storage_ready: bool) -> bool {
    generation_current && epoch_current && storage_ready
}

fn clipboard_count_matches(board: &NSPasteboard, expected: i64) -> bool {
    pasteboard::change_count(board) == Some(expected)
}

fn checked_target(
    request: &PasteRequest,
    wants_keys: bool,
) -> Result<Option<&TargetSnapshot>, PasteOutcome> {
    let exact_window = request.source.requires_exact_window();
    let target = request.target.as_ref();
    if exact_window && target.is_none_or(|target| target.window_id.is_none()) {
        return Err(PasteOutcome::CancelTargetChanged);
    }
    Ok(target.filter(|_| wants_keys || exact_window))
}

fn validate_target(target: &TargetSnapshot, exact_window: bool) -> Result<(), PasteOutcome> {
    if !app_is_alive(target.pid) {
        return Err(PasteOutcome::CancelTargetExited);
    }
    if !target_window_available(target, exact_window) {
        return Err(PasteOutcome::CancelTargetChanged);
    }
    Ok(())
}

fn validate_foreground_target(
    target: &TargetSnapshot,
    exact_window: bool,
) -> Result<(), PasteOutcome> {
    validate_target(target, exact_window)?;
    if !target_is_frontmost(target) {
        return Err(PasteOutcome::CancelTargetChanged);
    }
    Ok(())
}

pub(crate) fn validate_sequence_target(target: &TargetSnapshot) -> Result<(), PasteOutcome> {
    validate_foreground_target(target, true)
}

fn target_window_available(target: &TargetSnapshot, exact_window: bool) -> bool {
    let state = target
        .window_id
        .and_then(|window_id| window::inspect_target_window(target.pid, window_id));
    let frontmost = state.and_then(|state| state.frontmost_id);
    let still_exists = state.map(|state| state.target_exists);
    window_identity_matches(target.window_id, frontmost, still_exists, exact_window)
}

fn window_identity_matches(
    original: Option<u32>,
    frontmost: Option<u32>,
    still_exists: Option<bool>,
    exact_window: bool,
) -> bool {
    if exact_window {
        return original.is_some() && original == frontmost;
    }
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

pub(crate) fn target_is_frontmost(target: &TargetSnapshot) -> bool {
    frontmost_pid() == Some(target.pid)
}

fn frontmost_pid() -> Option<i32> {
    bridge::pool(|| {
        bridge::guard(|| {
            objc2_app_kit::NSWorkspace::sharedWorkspace()
                .frontmostApplication()
                .map(|app| app.processIdentifier())
        })
        .flatten()
    })
}

fn app_is_alive(pid: i32) -> bool {
    bridge::pool(|| bridge::guard(|| system::app_is_alive(pid)).unwrap_or(false))
}

const FOCUS_SETTLE_DELAY: Duration = Duration::from_millis(35);
const TARGET_WINDOW_RECHECK_INTERVAL: Duration = Duration::from_millis(120);

fn wait_until_target_ready(
    runtime: &Runtime,
    request: &PasteRequest,
    target: &TargetSnapshot,
    board: &NSPasteboard,
    wants_keys: bool,
) -> Result<(), PasteOutcome> {
    let deadline = Instant::now() + MODIFIER_RELEASE_TIMEOUT;
    let own_pid = runtime.own_pid;
    let exact_window = request.source.requires_exact_window();
    let mut settling = wants_keys && request.focus_restored;
    let mut last_target_check: Option<Instant> = None;
    loop {
        if !base_state_current(runtime, request) {
            return Err(PasteOutcome::CancelStale);
        }
        if !clipboard_count_matches(board, request.expected_change_count) {
            return Err(PasteOutcome::CancelClipboardChanged);
        }
        let front = frontmost_pid();
        let ready = front == Some(target.pid);
        let modifiers = wants_keys && keys::modifiers_held();
        let now = Instant::now();
        let can_finish = ready && !settling && !modifiers;
        if ready && !settling {
            let check_due = can_finish
                || last_target_check
                    .is_none_or(|last| now.duration_since(last) >= TARGET_WINDOW_RECHECK_INTERVAL);
            if check_due {
                validate_target(target, exact_window)?;
                last_target_check = Some(now);
            }
        } else if !ready {
            last_target_check = None;
            if !app_is_alive(target.pid) {
                return Err(PasteOutcome::CancelTargetExited);
            }
            if front.is_some_and(|pid| pid != own_pid) {
                return Err(PasteOutcome::CancelTargetChanged);
            }
            settling = wants_keys;
        }
        if can_finish {
            return Ok(());
        }
        if now >= deadline {
            if modifiers {
                return Err(PasteOutcome::CancelModifiersHeld);
            }
            return Err(PasteOutcome::CancelTargetChanged);
        }
        if ready && settling {
            // The process can become frontmost before its original window and
            // first responder are restored. Recheck everything after the delay.
            thread::sleep(FOCUS_SETTLE_DELAY);
            settling = false;
        } else {
            thread::sleep(MODIFIER_POLL_INTERVAL);
        }
    }
}

fn select_representations(capture: Capture, text_only: bool) -> Vec<Representation> {
    capture
        .representations
        .into_iter()
        .filter(|representation| !text_only || is_plain_text_uti(&representation.uti))
        .collect()
}

// Preserve history order when selecting formats. NSPasteboard consumers may
// take the first supported type, so prioritize rich formats at write time.
fn ordered_for_write(mut represented: Vec<Representation>) -> Vec<(String, Vec<u8>)> {
    represented.sort_by_key(|rep| match rep.uti.as_str() {
        UTI_RTF => 0,
        UTI_HTML => 1,
        _ => 2,
    });
    represented
        .into_iter()
        .map(|rep| (rep.uti, rep.data))
        .collect()
}

enum WriteResult {
    Written(i64),
    Cancel(PasteOutcome),
    Failed,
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

fn write_clipboard(
    runtime: &Runtime,
    request: &PasteRequest,
    represented: Vec<Representation>,
    target: Option<&TargetSnapshot>,
    board: &NSPasteboard,
) -> WriteResult {
    let owned = ordered_for_write(represented);
    if let Err(outcome) = validate_sources(runtime.history.get().map(Arc::as_ref), &request.source)
    {
        return match outcome {
            PasteOutcome::Failed => WriteResult::Failed,
            _ => WriteResult::Cancel(outcome),
        };
    }
    if let Some(target) = target {
        if let Err(outcome) =
            validate_foreground_target(target, request.source.requires_exact_window())
        {
            return WriteResult::Cancel(outcome);
        }
    }
    if matches!(request.source, PasteSource::CurrentText) {
        if let Err(outcome) = check_current_text_access(board) {
            return WriteResult::Cancel(outcome);
        }
    }
    let Some(prepared) = pasteboard::prepare_representations(owned) else {
        return WriteResult::Failed;
    };
    // Keep metadata observation serialized across prepare + writeObjects so the
    // monitor never observes a half-written pasteboard as an external copy.
    let mut coord = runtime.coord.lock();
    let clipboard_current = clipboard_count_matches(board, request.expected_change_count);
    if !base_state_current(runtime, request) {
        return WriteResult::Cancel(PasteOutcome::CancelStale);
    }
    if !clipboard_current {
        return WriteResult::Cancel(PasteOutcome::CancelClipboardChanged);
    }
    apply_pasteboard_write(&mut coord, pasteboard::write_prepared(board, prepared))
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
    fn current_clipboard_uses_only_declared_text_and_preserves_other_copies() {
        bridge::pool(|| {
            let board = NSPasteboard::pasteboardWithUniqueName();
            let write = |items| {
                let pasteboard::PasteboardWrite::Written(count) =
                    pasteboard::write_representations(&board, items)
                else {
                    panic!("named board write failed");
                };
                count
            };
            let count = write(vec![
                (UTI_HTML.into(), b"<b>rich</b>".to_vec()),
                (UTI_UTF8_PLAIN_TEXT.into(), b" 001\n".to_vec()),
            ]);
            let text = read_current_text(&board, count).unwrap();
            assert_eq!(text.uti, UTI_UTF8_PLAIN_TEXT);
            assert_eq!(text.data, b" 001\n");
            let image = write(vec![(clipmini::UTI_PNG.into(), vec![1])]);
            assert_eq!(
                read_current_text(&board, count).unwrap_err(),
                PasteOutcome::CancelClipboardChanged
            );
            assert_eq!(
                read_current_text(&board, image).unwrap_err(),
                PasteOutcome::NoPlainText
            );
            assert!(clipboard_count_matches(&board, image));
            let protected = write(vec![
                (UTI_UTF8_PLAIN_TEXT.into(), b"text".to_vec()),
                (pasteboard::SENSITIVE_TYPES[0].into(), vec![1]),
            ]);
            assert_eq!(
                read_current_text(&board, protected).unwrap_err(),
                PasteOutcome::NoPlainText
            );
            assert!(clipboard_count_matches(&board, protected));
            board.clearContents();
        });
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
    fn replay_advertises_rtf_and_html_before_plain_text() {
        let capture = capture_with(vec![
            rep(UTI_UTF8_PLAIN_TEXT, b"plain"),
            rep(UTI_HTML, b"html"),
            rep(UTI_RTF, b"rtf"),
        ]);
        let ordered = ordered_for_write(select_representations(capture, false));
        assert_eq!(
            ordered,
            vec![
                (UTI_RTF.into(), b"rtf".to_vec()),
                (UTI_HTML.into(), b"html".to_vec()),
                (UTI_UTF8_PLAIN_TEXT.into(), b"plain".to_vec()),
            ]
        );
    }

    #[test]
    fn same_pid_window_change_cancels_even_when_original_still_exists() {
        assert!(!window_identity_matches(
            Some(7),
            Some(9),
            Some(true),
            false
        ));
        assert!(window_identity_matches(Some(7), Some(7), Some(true), false));
        assert!(window_identity_matches(Some(7), None, Some(true), false));
        assert!(window_identity_matches(Some(7), None, None, false));
        assert!(!window_identity_matches(Some(7), None, Some(false), false));
        assert!(window_identity_matches(None, Some(9), Some(true), false));
    }

    #[test]
    fn sequence_copy_requires_the_original_foreground_window() {
        let mut request = PasteRequest {
            source: PasteSource::Sequence(1),
            task_generation: 1,
            capture_epoch: 1,
            expected_change_count: 1,
            text_only: false,
            copy_only: true,
            auto_paste: false,
            focus_restored: false,
            target: None,
        };
        assert!(matches!(
            checked_target(&request, false),
            Err(PasteOutcome::CancelTargetChanged)
        ));
        request.target = Some(TargetSnapshot {
            pid: 42,
            bundle_id: None,
            name: None,
            window_id: None,
            window_frame: None,
        });
        assert!(matches!(
            checked_target(&request, false),
            Err(PasteOutcome::CancelTargetChanged)
        ));
        request.target.as_mut().unwrap().window_id = Some(7);
        assert_eq!(
            checked_target(&request, false).unwrap().unwrap().window_id,
            Some(7)
        );
        assert!(window_identity_matches(Some(7), Some(7), None, true));
        assert!(!window_identity_matches(Some(7), Some(9), Some(true), true));
        assert!(!window_identity_matches(Some(7), None, Some(true), true));
        assert!(!window_identity_matches(None, None, None, true));

        request.source = PasteSource::History(1);
        assert!(checked_target(&request, false).unwrap().is_none());
    }

    #[test]
    fn rechecking_sources_catches_expiration_after_loading() {
        let path = std::env::temp_dir().join(format!(
            "clipmini-paste-sources-{}-{}.db",
            std::process::id(),
            now_millis()
        ));
        let history = clipmini::History::open(&path, [0; 32]).unwrap();
        let mut capture = capture_with(vec![rep(UTI_UTF8_PLAIN_TEXT, b"source")]);
        capture.created_at = now_millis();
        let id = history
            .save(capture, &clipmini::Retention::default(), 1, &1.into())
            .unwrap()
            .unwrap();
        assert!(history.load(id).unwrap().is_some());
        let sources = [
            PasteSource::History(id),
            PasteSource::Sequence(id),
            PasteSource::Selection(vec![id], "selected text".into()),
        ];
        for source in &sources {
            assert_eq!(validate_sources(Some(&history), source), Ok(()));
        }
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute("UPDATE entries SET created_at = 0 WHERE id = ?1", [id])
            .unwrap();
        for source in &sources {
            assert_eq!(
                validate_sources(Some(&history), source),
                Err(PasteOutcome::CancelStale)
            );
            assert_eq!(validate_sources(None, source), Err(PasteOutcome::Failed));
        }
        drop(history);
        std::fs::remove_file(path).unwrap();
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
            nonactivating_panel_key: false,
            self_write: None,
            skip_once: None,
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
        assert!(target_window_available(&target, false));
    }
}
