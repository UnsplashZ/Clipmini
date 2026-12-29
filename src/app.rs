//! Application state: threads, history lifecycle, menu/panel coordination and
//! focus-aware clipboard replay. All AppKit work stays on the main thread.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::ptr::NonNull;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use block2::RcBlock;
use clipmini::constants::THUMBNAIL_CACHE_BYTES;
use clipmini::{
    is_image_uti, is_plain_text_uti, Capture, EntryKind, EntrySummary, History, Retention,
};
use global_hotkey::hotkey::HotKey;
#[cfg(not(test))]
use global_hotkey::GlobalHotKeyManager;
use global_hotkey::{GlobalHotKeyEvent, HotKeyState};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::AllocAnyThread;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSApplication, NSEvent,
    NSEventMask, NSEventModifierFlags, NSEventTrackingRunLoopMode, NSEventType, NSImage,
    NSModalResponseOK, NSOpenPanel, NSPasteboard, NSWindow,
};
use objc2_foundation::{
    NSOperationQueue, NSRunLoop, NSRunLoopCommonModes, NSSize, NSString, NSTimer,
};
#[cfg(test)]
use settings_tests::TestHotKeyManager as GlobalHotKeyManager;

use crate::clipboard;
use crate::config::{
    parse_excluded_file_types, parse_history_byte_limit, CaptureProblem, ClipboardAccess,
    FeedbackKind, FrontmostApp, HistoryAction, OcrOutcome, PasteOutcome, PreviewBody, PreviewKind,
    RowModel, Settings, Shortcut, SizedImage, StorageFailure, TargetSnapshot, Thumbnail, UiEvent,
    HISTORY_DB_FILE, MENU_FEEDBACK_DURATION, MODIFIER_POLL_INTERVAL, PANEL_BOTTOM_MARGIN,
    PANEL_SIDE_MARGIN, PANEL_TOP_MARGIN, SNAPSHOT_LIMIT, STATUS_TRANSIENT_DURATION,
};
use crate::macos::{
    defaults, hotkey, image, keychain, keys, login, ocr, pasteboard, screen, system, text_input,
    window,
};
use crate::paste::{self, PasteRequest, PasteSource};
use crate::ui::about::updates;
use crate::ui::actions::Actions;
use crate::ui::ocr::OcrWindow;
use crate::ui::onboarding::OnboardingWindow;
use crate::ui::panel::Panel;
use crate::ui::settings::SettingsWindow;
use crate::ui::strings::Strings;
use crate::ui::Ui;

mod commands;
mod feedback;
mod filters;
mod privacy;
mod sequence;
mod undo;

use feedback::Recovery;

use clipmini::history::SearchResult;
use commands::{Commands, Presentation};
use filters::Filters;
use sequence::Sequence;

/// Serialized metadata coordination between the capture monitor, clipboard
/// replay and the panel's own actions.
pub struct ClipboardCoord {
    inner: Mutex<CoordInner>,
}

pub struct CoordInner {
    pub last_seen: i64,
    pub nonactivating_panel_key: bool,
    pub self_write: Option<i64>,
    pub skip_once: Option<Sender<UiEvent>>,
    pub baseline_generation: u64,
}

impl CoordInner {
    fn reset_baseline(&mut self, count: Option<i64>) {
        if let Some(count) = count {
            self.last_seen = count;
        }
        self.self_write = None;
        self.baseline_generation = self.baseline_generation.wrapping_add(1);
    }
}

impl ClipboardCoord {
    fn new(initial_count: i64) -> Self {
        Self {
            inner: Mutex::new(CoordInner {
                last_seen: initial_count,
                nonactivating_panel_key: false,
                self_write: None,
                skip_once: None,
                baseline_generation: 0,
            }),
        }
    }

    pub fn lock(&self) -> std::sync::MutexGuard<'_, CoordInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Shared state used by the main thread, capture worker, paste worker, storage
/// writer and system observers. The selected pasteboard is stored by name so
/// this state remains Send + Sync; the actual NSPasteboard is resolved on the
/// current thread at each access.
pub struct Runtime {
    pub settings: RwLock<Settings>,
    pub access: AtomicU8,
    pub paused: AtomicBool,
    pub locked: AtomicBool,
    pub session_active: AtomicBool,
    pub secure_input: AtomicBool,
    pub storage_ready: AtomicBool,
    pub storage_failed: AtomicBool,
    pub epoch: AtomicU64,
    pub paste_serial: AtomicU64,
    pub search_token: AtomicU64,
    pub search_version: AtomicU64,
    pub thumbnail_generation: AtomicU64,
    pub ocr_generation: AtomicU64,
    pub ocr_cancel: ocr::OcrCancel,
    undo_generation: AtomicU64,
    pub capture_busy: AtomicBool,
    pub capture_serial: AtomicU64,
    pub capture_serial_last: AtomicU64,
    pub capture_started_ms: AtomicU64,
    pub frontmost: RwLock<Option<FrontmostApp>>,
    pub target: RwLock<Option<TargetSnapshot>>,
    pub coord: ClipboardCoord,
    pub capture_queue: clipboard::CaptureQueue,
    board_name: Option<String>,
    pub ui: Sender<UiEvent>,
    pub history: OnceLock<Arc<History>>,
    database_path: OnceLock<PathBuf>,
    pub writer: OnceLock<Sender<WriterMsg>>,
    pub own_pid: i32,
    pub own_bundle: Option<String>,
    ui_wakeup_pending: AtomicBool,
}

impl Runtime {
    fn new(
        settings: Settings,
        access: ClipboardAccess,
        board_name: Option<String>,
        ui: Sender<UiEvent>,
        initial_count: i64,
    ) -> Self {
        Self {
            settings: RwLock::new(settings),
            access: AtomicU8::new(access.atomic_value()),
            paused: AtomicBool::new(false),
            locked: AtomicBool::new(false),
            session_active: AtomicBool::new(true),
            secure_input: AtomicBool::new(system::secure_input_enabled()),
            storage_ready: AtomicBool::new(false),
            storage_failed: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            paste_serial: AtomicU64::new(0),
            search_token: AtomicU64::new(0),
            search_version: AtomicU64::new(0),
            thumbnail_generation: AtomicU64::new(0),
            ocr_generation: AtomicU64::new(0),
            ocr_cancel: ocr::OcrCancel::default(),
            undo_generation: AtomicU64::new(0),
            capture_busy: AtomicBool::new(false),
            capture_serial: AtomicU64::new(0),
            capture_serial_last: AtomicU64::new(0),
            capture_started_ms: AtomicU64::new(0),
            frontmost: RwLock::new(None),
            target: RwLock::new(None),
            coord: ClipboardCoord::new(initial_count),
            capture_queue: clipboard::CaptureQueue::new(),
            board_name,
            ui,
            history: OnceLock::new(),
            database_path: OnceLock::new(),
            writer: OnceLock::new(),
            own_pid: system::own_pid(),
            own_bundle: system::own_bundle_id(),
            ui_wakeup_pending: AtomicBool::new(false),
        }
    }

    pub fn access(&self) -> ClipboardAccess {
        ClipboardAccess::from_atomic(self.access.load(Ordering::SeqCst))
    }

    /// The process-wide clipboard input, resolved on the calling thread.
    /// Production and the isolated harness resolve the same name once at
    /// startup; every monitor, capture and replay path uses this board.
    /// `None` is the general pasteboard.
    pub fn board(&self) -> Retained<NSPasteboard> {
        match &self.board_name {
            Some(name) => pasteboard::named_board(name),
            None => pasteboard::general_board(),
        }
    }

    /// State gate for reads from a selected board. General and named boards
    /// have different system access defaults, so the caller passes the board's
    /// real access behavior instead of assuming the general board's state.
    pub fn capture_gate_open_for(&self, access: ClipboardAccess) -> bool {
        self.storage_ready.load(Ordering::SeqCst)
            && !self.storage_failed.load(Ordering::SeqCst)
            && self.session_active.load(Ordering::SeqCst)
            && !self.paused.load(Ordering::SeqCst)
            && !self.locked.load(Ordering::SeqCst)
            && !self.secure_input.load(Ordering::SeqCst)
            && access.allows_automatic_capture()
    }

    /// Baseline the current selected board. Used when a state or policy change
    /// can happen without the monitor observing a closed gate. The count is
    /// read under the same lock that serializes monitor observation, so a copy
    /// completed before this boundary is excluded and one after it remains
    /// eligible.
    pub fn reset_clipboard_baseline_current(&self) {
        // Storage startup establishes the first live baseline. Settings can
        // change before then, when the pasteboard may still be unavailable.
        let board = self
            .storage_ready
            .load(Ordering::SeqCst)
            .then(|| self.board());
        let mut coord = self.coord.lock();
        self.epoch.fetch_add(1, Ordering::SeqCst);
        coord.reset_baseline(board.as_deref().and_then(pasteboard::change_count));
    }

    /// Pause/resume and baseline in one coordination boundary so copies made
    /// while paused cannot be captured after a fast resume.
    pub fn set_paused_and_reset_baseline_current(&self, paused: bool) {
        let board = self.board();
        let mut coord = self.coord.lock();
        self.apply_pause(&mut coord, paused, pasteboard::change_count(&board));
        drop(coord);
        self.capture_queue.wake_monitor();
    }

    fn apply_pause(&self, coord: &mut CoordInner, paused: bool, count: Option<i64>) {
        self.paused.store(paused, Ordering::SeqCst);
        // Pausing already invalidated all captures. Resuming must preserve a
        // paste started during the pause, which shares the capture epoch.
        if paused {
            self.epoch.fetch_add(1, Ordering::SeqCst);
        }
        coord.skip_once = None;
        coord.reset_baseline(count);
    }

    /// Only the production general board may synthesize ordinary paste keys.
    /// Named-board injection is copy-only so a test write can never be pasted
    /// into an application reading the daily general board.
    pub fn allows_auto_paste(&self) -> bool {
        self.board_name.is_none()
    }

    pub fn next_paste_serial(&self) -> u64 {
        self.paste_serial.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn cancel_paste_tasks(&self) {
        self.paste_serial.fetch_add(1, Ordering::SeqCst);
    }

    pub fn history(&self) -> Option<Arc<History>> {
        self.history.get().cloned()
    }

    fn retention(&self) -> Retention {
        self.settings
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retention
    }

    fn stop_writer(&self) {
        let Some(writer) = self.writer.get() else {
            return;
        };
        self.storage_ready.store(false, Ordering::SeqCst);
        let (ack, done) = mpsc::channel();
        if writer.send(WriterMsg::Shutdown(ack)).is_ok() {
            let _ = done.recv();
        }
    }
}

/// Serialized writes. The writer never touches AppKit and never runs on the
/// main thread.
pub enum WriterMsg {
    Save {
        capture: Capture,
        expected_epoch: u64,
        ack: Sender<()>,
    },
    Apply(HistoryAction),
    UndoDelete {
        id: i64,
        generation: u64,
    },
    TruncateWal,
    Shutdown(Sender<()>),
}

/// One latest-query slot. A newer query replaces an older pending one; the
/// active query notices the token change and stops at its next boundary.
struct SearchJob {
    token: u64,
    version: u64,
    query: String,
    max_id: Option<i64>,
    filter: filters::FilterSnapshot,
    source_names: Arc<HashMap<String, String>>,
}

fn filtered_summaries(
    history: &[EntrySummary],
    filter: &filters::FilterSnapshot,
) -> Vec<SearchResult> {
    history
        .iter()
        .filter(|row| filter.matches(row))
        .cloned()
        .map(|summary| SearchResult { summary, hit: None })
        .collect()
}

struct SearchQueue {
    pending: Mutex<Option<SearchJob>>,
    ready: Condvar,
}

impl SearchQueue {
    fn new() -> Self {
        Self {
            pending: Mutex::new(None),
            ready: Condvar::new(),
        }
    }

    fn push(&self, job: SearchJob) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *pending = Some(job);
        self.ready.notify_one();
    }

    fn clear_pending(&self) {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }

    fn pop(&self) -> Option<SearchJob> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(job) = pending.take() {
                return Some(job);
            }
            pending = self
                .ready
                .wait(pending)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

impl PasteOutcome {
    fn feedback(self, strings: Strings) -> (FeedbackKind, Option<&'static str>) {
        let warning = match self {
            Self::AutoPasted(_) => return (FeedbackKind::Success, None),
            Self::CopiedForManualPaste(_) => {
                return (FeedbackKind::Success, Some(strings.paste_copied()));
            }
            Self::CancelTargetChanged => strings.paste_target_changed(),
            Self::CancelTargetExited => strings.paste_target_exited(),
            Self::CancelClipboardChanged => strings.paste_clipboard_changed(),
            Self::CancelModifiersHeld => strings.paste_modifiers_held(),
            Self::NoPlainText => strings.t(
                "剪贴板中没有可用的纯文本",
                "No available plain text on the clipboard",
            ),
            Self::SecureInput => strings.secure_input(),
            Self::ClipboardDenied => {
                strings.t("请先允许读取剪贴板", "Allow clipboard access first")
            }
            Self::CancelStale => strings.paste_stale(),
            Self::Failed => strings.paste_failed(),
        };
        (FeedbackKind::Warning, Some(warning))
    }
}

impl CaptureProblem {
    fn feedback(self, strings: Strings) -> (FeedbackKind, &'static str) {
        let text = match self {
            Self::TooLarge => strings.capture_too_large(),
            Self::ReadFailed => strings.capture_read_failed(),
        };
        (FeedbackKind::Warning, text)
    }
}

#[derive(Clone, Copy)]
struct RetentionProposal {
    token: u64,
    retention: Retention,
    max_entry_mib: u32,
    mode: crate::config::TableMode,
    previous: Retention,
    capacity_lowered: bool,
}

#[derive(Clone, Copy)]
struct OcrTransfer {
    generation: u64,
    serial: u64,
    copy_only: bool,
}

pub(crate) const PASTE_DIGITS: [u32; 10] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 0];

fn paste_shortcut_index(key: &str, row_count: usize) -> Option<usize> {
    if key.len() != 1 {
        return None;
    }
    let digit = key.chars().next()?.to_digit(10)?;
    PASTE_DIGITS
        .iter()
        .take(row_count)
        .position(|&value| value == digit)
}

fn paste_shortcut_key_code(key_code: u16, row_count: usize) -> Option<usize> {
    let digit = match key_code {
        18 => 1,
        19 => 2,
        20 => 3,
        21 => 4,
        23 => 5,
        22 => 6,
        26 => 7,
        28 => 8,
        25 => 9,
        29 => 0,
        _ => return None,
    };
    PASTE_DIGITS
        .iter()
        .take(row_count)
        .position(|&value| value == digit)
}

fn paste_shortcut_index_for_event(event: &NSEvent, row_count: usize) -> Option<usize> {
    event
        .charactersIgnoringModifiers()
        .and_then(|chars| paste_shortcut_index(&chars.to_string(), row_count))
        .or_else(|| paste_shortcut_key_code(event.keyCode(), row_count))
}

struct ShortcutBinding {
    key: Cell<Option<HotKey>>,
    registered: Cell<bool>,
    down: Cell<bool>,
}

impl ShortcutBinding {
    fn registered_key(&self) -> Option<HotKey> {
        self.key.get().filter(|_| self.registered.get())
    }
}

const THUMBNAIL_QUEUE_LIMIT: usize = 32;

#[derive(Clone, Copy)]
struct ThumbnailJob {
    id: i64,
    generation: u64,
}

#[derive(Default)]
struct PendingImages {
    rows: VecDeque<ThumbnailJob>,
    preview: Option<(ThumbnailJob, PreviewRequest)>,
}

struct PreviewRequest {
    request: u64,
    kind: PreviewKind,
}

struct ThumbnailQueue {
    pending: Mutex<PendingImages>,
    ready: Condvar,
}

impl ThumbnailQueue {
    fn new() -> Self {
        Self {
            pending: Mutex::default(),
            ready: Condvar::new(),
        }
    }

    /// Queues one visible image id. Duplicate ids are ignored; the queue stays
    /// bounded so fast scrolling cannot accumulate payload work.
    fn push(&self, job: ThumbnailJob) -> bool {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if pending.rows.iter().any(|queued| queued.id == job.id) {
            return true;
        }
        if pending.rows.len() >= THUMBNAIL_QUEUE_LIMIT {
            return false;
        }
        pending.rows.push_back(job);
        self.ready.notify_one();
        true
    }

    fn preview(&self, job: ThumbnailJob, request: PreviewRequest) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .preview = Some((job, request));
        self.ready.notify_one();
    }

    fn clear(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.rows.clear();
        pending.preview = None;
    }

    fn pop(&self) -> (ThumbnailJob, Option<PreviewRequest>) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some((job, request)) = pending.preview.take() {
                return (job, Some(request));
            }
            if let Some(job) = pending.rows.pop_front() {
                return (job, None);
            }
            pending = self
                .ready
                .wait(pending)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

type PreviewImage = objc2_core_foundation::CFRetained<objc2_core_graphics::CGImage>;

struct OcrJob {
    id: i64,
    generation: u64,
    selection: Option<PreviewImage>,
}

struct OcrQueue {
    pending: Mutex<Option<OcrJob>>,
    ready: Condvar,
}

impl OcrQueue {
    fn new() -> Self {
        Self {
            pending: Mutex::new(None),
            ready: Condvar::new(),
        }
    }

    fn push(&self, job: OcrJob) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *pending = Some(job);
        self.ready.notify_one();
    }

    fn clear_pending(&self) {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }

    fn pop(&self) -> Option<OcrJob> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(job) = pending.take() {
                return Some(job);
            }
            pending = self
                .ready
                .wait(pending)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

struct ThumbnailEntry<T> {
    image: T,
    decoded_bytes: usize,
}

/// Bounded in-memory thumbnail cache. Only decoded thumbnails live here; the
/// full decrypted image body is dropped by the worker immediately. `insert`
/// returns every id it evicted so the panel can drop the same row references.
struct ThumbnailCache<T = Thumbnail> {
    entries: HashMap<i64, ThumbnailEntry<T>>,
    order: VecDeque<i64>,
    bytes: usize,
}

impl<T> Default for ThumbnailCache<T> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
        }
    }
}

impl<T: Clone> ThumbnailCache<T> {
    fn get(&mut self, id: i64) -> Option<T> {
        let image = self.entries.get(&id)?.image.clone();
        if self.order.back() != Some(&id) {
            self.order.retain(|queued| *queued != id);
            self.order.push_back(id);
        }
        Some(image)
    }
}

impl<T> ThumbnailCache<T> {
    fn remove(&mut self, id: i64) {
        if let Some(entry) = self.entries.remove(&id) {
            self.bytes = self.bytes.saturating_sub(entry.decoded_bytes);
        }
        self.order.retain(|queued| *queued != id);
    }

    fn insert(&mut self, id: i64, image: T, decoded_bytes: usize) -> Vec<i64> {
        self.remove(id);
        let decoded_bytes = decoded_bytes.min(THUMBNAIL_CACHE_BYTES);
        self.entries.insert(
            id,
            ThumbnailEntry {
                image,
                decoded_bytes,
            },
        );
        self.order.push_back(id);
        self.bytes = self.bytes.saturating_add(decoded_bytes);
        let mut evicted = Vec::new();
        while self.bytes > THUMBNAIL_CACHE_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                evicted.extend(self.entries.keys().copied());
                self.entries.clear();
                self.order.clear();
                self.bytes = 0;
                break;
            };
            if oldest == id && self.entries.len() == 1 {
                self.order.push_front(id);
                break;
            }
            if let Some(entry) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(entry.decoded_bytes);
                evicted.push(oldest);
            }
        }
        evicted
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }
}

fn spawn_search_worker(
    runtime: Arc<Runtime>,
    history: Arc<History>,
    queue: Arc<SearchQueue>,
    ui: Sender<UiEvent>,
) -> bool {
    thread::Builder::new()
        .name("clipmini-search".into())
        .spawn(move || {
            while let Some(job) = queue.pop() {
                let query = job.query.clone();
                let filter = job.filter.clone();
                let result = history.search_in_snapshot(
                    SNAPSHOT_LIMIT,
                    job.max_id,
                    false,
                    |_| (query, move |row| filter.matches(row)),
                    Some(&mut |bundle| {
                        job.source_names
                            .get(bundle)
                            .filter(|name| name.as_str() != bundle)
                            .cloned()
                    }),
                    || {
                        runtime.search_token.load(Ordering::SeqCst) == job.token
                            && runtime.search_version.load(Ordering::SeqCst) == job.version
                    },
                );
                let rows = match result {
                    Ok(Some(snapshot)) => Ok(snapshot.rows),
                    Ok(None) => continue,
                    Err(_) => Err(()),
                };
                let _ = ui.send(UiEvent::SearchResults {
                    token: job.token,
                    version: job.version,
                    query: job.query,
                    rows,
                });
                on_main(&runtime, App::tick);
            }
        })
        .is_ok()
}

pub(crate) const PLAIN_TEXT_UTIS: &[&str] = &[
    clipmini::UTI_UTF8_PLAIN_TEXT,
    clipmini::UTI_UTF16_PLAIN_TEXT,
    clipmini::UTI_UTF16_EXTERNAL_PLAIN_TEXT,
    clipmini::UTI_PLAIN_TEXT,
    clipmini::UTI_NS_STRING_PBOARD_TYPE,
];
pub(crate) const IMAGE_UTIS: &[&str] = &[clipmini::UTI_PNG, clipmini::UTI_TIFF];

fn spawn_thumbnail_worker(
    runtime: Arc<Runtime>,
    history: Arc<History>,
    queue: Arc<ThumbnailQueue>,
    ui: Sender<UiEvent>,
) -> bool {
    thread::Builder::new()
        .name("clipmini-thumbnail".into())
        .spawn(move || loop {
            let keep_going = crate::macos::bridge::pool(|| {
                let (ThumbnailJob { id, generation }, preview) = queue.pop();
                if runtime.thumbnail_generation.load(Ordering::SeqCst) != generation {
                    return true;
                }
                let text = matches!(preview.as_ref().map(|p| p.kind), Some(PreviewKind::Text));
                let utis = if text { PLAIN_TEXT_UTIS } else { IMAGE_UTIS };
                let representation = history
                    .load_first_matching(id, utis)
                    .ok()
                    .flatten()
                    .and_then(|capture| capture.representations.into_iter().next());
                let event = match preview {
                    Some(PreviewRequest { request, kind }) => UiEvent::PreviewReady {
                        id,
                        generation,
                        request,
                        body: representation.and_then(|rep| match kind {
                            PreviewKind::Hover {
                                width_px,
                                height_px,
                            } => image::hover_preview(rep.data, width_px, height_px)
                                .map(PreviewBody::Image),
                            PreviewKind::Image => {
                                image::expanded_preview(rep.data).map(PreviewBody::Image)
                            }
                            PreviewKind::Text => {
                                Some(PreviewBody::Text(crate::ui::reading::decode_text(rep)))
                            }
                        }),
                    },
                    None => {
                        let thumbnail =
                            representation.and_then(|rep| image::thumbnail_cgimage(rep.data));
                        if let Some(thumbnail) = thumbnail {
                            if runtime.thumbnail_generation.load(Ordering::SeqCst) == generation {
                                on_main(&runtime, move |app| {
                                    app.handle_thumbnail_ready(id, generation, &thumbnail)
                                });
                            }
                            return true;
                        }
                        UiEvent::ThumbnailFailed { id, generation }
                    }
                };
                if runtime.thumbnail_generation.load(Ordering::SeqCst) == generation {
                    if ui.send(event).is_err() {
                        return false;
                    }
                    wake_ui(&runtime);
                }
                true
            });
            if !keep_going {
                break;
            }
        })
        .is_ok()
}

fn spawn_ocr_worker(
    runtime: Arc<Runtime>,
    history: Arc<History>,
    queue: Arc<OcrQueue>,
    ui: Sender<UiEvent>,
    prefer_chinese: bool,
) -> bool {
    thread::Builder::new()
        .name("clipmini-ocr".into())
        .spawn(move || {
            while let Some(job) = queue.pop() {
                if runtime.ocr_generation.load(Ordering::SeqCst) != job.generation {
                    continue;
                }
                let current = || runtime.ocr_generation.load(Ordering::SeqCst) == job.generation;
                let result = if let Some(selection) = job.selection {
                    ocr::recognize_cgimage(selection, prefer_chinese, &runtime.ocr_cancel, current)
                } else {
                    match history.load_first_matching(job.id, IMAGE_UTIS) {
                        Ok(Some(capture)) => capture
                            .representations
                            .into_iter()
                            .next()
                            .ok_or(ocr::OcrError::Image)
                            .and_then(|rep| {
                                ocr::recognize(
                                    rep.data,
                                    prefer_chinese,
                                    &runtime.ocr_cancel,
                                    current,
                                )
                            }),
                        Ok(None) => Ok(None),
                        Err(_) => Err(ocr::OcrError::Image),
                    }
                };
                if !current() {
                    continue;
                }
                let outcome = match result {
                    Ok(Some(text)) if text.trim().is_empty() => OcrOutcome::NoText,
                    Ok(Some(text)) => OcrOutcome::Text(text),
                    Ok(None) => OcrOutcome::Canceled,
                    Err(ocr::OcrError::Image) => OcrOutcome::ImageError,
                    Err(ocr::OcrError::Recognition(detail)) => OcrOutcome::RecognitionError(detail),
                };
                let outcome = match history.exists(job.id) {
                    Ok(true) => outcome,
                    Ok(false) => OcrOutcome::Canceled,
                    Err(_) => OcrOutcome::HistoryError,
                };
                let _ = ui.send(UiEvent::OcrFinished {
                    id: job.id,
                    generation: job.generation,
                    outcome,
                });
                wake_ui(&runtime);
            }
        })
        .is_ok()
}

