#![windows_subsystem = "windows"]

mod config;
mod core;
mod events;
mod platform;
mod runtime;
mod ui;

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use clipmini::constants::SUMMARY_MAX_CHARS;
use clipmini::now_millis;
use clipmini::transform::Transform;
use core::compose::{ComposeEntry, ComposeRequest, MergeOrder, Separator};
use windows_reactor::*;

use clipmini::history::{
    CleanupCandidate, DeleteOutcome, HistorySnapshot, PruneEstimate, PruneOutcome, SearchResult,
};
use config::{
    CaptureProblem, EMPTY_LIST_HEIGHT, FEEDBACK_FOOTER_EXTRA_HEIGHT, FILTER_HEIGHT,
    HOVER_HEADER_GAP, HOVER_HEADER_HEIGHT, HOVER_IMAGE_HEIGHT, HOVER_IMAGE_WIDTH,
    HOVER_LEAVE_DELAY_MS, HOVER_MIN_WIDTH, HOVER_PADDING, HOVER_SHOW_DELAY_MS,
    HOVER_SWITCH_DELAY_MS, HOVER_TEXT_HEIGHT, HOVER_WIDTH, MULTI_FOOTER_EXTRA_HEIGHT, OCR_HEIGHT,
    OCR_WIDTH, PANEL_SIDE_MARGIN, PANEL_TOP_MARGIN, PANEL_WIDTH, PanelPosition, QUICKLOOK_HEIGHT,
    QUICKLOOK_WIDTH, ROW_HEIGHT, RowKind, RowModel, SNAPSHOT_LIMIT, STATUS_TRANSIENT_DURATION,
    Settings, Shortcut, UI_TICK_INTERVAL, display_hotkey, panel_fixed_height,
};
use core::compose::ComposeError;
use core::filters::{self, Filters};
use events::{HistoryCommit, HistoryWrite, SearchRequestKey, UiSender};
use events::{HoverPayload, QuickLookPayload, SequenceStepIntent, UiEvent};
use platform::formats::{RichTextExtract, capture_text_result};
use platform::hotkey::{HotkeyAction, Hotkeys};
use platform::paste::{PasteOutcome, Task as PasteTask};
use platform::storage::{HistoryOpenErrorKind, SettingsLoad};
use platform::ticker::Ticker;
use platform::update::{UpdateCheckOutcome, UpdateUiState};
use platform::{process, session, storage, toast, update};
use runtime::Runtime;
use ui::onboarding::OnboardingOutcome;
use ui::panel::BatchTarget;
use ui::panel::{Panel, PanelEvent, PanelInput, SearchFailure};
use ui::quicklook_doc::{GridIndex, TextDocument};
use ui::settings::RecoveryReason;
use ui::strings::{Strings, is_paste_message, paste_failure_message};

static INSTANCE: OnceLock<Arc<platform::single_instance::SingleInstance>> = OnceLock::new();

#[derive(Clone)]
enum RootMsg {
    Tick,
    TogglePanel,
    Panel(PanelEvent),
    Tray(Key),
    OpenDataDir,
    SaveRecoveredSettings,
    CloseSettings,
    SettingsChanged(Box<Settings>, Box<Settings>),
    ReloadSettings,
    RebuildHistory,
    CleanupSource(String),
    OnboardingDone(OnboardingOutcome),
    RetrySettings,
    RetryHistory,
    QuickLookNavigate(i32),
    CloseQuickLook,
    QuickLookCopy(i64),
    QuickLookCopyImage((i64, [u32; 4])),
    QuickLookPasteImage((i64, [u32; 4])),
    ExportSlice(ui::quicklook::QuickLookSelectionAction),
    QuickLookPaste(i64),

    QuickLookOcr((i64, Option<[u32; 4]>)),
    CloseOcr,
    OcrCopy(String),
    OcrPaste(String),
    ComposeOrder(MergeOrder),
    ComposeSeparator(Separator),
    ComposeTransform(Option<Transform>),
    ComposeSubmit((Option<isize>, ComposeRequest)),
    CloseCompose,
    ClearHistory,
    CheckUpdates,
    InstallUpdate,
    RepairUninstaller,
}

enum Selection {
    Slice(ui::quicklook::ExportSlice),
    Image([u32; 4]),
}

// Native close drops the component without a button message. Explicit close
// consumes the same callback so teardown cannot notify the root twice.
struct WindowClose(Option<Callback<()>>);

impl WindowClose {
    fn new(callback: &Callback<()>) -> Self {
        Self(Some(callback.clone()))
    }

    fn update(&mut self, callback: &Callback<()>) {
        if let Some(current) = &mut self.0 {
            current.clone_from(callback);
        }
    }

    fn notify(&mut self) {
        if let Some(callback) = self.0.take() {
            callback.call(());
        }
    }
}

impl Drop for WindowClose {
    fn drop(&mut self) {
        self.notify();
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StartupGate {
    PendingPreflight,
    Recovery(RecoveryReason),
    Ready,
}

impl StartupGate {
    fn editable(self, history_ready: bool, has_draft: bool, busy: bool) -> bool {
        match self {
            Self::Ready => history_ready,
            Self::PendingPreflight | Self::Recovery(RecoveryReason::ReadOnly) => false,
            Self::Recovery(_) => has_draft && !busy,
        }
    }

    fn reason(self) -> Option<RecoveryReason> {
        match self {
            Self::Ready => None,
            Self::PendingPreflight => Some(RecoveryReason::Pending),
            Self::Recovery(reason) => Some(reason),
        }
    }
}

fn startup_settings(
    read: storage::SettingsRead,
    files: storage::StorageFiles,
    pending: bool,
    readonly: bool,
) -> (Settings, StartupGate, Option<String>) {
    let mut gate = StartupGate::Ready;
    let mut error = None;
    let settings = match read.load {
        SettingsLoad::Loaded(mut settings) => {
            settings.capture_enabled &= read.capture_enabled_present;
            if files.has_data() && read.retention_defaulted {
                gate = StartupGate::PendingPreflight;
            }
            *settings
        }
        SettingsLoad::Missing => {
            if files.has_data() {
                gate = StartupGate::Recovery(RecoveryReason::MissingSettings);
            }
            Settings {
                capture_enabled: false,
                ..Settings::default()
            }
        }
        SettingsLoad::Failed(message) => {
            error = Some(message);
            gate = StartupGate::Recovery(RecoveryReason::DamagedSettings);
            Settings {
                capture_enabled: false,
                ..Settings::default()
            }
        }
    };
    if readonly {
        gate = StartupGate::Recovery(RecoveryReason::ReadOnly);
    } else if files.incomplete() {
        gate = StartupGate::Recovery(RecoveryReason::IncompleteStorage);
    } else if pending && !matches!(gate, StartupGate::Recovery(_)) {
        gate = StartupGate::Recovery(RecoveryReason::Retention);
    }
    (settings, gate, error)
}

fn read_startup(readonly: bool) -> (Settings, StartupGate, Option<String>) {
    let Some(dir) = storage::data_dir() else {
        return startup_settings(
            storage::load_settings_readonly(),
            Default::default(),
            true,
            true,
        );
    };
    let files = storage::inspect_storage_files(&dir);
    let pending = storage::recovery_pending(&dir).unwrap_or(true);
    startup_settings(storage::load_settings_readonly(), files, pending, readonly)
}

// Settings callbacks can still be queued when a tray action or a writer result arrives.
fn merge_settings(mut latest: Settings, base: &Settings, next: Settings) -> Settings {
    macro_rules! merge {
        ($($field:ident),*) => { $(if base.$field != next.$field { latest.$field = next.$field; })* };
    }
    merge!(
        capture_enabled,
        excluded_apps,
        excluded_file_types,
        max_entry_mib,
        retention,
        table_mode,
        shortcuts,
        hide_previews,
        visible_rows,
        panel_scale,
        panel_position,
        auto_check_updates,
        font_family,
        theme
    );
    latest
}

fn onboarding_result(mut settings: Settings, outcome: OnboardingOutcome) -> Settings {
    settings.has_seen_onboarding = true;
    match outcome {
        OnboardingOutcome::Enable => settings.capture_enabled = true,
        OnboardingOutcome::Decline => settings.capture_enabled = false,
        OnboardingOutcome::Dismissed => {}
    }
    settings
}

#[derive(Clone)]
struct CheckedItem {
    id: i64,
    kind: RowKind,
    has_text: bool,
    summary: String,
    created_at: i64,
}

impl From<&RowModel> for CheckedItem {
    fn from(row: &RowModel) -> Self {
        Self {
            id: row.summary.id,
            kind: row.kind,
            has_text: row.has_text(),
            summary: row.summary.summary.clone(),
            created_at: row.summary.created_at,
        }
    }
}

#[derive(Clone)]
enum CleanupScope {
    All,
    Time {
        start: i64,
        end: i64,
        last_hour: bool,
    },
    Source(String),
}

struct PendingCleanup {
    scope: CleanupScope,
    session: u64,
    undo_gen: u64,
    freeze: runtime::CleanupFreeze,
}

struct CleanupPlan {
    snapshot: Vec<CleanupCandidate>,
    title: &'static str,
    message: String,
}

struct QuickLookState {
    doc: Option<Arc<TextDocument>>,
    grid: Option<Arc<GridIndex>>,
    loaded: bool,
    id: i64,
    preview: Rc<ui::quicklook::Preview>,
    title: String,
    size: (f64, f64),
    position: ScreenPoint,
}

const SEQ_CURRENT: u32 = 1;
const SEQ_COPY_NEXT: u32 = 2;
const SEQ_BACK: u32 = 3;
const SEQ_SKIP: u32 = 4;
const SEQ_STOP: u32 = 5;

struct SequenceState {
    items: Vec<CheckedItem>,
    item: usize,
    target: config::TargetSnapshot,
    copied_current: bool,
    sending_item: Option<usize>,
    task: PasteTask,
}

impl SequenceState {
    fn advance(&mut self, forward: bool) -> bool {
        self.copied_current = false;
        if forward {
            self.item += 1;
        } else {
            self.item = self.item.saturating_sub(1);
        }
        self.item < self.items.len()
    }

    fn can_copy_next(&self) -> bool {
        self.copied_current && self.item + 1 < self.items.len()
    }
}

struct HoverState {
    id: i64,
    index: usize,
    kind: RowKind,
    summary: String,
    excerpt: bool,
    image: Option<EncodedImage>,
    image_size: Option<(u32, u32)>,
    image_display: Option<(f64, f64)>,
    loaded: bool,
    scale: f64,
    width: f64,
    height: f64,
    position: ScreenPoint,
    indicator_side: i8,
    row_top: f64,
}

type WorkerTask = Box<dyn FnOnce() + Send>;

struct LatestWorker {
    pending: Arc<Mutex<Option<WorkerTask>>>,
    wake: mpsc::SyncSender<()>,
}

impl LatestWorker {
    fn start(name: &str) -> Option<Self> {
        let (wake, rx) = mpsc::sync_channel(1);
        let pending = Arc::new(Mutex::new(None::<WorkerTask>));
        let slot = Arc::clone(&pending);
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                while rx.recv().is_ok() {
                    let task = slot.lock().unwrap_or_else(|err| err.into_inner()).take();
                    if let Some(task) = task {
                        task();
                    }
                }
            })
            .ok()?;
        Some(Self { pending, wake })
    }

    fn submit(&self, task: WorkerTask) -> bool {
        // Replace obsolete input even when the worker is decrypting a large clip.
        *self.pending.lock().unwrap_or_else(|err| err.into_inner()) = Some(task);
        !matches!(
            self.wake.try_send(()),
            Err(mpsc::TrySendError::Disconnected(()))
        )
    }
}

fn submit_latest(worker: &mut Option<LatestWorker>, name: &str, task: WorkerTask) -> bool {
    if worker.is_none() {
        *worker = LatestWorker::start(name);
    }
    if worker.as_ref().is_some_and(|worker| worker.submit(task)) {
        return true;
    }
    *worker = None;
    false
}

fn matches_opening_capture(
    waiting: Option<(u32, Instant)>,
    initial: u32,
    final_sequence: u32,
) -> bool {
    waiting.is_some_and(|(pending, _)| pending == initial || pending == final_sequence)
}

fn cleanup_candidates(
    history: &clipmini::History,
    scope: &CleanupScope,
) -> clipmini::Result<Vec<CleanupCandidate>> {
    match scope {
        CleanupScope::All => history.clear_candidates(),
        CleanupScope::Time { start, end, .. } => history.cleanup_candidates_between(*start, *end),
        CleanupScope::Source(rule) => {
            let mut candidates = history.source_cleanup_candidates()?;
            candidates.retain(|row| {
                row.source_app
                    .as_deref()
                    .is_some_and(|source| process::matches_source(rule, source))
            });
            Ok(candidates)
        }
    }
}

fn cleanup_prompt(
    strings: Strings,
    scope: &CleanupScope,
    snapshot: &[CleanupCandidate],
) -> (&'static str, String) {
    let count = snapshot.len();
    let title = match scope {
        CleanupScope::All => strings.clear_title(),
        CleanupScope::Time {
            last_hour: true, ..
        } => strings.t("清理最近一小时？", "Clear last hour?"),
        CleanupScope::Time { .. } => strings.t("清理今天？", "Clear today?"),
        CleanupScope::Source(_) => strings.t("清理旧记录", "Remove existing entries"),
    };
    let mut message = if let CleanupScope::Source(rule) = scope {
        let sources: std::collections::BTreeSet<_> = snapshot
            .iter()
            .filter_map(|item| item.source_app.as_deref())
            .collect();
        let names: Vec<_> = sources.iter().map(|s| s.to_string()).collect();
        let sample = &names[..names.len().min(12)];
        let mut message = format!(
            "{rule} · {}\n{}",
            strings.cleanup_sources(&names, count),
            sample.join("\n")
        );
        if sources.len() > sample.len() {
            message.push('…');
        }
        message
    } else if strings.zh() {
        format!("将删除 {count} 条记录。")
    } else {
        format!("Delete {count} entries?")
    };
    message.push('\n');
    message.push_str(strings.clear_message());
    (title, message)
}

fn commit_retention(
    runtime: &Runtime,
    history: &clipmini::History,
    proposed: Settings,
    recovery: bool,
    confirmed: &[i64],
    persist: impl Fn(&Settings) -> Result<(), String>,
) -> clipmini::Result<PruneOutcome> {
    let policy = proposed.retention.retention();
    let epoch = runtime.retention_policy().1;
    let mut persisted = false;
    let result = history.prune_confirmed_plan(
        &policy,
        confirmed,
        || !runtime.stopped.load(Ordering::Acquire) && runtime.retention_policy().1 == epoch,
        || {
            let mut merged = if recovery {
                proposed.clone()
            } else {
                runtime.settings()
            };
            merged.retention.clone_from(&proposed.retention);
            persist(&merged).map_err(std::io::Error::other)?;
            persisted = true;
            Ok(())
        },
        |deleted| {
            runtime.cancel_tasks_for_ids(deleted);
            if recovery {
                runtime.update_settings(proposed.clone());
            } else {
                let mut latest = runtime.settings.write().unwrap_or_else(|e| e.into_inner());
                latest.retention.clone_from(&proposed.retention);
                runtime.publish_retention(policy);
            }
        },
    );
    if result.is_err() && persisted && !recovery {
        persist(&runtime.settings()).map_err(std::io::Error::other)?;
    }
    result
}

fn finish_prune(
    runtime: &Runtime,
    history: &clipmini::History,
    operation: HistoryWrite,
    result: clipmini::Result<PruneOutcome>,
) {
    let result = match result {
        Ok(PruneOutcome::Applied(plan)) => {
            runtime.invalidate();
            Ok(history_commit(history, plan.ids))
        }
        Ok(_) => Err("Retention policy changed".into()),
        Err(e) => Err(e.to_string()),
    };
    runtime.ui.send(UiEvent::HistoryWriteFinished {
        version: runtime.history_version.load(Ordering::Acquire),
        operation,
        result,
    });
}

fn history_commit(history: &clipmini::History, deleted_ids: Vec<i64>) -> HistoryCommit {
    HistoryCommit {
        deleted_ids,
        usage_snapshot: history.usage_and_expiration().ok(),
        database_size: storage::database_size(),
    }
}

struct RootApp {
    runtime: Arc<Runtime>,
    tx: UiSender,
    rx: Receiver<UiEvent>,
    ticker: Option<Ticker>,
    tick_pending: Rc<Cell<bool>>,
    last_can_undo: bool,
    hotkeys: Hotkeys,
    panel_open: bool,
    panel_target: Option<config::TargetSnapshot>,
    panel_hwnd: Rc<Cell<isize>>,
    quicklook_hwnd: Rc<Cell<isize>>,
    panel_focus_serial: u64,
    navigation_serial: u64,
    panel_generation: u64,
    panel_focus_seen: bool,
    actions_serial: u64,
    details: Option<String>,
    details_token: Arc<AtomicU64>,
    hover: Option<HoverState>,
    hover_target: Option<(i64, usize, f64)>,
    hover_due: Option<i64>,
    hover_leave_at: Option<i64>,
    hover_hwnd: Rc<Cell<isize>>,
    hover_epoch: Rc<Cell<u64>>,
    hover_token: Arc<AtomicU64>,
    ocr_hwnd: Rc<Cell<isize>>,
    ocr_position: ScreenPoint,
    ocr_target: Option<config::TargetSnapshot>,
    rows: Rc<Vec<RowModel>>,
    sources: Rc<Vec<String>>,
    // Captures must not move shortcuts while the panel is open.
    panel_max_id: Option<i64>,
    opening_capture: Option<(u32, Instant)>,
    sources_dirty: bool,
    literal_search: bool,
    literal_filters: Filters,
    list_generation: u64,
    checked_generation: u64,
    checked_ids: Arc<[i64]>,
    batch_feedback: Option<String>,
    details_id: Option<i64>,
    numbered_ids: Vec<i64>,
    checked: Vec<CheckedItem>,
    filters_open: bool,
    selected: Option<usize>,
    query: String,
    status: Option<String>,
    status_until: Option<i64>,
    history_ready: bool,
    startup_gate: StartupGate,
    recovery_draft: Option<Settings>,
    storage_error_kind: Option<HistoryOpenErrorKind>,
    settings_revision: u64,
    settings_commit_version: u64,
    retention_pending: Option<Settings>,
    draft_estimating: bool,
    pending_cleanup: Option<PendingCleanup>,
    prune_busy: bool,
    notifications: Receiver<session::Notification>,
    feedback_seq: u64,
    feedback_monitor: ([i32; 4], u32),
    toast_expected_sequence: Option<u32>,
    sequence_menu_pending: bool,
    quicklook_worker: Option<LatestWorker>,
    reconcile_worker: Option<LatestWorker>,
    batch_worker: Option<LatestWorker>,
    batch_request: u64,
    probe_busy: bool,
    install_probe: Option<update::InstallProbe>,
    update_outcome: Option<UpdateCheckOutcome>,
    storage_error: Option<String>,
    settings_error: Option<String>,
    settings_unsaved: bool,
    cleanup_failed: bool,
    action_error: Option<String>,
    settings_open: bool,
    visual_epoch: u64,
    onboarding_open: bool,
    sequence: Option<SequenceState>,
    quicklook: Option<QuickLookState>,
    compose_task: Option<u64>,
    compose_error: Option<String>,
    search_token: Arc<AtomicU64>,
    searches: Option<LatestWorker>,
    hover_images: Option<LatestWorker>,
    searching: bool,
    search_failure: Option<SearchFailure>,
    update_status: String,
    update_release: Option<platform::update::ReleaseInfo>,
    update_busy: bool,
    update_manual_check: bool,
    update_error: Option<String>,
    next_expiration: Option<i64>,
    usage_text: String,
    ocr_open: bool,
    ocr_id: i64,
    ocr_paste_task: Option<u64>,
    ocr_copy_task: Option<u64>,
    ocr_copied_until: Option<i64>,
    ocr_generation: Arc<AtomicU64>,
    quicklook_token: Arc<AtomicU64>,
    quicklook_copy_task: Option<u64>,
    quicklook_copied_until: Option<i64>,
    quicklook_error: Option<String>,
    thumbnails: Option<Arc<core::thumbnail::ThumbnailQueue>>,
    thumbnail_token: Arc<AtomicU64>,
    row_thumbnails: Rc<std::collections::HashMap<i64, Arc<core::thumbnail::Thumbnail>>>,
    ocr_text: Rc<str>,
    ocr_status: String,
    ocr_busy: bool,
    ocr_error: Option<String>,
    compose_open: bool,
    compose_target: Option<config::TargetSnapshot>,
    compose_skipped_images: usize,
    thumbnail_anchor: usize,
    compose_entries: Rc<Vec<ComposeEntry>>,
    compose_order: MergeOrder,
    compose_separator: Separator,
    compose_transform: Option<Transform>,
    strings: Strings,
}

impl RootApp {
    fn settings(&self) -> Settings {
        self.runtime.settings()
    }

    fn set_transient_status(&mut self, text: impl Into<String>) {
        self.expire_guidance();
        let text = text.into();
        clear_paste_error_for_status(self.strings, &mut self.action_error, &text);
        self.status = Some(text);
        self.status_until = Some(now_millis() + STATUS_TRANSIENT_DURATION.as_millis() as i64);
    }

    fn active_query(&self) -> bool {
        filters::has_active_query_or_filters(&self.query, &self.literal_filters)
    }

    fn search_key(&self) -> SearchRequestKey {
        SearchRequestKey {
            panel_generation: self.panel_generation,
            token: self.search_token.load(Ordering::Acquire),
            version: self.runtime.history_version.load(Ordering::Acquire),
            max_id: self.panel_max_id,
            query: self.query.clone(),
            literal_search: self.literal_search,
            filters: self.literal_filters.clone(),
        }
    }

    fn begin_search(&mut self) {
        platform::panel_keys::rows_ready(false);
        self.close_hover();
        if self.quicklook.is_some() {
            self.close_quicklook();
        }
        self.search_token.fetch_add(1, Ordering::AcqRel);
        self.search_failure = None;
        self.searching = true;
        self.thumbnail_anchor = 0;
        self.selected = None;
        self.rows = Rc::default();
        self.request_thumbnails();
        self.assign_numbers();
    }

    fn start_search(&mut self) {
        self.begin_search();
        if self.opening_capture.is_some() {
            return;
        }
        let Some(history) = self.runtime.history() else {
            self.fail_search(SearchFailure::Search);
            return;
        };
        let key = Box::new(self.search_key());
        let tokens = self.search_token.clone();
        let tx = self.tx.clone();
        let refresh = self.sources_dirty;
        let cached = if refresh || !self.active_query() {
            Vec::new()
        } else {
            self.sources.as_ref().clone()
        };
        let work = Box::new(move || {
            let current = || tokens.load(Ordering::Acquire) == key.token;
            if !current() {
                return;
            }
            let result = match search_snapshot(&history, &key, refresh, &cached, current) {
                Ok(Some(result)) => Ok(result),
                Ok(None) => return,
                Err(error) => Err(error),
            };
            if current() {
                tx.send(UiEvent::SearchRefreshed {
                    key,
                    result: result.map_err(|e| e.to_string()),
                });
            }
        });
        if !submit_latest(&mut self.searches, "clipmini-search", work) {
            self.fail_search(SearchFailure::Search);
        }
    }

    fn fail_search(&mut self, failure: SearchFailure) {
        self.searching = false;
        self.search_failure = Some(failure);
        self.sources_dirty = true;
    }

    fn accept_search(&mut self, key: &SearchRequestKey, migration: bool) -> bool {
        if !self.panel_open || key.token != self.search_token.load(Ordering::Acquire) {
            return false;
        }
        if *key != self.search_key() {
            self.sources_dirty = true;
            if migration {
                self.set_literal(true);
            } else {
                self.start_search();
            }
            return false;
        }
        true
    }

    fn finish_search(&mut self, snapshot: HistorySnapshot<SearchResult>) {
        platform::panel_keys::rows_ready(false);
        self.panel_max_id = Some(snapshot.bound);
        self.runtime.note_history_id(snapshot.bound);
        if let Some(sources) = snapshot.sources {
            self.sources = Rc::new(sources);
            self.sources_dirty = false;
        }
        self.searching = false;
        self.search_failure = None;
        self.rows = Rc::new(
            snapshot
                .rows
                .into_iter()
                .map(|result| row_from_result(result, self.strings))
                .collect(),
        );
        self.selected = (!self.rows.is_empty()).then_some(0);
        let visible: std::collections::HashSet<_> =
            self.rows.iter().map(|r| r.summary.id).collect();
        if self.row_thumbnails.keys().any(|id| !visible.contains(id)) {
            Rc::make_mut(&mut self.row_thumbnails).retain(|id, _| visible.contains(id));
        }
        self.request_thumbnails();
        self.assign_numbers();
    }

    fn reconcile_history(&mut self) {
        let Some(history) = self.runtime.history() else {
            return;
        };
        let version = self.runtime.history_version.load(Ordering::Acquire);
        let tx = self.tx.clone();
        let mut tracked: Vec<_> = self
            .rows
            .iter()
            .map(|r| r.summary.id)
            .chain(self.checked_ids.iter().copied())
            .chain(
                self.sequence
                    .iter()
                    .flat_map(|s| s.items.iter().map(|i| i.id)),
            )
            .chain(self.compose_entries.iter().map(|e| e.id))
            .chain(self.ocr_open.then_some(self.ocr_id))
            .chain(self.details_id)
            .chain(self.quicklook.iter().map(|q| q.id))
            .chain(self.hover_target.map(|h| h.0))
            .chain(self.hover.iter().map(|h| h.id))
            .collect();
        let expiration_known =
            self.next_expiration.is_some() || self.settings().retention.max_age_days == 0;
        if tracked.is_empty() && !self.settings_open && expiration_known {
            return;
        }
        let work = Box::new(move || {
            let result = (|| {
                if !tracked.is_empty() {
                    let current: std::collections::HashSet<_> =
                        history.existing_ids()?.into_iter().collect();
                    tracked.retain(|id| !current.contains(id));
                    tracked.sort_unstable();
                    tracked.dedup();
                }
                Ok::<_, clipmini::Error>(history_commit(&history, tracked))
            })();
            tx.send(UiEvent::HistoryWriteFinished {
                version,
                operation: HistoryWrite::Reconcile,
                result: result.map_err(|e| e.to_string()),
            });
        });
        if !submit_latest(&mut self.reconcile_worker, "clipmini-reconcile", work) {
            self.action_error = Some(self.strings.history_error().into());
        }
    }

    fn checked_changed(&mut self) {
        self.checked_generation += 1;
        self.checked_ids = self.checked.iter().map(|item| item.id).collect();
        self.batch_feedback = None;
    }

    fn assign_numbers(&mut self) {
        self.list_generation += 1;
        self.numbered_ids = self
            .rows
            .iter()
            .take(10)
            .map(|row| row.summary.id)
            .collect();
    }

