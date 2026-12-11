//! Application state: threads, history lifecycle, menu/panel coordination and
//! focus-aware clipboard replay. All AppKit work stays on the main thread.

use std::cell::{Cell, OnceCell, RefCell};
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
use clipmini::{is_image_uti, Capture, EntryKind, EntrySummary, History, Retention};
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::AllocAnyThread;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSAboutPanelOptionApplicationName, NSAboutPanelOptionApplicationVersion,
    NSAboutPanelOptionCredits, NSAboutPanelOptionVersion, NSAlert, NSAlertFirstButtonReturn,
    NSAlertSecondButtonReturn, NSApplication, NSBitmapImageRep, NSEvent, NSEventMask,
    NSEventModifierFlags, NSEventType, NSImage, NSModalResponseOK, NSOpenPanel, NSPasteboard,
    NSWindow,
};
use objc2_foundation::{
    ns_string, NSAttributedString, NSData, NSDictionary, NSRunLoop, NSRunLoopCommonModes, NSSize,
    NSString, NSTimer,
};

use crate::clipboard;
use crate::config::{
    ClipboardAccess, FrontmostApp, OcrOutcome, PasteOutcome, RowModel, Settings, TargetSnapshot,
    UiEvent, EMPTY_LIST_HEIGHT, HISTORY_DB_FILE, MAX_VISIBLE_ROWS, MODIFIER_POLL_INTERVAL,
    PANEL_BOTTOM_MARGIN, PANEL_MIN_WIDTH, PANEL_SIDE_MARGIN, PANEL_TOP_MARGIN, PANEL_WIDTH,
    RETENTION_MAX_DAYS, RETENTION_MAX_ENTRIES, RETENTION_MIN_DAYS, RETENTION_MIN_ENTRIES,
    ROW_HEIGHT, SNAPSHOT_LIMIT, STATUS_TRANSIENT_DURATION, TOAST_DURATION,
};
use crate::macos::{
    defaults, image, keychain, keys, login, ocr, pasteboard, screen, system, text_input, window,
};
use crate::paste::{self, PasteRequest, PasteSource};
use crate::ui::actions::Actions;
use crate::ui::ocr::OcrWindow;
use crate::ui::onboarding::OnboardingWindow;
use crate::ui::settings::SettingsWindow;
use crate::ui::strings::Strings;
use crate::ui::Ui;

/// Serialized metadata coordination between the capture monitor, clipboard
/// replay and the panel's own actions.
pub struct ClipboardCoord {
    inner: Mutex<CoordInner>,
}

pub struct CoordInner {
    pub last_seen: i64,
    pub self_write: Option<i64>,
    pub baseline_generation: u64,
}