#[derive(Clone, Copy)]
struct SummaryRequest {
    token: u64,
    apply_on_open: bool,
    version: u64,
    open_token: u64,
    requested_limit: usize,
}

enum PendingSearchView {
    History,
    Results {
        token: u64,
        version: u64,
        rows: Vec<SearchResult>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SummaryResultState {
    Ignore,
    Stale,
    Current,
}

fn summary_result_state(
    request: Option<&SummaryRequest>,
    token: u64,
    current_version: u64,
) -> SummaryResultState {
    let Some(request) = request else {
        return SummaryResultState::Ignore;
    };
    if request.token != token {
        SummaryResultState::Ignore
    } else if request.version != current_version {
        SummaryResultState::Stale
    } else {
        SummaryResultState::Current
    }
}

const STARTUP_ACTIVATION_GRACE: Duration = Duration::from_millis(300);

const IDLE_MIN_INTERVAL: Duration = Duration::from_millis(50);
const IDLE_MAX_INTERVAL: Duration = Duration::from_secs(60);
const UNDO_POLL_INTERVAL: Duration = Duration::from_millis(500);
const UPDATE_STARTUP_DELAY_MS: i64 = 30_000;
const UPDATE_ENABLE_DELAY_MS: i64 = 5_000;
const UPDATE_INTERVAL_MS: i64 = 24 * 60 * 60 * 1000;
const UPDATE_RETRY_MS: i64 = 12 * 60 * 60 * 1000;

fn next_auto_check_time_ms(
    now_ms: i64,
    last_check_ms: Option<i64>,
    next_check_ms: Option<i64>,
) -> i64 {
    let earliest = now_ms.saturating_add(UPDATE_STARTUP_DELAY_MS);
    let max_due = now_ms.saturating_add(UPDATE_INTERVAL_MS);
    let from_last = match last_check_ms {
        Some(last) if now_ms.saturating_sub(last) < UPDATE_INTERVAL_MS => {
            last.saturating_add(UPDATE_INTERVAL_MS).min(max_due)
        }
        _ => earliest,
    };
    let from_next = next_check_ms.map_or(earliest, |due| due.min(max_due));
    earliest.max(from_last).max(from_next)
}

thread_local! {
    static MAIN_APP: RefCell<Weak<App>> = const { RefCell::new(Weak::new()) };
}

pub(crate) fn wake_ui(runtime: &Arc<Runtime>) {
    if !runtime.ui_wakeup_pending.swap(true, Ordering::AcqRel) {
        on_main(runtime, App::tick);
    }
}

fn on_main(runtime: &Arc<Runtime>, deliver: impl Fn(&App) + Send + 'static) {
    let owner = Arc::downgrade(runtime);
    let block = RcBlock::new(move || {
        let app = MAIN_APP.with(|slot| slot.borrow().upgrade());
        if let Some(app) = app.filter(|app| owner.as_ptr() == Arc::as_ptr(&app.runtime)) {
            deliver(&app);
        }
    });
    // Only Send data crosses threads. AppKit and the weak App stay on the main queue.
    unsafe { NSOperationQueue::mainQueue().addOperationWithBlock(&block) };
}

struct ActivityGuard<'a> {
    active: &'a Cell<bool>,
    previous: bool,
}

impl<'a> ActivityGuard<'a> {
    fn enter(active: &'a Cell<bool>) -> Self {
        Self {
            active,
            previous: active.replace(true),
        }
    }
}

impl Drop for ActivityGuard<'_> {
    fn drop(&mut self) {
        self.active.set(self.previous);
    }
}

pub struct App {
    mtm: MainThreadMarker,
    weak: Weak<App>,
    commands: Commands,
    filters: RefCell<Filters>,
    sequence: RefCell<Option<Sequence>>,
    pause_until: Cell<Option<i64>>,
    pause_status: RefCell<Option<String>>,
    storage_failure: Cell<Option<StorageFailure>>,
    injected_history: Option<Arc<History>>,
    auto_check_updates: Cell<bool>,
    update_check_in_flight: Cell<bool>,
    next_update_check_ms: Cell<Option<i64>>,
    latest_releases: RefCell<Option<updates::Releases>>,
    pub ui: Ui,
    actions: Retained<Actions>,
    pub runtime: Arc<Runtime>,
    ui_rx: RefCell<Receiver<UiEvent>>,
    ui_tx: Sender<UiEvent>,
    hotkey_manager: RefCell<Option<GlobalHotKeyManager>>,
    bindings: [ShortcutBinding; Shortcut::ALL.len()],
    hotkey_recording: Cell<Option<Shortcut>>,
    hide_previews: Cell<bool>,
    command_held: Cell<bool>,
    local_monitor: RefCell<Option<Retained<AnyObject>>>,
    timer: RefCell<Option<Retained<NSTimer>>>,
    timer_repeating: Cell<bool>,
    range_confirm_token: Cell<u64>,
    retention_confirm_token: Cell<u64>,
    modal_or_menu_active: Cell<bool>,
    ticking: Cell<bool>,
    hotkeys: RefCell<VecDeque<GlobalHotKeyEvent>>,
    feedback_until: Cell<Option<Instant>>,
    errors: RefCell<Vec<(Recovery, String)>>,
    observers: RefCell<Option<system::SystemObservers>>,
    seen_onboarding: Cell<bool>,
    authorizing: Cell<bool>,
    summary_token: Cell<u64>,
    history_version: Cell<u64>,
    summary_request: Cell<Option<SummaryRequest>>,
    snapshot: RefCell<Vec<EntrySummary>>,
    snapshot_bound: Cell<Option<i64>>,
    snapshot_sources: RefCell<Vec<String>>,
    snapshot_full_window: Cell<bool>,
    fixed_history: RefCell<Vec<EntrySummary>>,
    fixed_bound: Cell<Option<i64>>,
    fixed_sources: RefCell<Vec<String>>,
    snapshot_ready: Cell<bool>,
    snapshot_dirty: Cell<bool>,
    summary_failed: Cell<bool>,
    search_queue: RefCell<Option<Arc<SearchQueue>>>,
    search_active: Cell<bool>,
    search_pending: Cell<bool>,
    search_failed: Cell<bool>,
    search_query: RefCell<String>,
    search_results: RefCell<Option<Vec<SearchResult>>>,
    // Search jobs share the cache snapshot until a new bundle is encountered.
    app_names: RefCell<Arc<HashMap<String, String>>>,
    pending_search_view: RefCell<Option<PendingSearchView>>,
    thumbnail_queue: RefCell<Option<Arc<ThumbnailQueue>>>,
    thumbnail_cache: RefCell<ThumbnailCache>,
    thumbnail_pending: RefCell<HashSet<i64>>,
    ocr_queue: RefCell<Option<Arc<OcrQueue>>>,
    ocr_source: Cell<Option<i64>>,
    ocr_transfer: Cell<Option<OcrTransfer>>,
    ocr_copied_until: Cell<Option<Instant>>,
    ocr_target: RefCell<Option<TargetSnapshot>>,
    usage: Cell<Option<(usize, u64, Option<u64>)>>,
    next_expiration: Cell<Option<i64>>,
    usage_loading: Cell<bool>,
    usage_token: Cell<u64>,
    open_token: Cell<u64>,
    panel_open_since: Cell<Option<Instant>>,
    release_panel_at: Cell<Option<Instant>>,
    panel_return_window: Cell<Option<Retained<NSWindow>>>,
    system_settings_origin: Cell<Option<Retained<NSWindow>>>,
    transient: RefCell<Option<(String, Instant)>>,
    last_status: RefCell<Option<String>>,
    slow_shown: Cell<bool>,
    undo: Cell<Option<(i64, u64)>>,
    restored_ids: RefCell<HashSet<i64>>,
    pending_deletes: RefCell<HashSet<i64>>,
    clear_pending: Cell<bool>,
}

impl App {
    pub fn new(mtm: MainThreadMarker) -> Rc<Self> {
        let settings = defaults::load_settings();
        let access = system::pasteboard_access();
        Self::new_with(mtm, settings, access, None, None)
    }

    /// Builds the application with explicit settings, an optional already open
    /// history store and an optional pasteboard. A temporary store and a unique
    /// named board let the acceptance harness run the real panel and event loop
    /// without reading or writing the daily keychain, database or clipboard.
    pub fn new_with(
        mtm: MainThreadMarker,
        settings: Settings,
        access: ClipboardAccess,
        history: Option<Arc<History>>,
        board: Option<Retained<NSPasteboard>>,
    ) -> Rc<Self> {
        let board_name = board.map(|board| board.name().to_string());
        let initial_board = match &board_name {
            Some(name) => pasteboard::named_board(name),
            None => pasteboard::general_board(),
        };
        let initial_count = pasteboard::change_count(&initial_board).unwrap_or(0);
        Self::with_clipboard_baseline(mtm, settings, access, history, board_name, initial_count)
    }

    fn with_clipboard_baseline(
        mtm: MainThreadMarker,
        settings: Settings,
        access: ClipboardAccess,
        history: Option<Arc<History>>,
        board_name: Option<String>,
        initial_count: i64,
    ) -> Rc<Self> {
        let strings = Strings::new(defaults::preferred_language_is_chinese());
        let (ui_tx, ui_rx) = mpsc::channel();
        let seen_onboarding = settings.has_seen_onboarding;
        let bindings = Shortcut::ALL.map(|action| ShortcutBinding {
            key: Cell::new(settings.shortcut(action)),
            registered: Cell::new(false),
            down: Cell::new(false),
        });
        let runtime = Arc::new(Runtime::new(
            settings,
            access,
            board_name,
            ui_tx.clone(),
            initial_count,
        ));
        if let Some(history) = &history {
            if let Err(error) = install_history(&runtime, Arc::clone(history)) {
                fail_storage(&runtime, error);
            }
        }

        Rc::new_cyclic(|weak| {
            let actions = Actions::new(mtm, weak.clone());
            let ui = Ui::new(mtm, &actions, strings);
            Self {
                mtm,
                weak: weak.clone(),
                commands: Commands::default(),
                filters: RefCell::default(),
                sequence: RefCell::default(),
                pause_until: Cell::new(None),
                pause_status: RefCell::default(),
                storage_failure: Cell::new(None),
                injected_history: history,
                auto_check_updates: Cell::new(false),
                update_check_in_flight: Cell::new(false),
                next_update_check_ms: Cell::new(None),
                latest_releases: RefCell::default(),
                ui,
                actions,
                runtime,
                ui_rx: RefCell::new(ui_rx),
                ui_tx,
                hotkey_manager: RefCell::new(None),
                bindings,
                hotkey_recording: Cell::new(None),
                hide_previews: Cell::new(false),
                command_held: Cell::new(false),
                local_monitor: RefCell::new(None),
                timer: RefCell::default(),
                timer_repeating: Cell::new(false),
                range_confirm_token: Cell::new(0),
                retention_confirm_token: Cell::new(0),
                modal_or_menu_active: Cell::new(false),
                ticking: Cell::new(false),
                hotkeys: RefCell::default(),
                feedback_until: Cell::new(None),
                errors: RefCell::default(),
                observers: RefCell::new(None),
                seen_onboarding: Cell::new(seen_onboarding),
                authorizing: Cell::new(false),
                summary_token: Cell::new(0),
                history_version: Cell::new(0),
                summary_request: Cell::new(None),
                snapshot: RefCell::new(Vec::new()),
                snapshot_bound: Cell::new(None),
                snapshot_sources: RefCell::new(Vec::new()),
                snapshot_full_window: Cell::new(false),
                fixed_history: RefCell::new(Vec::new()),
                fixed_bound: Cell::new(None),
                fixed_sources: RefCell::new(Vec::new()),
                snapshot_ready: Cell::new(false),
                snapshot_dirty: Cell::new(true),
                summary_failed: Cell::new(false),
                search_queue: RefCell::new(None),
                search_active: Cell::new(false),
                search_pending: Cell::new(false),
                search_failed: Cell::new(false),
                search_query: RefCell::new(String::new()),
                search_results: RefCell::default(),
                app_names: RefCell::default(),
                pending_search_view: RefCell::new(None),
                thumbnail_queue: RefCell::new(None),
                thumbnail_cache: RefCell::new(ThumbnailCache::default()),
                thumbnail_pending: RefCell::new(HashSet::new()),
                ocr_queue: RefCell::new(None),
                ocr_source: Cell::new(None),
                ocr_transfer: Cell::new(None),
                ocr_copied_until: Cell::new(None),
                ocr_target: RefCell::new(None),
                usage: Cell::new(None),
                next_expiration: Cell::new(None),
                usage_loading: Cell::new(false),
                usage_token: Cell::new(0),
                open_token: Cell::new(0),
                panel_open_since: Cell::new(None),
                release_panel_at: Cell::new(None),
                panel_return_window: Cell::new(None),
                system_settings_origin: Cell::new(None),
                transient: RefCell::new(None),
                last_status: RefCell::new(None),
                slow_shown: Cell::new(false),
                undo: Cell::new(None),
                restored_ids: RefCell::default(),
                pending_deletes: RefCell::default(),
                clear_pending: Cell::new(false),
            }
        })
    }

    /// Starts clipboard observation, storage, global shortcut, system
    /// observers and the main-thread timer. Safe to call once after launch.
    pub fn start(self: &Rc<Self>) {
        if self.runtime.board_name.is_none() {
            self.set_hide_previews(defaults::hide_previews());
            self.auto_check_updates.set(defaults::auto_check_updates());
            if self.auto_check_updates.get() {
                self.next_update_check_ms.set(Some(next_auto_check_time_ms(
                    clipmini::now_millis(),
                    defaults::last_update_check_ms(),
                    defaults::next_update_check_ms(),
                )));
            }
        }
        let (paused, until) = defaults::recording_pause();
        self.runtime.paused.store(paused, Ordering::SeqCst);
        self.pause_until.set(until);
        self.refresh_pause_menu();
        let runtime = Arc::downgrade(&self.runtime);
        GlobalHotKeyEvent::set_event_handler(Some(move |event| {
            if let Some(runtime) = runtime.upgrade() {
                on_main(&runtime, move |app| {
                    app.hotkeys.borrow_mut().push_back(event);
                    app.tick();
                });
            }
        }));
        for action in Shortcut::ALL {
            let Some(key) = self.bindings[action as usize].key.get() else {
                self.ui.menu.set_shortcut(action, None);
                continue;
            };
            if self.register_shortcut(action, key).is_err() {
                let _ = self.ui_tx.send(UiEvent::HotkeyUnavailable(key));
            }
        }

        *self.observers.borrow_mut() = Some(system::install_observers(Arc::clone(&self.runtime)));
        clipboard::start(Arc::clone(&self.runtime));
        if self.injected_history.is_none() {
            self.start_storage();
        }
        self.start_ui();

        if !self.seen_onboarding.get() {
            self.show_onboarding();
            // First launch only. Settings stays available for later changes.
            self.mark_onboarding_seen();
        } else if self.runtime.access() == ClipboardAccess::AlwaysAllow {
            self.refresh_status();
        }
    }

    /// Installs the panel event monitor and UI event timer. Call once on the
    /// main thread. `start` calls this after the production services; the
    /// isolated acceptance harness calls it directly after `new_with` so no
    /// daily storage, keychain, clipboard observation or hotkey is started.
    pub fn start_ui(self: &Rc<Self>) {
        MAIN_APP.with(|slot| slot.replace(self.weak.clone()));
        if self.injected_history.is_some() && self.runtime.history.get().is_some() {
            self.runtime.storage_ready.store(true, Ordering::SeqCst);
            self.ensure_workers();
            let _ = self.ui_tx.send(UiEvent::StorageReady);
        }
        self.install_event_monitor(Rc::downgrade(self));
        self.set_timer_interval(MODIFIER_POLL_INTERVAL);
        self.refresh_status();
    }

    /// Starts the single search, thumbnail, and OCR workers once the encrypted
    /// history is available. All run off the main thread and own their own
    /// connections; none touches the capture worker.
    fn ensure_workers(&self) {
        let Some(history) = self.runtime.history() else {
            return;
        };
        let search_missing = self.search_queue.borrow().is_none();
        if search_missing {
            let queue = Arc::new(SearchQueue::new());
            if spawn_search_worker(
                Arc::clone(&self.runtime),
                Arc::clone(&history),
                Arc::clone(&queue),
                self.ui_tx.clone(),
            ) {
                *self.search_queue.borrow_mut() = Some(queue);
            }
        }
        let thumbnail_missing = self.thumbnail_queue.borrow().is_none();
        if thumbnail_missing {
            let queue = Arc::new(ThumbnailQueue::new());
            if spawn_thumbnail_worker(
                Arc::clone(&self.runtime),
                Arc::clone(&history),
                Arc::clone(&queue),
                self.ui_tx.clone(),
            ) {
                *self.thumbnail_queue.borrow_mut() = Some(queue);
            }
        }
        let ocr_missing = self.ocr_queue.borrow().is_none();
        if ocr_missing {
            let queue = Arc::new(OcrQueue::new());
            if spawn_ocr_worker(
                Arc::clone(&self.runtime),
                Arc::clone(&history),
                Arc::clone(&queue),
                self.ui_tx.clone(),
                self.ui.strings.zh(),
            ) {
                *self.ocr_queue.borrow_mut() = Some(queue);
            }
        }
    }