    fn request_thumbnails(&mut self) {
        let Some(queue) = self.thumbnails.as_ref().cloned() else {
            return;
        };
        let token = self.thumbnail_token.fetch_add(1, Ordering::SeqCst) + 1;
        let settings = self.settings();
        if !self.panel_open || settings.hide_previews {
            queue.clear();
            if !self.row_thumbnails.is_empty() {
                self.row_thumbnails = Rc::default();
            }
            return;
        }
        if self.searching {
            queue.cancel();
            return;
        }
        let (keep, hits) = queue.request(
            self.rows.as_slice(),
            &self.row_thumbnails,
            self.thumbnail_anchor,
            settings.visible_rows,
            token,
        );
        if !hits.is_empty() || self.row_thumbnails.keys().any(|id| !keep.contains(id)) {
            let map = Rc::make_mut(&mut self.row_thumbnails);
            map.retain(|id, _| keep.contains(id));
            for (id, thumb) in hits {
                map.insert(id, thumb);
            }
        }
    }

    fn standalone_window_open(&self) -> bool {
        self.settings_open || self.onboarding_open || self.compose_open || self.ocr_open
    }

    fn open_panel(&mut self, context: &ApplicationContext<Self>, from_tray: bool) {
        if self.panel_open {
            return;
        }
        if !self.history_ready {
            self.set_transient_status(self.strings.storage_unavailable());
            return;
        }
        self.panel_target = if from_tray {
            platform::process::panel_target_from_tray(!self.standalone_window_open())
        } else {
            platform::process::panel_target()
        };
        self.opening_capture = self
            .runtime
            .capture_before_panel(self.panel_target.as_ref())
            .map(|sequence| (sequence, Instant::now() + Duration::from_millis(150)));
        self.panel_open = true;
        self.thumbnail_anchor = 0;
        self.panel_focus_seen = false;
        self.panel_generation = self.panel_generation.wrapping_add(1).max(1);
        self.panel_hwnd = Rc::new(Cell::new(0));
        platform::panel_keys::mark_panel_opened(self.panel_generation);
        self.searching = false;
        self.search_token.fetch_add(1, Ordering::SeqCst);
        self.query.clear();
        self.checked.clear();
        self.selected = None;
        self.status = None;
        self.status_until = None;
        self.filters_open = false;
        self.navigation_serial = 0;
        self.actions_serial = 0;
        platform::panel_keys::set_details(false);
        self.details = None;
        self.details_id = None;
        self.details_token.fetch_add(1, Ordering::SeqCst);
        self.close_hover();
        self.quicklook = None;
        self.quicklook_hwnd.set(0);
        self.panel_max_id = self.runtime.high_water_id();
        self.sources_dirty = true;
        self.start_search();
        context.show_window("panel");
    }

    fn close_quicklook(&mut self) {
        let hwnd = self.quicklook_hwnd.replace(0);
        if hwnd != 0 {
            platform::process::hide_window(hwnd);
        }
        self.quicklook = None;
        if let Some(task) = self.quicklook_copy_task.take() {
            self.cancel_text_paste(task);
        }
        self.quicklook_copied_until = None;
        self.quicklook_error = None;
        self.quicklook_token.fetch_add(1, Ordering::SeqCst);
    }

    fn dismiss_panel(&mut self) {
        self.close_panel(false);
        self.checked.clear();
        self.status_until = None;
        self.status = None;
    }

    fn close_panel(&mut self, restore_focus: bool) {
        if !self.panel_open {
            return;
        }
        let panel_hwnd = self.panel_hwnd.replace(0);
        platform::panel_keys::detach(self.panel_generation);
        // Close the non-activating hover preview first so it cannot interfere.
        self.close_hover();
        // Hand foreground back to the target BEFORE hiding our own active
        // window so Clipmini yields its foreground lock directly instead of
        // letting Windows activate an arbitrary Z-order window, then hide
        // synchronously before waiting on the target queue to avoid an
        // inactive Acrylic frame.
        let restored_target = if restore_focus {
            self.panel_target
                .take()
                .filter(platform::process::hand_off_foreground)
        } else {
            self.panel_target = None;
            None
        };
        self.close_quicklook();
        // Hide the HWND synchronously before Reactor tears down the WinUI tree
        // so the window never flashes a blank white frame during dismissal.
        if platform::process::visible(panel_hwnd) {
            platform::process::hide_window(panel_hwnd);
        }
        if let Some(target) = restored_target.as_ref() {
            platform::process::settle_restored_focus(target);
        }
        self.panel_open = false;
        self.sources = Rc::default();
        self.panel_max_id = None;
        self.opening_capture = None;
        self.literal_search = false;
        self.literal_filters = Filters::default();
        self.checked.clear();
        self.checked_changed();
        self.numbered_ids.clear();
        self.search_token.fetch_add(1, Ordering::SeqCst);
        self.searching = false;
        self.search_failure = None;
        self.rows = Rc::default();
        self.request_thumbnails();
        self.actions_serial = 0;
        platform::panel_keys::set_details(false);
        self.details = None;
        self.details_id = None;
        self.details_token.fetch_add(1, Ordering::SeqCst);
    }

    fn close_hover(&mut self) {
        let hover_hwnd = self.hover_hwnd.replace(0);
        if self.hover.is_none()
            && self.hover_target.is_none()
            && self.hover_due.is_none()
            && self.hover_leave_at.is_none()
            && hover_hwnd == 0
        {
            return;
        }
        self.hover = None;
        self.hover_target = None;
        self.hover_due = None;
        self.hover_leave_at = None;
        self.hover_epoch.set(self.hover_epoch.get().wrapping_add(1));
        if hover_hwnd != 0 {
            platform::process::hide_window(hover_hwnd);
        }
        self.hover_token.fetch_add(1, Ordering::SeqCst);
    }

    fn hover_enter(&mut self, index: usize, row_top: f64) {
        if self.settings().hide_previews {
            return;
        }
        if !self.panel_open || self.quicklook.is_some() {
            return;
        }
        let Some(row) = self.rows.get(index) else {
            return;
        };
        let id = row.summary.id;
        self.hover_leave_at = None;
        if let Some(hover) = self.hover.as_ref()
            && hover.id == id
            && hover.index == index
        {
            self.hover_target = None;
            self.hover_due = None;
            if hover.row_top != row_top {
                let position = self.hover_geometry(row_top, hover.width, hover.height);
                let side = self.hover_indicator_side(position, hover.width);
                if let Some(hover) = self.hover.as_mut() {
                    hover.row_top = row_top;
                    hover.position = position;
                    hover.indicator_side = side;
                }
            }
            return;
        }
        if let Some((target, target_index, top)) = self.hover_target.as_mut()
            && *target == id
            && *target_index == index
        {
            *top = row_top;
            return;
        }
        let delay = if self.hover.is_none() {
            HOVER_SHOW_DELAY_MS
        } else if row.kind == RowKind::Image {
            HOVER_SWITCH_DELAY_MS
        } else {
            self.show_hover(index, row_top);
            return;
        };
        self.hover_target = Some((id, index, row_top));
        self.hover_due = Some(now_millis() + delay);
    }

    fn hover_leave(&mut self, index: usize) {
        if let Some((_, target, _)) = self.hover_target {
            if target != index {
                return;
            }
            self.hover_target = None;
            self.hover_due = None;
        } else if self.hover.as_ref().is_none_or(|hover| hover.index != index) {
            return;
        }
        if self.hover.is_some() && self.hover_leave_at.is_none() {
            self.hover_leave_at = Some(now_millis() + HOVER_LEAVE_DELAY_MS);
        }
    }

    fn hover_moved_out(&mut self) {
        if let Some(index) = self
            .hover_target
            .map(|(_, index, _)| index)
            .or_else(|| self.hover.as_ref().map(|hover| hover.index))
        {
            self.hover_leave(index);
        }
    }

    fn poll_hover(&mut self) {
        if self.hover.is_none() && self.hover_target.is_none() {
            return;
        }
        if !self.panel_open || self.quicklook.is_some() {
            return;
        }
        if self.details.is_some() || platform::process::menu_active() {
            self.close_hover();
            return;
        }
        let panel = self.panel_hwnd.get();
        let Some((x, y)) = platform::process::cursor_point() else {
            return;
        };
        let Some([left, top, right, bottom]) = platform::process::window_rect(panel) else {
            return;
        };
        if x < left || x >= right || y < top || y >= bottom {
            self.hover_moved_out();
        }
    }

    fn hover_geometry(&self, row_top: f64, width: f64, height: f64) -> ScreenPoint {
        let panel = self.panel_hwnd.get();
        let (work, dpi) = platform::process::window_work_area(panel)
            .unwrap_or_else(|| platform::process::work_area(self.panel_target.as_ref()));
        let scale = dpi as f64 / 96.0;
        let panel_scale = self.settings().panel_scale as f64 / 100.0;
        let physical_width = (width * scale).round() as i32;
        let physical_height = (height * scale).round() as i32;
        let gap = (10.0 * scale).round() as i32;
        let margin = 8;
        let min_x = work[0] + margin;
        let max_x = (work[0] + work[2] - physical_width - margin).max(min_x);
        let min_y = work[1] + margin;
        let max_y = (work[1] + work[3] - physical_height - margin).max(min_y);
        if let Some([left, top, right, _]) = platform::process::window_rect(panel) {
            let x = if right + gap <= max_x {
                right + gap
            } else if left - gap - physical_width >= min_x {
                left - gap - physical_width
            } else {
                work[0] + (work[2] - physical_width) / 2
            };
            let y = hover_top(top, row_top, scale, panel_scale, min_y, max_y);
            ScreenPoint::new(x.clamp(min_x, max_x), y)
        } else {
            ScreenPoint::new(
                (work[0] + (work[2] - physical_width) / 2).clamp(min_x, max_x),
                (work[1] + (40.0 * scale).round() as i32).clamp(min_y, max_y),
            )
        }
    }

    fn hover_indicator_side(&self, position: ScreenPoint, width: f64) -> i8 {
        let panel = self.panel_hwnd.get();
        let Some([left, _, right, _]) = platform::process::window_rect(panel) else {
            return 0;
        };
        let dpi = platform::process::window_work_area(panel)
            .map(|(_, dpi)| dpi)
            .unwrap_or(96) as f64;
        let physical_width = (width * dpi / 96.0).round() as i32;
        if position.x >= right {
            -1
        } else if position.x + physical_width <= left {
            1
        } else {
            0
        }
    }

    fn show_hover(&mut self, index: usize, row_top: f64) {
        let Some(row) = self.rows.get(index).cloned() else {
            return;
        };
        let scale = self.settings().panel_scale as f64 / 100.0;
        let kind = row.kind;
        let is_image = kind == RowKind::Image;
        let summary = row.summary.summary;
        let extract = kind == RowKind::Rich && summary.is_empty();
        let excerpt = summary.chars().count() >= SUMMARY_MAX_CHARS;
        let (width, height) = if is_image {
            (
                HOVER_MIN_WIDTH * scale,
                (HOVER_PADDING * 2.0 + HOVER_HEADER_HEIGHT + HOVER_HEADER_GAP + 36.0) * scale,
            )
        } else {
            hover_text_metrics(&summary, excerpt, scale)
        };
        let position = self.hover_geometry(row_top, width, height);
        let indicator_side = self.hover_indicator_side(position, width);
        let id = row.summary.id;
        let token = self.hover_token.fetch_add(1, Ordering::SeqCst) + 1;
        self.hover = Some(HoverState {
            id,
            index,
            kind,
            summary,
            excerpt,
            image: None,
            image_size: None,
            image_display: None,
            loaded: !is_image && !extract,
            scale,
            width,
            height,
            position,
            indicator_side,
            row_top,
        });
        self.hover_target = None;
        self.hover_due = None;
        self.hover_leave_at = None;
        if extract {
            let history = self.runtime.history();
            let tx = self.tx.clone();
            let tokens = self.hover_token.clone();
            let task = Box::new(move || {
                let current = || tokens.load(Ordering::Acquire) == token;
                if !current() {
                    return;
                }
                let text = history
                    .and_then(|h| h.load(id).ok().flatten())
                    .filter(|_| current())
                    .and_then(|capture| match capture_text_result(&capture) {
                        RichTextExtract::Text(text) => {
                            Some(text.chars().take(SUMMARY_MAX_CHARS).collect())
                        }
                        _ => None,
                    });
                if current() {
                    tx.send(UiEvent::HoverReady {
                        id,
                        token,
                        payload: HoverPayload::Text(text),
                    });
                }
            });
            if !submit_latest(&mut self.hover_images, "clipmini-hover", task) {
                self.tx.send(UiEvent::HoverReady {
                    id,
                    token,
                    payload: HoverPayload::Text(None),
                });
            }
        } else if is_image {
            if let Some(thumb) = self.row_thumbnails.get(&id).cloned() {
                self.set_hover_image(thumb.encoded.clone(), (thumb.width, thumb.height));
            }
            let tx = self.tx.clone();
            let history = self.runtime.history();
            let tokens = Arc::clone(&self.hover_token);
            let task = Box::new(move || {
                let current = || tokens.load(Ordering::SeqCst) == token;
                if !current() {
                    return;
                }
                let image = history
                    .and_then(|history| {
                        history
                            .load_first_matching(id, &[clipmini::UTI_PNG])
                            .ok()
                            .flatten()
                    })
                    .filter(|_| current())
                    .and_then(|capture| {
                        capture
                            .representations
                            .into_iter()
                            .find(|rep| rep.uti == clipmini::UTI_PNG)
                            .and_then(|rep| platform::image::thumbnail_png(&rep.data, 1024))
                    });
                if current() {
                    let _ = tx.send(UiEvent::HoverReady {
                        id,
                        token,
                        payload: HoverPayload::Image(image),
                    });
                }
            });
            if !submit_latest(&mut self.hover_images, "clipmini-hover", task) {
                let _ = self.tx.send(UiEvent::HoverReady {
                    id,
                    token,
                    payload: HoverPayload::Image(None),
                });
            }
        }
    }

    fn set_hover_image(&mut self, encoded: EncodedImage, source: (u32, u32)) {
        let Some(hover) = self.hover.as_ref() else {
            return;
        };
        let panel = self.panel_hwnd.get();
        let (work, dpi) = platform::process::window_work_area(panel)
            .unwrap_or_else(|| platform::process::work_area(self.panel_target.as_ref()));
        let (width, height, display) = hover_image_metrics(
            source,
            hover.scale,
            work,
            dpi,
            platform::process::window_rect(panel),
        );
        let position = self.hover_geometry(hover.row_top, width, height);
        let indicator_side = self.hover_indicator_side(position, width);
        if let Some(hover) = self.hover.as_mut() {
            hover.image = Some(encoded);
            hover.image_size = Some(source);
            hover.image_display = Some(display);
            hover.width = width;
            hover.height = height;
            hover.position = position;
            hover.indicator_side = indicator_side;
        }
    }

    fn open_actions(&mut self, context: &ApplicationContext<Self>) {
        if self.checked.len() >= 2 {
            self.open_compose(context);
            return;
        }
        self.close_hover();
        self.actions_serial = self.actions_serial.wrapping_add(1);
    }

    fn apply_filter(&mut self, filter: &str) {
        if self.literal_search {
            let syntax = filters::literal_to_syntax("", &self.literal_filters);
            let changed = filters::apply_filter(&syntax, filter, &self.sources);
            self.literal_filters = Filters::parse_query_with_sources(&changed, &self.sources).1;
        } else {
            self.query = filters::apply_filter(&self.query, filter, &self.sources);
        }
        self.start_search();
    }

    fn set_literal(&mut self, enabled: bool) {
        if enabled == self.literal_search {
            return;
        }
        if enabled && self.sources_dirty && !self.query.is_empty() {
            self.opening_capture = None;
            self.begin_search();
            let Some(history) = self.runtime.history() else {
                self.fail_search(SearchFailure::LiteralMigration);
                return;
            };
            let key = Box::new(self.search_key());
            let tx = self.tx.clone();
            let work = Box::new(move || {
                let result = history
                    .summaries_snapshot(0, key.max_id)
                    .map(|mut snapshot| {
                        snapshot.sources = snapshot
                            .sources
                            .map(|s| process::normalize_source_candidates(&s));
                        snapshot
                    })
                    .map_err(|e| e.to_string());
                tx.send(UiEvent::LiteralMigrationReady { key, result });
            });
            if !submit_latest(&mut self.searches, "clipmini-search", work) {
                self.fail_search(SearchFailure::LiteralMigration);
            }
            return;
        }
        if enabled {
            (self.query, self.literal_filters) =
                filters::syntax_to_literal(&self.query, &self.sources);
        } else {
            self.query = filters::literal_to_syntax(&self.query, &self.literal_filters);
            self.literal_filters = Filters::default();
        }
        self.literal_search = enabled;
        self.start_search();
    }

    fn escape_panel(&mut self, _context: &ApplicationContext<Self>) {
        if self.quicklook.is_some() {
            self.close_quicklook();
            if self.panel_open {
                platform::process::activate_window(self.panel_hwnd.get());
                self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
            }
        } else if self.details.is_some() {
            self.clear_details();
        } else if self.active_query() || self.filters_open {
            self.literal_filters = Filters::default();
            self.search_token.fetch_add(1, Ordering::SeqCst);
            self.searching = false;
            self.query.clear();
            self.filters_open = false;
            self.selected = Some(0);
            self.close_hover();
            self.start_search();
            self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
        } else if !self.checked.is_empty() {
            self.checked.clear();
            self.checked_changed();
            self.panel_focus_serial += 1;
        } else {
            self.close_panel(true);
        }
    }