impl ClipboardCoord {
    fn new(initial_count: i64) -> Self {
        Self {
            inner: Mutex::new(CoordInner {
                last_seen: initial_count,
                self_write: None,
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
    pub capture_busy: AtomicBool,
    pub capture_serial: AtomicU64,
    pub capture_serial_last: AtomicU64,
    pub capture_started_ms: AtomicU64,
    pub frontmost: RwLock<Option<FrontmostApp>>,
    pub target: RwLock<Option<TargetSnapshot>>,
    pub coord: ClipboardCoord,
    board_name: Option<String>,
    pub ui: Sender<UiEvent>,
    pub history: OnceLock<Arc<History>>,
    pub writer: OnceLock<Sender<WriterMsg>>,
    pub own_pid: i32,
    pub own_bundle: Option<String>,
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
            capture_busy: AtomicBool::new(false),
            capture_serial: AtomicU64::new(0),
            capture_serial_last: AtomicU64::new(0),
            capture_started_ms: AtomicU64::new(0),
            frontmost: RwLock::new(None),
            target: RwLock::new(None),
            coord: ClipboardCoord::new(initial_count),
            board_name,
            ui,
            history: OnceLock::new(),
            writer: OnceLock::new(),
            own_pid: system::own_pid(),
            own_bundle: system::own_bundle_id(),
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
        let board = self.board();
        let mut coord = self.coord.lock();
        let count = pasteboard::change_count(&board);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        if let Some(count) = count {
            coord.last_seen = count;
        }
        coord.self_write = None;
        coord.baseline_generation = coord.baseline_generation.wrapping_add(1);
    }

    /// Pause/resume and baseline in one coordination boundary so copies made
    /// while paused cannot be captured after a fast resume.
    pub fn set_paused_and_reset_baseline_current(&self, paused: bool) {
        let board = self.board();
        let mut coord = self.coord.lock();
        let count = pasteboard::change_count(&board);
        self.paused.store(paused, Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        if let Some(count) = count {
            coord.last_seen = count;
        }
        coord.self_write = None;
        coord.baseline_generation = coord.baseline_generation.wrapping_add(1);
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
}

/// Serialized writes. The writer never touches AppKit and never runs on the
/// main thread.
pub enum WriterMsg {
    Save {
        capture: Capture,
        retention: Retention,
        expected_epoch: u64,
        ack: Sender<()>,
    },
    Clear,
    Delete(i64),
    Prune(Retention),
    DeleteSource(String),
}

/// One latest-query slot. A newer query replaces an older pending one; the
/// active query notices the token change and stops at its next boundary.
struct SearchJob {
    token: u64,
    version: u64,
    query: String,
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

const THUMBNAIL_QUEUE_LIMIT: usize = 32;

#[derive(Clone, Copy)]
struct ThumbnailJob {
    id: i64,
    generation: u64,
}

struct ThumbnailQueue {
    pending: Mutex<VecDeque<ThumbnailJob>>,
    ready: Condvar,
}

impl ThumbnailQueue {
    fn new() -> Self {
        Self {
            pending: Mutex::new(VecDeque::new()),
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
        if pending.iter().any(|queued| queued.id == job.id) {
            return true;
        }
        if pending.len() >= THUMBNAIL_QUEUE_LIMIT {
            return false;
        }
        pending.push_back(job);
        self.ready.notify_one();
        true
    }

    fn clear(&self) {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    fn pop(&self) -> Option<ThumbnailJob> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(job) = pending.pop_front() {
                return Some(job);
            }
            pending = self
                .ready
                .wait(pending)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

/// One in-flight OCR request plus at most one latest replacement. The slot
/// holds only an entry id and generation; image bytes are loaded by the worker.
#[derive(Clone, Copy)]
struct OcrJob {
    id: i64,
    generation: u64,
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
struct ThumbnailCache<T = Retained<NSImage>> {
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
    fn get(&self, id: i64) -> Option<T> {
        self.entries.get(&id).map(|entry| entry.image.clone())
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
                let result = history.search(&job.query, SNAPSHOT_LIMIT, || {
                    runtime.search_token.load(Ordering::SeqCst) == job.token
                        && runtime.search_version.load(Ordering::SeqCst) == job.version
                });
                let rows = match result {
                    Ok(Some(rows)) => Ok(rows),
                    Ok(None) => continue,
                    Err(_) => Err(()),
                };
                let _ = ui.send(UiEvent::SearchResults {
                    token: job.token,
                    version: job.version,
                    query: job.query,
                    rows,
                });
            }
        })
        .is_ok()
}

fn spawn_thumbnail_worker(
    runtime: Arc<Runtime>,
    history: Arc<History>,
    queue: Arc<ThumbnailQueue>,
    ui: Sender<UiEvent>,
) -> bool {
    thread::Builder::new()
        .name("clipmini-thumbnail".into())
        .spawn(move || {
            while let Some(job) = queue.pop() {
                if runtime.thumbnail_generation.load(Ordering::SeqCst) != job.generation {
                    continue;
                }
                let png = match history.load(job.id) {
                    Ok(Some(capture)) => capture
                        .representations
                        .into_iter()
                        .find(|representation| is_image_uti(&representation.uti))
                        .and_then(|representation| image::thumbnail_png(representation.data)),
                    _ => None,
                };
                if runtime.thumbnail_generation.load(Ordering::SeqCst) != job.generation {
                    continue;
                }
                let _ = ui.send(UiEvent::ThumbnailReady {
                    id: job.id,
                    generation: job.generation,
                    png,
                });
            }
        })
        .is_ok()
}

fn spawn_ocr_worker(
    runtime: Arc<Runtime>,
    history: Arc<History>,
    queue: Arc<OcrQueue>,
    ui: Sender<UiEvent>,
) -> bool {
    thread::Builder::new()
        .name("clipmini-ocr".into())
        .spawn(move || {
            while let Some(job) = queue.pop() {
                if runtime.ocr_generation.load(Ordering::SeqCst) != job.generation {
                    continue;
                }
                let representation = match history.load(job.id) {
                    Ok(Some(capture)) => capture
                        .representations
                        .into_iter()
                        .find(|representation| is_image_uti(&representation.uti)),
                    Ok(None) => {
                        let _ = ui.send(UiEvent::OcrFinished {
                            id: job.id,
                            generation: job.generation,
                            outcome: OcrOutcome::Canceled,
                        });
                        continue;
                    }
                    Err(_) => None,
                };
                let outcome = match representation {
                    Some(representation) => match ocr::recognize(representation.data, || {
                        runtime.ocr_generation.load(Ordering::SeqCst) == job.generation
                    }) {
                        Ok(Some(text)) if text.trim().is_empty() => OcrOutcome::NoText,
                        Ok(Some(text)) => OcrOutcome::Text(text),
                        Ok(None) => OcrOutcome::Canceled,
                        Err(ocr::OcrError::Image) => OcrOutcome::ImageError,
                        Err(ocr::OcrError::Recognition(detail)) => {
                            OcrOutcome::RecognitionError(detail)
                        }
                    },
                    None => OcrOutcome::ImageError,
                };
                let outcome = if matches!(history.exists(job.id), Ok(true)) {
                    outcome
                } else {
                    OcrOutcome::Canceled
                };
                let _ = ui.send(UiEvent::OcrFinished {
                    id: job.id,
                    generation: job.generation,
                    outcome,
                });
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
}

enum PendingSearchView {
    History,
    Searching,
    Results {
        token: u64,
        version: u64,
        rows: Vec<EntrySummary>,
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

pub struct App {
    mtm: MainThreadMarker,
    pub ui: Ui,
    actions: Retained<Actions>,
    pub runtime: Arc<Runtime>,
    ui_rx: RefCell<Receiver<UiEvent>>,
    ui_tx: Sender<UiEvent>,
    hotkey_manager: RefCell<Option<GlobalHotKeyManager>>,
    current_hotkey: Cell<HotKey>,
    hotkey_registered: Cell<bool>,
    hotkey_down: Cell<bool>,
    hotkey_recording: Cell<bool>,
    hotkey_press_suppressed: Cell<bool>,
    command_held: Cell<bool>,
    local_monitor: RefCell<Option<Retained<AnyObject>>>,
    timer: OnceCell<Retained<NSTimer>>,
    observers: RefCell<Option<system::SystemObservers>>,
    seen_onboarding: Cell<bool>,
    authorizing: Cell<bool>,
    summary_token: Cell<u64>,
    history_version: Cell<u64>,
    summary_request: Cell<Option<SummaryRequest>>,
    snapshot: RefCell<Vec<EntrySummary>>,
    fixed_history: RefCell<Vec<EntrySummary>>,
    snapshot_ready: Cell<bool>,
    snapshot_dirty: Cell<bool>,
    summary_failed: Cell<bool>,
    search_queue: RefCell<Option<Arc<SearchQueue>>>,
    search_active: Cell<bool>,
    search_pending: Cell<bool>,
    search_failed: Cell<bool>,
    search_query: RefCell<String>,
    search_results: RefCell<Vec<EntrySummary>>,
    search_candidates: RefCell<HashSet<i64>>,
    pending_search_view: RefCell<Option<PendingSearchView>>,
    thumbnail_queue: RefCell<Option<Arc<ThumbnailQueue>>>,
    thumbnail_cache: RefCell<ThumbnailCache>,
    thumbnail_pending: RefCell<HashSet<i64>>,
    ocr_queue: RefCell<Option<Arc<OcrQueue>>>,
    ocr_source: Cell<Option<i64>>,
    ocr_target: RefCell<Option<TargetSnapshot>>,
    usage: Cell<Option<(usize, u64)>>,
    usage_loading: Cell<bool>,
    usage_token: Cell<u64>,
    open_token: Cell<u64>,
    panel_open_since: Cell<Option<Instant>>,
    panel_return_window: Cell<Option<Retained<NSWindow>>>,
    user_interacted: Cell<bool>,
    transient: RefCell<Option<(String, Instant)>>,
    last_status: RefCell<Option<String>>,
    slow_shown: Cell<bool>,
    hotkey_reported: Cell<bool>,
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
        let strings = Strings::new(defaults::preferred_language_is_chinese());
        let (ui_tx, ui_rx) = mpsc::channel();
        let seen_onboarding = settings.has_seen_onboarding;
        let initial_hotkey = settings.hotkey;
        let runtime = Arc::new(Runtime::new(
            settings,
            access,
            board_name,
            ui_tx.clone(),
            initial_count,
        ));
        if let Some(history) = history {
            let (writer_tx, writer_rx) = mpsc::channel();
            spawn_writer(writer_rx, Arc::clone(&runtime), Arc::clone(&history));
            let _ = runtime.history.set(history);
            let _ = runtime.writer.set(writer_tx);
        }

        Rc::new_cyclic(|weak| {
            let actions = Actions::new(mtm, weak.clone());
            let ui = Ui::new(mtm, &actions, weak.clone(), strings);
            Self {
                mtm,
                ui,
                actions,
                runtime,
                ui_rx: RefCell::new(ui_rx),
                ui_tx,
                hotkey_manager: RefCell::new(None),
                current_hotkey: Cell::new(initial_hotkey),
                hotkey_registered: Cell::new(false),
                hotkey_down: Cell::new(false),
                hotkey_recording: Cell::new(false),
                hotkey_press_suppressed: Cell::new(false),
                command_held: Cell::new(false),
                local_monitor: RefCell::new(None),
                timer: OnceCell::new(),
                observers: RefCell::new(None),
                seen_onboarding: Cell::new(seen_onboarding),
                authorizing: Cell::new(false),
                summary_token: Cell::new(0),
                history_version: Cell::new(0),
                summary_request: Cell::new(None),
                snapshot: RefCell::new(Vec::new()),
                fixed_history: RefCell::new(Vec::new()),
                snapshot_ready: Cell::new(false),
                snapshot_dirty: Cell::new(true),
                summary_failed: Cell::new(false),
                search_queue: RefCell::new(None),
                search_active: Cell::new(false),
                search_pending: Cell::new(false),
                search_failed: Cell::new(false),
                search_query: RefCell::new(String::new()),
                search_results: RefCell::new(Vec::new()),
                search_candidates: RefCell::new(HashSet::new()),
                pending_search_view: RefCell::new(None),
                thumbnail_queue: RefCell::new(None),
                thumbnail_cache: RefCell::new(ThumbnailCache::default()),
                thumbnail_pending: RefCell::new(HashSet::new()),
                ocr_queue: RefCell::new(None),
                ocr_source: Cell::new(None),
                ocr_target: RefCell::new(None),
                usage: Cell::new(None),
                usage_loading: Cell::new(false),
                usage_token: Cell::new(0),
                open_token: Cell::new(0),
                panel_open_since: Cell::new(None),
                panel_return_window: Cell::new(None),
                user_interacted: Cell::new(false),
                transient: RefCell::new(None),
                last_status: RefCell::new(None),
                slow_shown: Cell::new(false),
                hotkey_reported: Cell::new(false),
                clear_pending: Cell::new(false),
            }
        })
    }

    /// Starts clipboard observation, storage, global shortcut, system
    /// observers and the main-thread timer. Safe to call once after launch.
    pub fn start(self: &Rc<Self>) {
        self.ui.menu.set_paused(false, self.ui.strings);
        let hotkey = self.current_hotkey.get();
        self.ui.menu.set_shortcut(hotkey, self.ui.strings);

        match crate::macos::hotkey::register(hotkey) {
            Ok((manager, _id)) => {
                *self.hotkey_manager.borrow_mut() = Some(manager);
                self.hotkey_registered.set(true);
            }
            Err(_) => {
                let _ = self.ui_tx.send(UiEvent::HotkeyUnavailable);
            }
        }

        *self.observers.borrow_mut() = Some(system::install_observers(Arc::clone(&self.runtime)));
        clipboard::start(Arc::clone(&self.runtime));
        if self.runtime.history.get().is_none() {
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
        if self.runtime.history.get().is_some() {
            self.runtime.storage_ready.store(true, Ordering::SeqCst);
            self.ensure_workers();
            let _ = self.ui_tx.send(UiEvent::StorageReady);
        }
        self.install_event_monitor(Rc::downgrade(self));
        self.install_timer(Rc::downgrade(self));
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
        let mask = NSEventMask::KeyDown | NSEventMask::FlagsChanged | NSEventMask::RightMouseDown;
        let token = unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &block) };
        *self.local_monitor.borrow_mut() = token;
    }

    fn install_timer(&self, weak: Weak<App>) {
        let block = RcBlock::new(move |_timer: NonNull<NSTimer>| {
            if let Some(app) = weak.upgrade() {
                app.tick();
            }
        });
        let timer = unsafe {
            NSTimer::timerWithTimeInterval_repeats_block(
                MODIFIER_POLL_INTERVAL.as_secs_f64(),
                true,
                &block,
            )
        };
        let run_loop = NSRunLoop::mainRunLoop();
        unsafe { run_loop.addTimer_forMode(&timer, NSRunLoopCommonModes) };
        let _ = self.timer.set(timer);
        self.refresh_status();
    }

    fn tick(&self) {
        for _ in 0..64 {
            let event = self.ui_rx.borrow().try_recv();
            match event {
                Ok(event) => self.handle_ui_event(event),
                Err(_) => break,
            }
        }
        self.drain_hotkeys();

        let flags = NSEvent::modifierFlags_class();
        self.command_held
            .set(flags.contains(NSEventModifierFlags::Command));

        if !self.command_held.get() && self.ui.panel.window.isVisible() {
            self.publish_pending_search_view();
        }

        if self.ui.panel.window.isVisible() {
            if let Some(since) = self.panel_open_since.get() {
                if since.elapsed() > STARTUP_ACTIVATION_GRACE
                    && !NSApplication::sharedApplication(self.mtm).isActive()
                {
                    self.hide_panel_only();
                }
            }
        }

        if (self.snapshot_dirty.get() || !self.snapshot_ready.get())
            && !self.ui.panel.window.isVisible()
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
        self.ui.expire_toast(TOAST_DURATION);
        if self.ui.panel.window.isVisible() {
            self.refresh_status();
        }
    }

    fn drain_hotkeys(&self) {
        while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
            self.handle_hotkey_event(event);
        }
    }

    fn handle_hotkey_event(&self, event: GlobalHotKeyEvent) {
        if event.id != self.current_hotkey.get().id() {
            return;
        }
        match event.state {
            HotKeyState::Pressed => {
                if self.hotkey_recording.get() {
                    self.hotkey_down.set(true);
                    self.stop_hotkey_recording(false);
                    self.set_shortcut_feedback(self.ui.strings.hotkey_same());
                    return;
                }
                if self.hotkey_press_suppressed.replace(false) {
                    self.hotkey_down.set(true);
                    return;
                }
                if !self.hotkey_down.replace(true) {
                    self.toggle_panel();
                }
            }
            HotKeyState::Released => {
                self.hotkey_down.set(false);
                self.hotkey_press_suppressed.set(false);
            }
        }
    }

    fn handle_ui_event(&self, event: UiEvent) {
        match event {
            UiEvent::StorageReady => {
                self.runtime.storage_failed.store(false, Ordering::SeqCst);
                self.snapshot_ready.set(false);
                self.snapshot_dirty.set(true);
                self.summary_failed.set(false);
                self.ensure_workers();
                self.request_summaries(self.ui.panel.window.isVisible());
                self.request_usage();
                self.resubmit_search();
                self.update_empty_label();
                self.refresh_status();
            }
            UiEvent::StorageFailed => {
                self.runtime.storage_ready.store(false, Ordering::SeqCst);
                self.runtime.storage_failed.store(true, Ordering::SeqCst);
                self.snapshot.borrow_mut().clear();
                self.snapshot_ready.set(false);
                self.snapshot_dirty.set(true);
                self.update_empty_label();
                self.refresh_status();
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
                            let apply_on_open =
                                self.ui.panel.window.isVisible() && !self.snapshot_ready.get();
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
                    Ok(rows) => {
                        self.summary_failed.set(false);
                        *self.snapshot.borrow_mut() = rows;
                        self.snapshot_ready.set(true);
                        self.snapshot_dirty.set(false);
                        let candidates_empty = self.search_candidates.borrow().is_empty();
                        if request.apply_on_open
                            && self.search_active.get()
                            && request.open_token == self.open_token.get()
                            && candidates_empty
                        {
                            self.freeze_open_history();
                            let adopted = !self.search_candidates.borrow().is_empty();
                            if adopted {
                                self.resubmit_search();
                            }
                        }
                        if self.ui.panel.window.isVisible()
                            && request.apply_on_open
                            && request.open_token == self.open_token.get()
                            && !self.user_interacted.get()
                            && (!self.command_held.get() || self.ui.panel.row_count() == 0)
                        {
                            self.apply_snapshot_to_panel();
                        } else {
                            self.update_empty_label();
                        }
                    }
                    Err(_) => {
                        self.summary_failed.set(true);
                        self.set_transient(self.ui.strings.history_error());
                        self.refresh_status();
                    }
                }
            }
            UiEvent::HistoryChanged => self.note_history_change(false),
            UiEvent::HistoryMutated => self.note_history_change(true),
            UiEvent::SearchResults {
                token,
                version,
                query,
                rows,
            } => self.handle_search_result(token, version, &query, rows),
            UiEvent::ThumbnailReady {
                id,
                generation,
                png,
            } => self.handle_thumbnail_ready(id, generation, png),
            UiEvent::OcrFinished {
                id,
                generation,
                outcome,
            } => self.handle_ocr_finished(id, generation, outcome),
            UiEvent::HistoryError => {
                self.clear_pending.set(false);
                self.summary_failed.set(true);
                self.search_pending.set(false);
                self.set_transient(self.ui.strings.history_error());
                self.show_toast(self.ui.strings.history_error());
                self.resubmit_search();
                self.refresh_status();
            }
            UiEvent::UsageLoaded {
                token,
                version,
                usage,
            } => {
                if token != self.usage_token.get() {
                    return;
                }
                self.usage_loading.set(false);
                if version != self.history_version.get() {
                    self.request_usage();
                    return;
                }
                self.usage.set(usage);
                if let Some(settings) = self.ui.settings.borrow().as_ref() {
                    settings.update_usage(usage, self.ui.strings);
                }
            }
            UiEvent::PermissionChanged => {
                self.update_permission_windows();
                self.refresh_status();
            }
            UiEvent::AuthorizationFinished(access) => {
                self.authorizing.set(false);
                self.runtime
                    .access
                    .store(access.atomic_value(), Ordering::SeqCst);
                self.mark_onboarding_seen();
                self.update_permission_windows();
                self.refresh_status();
                if access == ClipboardAccess::AlwaysAllow {
                    self.set_transient(self.ui.strings.recording_enabled());
                }
            }
            UiEvent::SystemChanged => {
                self.update_permission_windows();
                self.refresh_status();
            }
            UiEvent::SlowCaptureFinished => {
                self.slow_shown
                    .set(clipboard::slow_read_elapsed(&self.runtime).is_some());
                self.refresh_status();
            }
            UiEvent::CaptureProblem(problem) => {
                use crate::config::CaptureProblem;
                let text = match problem {
                    CaptureProblem::TooLarge => self.ui.strings.capture_too_large(),
                    CaptureProblem::ReadFailed => self.ui.strings.capture_read_failed(),
                };
                self.set_transient(text);
                if !self.ui.panel.window.isVisible() {
                    self.show_toast(text);
                }
                self.refresh_status();
            }
            UiEvent::PasteOutcome(outcome) => self.handle_paste_outcome(outcome),
            UiEvent::HotkeyUnavailable => {
                if !self.hotkey_reported.replace(true) {
                    let display = crate::macos::hotkey::display(&self.current_hotkey.get());
                    self.show_toast(&self.ui.strings.hotkey_unavailable(&display));
                }
            }
        }
    }

    fn note_history_change(&self, mutated: bool) {
        let version = self.history_version.get().saturating_add(1);
        self.history_version.set(version);
        self.snapshot_dirty.set(true);
        if mutated {
            self.runtime.search_version.fetch_add(1, Ordering::SeqCst);
            self.invalidate_thumbnails();
            if self.search_active.get() {
                if self.ui.panel.window.isVisible() {
                    self.resubmit_search();
                } else {
                    self.cancel_search_requests();
                }
            }
        } else {
            // Refresh only the next-open summary cache. The visible fixed list
            // and any active/in-flight search stay untouched.
            self.request_cached_summaries();
        }
        if self.clear_pending.replace(false) {
            self.set_transient(self.ui.strings.history_cleared());
        }
        self.request_usage();
        self.refresh_status();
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
        self.ui.panel.clear_row_thumbnails();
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
        self.search_results.borrow_mut().clear();
    }

    fn freeze_open_history(&self) {
        let history = self.snapshot.borrow().clone();
        *self.fixed_history.borrow_mut() = history;
        self.refresh_candidates_from_fixed_history();
    }

    fn refresh_candidates_from_fixed_history(&self) {
        let candidates = self
            .fixed_history
            .borrow()
            .iter()
            .map(|summary| summary.id)
            .collect();
        *self.search_candidates.borrow_mut() = candidates;
    }

    fn submit_search(&self) {
        if !self.search_active.get() || self.search_query.borrow().is_empty() {
            return;
        }
        self.ensure_workers();
        let Some(queue) = self.search_queue.borrow().as_ref().cloned() else {
            self.search_pending.set(false);
            self.search_failed.set(true);
            self.queue_search_view(PendingSearchView::Searching);
            return;
        };
        let token = self
            .runtime
            .search_token
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        let version = self.runtime.search_version.load(Ordering::SeqCst);
        self.search_pending.set(true);
        self.search_failed.set(false);
        queue.push(SearchJob {
            token,
            version,
            query: self.search_query.borrow().clone(),
        });
    }

    fn resubmit_search(&self) {
        if !self.search_active.get()
            || !self.ui.panel.window.isVisible()
            || self.search_query.borrow().is_empty()
        {
            return;
        }
        self.cancel_search_requests();
        self.queue_search_view(PendingSearchView::Searching);
        self.submit_search();
    }

    fn queue_search_view(&self, view: PendingSearchView) {
        *self.pending_search_view.borrow_mut() = Some(view);
        self.publish_pending_search_view();
    }

    fn publish_pending_search_view(&self) {
        if self.command_held.get() || !self.ui.panel.window.isVisible() {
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
                self.search_active.set(false);
                self.search_results.borrow_mut().clear();
                let rows = self.row_models();
                self.ui.panel.set_rows(rows);
            }
            PendingSearchView::Searching => {
                self.search_results.borrow_mut().clear();
                self.ui.panel.set_rows(Vec::new());
            }
            PendingSearchView::Results {
                token,
                version,
                mut rows,
            } => {
                if token != self.runtime.search_token.load(Ordering::SeqCst)
                    || version != self.runtime.search_version.load(Ordering::SeqCst)
                {
                    return;
                }
                {
                    let candidates = self.search_candidates.borrow();
                    rows.retain(|row| candidates.contains(&row.id));
                }
                self.apply_search_rows(token, rows);
                return;
            }
        }
        self.update_empty_label();
        self.layout_panel();
        self.refresh_status();
    }

    pub fn search_typed(&self) {
        if text_input::responder_has_marked_text(self.ui.panel.window.firstResponder().as_deref()) {
            return;
        }
        self.ui.panel.close_preview();
        let query = self.ui.panel.search.stringValue().to_string();
        if query.is_empty() {
            let publish_history =
                self.search_active.get() || self.pending_search_view.borrow().is_some();
            if publish_history {
                self.clear_search_state();
                self.queue_search_view(PendingSearchView::History);
            }
            return;
        }
        self.user_interacted.set(true);
        if self.search_active.get()
            && self.search_query.borrow().as_str() == query
            && (self.search_pending.get() || self.search_failed.get())
        {
            return;
        }
        self.search_active.set(true);
        self.search_query.replace(query);
        self.search_failed.set(false);
        self.search_pending.set(true);
        self.queue_search_view(PendingSearchView::Searching);
        self.submit_search();
    }

    fn handle_search_result(
        &self,
        token: u64,
        version: u64,
        query: &str,
        rows: Result<Vec<EntrySummary>, ()>,
    ) {
        if !self.search_active.get()
            || token != self.runtime.search_token.load(Ordering::SeqCst)
            || version != self.runtime.search_version.load(Ordering::SeqCst)
            || self.search_query.borrow().as_str() != query
        {
            return;
        }
        match rows {
            Ok(mut rows) => {
                self.search_pending.set(false);
                self.search_failed.set(false);
                {
                    let candidates = self.search_candidates.borrow();
                    rows.retain(|row| candidates.contains(&row.id));
                }
                self.queue_search_view(PendingSearchView::Results {
                    token,
                    version,
                    rows,
                });
            }
            Err(_) => {
                self.search_pending.set(false);
                self.search_failed.set(true);
                self.set_transient(self.ui.strings.search_failed());
                self.queue_search_view(PendingSearchView::Searching);
            }
        }
    }

    fn apply_search_rows(&self, token: u64, rows: Vec<EntrySummary>) {
        if token != self.runtime.search_token.load(Ordering::SeqCst) {
            return;
        }
        let selected = self.ui.panel.selected().map(|row| row.summary.id);
        *self.search_results.borrow_mut() = rows;
        self.search_pending.set(false);
        let models = self.row_models();
        self.ui.panel.set_rows(models);
        if let Some(id) = selected {
            if let Some((index, _)) = self
                .ui
                .panel
                .rows()
                .iter()
                .enumerate()
                .find(|(_, row)| row.summary.id == id)
            {
                self.ui.panel.select_index(index);
            }
        }
        self.update_empty_label();
        self.layout_panel();
        self.refresh_status();
    }

    fn handle_thumbnail_ready(&self, id: i64, generation: u64, png: Option<Vec<u8>>) {
        self.thumbnail_pending.borrow_mut().remove(&id);
        if generation != self.runtime.thumbnail_generation.load(Ordering::SeqCst) {
            return;
        }
        let Some(png) = png else {
            return;
        };
        let data = NSData::from_vec(png);
        let Some(bitmap) = NSBitmapImageRep::initWithData(NSBitmapImageRep::alloc(), &data) else {
            return;
        };
        let width = bitmap.pixelsWide();
        let height = bitmap.pixelsHigh();
        let bytes_per_row = bitmap.bytesPerRow();
        if width <= 0 || height <= 0 || bytes_per_row <= 0 {
            return;
        }
        let Some(decoded) = usize::try_from(bytes_per_row)
            .ok()
            .and_then(|row| row.checked_mul(height as usize))
        else {
            return;
        };
        let image =
            NSImage::initWithSize(NSImage::alloc(), NSSize::new(width as f64, height as f64));
        image.addRepresentation(&bitmap);
        image.setTemplate(false);
        let visible_image = image.clone();
        let evicted = self.thumbnail_cache.borrow_mut().insert(id, image, decoded);
        for evicted_id in evicted {
            self.ui.panel.clear_row_thumbnail(evicted_id);
        }
        if self.ui.panel.window.isVisible() {
            self.ui.panel.set_row_thumbnail(id, visible_image);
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
            OcrOutcome::ImageError => window.present_error(strings.ocr_image_error()),
            OcrOutcome::RecognitionError(detail) => {
                window.present_error(&strings.ocr_vision_error(&detail))
            }
            OcrOutcome::Canceled => {}
        }
    }

    fn ensure_thumbnail(&self, row: &RowModel) {
        if row.summary.kind != EntryKind::Image
            || self.thumbnail_cache.borrow().get(row.summary.id).is_some()
        {
            return;
        }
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
        if row.summary.kind != EntryKind::Image {
            return;
        }
        if row.thumbnail.is_none() {
            row.thumbnail = self.thumbnail_cache.borrow().get(row.summary.id);
        }
        if row.thumbnail.is_none() {
            self.ensure_thumbnail(row);
        }
    }

    fn handle_paste_outcome(&self, outcome: PasteOutcome) {
        let text = match outcome {
            PasteOutcome::AutoPasted => return,
            PasteOutcome::CopiedForManualPaste => self.ui.strings.paste_copied(),
            PasteOutcome::CancelTargetChanged => self.ui.strings.paste_target_changed(),
            PasteOutcome::CancelTargetExited => self.ui.strings.paste_target_exited(),
            PasteOutcome::CancelClipboardChanged => self.ui.strings.paste_clipboard_changed(),
            PasteOutcome::CancelModifiersHeld => self.ui.strings.paste_modifiers_held(),
            PasteOutcome::CancelStale => self.ui.strings.paste_stale(),
            PasteOutcome::Failed => self.ui.strings.paste_failed(),
        };
        self.show_toast(text);
        self.set_transient(text);
    }

    // --- Panel lifecycle -------------------------------------------------

    pub fn toggle_panel(&self) {
        if self.ui.panel.window.isVisible() {
            self.close_panel();
        } else {
            self.open_panel();
        }
    }

    pub fn open_panel(&self) {
        if self.ui.panel.window.isVisible() {
            self.ui.panel.focus_search();
            self.refresh_status();
            return;
        }

        let application = NSApplication::sharedApplication(self.mtm);
        let front = system::frontmost_app();
        let target = front.and_then(|front| {
            if front.pid == self.runtime.own_pid {
                self.panel_return_window.set(application.keyWindow());
                return None;
            }
            let window = window::front_window(front.pid);
            Some(TargetSnapshot {
                pid: front.pid,
                bundle_id: front.bundle_id,
                name: front.name,
                window_id: window.map(|window| window.id),
                window_frame: window.map(|window| window.frame),
            })
        });
        if let Ok(mut slot) = self.runtime.target.write() {
            *slot = target;
        }
        self.command_held
            .set(NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Command));
        self.user_interacted.set(false);
        self.open_token.set(self.open_token.get().saturating_add(1));
        self.panel_open_since.set(Some(Instant::now()));
        self.clear_search_state();
        self.freeze_open_history();

        let rows = self.row_models();
        self.ui.panel.set_rows(rows);
        self.ui.panel.reset_search();
        self.ui.panel.set_help(self.ui.strings.panel_help());
        self.update_empty_label();
        self.layout_panel();
        self.refresh_status();

        self.ui.panel.window.makeKeyAndOrderFront(None);
        application.activate();
        self.ui.panel.focus_search();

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

    fn close_panel(&self) {
        let target = if self.ui.panel.window.isKeyWindow() {
            self.current_target()
        } else {
            None
        };
        let front_pid = target
            .as_ref()
            .and_then(|_| system::frontmost_app())
            .map(|app| app.pid);
        self.hide_panel_only();
        if let Some(target) = target {
            self.restore_target_focus_to(&target, front_pid);
        }
    }

    fn restore_target_focus_to(&self, target: &TargetSnapshot, front_pid: Option<i32>) -> bool {
        if front_pid == Some(target.pid) {
            return true;
        }
        front_pid == Some(self.runtime.own_pid) && system::activate_pid(target.pid)
    }

    fn current_target(&self) -> Option<TargetSnapshot> {
        self.runtime
            .target
            .read()
            .ok()
            .and_then(|slot| slot.clone())
    }

    fn hide_panel_only(&self) {
        let was_key = self.ui.panel.window.isKeyWindow();
        let return_window = self.panel_return_window.take();
        self.ui.panel.close_preview();
        self.ui.panel.clear_row_thumbnails();
        self.ui.panel.window.orderOut(None);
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
        self.ui.panel.reset_search();
        self.panel_open_since.set(None);
        self.open_token.set(self.open_token.get().saturating_add(1));
        self.user_interacted.set(false);
        self.runtime.cancel_paste_tasks();
        if self.snapshot_dirty.get() {
            self.request_cached_summaries();
        }
    }

    pub fn panel_selection_changed(&self) {
        if self.ui.panel.window.isVisible() {
            self.ui.panel.focus_search();
        }
    }

    fn row_models(&self) -> Vec<RowModel> {
        let history = self.fixed_history.borrow();
        let search = self.search_results.borrow();
        let summaries: &[EntrySummary] = if self.search_active.get() {
            &search
        } else {
            &history
        };
        let mut source_names: std::collections::HashMap<&str, String> =
            std::collections::HashMap::new();
        summaries
            .iter()
            .enumerate()
            .map(|(index, summary)| {
                let source_name = summary
                    .source_app
                    .as_deref()
                    .map(|bundle| {
                        source_names
                            .entry(bundle)
                            .or_insert_with(|| {
                                system::app_name_for_bundle(bundle)
                                    .unwrap_or_else(|| bundle.to_owned())
                            })
                            .clone()
                    })
                    .unwrap_or_else(|| self.ui.strings.source_unknown().to_owned());
                let mode_label = self.ui.strings.mode_label(summary.mode, summary.kind);
                let time_label = self.ui.time.format(summary.created_at, &self.ui.strings);
                let mut row = RowModel::new(
                    summary.clone(),
                    source_name,
                    mode_label,
                    time_label,
                    (index < 9).then_some(index as u32 + 1),
                );
                if summary.kind == EntryKind::Image {
                    row.thumbnail = self.thumbnail_cache.borrow().get(summary.id);
                }
                row
            })
            .collect()
    }

    fn apply_snapshot_to_panel(&self) {
        if !self.ui.panel.window.isVisible() || self.search_active.get() {
            return;
        }
        self.freeze_open_history();
        let selected = self.ui.panel.selected().map(|row| row.summary.id);
        let rows = self.row_models();
        self.ui.panel.set_rows(rows);
        if let Some(id) = selected {
            if let Some((index, _)) = self
                .ui
                .panel
                .rows()
                .iter()
                .enumerate()
                .find(|(_, row)| row.summary.id == id)
            {
                self.ui.panel.select_index(index);
            }
        }
        self.update_empty_label();
        self.layout_panel();
        self.refresh_status();
    }

    fn update_empty_label(&self) {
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
        self.ui
            .panel
            .empty_label
            .setStringValue(&NSString::from_str(text));
    }

    fn layout_panel(&self) {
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
        let width = PANEL_WIDTH
            .min(available_width)
            .max(PANEL_MIN_WIDTH.min(available_width));
        let height = panel_height(self.ui.panel.row_count())
            .min((visible.size.height - PANEL_TOP_MARGIN - PANEL_BOTTOM_MARGIN).max(120.0))
            .max(120.0);
        let x = visible.origin.x + (visible.size.width - width) / 2.0;
        let y = (visible.origin.y + visible.size.height - PANEL_TOP_MARGIN - height)
            .max(visible.origin.y + PANEL_BOTTOM_MARGIN);
        let frame = objc2_foundation::NSRect::new(
            objc2_foundation::NSPoint::new(x, y),
            objc2_foundation::NSSize::new(width, height),
        );
        self.ui.panel.window.setFrame_display(frame, true);
        self.ui.panel.layout();
    }

    pub fn paste_selected(&self, text_only: bool) {
        let Some(row) = self.ui.panel.selected() else {
            return;
        };
        if text_only && !row.has_text() {
            self.show_toast(self.ui.strings.paste_no_text());
            return;
        }
        self.user_interacted.set(true);
        self.begin_paste_source(PasteSource::History(row.summary.id), text_only, false);
    }

    pub fn copy_selected(&self) {
        let Some(row) = self.ui.panel.selected() else {
            return;
        };
        self.user_interacted.set(true);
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
        if self.runtime.history().is_none() || !self.runtime.storage_ready.load(Ordering::SeqCst) {
            self.show_toast(self.ui.strings.storage_unavailable());
            return;
        }

        let front_pid = system::frontmost_app().map(|app| app.pid);
        let explicit_switch = front_pid.is_some_and(|pid| {
            pid != self.runtime.own_pid && target.as_ref().is_none_or(|target| pid != target.pid)
        });
        if explicit_switch {
            self.hide_panel_only();
            self.show_toast(self.ui.strings.paste_target_changed());
            return;
        }

        self.hide_panel_only();

        let target_available = target.as_ref().is_some_and(|target| {
            front_pid.is_none() || self.restore_target_focus_to(target, front_pid)
        });
        let auto_paste =
            target_available && !force_copy && system::ax_trusted() && keys::can_send_keys();
        if self.runtime.history().is_none() {
            self.show_toast(self.ui.strings.storage_unavailable());
            return;
        }

        let expected_change_count = pasteboard::change_count(&self.runtime.board())
            .unwrap_or_else(|| self.runtime.coord.lock().last_seen);
        let task_generation = self.runtime.next_paste_serial();
        let request = PasteRequest {
            source,
            task_generation,
            capture_epoch: self.runtime.epoch.load(Ordering::SeqCst),
            expected_change_count,
            text_only,
            copy_only: !auto_paste,
            auto_paste: auto_paste && self.runtime.allows_auto_paste(),
            target,
        };
        paste::start(Arc::clone(&self.runtime), request);
    }

    // --- OCR --------------------------------------------------------------

    fn ensure_ocr_window(&self) {
        let mut slot = self.ui.ocr.borrow_mut();
        if slot.is_none() {
            *slot = Some(OcrWindow::new(self.mtm, &self.actions, self.ui.strings));
        }
    }

    pub fn ocr_selected(&self) {
        let Some(row) = self.ui.panel.selected() else {
            return;
        };
        if row.summary.kind != EntryKind::Image {
            return;
        }
        if self.runtime.history().is_none() || !self.runtime.storage_ready.load(Ordering::SeqCst) {
            self.show_toast(self.ui.strings.storage_unavailable());
            return;
        }
        self.user_interacted.set(true);
        let id = row.summary.id;
        let generation = self
            .runtime
            .ocr_generation
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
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
            Some(queue) => queue.push(OcrJob { id, generation }),
            None => {
                if let Some(window) = self.ui.ocr.borrow().as_ref() {
                    window.present_error(self.ui.strings.ocr_image_error());
                }
            }
        }
    }

    fn ocr_text(&self) -> Option<String> {
        let slot = self.ui.ocr.borrow();
        slot.as_ref().map(|window| window.text())
    }

    pub fn copy_ocr_text(&self) {
        let Some(text) = self.ocr_text() else {
            return;
        };
        if text.is_empty() {
            return;
        }
        self.user_interacted.set(true);
        let target = self.ocr_target.borrow().clone();
        self.begin_paste_source_to(PasteSource::Text(text), true, true, target);
    }

    pub fn paste_ocr_text(&self) {
        let Some(text) = self.ocr_text() else {
            return;
        };
        if text.is_empty() {
            return;
        }
        self.user_interacted.set(true);
        let target = self.ocr_target.borrow_mut().take();
        self.cancel_ocr_window(false);
        self.begin_paste_source_to(PasteSource::Text(text), true, false, target);
    }

    pub fn close_ocr_window(&self, restore_focus: bool) {
        self.cancel_ocr_window(restore_focus);
    }

    fn cancel_ocr_window(&self, restore_focus: bool) {
        let target = self.ocr_target.borrow_mut().take();
        self.runtime.ocr_generation.fetch_add(1, Ordering::SeqCst);
        if let Some(queue) = self.ocr_queue.borrow().as_ref() {
            queue.clear_pending();
        }

        self.ocr_source.set(None);
        if let Some(window) = self.ui.ocr.borrow().as_ref() {
            window.hide_and_clear();
        }
        if let Some(target) = target.filter(|_| restore_focus) {
            self.restore_target_focus_to(&target, system::frontmost_app().map(|app| app.pid));
        }
    }

    // --- Commands ---------------------------------------------------------

    pub fn pause_resume(&self) {
        let paused = !self.runtime.paused.load(Ordering::SeqCst);
        self.runtime.set_paused_and_reset_baseline_current(paused);
        self.runtime.cancel_paste_tasks();
        self.ui.menu.set_paused(paused, self.ui.strings);
        self.set_transient(if paused {
            self.ui.strings.paused()
        } else {
            self.ui.strings.resumed()
        });
        self.refresh_status();
    }

    pub fn request_clear_history(&self) {
        self.ui.panel.close_preview();
        if !self.runtime.storage_ready.load(Ordering::SeqCst) || self.runtime.history().is_none() {
            self.show_toast(self.ui.strings.storage_unavailable());
            return;
        }
        NSApplication::sharedApplication(self.mtm).activate();
        let alert = NSAlert::new(self.mtm);
        alert.setMessageText(&NSString::from_str(self.ui.strings.clear_title()));
        alert.setInformativeText(&NSString::from_str(self.ui.strings.clear_message()));
        alert.addButtonWithTitle(&NSString::from_str(self.ui.strings.clear_confirm()));
        alert.addButtonWithTitle(&NSString::from_str(self.ui.strings.cancel()));
        if alert.runModal() != NSAlertFirstButtonReturn {
            return;
        }

        let Some(writer) = self.runtime.writer.get().cloned() else {
            self.show_toast(self.ui.strings.storage_unavailable());
            return;
        };
        self.runtime.reset_clipboard_baseline_current();
        self.runtime.cancel_paste_tasks();
        self.cancel_ocr_window(false);
        self.invalidate_summary_requests();
        self.invalidate_usage_requests();
        self.invalidate_thumbnails();
        self.snapshot.borrow_mut().clear();
        self.fixed_history.borrow_mut().clear();
        self.search_candidates.borrow_mut().clear();
        self.search_results.borrow_mut().clear();
        self.cancel_search_requests();
        self.search_pending.set(self.search_active.get());
        self.snapshot_ready.set(true);
        self.snapshot_dirty.set(false);
        self.summary_failed.set(false);
        self.usage.set(Some((0, 0)));
        self.clear_pending.set(true);
        if self.ui.panel.window.isVisible() {
            self.ui.panel.set_rows(Vec::new());
            self.update_empty_label();
            self.layout_panel();
        }
        self.set_transient(self.ui.strings.clearing_history());
        self.refresh_status();
        if writer.send(WriterMsg::Clear).is_err() {
            self.clear_pending.set(false);
            self.search_pending.set(false);
            self.summary_failed.set(false);
            self.snapshot_dirty.set(true);
            self.show_toast(self.ui.strings.storage_unavailable());
            self.resubmit_search();
        }
    }

    pub fn delete_selected(&self) {
        let Some((index, row)) = self
            .ui
            .panel
            .selected_index()
            .and_then(|index| self.ui.panel.row_at(index).map(|row| (index, row)))
        else {
            return;
        };
        self.ui.panel.close_preview();
        self.user_interacted.set(true);
        if self.ocr_source.get() == Some(row.summary.id) {
            self.cancel_ocr_window(false);
        }
        self.runtime.cancel_paste_tasks();
        self.invalidate_summary_requests();
        self.invalidate_usage_requests();
        let Some(writer) = self.runtime.writer.get().cloned() else {
            self.show_toast(self.ui.strings.storage_unavailable());
            return;
        };
        if writer.send(WriterMsg::Delete(row.summary.id)).is_err() {
            self.show_toast(self.ui.strings.storage_unavailable());
            return;
        }

        self.snapshot
            .borrow_mut()
            .retain(|summary| summary.id != row.summary.id);
        self.fixed_history
            .borrow_mut()
            .retain(|summary| summary.id != row.summary.id);
        self.search_results
            .borrow_mut()
            .retain(|summary| summary.id != row.summary.id);
        self.search_candidates.borrow_mut().remove(&row.summary.id);
        self.invalidate_thumbnails();
        self.cancel_search_requests();
        self.search_pending.set(self.search_active.get());
        let rows = self.row_models();
        self.ui.panel.set_rows(rows);
        let len = self.ui.panel.row_count();
        if len > 0 {
            self.ui.panel.select_index(index.min(len - 1));
        }
        self.update_empty_label();
        self.layout_panel();
        self.set_transient(self.ui.strings.deleted());
        self.refresh_status();
    }

    pub fn show_about(&self) {
        self.ui.panel.close_preview();
        let application = NSApplication::sharedApplication(self.mtm);
        let developer = self.ui.strings.t(
            concat!("开发者：", env!("CARGO_PKG_AUTHORS")),
            concat!("Developer: ", env!("CARGO_PKG_AUTHORS")),
        );
        let credits = NSAttributedString::initWithString(
            NSAttributedString::alloc(),
            &NSString::from_str(developer),
        );
        // Supply credits and an empty build version to override bundle defaults.
        unsafe {
            let options = NSDictionary::<NSString, AnyObject>::from_slices(
                &[
                    NSAboutPanelOptionApplicationName,
                    NSAboutPanelOptionApplicationVersion,
                    NSAboutPanelOptionVersion,
                    NSAboutPanelOptionCredits,
                ],
                &[
                    ns_string!("Clipmini"),
                    ns_string!(env!("CARGO_PKG_VERSION")),
                    ns_string!(""),
                    &credits,
                ],
            );
            application.activate();
            application.orderFrontStandardAboutPanelWithOptions(&options);
        }
    }

    pub(crate) fn close_key_window(&self, sender: Option<&AnyObject>) {
        let Some(window) = NSApplication::sharedApplication(self.mtm).keyWindow() else {
            return;
        };
        let panel_window: &NSWindow = &self.ui.panel.window;
        let ocr_is_key = self
            .ui
            .ocr
            .borrow()
            .as_ref()
            .is_some_and(|ocr| std::ptr::eq(&*window, &***ocr.window));
        // These two panels have no standard close button.
        if std::ptr::eq(&*window, panel_window) {
            self.close_panel();
        } else if ocr_is_key {
            self.close_ocr_window(true);
        } else {
            window.performClose(sender);
        }
    }

    pub fn quit(&self) {
        NSApplication::sharedApplication(self.mtm).terminate(None);
    }

    // --- Settings ---------------------------------------------------------

    pub fn show_settings(&self) {
        self.stop_hotkey_recording(false);
        self.hide_panel_only();
        if let Some(onboarding) = self.ui.onboarding.borrow().as_ref() {
            onboarding.window.orderOut(None);
        }
        let mut slot = self.ui.settings.borrow_mut();
        let window = if let Some(existing) = slot.as_ref() {
            existing
        } else {
            let created = SettingsWindow::new(self.mtm, &self.actions, self.ui.strings);
            *slot = Some(created);
            slot.as_ref().expect("settings window just created")
        };
        self.populate_settings(window);
        window.set_status(None);
        window.show(self.mtm);
        drop(slot);
        self.request_usage();
    }

    fn populate_settings(&self, window: &SettingsWindow) {
        let access = self.runtime.access();
        window.update_permissions(access, system::ax_trusted(), self.ui.strings);
        let settings = self
            .runtime
            .settings
            .read()
            .map(|settings| settings.clone())
            .unwrap_or_default();
        window.update_history(
            settings.retention,
            settings.table_mode,
            self.usage.get(),
            self.ui.strings,
        );
        window.update_exclusions(&settings.excluded_apps, self.ui.strings);
        let display = crate::macos::hotkey::display(&self.current_hotkey.get());
        window.update_shortcut(&display, self.ui.strings);
        window.update_login(login::status(), self.ui.strings);
    }

    fn update_permission_windows(&self) {
        let access = self.runtime.access();
        let ax = system::ax_trusted();
        if let Some(settings) = self.ui.settings.borrow().as_ref() {
            settings.update_permissions(access, ax, self.ui.strings);
            settings.update_login(login::status(), self.ui.strings);
        }
        if let Some(onboarding) = self.ui.onboarding.borrow().as_ref() {
            onboarding.update(access, ax, self.ui.strings);
        }
        if self.authorizing.get() {
            if let Some(onboarding) = self.ui.onboarding.borrow().as_ref() {
                onboarding.update(access, ax, self.ui.strings);
            }
        }
    }

    // --- Shortcut recording and login item --------------------------------

    pub(crate) fn settings_will_close(&self) {
        self.stop_hotkey_recording(true);
    }

    pub fn toggle_hotkey_recording(&self) {
        if self.hotkey_recording.get() {
            self.stop_hotkey_recording(true);
            return;
        }
        let has_window = self.ui.settings.borrow().is_some();
        if !has_window {
            return;
        }
        self.hotkey_recording.set(true);
        self.hotkey_press_suppressed.set(false);
        let strings = self.ui.strings;
        if let Some(window) = self.ui.settings.borrow().as_ref() {
            window.set_recording(true, strings);
            window.set_shortcut_feedback(strings.hotkey_recording());
        }
    }

    fn stop_hotkey_recording(&self, canceled: bool) {
        if !self.hotkey_recording.replace(false) {
            return;
        }
        let strings = self.ui.strings;
        if let Some(window) = self.ui.settings.borrow().as_ref() {
            window.set_recording(false, strings);
            if canceled {
                window.set_shortcut_feedback(strings.hotkey_canceled());
            }
        }
    }

    fn set_shortcut_feedback(&self, text: &str) {
        if let Some(window) = self.ui.settings.borrow().as_ref() {
            window.set_shortcut_feedback(text);
        }
    }

    fn capture_hotkey(&self, event: &NSEvent) {
        if event.keyCode() == 53 {
            self.stop_hotkey_recording(true);
            return;
        }
        let recorded = match crate::macos::hotkey::from_event(event) {
            Ok(recorded) => recorded,
            Err(crate::macos::hotkey::HotkeyInputError::Unmodified) => {
                self.set_shortcut_feedback(self.ui.strings.hotkey_unmodified());
                return;
            }
            Err(crate::macos::hotkey::HotkeyInputError::Unsupported) => {
                self.set_shortcut_feedback(self.ui.strings.hotkey_unsupported());
                return;
            }
        };
        let current = self.current_hotkey.get();
        if recorded.mods == current.mods
            && recorded.key == current.key
            && self.hotkey_registered.get()
        {
            self.hotkey_press_suppressed.set(true);
            self.stop_hotkey_recording(false);
            self.set_shortcut_feedback(self.ui.strings.hotkey_same());
            return;
        }
        match self.apply_hotkey(recorded) {
            Ok(()) => {
                self.stop_hotkey_recording(false);
                let display = crate::macos::hotkey::display(&recorded);
                let text = self.ui.strings.hotkey_updated(&display);
                self.set_shortcut_feedback(&text);
            }
            Err(_) => {
                let display = crate::macos::hotkey::display(&recorded);
                let text = self.ui.strings.hotkey_conflict(&display);
                self.set_shortcut_feedback(&text);
            }
        }
    }

    fn apply_hotkey(&self, hotkey: HotKey) -> Result<(), String> {
        let missing = self.hotkey_manager.borrow().is_none();
        if missing {
            let manager = GlobalHotKeyManager::new().map_err(|error| error.to_string())?;
            *self.hotkey_manager.borrow_mut() = Some(manager);
        }
        let old = self.current_hotkey.get();
        let was_registered = self.hotkey_registered.get();
        {
            let slot = self.hotkey_manager.borrow();
            let manager = slot
                .as_ref()
                .ok_or_else(|| "no hotkey manager".to_owned())?;
            manager
                .register(hotkey)
                .map_err(|error| error.to_string())?;
            if was_registered {
                if let Err(error) = manager.unregister(old) {
                    let _ = manager.unregister(hotkey);
                    return Err(error.to_string());
                }
            }
        }
        self.current_hotkey.set(hotkey);
        self.hotkey_registered.set(true);
        self.hotkey_down.set(false);
        if let Ok(mut settings) = self.runtime.settings.write() {
            settings.hotkey = hotkey;
        }
        defaults::save_hotkey(hotkey);
        self.ui.menu.set_shortcut(hotkey, self.ui.strings);
        let display = crate::macos::hotkey::display(&hotkey);
        if let Some(window) = self.ui.settings.borrow().as_ref() {
            window.update_shortcut(&display, self.ui.strings);
        }
        Ok(())
    }

    pub fn set_login_item(&self, enabled: bool) {
        let strings = self.ui.strings;
        match login::set_enabled(enabled) {
            Ok(status) => {
                if let Some(window) = self.ui.settings.borrow().as_ref() {
                    window.update_login(status, strings);
                    window.set_status(None);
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

    pub fn apply_history_settings(&self) {
        let (entries, days, mode) = {
            let slot = self.ui.settings.borrow();
            let Some(window) = slot.as_ref() else {
                return;
            };
            (
                window.entries_value().trim().to_owned(),
                window.days_value().trim().to_owned(),
                window.selected_table_mode(),
            )
        };
        let entries: usize = match entries.parse() {
            Ok(value) if (RETENTION_MIN_ENTRIES..=RETENTION_MAX_ENTRIES).contains(&value) => value,
            _ => {
                if let Some(window) = self.ui.settings.borrow().as_ref() {
                    window.set_status(Some(&self.ui.strings.settings_invalid_numbers()));
                }
                return;
            }
        };
        let days: u32 = match days.parse() {
            Ok(value) if (RETENTION_MIN_DAYS..=RETENTION_MAX_DAYS).contains(&value) => value,
            _ => {
                if let Some(window) = self.ui.settings.borrow().as_ref() {
                    window.set_status(Some(&self.ui.strings.settings_invalid_numbers()));
                }
                return;
            }
        };

        let (old_retention, old_mode) = {
            let mut settings = self
                .runtime
                .settings
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let old_retention = settings.retention;
            let old_mode = settings.table_mode;
            settings.retention = Retention {
                max_entries: entries,
                max_age_days: days,
                max_bytes: old_retention.max_bytes,
            };
            settings.table_mode = mode;
            (old_retention, old_mode)
        };
        let new_retention = Retention {
            max_entries: entries,
            max_age_days: days,
            max_bytes: old_retention.max_bytes,
        };
        defaults::save_retention(new_retention);
        defaults::save_table_mode(mode);
        if mode != old_mode {
            self.runtime.reset_clipboard_baseline_current();
        }
        if old_retention.max_entries != entries || old_retention.max_age_days != days {
            self.runtime.cancel_paste_tasks();
        }
        if let Some(window) = self.ui.settings.borrow().as_ref() {
            window.set_status(Some(self.ui.strings.settings_saved()));
            window.update_history(new_retention, mode, self.usage.get(), self.ui.strings);
        }
        if (old_retention.max_entries != entries || old_retention.max_age_days != days)
            && self.ocr_source.get().is_some()
        {
            self.cancel_ocr_window(false);
        }
        if let Some(writer) = self.runtime.writer.get().cloned() {
            let _ = writer.send(WriterMsg::Prune(new_retention));
        }
        self.request_usage();
        self.refresh_status();
    }

    pub fn refresh_permissions(&self) {
        let access = pasteboard::access_behavior(&self.runtime.board());
        let old = self.runtime.access();
        self.runtime
            .access
            .store(access.atomic_value(), Ordering::SeqCst);
        if old != access {
            self.runtime.reset_clipboard_baseline_current();
        }
        if access == ClipboardAccess::AlwaysAllow {
            self.mark_onboarding_seen();
        }
        self.update_permission_windows();
        self.refresh_status();
    }

    pub fn enable_recording(&self) {
        let access = self.runtime.access();
        match access {
            ClipboardAccess::Default => {
                if self.authorizing.replace(true) {
                    return;
                }
                clipboard::request_authorization(Arc::clone(&self.runtime));
            }
            ClipboardAccess::Ask | ClipboardAccess::AlwaysDeny | ClipboardAccess::Unknown => {
                system::open_clipboard_settings();
            }
            ClipboardAccess::AlwaysAllow => {
                self.refresh_permissions();
            }
        }
    }

    pub fn add_exclusion(&self) {
        NSApplication::sharedApplication(self.mtm).activate();
        let panel = NSOpenPanel::openPanel(self.mtm);
        panel.setTitle(Some(&NSString::from_str(self.ui.strings.choose_app())));
        panel.setCanChooseFiles(true);
        panel.setCanChooseDirectories(false);
        panel.setAllowsMultipleSelection(false);
        panel.setTreatsFilePackagesAsDirectories(false);
        if panel.runModal() != NSModalResponseOK {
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
        let Some(bundle_id) = system::bundle_identifier_at_path(&path) else {
            if let Some(window) = self.ui.settings.borrow().as_ref() {
                window.set_exclusions_status(Some(self.ui.strings.exclude_no_bundle()));
            }
            return;
        };
        let name = system::app_name_for_bundle(&bundle_id).unwrap_or_else(|| bundle_id.clone());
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
        if already_excluded {
            if let Some(window) = self.ui.settings.borrow().as_ref() {
                window.set_exclusions_status(Some(self.ui.strings.exclude_duplicate()));
            }
            return;
        }

        let alert = NSAlert::new(self.mtm);
        alert.setMessageText(&NSString::from_str(self.ui.strings.exclude_title()));
        alert.setInformativeText(&NSString::from_str(&self.ui.strings.exclude_message(&name)));
        alert.addButtonWithTitle(&NSString::from_str(self.ui.strings.exclude_keep()));
        alert.addButtonWithTitle(&NSString::from_str(self.ui.strings.exclude_delete()));
        alert.addButtonWithTitle(&NSString::from_str(self.ui.strings.cancel()));
        let response = alert.runModal();
        if response != NSAlertFirstButtonReturn && response != NSAlertSecondButtonReturn {
            return;
        }
        let delete_old = response == NSAlertSecondButtonReturn;

        {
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
        }
        self.runtime.reset_clipboard_baseline_current();
        self.runtime.cancel_paste_tasks();
        self.snapshot_dirty.set(true);
        if delete_old {
            let deleted_ocr_source = self
                .ocr_source
                .get()
                .map(|id| {
                    self.snapshot
                        .borrow()
                        .iter()
                        .chain(self.fixed_history.borrow().iter())
                        .chain(self.search_results.borrow().iter())
                        .any(|summary| {
                            summary.id == id
                                && summary.source_app.as_deref() == Some(bundle_id.as_str())
                        })
                })
                .unwrap_or(false);
            if deleted_ocr_source {
                self.cancel_ocr_window(false);
            }
            self.invalidate_summary_requests();
            self.invalidate_usage_requests();
            self.snapshot
                .borrow_mut()
                .retain(|summary| summary.source_app.as_deref() != Some(bundle_id.as_str()));
            self.fixed_history
                .borrow_mut()
                .retain(|summary| summary.source_app.as_deref() != Some(bundle_id.as_str()));
            self.search_results
                .borrow_mut()
                .retain(|summary| summary.source_app.as_deref() != Some(bundle_id.as_str()));
            self.refresh_candidates_from_fixed_history();
            self.invalidate_thumbnails();
            self.cancel_search_requests();
            self.search_pending.set(self.search_active.get());
            if self.ui.panel.window.isVisible() {
                let rows = self.row_models();
                self.ui.panel.set_rows(rows);
                self.update_empty_label();
                self.layout_panel();
            }
            if let Some(writer) = self.runtime.writer.get().cloned() {
                let _ = writer.send(WriterMsg::DeleteSource(bundle_id.clone()));
            }
        }
        let settings = self
            .runtime
            .settings
            .read()
            .map(|settings| settings.clone())
            .unwrap_or_default();
        let added_status = self.ui.strings.exclude_added(&name);
        if let Some(window) = self.ui.settings.borrow().as_ref() {
            window.update_exclusions(&settings.excluded_apps, self.ui.strings);
            window.set_exclusions_status(Some(&added_status));
        }
        self.request_usage();
        self.refresh_status();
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
        self.invalidate_summary_requests();
        self.invalidate_usage_requests();
        let name = system::app_name_for_bundle(&removed).unwrap_or(removed);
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
        let mut slot = self.ui.onboarding.borrow_mut();
        let window = if let Some(existing) = slot.as_ref() {
            existing
        } else {
            let created = OnboardingWindow::new(self.mtm, &self.actions, self.ui.strings);
            *slot = Some(created);
            slot.as_ref().expect("onboarding just created")
        };
        window.update(self.runtime.access(), system::ax_trusted(), self.ui.strings);
        window.show(self.mtm);
    }

    // --- Status and toasts ------------------------------------------------

    fn set_transient(&self, text: &str) {
        *self.transient.borrow_mut() = Some((text.to_owned(), Instant::now()));
        self.refresh_status();
    }

    fn refresh_status(&self) {
        let text = self.status_text();
        let mut last = self.last_status.borrow_mut();
        if last.as_deref() != text.as_deref() {
            self.ui.panel.set_status(text.as_deref());
            *last = text;
        }
    }

    fn status_text(&self) -> Option<String> {
        if let Some((text, started)) = self.transient.borrow().as_ref() {
            if started.elapsed() <= STATUS_TRANSIENT_DURATION {
                return Some(text.clone());
            }
        }
        if self.runtime.storage_failed.load(Ordering::SeqCst) {
            return Some(self.ui.strings.storage_unavailable().to_owned());
        }
        if !self.runtime.storage_ready.load(Ordering::SeqCst) {
            return Some(self.ui.strings.loading_history().to_owned());
        }
        if self.runtime.paused.load(Ordering::SeqCst) {
            return Some(self.ui.strings.paused().to_owned());
        }
        if self.runtime.locked.load(Ordering::SeqCst) {
            return Some(self.ui.strings.locked().to_owned());
        }
        if !self.runtime.session_active.load(Ordering::SeqCst) {
            return Some(self.ui.strings.session_inactive().to_owned());
        }
        if self.runtime.secure_input.load(Ordering::SeqCst) {
            return Some(self.ui.strings.secure_input().to_owned());
        }
        if !self.runtime.access().allows_automatic_capture() {
            return Some(
                self.ui
                    .strings
                    .clipboard_access_label(self.runtime.access())
                    .to_owned(),
            );
        }
        if self.slow_shown.get() {
            return Some(self.ui.strings.reading_slow().to_owned());
        }
        None
    }

    fn show_toast(&self, text: &str) {
        if let Some(screen) = screen::active_screen(self.mtm) {
            self.ui.show_toast(text, screen.visibleFrame());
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

    /// Starts one cache-only summaries refresh when the slot is free. The
    /// visible fixed list is not published; stale in-flight results are retried
    /// by the summaries handler with the latest history version.
    fn request_cached_summaries(&self) {
        if self.summary_request.get().is_some()
            || self.summary_failed.get()
            || self.runtime.history().is_none()
        {
            return;
        }
        self.request_summaries(false);
    }

    fn request_summaries(&self, apply_on_open: bool) {
        let Some(history) = self.runtime.history() else {
            return;
        };
        let token = self.summary_token.get().saturating_add(1);
        self.summary_token.set(token);
        let version = self.history_version.get();
        self.summary_request.set(Some(SummaryRequest {
            token,
            apply_on_open,
            version,
            open_token: self.open_token.get(),
        }));
        self.summary_failed.set(false);

        let limit = self
            .runtime
            .settings
            .read()
            .map(|settings| settings.retention.max_entries.min(SNAPSHOT_LIMIT))
            .unwrap_or(SNAPSHOT_LIMIT);
        let sender = self.ui_tx.clone();
        let watched = self
            .ocr_source
            .get()
            .map(|id| (id, self.runtime.ocr_generation.load(Ordering::SeqCst)));
        let spawn = thread::Builder::new()
            .name("clipmini-summaries".into())
            .spawn(move || {
                let rows = history
                    .summaries(limit, 0)
                    .map_err(|error| error.to_string());
                let _ = sender.send(UiEvent::SummariesLoaded { token, rows });
                if let Some((id, generation)) = watched {
                    if matches!(history.exists(id), Ok(false)) {
                        let _ = sender.send(UiEvent::OcrFinished {
                            id,
                            generation,
                            outcome: OcrOutcome::Canceled,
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
        if self.usage_loading.get() {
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
        let spawn = thread::Builder::new()
            .name("clipmini-usage".into())
            .spawn(move || {
                let usage = history.usage().ok();
                let _ = sender.send(UiEvent::UsageLoaded {
                    token,
                    version,
                    usage,
                });
            });
        if spawn.is_err() {
            self.usage_loading.set(false);
        }
    }

    fn start_storage(&self) {
        let runtime = Arc::clone(&self.runtime);
        let result = thread::Builder::new()
            .name("clipmini-storage".into())
            .spawn(move || storage_thread(runtime));
        if result.is_err() {
            self.runtime.storage_failed.store(true, Ordering::SeqCst);
            let _ = self.ui_tx.send(UiEvent::StorageFailed);
            self.set_transient(self.ui.strings.storage_unavailable());
        }
    }

    // --- Keyboard, context menu and IME ----------------------------------

    fn handle_local_event(&self, event: &NSEvent) -> bool {
        let event_type = event.r#type();
        if event_type != NSEventType::KeyDown
            && event_type != NSEventType::FlagsChanged
            && event_type != NSEventType::RightMouseDown
        {
            return false;
        }
        let Some(event_window) = event.window(self.mtm) else {
            return false;
        };
        if event_type == NSEventType::KeyDown {
            if event
                .modifierFlags()
                .contains(NSEventModifierFlags::Command)
                && self.ui.menu.perform_close_key_equivalent(event)
            {
                return true;
            }
            if self.hotkey_recording.get()
                && self
                    .ui
                    .settings
                    .borrow()
                    .as_ref()
                    .is_some_and(|settings| std::ptr::eq(&*event_window, &*settings.window))
            {
                self.capture_hotkey(event);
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
        let panel_window: &NSWindow = &self.ui.panel.window;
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
            text_input::responder_has_marked_text(self.ui.panel.window.firstResponder().as_deref());
        let key_code = event.keyCode();
        if has_marked_text && matches!(key_code, 123 | 124 | 125 | 126 | 36 | 53) {
            // The input method gets arrows, Return and Escape while composing.
            return false;
        }

        if command && !shift && !option && !control {
            if let Some(chars) = event.charactersIgnoringModifiers() {
                let text = chars.to_string();
                if text.len() == 1 {
                    if let Some(digit) = text.chars().next().and_then(|c| c.to_digit(10)) {
                        if (1..=9).contains(&digit) {
                            self.paste_index(digit as usize - 1);
                            return true;
                        }
                    }
                }
            }
            if key_code == 43 {
                self.show_settings();
                return true;
            }
        }

        if command && shift && !option && !control && key_code == 36 {
            self.paste_selected(true);
            return true;
        }

        if !command && !option && !control {
            match key_code {
                126 => {
                    self.ui.panel.select_relative(-1);
                    true
                }
                125 => {
                    self.ui.panel.select_relative(1);
                    true
                }
                36 => {
                    self.paste_selected(false);
                    true
                }
                53 => {
                    self.close_panel();
                    true
                }
                49 => {
                    // Space belongs to the search field; no list action.
                    false
                }
                _ => false,
            }
        } else {
            false
        }
    }

    fn paste_index(&self, index: usize) {
        if self.ui.panel.row_at(index).is_none() {
            return;
        }
        self.user_interacted.set(true);
        self.ui.panel.select_index(index);
        self.paste_selected(false);
    }

    fn handle_context_menu(&self, event: &NSEvent) -> bool {
        let point = self
            .ui
            .panel
            .table
            .convertPoint_fromView(event.locationInWindow(), None);
        let row = self.ui.panel.table.rowAtPoint(point);
        if row < 0 {
            return false;
        }
        self.ui.panel.close_preview();
        self.ui.panel.select_index(row as usize);
        let (has_text, is_image) = self
            .ui
            .panel
            .row_at(row as usize)
            .map(|row| (row.has_text(), row.summary.kind == EntryKind::Image))
            .unwrap_or((false, false));
        self.ui.panel.prepare_context_menu(has_text, is_image);
        objc2_app_kit::NSMenu::popUpContextMenu_withEvent_forView(
            &self.ui.panel.context_menu,
            event,
            &self.ui.panel.table,
        );
        if self.ui.panel.window.isVisible() {
            self.ui.panel.focus_search();
        }
        true
    }
}

fn panel_height(rows: usize) -> f64 {
    let table_height = if rows == 0 {
        EMPTY_LIST_HEIGHT
    } else {
        rows.min(MAX_VISIBLE_ROWS) as f64 * ROW_HEIGHT
    };
    // Matches Panel::layout: table_bottom = 44, table_top = height - 56.
    table_height + 100.0
}

fn storage_thread(runtime: Arc<Runtime>) {
    let Some(home) = std::env::var_os("HOME") else {
        fail_storage(&runtime);
        return;
    };
    let mut directory = PathBuf::from(home);
    directory.push("Library/Application Support/Clipmini");
    if std::fs::create_dir_all(&directory).is_err() {
        fail_storage(&runtime);
        return;
    }
    let path = directory.join(HISTORY_DB_FILE);
    let database_exists = path.exists();

    let key = match keychain::load_history_key() {
        Ok(Some(key)) => key,
        Ok(None) if !database_exists => match keychain::create_history_key() {
            Ok(key) => key,
            Err(keychain::KeychainError::Duplicate) => match keychain::load_history_key() {
                Ok(Some(key)) => key,
                _ => {
                    fail_storage(&runtime);
                    return;
                }
            },
            Err(_) => {
                fail_storage(&runtime);
                return;
            }
        },
        _ => {
            fail_storage(&runtime);
            return;
        }
    };

    let history = match History::open(&path, key) {
        Ok(history) => Arc::new(history),
        Err(_) => {
            fail_storage(&runtime);
            return;
        }
    };
    let (writer_tx, writer_rx) = mpsc::channel();
    spawn_writer(writer_rx, Arc::clone(&runtime), Arc::clone(&history));
    let _ = runtime.history.set(history);
    let _ = runtime.writer.set(writer_tx);
    runtime.storage_ready.store(true, Ordering::SeqCst);
    runtime.storage_failed.store(false, Ordering::SeqCst);
    runtime.reset_clipboard_baseline_current();
    let _ = runtime.ui.send(UiEvent::StorageReady);
}

fn fail_storage(runtime: &Runtime) {
    runtime.storage_ready.store(false, Ordering::SeqCst);
    runtime.storage_failed.store(true, Ordering::SeqCst);
    let _ = runtime.ui.send(UiEvent::StorageFailed);
}

fn spawn_writer(receiver: Receiver<WriterMsg>, runtime: Arc<Runtime>, history: Arc<History>) {
    let _ = thread::Builder::new()
        .name("clipmini-history-writer".into())
        .spawn(move || {
            while let Ok(message) = receiver.recv() {
                let (result, mutated) = match message {
                    WriterMsg::Save {
                        capture,
                        retention,
                        expected_epoch,
                        ack,
                    } => {
                        let result = history
                            .save(capture, &retention, expected_epoch, &runtime.epoch)
                            .map(|_| true);
                        let _ = ack.send(());
                        (result, false)
                    }
                    WriterMsg::Clear => (history.clear().map(|_| true), true),
                    WriterMsg::Delete(id) => (history.delete(id).map(|_| true), true),
                    WriterMsg::Prune(retention) => (history.prune(&retention).map(|_| true), true),
                    WriterMsg::DeleteSource(source) => {
                        (history.delete_source(&source).map(|_| true), true)
                    }
                };
                match result {
                    Ok(true) => {
                        let event = if mutated {
                            UiEvent::HistoryMutated
                        } else {
                            UiEvent::HistoryChanged
                        };
                        let _ = runtime.ui.send(event);
                    }
                    Ok(false) => {}
                    Err(_) => {
                        let _ = runtime.ui.send(UiEvent::HistoryError);
                    }
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::{
        panel_height, summary_result_state, SearchJob, SearchQueue, SummaryRequest,
        SummaryResultState, ThumbnailCache, ThumbnailJob, ThumbnailQueue, THUMBNAIL_CACHE_BYTES,
        THUMBNAIL_QUEUE_LIMIT,
    };
    use crate::config::{EMPTY_LIST_HEIGHT, MAX_VISIBLE_ROWS, ROW_HEIGHT};
    use clipmini::{EntryKind, EntrySummary, SaveMode};
    use std::collections::HashSet;

    fn summary(id: i64) -> EntrySummary {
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
    fn fixed_candidates_exclude_new_rows_and_keep_result_order() {
        let candidates: HashSet<i64> = [1, 3].into_iter().collect();
        let mut rows = vec![summary(3), summary(2), summary(1)];
        rows.retain(|row| candidates.contains(&row.id));
        assert_eq!(
            rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![3, 1]
        );
    }

    #[test]
    fn latest_search_replaces_the_pending_query() {
        let queue = SearchQueue::new();
        queue.push(SearchJob {
            token: 1,
            version: 1,
            query: "first".to_owned(),
        });
        queue.push(SearchJob {
            token: 2,
            version: 1,
            query: "second".to_owned(),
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
        assert_eq!(queue.pop().expect("queued thumbnail").id, 7);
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

    #[test]
    fn panel_height_handles_empty_and_full_rows() {
        assert!(panel_height(0) >= EMPTY_LIST_HEIGHT);
        let full = panel_height(MAX_VISIBLE_ROWS);
        let more = panel_height(MAX_VISIBLE_ROWS + 20);
        assert_eq!(full, more);
        assert!(full > panel_height(1));
        assert!(panel_height(1) - panel_height(0) == ROW_HEIGHT - EMPTY_LIST_HEIGHT);
    }
}