    fn install_event_monitor(&self, weak: Weak<App>) {
        let block = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
            let event_ref = unsafe { event.as_ref() };
            let consume = weak
                .upgrade()
                .map(|app| app.handle_local_event(event_ref))
                .unwrap_or(false);
            if consume {
                std::ptr::null_mut()
            } else {
                event.as_ptr()
            }
        });
        let mask = NSEventMask::KeyDown
            | NSEventMask::FlagsChanged
            | NSEventMask::RightMouseDown
            | NSEventMask::LeftMouseDown;
        let token = unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &block) };
        *self.local_monitor.borrow_mut() = token;
    }

    fn set_timer_interval(&self, interval: Duration) {
        self.set_timer(interval, true);
    }

    fn set_timer(&self, interval: Duration, repeats: bool) {
        let seconds = interval.as_secs_f64();
        if repeats
            && self.timer_repeating.get()
            && self
                .timer
                .borrow()
                .as_ref()
                .is_some_and(|timer| timer.isValid() && timer.timeInterval() == seconds)
        {
            return;
        }
        let weak = self.weak.clone();
        let block = RcBlock::new(move |_timer: NonNull<NSTimer>| {
            if let Some(app) = weak.upgrade() {
                app.tick();
            }
        });
        let timer =
            unsafe { NSTimer::timerWithTimeInterval_repeats_block(seconds, repeats, &block) };
        timer.setTolerance(seconds * 0.1);
        let run_loop = NSRunLoop::mainRunLoop();
        unsafe { run_loop.addTimer_forMode(&timer, NSRunLoopCommonModes) };
        self.timer_repeating.set(repeats);
        if let Some(old) = self.timer.replace(Some(timer)) {
            old.invalidate();
        }
    }

    fn schedule_idle_timer(&self, delay: Option<Duration>) {
        let Some(delay) = delay else {
            self.timer_repeating.set(false);
            if let Some(old) = self.timer.take() {
                old.invalidate();
            }
            return;
        };
        let clamped = delay.clamp(IDLE_MIN_INTERVAL, IDLE_MAX_INTERVAL);
        self.set_timer(clamped, false);
    }

    fn next_idle_deadline(&self) -> Option<Duration> {
        let now_ms = clipmini::now_millis();
        let now_inst = Instant::now();
        let mut earliest: Option<Duration> = None;
        let mut consider = |delay: Duration| {
            earliest = Some(match earliest {
                Some(current) => current.min(delay),
                None => delay,
            });
        };
        if let Some(due_ms) = self.pause_until.get() {
            consider(Duration::from_millis(due_ms.saturating_sub(now_ms).max(0) as u64));
        }
        if let Some(due_inst) = self.release_panel_at.get() {
            consider(due_inst.saturating_duration_since(now_inst));
        }
        if self.undo.get().is_some() {
            consider(UNDO_POLL_INTERVAL);
        }
        if let Some(due_ms) = self.next_expiration.get() {
            consider(Duration::from_millis(due_ms.saturating_sub(now_ms).max(0) as u64));
        }
        if self.runtime.board_name.is_none()
            && self.auto_check_updates.get()
            && !self.update_check_in_flight.get()
        {
            if let Some(due_ms) = self.next_update_check_ms.get() {
                consider(Duration::from_millis(due_ms.saturating_sub(now_ms).max(0) as u64));
            }
        }
        earliest
    }

    fn reconcile_search_input(&self) {
        let panel = self.panel();
        if text_input::responder_has_marked_text(panel.window.firstResponder().as_deref()) {
            return;
        }
        let current = panel.search.stringValue().to_string();
        if current != *self.search_query.borrow() {
            self.update_search(current);
        }
    }

    fn modal_guard(&self) -> ActivityGuard<'_> {
        ActivityGuard::enter(&self.modal_or_menu_active)
    }

    fn run_alert(&self, alert: &NSAlert) -> objc2_app_kit::NSModalResponse {
        let _modal = self.modal_guard();
        NSApplication::sharedApplication(self.mtm).activate();
        alert.runModal()
    }

    fn tick(&self) {
        self.runtime
            .ui_wakeup_pending
            .store(false, Ordering::Release);
        if self.ticking.get() {
            return;
        }
        if !self.timer_repeating.get() {
            if let Some(old) = self.timer.take() {
                old.invalidate();
            }
        }
        let _tick = ActivityGuard::enter(&self.ticking);
        let tracking = self.is_modal_or_tracking();
        if self
            .pause_until
            .get()
            .is_some_and(|deadline| clipmini::now_millis() >= deadline)
        {
            self.set_pause(false, None);
        }
        if !tracking {
            self.check_sequence();
        }
        if self.panel_visible() {
            self.command_held
                .set(NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Command));
        }
        let mut drained = 0usize;
        for _ in 0..64 {
            match self.ui_rx.borrow().try_recv() {
                Ok(event) => {
                    drained += 1;
                    self.handle_ui_event(event);
                }
                Err(_) => break,
            }
        }
        if drained == 64 {
            wake_ui(&self.runtime);
        }
        self.expire_undo();
        self.prune_if_due();
        if self.runtime.board_name.is_none()
            && self.auto_check_updates.get()
            && !self.update_check_in_flight.get()
            && self
                .next_update_check_ms
                .get()
                .is_some_and(|due| clipmini::now_millis() >= due)
        {
            self.request_update_check(true);
        }
        self.drain_hotkeys();

        if !tracking && self.panel_visible() {
            self.reconcile_search_input();
        }

        if !tracking && !self.command_held.get() && self.panel_visible() {
            self.publish_pending_search_view();
        }

        if !tracking && self.panel_visible() {
            self.panel().expire_hover();
            if let Some(since) = self.panel_open_since.get() {
                if since.elapsed() > STARTUP_ACTIVATION_GRACE
                    && !NSApplication::sharedApplication(self.mtm).isActive()
                {
                    self.hide_panel_only();
                }
            }
        }

        if (self.snapshot_dirty.get() || !self.snapshot_ready.get())
            && !self.panel_visible()
            && self.summary_request.get().is_none()
            && !self.summary_failed.get()
            && self.runtime.history().is_some()
        {
            self.request_summaries(false);
        }

        let slow = clipboard::slow_read_elapsed(&self.runtime).is_some();
        if slow != self.slow_shown.get() {
            self.slow_shown.set(slow);
            self.refresh_status();
        }

        {
            let mut transient = self.transient.borrow_mut();
            let expired = transient
                .as_ref()
                .map(|(_, started)| started.elapsed() > STATUS_TRANSIENT_DURATION)
                .unwrap_or(false);
            if expired {
                *transient = None;
            }
        }
        if self
            .ocr_copied_until
            .get()
            .is_some_and(|until| Instant::now() >= until)
        {
            self.ocr_copied_until.set(None);
            if let Some(window) = self.ui.ocr.borrow().as_ref() {
                window.set_status(self.ui.strings.ocr_done());
            }
        }
        if self
            .feedback_until
            .get()
            .is_some_and(|until| Instant::now() >= until)
        {
            self.ui.menu.clear_feedback();
            self.feedback_until.set(None);
        }
        let visible = self.panel_visible();
        if !visible
            && !tracking
            && self
                .release_panel_at
                .get()
                .is_some_and(|due| Instant::now() >= due)
        {
            self.release_panel_at.set(None);
            if let Some(panel) = self.ui.panel.take() {
                panel.window.close();
            }
            self.invalidate_thumbnails();
        }
        if visible {
            self.refresh_status();
        }
        let active = visible
            || self.feedback_until.get().is_some()
            || self.ocr_copied_until.get().is_some()
            || self.sequence.borrow().is_some()
            || self.runtime.capture_busy.load(Ordering::SeqCst);
        if self.local_monitor.borrow().is_some() {
            if active {
                self.set_timer_interval(MODIFIER_POLL_INTERVAL);
            } else {
                self.schedule_idle_timer(self.next_idle_deadline());
            }
        }
        if !tracking {
            self.schedule_presentation();
        }
    }

    fn drain_hotkeys(&self) {
        if self.runtime.locked.load(Ordering::SeqCst)
            || !self.runtime.session_active.load(Ordering::SeqCst)
        {
            self.hotkeys.borrow_mut().clear();
            return;
        }
        for event in self.hotkeys.take() {
            self.handle_hotkey_event(event);
        }
    }

    fn handle_hotkey_event(&self, event: GlobalHotKeyEvent) {
        let Some((action, key)) = Shortcut::ALL.into_iter().find_map(|action| {
            let binding = &self.bindings[action as usize];
            let key = binding.registered_key()?;
            (key.id() == event.id).then_some((action, key))
        }) else {
            return;
        };
        let binding = &self.bindings[action as usize];
        let pressed = event.state == HotKeyState::Pressed;
        // Track key releases while a menu is open, but never replay its
        // keystrokes as new commands once tracking ends.
        if binding.down.replace(pressed) || !pressed || self.is_modal_or_tracking() {
            return;
        }
        // Registered chords are delivered by Carbon instead of the local key monitor.
        if let Some(target) = self.hotkey_recording.get() {
            self.record_shortcut(target, key);
            return;
        }
        match action {
            Shortcut::Panel => self.toggle_panel(),
            Shortcut::Pause => self.pause_resume(),
            Shortcut::PlainPaste => self.paste_current_text(),
        }
    }

    fn handle_ui_event(&self, event: UiEvent) {
        match event {
            UiEvent::ComposeReady { token, entries } => self.compose_ready(token, entries),
            UiEvent::DetailsReady { token, details } => self.details_ready(token, details),
            UiEvent::SkippedCopy => self.refresh_pause_menu(),
            UiEvent::TableChecked { token, valid } => self.table_checked(token, valid),
            UiEvent::StorageReady => {
                self.runtime.storage_failed.store(false, Ordering::SeqCst);
                self.storage_failure.set(None);
                self.resolve_error(Recovery::Storage);
                self.update_storage_settings();
                self.snapshot_ready.set(false);
                self.snapshot_dirty.set(true);
                self.summary_failed.set(false);
                self.ensure_workers();
                self.request_summaries(self.panel_visible());
                self.request_usage();
                self.resubmit_search();
                self.update_empty_label();
                self.refresh_status();
            }
            UiEvent::StorageFailed(failure) => {
                self.runtime.storage_ready.store(false, Ordering::SeqCst);
                self.runtime.storage_failed.store(true, Ordering::SeqCst);
                self.storage_failure.set(Some(failure));
                self.update_storage_settings();
                self.snapshot.borrow_mut().clear();
                self.snapshot_bound.set(None);
                self.snapshot_sources.borrow_mut().clear();
                self.snapshot_full_window.set(false);
                self.snapshot_ready.set(false);
                self.snapshot_dirty.set(true);
                self.update_empty_label();
                self.show_storage_error();
            }
            UiEvent::SummariesLoaded { token, rows } => {
                let request = self.summary_request.get();
                match summary_result_state(request.as_ref(), token, self.history_version.get()) {
                    SummaryResultState::Ignore => return,
                    SummaryResultState::Stale => {
                        self.summary_request.set(None);
                        if self.snapshot_dirty.get() && !self.summary_failed.get() {
                            // Preserve an initial visible fill when no snapshot
                            // exists; otherwise refresh only the next-open cache.
                            let apply_on_open = self.panel_visible() && !self.snapshot_ready.get();
                            self.request_summaries(apply_on_open);
                        }
                        return;
                    }
                    SummaryResultState::Current => {}
                }
                let Some(request) = request else {
                    return;
                };
                self.summary_request.set(None);
                match rows {
                    Ok(mut loaded) => {
                        self.summary_failed.set(false);
                        let has_more = loaded.rows.len() > request.requested_limit;
                        loaded.rows.truncate(request.requested_limit);
                        self.snapshot_full_window.set(has_more);
                        *self.snapshot.borrow_mut() = loaded.rows;
                        self.snapshot_bound.set(Some(loaded.bound));
                        *self.snapshot_sources.borrow_mut() =
                            loaded.sources.unwrap_or_default();
                        self.snapshot_ready.set(true);
                        self.snapshot_dirty.set(false);
                        self.reconcile_restored_ids();
                        if self.panel_visible()
                            && request.apply_on_open
                            && request.open_token == self.open_token.get()
                            && self.fixed_history.borrow().is_empty()
                        {
                            self.freeze_open_history();
                            if self.search_active.get() {
                                self.resubmit_search();
                            } else {
                                self.publish_search_view(PendingSearchView::History);
                            }
                        } else {
                            self.reconcile_history();
                            self.update_empty_label();
                        }
                    }
                    Err(_) => {
                        self.summary_failed.set(true);
                        self.history_error();
                    }
                }
            }
            UiEvent::CaptureSaved(Ok(())) => {
                self.resolve_error(Recovery::Save);
                let settings_open = self
                    .ui
                    .settings
                    .borrow()
                    .as_ref()
                    .is_some_and(|w| w.window.isVisible());
                let need_expiration = self.runtime.retention().max_age_days > 0
                    && self.next_expiration.get().is_none();
                self.refresh_history_with_usage(settings_open || need_expiration);
            }
            UiEvent::CaptureSaved(Err(())) => self.show_error(
                Recovery::Save,
                self.ui.strings.t(
                    "历史保存失败，请检查磁盘空间后重新复制",
                    "Could not save history. Check disk space and copy again.",
                ),
            ),
            UiEvent::HistoryFinished { action, result } => self.finish_history(action, result),
            UiEvent::UndoFinished {
                id,
                generation,
                result,
            } => self.finish_undo(id, generation, result),
            UiEvent::SearchResults {
                token,
                version,
                query,
                rows,
            } => self.handle_search_result(token, version, &query, rows),
            UiEvent::PreviewReady {
                id,
                generation,
                request,
                body,
            } => {
                if self.panel_visible()
                    && generation == self.runtime.thumbnail_generation.load(Ordering::SeqCst)
                {
                    self.panel().set_preview(id, request, body);
                }
            }
            UiEvent::ThumbnailFailed { id, generation } => {
                if generation == self.runtime.thumbnail_generation.load(Ordering::SeqCst) {
                    self.thumbnail_pending.borrow_mut().remove(&id);
                }
            }
            UiEvent::OcrFinished {
                id,
                generation,
                outcome,
            } => self.handle_ocr_finished(id, generation, outcome),
            UiEvent::UsageLoaded {
                token,
                version,
                usage,
                database_bytes,
            } => {
                if token != self.usage_token.get() {
                    return;
                }
                self.usage_loading.set(false);
                if version != self.history_version.get() {
                    self.request_usage();
                    return;
                }
                if let Some(usage) = usage {
                    if !self.has_error(Recovery::Prune) {
                        self.next_expiration.set(usage.next_expiration);
                    }
                }
                let usage = usage.map(|usage| (usage.entries, usage.bytes, database_bytes));
                self.usage.set(usage);
                if let Some(settings) = self.ui.settings.borrow().as_ref() {
                    settings.update_usage(usage, self.ui.strings);
                }
            }
            UiEvent::PermissionChanged => {
                if self.update_permission_windows().allows_automatic_capture() {
                    self.resolve_error(Recovery::Clipboard);
                }
                self.refresh_status();
            }
            UiEvent::AuthorizationFinished => {
                self.authorizing.set(false);
                self.mark_onboarding_seen();
                let access = self.update_permission_windows();
                self.refresh_status();
                if access == ClipboardAccess::AlwaysAllow {
                    self.resolve_error(Recovery::Clipboard);
                    self.set_transient(self.ui.strings.recording_enabled());
                }
            }
            UiEvent::LeftSystemSettings(pid) => {
                // Switching apps keeps the settings window alive. Closing it
                // activates another regular app before termination completes.
                if let Some(origin) = self.system_settings_origin.take() {
                    if !system::running_app(pid).is_some_and(|app| app.isHidden())
                        && window::front_window(pid).is_none()
                    {
                        self.system_settings_origin.set(Some(origin));
                    }
                }
            }
            UiEvent::SystemSettingsTerminated => {
                if let Some(origin) = self.system_settings_origin.take() {
                    if origin.isVisible() && origin.isOnActiveSpace() && !self.panel_visible() {
                        // Accessory apps can order a window without gaining key
                        // focus after another app quits. Ask Launch Services to
                        // activate the existing bundle in that case.
                        origin.makeKeyAndOrderFront(None);
                        if !NSApplication::sharedApplication(self.mtm).isActive() {
                            let url = objc2_foundation::NSBundle::mainBundle().bundleURL();
                            objc2_app_kit::NSWorkspace::sharedWorkspace().openURL(&url);
                        }
                    }
                }
            }
            UiEvent::SystemChanged => {
                for binding in &self.bindings {
                    binding.down.set(false);
                }
                if self.runtime.locked.load(Ordering::SeqCst)
                    || !self.runtime.session_active.load(Ordering::SeqCst)
                {
                    self.hotkeys.borrow_mut().clear();
                    self.set_undo(None);
                    self.cancel_composition();
                    self.stop_sequence();
                    self.cancel_ocr_window(false);
                    if self.panel_visible() {
                        self.hide_panel_only();
                    }
                }
                if self.panel_visible() {
                    self.position_panel(false);
                }
                if NSApplication::sharedApplication(self.mtm).isActive() {
                    self.update_permission_windows();
                }
                self.refresh_status();
            }
            UiEvent::SlowCaptureFinished => {
                self.slow_shown
                    .set(clipboard::slow_read_elapsed(&self.runtime).is_some());
                self.refresh_status();
            }
            UiEvent::CaptureProblem(problem) => {
                let (kind, text) = problem.feedback(self.ui.strings);
                self.show_feedback(kind, text);
            }
            UiEvent::PasteOutcome(serial, outcome) => {
                // Cancellation can advance the global serial before the worker replies.
                if let Some(transfer) = self.ocr_transfer.get().filter(|t| t.serial == serial) {
                    self.ocr_transfer.set(None);
                    self.finish_ocr_transfer(transfer, outcome);
                } else if serial == self.runtime.paste_serial.load(Ordering::SeqCst) {
                    self.sequence_outcome(serial, outcome);
                    self.handle_paste_outcome(outcome);
                }
            }
            UiEvent::HotkeyUnavailable(key) => {
                self.show_feedback(
                    FeedbackKind::Warning,
                    &self.ui.strings.hotkey_unavailable(&hotkey::display(&key)),
                );
            }
        }
    }

    fn refresh_history(&self) {
        self.refresh_history_with_usage(true);
    }

    fn refresh_history_with_usage(&self, fetch_usage: bool) {
        if self.clear_pending.get() {
            return;
        }
        self.history_version
            .set(self.history_version.get().saturating_add(1));
        self.snapshot_dirty.set(true);
        self.summary_failed.set(false);
        self.request_cached_summaries();
        if fetch_usage {
            self.request_usage();
        }
    }

    fn history_error(&self) {
        self.show_error(Recovery::History, self.ui.strings.history_error());
    }

    fn submit_history(&self, action: HistoryAction) -> bool {
        if matches!(
            action,
            HistoryAction::Clear
                | HistoryAction::DeleteRange { .. }
                | HistoryAction::DeleteSource(_)
        ) {
            self.discard_undo();
        }
        if self
            .runtime
            .writer
            .get()
            .is_some_and(|writer| writer.send(WriterMsg::Apply(action)).is_ok())
        {
            true
        } else {
            self.show_storage_error();
            false
        }
    }

    fn prune_if_due(&self) {
        if self
            .next_expiration
            .get()
            .is_some_and(|deadline| clipmini::now_millis() >= deadline)
        {
            self.next_expiration.set(None);
            self.invalidate_usage_requests();
            self.submit_history(HistoryAction::Prune);
        }
    }

    fn finish_history(&self, action: HistoryAction, result: Result<(), ()>) {
        if matches!(action, HistoryAction::Clear) {
            self.clear_pending.set(false);
            self.snapshot_ready.set(result.is_ok());
        }
        if let HistoryAction::Delete { id, .. } = &action {
            self.pending_deletes.borrow_mut().remove(id);
        }
        if let HistoryAction::DeleteSource(source) = &action {
            let name = self.app_name(source);
            let kind = if result.is_ok() {
                FeedbackKind::Success
            } else {
                FeedbackKind::Warning
            };
            self.exclusion_status(kind, &self.ui.strings.exclude_result(&name, result.is_ok()));
        }
        if result.is_err() {
            let strings = self.ui.strings;
            match action {
                HistoryAction::Prune => self.show_error(
                    Recovery::Prune,
                    strings.t(
                        "历史清理失败，可从菜单栏重试",
                        "History cleanup failed. Retry from the menu bar.",
                    ),
                ),
                HistoryAction::Clear => self.show_error(
                    Recovery::Clear,
                    strings.t("清空历史失败", "Could not clear history"),
                ),
                HistoryAction::Delete { .. } | HistoryAction::DeleteRange { .. } => self
                    .show_error(
                        Recovery::History,
                        strings.t(
                            "删除失败，请重新选择记录",
                            "Deletion failed. Select entries again.",
                        ),
                    ),
                HistoryAction::DeleteSource(_) => {}
            }
            if matches!(action, HistoryAction::Prune) {
                self.next_expiration.set(None);
                self.invalidate_usage_requests();
                self.invalidate_summary_requests();
                self.request_cached_summaries();
                self.request_usage();
                return;
            }
        } else {
            match action {
                HistoryAction::Clear => {
                    self.resolve_error(Recovery::Clear);
                    self.show_feedback(FeedbackKind::Success, self.ui.strings.history_cleared())
                }
                HistoryAction::Delete { id, generation } => {
                    let deleted = HashSet::from([id]);
                    if self.ocr_source.get() == Some(id) {
                        self.cancel_ocr_window(false);
                    }
                    self.forget_ids(&deleted);
                    self.remove_history(|entry| entry.id == id);
                    self.offer_undo(id, generation);
                    self.set_transient(self.ui.strings.deleted());
                }
                HistoryAction::DeleteSource(source) => {
                    self.snapshot_sources
                        .borrow_mut()
                        .retain(|bundle| bundle != &source);
                    self.fixed_sources
                        .borrow_mut()
                        .retain(|bundle| bundle != &source);
                    self.remove_history(|entry| entry.source_app.as_ref() == Some(&source));
                }
                HistoryAction::DeleteRange { ids, .. } => {
                    let deleted: HashSet<_> = ids.into_iter().collect();
                    if !deleted.is_empty() {
                        if self
                            .ocr_source
                            .get()
                            .is_some_and(|id| deleted.contains(&id))
                        {
                            self.cancel_ocr_window(false);
                        }
                        self.forget_ids(&deleted);
                        self.remove_history(|entry| deleted.contains(&entry.id));
                        let message = if self.ui.strings.zh() {
                            format!("已删除 {} 条记录", deleted.len())
                        } else {
                            let unit = if deleted.len() == 1 {
                                "entry"
                            } else {
                                "entries"
                            };
                            format!("Deleted {} {unit}", deleted.len())
                        };
                        self.show_feedback(FeedbackKind::Success, &message);
                    }
                }
                HistoryAction::Prune => self.resolve_error(Recovery::Prune),
            }
        }
        self.refresh_history();
    }

    fn reconcile_history(&self) {
        self.reconcile_composition();
        if self.fixed_history.borrow().is_empty() {
            return;
        }
        let snapshot = self.snapshot.borrow();
        let retained: HashSet<_> = snapshot.iter().map(|row| row.id).collect();
        let oldest = snapshot.last().map(|row| row.id);
        let full_window = self.snapshot_full_window.get();
        drop(snapshot);
        self.remove_history(|entry| {
            (!full_window || oldest.is_some_and(|min_id| entry.id >= min_id))
                && !retained.contains(&entry.id)
        });
    }

    fn remove_history(&self, removed: impl Fn(&EntrySummary) -> bool) {
        let mut removed_ids: HashSet<_> = self
            .snapshot
            .borrow()
            .iter()
            .chain(self.fixed_history.borrow().iter())
            .chain(self.commands.selected_entries.borrow().values())
            .filter(|entry| removed(entry))
            .map(|entry| entry.id)
            .collect();
        if let Some(results) = self.search_results.borrow().as_deref() {
            removed_ids.extend(
                results
                    .iter()
                    .filter(|row| removed(&row.summary))
                    .map(|row| row.summary.id),
            );
        }
        if let Some(sequence) = self.sequence.borrow().as_ref() {
            removed_ids.extend(sequence.matching_ids(&removed));
        }
        if self
            .ocr_source
            .get()
            .is_some_and(|id| removed_ids.contains(&id))
        {
            self.cancel_ocr_window(false);
        }
        if !removed_ids.is_empty() {
            self.forget_ids(&removed_ids);
        }
        let snapshot_changed = self.snapshot.borrow().iter().any(&removed);
        self.snapshot.borrow_mut().retain(|row| !removed(row));
        if snapshot_changed && !self.snapshot_full_window.get() {
            let live_sources: HashSet<String> = self
                .snapshot
                .borrow()
                .iter()
                .filter_map(|row| row.source_app.clone())
                .collect();
            self.snapshot_sources
                .borrow_mut()
                .retain(|bundle| live_sources.contains(bundle));
        }
        let fixed_changed = self.fixed_history.borrow().iter().any(&removed);
        let search_changed = self
            .search_results
            .borrow()
            .as_deref()
            .is_some_and(|rows| rows.iter().any(|row| removed(&row.summary)));
        if !fixed_changed && !search_changed {
            return;
        }
        let panel = self.ui.panel.borrow().clone();
        let selected = panel.as_ref().and_then(|panel| panel.selected_index());
        let selected_id = panel
            .as_ref()
            .and_then(|panel| panel.selected())
            .map(|row| row.summary.id);
        self.fixed_history.borrow_mut().retain(|row| !removed(row));
        if fixed_changed && !self.snapshot_full_window.get() {
            let live_sources: HashSet<String> = self
                .fixed_history
                .borrow()
                .iter()
                .filter_map(|row| row.source_app.clone())
                .collect();
            self.fixed_sources
                .borrow_mut()
                .retain(|bundle| live_sources.contains(bundle));
        }
        if let Some(results) = self.search_results.borrow_mut().as_mut() {
            results.retain(|row| !removed(&row.summary));
        }
        self.invalidate_thumbnails();
        self.runtime.search_version.fetch_add(1, Ordering::SeqCst);
        if !self.panel_visible() {
            return;
        }
        if self.search_active.get() {
            self.resubmit_search();
        } else if self.command_held.get() {
            self.queue_search_view(PendingSearchView::History);
        } else {
            let rows = self.row_models();
            let next = rows
                .iter()
                .position(|row| Some(row.summary.id) == selected_id)
                .or(selected);
            let index = next.unwrap_or(0).min(rows.len().saturating_sub(1));
            self.panel().set_rows_selecting(rows, index);
            self.update_empty_label();
            self.layout_panel();
        }
    }

    fn invalidate_thumbnails(&self) {
        self.runtime
            .thumbnail_generation
            .fetch_add(1, Ordering::SeqCst);
        if let Some(queue) = self.thumbnail_queue.borrow().as_ref() {
            queue.clear();
        }
        self.thumbnail_pending.borrow_mut().clear();
        self.thumbnail_cache.borrow_mut().clear();
        if let Some(panel) = self.ui.panel.borrow().clone() {
            panel.clear_row_thumbnails();
        }
    }

    fn cancel_search_requests(&self) {
        self.runtime.search_token.fetch_add(1, Ordering::SeqCst);
        if let Some(queue) = self.search_queue.borrow().as_ref() {
            queue.clear_pending();
        }
        self.pending_search_view.borrow_mut().take();
        self.search_pending.set(false);
    }

    fn clear_search_state(&self) {
        self.cancel_search_requests();
        self.search_active.set(false);
        self.search_failed.set(false);
        self.search_query.borrow_mut().clear();
        self.search_results.take();
    }

    fn freeze_open_history(&self) {
        let history = self.snapshot.borrow().clone();
        let sources = self.snapshot_sources.borrow().clone();
        for bundle in sources
            .iter()
            .map(String::as_str)
            .chain(history.iter().filter_map(|row| row.source_app.as_deref()))
        {
            if !self.app_names.borrow().contains_key(bundle) {
                self.app_name(bundle);
            }
        }
        *self.fixed_history.borrow_mut() = history;
        self.fixed_bound.set(self.snapshot_bound.get());
        *self.fixed_sources.borrow_mut() = sources;
    }

    fn submit_search(&self) {
        let token = self
            .runtime
            .search_token
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        let version = self.runtime.search_version.load(Ordering::SeqCst);
        let query = self.search_query.borrow().clone();
        let filter = self.active_filter_snapshot();
        self.search_failed.set(false);
        self.pending_search_view.take();
        if query.is_empty() && self.runtime.history().is_none() {
            let rows = filtered_summaries(&self.fixed_history.borrow(), &filter);
            self.handle_search_result(token, version, &query, Ok(rows));
            return;
        }
        self.ensure_workers();
        let Some(queue) = self.search_queue.borrow().as_ref().cloned() else {
            self.handle_search_result(token, version, &query, Err(()));
            return;
        };
        self.search_pending.set(true);
        self.clear_stale_rows();
        let max_id = self
            .fixed_bound
            .get()
            .or_else(|| self.fixed_history.borrow().first().map(|row| row.id));
        queue.push(SearchJob {
            token,
            version,
            query,
            max_id,
            filter,
            source_names: Arc::clone(&self.app_names.borrow()),
        });
        self.update_empty_label();
        self.refresh_status();
    }

    fn resubmit_search(&self) {
        if !self.search_active.get() || !self.panel_visible() {
            return;
        }
        self.cancel_search_requests();
        self.suggest_filter(&self.search_query.borrow());
        self.submit_search();
    }

    fn queue_search_view(&self, view: PendingSearchView) {
        *self.pending_search_view.borrow_mut() = Some(view);
        self.publish_pending_search_view();
    }

    fn clear_stale_rows(&self) {
        if !self.command_held.get()
            && !self.modal_or_menu_active.get()
            && self.panel().row_count() > 0
        {
            self.search_results.replace(Some(Vec::new()));
            self.panel().set_rows(Vec::new());
        }
    }

    fn publish_pending_search_view(&self) {
        if self.command_held.get() || self.modal_or_menu_active.get() || !self.panel_visible() {
            return;
        }
        if self.search_pending.get() || self.search_failed.get() {
            self.clear_stale_rows();
            return;
        }
        let view = self.pending_search_view.borrow_mut().take();
        if let Some(view) = view {
            self.publish_search_view(view);
        }
    }

    fn publish_search_view(&self, view: PendingSearchView) {
        match view {
            PendingSearchView::History => {
                self.search_results.take();
            }
            PendingSearchView::Results {
                token,
                version,
                rows,
            } => {
                if token != self.runtime.search_token.load(Ordering::SeqCst)
                    || version != self.runtime.search_version.load(Ordering::SeqCst)
                {
                    return;
                }
                self.search_results.replace(Some(rows));
            }
        }
        self.replace_panel_rows();
        self.update_mode();
    }

    fn replace_panel_rows(&self) {
        let panel = self.panel();
        let selected = panel.selected().map(|row| row.summary.id);
        let selected_index = panel.selected_index();
        let models = self.row_models();
        let index = models
            .iter()
            .position(|row| Some(row.summary.id) == selected)
            .or(selected_index)
            .unwrap_or(0)
            .min(models.len().saturating_sub(1));
        panel.set_rows_selecting(models, index);
        self.update_empty_label();
        self.layout_panel();
        self.refresh_status();
    }

    // A result held back by Command or a menu is not yet the displayed result.
    fn rows_current(&self) -> bool {
        !self.search_pending.get()
            && !self.search_failed.get()
            && self.pending_search_view.borrow().is_none()
            && !text_input::responder_has_marked_text(
                self.panel().window.firstResponder().as_deref(),
            )
            && self.panel().search.stringValue().to_string() == *self.search_query.borrow()
    }

    pub fn search_typed(&self) {
        if text_input::responder_has_marked_text(self.panel().window.firstResponder().as_deref()) {
            self.cancel_search_requests();
            return;
        }
        self.update_search(self.panel().search.stringValue().to_string());
    }

    fn update_search(&self, query: String) {
        self.panel().close_preview();
        self.suggest_filter(&query);
        self.update_mode();
        if query.is_empty() && self.filters.borrow().is_empty() {
            let publish_history =
                self.search_active.get() || self.pending_search_view.borrow().is_some();
            if publish_history {
                self.clear_search_state();
                self.queue_search_view(PendingSearchView::History);
            }
            self.refresh_status();
            return;
        }
        if self.search_active.get()
            && self.search_query.borrow().as_str() == query
            && self.search_pending.get()
        {
            return;
        }
        self.search_active.set(true);
        self.search_query.replace(query);
        self.submit_search();
    }

    fn handle_search_result(
        &self,
        token: u64,
        version: u64,
        query: &str,
        rows: Result<Vec<SearchResult>, ()>,
    ) {
        if !self.search_active.get()
            || token != self.runtime.search_token.load(Ordering::SeqCst)
            || version != self.runtime.search_version.load(Ordering::SeqCst)
            || self.search_query.borrow().as_str() != query
        {
            return;
        }
        match rows {
            Ok(rows) => {
                self.search_pending.set(false);
                self.search_failed.set(false);
                self.queue_search_view(PendingSearchView::Results {
                    token,
                    version,
                    rows,
                });
            }
            Err(_) => {
                self.search_pending.set(false);
                self.search_failed.set(true);
                self.clear_stale_rows();
                self.update_empty_label();
                self.refresh_status();
            }
        }
    }

    fn handle_thumbnail_ready(
        &self,
        id: i64,
        generation: u64,
        thumbnail: &SizedImage<PreviewImage>,
    ) {
        use objc2_core_graphics::CGImage;
        if generation != self.runtime.thumbnail_generation.load(Ordering::SeqCst) {
            return;
        }
        self.thumbnail_pending.borrow_mut().remove(&id);
        let bitmap = &thumbnail.image;
        let width = CGImage::width(Some(bitmap));
        let height = CGImage::height(Some(bitmap));
        let Some(decoded) = CGImage::bytes_per_row(Some(bitmap)).checked_mul(height) else {
            return;
        };
        let size = NSSize::new(width as f64, height as f64);
        let image = NSImage::initWithCGImage_size(NSImage::alloc(), bitmap, size);
        let thumbnail = Thumbnail {
            image,
            pixels: thumbnail.pixels,
        };
        let evicted = self
            .thumbnail_cache
            .borrow_mut()
            .insert(id, thumbnail.clone(), decoded);
        for evicted_id in evicted {
            self.panel().clear_row_thumbnail(evicted_id);
        }
        if self.panel_visible() {
            self.panel().set_row_thumbnail(id, thumbnail);
        }
    }

    fn handle_ocr_finished(&self, id: i64, generation: u64, outcome: OcrOutcome) {
        if generation != self.runtime.ocr_generation.load(Ordering::SeqCst)
            || self.ocr_source.get() != Some(id)
        {
            return;
        }
        if matches!(&outcome, OcrOutcome::Canceled) {
            self.cancel_ocr_window(false);
            return;
        }

        let strings = self.ui.strings;
        let slot = self.ui.ocr.borrow();
        let Some(window) = slot.as_ref() else {
            self.ocr_source.set(None);
            return;
        };
        match outcome {
            OcrOutcome::Text(text) => window.present_result(&text, strings),
            OcrOutcome::NoText => window.present_empty(strings),
            OcrOutcome::HistoryError => window.present_error(strings.history_error()),
            OcrOutcome::ImageError => window.present_error(strings.ocr_image_error()),
            OcrOutcome::RecognitionError(detail) => {
                window.present_error(&strings.ocr_vision_error(&detail))
            }
            OcrOutcome::Canceled => {}
        }
    }

    pub(crate) fn request_preview(&self, id: i64, request: u64, kind: PreviewKind) {
        if let Some(queue) = self.thumbnail_queue.borrow().as_ref() {
            let generation = self.runtime.thumbnail_generation.load(Ordering::SeqCst);
            queue.preview(
                ThumbnailJob { id, generation },
                PreviewRequest { request, kind },
            );
        } else {
            self.panel().set_preview(id, request, None);
        }
    }

    fn ensure_thumbnail(&self, row: &RowModel) {
        let id = row.summary.id;
        {
            let mut pending = self.thumbnail_pending.borrow_mut();
            if !pending.insert(id) {
                return;
            }
        }
        let generation = self.runtime.thumbnail_generation.load(Ordering::SeqCst);
        let queue = self.thumbnail_queue.borrow().as_ref().cloned();
        let Some(queue) = queue else {
            self.thumbnail_pending.borrow_mut().remove(&id);
            return;
        };
        if !queue.push(ThumbnailJob { id, generation }) {
            self.thumbnail_pending.borrow_mut().remove(&id);
        }
    }

    /// Fills a row that is about to become visible from the bounded cache and
    /// queues the id when the thumbnail has not been produced yet.
    pub fn prepare_row_thumbnail(&self, row: &mut RowModel) {
        if self.previews_hidden() || row.summary.kind != EntryKind::Image {
            return;
        }
        row.thumbnail = self.thumbnail_cache.borrow_mut().get(row.summary.id);
        if row.thumbnail.is_none() {
            self.ensure_thumbnail(row);
        }
    }

    fn handle_paste_outcome(&self, outcome: PasteOutcome) {
        let (kind, text) = outcome.feedback(self.ui.strings);
        if kind == FeedbackKind::Success {
            self.resolve_error(Recovery::Paste);
            if let Some(text) = text {
                self.show_feedback(kind, text);
            }
        } else if let Some(text) = text {
            let recovery = if outcome == PasteOutcome::ClipboardDenied {
                Recovery::Clipboard
            } else {
                Recovery::Paste
            };
            self.show_error(recovery, text);
        }
    }

    // --- Panel lifecycle -------------------------------------------------

    fn panel_visible(&self) -> bool {
        self.ui
            .panel
            .borrow()
            .as_ref()
            .is_some_and(|panel| panel.window.isVisible())
    }

    pub(crate) fn panel(&self) -> Rc<Panel> {
        if let Some(panel) = self.ui.panel.borrow().as_ref() {
            return Rc::clone(panel);
        }
        let panel = Rc::new(Panel::new(
            self.mtm,
            &self.actions,
            self.weak.clone(),
            self.ui.strings,
        ));
        panel.set_scale(defaults::panel_scale());
        panel.set_undo_available(self.undo.get().is_some());
        self.last_status.take();
        self.ui.panel.replace(Some(Rc::clone(&panel)));
        panel
    }

    pub fn toggle_panel(&self) {
        if self.panel_visible() {
            self.close_panel();
        } else {
            self.open_panel();
        }
    }

    pub fn open_panel(&self) {
        if self.present_sequence() {
            return;
        }
        self.cancel_composition();
        if self.panel_visible() {
            self.panel().focus_search();
            self.refresh_status();
            return;
        }

        if self.runtime.retention().max_age_days > 0
            && self.next_expiration.get().is_none()
            && self.usage.get().is_none_or(|(count, ..)| count > 0)
        {
            self.request_usage();
        }
        let application = NSApplication::sharedApplication(self.mtm);
        let front = system::frontmost_app();
        clipboard::observe_before_activation(&self.runtime, front.clone());
        let target = front.and_then(|front| {
            if front.pid == self.runtime.own_pid {
                self.panel_return_window.set(application.keyWindow());
                return None;
            }
            Some(target_snapshot(front))
        });
        if let Ok(mut slot) = self.runtime.target.write() {
            *slot = target;
        }
        self.command_held
            .set(NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Command));
        self.open_token.set(self.open_token.get().saturating_add(1));
        self.release_panel_at.set(None);
        self.panel_open_since.set(Some(Instant::now()));
        self.set_timer_interval(MODIFIER_POLL_INTERVAL);
        self.commands.clear_selection();
        self.filters.take();
        self.clear_search_state();
        self.freeze_open_history();

        let rows = self.row_models();
        let panel = self.panel();
        panel.reset_search();
        self.update_mode();
        panel.set_rows(rows);
        self.update_empty_label();
        self.layout_panel();
        self.refresh_status();

        panel.window.makeKeyAndOrderFront(None);
        application.activate();
        panel.focus_search();

        let needs_refresh = self.snapshot_dirty.get() || !self.snapshot_ready.get();
        if needs_refresh && self.runtime.history().is_some() {
            self.summary_failed.set(false);
            // Once the panel has rows, later refreshes are for the next open.
            // Only the initial population may replace the visible list, and it
            // keeps priority over an existing cache-only request.
            let apply_on_open = !self.snapshot_ready.get();
            if apply_on_open || self.summary_request.get().is_none() {
                self.request_summaries(apply_on_open);
            }
        } else {
            self.refresh_status();
        }
    }

    fn panel_owns_key_window(&self, key_window: Option<&NSWindow>) -> bool {
        self.panel_visible()
            && key_window.is_some_and(|window| self.panel().owns_window(window))
    }

    fn panel_has_focus(&self) -> bool {
        let key_window = NSApplication::sharedApplication(self.mtm).keyWindow();
        self.panel_owns_key_window(key_window.as_deref())
    }

    fn close_panel(&self) {
        let target = if self.panel_has_focus() {
            self.current_target()
        } else {
            None
        };
        let front_pid = target
            .as_ref()
            .and_then(|_| system::frontmost_app())
            .map(|app| app.pid);
        // Yield and reactivate the target BEFORE ordering out the panel so
        // macOS cooperative activation transfers focus cleanly.
        if let Some(target) = target.as_ref() {
            self.restore_target_focus_to(target, front_pid);
        }
        self.hide_panel_only();
    }

    fn restore_target_focus_to(&self, target: &TargetSnapshot, front_pid: Option<i32>) -> bool {
        if front_pid == Some(target.pid) {
            return true;
        }
        front_pid == Some(self.runtime.own_pid) && system::activate_pid(self.mtm, target.pid)
    }

    fn current_target(&self) -> Option<TargetSnapshot> {
        self.runtime
            .target
            .read()
            .ok()
            .and_then(|slot| slot.clone())
    }

    fn hide_panel_only(&self) {
        self.commands.clear_selection();
        self.filters.replace(Filters::default());
        let panel = self.ui.panel.borrow().clone();
        let was_key = self.panel_has_focus();
        let return_window = self.panel_return_window.take();
        if let Some(panel) = panel {
            panel.window.orderOut(None);
            panel.reset_search();
            panel.set_rows(Vec::new());
            // Keep the native controls warm across a short series of pastes.
            self.release_panel_at
                .set(Some(Instant::now() + Duration::from_secs(10)));
        }
        self.fixed_bound.set(None);
        self.fixed_sources.borrow_mut().clear();
        if let Some(sequence) = self.sequence.borrow().as_ref() {
            self.fixed_history
                .borrow_mut()
                .retain(|row| sequence.ids.contains(&row.id));
        } else {
            self.fixed_history.take();
        }
        if let Some(window) = return_window {
            if was_key
                && window.isVisible()
                && !window.isKeyWindow()
                && NSApplication::sharedApplication(self.mtm).isActive()
            {
                window.makeKeyWindow();
            }
        }
        self.clear_search_state();
        self.panel_open_since.set(None);
        self.open_token.set(self.open_token.get().saturating_add(1));
        self.runtime.cancel_paste_tasks();
        if self.snapshot_dirty.get() {
            self.request_cached_summaries();
        }
    }

    pub fn panel_selection_changed(&self) {
        if self.panel_visible() && !self.panel().search_has_focus() {
            self.panel().focus_search();
        }
    }

    fn app_name(&self, bundle: &str) -> String {
        if let Some(name) = self.app_names.borrow().get(bundle) {
            return name.clone();
        }
        let name = system::app_name_for_bundle(bundle).unwrap_or_else(|| bundle.to_owned());
        Arc::make_mut(&mut self.app_names.borrow_mut()).insert(bundle.to_owned(), name.clone());
        name
    }

    pub fn toggle_hide_previews(&self) {
        let hidden = !self.hide_previews.get();
        self.set_hide_previews(hidden);
        defaults::save_hide_previews(hidden);
    }

    pub(crate) fn previews_hidden(&self) -> bool {
        self.hide_previews.get()
    }

    fn set_hide_previews(&self, hidden: bool) {
        self.ui.menu.set_hide_previews(hidden);
        if self.hide_previews.replace(hidden) == hidden {
            return;
        }
        self.invalidate_thumbnails();
        if self.panel_visible() {
            self.replace_panel_rows();
        }
    }

    fn row_models(&self) -> Vec<RowModel> {
        let history = self.fixed_history.borrow();
        let search = self.search_results.borrow();
        let selection = self.commands.selection.borrow();
        let selected_entries = self.commands.selected_entries.borrow();
        let search = search.as_deref();
        (0..search.map_or(history.len(), <[_]>::len))
            .map(|index| {
                let summary = match search {
                    Some(rows) => &rows[index].summary,
                    None => &history[index],
                };
                let source_name = summary
                    .source_app
                    .as_deref()
                    .map(|bundle| self.app_name(bundle))
                    .unwrap_or_else(|| self.ui.strings.source_unknown().to_owned());
                let mode_label = self.ui.strings.mode_label(summary.mode, summary.kind);
                let mut row = RowModel::new(
                    summary.clone(),
                    source_name,
                    mode_label,
                    String::new(),
                    PASTE_DIGITS.get(index).copied(),
                );
                if self.previews_hidden() {
                    row.summary.summary = self.ui.strings.t("预览已隐藏", "Preview hidden").into();
                } else if let Some(search) = search {
                    row.hit = search[index].hit.clone();
                }
                if selection.is_some() {
                    row.checked = Some(selected_entries.contains_key(&summary.id));
                    row.digit = None;
                }
                if !self.previews_hidden() && summary.kind == EntryKind::Image {
                    // Only visible rows should move an image to the back of the LRU.
                    row.thumbnail = self
                        .thumbnail_cache
                        .borrow()
                        .entries
                        .get(&summary.id)
                        .map(|entry| entry.image.clone());
                }
                row
            })
            .collect()
    }

    fn update_empty_label(&self) {
        let Some(panel) = self.ui.panel.borrow().clone() else {
            return;
        };
        let text = if self.runtime.storage_failed.load(Ordering::SeqCst) {
            self.ui.strings.storage_unavailable()
        } else if !self.runtime.storage_ready.load(Ordering::SeqCst) {
            self.ui.strings.loading_history()
        } else if self.search_active.get() {
            if self.search_pending.get() {
                self.ui.strings.searching()
            } else if self.search_failed.get() {
                self.ui.strings.search_failed()
            } else {
                self.ui.strings.no_search_matches()
            }
        } else {
            self.ui.strings.empty_history()
        };
        panel.set_empty_message(text);
    }

    fn layout_panel(&self) {
        self.position_panel(true);
    }

    fn position_panel(&self, content_changed: bool) {
        let Some(screen) = screen::screen_for_window_frame(
            self.mtm,
            self.runtime
                .target
                .read()
                .ok()
                .and_then(|target| target.as_ref().and_then(|target| target.window_frame)),
        ) else {
            return;
        };
        let visible = screen.visibleFrame();
        let available_width = (visible.size.width - PANEL_SIDE_MARGIN * 2.0).max(240.0);
        let available_height =
            (visible.size.height - PANEL_TOP_MARGIN - PANEL_BOTTOM_MARGIN).max(120.0);
        let panel = self.panel();
        let preferred = panel.preferred_size(available_height);
        let width = preferred.width.min(available_width);
        let height = preferred.height;
        let x = visible.origin.x + (visible.size.width - width) / 2.0;
        let y = (visible.origin.y + visible.size.height - PANEL_TOP_MARGIN - height)
            .max(visible.origin.y + PANEL_BOTTOM_MARGIN);
        let frame = objc2_foundation::NSRect::new(
            objc2_foundation::NSPoint::new(x, y),
            objc2_foundation::NSSize::new(width, height),
        );
        let previous = panel.window.frame();
        if previous != frame {
            panel
                .window
                .setFrame_display(frame, panel.window.isVisible());
        }
        if content_changed || previous.size != frame.size {
            panel.layout();
        }
    }

    fn paste_current_text(&self) {
        let Some(count) = pasteboard::change_count(&self.runtime.board()) else {
            self.handle_paste_outcome(PasteOutcome::Failed);
            return;
        };
        let target = if self.panel_has_focus() {
            self.current_target()
        } else {
            system::frontmost_app()
                .filter(|front| front.pid != self.runtime.own_pid)
                .map(target_snapshot)
        };
        if target
            .as_ref()
            .is_none_or(|target| target.window_id.is_none())
        {
            self.handle_paste_outcome(PasteOutcome::CancelTargetChanged);
            return;
        }
        self.stop_sequence();
        self.dispatch_paste(PasteSource::CurrentText, true, false, target, count);
    }

    pub fn paste_selected(&self, text_only: bool) {
        if !self.rows_current() {
            return;
        }
        if self.commands.selection.borrow().is_some() {
            self.merge_selected();
            return;
        }
        let Some(row) = self.panel().selected() else {
            return;
        };
        if text_only && !row.has_text() {
            self.show_error(Recovery::Paste, self.ui.strings.paste_no_text());
            return;
        }
        self.begin_paste_source(PasteSource::History(row.summary.id), text_only, false);
    }

    pub fn copy_selected(&self) {
        if !self.rows_current() {
            return;
        }
        let Some(row) = self.panel().selected() else {
            return;
        };
        self.begin_paste_source(PasteSource::History(row.summary.id), false, true);
    }

    fn begin_paste_source(&self, source: PasteSource, text_only: bool, force_copy: bool) {
        let target = self.current_target();
        self.begin_paste_source_to(source, text_only, force_copy, target);
    }

    fn begin_paste_source_to(
        &self,
        source: PasteSource,
        text_only: bool,
        force_copy: bool,
        target: Option<TargetSnapshot>,
    ) {
        let Some(count) = pasteboard::change_count(&self.runtime.board()) else {
            self.report_paste_failure(
                matches!(source, PasteSource::Ocr(..)),
                self.ui.strings.paste_failed(),
            );
            return;
        };
        self.dispatch_paste(source, text_only, force_copy, target, count);
    }

    fn dispatch_paste(
        &self,
        source: PasteSource,
        text_only: bool,
        force_copy: bool,
        target: Option<TargetSnapshot>,
        expected_change_count: i64,
    ) -> Option<u64> {
        let from_ocr = matches!(source, PasteSource::Ocr(..));
        if !matches!(source, PasteSource::CurrentText)
            && (self.runtime.history().is_none()
                || !self.runtime.storage_ready.load(Ordering::SeqCst))
        {
            self.report_paste_failure(from_ocr, self.ui.strings.storage_unavailable());
            return None;
        }

        let capture_epoch = self.runtime.epoch.load(Ordering::SeqCst);
        let front_pid = system::frontmost_app().map(|app| app.pid);
        if !force_copy
            && front_pid.is_some_and(|pid| {
                pid != self.runtime.own_pid
                    && target.as_ref().is_none_or(|target| pid != target.pid)
            })
        {
            self.hide_panel_only();
            self.report_paste_failure(from_ocr, self.ui.strings.paste_target_changed());
            return None;
        }

        let target_available = target.as_ref().is_some_and(|target| {
            front_pid.is_none() || self.restore_target_focus_to(target, front_pid)
        });
        let focus_restored = target_available && front_pid == Some(self.runtime.own_pid);
        if from_ocr && !force_copy {
            if let Some(window) = self.ui.ocr.borrow().as_ref() {
                window.hide_for_paste();
            }
        }
        self.hide_panel_only();
        let auto_paste =
            !force_copy && target_available && system::ax_trusted() && keys::can_send_keys();
        let task_generation = self.runtime.next_paste_serial();
        let request = PasteRequest {
            source,
            task_generation,
            capture_epoch,
            expected_change_count,
            text_only,
            copy_only: !auto_paste,
            auto_paste: auto_paste && self.runtime.allows_auto_paste(),
            focus_restored,
            target,
        };
        if paste::start(Arc::clone(&self.runtime), request).is_err() {
            self.report_paste_failure(from_ocr, self.ui.strings.paste_failed());
            return None;
        }
        if from_ocr {
            self.ocr_transfer.set(Some(OcrTransfer {
                generation: self.runtime.ocr_generation.load(Ordering::SeqCst),
                serial: task_generation,
                copy_only: force_copy,
            }));
        }
        Some(task_generation)
    }

    // --- OCR --------------------------------------------------------------

    fn ensure_ocr_window(&self) {
        let mut slot = self.ui.ocr.borrow_mut();
        if slot.is_none() {
            *slot = Some(OcrWindow::new(self.mtm, &self.actions, self.ui.strings));
        }
    }

    pub fn ocr_selected(&self) {
        if !self.rows_current() {
            return;
        }
        let Some(row) = self.panel().selected() else {
            return;
        };
        if row.summary.kind != EntryKind::Image {
            return;
        }
        if self.runtime.history().is_none() || !self.runtime.storage_ready.load(Ordering::SeqCst) {
            self.show_storage_error();
            return;
        }
        let id = row.summary.id;
        self.start_ocr(id, None);
    }

    fn start_ocr(&self, id: i64, selection: Option<PreviewImage>) {
        let generation = self
            .runtime
            .ocr_generation
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        self.runtime.ocr_cancel.cancel();
        self.discard_ocr_transfer();
        self.ocr_source.set(Some(id));
        let target = self.current_target();
        *self.ocr_target.borrow_mut() = target.clone();
        self.hide_panel_only();
        self.ensure_ocr_window();

        let visible = target
            .as_ref()
            .and_then(|target| target.window_frame)
            .and_then(|frame| screen::screen_for_window_frame(self.mtm, Some(frame)))
            .or_else(|| screen::active_screen(self.mtm))
            .map(|screen| screen.visibleFrame());
        {
            let slot = self.ui.ocr.borrow();
            let Some(window) = slot.as_ref() else {
                return;
            };
            if let Some(visible) = visible {
                window.place(visible);
            }
            window.show_progress(self.mtm, self.ui.strings);
        }

        self.ensure_workers();
        let queue = self.ocr_queue.borrow().as_ref().cloned();
        match queue {
            Some(queue) => queue.push(OcrJob {
                id,
                generation,
                selection,
            }),
            None => {
                if let Some(window) = self.ui.ocr.borrow().as_ref() {
                    window.present_error(self.ui.strings.ocr_image_error());
                }
            }
        }
    }

    pub fn copy_ocr_text(&self) {
        self.submit_ocr_text(true);
    }

    pub fn paste_ocr_text(&self) {
        self.submit_ocr_text(false);
    }

    fn submit_ocr_text(&self, copy_only: bool) {
        let Some(id) = self.ocr_source.get() else {
            return;
        };
        if self.ocr_transfer.get().is_some() {
            return;
        }
        let Some(text) = self.ui.ocr.borrow().as_ref().map(OcrWindow::text) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let target = if copy_only {
            None
        } else {
            self.ocr_target.borrow().clone()
        };
        self.begin_paste_source_to(PasteSource::Ocr(id, text), true, copy_only, target);
    }

    fn report_paste_failure(&self, from_ocr: bool, message: &str) {
        if from_ocr {
            self.ocr_copied_until.set(None);
            if let Some(window) = self.ui.ocr.borrow().as_ref() {
                window.restore_after_failure(message);
            }
        }
        self.show_error(Recovery::Paste, message);
    }

    fn finish_ocr_transfer(&self, transfer: OcrTransfer, outcome: PasteOutcome) {
        if transfer.generation != self.runtime.ocr_generation.load(Ordering::SeqCst) {
            return;
        }
        if self.runtime.locked.load(Ordering::SeqCst)
            || !self.runtime.session_active.load(Ordering::SeqCst)
        {
            self.cancel_ocr_window(false);
            return;
        }
        let (kind, message) = outcome.feedback(self.ui.strings);
        match kind {
            FeedbackKind::Success if transfer.copy_only => {
                if let Some(window) = self.ui.ocr.borrow().as_ref() {
                    window.set_status(self.ui.strings.t("已复制", "Copied"));
                    self.ocr_copied_until
                        .set(Some(Instant::now() + STATUS_TRANSIENT_DURATION));
                }
            }
            FeedbackKind::Success => {
                self.cancel_ocr_window(false);
                self.handle_paste_outcome(outcome);
            }
            FeedbackKind::Warning => {
                if let Some(message) = message {
                    self.report_paste_failure(true, message);
                }
            }
        }
    }

    fn discard_ocr_transfer(&self) {
        self.ocr_copied_until.set(None);
        if let Some(transfer) = self.ocr_transfer.take() {
            if transfer.serial == self.runtime.paste_serial.load(Ordering::SeqCst) {
                self.runtime.cancel_paste_tasks();
            }
        }
    }

    pub fn close_ocr_window(&self, restore_focus: bool) {
        self.cancel_ocr_window(restore_focus);
    }

    fn cancel_ocr_window(&self, restore_focus: bool) {
        let target = self.ocr_target.borrow_mut().take();
        self.runtime.ocr_generation.fetch_add(1, Ordering::SeqCst);
        self.runtime.ocr_cancel.cancel();
        if let Some(queue) = self.ocr_queue.borrow().as_ref() {
            queue.clear_pending();
        }

        self.discard_ocr_transfer();
        self.ocr_source.set(None);
        if let Some(target) = target.filter(|_| restore_focus) {
            self.restore_target_focus_to(&target, system::frontmost_app().map(|app| app.pid));
        }
        if let Some(window) = self.ui.ocr.borrow().as_ref() {
            window.hide_and_clear();
        }
    }

    // --- Commands ---------------------------------------------------------

    pub fn pause_resume(&self) {
        let paused = !self.runtime.paused.load(Ordering::SeqCst);
        self.set_pause(paused, None);
    }

    fn set_pause(&self, paused: bool, until: Option<i64>) {
        self.pause_until.set(until);
        self.runtime.set_paused_and_reset_baseline_current(paused);
        if self.runtime.board_name.is_none() {
            defaults::save_recording_pause(paused, until);
        }
        if paused {
            self.stop_sequence();
            self.cancel_composition();
            self.runtime.cancel_paste_tasks();
        }
        self.refresh_pause_menu();
        let status = self.pause_status.borrow();
        let message = status
            .as_deref()
            .unwrap_or_else(|| self.ui.strings.resumed());
        self.set_transient(message);
    }

    pub fn request_clear_history(&self) {
        if self.clear_pending.get() {
            return;
        }
        if let Some(panel) = self.ui.panel.borrow().clone() {
            panel.close_preview();
        }
        if !self.runtime.storage_ready.load(Ordering::SeqCst) || self.runtime.history().is_none() {
            self.show_storage_error();
            return;
        }
        let alert = NSAlert::new(self.mtm);
        alert.setMessageText(&NSString::from_str(self.ui.strings.clear_title()));
        alert.setInformativeText(&NSString::from_str(self.ui.strings.clear_message()));
        alert.addButtonWithTitle(&NSString::from_str(self.ui.strings.cancel()));
        alert
            .addButtonWithTitle(&NSString::from_str(self.ui.strings.clear_confirm()))
            .setHasDestructiveAction(true);
        if self.run_alert(&alert) != NSAlertSecondButtonReturn {
            return;
        }

        self.clear_history();
    }

    fn clear_history(&self) {
        self.cancel_composition();
        self.stop_sequence();
        self.runtime.reset_clipboard_baseline_current();
        if !self.submit_history(HistoryAction::Clear) {
            return;
        }
        self.commands.clear_selection();
        self.restored_ids.borrow_mut().clear();
        self.filters.take();
        self.clear_search_state();
        self.clear_pending.set(true);
        self.runtime.cancel_paste_tasks();
        self.cancel_ocr_window(false);
        self.invalidate_summary_requests();
        self.invalidate_usage_requests();
        self.invalidate_thumbnails();
        self.snapshot.borrow_mut().clear();
        self.snapshot_bound.set(None);
        self.snapshot_sources.borrow_mut().clear();
        self.snapshot_full_window.set(false);
        self.fixed_history.borrow_mut().clear();
        self.fixed_bound.set(None);
        self.fixed_sources.borrow_mut().clear();
        self.snapshot_ready.set(false);
        self.snapshot_dirty.set(false);
        self.summary_failed.set(false);
        self.next_expiration.set(None);
        if self.panel_visible() {
            self.panel().reset_search();
            self.update_mode();
            self.panel().set_rows(Vec::new());
            self.update_empty_label();
            self.layout_panel();
        }
        self.set_transient(self.ui.strings.clearing_history());
    }

    pub fn delete_selected(&self) {
        if !self.rows_current() {
            return;
        }
        let action = match self.commands.selection.borrow().as_deref() {
            Some([]) => return,
            Some(ids) => HistoryAction::DeleteRange {
                ids: ids.to_vec(),
                start: i64::MIN,
                end: i64::MAX,
            },
            None => {
                let Some(row) = self.panel().selected() else {
                    return;
                };
                if !self.pending_deletes.borrow_mut().insert(row.summary.id) {
                    return;
                }
                self.discard_undo();
                HistoryAction::Delete {
                    id: row.summary.id,
                    generation: self.runtime.undo_generation.load(Ordering::SeqCst),
                }
            }
        };
        self.panel().close_preview();
        if self.submit_history(action) {
            self.runtime.cancel_paste_tasks();
        } else if let Some(row) = self.panel().selected() {
            self.pending_deletes.borrow_mut().remove(&row.summary.id);
        }
    }

    pub fn set_auto_check_updates(&self, enabled: bool) {
        self.auto_check_updates.set(enabled);
        if self.runtime.board_name.is_none() {
            defaults::save_auto_check_updates(enabled);
            self.next_update_check_ms.set(enabled.then(|| {
                let now = clipmini::now_millis();
                let last = defaults::last_update_check_ms();
                let next = defaults::next_update_check_ms();
                let due = next_auto_check_time_ms(now, last, next);
                if due <= now.saturating_add(UPDATE_STARTUP_DELAY_MS) {
                    now.saturating_add(UPDATE_ENABLE_DELAY_MS)
                } else {
                    due
                }
            }));
        }
        if let Some(settings) = self.ui.settings.borrow().as_ref() {
            settings.update_auto_check_updates(enabled);
        }
    }

    // A manual check can join an active background request.
    pub(crate) fn request_update_check(&self, automatic: bool) -> bool {
        if self.runtime.board_name.is_some() {
            return false;
        }
        if self.update_check_in_flight.replace(true) {
            return true;
        }
        if automatic {
            let now = clipmini::now_millis();
            defaults::save_last_update_check_ms(now);
            let default_next = now.saturating_add(UPDATE_INTERVAL_MS);
            defaults::save_next_update_check_ms(default_next);
            if self.auto_check_updates.get() {
                self.next_update_check_ms.set(Some(default_next));
            }
        }
        let runtime = Arc::clone(&self.runtime);
        updates::check(updates::installed_version(), move |result| {
            on_main(&runtime, move |app| {
                app.update_check_in_flight.set(false);
                if let Err(error) = result.as_ref() {
                    app.show_error(
                        Recovery::CheckUpdate,
                        crate::ui::about::check_error_message(app.ui.strings, error),
                    );
                    let wait = match error {
                        updates::CheckError::RateLimited(retry_after) => retry_after
                            .unwrap_or(UPDATE_RETRY_MS)
                            .clamp(UPDATE_RETRY_MS, UPDATE_INTERVAL_MS),
                        _ if automatic => UPDATE_RETRY_MS,
                        _ => 0,
                    };
                    if wait > 0 {
                        let due = clipmini::now_millis().saturating_add(wait);
                        defaults::save_next_update_check_ms(due);
                        if app.auto_check_updates.get() {
                            app.next_update_check_ms.set(Some(due));
                        }
                    }
                } else {
                    app.resolve_error(Recovery::CheckUpdate);
                }
                Self::finish_update_check(
                    app.ui.settings.borrow().as_ref(),
                    result.as_ref(),
                    |releases| {
                        app.record_update_check(releases);
                    },
                );
            });
        });
        true
    }

    fn finish_update_check(
        settings: Option<&SettingsWindow>,
        result: Result<&updates::Releases, &updates::CheckError>,
        record: impl FnOnce(&updates::Releases),
    ) {
        // A manual check may have joined a scheduled request and recorded it already.
        if settings.is_some_and(|window| window.about().finish_check(result)) {
            return;
        }
        if let Ok(releases) = result {
            record(releases);
        }
    }

    fn record_update_check(&self, releases: &updates::Releases) {
        let now = clipmini::now_millis();
        defaults::save_last_update_check_ms(now);
        let due = now.saturating_add(UPDATE_INTERVAL_MS);
        defaults::save_next_update_check_ms(due);
        if self.auto_check_updates.get() {
            self.next_update_check_ms.set(Some(due));
        }
        let tag = releases
            .stable_update(updates::installed_version().as_ref())
            .map(|release| release.tag.as_str());
        self.latest_releases.replace(Some(releases.clone()));
        self.ui.menu.set_available_update(tag);
    }

    pub(crate) fn close_key_window(&self, sender: Option<&AnyObject>) {
        let Some(window) = NSApplication::sharedApplication(self.mtm).keyWindow() else {
            return;
        };
        let panel = self.ui.panel.borrow().clone();
        let ocr_is_key = self
            .ui
            .ocr
            .borrow()
            .as_ref()
            .is_some_and(|ocr| std::ptr::eq(&*window, &***ocr.window));
        // These two panels have no standard close button.
        if panel
            .as_ref()
            .is_some_and(|panel| panel.owns_window(&window))
        {
            if self.panel().expanded() {
                self.panel().close_preview();
            } else {
                self.close_panel();
            }
        } else if ocr_is_key {
            self.close_ocr_window(true);
        } else {
            window.performClose(sender);
        }
    }

    pub fn quit(&self) {
        NSApplication::sharedApplication(self.mtm).terminate(None);
    }

    pub fn shutdown(&self) {
        MAIN_APP.with(|slot| slot.take());
        GlobalHotKeyEvent::set_event_handler(None::<fn(GlobalHotKeyEvent)>);
        if let Some(timer) = self.timer.take() {
            timer.invalidate();
        }
        if let Some(token) = self.local_monitor.take() {
            // This is the retained registration returned by addLocalMonitor.
            unsafe { NSEvent::removeMonitor(&token) };
        }
        self.observers.take();
        self.runtime.capture_queue.stop();
        self.discard_undo();
        self.runtime.stop_writer();
    }

    // --- Settings ---------------------------------------------------------

    pub fn show_settings(&self) {
        if self.panel_visible() {
            self.hide_panel_only();
        }
        if let Some(onboarding) = self.ui.onboarding.borrow().as_ref() {
            onboarding.window.orderOut(None);
        }
        let first_open = self.ui.settings.borrow().is_none();
        if first_open {
            let settings = SettingsWindow::new(self.mtm, &self.actions, self.ui.strings);
            let weak = self.weak.clone();
            settings.about().set_on_update_checked(move |releases| {
                if let Some(app) = weak.upgrade() {
                    app.record_update_check(releases);
                }
            });
            self.ui.settings.replace(Some(settings));
        }
        let settings_window = self.ui.settings.borrow();
        let window = settings_window.as_ref().expect("settings initialized");
        window.update_auto_check_updates(self.auto_check_updates.get());
        if let Some(releases) = self.latest_releases.borrow().as_ref() {
            if !self.has_error(Recovery::Update) && !self.has_error(Recovery::CheckUpdate) {
                window.about().apply_releases(releases);
            }
            if releases
                .stable_update(updates::installed_version().as_ref())
                .is_some()
            {
                window.select_about_tab();
            }
        }
        let was_visible = window.window.isVisible();
        crate::ui::settings::present(&window.window, self.mtm);
        if was_visible {
            return;
        }
        window.set_exclusions_status(None);
        window.update_permissions(
            self.live_clipboard_access(),
            system::ax_trusted(),
            self.ui.strings,
        );
        let settings = self
            .runtime
            .settings
            .read()
            .map(|settings| settings.clone())
            .unwrap_or_default();
        window.update_history(
            settings.retention,
            settings.max_entry_mib,
            settings.table_mode,
            self.usage.get(),
            self.ui.strings,
        );
        if first_open || !self.runtime.storage_ready.load(Ordering::SeqCst) {
            window.set_storage_failure(
                self.storage_failure.get(),
                self.runtime.storage_ready.load(Ordering::SeqCst),
                self.ui.strings,
            );
        }
        window.update_excluded_file_types(&settings.excluded_file_types);
        if first_open {
            window.update_exclusions(&settings.excluded_apps, self.ui.strings);
        }
        self.refresh_shortcuts();
        window.update_login(login::status(), self.ui.strings);
        self.request_usage();
    }

    fn live_clipboard_access(&self) -> ClipboardAccess {
        let access = pasteboard::access_behavior(&self.runtime.board());
        self.runtime
            .access
            .store(access.atomic_value(), Ordering::SeqCst);
        access
    }

    fn update_permission_windows(&self) -> ClipboardAccess {
        let access = self.live_clipboard_access();
        if let Some(settings) = self.ui.settings.borrow().as_ref() {
            if settings.window.isVisible() {
                settings.update_permissions(access, system::ax_trusted(), self.ui.strings);
                settings.update_login(login::status(), self.ui.strings);
            }
        }
        if let Some(onboarding) = self.ui.onboarding.borrow().as_ref() {
            if onboarding.window.isVisible() {
                onboarding.update(access, system::ax_trusted(), self.ui.strings);
            }
        }
        access
    }

    pub(crate) fn open_system_settings(&self, open: fn()) {
        self.system_settings_origin
            .set(NSApplication::sharedApplication(self.mtm).keyWindow());
        open();
    }

    // --- Shortcut recording and login item --------------------------------

    pub(crate) fn settings_will_close(&self) {
        if let Some(settings) = self.ui.settings.borrow().as_ref() {
            settings.commit_pending_edits(&self.actions);
        }
        self.system_settings_origin.take();
        self.stop_hotkey_recording();
    }

    pub fn toggle_hotkey_recording(&self, action: Shortcut) {
        let cancel = self.hotkey_recording.get() == Some(action);
        self.hotkey_recording.set((!cancel).then_some(action));
        self.refresh_shortcuts();
    }

    pub(crate) fn stop_hotkey_recording(&self) {
        if self.hotkey_recording.take().is_some() {
            self.refresh_shortcuts();
        }
    }

    fn refresh_shortcuts(&self) {
        let slot = self.ui.settings.borrow();
        let Some(window) = slot.as_ref() else {
            return;
        };
        let strings = self.ui.strings;
        let recording = self.hotkey_recording.get();
        window.set_shortcut_feedback(if recording.is_some() {
            strings.hotkey_recording()
        } else {
            strings.plain_paste_note()
        });
        for action in Shortcut::ALL {
            let binding = &self.bindings[action as usize];
            let key = binding.key.get();
            window.update_shortcut(action, key, recording == Some(action), strings);
            if let Some(key) = key.filter(|_| recording.is_none() && !binding.registered.get()) {
                window.set_shortcut_feedback(&strings.hotkey_unavailable(&hotkey::display(&key)));
            }
        }
    }

    fn set_shortcut_feedback(&self, text: &str) {
        if let Some(window) = self.ui.settings.borrow().as_ref() {
            window.set_shortcut_feedback(text);
        }
    }

    fn capture_hotkey(&self, action: Shortcut, event: &NSEvent) {
        let has_chord_modifier = event.modifierFlags().intersects(
            NSEventModifierFlags::Command
                | NSEventModifierFlags::Option
                | NSEventModifierFlags::Control,
        );
        if event.keyCode() == 53 && !has_chord_modifier {
            self.stop_hotkey_recording();
            return;
        }
        let recorded = match hotkey::from_event(event) {
            Ok(recorded) => recorded,
            Err(hotkey::HotkeyInputError::Unmodified) if matches!(event.keyCode(), 51 | 117) => {
                self.clear_shortcut(action);
                return;
            }
            Err(hotkey::HotkeyInputError::Unmodified) => {
                self.set_shortcut_feedback(self.ui.strings.hotkey_unmodified());
                return;
            }
            Err(hotkey::HotkeyInputError::Unsupported) => {
                self.set_shortcut_feedback(self.ui.strings.hotkey_unsupported());
                return;
            }
        };
        self.record_shortcut(action, recorded);
    }

    fn record_shortcut(&self, action: Shortcut, key: HotKey) {
        let binding = &self.bindings[action as usize];
        if binding.registered_key() == Some(key) {
            self.stop_hotkey_recording();
            return;
        }
        if Shortcut::ALL
            .into_iter()
            .any(|other| other != action && self.bindings[other as usize].key.get() == Some(key))
            || self.register_shortcut(action, key).is_err()
        {
            self.set_shortcut_feedback(&self.ui.strings.hotkey_conflict(&hotkey::display(&key)));
            return;
        }
        self.save_shortcut(action);
    }

    pub fn clear_shortcut(&self, action: Shortcut) {
        let binding = &self.bindings[action as usize];
        if let Some(key) = binding.registered_key() {
            let slot = self.hotkey_manager.borrow();
            let manager = slot.as_ref().expect("registered shortcut has a manager");
            if manager.unregister(key).is_err() {
                self.set_shortcut_feedback(self.ui.strings.t(
                    "无法清除快捷键，请重试",
                    "Could not clear shortcut. Try again.",
                ));
                return;
            }
        }
        self.set_registered_shortcut(action, None);
        self.save_shortcut(action);
    }

    fn save_shortcut(&self, action: Shortcut) {
        let key = self.bindings[action as usize].key.get();
        self.runtime
            .settings
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .shortcuts[action as usize] = key;
        defaults::save_shortcut(action, key);
        self.hotkey_recording.set(None);
        self.refresh_shortcuts();
    }

    fn register_shortcut(&self, action: Shortcut, key: HotKey) -> Result<(), global_hotkey::Error> {
        let binding = &self.bindings[action as usize];
        let mut slot = self.hotkey_manager.borrow_mut();
        let manager = match slot.as_ref() {
            Some(manager) => manager,
            None => slot.insert(GlobalHotKeyManager::new()?),
        };
        manager.register(key)?;
        if let Some(previous) = binding.registered_key() {
            if let Err(error) = manager.unregister(previous) {
                let _ = manager.unregister(key);
                return Err(error);
            }
        }
        self.set_registered_shortcut(action, Some(key));
        Ok(())
    }

    fn set_registered_shortcut(&self, action: Shortcut, key: Option<HotKey>) {
        let binding = &self.bindings[action as usize];
        binding.key.set(key);
        binding.registered.set(key.is_some());
        binding.down.set(false);
        self.ui.menu.set_shortcut(action, key);
    }

    pub fn change_visible_rows(&self, rows: usize) {
        if let Some(panel) = self.ui.panel.borrow().as_ref() {
            panel.set_visible_rows(rows);
        }
        defaults::save_visible_rows(rows);
        if self.panel_visible() {
            self.layout_panel();
        }
    }

    pub fn change_panel_scale(&self, percent: isize) {
        if self
            .ui
            .panel
            .borrow()
            .clone()
            .is_some_and(|panel| !panel.set_scale(percent))
        {
            return;
        }
        if let Some(window) = self.ui.settings.borrow().as_ref() {
            window.update_scale(percent);
        }
        defaults::save_panel_scale(percent);
        if self.panel_visible() {
            self.layout_panel();
        }
    }

    pub fn change_font_family(&self, family: Option<String>) {
        defaults::save_font_family(family.as_deref());
        crate::ui::font::set_family(family.as_deref());
        if let Some(window) = self.ui.settings.borrow().as_ref() {
            window.update_font_family(family.as_deref(), self.ui.strings);
        }
        // Existing rows adopt the family on their next layout; new windows read
        // it when they are created. Drop a hidden OCR singleton so it rebuilds
        // with the new family on next use.
        if let Some(ocr) = self.ui.ocr.borrow().as_ref() {
            ocr.refresh_fonts();
        }
        let panel = self.ui.panel.borrow().clone();
        if let Some(panel) = panel {
            panel.reload_fonts();
        }
        if self.panel_visible() {
            self.layout_panel();
        }
    }

    pub fn set_login_item(&self, enabled: bool) {
        let strings = self.ui.strings;
        match login::set_enabled(enabled) {
            Ok(status) => {
                if let Some(window) = self.ui.settings.borrow().as_ref() {
                    window.update_login(status, strings);
                }
            }
            Err(error) => {
                let status = login::status();
                let text = strings.login_error(&error);
                if let Some(window) = self.ui.settings.borrow().as_ref() {
                    window.update_login(status, strings);
                    window.set_login_message(&text);
                }
            }
        }
    }

    fn finish_retention_confirm(&self, proposal: RetentionProposal, count: Option<usize>) {
        if proposal.token != self.retention_confirm_token.get()
            || self.runtime.locked.load(Ordering::SeqCst)
            || !self.runtime.session_active.load(Ordering::SeqCst)
        {
            return;
        }
        let strings = self.ui.strings;
        let Some(count) = count else {
            let message = strings.t(
                "无法估算清理条数，保留规则未更改。请重试。",
                "Could not estimate cleanup. Retention rules are unchanged. Try again.",
            );
            if let Some(window) = self.ui.settings.borrow().as_ref() {
                window.set_history_error(message);
                window.restore_retention(proposal.previous);
            }
            self.show_error(Recovery::HistorySettings, message);
            return;
        };
        self.resolve_error(Recovery::HistorySettings);
        if proposal.capacity_lowered || count > 0 {
            let alert = NSAlert::new(self.mtm);
            alert.setMessageText(&NSString::from_str(
                strings.t("收紧保留规则？", "Tighten retention rules?"),
            ));
            let message = if strings.zh() {
                format!("按新保留规则，预计清理 {count} 条记录，优先保留较新的记录。")
            } else {
                format!(
                    "Estimated entries to remove under these settings: {count}. Newer entries take priority."
                )
            };
            alert.setInformativeText(&NSString::from_str(&message));
            alert.addButtonWithTitle(&NSString::from_str(strings.cancel()));
            alert
                .addButtonWithTitle(&NSString::from_str(strings.t("应用规则", "Apply Rules")))
                .setHasDestructiveAction(count > 0);
            if self.run_alert(&alert) != NSAlertSecondButtonReturn {
                if let Some(window) = self.ui.settings.borrow().as_ref() {
                    window.restore_retention(proposal.previous);
                }
                return;
            }
        }
        self.commit_history_settings(proposal.retention, proposal.max_entry_mib, proposal.mode);
    }

    fn commit_history_settings(
        &self,
        retention: Retention,
        max_entry_mib: u32,
        mode: crate::config::TableMode,
    ) {
        let mut settings = self
            .runtime
            .settings
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let retention_changed = retention != settings.retention;
        let mode_changed = mode != settings.table_mode;
        let size_changed = max_entry_mib != settings.max_entry_mib;
        if mode_changed || size_changed {
            self.runtime.reset_clipboard_baseline_current();
        }
        settings.retention = retention;
        settings.table_mode = mode;
        settings.max_entry_mib = max_entry_mib;
        drop(settings);

        if let Some(window) = self.ui.settings.borrow().as_ref() {
            window.update_history(
                retention,
                max_entry_mib,
                mode,
                self.usage.get(),
                self.ui.strings,
            );
        }
        if size_changed {
            defaults::save_max_entry_mib(max_entry_mib);
        }
        if mode_changed {
            defaults::save_table_mode(mode);
        }
        if !retention_changed && !mode_changed {
            return;
        }
        if retention_changed {
            defaults::save_retention(retention);
            self.runtime.cancel_paste_tasks();
            if self.ocr_source.get().is_some() {
                self.cancel_ocr_window(false);
            }
        }
        if self.runtime.storage_ready.load(Ordering::SeqCst) {
            self.submit_history(HistoryAction::Prune);
        }
        self.refresh_status();
    }

    pub fn apply_history_settings(&self) {
        let parsed = {
            let slot = self.ui.settings.borrow();
            let Some(window) = slot.as_ref() else {
                return;
            };
            let entries = window
                .entries_value()
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|&value| isize::try_from(value).is_ok());
            let days = window.days_value().trim().parse::<u32>().ok();
            let size = window.max_entry_value().trim().parse::<u32>().ok();
            let capacity = parse_history_byte_limit(&window.capacity_value());
            let mode = window.selected_table_mode();
            match (entries, days, size, capacity) {
                (Some(max_entries), Some(max_age_days), Some(max_entry_mib), Some(max_bytes)) => {
                    Some((
                        Retention {
                            max_entries,
                            max_age_days,
                            max_bytes,
                        },
                        max_entry_mib,
                        mode,
                    ))
                }
                _ => {
                    window.set_history_error(&self.ui.strings.settings_invalid_numbers());
                    None
                }
            }
        };
        let Some((retention, max_entry_mib, mode)) = parsed else {
            return;
        };
        let previous = self.runtime.retention();
        let capacity_lowered = retention
            .max_bytes
            .is_some_and(|limit| previous.max_bytes.is_none_or(|old| limit < old));
        let entries_tightened = retention.max_entries != 0
            && (previous.max_entries == 0 || retention.max_entries < previous.max_entries);
        let days_tightened = retention.max_age_days != 0
            && (previous.max_age_days == 0 || retention.max_age_days < previous.max_age_days);
        let token = self.retention_confirm_token.get().wrapping_add(1);
        self.retention_confirm_token.set(token);
        if capacity_lowered || entries_tightened || days_tightened {
            let Some(history) = self.runtime.history() else {
                let message = self.ui.strings.t(
                    "无法估算清理条数，保留规则未更改。请重试。",
                    "Could not estimate cleanup. Retention rules are unchanged. Try again.",
                );
                if let Some(window) = self.ui.settings.borrow().as_ref() {
                    window.set_history_error(message);
                    window.restore_retention(previous);
                }
                self.show_error(Recovery::HistorySettings, message);
                return;
            };
            let proposal = RetentionProposal {
                token,
                retention,
                max_entry_mib,
                mode,
                previous,
                capacity_lowered,
            };
            let runtime = Arc::clone(&self.runtime);
            let spawn = thread::Builder::new()
                .name("clipmini-prune-count".into())
                .spawn(move || {
                    let count = history.prune_count(&proposal.retention).ok();
                    on_main(&runtime, move |app| {
                        app.finish_retention_confirm(proposal, count);
                    });
                });
            if spawn.is_err() {
                let message = self.ui.strings.t(
                    "无法估算清理条数，保留规则未更改。请重试。",
                    "Could not estimate cleanup. Retention rules are unchanged. Try again.",
                );
                if let Some(window) = self.ui.settings.borrow().as_ref() {
                    window.set_history_error(message);
                    window.restore_retention(previous);
                }
                self.show_error(Recovery::HistorySettings, message);
            }
            return;
        }
        self.commit_history_settings(retention, max_entry_mib, mode);
    }

    pub fn apply_excluded_file_types(&self) {
        let slot = self.ui.settings.borrow();
        let Some(window) = slot.as_ref() else {
            return;
        };
        let types = parse_excluded_file_types(&window.excluded_file_types_value());
        let mut settings = self
            .runtime
            .settings
            .write()
            .unwrap_or_else(|err| err.into_inner());
        let changed = settings.excluded_file_types != types;
        if changed {
            self.runtime.reset_clipboard_baseline_current();
            settings.excluded_file_types.clone_from(&types);
        }
        drop(settings);
        if changed {
            self.discard_undo();
            defaults::save_excluded_file_types(&types);
        }
        window.update_excluded_file_types(&types);
    }

    fn refresh_permissions(&self) {
        let old = self.runtime.access();
        let access = self.update_permission_windows();
        if old != access {
            self.runtime.reset_clipboard_baseline_current();
        }
        if access == ClipboardAccess::AlwaysAllow {
            self.mark_onboarding_seen();
        }
        self.refresh_status();
    }

    pub fn enable_recording(&self) {
        let access = self.live_clipboard_access();
        match access {
            ClipboardAccess::Default => {
                if self.authorizing.replace(true) {
                    return;
                }
                let runtime = Arc::clone(&self.runtime);
                if thread::Builder::new()
                    .name("clipmini-authorization".into())
                    .spawn(move || {
                        crate::macos::bridge::pool(|| {
                            let board = runtime.board();
                            let probe = pasteboard::authorization_probe_detailed(&board);
                            runtime.reset_clipboard_baseline_current();
                            runtime.capture_queue.wake_monitor();
                            on_main(&runtime, move |app| {
                                app.handle_ui_event(UiEvent::AuthorizationFinished);
                                if probe == pasteboard::AuthorizationProbe::Empty {
                                    app.show_feedback(
                                        FeedbackKind::Warning,
                                        app.ui.strings.t(
                                            "剪贴板为空，请复制内容后重试",
                                            "Clipboard is empty. Copy something and try again",
                                        ),
                                    );
                                }
                            });
                        });
                    })
                    .is_err()
                {
                    self.authorizing.set(false);
                    self.show_feedback(
                        FeedbackKind::Warning,
                        self.ui.strings.capture_read_failed(),
                    );
                }
            }
            ClipboardAccess::Ask | ClipboardAccess::AlwaysDeny => {
                self.open_system_settings(system::open_clipboard_settings);
            }
            ClipboardAccess::Unknown => self.refresh_permissions(),
            ClipboardAccess::AlwaysAllow => {}
        }
    }

    pub fn add_exclusion(&self) {
        NSApplication::sharedApplication(self.mtm).activate();
        let panel = NSOpenPanel::openPanel(self.mtm);
        panel.setTitle(Some(&NSString::from_str(self.ui.strings.choose_app())));
        panel.setDirectoryURL(Some(&objc2_foundation::NSURL::fileURLWithPath(
            objc2_foundation::ns_string!("/Applications"),
        )));
        // The native bindings in this target expose the extension-based filter.
        #[allow(deprecated)]
        panel.setAllowedFileTypes(Some(&objc2_foundation::NSArray::from_slice(&[
            objc2_foundation::ns_string!("app"),
        ])));
        panel.setCanChooseFiles(true);
        panel.setCanChooseDirectories(false);
        panel.setAllowsMultipleSelection(false);
        panel.setTreatsFilePackagesAsDirectories(false);
        let response = {
            let _modal = self.modal_guard();
            panel.runModal()
        };
        if response != NSModalResponseOK {
            return;
        }
        let urls = panel.URLs();
        if urls.count() == 0 {
            return;
        }
        let Some(path) = urls.objectAtIndex(0).path() else {
            return;
        };
        let path = path.to_string();
        let Some(bundle_id) = std::path::Path::new(&path)
            .extension()
            .filter(|ext| ext.eq_ignore_ascii_case("app"))
            .and_then(|_| system::bundle_identifier_at_path(&path))
        else {
            if let Some(window) = self.ui.settings.borrow().as_ref() {
                window.set_exclusions_status(Some(self.ui.strings.exclude_no_bundle()));
            }
            return;
        };
        self.exclude_application(bundle_id);
    }

    fn exclude_application(&self, bundle_id: String) {
        let name = self.app_name(&bundle_id);
        let already_excluded = self
            .runtime
            .settings
            .read()
            .map(|settings| {
                settings
                    .excluded_apps
                    .iter()
                    .any(|value| value == &bundle_id)
            })
            .unwrap_or(false);
        let alert = NSAlert::new(self.mtm);
        let title = if already_excluded {
            self.ui.strings.exclude_duplicate()
        } else {
            self.ui.strings.exclude_title()
        };
        alert.setMessageText(&NSString::from_str(title));
        alert.setInformativeText(&NSString::from_str(&self.ui.strings.exclude_message(&name)));
        alert.addButtonWithTitle(&NSString::from_str(self.ui.strings.exclude_keep()));
        let delete =
            alert.addButtonWithTitle(&NSString::from_str(self.ui.strings.exclude_delete()));
        delete.setEnabled(self.runtime.storage_ready.load(Ordering::SeqCst));
        alert.addButtonWithTitle(&NSString::from_str(self.ui.strings.cancel()));
        let response = self.run_alert(&alert);
        if response != NSAlertFirstButtonReturn && response != NSAlertSecondButtonReturn {
            return;
        }
        let delete_old = response == NSAlertSecondButtonReturn;

        if !already_excluded {
            self.discard_undo();
            let mut settings = self
                .runtime
                .settings
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            settings.excluded_apps.push(bundle_id.clone());
            settings.excluded_apps.sort();
            settings.excluded_apps.dedup();
            let exclusions = settings.excluded_apps.clone();
            drop(settings);
            defaults::save_exclusions(&exclusions);
            if let Some(window) = self.ui.settings.borrow().as_ref() {
                window.update_exclusions(&exclusions, self.ui.strings);
            }
        }
        self.runtime.reset_clipboard_baseline_current();
        self.runtime.cancel_paste_tasks();
        let (kind, status) = if !delete_old {
            (FeedbackKind::Success, self.ui.strings.exclude_added(&name))
        } else if self.submit_history(HistoryAction::DeleteSource(bundle_id)) {
            (
                FeedbackKind::Success,
                self.ui.strings.deleting_source().to_owned(),
            )
        } else {
            (
                FeedbackKind::Warning,
                self.ui.strings.exclude_result(&name, false),
            )
        };
        self.exclusion_status(kind, &status);
    }

    fn exclusion_status(&self, kind: FeedbackKind, status: &str) {
        if let Some(window) = self.ui.settings.borrow().as_ref() {
            window.set_exclusions_status(Some(status));
        }
        if kind == FeedbackKind::Warning {
            self.show_error(Recovery::History, status);
        } else if self.panel_visible() {
            self.set_transient(status);
        } else if !self
            .ui
            .settings
            .borrow()
            .as_ref()
            .is_some_and(|window| window.window.isVisible())
        {
            self.show_feedback(kind, status);
        }
    }

    pub fn remove_exclusion(&self) {
        let selected = {
            let slot = self.ui.settings.borrow();
            let Some(window) = slot.as_ref() else {
                return;
            };
            window.selected_exclusion()
        };
        let Some(index) = selected else {
            return;
        };
        let mut settings = self
            .runtime
            .settings
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if index >= settings.excluded_apps.len() {
            return;
        }
        let removed = settings.excluded_apps.remove(index);
        let exclusions = settings.excluded_apps.clone();
        drop(settings);
        defaults::save_exclusions(&exclusions);
        self.runtime.reset_clipboard_baseline_current();
        self.runtime.cancel_paste_tasks();
        let name = self.app_name(&removed);
        let removed_status = self.ui.strings.exclude_removed(&name);
        if let Some(window) = self.ui.settings.borrow().as_ref() {
            window.update_exclusions(&exclusions, self.ui.strings);
            window.set_exclusions_status(Some(&removed_status));
        }
        self.refresh_status();
    }

    pub fn dismiss_onboarding(&self) {
        self.mark_onboarding_seen();
        if let Some(onboarding) = self.ui.onboarding.borrow().as_ref() {
            onboarding.window.orderOut(None);
        }
    }

    fn mark_onboarding_seen(&self) {
        if !self.seen_onboarding.get() {
            self.seen_onboarding.set(true);
            defaults::save_seen_onboarding(true);
        }
    }

    fn show_onboarding(&self) {
        if self.ui.onboarding.borrow().is_none() {
            self.ui.onboarding.replace(Some(OnboardingWindow::new(
                self.mtm,
                &self.actions,
                self.ui.strings,
            )));
        }
        let slot = self.ui.onboarding.borrow();
        let window = slot.as_ref().expect("onboarding initialized");
        window.update(
            self.live_clipboard_access(),
            system::ax_trusted(),
            self.ui.strings,
        );
        window.show(self.mtm);
    }

    // --- Status and toasts ------------------------------------------------

    fn set_transient(&self, text: &str) {
        *self.transient.borrow_mut() = Some((text.to_owned(), Instant::now()));
        self.refresh_status();
    }

    fn refresh_status(&self) {
        self.ui
            .menu
            .set_capture_restriction(self.capture_restriction());
        let Some(panel) = self.ui.panel.borrow().clone() else {
            return;
        };
        let text = self.status_text();
        let mut last = self.last_status.borrow_mut();
        if last.as_deref() != text.as_deref() {
            panel.set_status(text.as_deref());
            *last = text;
        }
    }

    fn status_text(&self) -> Option<String> {
        if let Some((text, started)) = self.transient.borrow().as_ref() {
            if started.elapsed() <= STATUS_TRANSIENT_DURATION {
                return Some(text.clone());
            }
        }
        if self.search_failed.get() {
            return Some(self.ui.strings.search_failed().into());
        }
        if self
            .search_query
            .borrow()
            .trim_start()
            .starts_with(['@', '#'])
        {
            if let Some(label) = self.filter_label() {
                return Some(label);
            }
        }
        if let Some((_, message)) = self
            .errors
            .borrow()
            .iter()
            .rev()
            .find(|(action, _)| !matches!(*action, Recovery::Save | Recovery::CheckUpdate))
        {
            return Some(message.clone());
        }
        if self.runtime.storage_failed.load(Ordering::SeqCst) {
            return Some(self.ui.strings.storage_unavailable().to_owned());
        }
        if !self.runtime.storage_ready.load(Ordering::SeqCst) {
            return Some(self.ui.strings.loading_history().to_owned());
        }
        if let Some(status) = self.privacy_status() {
            return Some(status);
        }
        if let Some((_, message)) = self.errors.borrow().last() {
            return Some(message.clone());
        }
        if self.slow_shown.get() {
            return Some(self.ui.strings.reading_slow().to_owned());
        }
        self.filter_label()
    }

    fn privacy_status(&self) -> Option<String> {
        if self.runtime.paused.load(Ordering::SeqCst) {
            return self.pause_status.borrow().clone();
        }
        self.capture_restriction().map(str::to_owned)
    }

    fn capture_restriction(&self) -> Option<&'static str> {
        if self.runtime.locked.load(Ordering::SeqCst) {
            return Some(self.ui.strings.locked());
        }
        if !self.runtime.session_active.load(Ordering::SeqCst) {
            return Some(self.ui.strings.session_inactive());
        }
        if self.runtime.secure_input.load(Ordering::SeqCst) {
            return Some(self.ui.strings.secure_input());
        }
        let access = self.runtime.access();
        (!access.allows_automatic_capture()).then(|| self.ui.strings.clipboard_access_label(access))
    }

    fn show_feedback(&self, kind: FeedbackKind, text: &str) {
        self.set_transient(text);
        if !self.panel_visible() {
            self.ui.menu.flash_feedback(text, kind);
            self.feedback_until
                .set(Some(Instant::now() + MENU_FEEDBACK_DURATION));
        }
    }

    // --- History reads ----------------------------------------------------

    fn invalidate_summary_requests(&self) {
        self.history_version
            .set(self.history_version.get().saturating_add(1));
        self.summary_token
            .set(self.summary_token.get().saturating_add(1));
        self.summary_request.set(None);
    }

    fn invalidate_usage_requests(&self) {
        self.usage_token
            .set(self.usage_token.get().saturating_add(1));
        self.usage_loading.set(false);
    }

    fn request_cached_summaries(&self) {
        if self.summary_request.get().is_some()
            || self.summary_failed.get()
            || self.runtime.history().is_none()
        {
            return;
        }
        self.request_summaries(self.panel_visible() && !self.snapshot_ready.get());
    }

    fn request_summaries(&self, apply_on_open: bool) {
        if self.clear_pending.get() {
            return;
        }
        let Some(history) = self.runtime.history() else {
            return;
        };
        let token = self.summary_token.get().saturating_add(1);
        self.summary_token.set(token);
        let version = self.history_version.get();
        let limit = self
            .runtime
            .settings
            .read()
            .map(|settings| {
                if settings.retention.max_entries == 0 {
                    SNAPSHOT_LIMIT
                } else {
                    settings.retention.max_entries.min(SNAPSHOT_LIMIT)
                }
            })
            .unwrap_or(SNAPSHOT_LIMIT);
        self.summary_request.set(Some(SummaryRequest {
            token,
            apply_on_open,
            version,
            open_token: self.open_token.get(),
            requested_limit: limit,
        }));
        self.summary_failed.set(false);
        let sender = self.ui_tx.clone();
        let runtime = Arc::clone(&self.runtime);
        let watched = self
            .ocr_source
            .get()
            .map(|id| (id, self.runtime.ocr_generation.load(Ordering::SeqCst)));
        let watched_composition = self.commands.composition_watch();
        let watched_sequence = self
            .sequence
            .borrow()
            .as_ref()
            .map(|sequence| sequence.ids.clone());
        let query_limit = limit.saturating_add(1);
        let spawn = thread::Builder::new()
            .name("clipmini-summaries".into())
            .spawn(move || {
                let rows = history
                    .summaries_snapshot(query_limit, None)
                    .map_err(|error| error.to_string());
                let _ = sender.send(UiEvent::SummariesLoaded { token, rows });
                wake_ui(&runtime);
                if let Some((id, generation)) = watched {
                    if matches!(history.exists(id), Ok(false)) {
                        let _ = sender.send(UiEvent::OcrFinished {
                            id,
                            generation,
                            outcome: OcrOutcome::Canceled,
                        });
                        wake_ui(&runtime);
                    }
                }
                if let Some((comp_token, ids)) = watched_composition {
                    if matches!(history.contains_all(&ids), Ok(false)) {
                        on_main(&runtime, move |app| {
                            if app.commands.composition_token() == comp_token {
                                app.cancel_composition();
                            }
                        });
                    }
                }
                if let Some(ids) = watched_sequence {
                    if matches!(history.contains_all(&ids), Ok(false)) {
                        on_main(&runtime, move |app| {
                            if app
                                .sequence
                                .borrow()
                                .as_ref()
                                .is_some_and(|sequence| sequence.ids == ids)
                            {
                                app.stop_sequence();
                            }
                        });
                    }
                }
            });
        if spawn.is_err() {
            self.summary_request.set(None);
            self.summary_failed.set(true);
        }
    }

    fn request_usage(&self) {
        if self.clear_pending.get() || self.usage_loading.get() {
            return;
        }
        let Some(history) = self.runtime.history() else {
            return;
        };
        let token = self.usage_token.get().saturating_add(1);
        self.usage_token.set(token);
        let version = self.history_version.get();
        self.usage_loading.set(true);
        let sender = self.ui_tx.clone();
        let runtime = Arc::clone(&self.runtime);
        let path = self.runtime.database_path.get().cloned();
        let spawn = thread::Builder::new()
            .name("clipmini-usage".into())
            .spawn(move || {
                let usage = history.usage_and_expiration().ok();
                let database_bytes = path.as_deref().and_then(database_file_bytes);
                let _ = sender.send(UiEvent::UsageLoaded {
                    database_bytes,
                    token,
                    version,
                    usage,
                });
                wake_ui(&runtime);
            });
        if spawn.is_err() {
            self.usage_loading.set(false);
        }
    }

    fn update_storage_settings(&self) {
        if let Some(window) = self.ui.settings.borrow().as_ref() {
            window.set_storage_failure(
                self.storage_failure.get(),
                self.runtime.storage_ready.load(Ordering::SeqCst),
                self.ui.strings,
            );
        }
    }

    pub(crate) fn retry_storage(&self) {
        // Consume the failure on the main thread before starting another writer.
        if self.storage_failure.take().is_none() {
            return;
        }
        self.runtime.storage_failed.store(false, Ordering::SeqCst);
        self.resolve_error(Recovery::Storage);
        self.update_storage_settings();
        self.update_empty_label();
        self.refresh_status();
        self.start_storage();
    }

    fn start_storage(&self) {
        let runtime = Arc::clone(&self.runtime);
        let injected = self.injected_history.clone();
        let result = thread::Builder::new()
            .name("clipmini-storage".into())
            .spawn(move || storage_thread(runtime, injected));
        if let Err(error) = result {
            fail_storage(&self.runtime, StorageFailure::Worker(error.kind()));
        }
    }

    // --- Keyboard, context menu and IME ----------------------------------

    fn is_modal_or_tracking(&self) -> bool {
        self.modal_or_menu_active.get()
            || NSApplication::sharedApplication(self.mtm)
                .modalWindow()
                .is_some()
            || NSRunLoop::mainRunLoop().currentMode().as_deref()
                == Some(unsafe { NSEventTrackingRunLoopMode })
    }

    fn handle_local_event(&self, event: &NSEvent) -> bool {
        if self.is_modal_or_tracking() {
            return false;
        }
        let event_type = event.r#type();
        if event_type == NSEventType::LeftMouseDown {
            let panel = self.ui.panel.borrow().clone();
            if panel.is_some_and(|panel| {
                let panel_window: &NSWindow = &panel.window;
                panel.expanded()
                    && event
                        .window(self.mtm)
                        .is_some_and(|w| std::ptr::eq(&*w, panel_window))
            }) {
                self.panel().close_preview();
                return true;
            }
            if let Some(action) = self.hotkey_recording.get() {
                let inside = self
                    .ui
                    .settings
                    .borrow()
                    .as_ref()
                    .is_some_and(|window| window.hits_shortcut(action, event));
                if !inside {
                    self.stop_hotkey_recording();
                }
            }
            return false;
        }
        let Some(event_window) = event.window(self.mtm) else {
            return false;
        };
        if event_type == NSEventType::KeyDown {
            if let Some(action) = self.hotkey_recording.get() {
                if self
                    .ui
                    .settings
                    .borrow()
                    .as_ref()
                    .is_some_and(|settings| std::ptr::eq(&*event_window, &*settings.window))
                {
                    self.capture_hotkey(action, event);
                    return true;
                }
            }
            if event
                .modifierFlags()
                .contains(NSEventModifierFlags::Command)
                && self.ui.menu.perform_close_key_equivalent(event)
            {
                return true;
            }
        }
        let ocr_window = self
            .ui
            .ocr
            .borrow()
            .as_ref()
            .map(|window| window.window.clone());
        if let Some(ocr_window) = ocr_window {
            if std::ptr::eq(&*event_window, &***ocr_window) {
                if event_type == NSEventType::KeyDown
                    && event.keyCode() == 53
                    && !text_input::responder_has_marked_text(
                        ocr_window.firstResponder().as_deref(),
                    )
                {
                    self.close_ocr_window(true);
                    return true;
                }
                return false;
            }
        }
        let Some(panel) = self.ui.panel.borrow().clone() else {
            return false;
        };
        let panel_window: &NSWindow = &panel.window;
        if !std::ptr::eq(&*event_window, panel_window) {
            return false;
        }
        match event_type {
            NSEventType::FlagsChanged => {
                let command = event
                    .modifierFlags()
                    .contains(NSEventModifierFlags::Command);
                self.command_held.set(command);
                if !command {
                    self.publish_pending_search_view();
                }
                false
            }
            NSEventType::RightMouseDown => self.handle_context_menu(event),
            NSEventType::KeyDown => self.handle_key(event),
            _ => false,
        }
    }

    fn handle_key(&self, event: &NSEvent) -> bool {
        let flags = event.modifierFlags();
        let command = flags.contains(NSEventModifierFlags::Command);
        let shift = flags.contains(NSEventModifierFlags::Shift);
        let option = flags.contains(NSEventModifierFlags::Option);
        let control = flags.contains(NSEventModifierFlags::Control);
        self.command_held.set(command);
        if !command {
            self.publish_pending_search_view();
        }

        let has_marked_text =
            text_input::responder_has_marked_text(self.panel().window.firstResponder().as_deref());
        let key_code = event.keyCode();
        if has_marked_text {
            return false;
        }
        self.reconcile_search_input();

        let panel = &self.panel();
        let expanded = panel.expanded();
        if expanded && panel.preview_key(event) {
            return true;
        }
        if !expanded && panel.button_has_focus() && matches!(key_code, 36 | 76 | 49 | 125 | 126) {
            return false;
        }
        let multi = self.commands.selection.borrow().is_some();
        let editing_query = panel.search_has_focus() && panel.search.stringValue().length() > 0;
        if !expanded {
            if !command
                && !shift
                && !option
                && !control
                && key_code == 48
                && panel.search_has_focus()
                && self.accept_filter()
            {
                return true;
            }
            if command && !shift && !control && !option {
                if key_code == 51 && (multi || !editing_query) {
                    if !event.isARepeat() {
                        self.delete_selected();
                    }
                    return true;
                }
                if let Some(chars) = event.charactersIgnoringModifiers() {
                    match chars.to_string().to_ascii_lowercase().as_str() {
                        "k" => {
                            self.show_actions(panel.actions_anchor());
                            return true;
                        }
                        "f" => {
                            self.show_filters(panel.filters_anchor());
                            return true;
                        }
                        _ => {}
                    }
                }
            }
            if multi && !command && !control && !option && key_code == 49 {
                if !event.isARepeat() && self.rows_current() {
                    if let Some(row) = panel.selected() {
                        self.toggle_multi(row.summary.id, shift)
                    }
                }
                return true;
            }
        }
        let preview_key = if command {
            event
                .charactersIgnoringModifiers()
                .is_some_and(|s| s.to_string().eq_ignore_ascii_case("y"))
        } else {
            key_code == 49 && (expanded || !editing_query)
        };
        if !shift && !option && !control && preview_key && (expanded || panel.row_count() > 0) {
            if !event.isARepeat() {
                panel.toggle_preview(!command);
            }
            return true;
        }

        if command && !shift && !control {
            if !expanded {
                if let Some(index) =
                    paste_shortcut_index_for_event(event, self.panel().row_count())
                {
                    if multi || !self.rows_current() {
                        return true;
                    }
                    if !event.isARepeat() {
                        self.panel().select_index(index);
                        self.paste_selected(option);
                    }
                    return true;
                }
            }
            if !option && key_code == 43 {
                self.show_settings();
                return true;
            }
        }

        let plain = !command && !shift && !option && !control;
        let text_only = command && shift && !option && !control;
        if (plain || text_only) && matches!(key_code, 36 | 76) {
            // Return must not paste a previous query's row while the worker is running.
            if self.search_failed.get() && !expanded {
                self.submit_search();
            } else {
                self.paste_selected(text_only);
            }
            return true;
        }

        // Find-field events go directly to QuickPanel. Other keys (including
        // Command/Control editing chords like ⌘V/⌘X/⌘Z/⌘⌫ and ⌃H/⌃D/⌃K) would
        // edit the obscured history search and dismiss QuickLook. Allow only
        // app-level shortcuts (⌘Q/⌘H/⌘M) and non-editing function keys through.
        let allow_while_expanded = if command && !control && !option {
            event
                .charactersIgnoringModifiers()
                .is_some_and(|s| {
                    matches!(s.to_string().to_ascii_lowercase().as_str(), "q" | "h" | "m")
                })
        } else {
            !command
                && !control
                && flags.contains(NSEventModifierFlags::Function)
                && key_code != 117
        };
        let block_typing = expanded && !allow_while_expanded;
        if plain {
            match key_code {
                126 => {
                    self.panel().select_relative(-1);
                    true
                }
                125 => {
                    self.panel().select_relative(1);
                    true
                }
                53 => {
                    if !event.isARepeat() {
                        if expanded {
                            panel.close_preview();
                        } else if panel.search.stringValue().length() > 0
                            || !self.filters.borrow().is_empty()
                        {
                            panel.reset_search();
                            self.clear_filters();
                        } else if multi {
                            self.cancel_multi();
                        } else {
                            self.close_panel();
                        }
                    }
                    true
                }
                _ => block_typing,
            }
        } else {
            block_typing
        }
    }

    fn handle_context_menu(&self, event: &NSEvent) -> bool {
        let table = &self.panel().table;
        if table.isHidden() {
            return false;
        }
        let point = table.convertPoint_fromView(event.locationInWindow(), None);
        if !objc2_foundation::NSMouseInRect(point, table.visibleRect(), table.isFlipped()) {
            return false;
        }
        let row = table.rowAtPoint(point);
        if row < 0 {
            return false;
        }
        self.panel().close_preview();
        self.panel().select_index(row as usize);
        let (has_text, is_image) = self
            .panel()
            .row_at(row as usize)
            .map(|row| (row.has_text(), row.summary.kind == EntryKind::Image))
            .unwrap_or((false, false));
        self.panel().prepare_context_menu(has_text, is_image);
        let _menu = self.modal_guard();
        objc2_app_kit::NSMenu::popUpContextMenu_withEvent_forView(
            &self.panel().context_menu,
            event,
            &self.panel().table,
        );
        if self.panel_visible() {
            self.panel().focus_search();
        }
        true
    }
}