    fn handle_action_key(&mut self, key: &str, context: &ApplicationContext<Self>) {
        let parts: Vec<&str> = key.split(':').collect();
        match parts.as_slice() {
            ["undo_delete"] => self.undo_delete(),
            ["toggle_previews"] => self.toggle_previews(),
            ["a", index, "multi"] => {
                if let Ok(index) = index.parse::<usize>() {
                    self.toggle_checked(index);
                }
            }
            ["a", index, "transform", transform] => {
                if let (Ok(index), Ok(transform)) =
                    (index.parse::<usize>(), transform.parse::<usize>())
                {
                    self.open_transform(index, transform, context);
                }
            }
            ["a", index, "exclude"] => {
                if let Ok(index) = index.parse::<usize>() {
                    self.exclude_row(index);
                }
            }
            ["a", index, "details"] => {
                if let Ok(index) = index.parse::<usize>() {
                    self.request_details(index);
                }
            }
            ["c", index, action] => {
                let Ok(index) = index.parse::<usize>() else {
                    return;
                };
                match *action {
                    "paste" => self.paste(index, false, false, context),
                    "plain" => self.paste(index, true, false, context),
                    "copy" => self.copy(index, context),
                    "ocr" => {
                        if let Some(row) = self
                            .rows
                            .get(index)
                            .filter(|row| row.kind == RowKind::Image)
                        {
                            self.selected = Some(index);
                            self.start_ocr(row.summary.id, None, context);
                        }
                    }
                    "delete" => self.delete(index),
                    "actions" => {
                        self.selected = Some(index);
                        self.close_hover();
                        self.actions_serial = self.actions_serial.wrapping_add(1);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn open_transform(
        &mut self,
        index: usize,
        transform_index: usize,
        context: &ApplicationContext<Self>,
    ) {
        let Some(row) = self.rows.get(index).cloned() else {
            return;
        };
        if !row.can_extract_text() {
            self.set_transient_status(self.strings.no_transform_text());
            return;
        }
        let Some(transform) = Transform::ALL.get(transform_index).copied() else {
            return;
        };
        self.compose_entries = Rc::new(vec![ComposeEntry::from(&row)]);
        self.compose_skipped_images = 0;
        self.compose_order = MergeOrder::Selection;
        self.compose_separator = Separator::Newline;
        self.compose_transform = Some(transform);
        self.reset_compose_submission();
        self.compose_open = true;
        self.compose_target = self.panel_target.take();
        self.close_panel(false);
        context.show_window("compose");
    }

    fn exclude_row(&mut self, index: usize) {
        if !self.ready() {
            return;
        }
        let Some(row) = self.rows.get(index).cloned() else {
            return;
        };
        let Some(source) = row.summary.source_app.clone() else {
            return;
        };
        let mut settings = self.settings();
        if !settings
            .excluded_apps
            .iter()
            .any(|app| app.eq_ignore_ascii_case(&source))
        {
            settings.excluded_apps.push(source.clone());
            self.save_settings(settings);
        } else {
            self.offer_excluded_cleanup(&source);
        }
        self.set_transient_status(self.strings.excluded_app(&row.source_label));
    }

    fn request_details(&mut self, index: usize) {
        let Some(row) = self.rows.get(index).cloned() else {
            return;
        };
        let Some(history) = self.runtime.history() else {
            self.set_transient_status(self.strings.storage_unavailable());
            return;
        };
        self.details_id = Some(row.summary.id);
        let token = self.details_token.fetch_add(1, Ordering::SeqCst) + 1;
        self.close_hover();
        let tx = self.tx.clone();
        let strings = self.strings;
        let source = row.source_label.clone();
        let time = platform::time::format_datetime(row.summary.created_at);
        let mode = strings.mode_label(row.summary.mode, row.summary.kind);
        let id = row.summary.id;
        if std::thread::Builder::new()
            .name("clipmini-details".into())
            .spawn(move || {
                let text = history
                    .load(id)
                    .ok()
                    .flatten()
                    .map(|capture| details_text(&capture, &source, &time, &mode, strings));
                let _ = tx.send(UiEvent::DetailsReady { id, token, text });
            })
            .is_err()
        {
            self.details_id = None;
            self.set_transient_status(self.strings.history_error());
        }
    }

    fn start_ocr(
        &mut self,
        id: i64,
        selection: Option<[u32; 4]>,
        context: &ApplicationContext<Self>,
    ) {
        if self.ocr_open {
            self.close_ocr(false);
        }
        if let Some(task) = self.ocr_copy_task.take() {
            self.cancel_text_paste(task);
        }
        let generation = self.ocr_generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.ocr_open = true;
        self.ocr_id = id;
        self.ocr_target = self.panel_target.clone();
        self.ocr_text = Rc::from("");
        self.ocr_status = self
            .strings
            .t("正在识别图片文字…", "Recognizing text…")
            .to_owned();
        self.ocr_busy = true;
        self.ocr_error = None;
        self.ocr_position = self.ocr_geometry();
        self.close_hover();
        context.show_window("ocr");
        let runtime = Arc::clone(&self.runtime);
        let generations = Arc::clone(&self.ocr_generation);
        let fail_generations = Arc::clone(&self.ocr_generation);
        let strings = self.strings;
        let is_current = Arc::new(move || generations.load(Ordering::SeqCst) == generation);
        let spawned = std::thread::Builder::new()
            .name("clipmini-ocr-load".into())
            .spawn(move || {
                let fail = |message: &str| {
                    if fail_generations.load(Ordering::SeqCst) == generation {
                        let _ = runtime.ui.send(UiEvent::OcrReady {
                            id,
                            generation,
                            outcome: config::OcrOutcome::Failed(message.to_owned()),
                        });
                    }
                };
                let Some(history) = runtime.history() else {
                    fail(strings.storage_unavailable());
                    return;
                };
                let Ok(Some(capture)) = history.load_first_matching(id, &[clipmini::UTI_PNG]) else {
                    fail(strings.t(
                        "无法读取图片，原图已保留",
                        "Couldn't read image; original kept",
                    ));
                    return;
                };
                let Some(png) = capture
                    .representations
                    .into_iter()
                    .find(|rep| rep.uti == clipmini::UTI_PNG)
                    .map(|rep| rep.data)
                else {
                    fail(strings.t(
                        "这条记录没有可识别的图片",
                        "This entry has no image to recognize.",
                    ));
                    return;
                };
                let selection = match selection {
                    Some(rect) => {
                        let Some(mapped) = platform::image::preview_rect(&png, rect) else {
                            fail(strings.t("无法读取图片选区", "Could not read image selection"));
                            return;
                        };
                        Some(mapped)
                    }
                    None => None,
                };
                platform::ocr::spawn(
                    runtime,
                    platform::ocr::OcrJob {
                        id,
                        generation,
                        png,
                        selection,
                    },
                    is_current,
                );
            });
        if spawned.is_err() {
            self.ocr_busy = false;
            self.ocr_status.clear();
            self.ocr_error = Some(
                strings
                    .t(
                        "无法启动文字识别，请重试。",
                        "Could not start text recognition. Try again.",
                    )
                    .to_owned(),
            );
        }
    }

    fn ocr_geometry(&self) -> ScreenPoint {
        let panel = self.panel_hwnd.get();
        let (work, dpi) = platform::process::window_work_area(panel)
            .unwrap_or_else(|| platform::process::work_area(self.panel_target.as_ref()));
        let scale = dpi as f64 / 96.0;
        let width = (OCR_WIDTH * scale).round() as i32;
        let height = (OCR_HEIGHT * scale).round() as i32;
        let gap = (12.0 * scale).round() as i32;
        let margin = 8;
        let min_x = work[0] + margin;
        let max_x = (work[0] + work[2] - width - margin).max(min_x);
        let min_y = work[1] + margin;
        let max_y = (work[1] + work[3] - height - margin).max(min_y);
        let mut occupied: Vec<[i32; 4]> = Vec::new();
        if self.panel_open
            && let Some(rect) = platform::process::window_rect(panel)
        {
            occupied.push(rect);
        }
        let quicklook = self.quicklook_hwnd.get();
        if self.quicklook.is_some()
            && let Some(rect) = platform::process::window_rect(quicklook)
        {
            occupied.push(rect);
        }
        let overlaps = |x: i32, y: i32| {
            occupied.iter().any(|rect| {
                x < rect[2] && x + width > rect[0] && y < rect[3] && y + height > rect[1]
            })
        };
        let mut candidates: Vec<(i32, i32)> = Vec::new();
        if let Some(panel_rect) = occupied.first().copied() {
            let y = panel_rect[1].clamp(min_y, max_y);
            candidates.push((panel_rect[2] + gap, y));
            candidates.push((panel_rect[0] - gap - width, y));
            if let Some(preview_rect) = occupied.get(1).copied() {
                let py = preview_rect[1].clamp(min_y, max_y);
                candidates.push((preview_rect[2] + gap, py));
                candidates.push((preview_rect[0] - gap - width, py));
            }
        }
        for (x, y) in candidates {
            if x >= min_x && x <= max_x && y >= min_y && y <= max_y && !overlaps(x, y) {
                return ScreenPoint::new(x, y);
            }
        }
        platform::process::centered_top_position(OCR_WIDTH, OCR_HEIGHT, work, dpi)
    }

    fn toggle_panel(&mut self, context: &ApplicationContext<Self>, from_tray: bool) {
        if self.sequence.is_some() {
            if self.panel_open {
                self.close_panel(true);
            }
            // Reactor commits the tooltip after update returns. Enter the modal
            // loop on the next wake so Explorer has received the new tooltip.
            if self.toast_expected_sequence.is_some() {
                self.sequence_menu_pending = true;
                platform::ticker::wake();
            } else {
                self.show_sequence_menu();
            }
            return;
        }
        if self.panel_open {
            self.close_panel(true);
        } else {
            self.open_panel(context, from_tray);
        }
    }

    fn ready(&self) -> bool {
        self.startup_gate == StartupGate::Ready && self.history_ready
    }

    fn enter_recovery(&mut self, reason: RecoveryReason, context: &ApplicationContext<Self>) {
        self.startup_gate = StartupGate::Recovery(reason);
        self.runtime.capture_enabled.store(false, Ordering::Release);
        if let Some(history) = self.runtime.history() {
            history.set_max_age_days(0);
        }
        if self.recovery_draft.is_none() {
            self.recovery_draft = Some(self.settings());
        }
        self.settings_revision += 1;
        if reason == RecoveryReason::IncompleteStorage {
            self.storage_error_kind = Some(HistoryOpenErrorKind::IncompleteStorage);
            self.storage_error = Some(
                self.strings
                    .storage_error_kind(HistoryOpenErrorKind::IncompleteStorage)
                    .into(),
            );
        }
        if let Some(dir) = storage::data_dir()
            && let Err(e) = storage::mark_recovery_pending(&dir)
        {
            self.action_error = Some(e.to_string());
        }
        self.show_settings(context);
    }

    fn exit_startup_gate_to_ready(&mut self, context: &ApplicationContext<Self>) {
        let mut settings = self.settings();
        if let Some(history) = self.runtime.history() {
            history.set_max_age_days(settings.retention.max_age_days);
        }
        self.runtime.reset_baseline();
        self.runtime
            .paused
            .store(settings.paused, Ordering::Release);
        self.runtime
            .capture_enabled
            .store(settings.capture_enabled, Ordering::Release);
        self.startup_gate = StartupGate::Ready;
        self.settings_error = None;
        self.recovery_draft = None;
        self.settings_revision += 1;
        for action in Shortcut::ALL {
            let _ = self.hotkeys.register(action, settings.shortcut(action));
        }
        if !settings.has_seen_onboarding {
            if settings.capture_enabled {
                settings.has_seen_onboarding = true;
                self.runtime.update_preferences(settings);
                self.persist_settings();
            } else {
                self.onboarding_open = true;
                context.show_window("onboarding");
            }
        }
        self.runtime.start_capture();
        self.check_for_updates(false);
    }

    fn reload_settings(&mut self) {
        if !matches!(self.startup_gate, StartupGate::Recovery(_))
            || self.retention_pending.is_some()
            || self.draft_estimating
        {
            return;
        }
        let (settings, gate, error) =
            read_startup(self.startup_gate == StartupGate::Recovery(RecoveryReason::ReadOnly));
        self.settings_error = error;
        if self.settings_error.is_none() {
            self.recovery_draft = Some(settings);
        }
        if let StartupGate::Recovery(reason) = gate {
            self.startup_gate = StartupGate::Recovery(reason);
        }
        self.settings_revision += 1;
        if let Some(history) = self.runtime.history()
            && let Some(draft) = self.recovery_draft.as_ref()
        {
            let policy = draft.retention.retention();
            let tx = self.tx.clone();
            let version = self.settings_revision;
            self.draft_estimating = true;
            if std::thread::Builder::new()
                .name("clipmini-reload".into())
                .spawn(move || {
                    tx.send(UiEvent::DraftEstimated {
                        version,
                        estimate: history.prune_estimate(&policy).map_err(|e| e.to_string()),
                    });
                })
                .is_err()
            {
                self.draft_estimating = false;
                self.action_error = Some(self.strings.history_error().into());
            }
        }
    }

    fn open_history(&mut self) {
        if self.startup_gate == StartupGate::Recovery(RecoveryReason::ReadOnly) {
            return;
        }
        let runtime = self.runtime.clone();
        let strings = self.strings;
        let worker = std::thread::Builder::new()
            .name("clipmini-storage".into())
            .spawn(move || {
                let event = match storage::load_or_create_history() {
                    Ok(history) => {
                        history.set_max_age_days(0);
                        runtime.install_history(history);
                        UiEvent::StorageReady
                    }
                    Err(error) => UiEvent::StorageError {
                        kind: error.kind(),
                        message: strings.storage_error(error),
                    },
                };
                runtime.ui.send(event);
            });
        if worker.is_err() {
            self.storage_error = Some(strings.storage_error(storage::HistoryOpenError::Worker));
        }
    }

    fn retry_history(&mut self) {
        if self.storage_error.take().is_some() {
            self.storage_error_kind = None;
            self.open_history();
        }
    }

    fn rebuild_history(&mut self) {
        if self.history_ready
            || self.storage_error_kind != Some(HistoryOpenErrorKind::IncompleteStorage)
            || self.startup_gate != StartupGate::Recovery(RecoveryReason::IncompleteStorage)
        {
            return;
        }
        let Some(dir) = storage::data_dir() else {
            return;
        };
        match storage::rebuild_incomplete(&dir) {
            Ok(()) => self.retry_history(),
            Err(e) => self.storage_error = Some(e.to_string()),
        }
    }

    fn show_settings(&mut self, context: &ApplicationContext<Self>) {
        self.settings_open = true;
        if self.history_ready {
            self.reconcile_history();
        }
        if self.install_probe.is_none() {
            self.probe_installation();
        }
        context.show_window("settings");
    }

    fn probe_installation(&mut self) {
        if self.probe_busy {
            return;
        }
        let tx = self.tx.clone();
        self.probe_busy = update::spawn_probe(move |probe| {
            tx.send(UiEvent::InstallProbeReady(probe));
        })
        .is_ok();
        if !self.probe_busy {
            self.install_probe = Some(update::InstallProbe {
                mode: update::UpdateMode::Manual {
                    reason: "Probe unavailable".into(),
                },
                legacy_uninstaller: false,
            });
        }
    }

    fn update_state(&self) -> UpdateUiState {
        UpdateUiState::derive(
            self.update_outcome.as_ref(),
            self.install_probe.as_ref(),
            self.update_busy && self.update_release.is_none(),
            self.update_release
                .as_ref()
                .is_some_and(update::ReleaseInfo::failed_install),
        )
    }

    fn check_for_updates(&mut self, manual: bool) {
        if self.update_busy || !self.ready() {
            return;
        }
        let settings = self.settings();
        let now = now_millis();
        if !manual && update_deadline(&settings, now).is_none_or(|deadline| deadline > now) {
            return;
        }
        self.update_manual_check = manual;
        self.update_status = self.strings.checking_updates().to_string();
        if manual {
            self.update_error = None;
        }
        self.update_release = None;
        self.update_outcome = None;
        self.update_busy = true;
        if manual || self.install_probe.is_none() {
            self.probe_installation();
        }
        update::spawn_check(self.runtime.clone());
    }

    fn recording_block(&self) -> Option<&'static str> {
        if self.startup_gate != StartupGate::Ready {
            return Some(self.strings.recovery_protected());
        }
        if self.runtime.session_listener_failed.load(Ordering::Acquire) {
            return Some(self.strings.session_listener_failed());
        }
        if !self.history_ready {
            return Some(self.strings.storage_unavailable());
        }
        if !self.runtime.capture_enabled.load(Ordering::Acquire) {
            return Some(self.strings.recording_disabled());
        }
        None
    }

    fn pause_resume(&mut self) {
        if let Some(reason) = self.recording_block() {
            self.shortcut_feedback(reason);
            return;
        }
        let paused = !self.settings().paused;
        self.set_pause(paused, None);
        self.shortcut_feedback(if paused {
            self.strings.paused()
        } else {
            self.strings.resumed()
        });
    }

    fn set_pause(&mut self, paused: bool, until: Option<i64>) {
        let mut settings = self.settings();
        settings.paused = paused;
        settings.pause_until_ms = until;
        self.runtime.update_preferences(settings);
        self.runtime.set_paused(paused);
        self.persist_settings();
    }

    fn skip_next(&mut self) {
        if let Some(reason) = self.recording_block() {
            self.shortcut_feedback(reason);
            return;
        }
        if self.settings().paused {
            self.shortcut_feedback(self.strings.skip_while_paused());
            return;
        }
        let armed = self.runtime.toggle_skip_once();
        self.shortcut_feedback(if armed {
            self.strings.skip_armed()
        } else {
            self.strings.skip_canceled()
        });
    }

    fn pause_minutes(&mut self, minutes: u64) {
        if let Some(reason) = self.recording_block() {
            self.shortcut_feedback(reason);
            return;
        }
        let until = now_millis() + Duration::from_secs(minutes * 60).as_millis() as i64;
        self.set_pause(true, Some(until));
        let local = platform::time::local_system_time(until);
        self.shortcut_feedback(
            self.strings
                .paused_until(&format!("{:02}:{:02}", local.wHour, local.wMinute)),
        );
    }

    fn persist_settings(&mut self) {
        if !self.ready() {
            return;
        }
        self.settings_commit_version += 1;
        let version = self.settings_commit_version;
        // The same FIFO owns the confirmed policy commit. Sample the latest fields on
        // the writer, including changes made while a confirmation was open.
        if !self.runtime.enqueue_history_write(move |runtime| {
            let success = runtime::save_settings_file(&runtime.settings()).is_ok();
            runtime.ui.send(UiEvent::SettingsSaved { version, success });
        }) {
            self.settings_unsaved = true;
        }
    }

    fn has_capture_error(&self) -> bool {
        self.action_error.as_deref().is_some_and(|error| {
            error == self.strings.capture_save_failed()
                || error == self.strings.storage_unavailable()
        })
    }

    fn pending_error(&self) -> Option<String> {
        if self.runtime.session_listener_failed.load(Ordering::Acquire) {
            return Some(self.strings.session_listener_failed().into());
        }
        if self.settings_unsaved {
            return Some(
                self.strings
                    .t(
                        "设置仅本次生效，重启后可能失效。请重试保存。",
                        "Settings apply only to this session. Retry saving before you quit.",
                    )
                    .to_owned(),
            );
        }
        if self.cleanup_failed {
            return Some(
                self.strings
                    .t(
                        "历史清理失败，请重试",
                        "History cleanup failed. Retry cleanup.",
                    )
                    .to_owned(),
            );
        }
        self.action_error
            .clone()
            .or_else(|| self.update_error.clone())
    }

    fn retry_settings(&mut self) {
        if !self.settings_unsaved && !self.cleanup_failed {
            if self.action_error.take().is_none() {
                self.update_error = None;
            }
            return;
        }
        if self.settings_unsaved {
            self.persist_settings();
        }
        if self.cleanup_failed {
            self.prune_history();
        }
    }

    fn prune_history(&mut self) {
        if !self.ready() || self.prune_busy {
            return;
        }
        let Some(history) = self.runtime.history() else {
            return;
        };
        self.next_expiration = None;
        self.prune_busy = self.runtime.enqueue_history_write(move |runtime| {
            let (policy, epoch) = runtime.retention_policy();
            let result = history.prune_with_policy(
                &policy,
                || {
                    !runtime.stopped.load(Ordering::Acquire)
                        && runtime.retention_policy().1 == epoch
                },
                |ids| runtime.cancel_tasks_for_ids(ids),
            );
            finish_prune(runtime, &history, HistoryWrite::Prune, result);
        });
        if !self.prune_busy {
            self.cleanup_failed = true;
        }
    }

    fn estimate_retention(&mut self, settings: Settings) {
        if self.retention_pending.is_some() || self.draft_estimating {
            return;
        }
        let Some(history) = self.runtime.history() else {
            self.settings_revision += 1;
            return;
        };
        let policy = settings.retention.retention();
        self.retention_pending = Some(settings);
        let tx = self.tx.clone();
        if std::thread::Builder::new()
            .name("clipmini-estimate".into())
            .spawn(move || {
                tx.send(UiEvent::RetentionEstimated(
                    history.prune_estimate(&policy).map_err(|e| e.to_string()),
                ));
            })
            .is_err()
        {
            self.tx.send(UiEvent::RetentionEstimated(Err(self
                .strings
                .history_error()
                .into())));
        }
    }

    fn retention_estimated(
        &mut self,
        estimate: Result<PruneEstimate, String>,
        context: &ApplicationContext<Self>,
    ) {
        let Some(settings) = self.retention_pending.take() else {
            return;
        };
        self.settings_revision += 1;
        if self.startup_gate == StartupGate::PendingPreflight {
            if estimate.is_ok_and(|plan| plan.total() == 0) {
                self.exit_startup_gate_to_ready(context);
            } else {
                self.enter_recovery(RecoveryReason::Retention, context);
            }
            self.reconcile_history();
            return;
        }
        let plan = match estimate {
            Ok(plan) => plan,
            Err(error) => {
                self.action_error = Some(error);
                return;
            }
        };
        if plan.total() > 0
            && !process::confirm_dialog(
                self.strings.t("调整历史保留规则", "Change retention"),
                &self.strings.retention_confirmation(&plan),
            )
        {
            return;
        }
        let Some(history) = self.runtime.history() else {
            return;
        };
        let recovery = !self.ready();
        self.retention_pending = Some(settings.clone());
        if !self.runtime.enqueue_history_write(move |runtime| {
            let result = commit_retention(
                runtime,
                &history,
                settings,
                recovery,
                &plan.ids,
                runtime::save_settings_file,
            );
            if let Ok(PruneOutcome::NeedsConfirmation(next)) = result {
                runtime.ui.send(UiEvent::RetentionEstimated(Ok(next)));
            } else {
                finish_prune(runtime, &history, HistoryWrite::Retention, result);
            }
        }) {
            self.retention_pending = None;
            self.action_error = Some(self.strings.history_error().into());
        }
    }

    fn offer_excluded_cleanup(&mut self, source: &str) {
        self.begin_cleanup(CleanupScope::Source(source.into()));
    }

    fn toggle_previews(&mut self) {
        if !self.ready() {
            return;
        }
        let mut settings = self.settings();
        settings.hide_previews = !settings.hide_previews;
        self.save_settings(settings);
    }

    fn skip_armed(&self) -> bool {
        self.runtime.skip_once_atomic.load(Ordering::Acquire)
    }

    fn settings_editable(&self) -> bool {
        self.startup_gate.editable(
            self.history_ready,
            self.recovery_draft.is_some(),
            self.retention_pending.is_some() || self.draft_estimating,
        )
    }

    fn save_settings(&mut self, mut settings: Settings) {
        if !self.ready() {
            if self.settings_editable() {
                self.recovery_draft = Some(settings);
            }
            return;
        }
        let previous = self.settings();
        if settings.retention != previous.retention {
            if self.retention_pending.is_none() {
                self.estimate_retention(settings.clone());
            }
            settings.retention.clone_from(&previous.retention);
            if settings == previous {
                return;
            }
        }
        if settings.capture_enabled && !previous.capture_enabled {
            settings.paused = false;
            settings.pause_until_ms = None;
        }
        let inactive = self.hotkeys.inactive(&settings.shortcuts);
        let mut recovered_inactive = false;
        let changed: Vec<Shortcut> = Shortcut::ALL
            .into_iter()
            .filter(|&action| settings.shortcut(action) != previous.shortcut(action))
            .collect();
        if let Some(bad) = changed.iter().find_map(|&action| {
            let next_key = settings.shortcut(action)?;
            config::reserved_paste_shortcut(&next_key).then_some(next_key)
        }) {
            self.action_error = Some(self.strings.hotkey_unavailable(&display_hotkey(bad)));
            return;
        }
        // Unregister every changed old shortcut BEFORE registering the new set
        // so swapping two shortcuts in one update succeeds.
        for &action in &changed {
            let _ = self.hotkeys.register(action, None);
        }
        let mut failed_key = None;
        for &action in &changed {
            let next_key = settings.shortcut(action);
            if self.hotkeys.register(action, next_key).is_err() {
                failed_key = Some(next_key);
                break;
            }
        }
        if let Some(next_key) = failed_key {
            for &action in &changed {
                let _ = self.hotkeys.register(action, None);
            }
            for rollback in Shortcut::ALL {
                let _ = self.hotkeys.register(rollback, previous.shortcut(rollback));
            }
            self.action_error = Some(
                self.strings
                    .hotkey_unavailable(&next_key.map(display_hotkey).unwrap_or_default()),
            );
            return;
        }
        for action in Shortcut::ALL {
            if !changed.contains(&action) && inactive[action as usize] {
                // Re-recording a previously unavailable shortcut retries it. A
                // continuing conflict must not block unrelated settings edits.
                if self.hotkeys.register(action, settings.shortcut(action)).is_ok() {
                    recovered_inactive = true;
                }
            }
        }
        if (settings.shortcuts != previous.shortcuts || recovered_inactive)
            && self
                .action_error
                .as_deref()
                .is_some_and(|error| is_hotkey_unavailable_message(self.strings, error))
        {
            self.action_error = None;
        }
        self.runtime.update_preferences(settings.clone());
        if settings.capture_enabled != previous.capture_enabled {
            self.runtime.set_capture_enabled(settings.capture_enabled);
        }
        if settings.paused != previous.paused {
            self.runtime.set_paused(settings.paused);
        }
        if settings.excluded_file_types != previous.excluded_file_types
            || settings.max_entry_mib != previous.max_entry_mib
            || settings.table_mode != previous.table_mode
        {
            self.runtime.reset_baseline();
        }
        if settings.hide_previews != previous.hide_previews {
            self.close_hover();
            if settings.hide_previews {
                self.close_quicklook();
            }
            self.request_thumbnails();
        }
        if settings.font_family != previous.font_family || settings.theme != previous.theme {
            self.visual_epoch = self.visual_epoch.wrapping_add(1);
        }
        self.persist_settings();
        for source in settings.excluded_apps.iter().filter(|source| {
            !previous
                .excluded_apps
                .iter()
                .any(|item| item.eq_ignore_ascii_case(source))
        }) {
            self.offer_excluded_cleanup(source);
        }
        ui::font::set_family(settings.font_family.clone());
        ui::theme::set(settings.theme);
    }

    fn paste(
        &mut self,
        index: usize,
        text_only: bool,
        copy_only: bool,
        _context: &ApplicationContext<Self>,
    ) {
        let Some(row) = self.rows.get(index).cloned() else {
            return;
        };
        if self.searching || !platform::panel_keys::can_use_rows() {
            return;
        }
        if text_only && !row.can_extract_text() {
            let target = self.panel_target.clone();
            self.begin_feedback(target.as_ref());
            self.feedback(self.strings.paste_no_text().into(), None, true);
            return;
        }
        self.replay_entry(row.summary.id, text_only, copy_only);
    }

    fn clear_paste_error(&mut self) {
        take_paste_error(self.strings, &mut self.action_error);
    }

    fn interactive_own(&self) -> bool {
        process::foreground_is_interactive_own(&[
            toast::hwnd().unwrap_or_default(),
            self.hover_hwnd.get(),
        ])
    }

    fn expire_guidance(&mut self) {
        if self.toast_expected_sequence.take().is_some() {
            self.runtime.watch_manual_paste(None);
            toast::hide();
            self.status = None;
            self.status_until = None;
        }
    }

    fn begin_feedback(&mut self, target: Option<&config::TargetSnapshot>) {
        self.feedback_seq += 1;
        self.expire_guidance();
        toast::hide();
        self.clear_paste_error();
        self.feedback_monitor = match target {
            Some(target) => process::work_area(Some(target)),
            None => process::cursor_point()
                .and_then(|(x, y)| process::monitor_work_at(x, y))
                .unwrap_or_else(|| process::work_area(None)),
        };
    }

    fn shortcut_feedback(&mut self, message: impl Into<String>) {
        let target = process::foreground_target();
        self.begin_feedback(target.as_ref());
        self.feedback(message.into(), None, self.panel_open);
    }

    fn feedback(&mut self, text: String, expected: Option<u32>, inline: bool) {
        let duration = if expected.is_some() || is_paste_message(self.strings, &text) {
            config::PASTE_ERROR_DURATION
        } else {
            STATUS_TRANSIENT_DURATION
        };
        self.feedback_for(text, expected, inline, duration);
    }

    fn feedback_for(
        &mut self,
        text: String,
        expected: Option<u32>,
        inline: bool,
        duration: Duration,
    ) {
        if expected.is_some() && expected != platform::clipboard::sequence() {
            return;
        }
        self.set_transient_status(text.clone());
        self.toast_expected_sequence = expected;
        self.runtime.watch_manual_paste(expected);
        self.status_until = Some(now_millis() + duration.as_millis() as i64);
        if !inline {
            let (monitor_work_area, dpi) = self.feedback_monitor;
            let _ = toast::show(toast::ToastSpec {
                text,
                monitor_work_area,
                dpi,
                dark: toast_dark_theme(self.settings().theme),
                high_contrast: toast::high_contrast(),
                duration_ms: duration.as_millis() as u32,
                expected_sequence: expected,
            });
        }
    }

    fn copy_feedback(
        &mut self,
        outcome: PasteOutcome,
        explicit: bool,
        written: Option<u32>,
        inline: bool,
    ) {
        if explicit {
            self.feedback(self.strings.copied().into(), None, inline);
        } else if let Some(sequence) = written {
            let message = if outcome == PasteOutcome::CopiedElevation {
                self.strings.paste_requires_elevation()
            } else {
                self.strings.paste_copied()
            };
            self.feedback(message.into(), Some(sequence), inline);
        }
    }

    fn sync_failure(&mut self, outcome: PasteOutcome) {
        if let Some(message) = paste_failure_message(self.strings, outcome) {
            self.action_error = Some(message.into());
            self.feedback(
                message.into(),
                None,
                self.panel_open || self.ocr_open || self.compose_open,
            );
        }
    }

    fn submit_paste(
        &mut self,
        task: PasteTask,
        explicit_copy: bool,
        work: impl FnOnce(&Runtime, PasteTask) -> platform::paste::ReplayReport + Send + 'static,
    ) -> Option<u64> {
        let feedback_seq = self.feedback_seq;
        let runtime = self.runtime.clone();
        let serial = task.serial;
        let worker = std::thread::Builder::new()
            .name("clipmini-paste".into())
            .spawn(move || {
                let report = work(&runtime, task);
                runtime.ui.send(UiEvent::PasteOutcome {
                    feedback_seq,
                    task: serial,
                    outcome: report.outcome,
                    written_sequence: report.written_sequence,
                    explicit_copy,
                });
            });
        if worker.is_err() {
            self.runtime.unregister_task(serial);
            self.sync_failure(PasteOutcome::Failed);
            None
        } else {
            Some(serial)
        }
    }

    fn replay_entry(&mut self, id: i64, text_only: bool, copy_only: bool) {
        let target = self.panel_target.clone();
        self.begin_feedback(target.as_ref());
        let Some(task) = PasteTask::for_sources(&self.runtime, &[id]) else {
            self.sync_failure(PasteOutcome::Failed);
            return;
        };
        let target = target.filter(|_| !copy_only);
        if !self.interactive_own()
            && target
                .as_ref()
                .is_some_and(|target| !process::is_foreground(target))
        {
            self.runtime.unregister_task(task.serial);
            self.sync_failure(PasteOutcome::CancelTargetChanged);
            return;
        }
        self.close_panel(true);
        self.submit_paste(task, copy_only, move |runtime, task| {
            platform::paste::run_report(
                runtime,
                id,
                text_only,
                copy_only || target.is_none(),
                target.as_ref(),
                task,
            )
        });
    }

    fn copy(&mut self, index: usize, context: &ApplicationContext<Self>) {
        self.paste(index, false, true, context);
    }

    fn quicklook_geometry(&self, image: bool) -> ((f64, f64), ScreenPoint) {
        let panel = self.panel_hwnd.get();
        let (work, dpi) = platform::process::window_work_area(panel)
            .unwrap_or_else(|| platform::process::work_area(self.panel_target.as_ref()));
        let scale = dpi as f64 / 96.0;
        let size = quicklook_size(work, dpi, image);
        let width = (size.0 * scale).round() as i32;
        let height = (size.1 * scale).round() as i32;
        if image {
            return (
                size,
                ScreenPoint::new(
                    work[0] + (work[2] - width) / 2,
                    work[1] + (work[3] - height) / 2,
                ),
            );
        }
        let gap = (12.0 * scale).round() as i32;
        let margin = 8;
        let min_x = work[0] + margin;
        let max_x = (work[0] + work[2] - width - margin).max(min_x);
        let min_y = work[1] + margin;
        let max_y = (work[1] + work[3] - height - margin).max(min_y);
        let (x, y) = if let Some([left, top, right, _]) = platform::process::window_rect(panel) {
            let x = if right + gap <= max_x {
                right + gap
            } else if left - gap - width >= min_x {
                left - gap - width
            } else {
                (work[0] + (work[2] - width) / 2).clamp(min_x, max_x)
            };
            (x, top.clamp(min_y, max_y))
        } else {
            (
                (work[0] + (work[2] - width) / 2).clamp(min_x, max_x),
                (work[1] + (work[3] - height) / 2).clamp(min_y, max_y),
            )
        };
        (size, ScreenPoint::new(x, y))
    }

    fn toggle_quicklook(&mut self, index: usize, context: &ApplicationContext<Self>) {
        if self.quicklook.is_some() {
            self.close_quicklook();
        } else {
            self.close_hover();
            self.open_quicklook(index, context, true);
        }
    }

    fn open_quicklook(
        &mut self,
        index: usize,
        context: &ApplicationContext<Self>,
        show_window: bool,
    ) {
        let Some(row) = self.rows.get(index).cloned() else {
            return;
        };
        self.close_hover();
        if let Some(task) = self.quicklook_copy_task.take() {
            self.cancel_text_paste(task);
        }
        self.quicklook_copied_until = None;
        self.quicklook_error = None;
        let token = self.quicklook_token.fetch_add(1, Ordering::SeqCst) + 1;
        let preview = Rc::new(ui::quicklook::Preview::Text(row.summary.summary.clone()));
        let (size, position) = self.quicklook_geometry(row.kind == RowKind::Image);
        let initial_title = if row.kind == RowKind::Image {
            self.strings.hover_image_note().to_string()
        } else {
            row.summary
                .summary
                .lines()
                .next()
                .unwrap_or("Clipmini")
                .to_string()
        };
        self.quicklook = Some(QuickLookState {
            doc: None,
            grid: None,
            loaded: false,
            id: row.summary.id,
            preview,
            title: initial_title,
            size,
            position,
        });
        if show_window {
            context.show_window("quicklook");
        }
        let Some(history) = self.runtime.history() else {
            return;
        };
        let id = row.summary.id;
        let kind = row.kind;
        let tx = self.tx.clone();
        let tokens = Arc::clone(&self.quicklook_token);
        let strings = self.strings;
        let work = Box::new(move || {
            let cancel = || tokens.load(Ordering::Acquire) != token;
            if cancel() {
                return;
            }
            let loaded = if kind == RowKind::Image {
                history.load_first_matching(id, &[clipmini::UTI_PNG])
            } else {
                history.load(id)
            };
            let preview = match loaded {
                Ok(Some(capture)) if !cancel() => build_preview(capture, kind, strings, cancel),
                _ => None,
            };
            if !cancel() {
                tx.send(UiEvent::QuickLookReady {
                    id,
                    token,
                    preview: preview.unwrap_or_else(|| {
                        QuickLookPayload::Failed(strings.history_error().into())
                    }),
                });
            }
        });
        if !submit_latest(&mut self.quicklook_worker, "clipmini-quicklook", work) {
            self.quicklook_error = Some(self.strings.history_error().into());
        }
    }

    fn handle_frozen_key(
        &mut self,
        event: platform::panel_keys::FrozenPanelKey,
        context: &ApplicationContext<Self>,
    ) {
        let snapshot = event.snapshot;
        if !self.panel_open || snapshot.panel_generation != self.panel_generation {
            return;
        }
        let batch =
            snapshot.checked_ids.len() >= 2 && matches!(event.key, events::PanelKey::Actions);
        if snapshot.checked_generation != self.checked_generation
            || snapshot.checked_ids != self.checked_ids
        {
            if batch {
                self.batch_feedback = Some(self.strings.selection_changed().into());
            }
            return;
        }
        if !batch {
            if self.list_generation != snapshot.list_generation || self.searching {
                return;
            }
            let Some(index) = self
                .rows
                .iter()
                .position(|r| Some(r.summary.id) == event.row_id)
            else {
                return;
            };
            if !matches!(event.key, events::PanelKey::Digit(..)) {
                self.selected = Some(index);
            }
        }
        self.handle_panel_key(snapshot.panel_generation, event.key, context);
    }

    fn handle_panel_key(
        &mut self,
        generation: u64,
        key: events::PanelKey,
        context: &ApplicationContext<Self>,
    ) {
        use events::PanelKey;
        if !self.panel_open
            || generation != self.panel_generation
            || !platform::panel_keys::current(generation)
            || self.details.is_some()
            || platform::process::menu_active()
            || self.panel_hwnd.get() != platform::process::foreground_hwnd()
        {
            return;
        }
        match key {
            PanelKey::Digit(index, shift) => {
                if self.checked.is_empty()
                    && let Some(position) = digit_row(
                        index,
                        &self.numbered_ids,
                        self.rows.iter().map(|row| row.summary.id),
                    )
                {
                    self.paste(position, shift, false, context);
                }
            }
            PanelKey::Filters => {
                self.filters_open = !self.filters_open;
                self.close_hover();
            }
            PanelKey::QuickLook => {
                if let Some(index) = self.selected {
                    self.toggle_quicklook(index, context);
                }
            }
            PanelKey::Actions => {
                self.open_actions(context);
            }
            PanelKey::Settings => {
                self.close_panel(true);
                self.show_settings(context);
            }
        }
    }

    fn batch_target(&self) -> BatchTarget {
        BatchTarget {
            panel_generation: self.panel_generation,
            checked_generation: self.checked_generation,
            checked_ids: self.checked_ids.clone(),
        }
    }

    fn check_batch(&mut self, target: &BatchTarget) -> bool {
        if !self.panel_open || target.panel_generation != self.panel_generation {
            return false;
        }
        if target != &self.batch_target() {
            self.batch_feedback = Some(self.strings.selection_changed().into());
            return false;
        }
        true
    }

    fn open_compose(&mut self, _context: &ApplicationContext<Self>) {
        let Some(history) = self.runtime.history() else {
            return;
        };
        let items = self.checked.clone();
        let target = self.batch_target();
        self.batch_request += 1;
        let request = self.batch_request;
        let tx = self.tx.clone();
        let work = Box::new(move || {
            let result = compose_preflight(&history, items, &target.checked_ids);
            tx.send(UiEvent::ComposePreflight {
                request,
                target,
                result,
            });
        });
        if !submit_latest(&mut self.batch_worker, "clipmini-selection", work) {
            self.batch_feedback = Some(self.strings.history_error().into());
        }
    }

    fn show_compose(&mut self, entries: Vec<ComposeEntry>, context: &ApplicationContext<Self>) {
        self.compose_skipped_images = self
            .checked
            .iter()
            .filter(|item| item.kind == RowKind::Image)
            .count();
        self.compose_entries = Rc::new(entries);
        self.compose_order = MergeOrder::Selection;
        self.compose_separator = Separator::Newline;
        self.compose_transform = None;
        self.reset_compose_submission();
        self.compose_open = true;
        self.compose_target = self.panel_target.take();
        self.close_panel(false);
        context.show_window("compose");
    }

    fn cancel_text_paste(&self, serial: u64) {
        self.runtime.unregister_task(serial);
        let _ = self.runtime.paste_serial.compare_exchange(
            serial,
            serial.wrapping_add(1),
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    fn reset_compose_submission(&mut self) {
        if self.compose_error.is_some() && self.compose_error == self.action_error {
            self.clear_paste_error();
        }
        self.compose_error = None;
        if let Some(task) = self.compose_task.take() {
            self.cancel_text_paste(task);
        }
    }

    fn cancel_compose(&mut self) {
        self.reset_compose_submission();
        self.compose_entries = Rc::new(Vec::new());
        self.compose_open = false;
        self.compose_target = None;
    }

    fn close_ocr(&mut self, reset_hwnd: bool) {
        if let Some(task) = self.ocr_paste_task.take() {
            self.cancel_text_paste(task);
        }
        if let Some(task) = self.ocr_copy_task.take() {
            self.cancel_text_paste(task);
        }
        if reset_hwnd {
            self.ocr_hwnd.set(0);
        }
        self.ocr_generation.fetch_add(1, Ordering::SeqCst);
        self.ocr_text = Rc::from("");
        self.ocr_target = None;
        self.ocr_open = false;
        self.ocr_busy = false;
        self.ocr_copied_until = None;
    }

    fn paste_current_text(&mut self) {
        let target =
            process::foreground_target().filter(|target| target.pid != self.runtime.own_pid);
        self.begin_feedback(target.as_ref());
        let Some(target) = target else {
            self.sync_failure(PasteOutcome::CancelTargetChanged);
            return;
        };
        let Some(task) = PasteTask::new(&self.runtime) else {
            self.sync_failure(PasteOutcome::Failed);
            return;
        };
        self.submit_paste(task, false, move |runtime, task| {
            platform::paste::paste_current_plain_text_report(runtime, &target, task)
        });
    }

    fn text_task(&mut self, ids: &[i64]) -> Option<PasteTask> {
        let task = PasteTask::for_sources(&self.runtime, ids);
        if task.is_none() {
            self.sync_failure(PasteOutcome::Failed);
        }
        task
    }

    fn copy_ocr(&mut self, text: String) -> Option<u64> {
        self.begin_feedback(None);
        let task = self.text_task(&[self.ocr_id])?;
        self.submit_paste(task, true, move |runtime, task| {
            platform::paste::write_text_report(runtime, &text, None, task)
        })
    }

    fn submit_compose(&mut self, origin: Option<isize>, request: ComposeRequest) {
        let target = origin.and(self.compose_target.clone());
        self.begin_feedback(target.as_ref());
        let Some(task) = self.text_task(&request.ids) else {
            return;
        };
        if !self.prepare_text_target(task, origin.unwrap_or_default(), target.as_ref()) {
            return;
        }
        if let Some(target) = target.as_ref() {
            process::settle_restored_focus(target);
        }
        self.compose_task = self.submit_paste(task, origin.is_none(), move |runtime, task| {
            compose_report(runtime, task, request, target.as_ref())
        });
    }

    fn prepare_text_target(
        &mut self,
        task: PasteTask,
        origin: isize,
        target: Option<&config::TargetSnapshot>,
    ) -> bool {
        let Some(target) = target else { return true };
        if !process::is_foreground(target)
            && (origin == 0 || process::root_hwnd(origin) != process::foreground_hwnd())
        {
            self.runtime.unregister_task(task.serial);
            self.sync_failure(PasteOutcome::CancelTargetChanged);
            return false;
        }
        if !process::hand_off_foreground(target) {
            self.runtime.unregister_task(task.serial);
            self.sync_failure(if process::is_alive(target) {
                PasteOutcome::CancelTargetChanged
            } else {
                PasteOutcome::CancelTargetExited
            });
            return false;
        }
        true
    }

    fn paste_ocr(&mut self, text: String) {
        let target = self.ocr_target.clone();
        self.begin_feedback(target.as_ref());
        let Some(task) = self.text_task(&[self.ocr_id]) else {
            return;
        };
        if !self.prepare_text_target(task, self.ocr_hwnd.get(), target.as_ref()) {
            return;
        }
        self.close_panel(false);
        if let Some(target) = target.as_ref() {
            process::settle_restored_focus(target);
        }
        let serial = self.submit_paste(task, false, move |runtime, task| {
            platform::paste::write_text_report(runtime, &text, target.as_ref(), task)
        });
        self.ocr_paste_task = serial;
        self.ocr_busy = serial.is_some();
    }

    fn export_selection(&mut self, id: i64, paste: bool, selection: Selection) {
        if !self
            .quicklook
            .as_ref()
            .is_some_and(|state| state.id == id && state.loaded)
        {
            return;
        }
        let target = self.panel_target.clone();
        self.begin_feedback(target.as_ref());
        self.quicklook_copied_until = None;
        self.quicklook_error = None;
        let Some(task) = self.text_task(&[id]) else {
            self.quicklook_error = self.action_error.clone();
            return;
        };
        let target = target.filter(|_| paste);
        if paste {
            if !self.interactive_own()
                && target.as_ref().is_some_and(|t| !process::is_foreground(t))
            {
                self.runtime.unregister_task(task.serial);
                self.sync_failure(PasteOutcome::CancelTargetChanged);
                self.quicklook_error = self.action_error.clone();
                return;
            }
            self.close_panel(true);
        }
        let serial = self.submit_paste(task, !paste, move |runtime, task| {
            let failed = platform::paste::ReplayReport {
                outcome: PasteOutcome::Failed,
                written_sequence: None,
            };
            if !task.current(runtime) {
                return platform::paste::ReplayReport {
                    outcome: PasteOutcome::CancelStale,
                    written_sequence: None,
                };
            }
            match selection {
                Selection::Slice(slice) => {
                    let Some(text) = slice.materialize() else {
                        return failed;
                    };
                    platform::paste::write_text_report(runtime, &text, target.as_ref(), task)
                }
                Selection::Image([x, y, width, height]) => {
                    let Some(data) = runtime
                        .history()
                        .and_then(|history| {
                            history
                                .load_first_matching(id, &[clipmini::UTI_PNG])
                                .ok()
                                .flatten()
                        })
                        .and_then(|capture| {
                            capture
                                .representations
                                .into_iter()
                                .find(|rep| rep.uti == clipmini::UTI_PNG)
                        })
                        .and_then(|rep| {
                            platform::image::crop_preview_png(&rep.data, x, y, width, height)
                        })
                    else {
                        return failed;
                    };
                    platform::paste::paste_image(
                        runtime,
                        clipmini::Representation {
                            uti: clipmini::UTI_PNG.into(),
                            data,
                        },
                        target.as_ref(),
                        task,
                    )
                }
            }
        });
        if !paste {
            self.quicklook_copy_task = serial;
            if serial.is_none() {
                self.quicklook_error = self.action_error.clone();
            }
        }
    }

    fn toggle_checked(&mut self, index: usize) {
        let Some(row) = self.rows.get(index) else {
            return;
        };
        if let Some(position) = self
            .checked
            .iter()
            .position(|item| item.id == row.summary.id)
        {
            self.checked.remove(position);
        } else {
            self.checked.push(CheckedItem::from(row));
        }
        self.checked_changed();
    }

    fn start_sequence(&mut self, _context: &ApplicationContext<Self>) {
        let Some(history) = self.runtime.history() else {
            return;
        };
        let target = self.batch_target();
        self.batch_request += 1;
        let request = self.batch_request;
        if target.checked_ids.len() < 2 {
            self.batch_feedback = Some(self.strings.select_items_first().into());
            return;
        }
        let tx = self.tx.clone();
        let work = Box::new(move || {
            let valid = history.contains_all(&target.checked_ids).unwrap_or(false);
            tx.send(UiEvent::SequenceReady {
                target,
                valid,
                request,
            });
        });
        if !submit_latest(&mut self.batch_worker, "clipmini-selection", work) {
            self.batch_feedback = Some(self.strings.history_error().into());
        }
    }

    fn begin_sequence(&mut self) {
        let target = self.panel_target.clone();
        self.begin_feedback(target.as_ref());
        let Some(target) = target.filter(process::is_alive) else {
            self.sync_failure(PasteOutcome::CancelTargetExited);
            return;
        };
        if !self.interactive_own() && !process::is_foreground(&target) {
            self.sync_failure(PasteOutcome::CancelTargetChanged);
            return;
        }
        let Some(task) = PasteTask::for_sources(&self.runtime, &self.checked_ids) else {
            self.sync_failure(PasteOutcome::Failed);
            return;
        };
        self.sequence = Some(SequenceState {
            items: std::mem::take(&mut self.checked),
            item: 0,
            target,
            copied_current: false,
            sending_item: None,
            task,
        });
        self.close_panel(true);
        self.send_sequence_current(false);
    }

    fn end_sequence(&mut self) {
        if let Some(sequence) = self.sequence.take() {
            self.runtime.unregister_task(sequence.task.serial);
        }
    }

    fn check_sequence(&mut self) {
        let invalid = if let Some(sequence) = self.sequence.as_ref() {
            if sequence.sending_item.is_some() {
                false
            } else {
                let foreground_allowed = platform::process::is_foreground(&sequence.target)
                    || (platform::process::is_alive(&sequence.target)
                        && (platform::process::foreground_is_tray()
                            || (self.interactive_own() && !self.standalone_window_open())));
                !sequence.task.current(&self.runtime)
                    || !foreground_allowed
                    || platform::clipboard::sequence() != Some(sequence.task.expected)
            }
        } else {
            false
        };
        if invalid {
            self.end_sequence();
            self.set_transient_status(self.strings.t("逐项粘贴已停止", "Sequential paste stopped"));
        }
    }

    fn send_sequence_current(&mut self, force_copy: bool) {
        let Some(target) = self.sequence.as_ref().map(|s| s.target.clone()) else {
            return;
        };
        self.begin_feedback(Some(&target));
        let feedback_seq = self.feedback_seq;
        let Some(sequence) = self.sequence.as_mut() else {
            return;
        };
        if sequence.sending_item.is_some() {
            return;
        }
        let Some(id) = sequence.items.get(sequence.item).map(|item| item.id) else {
            self.end_sequence();
            return;
        };
        if !platform::process::is_alive(&sequence.target) {
            self.end_sequence();
            self.sync_failure(PasteOutcome::CancelTargetExited);
            return;
        }
        let item = sequence.item;
        let target = sequence.target.clone();
        let copy_only = force_copy || sequence.copied_current;
        let task = sequence.task;
        sequence.sending_item = Some(item);
        let runtime = Arc::clone(&self.runtime);
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new()
            .name("clipmini-paste-sequence".into())
            .spawn(move || {
                let platform::paste::ReplayReport {
                    outcome,
                    written_sequence,
                } = platform::paste::run_report(
                    &runtime,
                    id,
                    false,
                    copy_only,
                    Some(&target),
                    task,
                );
                let _ = tx.send(UiEvent::SequenceOutcome {
                    feedback_seq,
                    task: task.serial,
                    written_sequence,
                    intent: if copy_only {
                        SequenceStepIntent::ExplicitCopy
                    } else {
                        SequenceStepIntent::AutomaticPaste
                    },
                    item,
                    outcome,
                });
            });
        if spawned.is_err() {
            self.end_sequence();
            self.sync_failure(PasteOutcome::Failed);
        }
    }

    fn sequence_snippet(&self, row: &CheckedItem) -> String {
        if self.settings().hide_previews {
            return String::new();
        }
        let text = row.summary.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            return match row.kind {
                RowKind::Image => self.strings.hover_image_note(),
                RowKind::Rich => self.strings.hover_rich_title(),
                RowKind::Table => self.strings.t("表格", "Table"),
                RowKind::Text => self.strings.hover_text_title(),
            }
            .into();
        }
        match text.char_indices().nth(36) {
            Some((end, _)) => format!("{}…", &text[..end]),
            None => text,
        }
    }

    fn show_sequence_menu(&mut self) {
        loop {
            self.check_sequence();
            let Some(sequence) = self.sequence.as_ref() else {
                return;
            };
            if sequence.sending_item.is_some() {
                return;
            }
            let total = sequence.items.len();
            let item = sequence.item;
            let item_label = |action: &str, index: usize| {
                let mut label = format!("{action}  {} / {total}", index + 1);
                let snippet = self.sequence_snippet(&sequence.items[index]);
                if !snippet.is_empty() {
                    label.push_str(" — ");
                    label.push_str(&snippet);
                }
                label
            };
            let mut entries = Vec::new();
            if sequence.can_copy_next() {
                entries.push(platform::sequence_menu::Entry {
                    label: item_label(self.strings.t("复制下一项", "Copy Next"), item + 1),
                    enabled: true,
                    command: Some(SEQ_COPY_NEXT),
                });
            }
            let current = if sequence.copied_current {
                self.strings.t("再次复制", "Copy Again")
            } else {
                self.strings.t("粘贴当前项", "Paste Current Entry")
            };
            entries.push(platform::sequence_menu::Entry {
                label: item_label(current, item),
                enabled: true,
                command: Some(SEQ_CURRENT),
            });
            entries.push(platform::sequence_menu::Entry {
                label: self.strings.t("返回上一项", "Previous Entry").to_owned(),
                enabled: item > 0,
                command: Some(SEQ_BACK),
            });
            entries.push(platform::sequence_menu::Entry {
                label: self.strings.t("跳过此项", "Skip This Entry").to_owned(),
                enabled: true,
                command: Some(SEQ_SKIP),
            });
            entries.push(platform::sequence_menu::Entry {
                label: String::new(),
                enabled: true,
                command: None,
            });
            entries.push(platform::sequence_menu::Entry {
                label: self
                    .strings
                    .t("停止逐项粘贴", "Stop Sequential Paste")
                    .to_owned(),
                enabled: true,
                command: Some(SEQ_STOP),
            });
            let target = sequence.target.clone();
            let suspended = self
                .toast_expected_sequence
                .zip(self.status.clone())
                .zip(self.status_until);
            let command =
                platform::sequence_menu::show_with_visibility(&entries, &target, |visible| {
                    if visible {
                        self.expire_guidance();
                    }
                });
            let now = now_millis();
            self.check_sequence();
            if self.sequence.is_none() {
                return;
            }
            if command.is_none()
                && let Some(((seq, text), until)) = suspended
                && until > now
            {
                self.feedback_for(
                    text,
                    Some(seq),
                    false,
                    Duration::from_millis((until - now) as u64),
                );
            }
            match command {
                Some(SEQ_COPY_NEXT) => {
                    let force_copy = if let Some(sequence) = self.sequence.as_mut() {
                        if !sequence.can_copy_next() {
                            return;
                        }
                        let force_copy = sequence.copied_current;
                        sequence.advance(true);
                        force_copy
                    } else {
                        return;
                    };
                    self.send_sequence_current(force_copy);
                    return;
                }
                Some(SEQ_CURRENT) => {
                    let force_copy = self
                        .sequence
                        .as_ref()
                        .is_some_and(|sequence| sequence.copied_current);
                    self.send_sequence_current(force_copy);
                    return;
                }
                Some(SEQ_BACK) => {
                    if let Some(sequence) = self.sequence.as_mut() {
                        sequence.advance(false);
                    }
                    continue;
                }
                Some(SEQ_SKIP) => {
                    let finished = self
                        .sequence
                        .as_mut()
                        .is_none_or(|sequence| !sequence.advance(true));
                    if finished {
                        self.end_sequence();
                        self.set_transient_status(
                            self.strings
                                .t("逐项粘贴已结束", "Sequential paste finished"),
                        );
                        return;
                    }
                    continue;
                }
                Some(SEQ_STOP) => {
                    self.end_sequence();
                    self.set_transient_status(
                        self.strings.t("逐项粘贴已停止", "Sequential paste stopped"),
                    );
                    return;
                }
                _ => return,
            }
        }
    }

    fn forget_ids(&mut self, ids: &[i64]) {
        if ids.is_empty() {
            return;
        }
        let removed: std::collections::HashSet<i64> = ids.iter().copied().collect();
        if let Some(queue) = self.thumbnails.as_ref() {
            for &id in ids {
                queue.invalidate(id);
            }
        }
        if self.row_thumbnails.keys().any(|id| removed.contains(id)) {
            Rc::make_mut(&mut self.row_thumbnails).retain(|id, _| !removed.contains(id));
        }
        self.runtime.cancel_tasks_for_ids(ids);
        let previous = self.checked.len();
        self.checked.retain(|item| !removed.contains(&item.id));
        if self.checked.len() != previous {
            self.checked_changed();
            self.batch_feedback = Some(self.strings.selection_changed().into());
        }
        if self.details_id.is_some_and(|id| removed.contains(&id)) {
            self.clear_details();
        }
        if self
            .hover_target
            .is_some_and(|(id, ..)| removed.contains(&id))
        {
            self.close_hover();
        }
        if self
            .sequence
            .as_ref()
            .is_some_and(|sequence| sequence.items.iter().any(|item| removed.contains(&item.id)))
        {
            self.end_sequence();
        }
        if self
            .quicklook
            .as_ref()
            .is_some_and(|state| removed.contains(&state.id))
        {
            self.close_quicklook();
        }
        if self
            .hover
            .as_ref()
            .is_some_and(|hover| removed.contains(&hover.id))
        {
            self.close_hover();
        }
        if self.ocr_open && removed.contains(&self.ocr_id) {
            self.close_ocr(true);
        }
        if self.compose_open
            && self
                .compose_entries
                .iter()
                .any(|entry| removed.contains(&entry.id))
        {
            self.cancel_compose();
        }
    }

    fn clear_details(&mut self) {
        self.details_id = None;
        self.details = None;
        self.details_token.fetch_add(1, Ordering::AcqRel);
        platform::panel_keys::set_details(false);
    }

    fn finish_history_deletion(&mut self, commit: HistoryCommit) {
        if let Some(usage) = commit.usage_snapshot {
            self.next_expiration = usage.next_expiration;
            self.usage_text = self.strings.usage_summary(usage.entries, usage.bytes);
            if let Some(bytes) = commit.database_size {
                let label = self.strings.t("数据库文件", "Database files");
                self.usage_text
                    .push_str(&format!(" · {label} {:.1} MiB", bytes as f64 / 1_048_576.0));
            }
        } else {
            self.next_expiration = Some(now_millis() + 30_000);
        }
        if commit.deleted_ids.is_empty() {
            return;
        }
        self.forget_ids(&commit.deleted_ids);
        self.sources_dirty = true;
        if !self.panel_open {
            return;
        }
        let removed: std::collections::HashSet<_> = commit.deleted_ids.into_iter().collect();
        if self.rows.iter().any(|r| removed.contains(&r.summary.id)) {
            let selected = self
                .selected
                .and_then(|i| self.rows.get(i))
                .map(|r| r.summary.id);
            Rc::make_mut(&mut self.rows).retain(|r| !removed.contains(&r.summary.id));
            platform::panel_keys::rows_ready(false);
            self.close_hover();
            self.selected = selected
                .and_then(|id| self.rows.iter().position(|r| r.summary.id == id))
                .or_else(|| {
                    (!self.rows.is_empty())
                        .then(|| self.selected.unwrap_or(0).min(self.rows.len() - 1))
                });
            // Keep numbered slots stable until an explicit search or refresh.
            self.list_generation += 1;
            self.request_thumbnails();
        }
    }

    fn delete(&mut self, index: usize) {
        if !self.ready() {
            return;
        }
        let Some(id) = self.rows.get(index).map(|row| row.summary.id) else {
            return;
        };
        let Some(history) = self.runtime.history() else {
            return;
        };
        let runtime = self.runtime.clone();
        self.runtime.enqueue_delete(id, move |outcome| {
            let result = match outcome {
                Ok(Some(DeleteOutcome::Deleted | DeleteOutcome::AlreadyMissing)) => {
                    Ok(history_commit(&history, vec![id]))
                }
                Ok(None) => return,
                Err(error) => Err(error.to_string()),
            };
            runtime.ui.send(UiEvent::HistoryWriteFinished {
                version: runtime.history_version.load(Ordering::Acquire),
                operation: HistoryWrite::Delete,
                result,
            });
        });
    }

    fn can_undo(&self) -> bool {
        self.ready()
            && self
                .runtime
                .undo_allowed(self.runtime.session_epoch.load(Ordering::Acquire))
            && self.runtime.history().is_some_and(|h| h.undo_available())
    }

    fn undo_delete(&mut self) {
        if !self.can_undo() {
            return;
        }
        let Some(history) = self.runtime.history() else {
            return;
        };
        let runtime = self.runtime.clone();
        self.runtime.enqueue_undo(move |outcome| {
            let restored = matches!(outcome, Ok(true));
            let result = outcome
                .map(|_| history_commit(&history, Vec::new()))
                .map_err(|e| e.to_string());
            runtime.ui.send(UiEvent::HistoryWriteFinished {
                version: runtime.history_version.load(Ordering::Acquire),
                operation: HistoryWrite::Undo { restored },
                result,
            });
        });
    }

    fn shutdown_and_exit(&mut self, context: &ApplicationContext<Self>) {
        if let Some(history) = self.runtime.history() {
            history.discard_undo();
            self.runtime.wake_checkpoint();
        }
        toast::shutdown();
        self.runtime.shutdown();
        platform::panel_keys::uninstall();
        platform::process::release_taskbar_list();
        context.exit();
    }

    fn tray(&mut self, key: Key, context: &ApplicationContext<Self>) {
        match key.as_str() {
            Some("open") => self.toggle_panel(context, true),
            Some("pause") => self.pause_resume(),
            Some("pause5") => self.pause_minutes(5),
            Some("pause15") => self.pause_minutes(15),
            Some("pause60") => self.pause_minutes(60),
            Some("skip") => self.skip_next(),
            Some("undo_delete") => self.undo_delete(),
            Some("previews") => self.toggle_previews(),
            Some("recover") => self.retry_settings(),
            Some("retryHistory") => self.retry_history(),
            Some("settings" | "hotkeySettings") => {
                self.show_settings(context);
            }
            Some("clearHour") => self.clear_since(now_millis() - 3_600_000, true),
            Some("clearToday") => {
                let start = platform::time::start_of_day(now_millis());
                self.clear_since(start, false);
            }
            Some("clearAll") => self.clear_all(),
            Some("quit") => self.shutdown_and_exit(context),
            _ => {}
        }
    }

    fn clear_since(&mut self, start: i64, last_hour: bool) {
        self.begin_cleanup(CleanupScope::Time {
            start,
            end: now_millis(),
            last_hour,
        });
    }

    fn clear_all(&mut self) {
        self.begin_cleanup(CleanupScope::All);
    }

    fn begin_cleanup(&mut self, scope: CleanupScope) {
        let session = self.runtime.session_epoch.load(Ordering::Acquire);
        if !self.ready() || self.pending_cleanup.is_some() || !self.runtime.undo_allowed(session) {
            return;
        }
        let Some(history) = self.runtime.history() else {
            return;
        };
        self.pending_cleanup = Some(PendingCleanup {
            scope: scope.clone(),
            session,
            undo_gen: history.undo_gen(),
            freeze: self.runtime.freeze_cleanup(),
        });
        let tx = self.tx.clone();
        let strings = self.strings;
        let cutoff = self.runtime.capture_cutoff();
        if std::thread::Builder::new()
            .name("clipmini-cleanup-plan".into())
            .spawn(move || {
                if let Some(done) = cutoff {
                    let _ = done.recv();
                }
                let result = cleanup_candidates(&history, &scope)
                    .map(|snapshot| {
                        let (title, message) = cleanup_prompt(strings, &scope, &snapshot);
                        CleanupPlan {
                            snapshot,
                            title,
                            message,
                        }
                    })
                    .map_err(|e| e.to_string());
                tx.send(UiEvent::CleanupReady(result));
            })
            .is_err()
        {
            self.pending_cleanup = None;
            self.action_error = Some(self.strings.history_error().into());
        }
    }

    fn confirm_cleanup(&mut self, result: Result<CleanupPlan, String>) {
        let Some(PendingCleanup {
            scope,
            session,
            undo_gen,
            freeze,
        }) = self.pending_cleanup.take()
        else {
            return;
        };
        let CleanupPlan {
            snapshot,
            title,
            message,
        } = match result {
            Ok(plan) => plan,
            Err(error) => {
                self.action_error = Some(error);
                return;
            }
        };
        if !self.runtime.session_current(session) {
            return;
        }
        if snapshot.is_empty() {
            self.set_transient_status(self.strings.t("没有匹配的记录", "No matching entries"));
            return;
        }
        if !process::confirm_dialog(title, &message) {
            return;
        }
        let Some(history) = self.runtime.history() else {
            return;
        };
        if !self.runtime.enqueue_history_write(move |runtime| {
            let all = matches!(scope, CleanupScope::All);
            let result =
                runtime.cleanup_checked(&snapshot, all, session, undo_gen, &runtime.stopped);
            drop(freeze);
            let result = match result {
                Ok(Some(ids)) => Ok(history_commit(&history, ids)),
                Ok(None) => return,
                Err(error) => Err(error.to_string()),
            };
            runtime.ui.send(UiEvent::HistoryWriteFinished {
                version: runtime.history_version.load(Ordering::Acquire),
                operation: HistoryWrite::Cleanup,
                result,
            });
        }) {
            self.action_error = Some(self.strings.history_error().into());
        }
    }

    fn history_finished(
        &mut self,
        version: u64,
        operation: HistoryWrite,
        result: Result<HistoryCommit, String>,
        context: &ApplicationContext<Self>,
    ) {
        if matches!(operation, HistoryWrite::Reconcile)
            && version != self.runtime.history_version.load(Ordering::Acquire)
        {
            self.reconcile_history();
            return;
        }
        if matches!(operation, HistoryWrite::Prune) {
            self.prune_busy = false;
            self.cleanup_failed = result.is_err();
            if self.cleanup_failed {
                self.next_expiration = Some(now_millis() + 30_000);
            }
        }
        if matches!(operation, HistoryWrite::Retention) {
            self.retention_pending = None;
            self.settings_revision += 1;
        }
        let commit = match result {
            Ok(commit) => commit,
            Err(error) => {
                self.action_error = Some(error);
                return;
            }
        };
        self.finish_history_deletion(commit);
        match operation {
            HistoryWrite::Delete => self.set_transient_status(self.strings.deleted()),
            HistoryWrite::Cleanup => self.set_transient_status(self.strings.history_cleared()),
            HistoryWrite::Undo { restored: true } => {
                self.sources_dirty = true;
                self.reconcile_history();
                if self.panel_open && !self.searching {
                    self.start_search();
                }
                self.set_transient_status(self.strings.t("已撤销删除", "Deletion undone"));
            }
            HistoryWrite::Undo { restored: false } => self.set_transient_status(self.strings.t(
                "撤销已过期或超出保留限制",
                "Undo expired or exceeds retention limits",
            )),
            HistoryWrite::Retention => {
                self.settings_unsaved = false;
                if matches!(self.startup_gate, StartupGate::Recovery(_)) {
                    let Some(dir) = storage::data_dir() else {
                        return;
                    };
                    if let Err(error) = storage::clear_recovery_pending(&dir) {
                        self.settings_error = Some(error.to_string());
                        if let Some(history) = self.runtime.history() {
                            history.set_max_age_days(0);
                        }
                        return;
                    }
                    let settings = self.settings();
                    ui::font::set_family(settings.font_family);
                    ui::theme::set(settings.theme);
                    self.visual_epoch += 1;
                    self.exit_startup_gate_to_ready(context);
                }
                if self.panel_open {
                    self.start_search();
                }
            }
            HistoryWrite::Reconcile | HistoryWrite::Prune => {}
        }
    }

    fn handle_event(&mut self, event: UiEvent, context: &ApplicationContext<Self>) {
        match event {
            UiEvent::OpenRequested => self.toggle_panel(context, false),
            UiEvent::PanelMoved { x, y } => {
                self.close_hover();
                let position = PanelPosition { x, y };
                let mut settings = self.settings();
                if self.ready() && settings.panel_position != Some(position) {
                    settings.panel_position = Some(position);
                    self.runtime.update_preferences(settings);
                    self.persist_settings();
                }
            }
            UiEvent::PanelDeactivated {
                hwnd,
                generation,
                hid,
            } => {
                if self.panel_open
                    && generation == self.panel_generation
                    && hwnd == self.panel_hwnd.get()
                    && (hid
                        || (platform::panel_keys::ready_for()
                            .is_some_and(|age| age >= Duration::from_millis(150))
                            && !self.interactive_own()
                            && !platform::process::menu_active()))
                {
                    self.dismiss_panel();
                }
            }
            UiEvent::PanelKey { generation, key } => {
                self.handle_panel_key(generation, key, context)
            }
            UiEvent::FrozenPanelKey(event) => self.handle_frozen_key(event, context),
            UiEvent::StorageReady => {
                self.history_ready = true;
                self.storage_error = None;
                self.storage_error_kind = None;
                if self.action_error.as_deref() == Some(self.strings.storage_unavailable()) {
                    self.action_error = None;
                }
                if let Some(history) = self.runtime.history() {
                    self.thumbnails = Some(core::thumbnail::ThumbnailQueue::new(
                        history,
                        self.tx.clone(),
                    ));
                }
                match self.startup_gate {
                    StartupGate::Ready => {
                        self.exit_startup_gate_to_ready(context);
                        self.prune_history();
                    }
                    StartupGate::PendingPreflight => self.estimate_retention(self.settings()),
                    StartupGate::Recovery(reason) => {
                        if reason == RecoveryReason::IncompleteStorage {
                            self.startup_gate = StartupGate::Recovery(RecoveryReason::Retention);
                            self.settings_revision += 1;
                        }
                        self.reconcile_history();
                    }
                }
            }
            UiEvent::StorageError { kind, message } => {
                self.storage_error_kind = Some(kind);
                self.storage_error = Some(message);
                if kind == HistoryOpenErrorKind::IncompleteStorage {
                    self.enter_recovery(RecoveryReason::IncompleteStorage, context);
                } else {
                    self.show_settings(context);
                }
            }
            UiEvent::SettingsSaved { version, success } => {
                if version == self.settings_commit_version {
                    self.settings_unsaved = !success;
                }
            }
            UiEvent::DraftEstimated { version, estimate } => {
                self.draft_estimating = false;
                if version == self.settings_revision {
                    self.settings_error = match estimate {
                        Ok(plan) if plan.total() > 0 => {
                            Some(self.strings.retention_confirmation(&plan))
                        }
                        Ok(_) => None,
                        Err(message) => Some(message),
                    };
                }
            }
            UiEvent::RetentionEstimated(estimate) => self.retention_estimated(estimate, context),
            UiEvent::HistoryWriteFinished {
                version,
                operation,
                result,
            } => self.history_finished(version, operation, result, context),
            UiEvent::CleanupReady(result) => self.confirm_cleanup(result),
            UiEvent::CleanupQueueOverflow => {
                self.set_transient_status(self.strings.cleanup_queue_overflow())
            }
            UiEvent::SequenceReady {
                target,
                valid,
                request,
            } => {
                if request != self.batch_request || !self.check_batch(&target) {
                    return;
                }
                if valid {
                    self.begin_sequence();
                } else {
                    self.batch_feedback = Some(self.strings.selection_changed().into());
                }
            }
            UiEvent::ComposePreflight {
                request,
                target,
                result,
            } => {
                if request != self.batch_request || !self.check_batch(&target) {
                    return;
                }
                match result {
                    Ok(entries) => self.show_compose(entries, context),
                    Err(ComposeError::NoExtractableText) => {
                        self.batch_feedback = Some(self.strings.merge_too_few().into())
                    }
                    Err(error) => {
                        self.batch_feedback = Some(self.strings.compose_error(error).into())
                    }
                }
            }
            UiEvent::Captured {
                initial_sequence,
                sequence,
                id,
            } => {
                if self.has_capture_error() {
                    self.action_error = None;
                }
                self.sources_dirty = true;
                if matches_opening_capture(self.opening_capture, initial_sequence, sequence) {
                    self.opening_capture = None;
                    self.panel_max_id = self.panel_max_id.max(Some(id));
                    self.start_search();
                }
                self.reconcile_history();
            }
            UiEvent::CaptureProblem(CaptureProblem::TooLarge) => {
                self.set_transient_status(self.strings.capture_too_large());
            }
            UiEvent::CaptureProblem(CaptureProblem::ReadFailed) => {
                self.set_transient_status(self.strings.capture_read_failed());
            }
            UiEvent::CaptureProblem(CaptureProblem::SaveFailed) => {
                self.action_error = Some(self.strings.capture_save_failed().to_owned());
            }
            UiEvent::CaptureProblem(CaptureProblem::StorageUnavailable) => {
                self.action_error = Some(self.strings.storage_unavailable().to_owned());
            }
            UiEvent::CaptureSlow => {
                self.set_transient_status(self.strings.reading_slow());
            }
            UiEvent::SkippedCopy => {
                self.set_transient_status(self.strings.t("已跳过一次复制", "Skipped one copy"));
            }
            UiEvent::SequenceOutcome {
                intent,
                feedback_seq,
                written_sequence,
                task,
                item,
                outcome,
            } => {
                let Some(sequence) = self.sequence.as_mut() else {
                    return;
                };
                if sequence.task.serial != task || sequence.sending_item != Some(item) {
                    return;
                }
                sequence.sending_item = None;
                if let Some(written) = written_sequence {
                    sequence.task.expected = written;
                }
                let total = sequence.items.len();
                let finished = match outcome {
                    PasteOutcome::Pasted => {
                        sequence.copied_current = false;
                        !sequence.advance(true)
                    }
                    PasteOutcome::Copied | PasteOutcome::CopiedElevation => {
                        sequence.copied_current = true;
                        false
                    }
                    other => {
                        let message = paste_failure_message(self.strings, other)
                            .expect("successful sequence outcomes handled above");
                        self.end_sequence();
                        if feedback_seq == self.feedback_seq {
                            self.feedback(message.into(), None, false);
                        }
                        return;
                    }
                };
                if finished {
                    self.end_sequence();
                }
                if feedback_seq != self.feedback_seq {
                    return;
                }
                if finished {
                    self.set_transient_status(
                        self.strings
                            .t("逐项粘贴已结束", "Sequential paste finished"),
                    );
                } else if matches!(
                    outcome,
                    PasteOutcome::CopiedElevation | PasteOutcome::Copied
                ) {
                    self.copy_feedback(
                        outcome,
                        intent == SequenceStepIntent::ExplicitCopy,
                        written_sequence,
                        false,
                    );
                } else if let Some(sequence) = self.sequence.as_ref() {
                    let binding = self
                        .hotkeys
                        .bindings()
                        .get(Shortcut::Panel)
                        .map(display_hotkey)
                        .unwrap_or_default();
                    let item = sequence.item + 1;
                    let text = if binding.is_empty() {
                        format!("{}  {item} / {total}", self.strings.paste_sequence())
                    } else {
                        format!(
                            "{}  {item} / {total} · {binding}",
                            self.strings.paste_sequence()
                        )
                    };
                    self.set_transient_status(text);
                }
            }
            UiEvent::PasteOutcome {
                written_sequence,
                feedback_seq,
                task,
                outcome,
                explicit_copy,
            } => {
                let current = task == self.runtime.paste_serial.load(Ordering::SeqCst)
                    && self.runtime.task_current(task);
                self.runtime.unregister_task(task);
                let inline = self.ocr_copy_task == Some(task)
                    || self.quicklook_copy_task == Some(task)
                    || ((self.ocr_paste_task == Some(task) || self.compose_task == Some(task))
                        && !paste_outcome_succeeded(outcome));
                let succeeded = paste_outcome_succeeded(outcome);
                let delivered = current && succeeded;
                let failure = if explicit_copy && outcome == PasteOutcome::Failed {
                    Some(self.strings.copy_failed())
                } else {
                    paste_failure_message(self.strings, outcome)
                };
                if self.ocr_paste_task == Some(task) {
                    self.ocr_paste_task = None;
                    self.ocr_busy = false;
                    if delivered {
                        self.close_ocr(true);
                    } else if self.ocr_open {
                        self.ocr_error =
                            Some(failure.unwrap_or(self.strings.paste_stale()).to_owned());
                        if current
                            && self
                                .ocr_target
                                .as_ref()
                                .is_some_and(platform::process::is_foreground)
                        {
                            context.show_window("ocr");
                        }
                    }
                }
                if self.compose_task == Some(task) {
                    self.compose_task = None;
                    if delivered {
                        self.cancel_compose();
                    } else if self.compose_open {
                        self.compose_error =
                            Some(failure.unwrap_or(self.strings.paste_stale()).to_owned());
                        if current
                            && self
                                .compose_target
                                .as_ref()
                                .is_some_and(platform::process::is_foreground)
                        {
                            context.show_window("compose");
                        }
                    }
                }
                if self.ocr_copy_task == Some(task) {
                    self.ocr_copy_task = None;
                    if delivered {
                        self.ocr_error = None;
                        self.ocr_copied_until =
                            Some(now_millis() + STATUS_TRANSIENT_DURATION.as_millis() as i64);
                    } else if self.ocr_open {
                        self.ocr_error =
                            Some(failure.unwrap_or(self.strings.copy_failed()).to_owned());
                    }
                }
                if self.quicklook_copy_task == Some(task) {
                    self.quicklook_copy_task = None;
                    if delivered {
                        self.quicklook_error = None;
                        self.quicklook_copied_until =
                            Some(now_millis() + STATUS_TRANSIENT_DURATION.as_millis() as i64);
                    } else if self.quicklook.is_some() {
                        self.quicklook_error =
                            Some(failure.unwrap_or(self.strings.copy_failed()).to_owned());
                    }
                }
                if !current || feedback_seq != self.feedback_seq {
                    return;
                }
                clear_paste_error_for_outcome(self.strings, &mut self.action_error, outcome);
                if let Some(message) = failure {
                    self.feedback(message.to_owned(), None, inline || self.panel_open);
                } else if matches!(
                    outcome,
                    PasteOutcome::Copied | PasteOutcome::CopiedElevation
                ) {
                    self.copy_feedback(outcome, explicit_copy, written_sequence, inline);
                }
            }
            UiEvent::SearchRefreshed { key, result } => {
                if !self.accept_search(&key, false) {
                    return;
                }
                match result {
                    Ok(snapshot) => self.finish_search(snapshot),
                    Err(_) => self.fail_search(SearchFailure::Search),
                }
            }
            UiEvent::LiteralMigrationReady { key, result } => {
                if !self.accept_search(&key, true) {
                    return;
                }
                match result {
                    Ok(snapshot) => {
                        self.panel_max_id = Some(snapshot.bound);
                        self.sources = Rc::new(snapshot.sources.unwrap_or_default());
                        self.sources_dirty = false;
                        self.set_literal(true);
                    }
                    Err(_) => self.fail_search(SearchFailure::LiteralMigration),
                }
            }
            UiEvent::QuickLookReady { id, token, preview } => {
                if token != self.quicklook_token.load(Ordering::SeqCst) {
                    return;
                }
                let Some(state) = self.quicklook.as_mut() else {
                    return;
                };
                if state.id != id {
                    return;
                }
                state.loaded = true;
                state.preview = Rc::new(match preview {
                    QuickLookPayload::Document { doc, grid, table } => {
                        state.title = doc.title.clone();
                        state.doc = Some(doc);
                        state.grid = grid;
                        if table && state.grid.is_some() {
                            ui::quicklook::Preview::Table(String::new())
                        } else {
                            ui::quicklook::Preview::Text(String::new())
                        }
                    }
                    QuickLookPayload::Image(data) => ui::quicklook::Preview::Image(data),
                    QuickLookPayload::Failed(message) => {
                        state.loaded = false;
                        ui::quicklook::Preview::Text(message)
                    }
                });
            }
            UiEvent::HoverReady {
                id,
                token,
                payload: HoverPayload::Text(text),
            } => {
                if token != self.hover_token.load(Ordering::Acquire) {
                    return;
                }
                let Some(hover) = self.hover.as_ref().filter(|h| h.id == id) else {
                    return;
                };
                let layout = ui::hover::hover_text_layout(
                    text.as_deref().unwrap_or_default(),
                    true,
                    hover.scale,
                    |w, h| {
                        let position = self.hover_geometry(hover.row_top, w, h);
                        (position, self.hover_indicator_side(position, w))
                    },
                );
                if let Some(hover) = self.hover.as_mut() {
                    hover.summary = layout.summary;
                    hover.loaded = layout.loaded;
                    hover.excerpt = layout.excerpt;
                    hover.width = layout.width;
                    hover.height = layout.height;
                    hover.position = layout.position;
                    hover.indicator_side = layout.indicator_side;
                }
            }
            UiEvent::HoverReady {
                id,
                token,
                payload: HoverPayload::Image(image),
            } => {
                if token != self.hover_token.load(Ordering::SeqCst) {
                    return;
                }
                if let Some(hover) = self.hover.as_mut().filter(|h| h.id == id) {
                    hover.loaded = true;
                    if let Some(thumb) = image {
                        self.set_hover_image(
                            EncodedImage::new(thumb.png),
                            (thumb.width, thumb.height),
                        );
                    }
                }
            }
            UiEvent::DetailsReady { id, token, text } => {
                if self.details_id != Some(id)
                    || token != self.details_token.load(Ordering::SeqCst)
                    || !self.panel_open
                {
                    return;
                }
                match text {
                    Some(text) => {
                        platform::panel_keys::set_details(true);
                        self.details = Some(text);
                    }
                    None => self.set_transient_status(self.strings.history_error()),
                }
            }
            UiEvent::ThumbnailReady { id, image, token } => {
                if self.panel_open && token == self.thumbnail_token.load(Ordering::SeqCst) {
                    let hover_thumb = match image {
                        Some(thumb) => {
                            Rc::make_mut(&mut self.row_thumbnails).insert(id, Arc::clone(&thumb));
                            Some(thumb)
                        }
                        None => {
                            if self.row_thumbnails.contains_key(&id) {
                                Rc::make_mut(&mut self.row_thumbnails).remove(&id);
                            }
                            None
                        }
                    };
                    if let Some(thumb) = hover_thumb
                        && self
                            .hover
                            .as_ref()
                            .is_some_and(|h| h.id == id && h.image.is_none())
                    {
                        self.set_hover_image(thumb.encoded.clone(), (thumb.width, thumb.height));
                    }
                }
            }
            UiEvent::OcrReady {
                id,
                generation,
                outcome,
            } => {
                if id != self.ocr_id || generation != self.ocr_generation.load(Ordering::SeqCst) {
                    return;
                }
                self.ocr_busy = false;
                match outcome {
                    config::OcrOutcome::Text(text) => {
                        self.ocr_text = Rc::from(text);
                        self.ocr_status = String::new();
                    }
                    config::OcrOutcome::NoText => {
                        self.ocr_status =
                            self.strings.t("未识别到文字", "No text found").to_string();
                    }
                    config::OcrOutcome::Failed(error) => {
                        self.ocr_error = Some(error);
                        self.ocr_status =
                            self.strings.t("识别失败", "Recognition failed").to_string();
                    }
                }
            }
            UiEvent::Hotkey(action) => match action {
                HotkeyAction::Panel => self.toggle_panel(context, false),
                HotkeyAction::Pause => self.pause_resume(),
                HotkeyAction::PastePlain => self.paste_current_text(),
            },
            UiEvent::UpdateStatus(status) => {
                let status = if self.strings.zh() {
                    if status == "Checking for updates…" {
                        "正在检查更新…".to_string()
                    } else if status == "Clipmini is up to date." {
                        "已是最新版本".to_string()
                    } else if let Some(version) = status
                        .strip_prefix("Clipmini ")
                        .and_then(|rest| rest.strip_suffix(" is available."))
                    {
                        format!("发现新版本：{version}")
                    } else if status.starts_with("Downloading update") {
                        status.replacen("Downloading update", "正在下载更新", 1)
                    } else if status == "Verifying update…" {
                        "正在校验更新…".to_string()
                    } else if status == "Extracting update…" {
                        "正在解压更新…".to_string()
                    } else if status == "Installing update…" {
                        "正在安装更新…".to_string()
                    } else {
                        status
                    }
                } else {
                    status
                };
                self.update_status = status.clone();
                if self.update_manual_check {
                    self.set_transient_status(status);
                }
            }
            UiEvent::UpdateFailed(message) => {
                self.update_busy = false;
                let manual = std::mem::take(&mut self.update_manual_check);
                if message == "Update cancelled." {
                    self.update_status = self
                        .strings
                        .t("已取消更新", "Update cancelled.")
                        .to_string();
                } else {
                    self.update_status = message;
                    if manual {
                        self.update_error = Some(self.update_status.clone());
                    }
                }
            }
            UiEvent::InstallProbeReady(probe) => {
                self.install_probe = Some(probe);
                self.probe_busy = false;
            }
            UiEvent::UpdateChecked(outcome) => {
                self.update_busy = false;
                let manual = std::mem::take(&mut self.update_manual_check);
                let mut settings = self.settings();
                settings.last_update_check_ms = Some(now_millis());
                self.runtime.update_preferences(settings);
                self.persist_settings();
                self.update_release = match &outcome {
                    UpdateCheckOutcome::Available(release) => Some(release.clone()),
                    _ => None,
                };
                self.update_outcome = Some(outcome);
                let mut show_transient = manual;
                self.update_status = match self.update_outcome.as_ref() {
                    Some(UpdateCheckOutcome::Failed { stage, message }) => {
                        let error = format!("{stage} · {message}");
                        if manual {
                            self.update_error = Some(error.clone());
                        } else {
                            show_transient = false;
                        }
                        error
                    }
                    Some(UpdateCheckOutcome::Available(release)) => {
                        show_transient = true;
                        self.strings
                            .update_available(&release.version.to_string())
                    }
                    _ => self.strings.update_state(self.update_state()).into(),
                };
                if show_transient {
                    self.set_transient_status(self.update_status.clone());
                }
            }
            UiEvent::UpdateInstalled => {
                self.update_busy = false;
                self.update_status = self
                    .strings
                    .t("更新已就绪，正在重启…", "Update ready, restarting…")
                    .to_string();
                self.shutdown_and_exit(context);
            }
        }
    }

    fn panel_input(
        &self,
        settings: &Settings,
        can_undo: bool,
        context: &ApplicationViewContext<Self>,
    ) -> PanelInput {
        let rows = Rc::clone(&self.rows);
        let strings = self.strings;
        let target = self.panel_target.clone();
        let (target_work, target_dpi) = platform::process::work_area(target.as_ref());
        let scale = settings.panel_scale as f64 / 100.0;
        let width = PANEL_WIDTH;
        let filter_height = if self.filters_open {
            FILTER_HEIGHT
        } else {
            0.0
        };
        let footer_extra = if self.checked_ids.is_empty() {
            0.0
        } else {
            MULTI_FOOTER_EXTRA_HEIGHT
        } + if self.batch_feedback.is_some() {
            FEEDBACK_FOOTER_EXTRA_HEIGHT
        } else {
            0.0
        };
        let chrome_extra = filter_height + footer_extra;
        let body_height = if rows.is_empty() {
            EMPTY_LIST_HEIGHT
        } else {
            let visible = rows
                .len()
                .min(settings.visible_rows)
                .min(*config::VISIBLE_ROWS.end());
            visible as f64 * ROW_HEIGHT
        };
        let height = panel_fixed_height(chrome_extra) + body_height;
        let saved = settings.panel_position;
        let (work, dpi) = saved
            .and_then(|position| {
                // Probe the monitor with the approximate size at the target
                // monitor's DPI, then recompute at the saved monitor's DPI.
                let approx_width = (width * scale * target_dpi as f64 / 96.0) as i32;
                let approx_height = (height * scale * target_dpi as f64 / 96.0) as i32;
                platform::process::monitor_work_at(
                    position.x + approx_width / 2,
                    position.y + approx_height / 2,
                )
            })
            .unwrap_or((target_work, target_dpi));
        let (scale, height) = fit_panel(work, dpi, scale, height, chrome_extra);
        let physical_width = (width * scale * dpi as f64 / 96.0).round() as i32;
        let physical_height = (height * scale * dpi as f64 / 96.0).round() as i32;
        let min_x = work[0] + 8;
        let min_y = work[1] + 8;
        let max_x = (work[0] + work[2] - physical_width - 8).max(min_x);
        let max_y = (work[1] + work[3] - physical_height - 8).max(min_y);
        let (x, y) = match saved {
            Some(position) => (
                position.x.clamp(min_x, max_x),
                position.y.clamp(min_y, max_y),
            ),
            None => {
                let x = work[0] + ((work[2] - physical_width) / 2).max(PANEL_SIDE_MARGIN as i32);
                let y = work[1] + (PANEL_TOP_MARGIN * dpi as f64 / 96.0) as i32;
                (x.clamp(min_x, max_x), y.clamp(min_y, max_y))
            }
        };
        PanelInput {
            rows,
            sources: Rc::clone(&self.sources),
            thumbnails: Rc::clone(&self.row_thumbnails),
            numbered_ids: self.numbered_ids.clone(),
            hide_previews: settings.hide_previews,
            can_undo,
            shortcuts: self.hotkeys.bindings(),
            list_generation: self.list_generation,
            checked_generation: self.checked_generation,
            checked_ids: self.checked_ids.clone(),
            batch_feedback: self.batch_feedback.clone(),
            literal_search: self.literal_search,
            filters: if self.literal_search {
                self.literal_filters.clone()
            } else {
                Filters::parse_query_with_sources(&self.query, &self.sources).1
            },
            filters_open: self.filters_open,
            quicklook_open: self.quicklook.is_some(),
            selected: self.selected,
            query: self.query.clone(),
            search_failure: self.search_failure,
            searching: self.searching,
            status: if self.searching && self.rows.is_empty() {
                Some(self.strings.searching().to_string())
            } else if self.status.is_some() {
                self.status.clone()
            } else if let Some(error) = self.pending_error() {
                Some(error)
            } else if let Some(reason) = self.recording_block() {
                Some(reason.into())
            } else if settings.paused {
                Some(self.strings.paused().to_string())
            } else if self.skip_armed() {
                Some(self.strings.skip_armed().to_string())
            } else {
                None
            },
            height: height * scale,
            width: width * scale,
            scale,
            focus_serial: self.panel_focus_serial,
            navigation_serial: self.navigation_serial,
            actions_serial: self.actions_serial,
            visual_epoch: self.visual_epoch,
            hover_epoch: Rc::clone(&self.hover_epoch),
            details: self.details.clone(),
            position: ScreenPoint::new(x, y),
            strings,
            on_event: context.callback(RootMsg::Panel),
            generation: self.panel_generation,
            hwnd: Rc::clone(&self.panel_hwnd),
        }
    }
}

impl Application for RootApp {
    type Input = bool;
    type Message = RootMsg;

    fn create(readonly: &bool, context: &ApplicationContext<Self>) -> Self {
        let (raw_tx, rx) = mpsc::channel();
        let tx = UiSender::new(raw_tx);
        let (settings, startup_gate, settings_error) = read_startup(*readonly);
        let (notify, notifications) = mpsc::channel();
        ui::font::set_family(settings.font_family.clone());
        ui::theme::set(settings.theme);
        let strings = Strings::new(platform::time::preferred_chinese());
        let runtime = Runtime::new(settings.clone(), tx.clone());
        runtime.capture_enabled.store(false, Ordering::Release);
        let hotkeys = Hotkeys::new(tx.clone());
        let mut app = Self {
            runtime: Arc::clone(&runtime),
            tx: tx.clone(),
            rx,
            ticker: None,
            tick_pending: Rc::new(Cell::new(false)),
            last_can_undo: false,
            hotkeys,
            panel_open: false,
            panel_target: None,
            panel_hwnd: Rc::new(Cell::new(0)),
            quicklook_hwnd: Rc::new(Cell::new(0)),
            panel_focus_serial: 0,
            navigation_serial: 0,
            panel_generation: 0,
            panel_focus_seen: false,
            actions_serial: 0,
            details: None,
            details_token: Arc::new(AtomicU64::new(0)),
            hover: None,
            hover_target: None,
            hover_due: None,
            hover_leave_at: None,
            hover_hwnd: Rc::new(Cell::new(0)),
            hover_epoch: Rc::new(Cell::new(0)),
            hover_token: Arc::new(AtomicU64::new(0)),
            ocr_hwnd: Rc::new(Cell::new(0)),
            ocr_position: ScreenPoint::new(0, 0),
            ocr_target: None,
            rows: Rc::default(),
            sources: Rc::default(),
            panel_max_id: None,
            opening_capture: None,
            sources_dirty: true,
            literal_search: false,
            literal_filters: Filters::default(),
            list_generation: 0,
            checked_generation: 0,
            checked_ids: Arc::default(),
            batch_feedback: None,
            details_id: None,
            numbered_ids: Vec::new(),
            checked: Vec::new(),
            filters_open: false,
            selected: Some(0),
            query: String::new(),
            status: None,
            status_until: None,
            history_ready: false,
            startup_gate,
            settings_revision: 0,
            settings_commit_version: 0,
            recovery_draft: None,
            retention_pending: None,
            draft_estimating: false,
            pending_cleanup: None,
            prune_busy: false,
            storage_error_kind: None,
            notifications,
            feedback_seq: 0,
            feedback_monitor: ([0; 4], 96),
            toast_expected_sequence: None,
            sequence_menu_pending: false,
            probe_busy: false,
            install_probe: None,
            update_outcome: None,
            quicklook_worker: None,
            reconcile_worker: None,
            batch_worker: None,
            batch_request: 0,
            storage_error: None,
            settings_error,
            settings_unsaved: false,
            cleanup_failed: false,
            action_error: None,
            settings_open: false,
            visual_epoch: 0,
            onboarding_open: false,
            sequence: None,
            quicklook: None,
            compose_task: None,
            compose_error: None,
            search_token: Arc::new(AtomicU64::new(0)),
            searches: None,
            hover_images: None,
            searching: false,
            search_failure: None,
            update_status: String::new(),
            update_release: None,
            update_busy: false,
            update_manual_check: false,
            update_error: None,
            next_expiration: None,
            usage_text: String::new(),
            ocr_open: false,
            ocr_id: 0,
            ocr_paste_task: None,
            ocr_copy_task: None,
            ocr_copied_until: None,
            ocr_generation: Arc::new(AtomicU64::new(0)),
            quicklook_token: Arc::new(AtomicU64::new(0)),
            quicklook_copy_task: None,
            quicklook_copied_until: None,
            quicklook_error: None,
            thumbnails: None,
            thumbnail_token: Arc::new(AtomicU64::new(0)),
            row_thumbnails: Rc::default(),
            ocr_text: Rc::from(""),
            ocr_status: String::new(),
            ocr_busy: false,
            ocr_error: None,
            compose_open: false,
            compose_target: None,
            compose_skipped_images: 0,
            thumbnail_anchor: 0,
            compose_entries: Rc::new(Vec::new()),
            compose_order: MergeOrder::Selection,
            compose_separator: Separator::Newline,
            compose_transform: None,
            strings,
        };
        session::start_with_notifications(Arc::clone(&runtime), notify);
        let key_sender = tx.clone();
        platform::panel_keys::install_with_snapshot(tx.clone(), move |event| {
            key_sender.send(UiEvent::FrozenPanelKey(event))
        });
        if let Some(instance) = INSTANCE.get() {
            let tx = tx.clone();
            instance.on_open(move || {
                let _ = tx.send(UiEvent::OpenRequested);
            });
        }
        if let StartupGate::Recovery(reason) = startup_gate {
            app.enter_recovery(reason, context);
        }
        let sender = context.sender();
        let tick_pending = Rc::clone(&app.tick_pending);
        app.ticker = Ticker::new(UI_TICK_INTERVAL, move || {
            if !tick_pending.replace(true) && !sender.send(RootMsg::Tick) {
                tick_pending.set(false);
            }
        });
        if !matches!(
            startup_gate,
            StartupGate::Recovery(RecoveryReason::ReadOnly | RecoveryReason::IncompleteStorage)
        ) {
            app.open_history();
        }
        app
    }

    fn update(&mut self, message: RootMsg, context: &ApplicationContext<Self>) {
        match message {
            RootMsg::Tick => {
                self.tick_pending.set(false);
                if std::mem::take(&mut self.sequence_menu_pending) {
                    self.show_sequence_menu();
                }
                let _ = platform::process::remember_external_foreground();
                if self.panel_open
                    && platform::panel_keys::current(self.panel_generation)
                    && self.panel_hwnd.get() != 0
                {
                    platform::process::enforce_tool_window(self.panel_hwnd.get());
                }
                while let Ok(event) = self.notifications.try_recv() {
                    match event {
                        session::Notification::ListenerFailed => {
                            self.shortcut_feedback(self.strings.session_listener_failed())
                        }
                        session::Notification::ManualPasteExpired(seq)
                            if self.toast_expected_sequence == Some(seq) =>
                        {
                            self.expire_guidance()
                        }
                        _ => {}
                    }
                }
                if self.toast_expected_sequence.is_some()
                    && (self.toast_expected_sequence != platform::clipboard::sequence()
                        || self
                            .status_until
                            .is_none_or(|deadline| deadline <= now_millis()))
                {
                    self.expire_guidance();
                }
                while let Ok(event) = self.rx.try_recv() {
                    self.handle_event(event, context);
                }
                if self
                    .opening_capture
                    .is_some_and(|(_, deadline)| Instant::now() >= deadline)
                {
                    self.opening_capture = None;
                    self.start_search();
                }
                let settings = self.settings();
                if self.ready()
                    && settings.paused
                    && settings
                        .pause_until_ms
                        .is_some_and(|until| now_millis() >= until)
                {
                    self.set_pause(false, None);
                }
                if self
                    .ocr_copied_until
                    .is_some_and(|until| now_millis() >= until)
                {
                    self.ocr_copied_until = None;
                }
                if self
                    .quicklook_copied_until
                    .is_some_and(|until| now_millis() >= until)
                {
                    self.quicklook_copied_until = None;
                }
                if self.ready()
                    && self
                        .next_expiration
                        .is_some_and(|deadline| deadline <= now_millis())
                {
                    self.prune_history();
                }
                self.check_for_updates(false);
                self.check_sequence();
                // Check panel deactivation before scheduling a hover window so a
                // single tick never requests `show_window("hover")` and then
                // closes the panel (removing the hover declaration).
                if self.panel_open && self.panel_hwnd.get() != 0 {
                    if !platform::panel_keys::current(self.panel_generation)
                        || !platform::process::visible(self.panel_hwnd.get())
                    {
                        self.dismiss_panel();
                    } else if self.interactive_own() {
                        self.panel_focus_seen = true;
                    } else if platform::panel_keys::ready_for().is_some_and(|age| {
                        age >= Duration::from_millis(if self.panel_focus_seen { 150 } else { 600 })
                    }) && !platform::process::menu_active()
                    {
                        self.dismiss_panel();
                    }
                }
                let foreground = platform::process::foreground_hwnd();
                if self.panel_open
                    && self.quicklook.is_none()
                    && foreground != 0
                    && (foreground == self.panel_hwnd.get() || foreground == self.hover_hwnd.get())
                {
                    self.poll_hover();
                    let hover_hwnd = self.hover_hwnd.get();
                    if self.hover.is_some()
                        && hover_hwnd != 0
                        && platform::process::foreground_hwnd() == hover_hwnd
                    {
                        platform::process::activate_window(self.panel_hwnd.get());
                    }
                    if let (Some((id, index, row_top)), Some(due)) =
                        (self.hover_target, self.hover_due)
                        && now_millis() >= due
                        && self.rows.get(index).is_some_and(|row| row.summary.id == id)
                    {
                        let opening = self.hover.is_none();
                        self.show_hover(index, row_top);
                        if opening {
                            context.show_window("hover");
                        }
                    } else if let Some(due) = self.hover_leave_at
                        && now_millis() >= due
                    {
                        let inside = self.hover_hwnd.get() != 0
                            && platform::process::cursor_point().is_some_and(|(x, y)| {
                                platform::process::point_in_window(self.hover_hwnd.get(), x, y)
                            });
                        if inside {
                            self.hover_leave_at = Some(now_millis() + 120);
                        } else {
                            self.close_hover();
                        }
                    }
                } else if self.hover.is_some() || self.hover_target.is_some() {
                    self.close_hover();
                }
            }
            RootMsg::TogglePanel => self.toggle_panel(context, true),
            RootMsg::Panel(_) if !self.panel_open => return,
            RootMsg::Panel(ref event)
                if !event.is_current(
                    self.panel_generation,
                    self.list_generation,
                    &self.rows,
                    self.checked_generation,
                    &self.checked_ids,
                ) =>
            {
                if matches!(
                    event,
                    PanelEvent::Sequence(_)
                        | PanelEvent::Compose(_)
                        | PanelEvent::ClearSelection(_)
                ) {
                    self.batch_feedback = Some(self.strings.selection_changed().into());
                }
                return;
            }
            RootMsg::Panel(event) => match event {
                PanelEvent::SetLiteralSearch(enabled) => self.set_literal(enabled),
                PanelEvent::Viewport(first) => {
                    // The saved row position is stale even after a sub-row scroll.
                    self.close_hover();
                    if first != self.thumbnail_anchor {
                        self.thumbnail_anchor = first;
                        self.request_thumbnails();
                    }
                }
                PanelEvent::RetrySearch => {
                    self.start_search();
                    self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
                }
                PanelEvent::Query(query) => {
                    if query != self.query || self.search_failure.is_some() {
                        self.query = query;
                        self.start_search();
                    } else if !self.searching {
                        // A coalesced edit can return to the committed query.
                        self.list_generation += 1;
                    }
                }
                PanelEvent::Select(target) | PanelEvent::Navigate(target) => {
                    let index = target.index;
                    if matches!(event, PanelEvent::Navigate(_)) {
                        self.navigation_serial = self.navigation_serial.wrapping_add(1);
                    }
                    self.selected = Some(index);
                    self.close_hover();
                    if self.quicklook.is_some() {
                        self.open_quicklook(index, context, false);
                    }
                }
                PanelEvent::Toggle(target) => self.toggle_checked(target.index),
                PanelEvent::ToggleFilters => {
                    self.filters_open = !self.filters_open;
                    self.close_hover();
                }
                PanelEvent::SetFilter(filter) => self.apply_filter(&filter),
                PanelEvent::Sequence(_) => self.start_sequence(context),
                PanelEvent::Compose(_) => self.open_compose(context),
                PanelEvent::ClearSelection(_) => {
                    self.checked.clear();
                    self.checked_changed();
                    self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
                }
                PanelEvent::Paste(target, plain) => self.paste(target.index, plain, false, context),
                PanelEvent::Escape => self.escape_panel(context),
                PanelEvent::Settings => {
                    self.close_panel(true);
                    self.show_settings(context);
                }
                PanelEvent::Filters => {
                    self.filters_open = !self.filters_open;
                    self.close_hover();
                }
                PanelEvent::OpenActions(_) => self.open_actions(context),
                PanelEvent::Action(_, key) => {
                    self.handle_action_key(&key, context);
                    if self.panel_open
                        && self.details.is_none()
                        && !self.ocr_open
                        && !key.ends_with(":actions")
                        && !key.ends_with(":ocr")
                    {
                        self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
                    }
                }
                PanelEvent::CloseHover => self.close_hover(),
                PanelEvent::RowContext(target) => {
                    self.selected = Some(target.index);
                    self.close_hover();
                }
                PanelEvent::RowHover(target, row_top) => {
                    if self.details.is_none() && !platform::process::menu_active() {
                        self.hover_enter(target.index, row_top);
                    }
                }
                PanelEvent::RowLeave(target) => self.hover_leave(target.index),
                PanelEvent::CloseDetails => {
                    self.clear_details();
                    self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
                }
                PanelEvent::QuickLook(target) => self.toggle_quicklook(target.index, context),
                PanelEvent::QuickLookHover {
                    sync_pointed_row_id,
                    ..
                } => {
                    let pointed = sync_pointed_row_id
                        .filter(|_| !self.settings().hide_previews)
                        .and_then(|id| self.rows.iter().position(|row| row.summary.id == id));
                    if let Some(index) = pointed.or(self.selected) {
                        self.selected = Some(index);
                        self.toggle_quicklook(index, context);
                    }
                }
                PanelEvent::Delete(target) => self.delete(target.index),
            },
            RootMsg::Tray(key) => self.tray(key, context),
            RootMsg::OpenDataDir => platform::storage::open_data_dir(),
            RootMsg::RetrySettings => self.retry_settings(),
            RootMsg::RetryHistory => self.retry_history(),
            RootMsg::SaveRecoveredSettings => {
                if matches!(
                    self.startup_gate,
                    StartupGate::Recovery(
                        RecoveryReason::MissingSettings
                            | RecoveryReason::DamagedSettings
                            | RecoveryReason::Retention
                    )
                ) && let Some(draft) = self.recovery_draft.clone()
                {
                    self.estimate_retention(draft);
                }
            }
            RootMsg::ReloadSettings => self.reload_settings(),
            RootMsg::RebuildHistory => self.rebuild_history(),
            RootMsg::CleanupSource(source) => self.offer_excluded_cleanup(&source),
            RootMsg::CloseSettings => self.settings_open = false,
            RootMsg::CloseQuickLook => {
                if self.quicklook.is_none() {
                    return;
                }
                let refocus = self.quicklook_hwnd.get() != 0
                    && platform::process::foreground_hwnd() == self.quicklook_hwnd.get();
                self.close_quicklook();
                if refocus && self.panel_open {
                    platform::process::activate_window(self.panel_hwnd.get());
                    self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
                }
            }
            RootMsg::QuickLookNavigate(delta) => {
                if let Some(id) = self.quicklook.as_ref().map(|q| q.id)
                    && !self.rows.is_empty()
                {
                    let current = self.selected.unwrap_or(0) as i32;
                    let next = (current + delta).clamp(0, (self.rows.len() - 1) as i32) as usize;
                    if self.selected != Some(next) || self.rows[next].summary.id != id {
                        self.navigation_serial = self.navigation_serial.wrapping_add(1);
                        self.selected = Some(next);
                        self.open_quicklook(next, context, false);
                    }
                }
            }
            RootMsg::QuickLookCopy(id) | RootMsg::QuickLookPaste(id) => {
                if self.quicklook.as_ref().is_some_and(|state| state.id == id) {
                    self.replay_entry(id, false, matches!(message, RootMsg::QuickLookCopy(_)));
                }
            }
            RootMsg::QuickLookCopyImage((id, rect)) => {
                self.export_selection(id, false, Selection::Image(rect))
            }
            RootMsg::QuickLookPasteImage((id, rect)) => {
                self.export_selection(id, true, Selection::Image(rect))
            }
            RootMsg::ExportSlice(action) => {
                self.export_selection(action.id, action.paste, Selection::Slice(action.slice))
            }
            RootMsg::QuickLookOcr((id, selection)) => {
                if self.quicklook.as_ref().is_none_or(|state| state.id != id) {
                    return;
                }
                self.start_ocr(id, selection, context);
            }
            RootMsg::ComposeOrder(order) => {
                if self.compose_order != order {
                    self.reset_compose_submission();
                    self.compose_order = order;
                }
            }
            RootMsg::ComposeSeparator(separator) => {
                if self.compose_separator != separator {
                    self.reset_compose_submission();
                    self.compose_separator = separator;
                }
            }
            RootMsg::ComposeTransform(transform) => {
                if self.compose_transform != transform {
                    self.reset_compose_submission();
                    self.compose_transform = transform;
                }
            }
            RootMsg::ComposeSubmit((origin, request)) => {
                if self.compose_open && self.compose_task.is_none() {
                    self.compose_error = None;
                    self.submit_compose(origin, request);
                    if self.compose_task.is_none() {
                        self.compose_error.clone_from(&self.action_error);
                    }
                }
            }
            RootMsg::CloseCompose => {
                if self.compose_open {
                    self.cancel_compose();
                }
            }
            RootMsg::CloseOcr => {
                if !self.ocr_open {
                    return;
                }
                let refocus = self.ocr_hwnd.get() != 0
                    && platform::process::foreground_hwnd() == self.ocr_hwnd.get();
                self.close_ocr(true);
                if refocus && self.quicklook.is_some() {
                    platform::process::activate_window(self.quicklook_hwnd.get());
                } else if refocus && self.panel_open {
                    platform::process::activate_window(self.panel_hwnd.get());
                    self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
                }
            }
            RootMsg::OcrCopy(text) => {
                if self.ocr_open && !self.ocr_busy && self.ocr_copy_task.is_none() {
                    self.ocr_error = None;
                    self.ocr_copied_until = None;
                    match self.copy_ocr(text) {
                        Some(serial) => self.ocr_copy_task = Some(serial),
                        None => {
                            self.ocr_error = Some(self.strings.copy_failed().to_owned());
                        }
                    }
                }
            }
            RootMsg::OcrPaste(text) => {
                if !self.ocr_open || self.ocr_busy {
                    return;
                }
                if let Some(task) = self.ocr_copy_task.take() {
                    self.cancel_text_paste(task);
                }
                self.ocr_error = None;
                self.ocr_copied_until = None;
                self.paste_ocr(text);
                if self.ocr_paste_task.is_none() {
                    self.ocr_error.clone_from(&self.action_error);
                }
            }
            RootMsg::SettingsChanged(base, next) => {
                let latest = self
                    .recovery_draft
                    .clone()
                    .unwrap_or_else(|| self.settings());
                self.save_settings(merge_settings(latest, &base, *next));
            }
            RootMsg::ClearHistory => self.clear_all(),
            RootMsg::CheckUpdates => self.check_for_updates(true),
            RootMsg::InstallUpdate => {
                if self.update_busy {
                    if platform::update::cancel_install() {
                        self.update_status = self
                            .strings
                            .t("正在取消更新…", "Cancelling update…")
                            .to_string();
                    }
                    return;
                }
                let Some(release) = self.update_release.clone() else {
                    return;
                };
                if !self.ready() || self.update_state() != UpdateUiState::Installable {
                    return;
                }
                self.update_error = None;
                self.update_manual_check = true;
                self.update_busy = true;
                self.update_status = self
                    .strings
                    .t("正在下载更新…", "Downloading update…")
                    .to_string();
                platform::update::spawn_install(Arc::clone(&self.runtime), release);
            }
            RootMsg::RepairUninstaller => {
                if self.update_busy {
                    if platform::update::cancel_install() {
                        self.update_status = self
                            .strings
                            .t("正在取消更新…", "Cancelling update…")
                            .to_string();
                    }
                    return;
                }
                let can_repair = self.ready()
                    && self.install_probe.as_ref().is_some_and(|probe| {
                        probe.legacy_uninstaller
                            && probe.mode == update::UpdateMode::Automatic
                    });
                if !can_repair {
                    return;
                }
                self.update_error = None;
                self.update_manual_check = true;
                self.update_busy = true;
                self.update_status = self
                    .strings
                    .t("正在下载更新…", "Downloading update…")
                    .to_string();
                platform::update::spawn_repair_uninstaller(Arc::clone(&self.runtime));
            }
            RootMsg::OnboardingDone(outcome) => {
                if !self.onboarding_open || !self.ready() {
                    return;
                }
                self.onboarding_open = false;
                self.save_settings(onboarding_result(self.settings(), outcome));
            }
        }
        // Let compose and OCR read their errors before moving a visible paste failure to the footer.
        refresh_status(
            self.strings,
            self.panel_open,
            &mut self.action_error,
            &mut self.status,
            &mut self.status_until,
            now_millis(),
        );
        if !self.panel_open && self.sequence.is_none() && !self.rows.is_empty() {
            self.rows = Rc::default();
        }
        let interval =
            if self.panel_open || self.sequence.is_some() || self.toast_expected_sequence.is_some()
            {
                UI_TICK_INTERVAL
            } else {
                let now = now_millis();
                let settings = self.settings();
                let update = if self.update_busy || !self.ready() {
                    None
                } else {
                    update_deadline(&settings, now)
                };
                idle_interval(
                    now,
                    [
                        self.status_until
                            .into_iter()
                            .chain(self.ocr_copied_until)
                            .chain(self.quicklook_copied_until)
                            .min(),
                        self.next_expiration.filter(|_| self.ready() && !self.prune_busy),
                        settings
                            .pause_until_ms
                            .filter(|_| self.ready() && settings.paused),
                        update,
                    ],
                )
            };
        let can_undo = self.can_undo();
        if self.last_can_undo && !can_undo {
            self.runtime.wake_checkpoint();
        }
        self.last_can_undo = can_undo;
        let interval = if can_undo {
            interval.min(Duration::from_millis(250))
        } else {
            interval
        };
        if let Some(ticker) = &mut self.ticker {
            ticker.set_interval(interval);
        }
    }

    fn view(&self, _input: &bool, context: &ApplicationViewContext<Self>) -> ApplicationView {
        let icon = icon_path();
        let strings = self.strings;
        let settings = self.settings();
        let paused = settings.paused;
        let pause_label = if paused {
            strings.resume()
        } else {
            strings.pause()
        };
        let settings_label = self
            .update_release
            .as_ref()
            .map(|release| strings.settings_with_update(&release.version.to_string()))
            .unwrap_or_else(|| strings.settings().to_owned());
        let skip_armed = self.skip_armed();
        let error = self.pending_error();
        let inactive_shortcuts = self.hotkeys.inactive(&settings.shortcuts);
        let hotkey_warning = Shortcut::ALL
            .into_iter()
            .find(|action| inactive_shortcuts[*action as usize])
            .map(|action| {
                format!(
                    "{} · {}",
                    strings.shortcut_value(&settings.shortcuts, action),
                    strings.hotkey_inactive()
                )
            });
        let available = self.recording_block().is_none();
        let item = |key: &'static str, label: String, enabled: bool| {
            if enabled {
                MenuItem::item(key, label)
            } else {
                MenuItem::disabled(key, label)
            }
        };
        let mut items = vec![
            MenuItem::item("open", strings.open_history()),
            MenuItem::item(
                "previews",
                if settings.hide_previews {
                    strings.t("显示预览", "Show Previews")
                } else {
                    strings.t("隐藏预览", "Hide Previews")
                },
            ),
            MenuItem::separator("sep1"),
            item("pause", pause_label.into(), available),
            item("pause5", strings.pause_for(5), available),
            item("pause15", strings.pause_for(15), available),
            item("pause60", strings.pause_for(60), available),
            item(
                "skip",
                if skip_armed {
                    strings.t("取消跳过下次复制", "Cancel Skip Next Copy")
                } else {
                    strings.skip_next()
                }
                .into(),
                available && !paused,
            ),
            MenuItem::separator("sep2"),
            MenuItem::item("settings", settings_label),
            MenuItem::separator("sep3"),
            MenuItem::item("clearHour", strings.clear_hour()),
            MenuItem::item("clearToday", strings.clear_today()),
            MenuItem::item("clearAll", strings.clear_all()),
            MenuItem::separator("sep4"),
            MenuItem::item("quit", strings.quit()),
        ];
        if let Some(warning) = &hotkey_warning {
            items.insert(
                0,
                MenuItem::item(
                    "hotkeySettings",
                    format!("{warning} · {}", strings.settings()),
                ),
            );
        }
        if let Some(detail) = &self.storage_error {
            items.insert(
                0,
                MenuItem::item(
                    "retryHistory",
                    format!("{detail} · {}", strings.retry_history()),
                ),
            );
        }
        let can_undo = self.can_undo();
        if let Some(text) = &error {
            let label = if self.settings_unsaved || self.cleanup_failed {
                Some(strings.retry())
            } else if !self.runtime.session_listener_failed.load(Ordering::Acquire) {
                Some(strings.t("知道了", "Dismiss"))
            } else {
                None
            };
            items.insert(
                0,
                match label {
                    Some(label) => MenuItem::item("recover", format!("{text} · {label}")),
                    None => MenuItem::disabled("recover", text.clone()),
                },
            );
        }
        if can_undo {
            items.insert(
                1,
                MenuItem::item("undo_delete", strings.t("撤销删除", "Undo Delete")),
            );
        }
        let menu = Menu::new(items, context.callback(RootMsg::Tray));
        let tooltip = if let Some(text) = self
            .status
            .as_deref()
            .filter(|_| !self.panel_open && !self.sequence_menu_pending)
        {
            format!("Clipmini — {text}")
        } else if let Some(text) = self.storage_error.as_ref().or(error.as_ref()) {
            format!("Clipmini — {text}")
        } else if let Some(reason) = self.recording_block() {
            format!("Clipmini — {reason}")
        } else if let Some(warning) = &hotkey_warning {
            format!("Clipmini — {warning}")
        } else if paused {
            format!("Clipmini — {}", strings.paused())
        } else if skip_armed {
            format!("Clipmini — {}", strings.skip_armed())
        } else {
            "Clipmini".to_owned()
        };
        let tray = NotifyIcon::new(icon)
            .tooltip(sanitize_tray_tooltip(&tooltip))
            .on_activate(context.callback(|_: ScreenPoint| RootMsg::TogglePanel))
            .menu(menu);
        let mut view = ApplicationView::new().notify_icon("tray", tray);
        if self.panel_open {
            view = view.window::<Panel>("panel", self.panel_input(&settings, can_undo, context));
        }
        if self.settings_open {
            let settings = self.recovery_draft.clone().unwrap_or(settings);
            view = view.window::<ui::settings::SettingsWindow>(
                "settings",
                ui::settings::SettingsInput {
                    recovery: self.startup_gate.reason(),
                    settings_revision: self.settings_revision,
                    editable: self.settings_editable(),
                    retention_busy: self.retention_pending.is_some() || self.draft_estimating,
                    on_reload_settings: context.callback(|_| RootMsg::ReloadSettings),
                    on_rebuild_history: context.callback(|_| RootMsg::RebuildHistory),
                    load_error: self.settings_error.clone(),
                    storage_error: self.storage_error.clone(),
                    on_retry_history: context.callback(|_| RootMsg::RetryHistory),
                    inactive_shortcuts,
                    action_error: self.pending_error(),
                    retryable: self.settings_unsaved || self.cleanup_failed,
                    on_retry: context.callback(|_| RootMsg::RetrySettings),
                    on_recover: context.callback(|_| RootMsg::SaveRecoveredSettings),
                    settings,
                    strings,
                    on_event: context
                        .callback(|(base, next)| RootMsg::SettingsChanged(base, next)),
                    on_cleanup_source: context.callback(RootMsg::CleanupSource),
                    on_close: context.callback(|_| RootMsg::CloseSettings),
                    on_open_dir: context.callback(|_| RootMsg::OpenDataDir),
                    on_clear: context.callback(|_| RootMsg::ClearHistory),
                    on_check_updates: context.callback(|_| RootMsg::CheckUpdates),
                    on_install_update: context.callback(|_| RootMsg::InstallUpdate),
                    on_repair_uninstaller: context.callback(|_| RootMsg::RepairUninstaller),
                    update_state: self.update_state(),
                    update_release: self.update_release.clone(),
                    legacy_uninstaller: self
                        .install_probe
                        .as_ref()
                        .is_some_and(|probe| probe.legacy_uninstaller),
                    can_repair_uninstaller: self.ready()
                        && self.install_probe.as_ref().is_some_and(|probe| {
                            probe.legacy_uninstaller
                                && probe.mode == update::UpdateMode::Automatic
                        }),
                    can_cancel_install: platform::update::can_cancel_install(),
                    update_status: self.update_status.clone(),
                    usage: if self.storage_error.is_some() {
                        strings.storage_unavailable().to_owned()
                    } else if self.usage_text.is_empty() {
                        self.strings.t("正在统计…", "Calculating…").to_string()
                    } else {
                        self.usage_text.clone()
                    },
                },
            );
        }
        if self.onboarding_open {
            view = view.window::<ui::onboarding::OnboardingWindow<OnboardingOutcome>>(
                "onboarding",
                ui::onboarding::OnboardingInput {
                    strings,
                    on_done: context.callback(RootMsg::OnboardingDone),
                    visual_epoch: self.visual_epoch,
                },
            );
        }
        if self.compose_open
            && let Some(history) = self.runtime.history()
        {
            view = view.window::<ui::compose::ComposeWindow>(
                "compose",
                ui::compose::ComposeInput {
                    entries: Rc::clone(&self.compose_entries),
                    history,
                    skipped_images: self.compose_skipped_images,
                    order: self.compose_order,
                    separator: self.compose_separator.clone(),
                    transform: self.compose_transform,
                    error: self.compose_error.clone(),
                    submitting: self.compose_task.is_some(),
                    strings,
                    on_order: context.callback(RootMsg::ComposeOrder),
                    on_separator: context.callback(RootMsg::ComposeSeparator),
                    on_transform: context.callback(RootMsg::ComposeTransform),
                    on_submit: context.callback(RootMsg::ComposeSubmit),
                    on_cancel: context.callback(|_| RootMsg::CloseCompose),
                    visual_epoch: self.visual_epoch,
                },
            );
        }
        if self.ocr_open {
            view = view.window::<ui::ocr::OcrWindow>(
                "ocr",
                ui::ocr::OcrInput {
                    text: Rc::clone(&self.ocr_text),
                    status: if self.ocr_copied_until.is_some() {
                        strings.copied().to_owned()
                    } else {
                        self.ocr_status.clone()
                    },
                    busy: self.ocr_busy,
                    error: self.ocr_error.clone(),
                    position: self.ocr_position,
                    hwnd: Rc::clone(&self.ocr_hwnd),
                    strings,
                    on_copy: context.callback(RootMsg::OcrCopy),
                    on_paste: context.callback(RootMsg::OcrPaste),
                    on_close: context.callback(|_| RootMsg::CloseOcr),
                    visual_epoch: self.visual_epoch,
                },
            );
        }
        if let Some(hover) = &self.hover {
            view = view.window::<ui::hover::HoverWindow>(
                "hover",
                ui::hover::HoverInput {
                    id: hover.id,
                    kind: hover.kind,
                    summary: hover.summary.clone(),
                    excerpt: hover.excerpt,
                    image: hover.image.clone(),
                    image_size: hover.image_size,
                    image_display: hover.image_display,
                    loaded: hover.loaded,
                    scale: hover.scale,
                    width: hover.width,
                    height: hover.height,
                    position: hover.position,
                    indicator_side: hover.indicator_side,
                    hwnd: Rc::clone(&self.hover_hwnd),
                    strings,
                    visual_epoch: self.visual_epoch,
                },
            );
        }
        if let Some(quicklook) = &self.quicklook {
            view = view.window::<ui::quicklook::QuickLookWindow>(
                "quicklook",
                ui::quicklook::QuickLookInput {
                    id: quicklook.id,
                    loaded: quicklook.loaded,
                    preview: Rc::clone(&quicklook.preview),
                    doc: quicklook.doc.clone(),
                    grid: quicklook.grid.clone(),
                    title: quicklook.title.clone(),
                    strings,
                    position: quicklook.position,
                    size: quicklook.size,
                    hwnd: Rc::clone(&self.quicklook_hwnd),
                    on_close: context.callback(|_| RootMsg::CloseQuickLook),
                    on_copy: context.callback(RootMsg::QuickLookCopy),
                    on_copy_image_selection: context.callback(RootMsg::QuickLookCopyImage),
                    on_paste_image: context.callback(RootMsg::QuickLookPasteImage),
                    on_export_slice: context.callback(RootMsg::ExportSlice),
                    on_paste: context.callback(RootMsg::QuickLookPaste),

                    on_ocr: context.callback(RootMsg::QuickLookOcr),
                    on_navigate: context.callback(RootMsg::QuickLookNavigate),
                    feedback: if let Some(error) = &self.quicklook_error {
                        Some((error.clone(), true))
                    } else if self.quicklook_copied_until.is_some() {
                        Some((strings.copied().to_owned(), false))
                    } else {
                        None
                    },
                    visual_epoch: self.visual_epoch,
                },
            );
        }
        view
    }
}

fn toast_dark_theme(theme: config::AppTheme) -> bool {
    match theme {
        config::AppTheme::Dark => true,
        config::AppTheme::Light => false,
        config::AppTheme::System => system_prefers_dark(),
    }
}

fn system_prefers_dark() -> bool {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::core::w;
    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    if status == ERROR_SUCCESS {
        value == 0
    } else {
        true
    }
}

fn fit_panel(work: [i32; 4], dpi: u32, scale: f64, height: f64, filter_height: f64) -> (f64, f64) {
    let logical = 96.0 / dpi.max(96) as f64;
    let available_width = f64::from((work[2] - 16).max(1)) * logical;
    let available_height = f64::from((work[3] - 16).max(1)) * logical;
    let fixed = panel_fixed_height(filter_height);
    let scale = scale
        .min(available_width / PANEL_WIDTH)
        .min(available_height / (fixed + ROW_HEIGHT));
    let rows = ((available_height / scale - fixed) / ROW_HEIGHT)
        .floor()
        .max(1.0);
    (scale, height.min(fixed + rows * ROW_HEIGHT))
}

fn update_deadline(settings: &Settings, now: i64) -> Option<i64> {
    if !settings.auto_check_updates {
        return None;
    }
    // After a wall-clock correction a saved time may be in the future.
    Some(match settings.last_update_check_ms {
        Some(last) if last <= now => last.saturating_add(86_400_000),
        _ => now,
    })
}

fn idle_interval(now: i64, deadlines: [Option<i64>; 4]) -> Duration {
    let next = deadlines.into_iter().flatten().min();
    let millis = next.map_or(60_000, |deadline| {
        deadline.saturating_sub(now).clamp(10, 60_000)
    });
    Duration::from_millis(millis as u64)
}

fn sanitize_tray_tooltip(text: &str) -> String {
    let mut result = String::new();
    let mut units = 0;
    for ch in text.chars().filter(|ch| !ch.is_control()) {
        if units + ch.len_utf16() > 127 {
            if units == 127 {
                result.pop();
            }
            result.push('…');
            break;
        }
        units += ch.len_utf16();
        result.push(ch);
    }
    result
}

fn quicklook_size(work: [i32; 4], dpi: u32, image: bool) -> (f64, f64) {
    let logical = 96.0 / f64::from(dpi);
    let dimension = |pixels: i32, normal: f64| {
        let available = f64::from(pixels - 16) * logical;
        if image {
            (available * 0.88).max(normal).min(available)
        } else {
            normal.min(available)
        }
    };
    (
        dimension(work[2], QUICKLOOK_WIDTH),
        dimension(work[3], QUICKLOOK_HEIGHT),
    )
}

fn hover_top(
    panel_top: i32,
    row_top: f64,
    dpi_scale: f64,
    panel_scale: f64,
    min_y: i32,
    max_y: i32,
) -> i32 {
    // The measured row already includes panel zoom. Only the inset needs it.
    let row = (row_top * dpi_scale).round() as i32;
    let inset = (8.0 * panel_scale * dpi_scale).round() as i32;
    (panel_top + row + inset).clamp(min_y, max_y)
}

fn hover_image_metrics(
    (width, height): (u32, u32),
    scale: f64,
    work: [i32; 4],
    dpi: u32,
    panel: Option<[i32; 4]>,
) -> (f64, f64, (f64, f64)) {
    let density = f64::from(dpi) / 96.0;
    let available = f64::from(work[2] - 16) / density;
    let min_width = (HOVER_MIN_WIDTH * scale).min(available);
    let side = panel.map_or(available, |[left, _, right, _]| {
        let space = (left - work[0]).max(work[0] + work[2] - right);
        f64::from(space - 8 - (10.0 * density).round() as i32) / density
    });
    // Reserve both the card and the image strokes.
    let inset = 2.0 * HOVER_PADDING * scale + 4.0;
    let chrome = inset + (HOVER_HEADER_HEIGHT + HOVER_HEADER_GAP) * scale;
    let max_width = (HOVER_IMAGE_WIDTH * scale)
        .min(side.max(min_width))
        .min(available)
        - inset;
    let max_height = (HOVER_IMAGE_HEIGHT * scale).min(f64::from(work[3] - 16) / density - chrome);
    let fit = (max_width.max(1.0) / f64::from(width))
        .min(max_height.max(1.0) / f64::from(height))
        .min(2.0);
    let display = (f64::from(width) * fit, f64::from(height) * fit);
    (
        (display.0 + inset).max(min_width),
        display.1 + chrome,
        display,
    )
}

fn hover_text_metrics(text: &str, excerpt: bool, scale: f64) -> (f64, f64) {
    let pad = HOVER_PADDING * scale;
    let header = HOVER_HEADER_HEIGHT * scale;
    let gap = HOVER_HEADER_GAP * scale;
    let font = 13.0 * scale;
    let measure = |ch: char| if ch.is_ascii() { font * 0.56 } else { font };
    let max_content = (HOVER_WIDTH * scale - 2.0 * pad).max(40.0);
    let min_content = (HOVER_MIN_WIDTH * scale - 2.0 * pad).max(40.0);
    let mut longest = 0.0f64;
    for line in text.lines() {
        let width: f64 = line.chars().map(measure).sum();
        longest = longest.max(width);
    }
    let content_width = (longest + 1.0).clamp(min_content, max_content);
    let width = content_width + 2.0 * pad;
    let mut lines = 0usize;
    let mut saw_line = false;
    for line in text.lines() {
        saw_line = true;
        lines += 1;
        let mut current = 0.0;
        for ch in line.chars() {
            let advance = measure(ch);
            if current > 0.0 && current + advance > content_width {
                lines += 1;
                current = advance;
            } else {
                current += advance;
            }
        }
    }
    if !saw_line {
        lines = 1;
    }
    let row_height = 19.0 * scale;
    let body_height = lines.max(1) as f64 * row_height;
    let note_height = if excerpt { gap + 15.0 * scale } else { 0.0 };
    let chrome = 2.0 * pad + header + gap;
    let max_height = HOVER_TEXT_HEIGHT * scale;
    (
        width,
        (chrome + body_height + note_height).min(max_height.max(chrome + row_height)),
    )
}

fn search_snapshot(
    history: &clipmini::History,
    key: &SearchRequestKey,
    refresh: bool,
    cached: &[String],
    current: impl Fn() -> bool,
) -> clipmini::Result<Option<HistorySnapshot<SearchResult>>> {
    let mut sources = None;
    if !filters::has_active_query_or_filters(&key.query, &key.filters) {
        history
            .summaries_snapshot(SNAPSHOT_LIMIT, key.max_id)
            .map(|snapshot| {
                Some(HistorySnapshot {
                    bound: snapshot.bound,
                    sources: snapshot
                        .sources
                        .map(|raw| process::normalize_source_candidates(&raw)),
                    rows: snapshot
                        .rows
                        .into_iter()
                        .map(|summary| SearchResult { summary, hit: None })
                        .collect(),
                })
            })
    } else {
        let now = now_millis();
        match history.search_in_snapshot(
            SNAPSHOT_LIMIT,
            key.max_id,
            refresh,
            |raw| {
                sources = raw.map(process::normalize_source_candidates);
                let (text, filters) = if key.literal_search {
                    (key.query.clone(), key.filters.clone())
                } else {
                    Filters::parse_query_with_sources(
                        &key.query,
                        sources.as_deref().unwrap_or(cached),
                    )
                };
                let compiled = filters.compile(now);
                (text, move |entry: &clipmini::EntrySummary| {
                    compiled.matches(entry)
                })
            },
            Some(&mut |source| {
                process::app_name(std::path::Path::new(source)).or_else(|| Some(source.to_owned()))
            }),
            current,
        ) {
            Ok(Some(mut snapshot)) => {
                snapshot.sources = sources;
                Ok(Some(snapshot))
            }
            Ok(None) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn build_preview(
    capture: clipmini::Capture,
    kind: RowKind,
    strings: Strings,
    cancel: impl Fn() -> bool,
) -> Option<QuickLookPayload> {
    if kind == RowKind::Image {
        let png = capture
            .representations
            .iter()
            .find(|r| r.uti == clipmini::UTI_PNG)?;
        return Some(
            platform::image::preview_png(&png.data)
                .map(|bytes| QuickLookPayload::Image(EncodedImage::new(bytes)))
                .unwrap_or_else(|| {
                    QuickLookPayload::Failed(
                        strings
                            .t("图片过大，无法预览", "Image is too large to preview")
                            .into(),
                    )
                }),
        );
    }
    let text = match platform::formats::preview_text(capture) {
        RichTextExtract::Text(text) => text,
        result => {
            return Some(QuickLookPayload::Failed(
                strings.rich_text_failure(&result)?.into(),
            ));
        }
    };
    if cancel() {
        return None;
    }
    let doc = Arc::new(TextDocument::build(text, &cancel)?);
    let grid = GridIndex::build(doc.clone(), &cancel).map(Arc::new);
    Some(QuickLookPayload::Document {
        doc,
        grid,
        table: kind == RowKind::Table,
    })
}

fn compose_report(
    runtime: &Runtime,
    task: PasteTask,
    request: ComposeRequest,
    target: Option<&config::TargetSnapshot>,
) -> platform::paste::ReplayReport {
    let result = runtime
        .history()
        .ok_or(ComposeError::Unreadable)
        .and_then(|history| request.load(&history, false, || !task.current(runtime)));
    match result {
        Ok(output) => platform::paste::write_text_report(runtime, &output.text, target, task),
        Err(error) => platform::paste::ReplayReport {
            outcome: if error == ComposeError::Cancelled {
                PasteOutcome::CancelStale
            } else {
                PasteOutcome::Failed
            },
            written_sequence: None,
        },
    }
}

fn compose_preflight(
    history: &clipmini::History,
    items: Vec<CheckedItem>,
    ids: &[i64],
) -> Result<Vec<ComposeEntry>, ComposeError> {
    if !history
        .contains_all(ids)
        .map_err(|_| ComposeError::Unreadable)?
    {
        return Err(ComposeError::Missing);
    }
    let mut entries = Vec::new();
    for mut item in items {
        if item.kind == RowKind::Image {
            continue;
        }
        if item.kind == RowKind::Rich && !item.has_text {
            let capture = history
                .load(item.id)
                .map_err(|_| ComposeError::Unreadable)?
                .ok_or(ComposeError::Missing)?;
            match capture_text_result(&capture) {
                RichTextExtract::Text(text) if !text.is_empty() => {
                    item.summary = text.trim_start().chars().take(SUMMARY_MAX_CHARS).collect();
                }
                RichTextExtract::TooLarge => return Err(ComposeError::TooLarge),
                RichTextExtract::Malformed => return Err(ComposeError::Unreadable),
                _ => continue,
            }
        }
        entries.push(ComposeEntry {
            id: item.id,
            text: item.summary,
            copied_at: item.created_at,
        });
    }
    if entries.len() < 2 {
        return Err(ComposeError::NoExtractableText);
    }
    Ok(entries)
}

fn format_size(bytes: usize) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

fn format_name(uti: &str, strings: Strings) -> String {
    use clipmini::*;
    match uti {
        UTI_UTF8_PLAIN_TEXT => strings.t("纯文本（UTF-8）", "Plain text (UTF-8)"),
        UTI_UTF16_PLAIN_TEXT | UTI_UTF16_EXTERNAL_PLAIN_TEXT => {
            strings.t("纯文本（UTF-16）", "Plain text (UTF-16)")
        }
        UTI_PLAIN_TEXT | UTI_NS_STRING_PBOARD_TYPE => strings.t("纯文本", "Plain text"),
        UTI_RTF => strings.t("富文本（RTF）", "Rich text (RTF)"),
        UTI_WINDOWS_CF_HTML | UTI_HTML => "HTML",
        UTI_PNG => strings.t("PNG 图片", "PNG image"),
        UTI_TIFF => strings.t("TIFF 图片", "TIFF image"),
        _ => uti,
    }
    .to_owned()
}

fn details_text(
    capture: &clipmini::Capture,
    source: &str,
    time: &str,
    mode: &str,
    strings: Strings,
) -> String {
    let mut lines = vec![source.to_owned(), time.to_owned(), mode.to_owned()];
    let mut measured = false;
    for rep in &capture.representations {
        lines.push(format!(
            "{} · {}",
            format_name(&rep.uti, strings),
            format_size(rep.data.len())
        ));
        if !measured && clipmini::is_image_uti(&rep.uti) {
            if let Some((width, height)) = platform::image::dimensions(&rep.data) {
                let unit = strings.t("像素", "px");
                lines.push(format!("{width} × {height} {unit}"));
                measured = true;
            }
        } else if !measured && clipmini::is_plain_text_uti(&rep.uti) {
            if let Some(text) = decode_representations(rep) {
                let count = text.chars().count();
                let unit = if strings.zh() {
                    "个字符"
                } else if count == 1 {
                    "character"
                } else {
                    "characters"
                };
                lines.push(format!("{count} {unit}"));
                if let Some(table) = clipmini::table::Table::parse_preserving_bom(&text) {
                    let rows = table.rows();
                    let cols = table.cols();
                    lines.push(if strings.zh() {
                        format!("{rows} 行 × {cols} 列")
                    } else if rows == 1 {
                        format!("1 row × {cols} columns")
                    } else {
                        format!("{rows} rows × {cols} columns")
                    });
                }
            }
            measured = true;
        }
    }
    lines.join("\n")
}

fn decode_representations(rep: &clipmini::Representation) -> Option<String> {
    if clipmini::is_plain_text_uti(&rep.uti) {
        Some(clipmini::model::decode_plain_text(
            clipmini::Representation {
                uti: rep.uti.clone(),
                data: rep.data.clone(),
            },
        ))
    } else {
        None
    }
}

fn digit_row(
    number: u8,
    numbered_ids: &[i64],
    mut visible_ids: impl Iterator<Item = i64>,
) -> Option<usize> {
    let target = *numbered_ids.get(usize::from(number.checked_sub(1)?))?;
    visible_ids.position(|id| id == target)
}

fn is_hotkey_unavailable_message(strings: Strings, text: &str) -> bool {
    text.ends_with(&strings.hotkey_unavailable(""))
}

fn paste_outcome_succeeded(outcome: PasteOutcome) -> bool {
    matches!(
        outcome,
        PasteOutcome::Copied | PasteOutcome::Pasted | PasteOutcome::CopiedElevation
    )
}

fn refresh_status(
    strings: Strings,
    panel_open: bool,
    action_error: &mut Option<String>,
    status: &mut Option<String>,
    status_until: &mut Option<i64>,
    now: i64,
) {
    if panel_open && let Some(message) = take_paste_error(strings, action_error) {
        *status = Some(message);
        *status_until = Some(now + config::PASTE_ERROR_DURATION.as_millis() as i64);
    } else if status_until.is_some_and(|until| now >= until || status.is_none()) {
        *status = None;
        *status_until = None;
    }
}

fn take_paste_error(strings: Strings, action_error: &mut Option<String>) -> Option<String> {
    action_error.take_if(|message| is_paste_message(strings, message))
}

fn clear_paste_error_for_status(strings: Strings, action_error: &mut Option<String>, status: &str) {
    if !is_paste_message(strings, status) {
        take_paste_error(strings, action_error);
    }
}

fn clear_paste_error_for_outcome(
    strings: Strings,
    action_error: &mut Option<String>,
    outcome: PasteOutcome,
) {
    if matches!(outcome, PasteOutcome::Pasted) {
        take_paste_error(strings, action_error);
    }
}

fn row_from_result(result: clipmini::history::SearchResult, strings: Strings) -> RowModel {
    let summary = result.summary;
    RowModel {
        display_title: config::normalize_single_line(&summary.summary),
        source_label: summary
            .source_app
            .as_deref()
            .and_then(|path| platform::process::app_name(std::path::Path::new(path)))
            .or_else(|| summary.source_app.clone())
            .unwrap_or_else(|| strings.source_unknown().to_owned()),
        time_label: relative_time(summary.created_at, strings),
        kind: RowKind::from_entry(&summary),
        hit: result.hit,
        summary,
    }
}

pub(crate) fn icon_path() -> PathBuf {
    static ICON_PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ICON_PATH
        .get_or_init(|| {
            if let Ok(exe) = std::env::current_exe()
                && let Some(dir) = exe.parent()
            {
                let candidate = dir.join("Clipmini.ico");
                if candidate.exists() {
                    return candidate;
                }
            }
            // Portable builds may not carry the loose icon. Write the embedded copy
            // somewhere writable instead of naming the build machine's source tree;
            // NotifyIcon panics when the path it is given cannot be loaded.
            let embedded = include_bytes!("../assets/Clipmini.ico");
            let mut dirs = Vec::new();
            if let Some(dir) = crate::platform::storage::data_dir() {
                dirs.push(dir);
            }
            dirs.push(std::env::temp_dir());
            for dir in dirs {
                if std::fs::create_dir_all(&dir).is_err() {
                    continue;
                }
                let path = dir.join("Clipmini.ico");
                if !path.exists() && std::fs::write(&path, embedded).is_err() {
                    continue;
                }
                if path.exists() {
                    return path;
                }
            }
            std::env::temp_dir().join("Clipmini.ico")
        })
        .clone()
}

fn relative_time(millis: i64, strings: Strings) -> String {
    let now = now_millis();
    let delta = (now - millis).max(0);
    if delta < 60_000 {
        return strings.now().to_owned();
    }
    let minutes = delta / 60_000;
    if minutes < 60 {
        return strings.minutes_ago(minutes);
    }
    let hours = minutes / 60;
    if hours < 24 {
        return strings.hours_ago(hours);
    }
    platform::time::format_datetime(millis)
}

fn main() {
    if let Some(code) = platform::update::run_helper_if_requested() {
        std::process::exit(code);
    }
    use platform::single_instance::InstanceResult;
    let (instance, readonly) = match platform::single_instance::acquire_checked() {
        InstanceResult::Acquired(instance) => (instance, false),
        InstanceResult::ReadOnlyDataDir(instance) => (instance, true),
        InstanceResult::AlreadyRunningHere => return,
        result => {
            use windows::Win32::UI::WindowsAndMessaging::{MB_ICONWARNING, MB_OK, MessageBoxW};
            let strings = Strings::new(platform::time::preferred_chinese());
            let message = if matches!(result, InstanceResult::AlreadyRunningOtherSession) {
                strings.t(
                    "另一个会话正在运行 Clipmini，请先退出该会话中的应用。",
                    "Clipmini is running in another session. Quit that instance first.",
                )
            } else {
                strings.t(
                    "无法独占数据目录。",
                    "Cannot acquire exclusive access to the data folder.",
                )
            };
            unsafe {
                MessageBoxW(
                    None,
                    &windows::core::HSTRING::from(message),
                    windows::core::w!("Clipmini"),
                    MB_OK | MB_ICONWARNING,
                );
            }
            return;
        }
    };
    let _ = INSTANCE.set(Arc::new(instance));
    App::run_application::<RootApp>(readonly).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipmini::{Capture, History, Representation, SaveMode, UTI_RTF, UTI_UTF8_PLAIN_TEXT};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("clipmini-root-{}", getrandom::u64().unwrap()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn history(&self) -> History {
            History::open(&self.0.join("history.db"), [23; 32]).unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn sample(uti: &str, text: &str) -> Capture {
        Capture {
            created_at: now_millis(),
            source_app: Some(r"D:\Apps\Éditeur Pro.exe".into()),
            mode: SaveMode::Standard,
            representations: vec![Representation {
                uti: uti.into(),
                data: text.as_bytes().to_vec(),
            }],
        }
    }

    fn insert(history: &History, uti: &str, text: &str) -> i64 {
        history
            .save(
                sample(uti, text),
                &Default::default(),
                0,
                &AtomicU64::new(0),
            )
            .unwrap()
            .unwrap()
    }

    #[test]
    fn settings_require_storage_or_an_idle_recovery_draft() {
        let recovery = StartupGate::Recovery(RecoveryReason::DamagedSettings);
        assert!(!StartupGate::Ready.editable(false, false, false));
        assert!(StartupGate::Ready.editable(true, false, true));
        assert!(!recovery.editable(true, false, false));
        assert!(!recovery.editable(true, true, true));
        assert!(recovery.editable(true, true, false));
        assert!(!StartupGate::Recovery(RecoveryReason::ReadOnly).editable(true, true, false));
    }

    #[test]
    fn startup_checks_raw_authorization_retention_and_orphans_without_writes() {
        use StartupGate::*;
        let dir = TempDir::new();
        let path = dir.0.join("settings.json");
        let load = |pending, readonly| {
            startup_settings(
                storage::read_settings(Some(&path)),
                storage::inspect_storage_files(&dir.0),
                pending,
                readonly,
            )
        };
        let (settings, gate, _) = load(false, false);
        assert_eq!(gate, Ready);
        assert!(!settings.capture_enabled && !path.exists());
        std::fs::write(dir.0.join("history.key"), b"keep").unwrap();
        assert_eq!(
            load(false, false).1,
            Recovery(RecoveryReason::MissingSettings)
        );
        for (raw, enabled, expected) in [
            ("{", false, Recovery(RecoveryReason::DamagedSettings)),
            (
                r#"{"capture_enabled":false,"retention":{"max_bytes":0}}"#,
                false,
                Recovery(RecoveryReason::DamagedSettings),
            ),
            ("{}", false, PendingPreflight),
            (
                r#"{"capture_enabled":true,"retention":{"max_entries":10000,"max_age_days":0}}"#,
                true,
                Ready,
            ),
            (
                r#"{"capture_enabled":false,"retention":{"max_entries":0,"max_age_days":0}}"#,
                false,
                Ready,
            ),
            (
                r#"{"capture_enabled":true,"retention":{"max_entries":0,"max_age_days":0}}"#,
                true,
                Ready,
            ),
        ] {
            std::fs::write(&path, raw).unwrap();
            let (settings, gate, _) = load(false, false);
            assert_eq!((gate, settings.capture_enabled), (expected, enabled));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        }
        assert_eq!(load(true, false).1, Recovery(RecoveryReason::Retention));
        std::fs::write(dir.0.join("history.db-wal"), b"orphan").unwrap();
        assert_eq!(
            load(false, false).1,
            Recovery(RecoveryReason::IncompleteStorage)
        );
        assert_eq!(load(true, true).1, Recovery(RecoveryReason::ReadOnly));
        assert!(!dir.0.join("history.db").exists());
        assert_eq!(std::fs::read(dir.0.join("history.key")).unwrap(), b"keep");
    }

    #[test]
    fn onboarding_dismissal_and_queued_edits_preserve_current_preferences() {
        for enabled in [false, true] {
            let latest = Settings {
                capture_enabled: enabled,
                paused: true,
                last_update_check_ms: Some(123),
                ..Default::default()
            };
            let mut edit = Settings::default();
            edit.excluded_apps.push("editor.exe".into());
            let merged = merge_settings(latest, &Settings::default(), edit);
            assert!(merged.paused && merged.last_update_check_ms == Some(123));
            assert_eq!(merged.excluded_apps, ["editor.exe"]);
            for (choice, expected) in [
                (OnboardingOutcome::Enable, true),
                (OnboardingOutcome::Decline, false),
                (OnboardingOutcome::Dismissed, enabled),
            ] {
                let saved = onboarding_result(merged.clone(), choice);
                assert!(saved.has_seen_onboarding);
                assert_eq!(saved.capture_enabled, expected);
            }
        }
    }

    #[test]
    fn retention_rechecks_new_candidates_and_merges_privacy_during_persistence() {
        let dir = TempDir::new();
        let history = dir.history();
        let runtime = Runtime::new(Settings::default(), UiSender::new(mpsc::channel().0));
        let mut proposal = runtime.settings();
        proposal.retention.max_entries = 1;
        insert(&history, UTI_UTF8_PLAIN_TEXT, "a");
        insert(&history, UTI_UTF8_PLAIN_TEXT, "b");
        let first = history
            .prune_estimate(&proposal.retention.retention())
            .unwrap();
        let newest = insert(&history, UTI_UTF8_PLAIN_TEXT, "c");
        let PruneOutcome::NeedsConfirmation(actual) = commit_retention(
            &runtime,
            &history,
            proposal.clone(),
            false,
            &first.ids,
            |_| panic!("unconfirmed plan"),
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(actual.total(), 2);
        let original = runtime.retention_policy();
        let cancelled = runtime.register_task(99, &actual.ids);
        assert!(
            commit_retention(
                &runtime,
                &history,
                proposal.clone(),
                false,
                &actual.ids,
                |_| Err("disk full".into())
            )
            .is_err()
        );
        assert_eq!(runtime.retention_policy(), original);
        assert!(!cancelled.load(Ordering::Acquire));
        assert_eq!(history.existing_ids().unwrap().len(), 3);
        runtime.set_capture_enabled(false);
        let result = commit_retention(
            &runtime,
            &history,
            proposal.clone(),
            false,
            &actual.ids,
            |disk| {
                assert!(!disk.capture_enabled);
                assert_eq!(disk.retention, proposal.retention);
                let mut latest = runtime.settings();
                latest.excluded_apps.push("browser.exe".into());
                runtime.update_preferences(latest);
                Ok(())
            },
        )
        .unwrap();
        assert!(matches!(result, PruneOutcome::Applied(_)));
        assert!(cancelled.load(Ordering::Acquire));
        assert_eq!(runtime.settings().excluded_apps, ["browser.exe"]);
        assert_eq!(runtime.settings().retention, proposal.retention);
        assert_eq!(history.existing_ids().unwrap(), [newest]);
    }

    #[test]
    fn undo_refresh_resolves_multiword_sources_and_keeps_the_panel_bound() {
        let dir = TempDir::new();
        let history = dir.history();
        let id = insert(&history, UTI_UTF8_PLAIN_TEXT, "#text  exact");
        history.delete_with_undo_checked(id).unwrap();
        let runtime = Runtime::new(Settings::default(), UiSender::new(mpsc::channel().0));
        runtime.install_history(history);
        runtime.listener_status(true);
        let history = runtime.history().unwrap();
        let mut key = SearchRequestKey {
            panel_generation: 1,
            token: 1,
            version: 0,
            max_id: runtime.high_water_id(),
            query: String::new(),
            literal_search: false,
            filters: Filters::default(),
        };
        assert_eq!(key.max_id, Some(id));
        let query = |key: &SearchRequestKey| {
            search_snapshot(&history, key, true, &[], || true)
                .unwrap()
                .unwrap()
        };
        assert!(query(&key).rows.is_empty());
        insert(&history, UTI_UTF8_PLAIN_TEXT, "later exact");
        assert!(runtime.undo_checked(history.undo_gen(), 0).unwrap());
        assert_eq!(query(&key).rows[0].summary.id, id);
        key.query = "@Éditeur Pro exact".into();
        let results = query(&key);
        assert_eq!(results.rows.len(), 1);
        assert_eq!(results.rows[0].summary.id, id);
        let sources = results.sources.unwrap();
        key.literal_search = true;
        (key.query, key.filters) = filters::syntax_to_literal("@Éditeur Pro", &sources);
        assert!(key.query.is_empty() && !key.filters.is_empty());
        assert_eq!(query(&key).rows.len(), 1);
        key.query = "#text  exact".into();
        assert_eq!(query(&key).rows.len(), 1);
    }

    #[test]
    fn panel_wait_matches_both_delayed_render_sequences_and_ignores_later_copies() {
        let waiting = Some((100, Instant::now()));
        assert!(matches_opening_capture(waiting, 100, 101));
        assert!(matches_opening_capture(waiting, 99, 100));
        assert!(!matches_opening_capture(waiting, 101, 102));
        assert!(!matches_opening_capture(None, 100, 101));
    }

    #[test]
    fn cancelled_compose_uses_the_original_registered_sources() {
        let dir = TempDir::new();
        let runtime = Runtime::new(Settings::default(), UiSender::new(mpsc::channel().0));
        let history = dir.history();
        let id = insert(&history, UTI_UTF8_PLAIN_TEXT, "text");
        runtime.install_history(history);
        let request = ComposeRequest {
            ids: vec![id],
            separator: String::new(),
            transform: None,
        };
        let task = PasteTask {
            serial: runtime.begin_paste(&request.ids, None),
            epoch: 0,
            expected: 42,
        };
        runtime.cancel_tasks_for_ids(&[id]);
        let report = compose_report(&runtime, task, request, None);
        assert_eq!(report.outcome, PasteOutcome::CancelStale);
        assert_eq!(report.written_sequence, None);
    }

    #[test]
    fn native_preview_reuses_utf8_beyond_the_rich_output_limit() {
        let mut capture = sample(UTI_UTF8_PLAIN_TEXT, "");
        let bytes = &mut capture.representations[0].data;
        bytes.resize(
            clipmini::constants::MAX_TEXT_OUTPUT_BYTES as usize + 1,
            b'x',
        );
        let allocation = bytes.as_ptr();
        let Some(QuickLookPayload::Document { doc, .. }) =
            build_preview(capture, RowKind::Text, Strings::new(false), || false)
        else {
            panic!()
        };
        let text = doc.text();
        assert_eq!(text.as_ptr(), allocation);
        assert_eq!(
            text.len(),
            clipmini::constants::MAX_TEXT_OUTPUT_BYTES as usize + 1
        );
    }

    #[test]
    fn cleanup_and_compose_use_ordered_ids_independently_of_visible_rows() {
        let dir = TempDir::new();
        let history = dir.history();
        let text = insert(&history, UTI_UTF8_PLAIN_TEXT, "plain");
        let picture = insert(&history, UTI_RTF, r"{\rtf1 {\pict abc}\par}");
        let rich = insert(&history, UTI_RTF, r"{\rtf1 hello}");
        let checked = |id| CheckedItem {
            id,
            kind: if id == text {
                RowKind::Text
            } else {
                RowKind::Rich
            },
            has_text: id == text,
            summary: String::new(),
            created_at: 0,
        };
        let select = |ids: &[i64]| {
            compose_preflight(&history, ids.iter().copied().map(checked).collect(), ids)
        };
        assert_eq!(
            select(&[text, picture]).unwrap_err(),
            ComposeError::NoExtractableText
        );
        assert_eq!(
            select(&[rich, picture, text])
                .unwrap()
                .iter()
                .map(|e| e.id)
                .collect::<Vec<_>>(),
            [rich, text]
        );
        let scope = CleanupScope::Source("Éditeur Pro".into());
        let matches = cleanup_candidates(&history, &scope).unwrap();
        assert_eq!(matches.len(), 3);
        let (_, message) = cleanup_prompt(Strings::new(false), &scope, &matches);
        assert_eq!(message.matches(r"D:\Apps\Éditeur Pro.exe").count(), 1);
        let html = insert(
            &history,
            clipmini::UTI_HTML,
            &format!("<br><p>{}</p>", "好".repeat(700)),
        );
        let entries = select(&[rich, html]).unwrap();
        assert_eq!(entries[0].text, "hello");
        assert_eq!(entries[1].text, "好".repeat(SUMMARY_MAX_CHARS));
        history.delete_with_undo_checked(rich).unwrap();
        assert_eq!(select(&[rich, text]).unwrap_err(), ComposeError::Missing);
    }

    #[test]
    fn quicklook_exports_bom_from_shared_grid_and_handles_nontext_rtf() {
        let strings = Strings::new(false);
        let dir = TempDir::new();
        let history = dir.history();
        for head in ['\u{feff}', '\u{fffe}'] {
            let mut capture = sample(clipmini::UTI_UTF16_PLAIN_TEXT, "");
            capture.representations[0] =
                platform::clipboard::stored_native_text(&format!("{head}a\tb\nc\td"));
            let id = history
                .save(capture, &Default::default(), 0, &AtomicU64::new(0))
                .unwrap()
                .unwrap();
            let capture = history.load(id).unwrap().unwrap();
            let Some(QuickLookPayload::Document {
                doc: _,
                grid: Some(grid),
                table: true,
            }) = build_preview(capture, RowKind::Table, strings, || false)
            else {
                panic!()
            };
            let slice = ui::quicklook::ExportSlice::Grid {
                grid,
                rows: 0..1,
                cols: 0..1,
            };
            assert_eq!(slice.materialize(), Some(format!("{head}a")));
        }
        let picture = sample(UTI_RTF, r"{\rtf1 {\pict abc}}");
        assert!(matches!(
            build_preview(picture, RowKind::Rich, strings, || false),
            Some(QuickLookPayload::Failed(_))
        ));
        assert!(
            build_preview(
                sample(UTI_UTF8_PLAIN_TEXT, "old"),
                RowKind::Text,
                strings,
                || true
            )
            .is_none()
        );
    }

    #[test]
    fn window_close_uses_latest_callback_once_even_after_input_refresh() {
        use super::{Callback, Cell, Rc, WindowClose};
        let calls = Rc::new(Cell::new(0));
        let count = Rc::clone(&calls);
        let latest = Callback::new(move |()| count.set(count.get() + 1));
        let mut close = WindowClose::new(&Callback::new(|()| panic!("stale callback")));
        close.update(&latest);
        close.notify();
        close.update(&latest);
        close.notify();
        drop(close);
        assert_eq!(calls.get(), 1);
        drop(WindowClose::new(&latest));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn search_worker_keeps_only_the_latest_pending_query() {
        use std::sync::mpsc;
        let worker = super::LatestWorker::start("clipmini-search").unwrap();
        let (results, received) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let started = results.clone();
        assert!(worker.submit(Box::new(move || {
            started.send(1).unwrap();
            wait.recv().unwrap();
        })));
        assert_eq!(received.recv().unwrap(), 1);
        for query in 2..=8 {
            let result = results.clone();
            assert!(worker.submit(Box::new(move || result.send(query).unwrap())));
        }
        release.send(()).unwrap();
        drop(worker);
        drop(results);
        assert_eq!(received.into_iter().collect::<Vec<_>>(), [8]);
    }

    #[test]
    fn panel_has_equal_space_above_and_below_the_list() {
        use super::config::{FOOTER_HEIGHT, LIST_VERTICAL_INSET, PANEL_BORDER, SEARCH_HEIGHT};

        let top = PANEL_BORDER + SEARCH_HEIGHT + LIST_VERTICAL_INSET;
        let bottom = LIST_VERTICAL_INSET + FOOTER_HEIGHT + PANEL_BORDER;
        assert_eq!(top, 61.0);
        assert_eq!(top, bottom);
        assert_eq!(super::panel_fixed_height(0.0), top + bottom);
        assert_eq!(
            super::panel_fixed_height(super::FILTER_HEIGHT),
            top + bottom + 40.0
        );
    }

    #[test]
    fn fitting_panel_preserves_complete_rows_at_high_dpi() {
        let work = [-1366, 0, 1366, 728];
        for filter_height in [0.0, super::FILTER_HEIGHT] {
            let fixed = super::panel_fixed_height(filter_height);
            for dpi in [120, 144, 192] {
                let (scale, height) =
                    super::fit_panel(work, dpi, 1.35, fixed + 600.0, filter_height);
                assert!(height * scale * dpi as f64 / 96.0 <= 712.0);
                assert!(super::PANEL_WIDTH * scale * dpi as f64 / 96.0 <= 1350.0);
                assert!(height >= fixed + super::ROW_HEIGHT);
                assert_eq!((height - fixed) % super::ROW_HEIGHT, 0.0);
            }
        }
    }

    #[test]
    fn hover_image_uses_side_space_and_preserves_aspect_at_high_dpi() {
        let (width, _, display) = super::hover_image_metrics(
            (1920, 1080),
            1.0,
            [0, 0, 1920, 1040],
            96,
            Some([720, 40, 1200, 640]),
        );
        assert_eq!(width, 600.0);
        assert_eq!(display, (568.0, 319.5));
        let (width, height, display) = super::hover_image_metrics(
            (2048, 1024),
            1.0,
            [-1920, 0, 1920, 1040],
            144,
            Some([-1320, 40, -600, 900]),
        );
        assert!((width * 1.5).round() <= 600.0 - 15.0 - 8.0);
        assert!(height * 1.5 <= 1024.0);
        assert_eq!(display.0, display.1 * 2.0);
        let (_, height, _) =
            super::hover_image_metrics((100, 2400), 1.35, [0, 0, 1366, 728], 192, None);
        assert!(height * 2.0 <= 712.0);
    }

    #[test]
    fn quicklook_image_expands_and_stays_in_the_monitor_work_area() {
        let work = [-3840, 0, 3840, 2080];
        let (width, height) = super::quicklook_size(work, 192, true);
        assert!(width > 1600.0 && height > 880.0);
        assert_eq!(super::quicklook_size(work, 192, false), (720.0, 560.0));
        let (width, height) = super::quicklook_size([0, 0, 1366, 728], 192, true);
        assert!(width * 2.0 <= 1350.0 && height * 2.0 <= 712.0);
    }

    #[test]
    fn hover_tracks_fractional_scrolling_and_clamps_to_the_monitor() {
        use super::hover_top;
        // A monitor above the primary display, 150% DPI and 125% panel zoom.
        let top = |row| hover_top(-900, row, 1.5, 1.25, -960, -200);
        assert_eq!(top(160.0), -645);
        assert_eq!(top(157.5), -649);
        assert_eq!(top(-80.0), -960);
        assert_eq!(top(500.0), -200);
    }

    #[test]
    fn idle_schedule_tracks_expiration_pause_and_daily_checks() {
        use super::{Duration, Settings, idle_interval, update_deadline};
        let mut settings = Settings::default();
        assert_eq!(update_deadline(&settings, 10), Some(10));
        settings.last_update_check_ms = Some(10);
        assert_eq!(update_deadline(&settings, 20), Some(86_400_010));
        assert_eq!(update_deadline(&settings, 1), Some(1));
        settings.auto_check_updates = false;
        assert_eq!(update_deadline(&settings, 20), None);
        assert_eq!(idle_interval(20, [None; 4]), Duration::from_secs(60));
        assert_eq!(
            idle_interval(20, [None, Some(900), Some(400), None]),
            Duration::from_millis(380)
        );
        assert_eq!(
            idle_interval(20, [None, None, None, Some(15)]),
            Duration::from_millis(10)
        );
    }

    #[test]
    fn tooltip_respects_utf16_and_removes_controls() {
        use super::sanitize_tray_tooltip as clean;
        assert_eq!(clean("a\0b\r\n\t中"), "ab中");
        assert_eq!(clean(&"a".repeat(127)), "a".repeat(127));
        assert_eq!(clean(&"中".repeat(128)), "中".repeat(126) + "…");
        assert_eq!(clean(&"😀".repeat(64)), "😀".repeat(63) + "…");
        assert_eq!(clean(&("a".repeat(125) + "😀x")), "a".repeat(125) + "…");
        assert_eq!(clean(&("a".repeat(125) + "😀")), "a".repeat(125) + "😀");
    }

    #[test]
    fn ctrl_digits_keep_their_target_when_retention_evicts_a_row() {
        let numbered = [15, 14, 13, 12, 11, 10, 9, 8, 7, 6];
        let resolve = |number| super::digit_row(number, &numbered, numbered[1..].iter().copied());
        assert_eq!(resolve(1), None);
        assert_eq!(resolve(2), Some(0));
        assert_eq!(resolve(9), Some(7));
        assert_eq!(resolve(10), Some(8));
    }

    #[test]
    fn explicit_copy_outcomes_are_not_mistaken_for_failures() {
        use super::{PasteOutcome, paste_failure_message, paste_outcome_succeeded};
        let strings = super::Strings::new(false);
        for outcome in [
            PasteOutcome::Copied,
            PasteOutcome::Pasted,
            PasteOutcome::CopiedElevation,
        ] {
            assert!(paste_outcome_succeeded(outcome));
            assert_eq!(paste_failure_message(strings, outcome), None);
        }
        for outcome in [
            PasteOutcome::CancelStale,
            PasteOutcome::CancelClipboardChanged,
            PasteOutcome::CancelTargetChanged,
            PasteOutcome::CancelTargetExited,
            PasteOutcome::Failed,
        ] {
            assert!(!paste_outcome_succeeded(outcome));
            assert!(paste_failure_message(strings, outcome).is_some());
        }
    }

    #[test]
    fn clipboard_paste_reasons_are_distinct_from_entry_errors_in_both_languages() {
        use super::{PasteOutcome, Strings, paste_failure_message};
        for zh in [true, false] {
            let strings = Strings::new(zh);
            let messages = [
                PasteOutcome::NoClipboardText,
                PasteOutcome::TargetExcluded,
                PasteOutcome::ClipboardProtected,
            ]
            .map(|outcome| paste_failure_message(strings, outcome).unwrap());
            assert!(!messages.contains(&strings.paste_no_text()));
            assert_eq!(std::collections::HashSet::from(messages).len(), 3);
        }
    }

    #[test]
    fn paste_messages_are_distinct_from_other_action_errors() {
        let strings = super::Strings::new(false);
        assert!(super::is_paste_message(strings, strings.paste_failed()));
        assert!(super::is_paste_message(
            strings,
            strings.paste_requires_elevation()
        ));
        assert!(!super::is_paste_message(strings, strings.history_error()));
        assert!(!super::is_paste_message(strings, ""));
    }

    #[test]
    fn paste_error_expires_four_seconds_after_panel_shows_it() {
        let strings = super::Strings::new(false);
        let failure = Some(strings.paste_failed().to_owned());
        let mut error = failure.clone();
        let mut status = None;
        let mut until = None;
        let mut refresh = |open, now| {
            super::refresh_status(strings, open, &mut error, &mut status, &mut until, now);
            (error.clone(), status.clone(), until)
        };

        assert_eq!(refresh(false, 0), (failure.clone(), None, None));
        assert_eq!(refresh(true, 10_000), (None, failure.clone(), Some(14_000)));
        assert_eq!(refresh(true, 13_999), (None, failure, Some(14_000)));
        assert_eq!(refresh(true, 14_000), (None, None, None));
        assert_eq!(refresh(false, 15_000), (None, None, None));
        assert_eq!(refresh(true, 16_000), (None, None, None));
    }

    #[test]
    fn open_panel_promotes_new_paste_errors_and_preserves_other_errors() {
        let strings = super::Strings::new(true);
        let mut status = Some(strings.history_cleared().to_owned());
        let mut until = Some(1_500);
        let mut error = Some(strings.paste_target_changed().to_owned());
        super::refresh_status(strings, true, &mut error, &mut status, &mut until, 500);
        assert_eq!(error, None);
        assert_eq!(status.as_deref(), Some(strings.paste_target_changed()));
        assert_eq!(until, Some(4_500));

        for message in [
            strings.history_error(),
            strings.storage_unavailable(),
            strings.capture_save_failed(),
        ] {
            error = Some(message.to_owned());
            super::refresh_status(strings, true, &mut error, &mut status, &mut until, 4_500);
            assert_eq!(error.as_deref(), Some(message));
            assert_eq!(status, None);
            assert_eq!(until, None);
        }
    }

    #[test]
    fn paste_errors_clear_on_success_and_non_paste_status() {
        use super::{PasteOutcome, clear_paste_error_for_outcome, clear_paste_error_for_status};
        let strings = super::Strings::new(false);
        let paste_failed = strings.paste_failed().to_owned();
        let paste_copied = strings.paste_copied().to_owned();
        let history_error = strings.history_error().to_owned();

        let mut error = Some(paste_copied.clone());
        clear_paste_error_for_status(strings, &mut error, &history_error);
        assert_eq!(error, None);

        let mut error = Some(paste_copied.clone());
        clear_paste_error_for_status(strings, &mut error, strings.paste_requires_elevation());
        assert_eq!(error.as_deref(), Some(paste_copied.as_str()));

        let mut error = Some(history_error.clone());
        clear_paste_error_for_status(strings, &mut error, strings.history_cleared());
        assert_eq!(error.as_deref(), Some(history_error.as_str()));

        let mut error = Some(paste_failed.clone());
        clear_paste_error_for_outcome(strings, &mut error, PasteOutcome::Pasted);
        assert_eq!(error, None);

        let mut error = Some(paste_copied.clone());
        clear_paste_error_for_outcome(strings, &mut error, PasteOutcome::Copied);
        assert_eq!(error.as_deref(), Some(paste_copied.as_str()));

        let mut error = Some(history_error.clone());
        clear_paste_error_for_outcome(strings, &mut error, PasteOutcome::Pasted);
        assert_eq!(error.as_deref(), Some(history_error.as_str()));
    }

    #[test]
    fn sequence_advance_resets_manual_copy_and_clamps_back() {
        let mut sequence = super::SequenceState {
            items: (1..=3)
                .map(|id| super::CheckedItem {
                    id,
                    kind: super::RowKind::Text,
                    has_text: true,
                    summary: String::new(),
                    created_at: 0,
                })
                .collect(),
            item: 0,
            target: crate::config::TargetSnapshot {
                pid: 1,
                hwnd: 1,
                focus_hwnd: 0,
                exe: None,
                name: None,
                window_rect: None,
                identity: None,
            },
            copied_current: true,
            sending_item: None,
            task: super::PasteTask {
                serial: 9,
                epoch: 1,
                expected: 4,
            },
        };
        assert!(sequence.can_copy_next());
        assert!(sequence.advance(true));
        assert_eq!(sequence.item, 1);
        assert!(!sequence.copied_current);
        assert!(!sequence.can_copy_next());
        sequence.copied_current = true;
        assert!(sequence.can_copy_next());
        assert!(sequence.advance(true));
        assert_eq!(sequence.item, 2);
        assert!(!sequence.advance(true));
        assert_eq!(sequence.item, 3);
        sequence.advance(false);
        sequence.advance(false);
        sequence.advance(false);
        sequence.advance(false);
        assert_eq!(sequence.item, 0);
    }
}