fn target_snapshot(front: FrontmostApp) -> TargetSnapshot {
    let window = window::front_window(front.pid);
    TargetSnapshot {
        pid: front.pid,
        bundle_id: front.bundle_id,
        name: front.name,
        window_id: window.map(|window| window.id),
        window_frame: window.map(|window| window.frame),
    }
}

fn database_file_bytes(path: &std::path::Path) -> Option<u64> {
    let mut total = path.metadata().ok()?.len();
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        match std::fs::metadata(sidecar) {
            Ok(metadata) => total = total.checked_add(metadata.len())?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(total)
}

fn sqlite_code(error: &clipmini::Error) -> Option<i32> {
    match error {
        clipmini::Error::Sqlite(error) => error.sqlite_error().map(|error| error.extended_code),
        _ => None,
    }
}

fn open_failure(error: clipmini::Error) -> StorageFailure {
    use clipmini::Error;
    use rusqlite::ErrorCode;

    match &error {
        Error::Io(error) => StorageFailure::Location(error.kind()),
        Error::Decryption => StorageFailure::Decryption,
        Error::UnsupportedSchemaVersion { found } => StorageFailure::UnsupportedSchema(*found),
        Error::Corrupt(_) | Error::ForeignDatabase => StorageFailure::InvalidDatabase,
        Error::Sqlite(sqlite) => match sqlite.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => {
                StorageFailure::DatabaseBusy
            }
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => {
                StorageFailure::InvalidDatabase
            }
            _ => StorageFailure::Open(sqlite_code(&error)),
        },
        _ => StorageFailure::Open(None),
    }
}

fn has_orphaned_sidecars(path: &std::path::Path) -> bool {
    let missing_or_empty = match std::fs::metadata(path) {
        Ok(meta) => meta.len() == 0,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    };
    if !missing_or_empty {
        return false;
    }
    ["-wal", "-shm"].iter().any(|suffix| {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        std::path::Path::new(&sidecar).exists()
    })
}

fn open_storage(runtime: &Arc<Runtime>) -> Result<(), StorageFailure> {
    let home =
        std::env::var_os("HOME").ok_or(StorageFailure::Location(std::io::ErrorKind::NotFound))?;
    let directory = PathBuf::from(home).join("Library/Application Support/Clipmini");
    std::fs::create_dir_all(&directory).map_err(|error| StorageFailure::Location(error.kind()))?;
    let path = directory.join(HISTORY_DB_FILE);
    if has_orphaned_sidecars(&path) {
        return Err(StorageFailure::Open(None));
    }
    let database_exists = path
        .try_exists()
        .map_err(|error| StorageFailure::Location(error.kind()))?;
    let key = keychain::load_or_create_history_key(&directory, database_exists)
        .map_err(StorageFailure::Key)?;
    let history = History::open(&path, key).map_err(open_failure)?;
    install_history(runtime, Arc::new(history))?;
    let _ = runtime.database_path.set(path);
    Ok(())
}

fn storage_thread(runtime: Arc<Runtime>, injected: Option<Arc<History>>) {
    let result = match injected {
        Some(history) => install_history(&runtime, history),
        None => open_storage(&runtime),
    };
    if let Err(error) = result {
        fail_storage(&runtime, error);
        return;
    }
    runtime.storage_ready.store(true, Ordering::SeqCst);
    runtime.storage_failed.store(false, Ordering::SeqCst);
    crate::macos::bridge::pool(|| runtime.reset_clipboard_baseline_current());
    let _ = runtime.ui.send(UiEvent::StorageReady);
    on_main(&runtime, App::tick);
}

fn fail_storage(runtime: &Arc<Runtime>, error: StorageFailure) {
    runtime.storage_ready.store(false, Ordering::SeqCst);
    runtime.storage_failed.store(true, Ordering::SeqCst);
    runtime.capture_queue.wake_monitor();
    let _ = runtime.ui.send(UiEvent::StorageFailed(error));
    on_main(runtime, App::tick);
}

fn install_history(runtime: &Arc<Runtime>, history: Arc<History>) -> Result<(), StorageFailure> {
    history
        .prune(&runtime.retention())
        .map_err(|error| StorageFailure::Prune(sqlite_code(&error)))?;
    let (writer, receiver) = mpsc::channel();
    let worker = Arc::clone(runtime);
    let store = Arc::clone(&history);
    thread::Builder::new()
        .name("clipmini-history-writer".into())
        .spawn(move || run_writer(receiver, &worker, &store))
        .map_err(|error| StorageFailure::Worker(error.kind()))?;
    let _ = runtime.history.set(history);
    let _ = runtime.writer.set(writer);
    Ok(())
}

fn run_writer(receiver: Receiver<WriterMsg>, runtime: &Arc<Runtime>, history: &History) {
    while let Ok(message) = receiver.recv() {
        let event = match message {
            WriterMsg::Save {
                mut capture,
                expected_epoch,
                ack,
            } => {
                let result = history.save_with_policy(
                    &mut capture,
                    &runtime.retention(),
                    expected_epoch,
                    &runtime.epoch,
                    || true,
                    || true,
                );
                let _ = ack.send(());
                match result {
                    Ok(
                        clipmini::history::SaveOutcome::Inserted(_)
                        | clipmini::history::SaveOutcome::Refreshed(_),
                    ) => Some(UiEvent::CaptureSaved(Ok(()))),
                    Ok(
                        clipmini::history::SaveOutcome::Cancelled
                        | clipmini::history::SaveOutcome::PolicyStale
                        | clipmini::history::SaveOutcome::PolicyRejected,
                    ) => None,
                    Err(_) => Some(UiEvent::CaptureSaved(Err(()))),
                }
            }
            WriterMsg::Apply(mut action) => {
                let result = match &mut action {
                    HistoryAction::Clear => history.clear(),
                    HistoryAction::Delete { id, generation } => {
                        let result = if runtime.undo_current(*generation) {
                            history.delete_with_undo_checked(*id).map(|_| ())
                        } else {
                            history.delete(*id)
                        };
                        // A privacy boundary may have occurred while the writer was queued or deleting.
                        if !runtime.undo_current(*generation) {
                            history.discard_undo();
                            history.scrub_wal_if_needed();
                        }
                        result
                    }
                    HistoryAction::DeleteRange { ids, start, end } => history
                        .delete_ids(ids, *start, *end)
                        .map(|deleted| *ids = deleted),
                    HistoryAction::Prune => history.prune(&runtime.retention()),
                    HistoryAction::DeleteSource(source) => history.delete_source(source),
                };
                Some(UiEvent::HistoryFinished {
                    action,
                    result: result.map_err(|_| ()),
                })
            }
            WriterMsg::UndoDelete { id, generation } => {
                let result = if runtime.undo_current(generation) {
                    let retention = runtime.retention();
                    history.undo_delete(&retention).map_err(|_| ())
                } else {
                    Ok(false)
                };
                Some(UiEvent::UndoFinished {
                    id,
                    generation,
                    result,
                })
            }
            WriterMsg::TruncateWal => {
                history.scrub_wal_if_needed();
                None
            }
            WriterMsg::Shutdown(ack) => {
                history.discard_undo();
                history.scrub_wal_if_needed();
                let _ = ack.send(());
                break;
            }
        };
        if let Some(event) = event {
            let captured = matches!(event, UiEvent::CaptureSaved(Ok(())));
            let wake = captured
                || matches!(
                    event,
                    UiEvent::HistoryFinished { .. }
                        | UiEvent::UndoFinished { .. }
                        | UiEvent::CaptureSaved(Err(()))
                );
            let _ = runtime.ui.send(event);
            if wake {
                wake_ui(runtime);
            }
            if captured {
                history.checkpoint_if_needed();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        next_auto_check_time_ms, summary_result_state, SearchJob, SearchQueue, SummaryRequest,
        SummaryResultState, ThumbnailCache, ThumbnailJob, ThumbnailQueue, THUMBNAIL_CACHE_BYTES,
        THUMBNAIL_QUEUE_LIMIT, UPDATE_INTERVAL_MS,
    };
    use clipmini::{EntryKind, EntrySummary, SaveMode};

    #[test]
    fn storage_diagnostics_exclude_raw_database_errors() {
        use super::{open_failure, StorageFailure, Strings};
        use crate::macos::keychain::KeychainError;
        let failure = |code| {
            open_failure(clipmini::Error::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                Some("private content".into()),
            )))
        };
        assert!(matches!(
            failure(rusqlite::ffi::SQLITE_BUSY),
            StorageFailure::DatabaseBusy
        ));
        assert!(matches!(
            failure(rusqlite::ffi::SQLITE_CORRUPT),
            StorageFailure::InvalidDatabase
        ));
        for strings in [Strings::new(true), Strings::new(false)] {
            let message = strings.storage_failure(failure(rusqlite::ffi::SQLITE_FULL));
            assert!(!message.contains("private content"));
            assert!(message.contains("SQLite 13"));
            let key_error = |kind| strings.storage_failure(StorageFailure::Key(kind));
            assert_ne!(
                key_error(KeychainError::Missing),
                key_error(KeychainError::InvalidData)
            );
            assert!(key_error(KeychainError::Status(-25293)).contains("-25293"));
        }
    }

    #[test]
    fn feedback_is_independent_of_language() {
        use super::{CaptureProblem, FeedbackKind, PasteOutcome, Strings};
        for strings in [Strings::new(true), Strings::new(false)] {
            assert_eq!(
                PasteOutcome::AutoPasted(1).feedback(strings),
                (FeedbackKind::Success, None)
            );
            assert_eq!(
                PasteOutcome::CopiedForManualPaste(1).feedback(strings),
                (FeedbackKind::Success, Some(strings.paste_copied()))
            );
            for (outcome, text) in [
                (
                    PasteOutcome::CancelTargetChanged,
                    strings.paste_target_changed(),
                ),
                (
                    PasteOutcome::CancelTargetExited,
                    strings.paste_target_exited(),
                ),
                (
                    PasteOutcome::CancelClipboardChanged,
                    strings.paste_clipboard_changed(),
                ),
                (
                    PasteOutcome::CancelModifiersHeld,
                    strings.paste_modifiers_held(),
                ),
                (PasteOutcome::CancelStale, strings.paste_stale()),
                (PasteOutcome::Failed, strings.paste_failed()),
            ] {
                assert_eq!(
                    outcome.feedback(strings),
                    (FeedbackKind::Warning, Some(text))
                );
            }
            for (problem, text) in [
                (CaptureProblem::TooLarge, strings.capture_too_large()),
                (CaptureProblem::ReadFailed, strings.capture_read_failed()),
            ] {
                assert_eq!(problem.feedback(strings), (FeedbackKind::Warning, text));
            }
        }
    }

    #[test]
    fn first_update_check_waits_thirty_seconds() {
        assert_eq!(next_auto_check_time_ms(1_000, None, None), 31_000);
    }

    #[test]
    fn overdue_update_check_waits_for_startup() {
        let now = 2 * UPDATE_INTERVAL_MS;
        for last in [0, now - UPDATE_INTERVAL_MS] {
            assert_eq!(
                next_auto_check_time_ms(now, Some(last), None),
                now + 30_000
            );
        }
    }

    #[test]
    fn recent_update_check_respects_daily_interval_and_startup_delay() {
        let last = 1_000;
        let due = last + 86_400_000;
        assert_eq!(
            next_auto_check_time_ms(last + 60_000, Some(last), None),
            due
        );
        assert_eq!(
            next_auto_check_time_ms(due - 1, Some(last), None),
            due + 29_999
        );
        // Persisted retry/rate-limit deadline survives restarts even without a recent success.
        let retry_due = last + 12 * 60 * 60 * 1000;
        assert_eq!(
            next_auto_check_time_ms(last + 60_000, None, Some(retry_due)),
            retry_due
        );
    }

    #[test]
    fn update_check_handles_clock_skew_and_saturates_at_timestamp_limits() {
        assert_eq!(next_auto_check_time_ms(0, Some(1_000), None), 86_400_000);
        assert_eq!(
            next_auto_check_time_ms(0, Some(i64::MAX), None),
            86_400_000
        );
        assert_eq!(
            next_auto_check_time_ms(i64::MAX, Some(i64::MIN), None),
            i64::MAX
        );
    }

    pub(super) fn summary(id: i64) -> EntrySummary {
        EntrySummary {
            id,
            created_at: id,
            source_app: None,
            kind: EntryKind::Text,
            mode: SaveMode::Standard,
            summary: id.to_string(),
            size_bytes: 1,
            has_text: true,
        }
    }

    #[test]
    fn nested_menu_and_alert_restore_the_outer_guard() {
        let active = std::cell::Cell::new(false);
        {
            let _popup = super::ActivityGuard::enter(&active);
            {
                let _alert = super::ActivityGuard::enter(&active);
                assert!(active.get());
            }
            assert!(active.get());
        }
        assert!(!active.get());
    }

    #[test]
    fn resume_disarms_skip_and_preserves_replay_started_during_pause() {
        use super::{ClipboardAccess, Ordering, Runtime, Settings};
        let (sender, _events) = std::sync::mpsc::channel();
        let runtime = Runtime::new(
            Settings::default(),
            ClipboardAccess::AlwaysAllow,
            None,
            sender.clone(),
            0,
        );
        let mut coord = runtime.coord.lock();
        runtime.apply_pause(&mut coord, true, Some(4));
        coord.skip_once = Some(sender);
        let epoch = runtime.epoch.load(Ordering::SeqCst);
        let serial = runtime.next_paste_serial();
        runtime.apply_pause(&mut coord, false, Some(7));
        assert!(!runtime.paused.load(Ordering::SeqCst));
        assert!(coord.skip_once.is_none());
        assert_eq!(runtime.epoch.load(Ordering::SeqCst), epoch);
        assert_eq!(runtime.paste_serial.load(Ordering::SeqCst), serial);
        assert_eq!(coord.last_seen, 7);
        assert_eq!(coord.baseline_generation, 2);
    }

    #[test]
    fn writer_reports_each_transaction_and_drains_before_exit() {
        use super::{
            install_history, ClipboardAccess, HistoryAction, Runtime, Settings, UiEvent, WriterMsg,
        };
        use std::sync::{mpsc, Arc};

        let path = std::env::temp_dir().join(format!(
            "clipmini-writer-{}-{}.db",
            std::process::id(),
            clipmini::now_millis()
        ));
        let (ui, events) = mpsc::channel();
        let runtime = Arc::new(Runtime::new(
            Settings::default(),
            ClipboardAccess::Unknown,
            None,
            ui,
            0,
        ));
        let history = Arc::new(clipmini::History::open(&path, [0; 32]).unwrap());
        install_history(&runtime, history.clone()).unwrap();
        let writer = runtime.writer.get().unwrap();
        let save = |expected_epoch| {
            let (ack, done) = mpsc::channel();
            let capture = clipmini::Capture {
                created_at: clipmini::now_millis(),
                source_app: None,
                mode: SaveMode::TextOnly,
                representations: vec![clipmini::Representation {
                    uti: clipmini::UTI_UTF8_PLAIN_TEXT.into(),
                    data: b"entry".to_vec(),
                }],
            };
            writer
                .send(WriterMsg::Save {
                    capture,
                    expected_epoch,
                    ack,
                })
                .unwrap();
            done.recv().unwrap();
        };
        save(0);
        assert!(matches!(
            events.recv().unwrap(),
            UiEvent::CaptureSaved(Ok(()))
        ));
        let id = history.summaries(1, 0).unwrap()[0].id;
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER reject_clear BEFORE DELETE ON entries
             BEGIN SELECT RAISE(ABORT, 'simulated rollback'); END;",
            )
            .unwrap();
        save(1);
        writer.send(WriterMsg::Apply(HistoryAction::Clear)).unwrap();
        // A cancelled capture (`expected_epoch != runtime.epoch`) must not emit CaptureSaved(Ok(())).
        assert!(matches!(
            events.recv().unwrap(),
            UiEvent::HistoryFinished {
                action: HistoryAction::Clear,
                result: Err(())
            }
        ));
        assert!(history.load(id).unwrap().is_some());
        connection
            .execute_batch("DROP TRIGGER reject_clear;")
            .unwrap();
        drop(connection);
        writer
            .send(WriterMsg::Apply(HistoryAction::Delete {
                id,
                generation: 0,
            }))
            .unwrap();
        runtime.stop_writer();
        assert!(
            matches!(events.try_recv().unwrap(), UiEvent::HistoryFinished {
            action: HistoryAction::Delete { id: deleted, .. }, result: Ok(())
        } if deleted == id)
        );
        drop(runtime);
        drop(history);
        let reopened = clipmini::History::open(&path, [0; 32]).unwrap();
        assert_eq!(reopened.usage().unwrap(), (0, 0));
        drop(reopened);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn command_zero_targets_only_the_tenth_result() {
        use super::{paste_shortcut_index, paste_shortcut_key_code};
        assert_eq!(paste_shortcut_index("0", 9), None);
        assert_eq!(paste_shortcut_index("0", 10), Some(9));
        assert_eq!(paste_shortcut_index("0", 50), Some(9));
        assert_eq!(paste_shortcut_index("1", 10), Some(0));
        assert_eq!(paste_shortcut_index("9", 10), Some(8));
        assert_eq!(paste_shortcut_key_code(29, 9), None);
        assert_eq!(paste_shortcut_key_code(29, 10), Some(9));
        assert_eq!(paste_shortcut_key_code(18, 10), Some(0));
        assert_eq!(paste_shortcut_key_code(25, 10), Some(8));
        assert_eq!(paste_shortcut_key_code(0, 10), None);
    }

    #[test]
    fn fixed_candidates_exclude_new_rows_and_keep_result_order() {
        let mut s1 = summary(1);
        s1.kind = EntryKind::Image;
        let filter = super::filters::FilterSnapshot::default();
        let rows = super::filtered_summaries(&[summary(3), summary(2), s1], &filter);
        assert!(rows.iter().all(|row| row.hit.is_none()));
        assert_eq!(
            rows.iter().map(|row| row.summary.id).collect::<Vec<_>>(),
            vec![3, 2, 1]
        );
    }

    #[test]
    fn latest_search_replaces_the_pending_query() {
        let queue = SearchQueue::new();
        queue.push(SearchJob {
            token: 1,
            version: 1,
            query: "first".to_owned(),
            max_id: Some(10),
            filter: Default::default(),
            source_names: Default::default(),
        });
        queue.push(SearchJob {
            token: 2,
            version: 1,
            query: "second".to_owned(),
            max_id: Some(10),
            filter: Default::default(),
            source_names: Default::default(),
        });
        let job = queue.pop().expect("queued search");
        assert_eq!(job.token, 2);
        assert_eq!(job.query, "second");
    }

    #[test]
    fn thumbnail_queue_deduplicates_and_stays_bounded() {
        let queue = ThumbnailQueue::new();
        assert!(queue.push(ThumbnailJob {
            id: 1,
            generation: 1
        }));
        assert!(queue.push(ThumbnailJob {
            id: 1,
            generation: 1
        }));
        for id in 2..=THUMBNAIL_QUEUE_LIMIT as i64 {
            assert!(queue.push(ThumbnailJob { id, generation: 1 }));
        }
        assert!(!queue.push(ThumbnailJob {
            id: 999,
            generation: 1
        }));
        queue.clear();
        assert!(queue.push(ThumbnailJob {
            id: 7,
            generation: 2
        }));
        for id in [8, 9] {
            queue.preview(
                ThumbnailJob { id, generation: 2 },
                super::PreviewRequest {
                    request: id as u64,
                    kind: super::PreviewKind::Image,
                },
            );
        }
        let (job, preview) = queue.pop();
        assert_eq!(job.id, 9);
        assert_eq!(preview.unwrap().request, 9);
        assert_eq!(queue.pop().0.id, 7);
    }

    #[test]
    fn thumbnail_cache_evicts_the_least_recently_read_image() {
        let half = THUMBNAIL_CACHE_BYTES / 2;
        let mut cache = ThumbnailCache::default();
        cache.insert(1, "first", half);
        cache.insert(2, "second", half);
        assert_eq!(cache.get(1), Some("first"));
        assert_eq!(cache.insert(3, "third", 1), vec![2]);
        assert_eq!(cache.get(1), Some("first"));
    }

    #[test]
    fn thumbnail_cache_returns_ids_evicted_by_budget() {
        let half = THUMBNAIL_CACHE_BYTES / 2;
        let mut cache: ThumbnailCache<()> = ThumbnailCache::default();
        assert!(cache.insert(1, (), half).is_empty());
        assert!(cache.insert(2, (), half).is_empty());
        assert_eq!(cache.insert(3, (), 1), vec![1]);
        assert!(cache.get(1).is_none());
        assert!(cache.get(2).is_some());
        assert!(cache.get(3).is_some());
        assert!(cache.bytes <= THUMBNAIL_CACHE_BYTES);
    }

    #[test]
    fn stale_summary_results_are_rejected_by_token_or_version() {
        let request = SummaryRequest {
            token: 7,
            apply_on_open: true,
            version: 3,
            open_token: 1,
            requested_limit: crate::config::SNAPSHOT_LIMIT,
        };
        assert_eq!(
            summary_result_state(Some(&request), 6, 3),
            SummaryResultState::Ignore
        );
        assert_eq!(
            summary_result_state(Some(&request), 7, 4),
            SummaryResultState::Stale
        );
        assert_eq!(
            summary_result_state(Some(&request), 7, 3),
            SummaryResultState::Current
        );
        assert_eq!(summary_result_state(None, 7, 3), SummaryResultState::Ignore);
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;
    use crate::ui::{about, menu, settings};

    // Keep the system's global shortcuts available while exercising the recorder.
    pub(super) struct TestHotKeyManager(RefCell<HashSet<HotKey>>);

    impl TestHotKeyManager {
        pub(super) fn new() -> global_hotkey::Result<Self> {
            Ok(Self(RefCell::default()))
        }

        pub(super) fn register(&self, key: HotKey) -> global_hotkey::Result<()> {
            if !self.0.borrow_mut().insert(key) {
                return Err(global_hotkey::Error::AlreadyRegistered(key));
            }
            Ok(())
        }

        pub(super) fn unregister(&self, key: HotKey) -> global_hotkey::Result<()> {
            if !self.0.borrow_mut().remove(&key) {
                return Err(global_hotkey::Error::FailedToUnRegister(key));
            }
            Ok(())
        }
    }

    // libtest runs even single-threaded tests on a worker. Run AppKit checks
    // on the process main thread in a dedicated copy of the test executable.
    const NATIVE_TEST: &str = "CLIPMINI_SETTINGS_TEST";

    #[used]
    #[unsafe(link_section = "__DATA,__mod_init_func")]
    static RUN_APPKIT_TEST: extern "C" fn() = run_appkit_test;

    extern "C" fn run_appkit_test() {
        let Ok(test) = std::env::var(NATIVE_TEST) else {
            return;
        };
        crate::macos::bridge::pool(|| {
            let mtm = MainThreadMarker::new().unwrap();
            NSApplication::sharedApplication(mtm);
            let actions = Actions::new(mtm, Weak::new());
            match test.as_str() {
                "tabs" => {
                    for zh in [true, false] {
                        settings::tests::check_tabs(mtm, &actions, Strings::new(zh));
                    }
                }
                "shortcut_controls" => {
                    for zh in [true, false] {
                        settings::tests::check_shortcut_controls(mtm, &actions, Strings::new(zh));
                    }
                }
                "ocr_transfer" => check_ocr_transfer(mtm),
                "deferred_windows" => check_deferred_windows(mtm),
                "panel_actions" => check_panel_actions(mtm),
                "storage_retry" => check_storage_retry(mtm),
                "undo" => undo::tests::check_undo(mtm),
                "edits" => check_settings_edits(mtm),
                "menus" => {
                    for zh in [true, false] {
                        menu::tests::check_menus(mtm, &actions, Strings::new(zh));
                    }
                }
                "updates" => check_updates(mtm),
                _ => panic!("unknown settings test"),
            }
        });
        println!("settings test passed");
    }

    fn run_native(test: &str) {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .env(NATIVE_TEST, test)
            .args(["--list", "--exact", "settings"])
            .output()
            .unwrap();
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("settings test passed"),
            "{output:?}"
        );
    }

    #[test]
    fn four_tabs_fit_in_chinese_and_english() {
        run_native("tabs");
    }

    #[test]
    fn shortcut_controls_reflect_recording_and_cleared_states() {
        run_native("shortcut_controls");
    }

    #[test]
    fn shortcut_clearing_and_history_autosave_reach_preferences() {
        run_native("edits");
    }

    #[test]
    fn ocr_transfer_retains_edits_until_success_or_explicit_close() {
        run_native("ocr_transfer");
    }

    #[test]
    fn single_delete_can_be_undone_until_discard_or_expiry() {
        run_native("undo");
    }

    #[test]
    fn storage_retry_recovers_after_startup_cleanup_fails() {
        run_native("storage_retry");
    }

    fn check_storage_retry(mtm: MainThreadMarker) {
        let path = std::env::temp_dir().join(format!("clipmini-retry-{}.db", std::process::id()));
        let history = Arc::new(History::open(&path, [1; 32]).unwrap());
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("ALTER TABLE entries RENAME TO unavailable")
            .unwrap();
        let app = App::new_with(
            mtm,
            Settings::default(),
            ClipboardAccess::AlwaysDeny,
            Some(history.clone()),
            Some(NSPasteboard::pasteboardWithUniqueName()),
        );
        app.ui.settings.replace(Some(SettingsWindow::new(mtm, &app.actions, app.ui.strings)));
        let receive = || {
            let event = app
                .ui_rx
                .borrow()
                .recv_timeout(Duration::from_secs(3))
                .unwrap();
            app.handle_ui_event(event);
        };
        receive();
        assert!(matches!(
            app.storage_failure.get(),
            Some(StorageFailure::Prune(_))
        ));
        assert!(app.has_error(Recovery::Storage));
        assert!(app.runtime.writer.get().is_none());
        app.retry_storage();
        app.retry_storage();
        assert!(app.storage_failure.get().is_none());
        receive();
        assert!(app.has_error(Recovery::Storage));
        db.execute_batch("ALTER TABLE unavailable RENAME TO entries")
            .unwrap();
        settings::tests::click_storage_retry(app.ui.settings.borrow().as_ref().unwrap());
        receive();
        assert!(!app.has_error(Recovery::Storage));
        assert!(!app.runtime.storage_failed.load(Ordering::SeqCst));
        assert!(app.runtime.storage_ready.load(Ordering::SeqCst));
        assert!(Arc::ptr_eq(&history, &app.runtime.history().unwrap()));
        assert!(app.runtime.writer.get().is_some());
        app.runtime.stop_writer();
        drop(db);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn native_windows_guard_modal_hotkeys_deferred_presentations_and_paused_permissions() {
        run_native("deferred_windows");
    }

    fn check_deferred_windows(mtm: MainThreadMarker) {
        let board = NSPasteboard::pasteboardWithUniqueName();
        let app = App::new_with(
            mtm,
            Settings::default(),
            ClipboardAccess::Unknown,
            None,
            Some(board.clone()),
        );
        app.runtime.paused.store(true, Ordering::SeqCst);
        app.update_permission_windows();
        assert_eq!(app.runtime.access(), pasteboard::access_behavior(&board));
        assert!(app.runtime.paused.load(Ordering::SeqCst));
        let binding = &app.bindings[Shortcut::Panel as usize];
        binding.registered.set(true);
        {
            let _menu = app.modal_guard();
            for state in [HotKeyState::Pressed, HotKeyState::Released] {
                app.hotkeys.borrow_mut().push_back(GlobalHotKeyEvent {
                    id: binding.key.get().unwrap().id(),
                    state,
                });
                app.tick();
                assert!(app.hotkeys.borrow().is_empty());
                assert_eq!(binding.down.get(), state == HotKeyState::Pressed);
                assert!(!app.panel_visible());
            }
        }
        commands::tests::check_deferred_presentations(&app);
        let _observers = system::install_observers(app.runtime.clone());
        crate::ui::compose::tests::check_key_notifications(&app, mtm);
        let _: () = unsafe { objc2::msg_send![&*board, releaseGlobally] };
    }

    #[test]
    fn empty_selection_and_stale_results_cannot_act_on_the_highlight() {
        run_native("panel_actions");
    }

    fn check_panel_actions(mtm: MainThreadMarker) {
        let app = App::with_clipboard_baseline(
            mtm,
            Settings::default(),
            ClipboardAccess::AlwaysDeny,
            None,
            None,
            0,
        );
        let (writer, requests) = mpsc::channel();
        assert!(app.runtime.writer.set(writer).is_ok());
        app.update_mode();
        app.refresh_status();
        assert!(app.ui.panel.borrow().is_none());
        let panel = app.panel();
        app.fixed_history
            .replace(vec![tests::summary(11), tests::summary(12)]);
        panel.set_rows(app.row_models());
        let key_down = |code, key: &str, flags| {
            let chars = NSString::from_str(key);
            let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
                NSEventType::KeyDown, objc2_foundation::NSPoint::ZERO, flags,
                0.0, 0, None, &chars, &chars, false, code,
            ).unwrap();
            app.handle_key(&event)
        };
        let press = |code, key: &str| assert!(key_down(code, key, NSEventModifierFlags::Command));
        let plain = |code, key: &str| key_down(code, key, NSEventModifierFlags::empty());
        panel.window.orderFront(None);
        panel.focus_search();
        panel.search.setStringValue(&NSString::from_str("1"));
        app.search_query.replace("1".into());
        assert!(panel.search_has_focus());
        assert!(!plain(49, " "));
        let chars = NSString::from_str("y");
        let preview_key = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
            NSEventType::KeyDown, objc2_foundation::NSPoint::ZERO, NSEventModifierFlags::Command,
            0.0, panel.window.windowNumber(), None, &chars, &chars, false, 16,
        ).unwrap();
        {
            let _modal = app.modal_guard();
            assert!(!app.handle_local_event(&preview_key));
            assert!(!panel.expanded());
        }
        assert!(app.handle_local_event(&preview_key));
        assert!(panel.expanded());
        let preview = panel.window.childWindows().unwrap().iter().find(|window| panel.owns_window(window)).unwrap();
        assert!(panel.owns_window(&panel.window));
        assert!(plain(0, "a"));
        assert!(key_down(0, "A", NSEventModifierFlags::Shift));
        assert!(plain(51, "\u{7f}"));
        assert!(key_down(9, "v", NSEventModifierFlags::Command));
        assert!(key_down(51, "\u{7f}", NSEventModifierFlags::Command));
        assert!(key_down(4, "h", NSEventModifierFlags::Control));
        assert!(!key_down(12, "q", NSEventModifierFlags::Command));
        assert!(plain(125, "\u{f701}"));
        assert_eq!(panel.expanded_id(), Some(12));
        assert!(plain(126, "\u{f700}"));
        assert_eq!(panel.expanded_id(), Some(11));
        assert!(panel.expanded());
        assert!(plain(49, " "));
        assert!(!panel.expanded());
        assert!(!panel.owns_window(&preview));
        assert_eq!(panel.search.stringValue().to_string(), "1");
        for id in [11, 12, 11, 12] {
            app.toggle_multi(id, false);
        }
        assert_eq!(panel.selected().unwrap().summary.id, 11);
        press(51, "\u{7f}");
        app.delete_selected();
        assert!(requests.try_recv().is_err());
        assert!(plain(49, " "));
        assert_eq!(
            app.commands.selection.borrow().as_deref(),
            Some([11].as_slice())
        );
        assert!(plain(49, " "));
        app.toggle_multi(12, false);
        press(51, "\u{7f}");
        assert!(
            matches!(requests.try_recv(), Ok(WriterMsg::Apply(HistoryAction::DeleteRange { ids, .. })) if ids == [12])
        );
        app.cancel_multi();
        assert!(!key_down(51, "\u{7f}", NSEventModifierFlags::Command));
        assert!(requests.try_recv().is_err());
        panel.reset_search();
        app.search_query.replace(String::new());
        press(51, "\u{7f}");
        assert!(matches!(
            requests.try_recv(),
            Ok(WriterMsg::Apply(HistoryAction::Delete { id: 11, .. }))
        ));

        let result = SearchResult {
            summary: tests::summary(12),
            hit: Some(clipmini::history::SearchHit {
                snippet: "private".into(),
                range: 0..1,
                source: false,
            }),
        };
        app.search_active.set(true);
        app.search_pending.set(true);
        app.search_query.replace("p".into());
        panel.search.setStringValue(&NSString::from_str("p"));
        let token = app.runtime.search_token.load(Ordering::SeqCst);
        let version = app.runtime.search_version.load(Ordering::SeqCst);
        app.handle_search_result(token, version, "old", Ok(Vec::new()));
        assert!(app.search_pending.get());
        assert!(!key_down(51, "\u{7f}", NSEventModifierFlags::Command));
        assert!(requests.try_recv().is_err());
        press(19, "2");
        app.handle_search_result(token, version, "p", Ok(vec![result.clone()]));
        assert!(!app.search_pending.get());
        assert!(app.pending_search_view.borrow().is_some());
        press(19, "2");
        assert_eq!(panel.selected().unwrap().summary.id, 11);
        panel.reset_search();
        app.search_typed();
        app.handle_search_result(token, version, "p", Ok(vec![result.clone()]));
        assert!(matches!(
            *app.pending_search_view.borrow(),
            Some(PendingSearchView::History)
        ));
        press(19, "2");
        assert!(key_down(
            19,
            "™",
            NSEventModifierFlags::Command | NSEventModifierFlags::Option
        ));
        assert_eq!(panel.selected().unwrap().summary.id, 11);
        assert!(app.errors.borrow().is_empty());
        app.clear_search_state();
        assert!(app.rows_current());
        assert!(app.shortcut_help().contains("⌥⌘1–9 / ⌥⌘0"));

        let mut image_row = tests::summary(13);
        image_row.kind = EntryKind::Image;
        image_row.has_text = false;
        app.fixed_history
            .replace(vec![tests::summary(11), image_row]);
        panel.set_rows(app.row_models());
        assert!(key_down(
            19,
            "™",
            NSEventModifierFlags::Command | NSEventModifierFlags::Option
        ));
        assert_eq!(panel.selected().unwrap().summary.id, 13);
        assert!(app.has_error(Recovery::Paste));
        assert_eq!(
            app.status_text().as_deref(),
            Some(app.ui.strings.paste_no_text())
        );
        app.resolve_error(Recovery::Paste);
        // Multi-selection persists across search changes and validates hidden non-text entries.
        app.toggle_multi(13, false);
        panel.search.setStringValue(&NSString::from_str("11"));
        app.update_search("11".into());
        assert_eq!(
            app.commands.selection.borrow().as_deref(),
            Some([13].as_slice())
        );
        app.toggle_multi(11, false);
        assert_eq!(
            app.commands.selection.borrow().as_deref(),
            Some([13, 11].as_slice())
        );
        panel.set_rows(vec![RowModel::new(
            tests::summary(11),
            String::new(),
            String::new(),
            String::new(),
            Some(1),
        )]);
        app.merge_selected();
        assert!(app.status_text().is_some());
        app.cancel_multi();
        panel.reset_search();
        app.clear_search_state();
        app.fixed_history
            .replace(vec![tests::summary(11), tests::summary(12)]);
        panel.set_rows(app.row_models());

        app.search_results.replace(Some(vec![result]));
        app.set_hide_previews(true);
        let hidden = app.row_models();
        assert!(hidden[0].hit.is_none());
        assert_ne!(hidden[0].summary.summary, "12");
        app.set_hide_previews(false);
        let shown = app.row_models();
        assert_eq!(shown[0].hit.as_ref().unwrap().snippet, "private");
        assert_eq!(shown[0].summary.summary, "12");

        app.handle_ui_event(UiEvent::CaptureProblem(CaptureProblem::TooLarge));
        assert!(!app.has_error(Recovery::Save));
        assert_eq!(
            app.status_text().as_deref(),
            Some(app.ui.strings.capture_too_large())
        );
        app.handle_ui_event(UiEvent::CaptureProblem(CaptureProblem::ReadFailed));
        assert!(!app.has_error(Recovery::Save));
        assert_eq!(
            app.status_text().as_deref(),
            Some(app.ui.strings.capture_read_failed())
        );
        app.transient.take();
        app.handle_ui_event(UiEvent::CaptureSaved(Err(())));
        assert!(app.has_error(Recovery::Save));
        app.runtime.secure_input.store(false, Ordering::SeqCst);
        assert_eq!(
            app.status_text().as_deref(),
            Some(app.ui.strings.loading_history())
        );
        app.runtime.storage_ready.store(true, Ordering::SeqCst);
        assert_eq!(
            app.status_text().as_deref(),
            Some(
                app.ui
                    .strings
                    .clipboard_access_label(ClipboardAccess::AlwaysDeny)
            )
        );
        app.runtime.locked.store(true, Ordering::SeqCst);
        assert_eq!(app.status_text().as_deref(), Some(app.ui.strings.locked()));
        app.runtime.locked.store(false, Ordering::SeqCst);
        app.runtime.paused.store(true, Ordering::SeqCst);
        app.refresh_pause_menu();
        assert_eq!(app.status_text().as_deref(), Some(app.ui.strings.paused()));
        app.runtime.paused.store(false, Ordering::SeqCst);
        app.refresh_pause_menu();
        app.handle_ui_event(UiEvent::CaptureSaved(Ok(())));
        assert!(!app.has_error(Recovery::Save));
        app.handle_paste_outcome(PasteOutcome::Failed);
        app.handle_ui_event(UiEvent::CaptureSaved(Err(())));
        app.show_feedback(FeedbackKind::Success, "done");
        app.transient.take();
        assert_eq!(
            app.status_text().as_deref(),
            Some(app.ui.strings.paste_failed())
        );
        app.resolve_error(Recovery::Paste);
        assert!(app.has_error(Recovery::Save));
        app.update_failed("download");
        assert_eq!(app.status_text().as_deref(), Some("download"));
        app.update_prepared();
        assert!(app.has_error(Recovery::Save));
        app.handle_ui_event(UiEvent::CaptureSaved(Ok(())));
        assert!(!app.has_error(Recovery::Save));
        let queue = Arc::new(ThumbnailQueue::new());
        app.thumbnail_queue.replace(Some(queue.clone()));
        press(16, "y");
        assert!(panel.expanded());
        let active_preview = panel
            .window
            .childWindows()
            .unwrap()
            .iter()
            .find(|window| panel.owns_window(window))
            .unwrap();
        let (job, request) = queue.pending.lock().unwrap().preview.take().unwrap();
        panel.set_preview(job.id, request.request, Some(PreviewBody::Text(Arc::new("preview".into()))));
        press(3, "f");
        assert!(app.panel_owns_key_window(Some(&panel.window)));
        assert!(app.panel_owns_key_window(Some(&active_preview)));
        assert!(!app.panel_owns_key_window(None));
        app.toggle_panel();
        assert!(!panel.expanded());
        assert!(app.fixed_history.borrow().is_empty());
        assert!(Rc::ptr_eq(&app.panel(), &panel));
        app.release_panel_at.set(Some(Instant::now()));
        app.tick();
        assert!(app.ui.panel.borrow().is_none());
        assert!(!Rc::ptr_eq(&app.panel(), &panel));
    }

    fn check_ocr_transfer(mtm: MainThreadMarker) {
        let app = App::with_clipboard_baseline(
            mtm,
            Settings::default(),
            ClipboardAccess::AlwaysDeny,
            None,
            None,
            0,
        );
        app.ensure_ocr_window();
        let slot = app.ui.ocr.borrow();
        let window = slot.as_ref().unwrap();
        let submit = |copy_only| {
            let serial = app.runtime.next_paste_serial();
            app.ocr_transfer.set(Some(OcrTransfer {
                generation: app.runtime.ocr_generation.load(Ordering::SeqCst),
                serial,
                copy_only,
            }));
            if !copy_only {
                window.hide_for_paste();
            }
            serial
        };
        for success in [
            PasteOutcome::AutoPasted(1),
            PasteOutcome::CopiedForManualPaste(1),
        ] {
            app.ocr_source.set(Some(5));
            window.present_result("edited text", app.ui.strings);
            let serial = submit(false);
            app.runtime.cancel_paste_tasks();
            app.handle_ui_event(UiEvent::PasteOutcome(serial, PasteOutcome::CancelStale));
            assert!(window.window.isVisible());
            assert_eq!(window.text(), "edited text");
            assert_eq!(window.status_text(), app.ui.strings.paste_stale());
            let copy = submit(true);
            app.handle_ui_event(UiEvent::PasteOutcome(
                copy,
                PasteOutcome::CopiedForManualPaste(2),
            ));
            assert_eq!(window.status_text(), app.ui.strings.t("已复制", "Copied"));
            assert_eq!(window.text(), "edited text");
            let retry = submit(false);
            app.handle_ui_event(UiEvent::PasteOutcome(serial, PasteOutcome::Failed));
            assert!(!window.window.isVisible());
            app.handle_ui_event(UiEvent::PasteOutcome(retry, success));
            assert!(window.text().is_empty());
            assert!(app.ocr_source.get().is_none());
        }
        app.ocr_source.set(Some(6));
        window.present_result("discard", app.ui.strings);
        let serial = submit(false);
        app.close_ocr_window(false);
        app.handle_ui_event(UiEvent::PasteOutcome(serial, PasteOutcome::Failed));
        assert!(!window.window.isVisible());
        assert!(window.text().is_empty());
    }

    fn check_settings_edits(mtm: MainThreadMarker) {
        use objc2_foundation::{ns_string, NSUserDefaults};
        let preferences = NSUserDefaults::standardUserDefaults();
        let saved = [
            ns_string!("toggleShortcut"),
            ns_string!("pauseShortcut"),
            ns_string!("plainPasteShortcut"),
            ns_string!("retentionMaxMib"),
            ns_string!("retentionMaxEntries"),
            ns_string!("retentionMaxDays"),
            ns_string!("maxEntryMib"),
            ns_string!("excludedFileTypes"),
        ]
        .map(|key| (key, preferences.objectForKey(key)));
        let app = App::with_clipboard_baseline(
            mtm,
            Settings::default(),
            ClipboardAccess::AlwaysDeny,
            None,
            None,
            0,
        );
        MAIN_APP.with(|slot| slot.replace(app.weak.clone()));
        let window = SettingsWindow::new(mtm, &app.actions, app.ui.strings);
        app.ui.settings.replace(Some(window));
        app.refresh_shortcuts();
        let slot = app.ui.settings.borrow();
        let settings = slot.as_ref().unwrap();
        let test_database =
            std::env::temp_dir().join(format!("clipmini-limit-{}.db", std::process::id()));
        settings::tests::check_history_edits(settings, &app, || {
            let history = Arc::new(History::open(&test_database, [2; 32]).unwrap());
            app.runtime.history.set(history).unwrap();
        });
        check_capacity_confirmation(&app, settings);
        for action in Shortcut::ALL {
            let key =
                hotkey::default_hotkey(action).unwrap_or_else(|| "Control+KeyB".parse().unwrap());
            app.record_shortcut(action, key);
            assert_eq!(defaults::load_settings().shortcut(action), Some(key));
            assert!(app.shortcut_help().contains(&hotkey::display(&key)));
            settings::tests::click_clear(settings, action);
            assert!(app
                .shortcut_help()
                .contains(app.ui.strings.hotkey_not_set()));
            assert_eq!(app.bindings[action as usize].key.get(), None);
            assert_eq!(defaults::load_settings().shortcut(action), None);
        }
        assert_eq!(
            defaults::load_settings().shortcuts,
            [None; Shortcut::ALL.len()]
        );
        check_recording(&app);
        MAIN_APP.with(|slot| slot.take());
        drop(slot);
        drop(app);
        std::fs::remove_file(test_database).unwrap();
        for (key, value) in saved {
            unsafe { preferences.setObject_forKey(value.as_deref(), key) };
        }
    }

    fn check_capacity_confirmation(app: &App, settings: &SettingsWindow) {
        for (response, expected) in [
            (NSAlertFirstButtonReturn, None),
            (
                NSAlertSecondButtonReturn,
                Some(256 * clipmini::constants::MIB),
            ),
        ] {
            let mtm = app.mtm;
            let dismissed = Rc::new(Cell::new(false));
            let dismissed_flag = Rc::clone(&dismissed);
            let stop = RcBlock::new(move |timer: NonNull<NSTimer>| {
                if NSApplication::sharedApplication(mtm).modalWindow().is_some() {
                    dismissed_flag.set(true);
                    NSApplication::sharedApplication(mtm).stopModalWithCode(response);
                    unsafe { timer.as_ref().invalidate() };
                }
            });
            // Deliver the response only to the test process's native modal loop.
            let timer = unsafe {
                let timer = NSTimer::timerWithTimeInterval_repeats_block(0.02, true, &stop);
                NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
                NSRunLoop::mainRunLoop()
                    .addTimer_forMode(&timer, objc2_app_kit::NSModalPanelRunLoopMode);
                timer
            };
            settings.set_capacity(Some(256 * clipmini::constants::MIB));
            app.apply_history_settings();
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(3) {
                NSRunLoop::mainRunLoop().runUntilDate(
                    &objc2_foundation::NSDate::dateWithTimeIntervalSinceNow(0.01),
                );
                if dismissed.get()
                    && settings.selected_capacity() == expected
                    && app.runtime.retention().max_bytes == expected
                    && defaults::load_settings().retention.max_bytes == expected
                {
                    break;
                }
            }
            timer.invalidate();
            assert!(dismissed.get());
            assert_eq!(settings.selected_capacity(), expected);
            assert_eq!(app.runtime.retention().max_bytes, expected);
            assert_eq!(defaults::load_settings().retention.max_bytes, expected);
        }
        settings.set_capacity(None);
        app.apply_history_settings();
        assert_eq!(app.runtime.retention().max_bytes, None);
        assert_eq!(defaults::load_settings().retention.max_bytes, None);
    }

    fn check_recording(app: &App) {
        use NSEventModifierFlags as Flags;
        let press = |action, code, flags| {
            let chars = NSString::from_str("\u{7f}");
            let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
                NSEventType::KeyDown, objc2_foundation::NSPoint::ZERO, flags, 0.0, 0, None,
                &chars, &chars, false, code,
            ).unwrap();
            app.capture_hotkey(action, &event);
        };
        let modifiers = Flags::Command | Flags::Control | Flags::Option | Flags::Shift;
        for (action, other, code) in [
            (Shortcut::Panel, Shortcut::Pause, 51),
            (Shortcut::Pause, Shortcut::Panel, 117),
            (Shortcut::PlainPaste, Shortcut::Panel, 51),
        ] {
            let binding = &app.bindings[action as usize];
            app.toggle_hotkey_recording(action);
            press(action, 51, modifiers);
            let key = binding.key.get().unwrap();
            assert!(binding.registered.get());
            assert_eq!(defaults::load_settings().shortcut(action), Some(key));
            app.toggle_hotkey_recording(other);
            let event = GlobalHotKeyEvent {
                id: key.id(),
                state: HotKeyState::Pressed,
            };
            app.handle_hotkey_event(event);
            assert!(binding.down.get());
            assert_eq!(app.hotkey_recording.get(), Some(other));
            assert_eq!(app.bindings[other as usize].key.get(), None);
            app.toggle_hotkey_recording(action);
            press(action, 53, Flags::empty());
            assert_eq!(app.hotkey_recording.get(), None);
            assert_eq!(binding.key.get(), Some(key));
            app.toggle_hotkey_recording(action);
            press(action, code, Flags::empty());
            assert_eq!(app.hotkey_recording.get(), None);
            assert_eq!(binding.key.get(), None);
            assert!(!binding.registered.get());
            assert!(!binding.down.get());
            app.handle_hotkey_event(event);
            assert!(!binding.down.get());
            assert!(app
                .hotkey_manager
                .borrow()
                .as_ref()
                .unwrap()
                .0
                .borrow()
                .is_empty());
            assert_eq!(
                app.runtime.settings.read().unwrap().shortcuts,
                [None; Shortcut::ALL.len()]
            );
            assert_eq!(
                defaults::load_settings().shortcuts,
                [None; Shortcut::ALL.len()]
            );
        }
    }

    #[test]
    fn status_and_app_menus_share_update_title() {
        run_native("menus");
    }

    #[test]
    fn manual_and_background_checks_reach_settings() {
        run_native("updates");
    }

    fn check_updates(mtm: MainThreadMarker) {
        let actions = Actions::new(mtm, Weak::new());
        let settings = SettingsWindow::new(mtm, &actions, Strings::new(true));
        let tab = settings.about();
        let releases = updates::Releases::default();
        let background = Cell::new(0);
        let record = |_: &updates::Releases| background.set(background.get() + 1);
        App::finish_update_check(None, Ok(&releases), record);
        assert_eq!(background.get(), 1);
        App::finish_update_check(Some(&settings), Ok(&releases), record);
        assert_eq!(about::tests::status(tab), "已是最新版本");
        assert_eq!(background.get(), 2);

        let manual = Rc::new(Cell::new(0));
        let count = manual.clone();
        tab.set_on_update_checked(move |_| count.set(count.get() + 1));
        about::tests::start_manual_check(tab);
        tab.apply_releases(&releases);
        assert_eq!(about::tests::status(tab), "正在检查更新…");
        assert_eq!(manual.get(), 0);
        App::finish_update_check(Some(&settings), Ok(&releases), record);
        assert_eq!(about::tests::status(tab), "已是最新版本");
        assert_eq!(manual.get(), 1);
        assert_eq!(background.get(), 2);
        about::tests::start_manual_check(tab);
        App::finish_update_check(Some(&settings), Err(&updates::CheckError::Offline), record);
        assert_eq!(about::tests::status(tab), "网络未连接，请联网后重试");
        assert_eq!(manual.get(), 1);
        assert_eq!(background.get(), 2);
    }
}
