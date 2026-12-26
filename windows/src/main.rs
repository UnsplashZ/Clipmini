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
use std::time::Duration;

use clipmini::constants::SUMMARY_MAX_CHARS;
use clipmini::now_millis;
use clipmini::transform::Transform;
use core::compose::{ComposeEntry, MergeOrder, Separator};
use windows_reactor::*;

use config::{
    CaptureProblem, EMPTY_LIST_HEIGHT, FILTER_HEIGHT, HOVER_HEADER_GAP, HOVER_HEADER_HEIGHT,
    HOVER_IMAGE_HEIGHT, HOVER_IMAGE_WIDTH, HOVER_LEAVE_DELAY_MS, HOVER_MIN_WIDTH, HOVER_PADDING,
    HOVER_SHOW_DELAY_MS, HOVER_SWITCH_DELAY_MS, HOVER_TEXT_HEIGHT, HOVER_WIDTH, OCR_HEIGHT,
    OCR_WIDTH, PANEL_SIDE_MARGIN, PANEL_TOP_MARGIN, PANEL_WIDTH, PanelPosition, PasteOutcome,
    QUICKLOOK_HEIGHT, QUICKLOOK_WIDTH, ROW_HEIGHT, RowKind, RowModel, SNAPSHOT_LIMIT,
    STATUS_TRANSIENT_DURATION, Settings, Shortcut, UI_TICK_INTERVAL, display_hotkey,
    panel_fixed_height,
};
use events::UiSender;
use events::{QuickLookPayload, UiEvent};
use platform::hotkey::{HotkeyAction, Hotkeys};
use platform::paste::Task as PasteTask;
use platform::ticker::Ticker;
use runtime::Runtime;
use ui::panel::{Panel, PanelEvent, PanelInput};
use ui::strings::Strings;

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
    SettingsChanged(Box<Settings>),
    OnboardingDone(bool),
    RetrySettings,
    RetryHistory,
    QuickLookNavigate(i32),
    CloseQuickLook,
    QuickLookCopy((i64, Option<String>)),
    QuickLookCopyImage((i64, [u32; 4])),
    QuickLookPaste(i64),
    QuickLookPasteText((i64, String)),
    QuickLookOcr((i64, Option<[u32; 4]>)),
    CloseOcr,
    OcrCopy(String),
    OcrPaste(String),
    ComposeOrder(MergeOrder),
    ComposeSeparator(Separator),
    ComposeTransform(Option<Transform>),
    ComposeCopy(String),
    ComposePaste((isize, String)),
    CloseCompose,
    ClearHistory,
    CheckUpdates,
    InstallUpdate,
}

#[derive(PartialEq)]
enum TextSource {
    QuickLook,
    Compose(isize),
    Ocr,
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

struct QuickLookState {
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
    ids: Vec<i64>,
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
        self.item < self.ids.len()
    }

    fn can_copy_next(&self) -> bool {
        self.copied_current && self.item + 1 < self.ids.len()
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

struct RootApp {
    runtime: Arc<Runtime>,
    tx: UiSender,
    rx: Receiver<UiEvent>,
    ticker: Option<Ticker>,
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
    hover_epoch: u64,
    hover_token: Arc<AtomicU64>,
    ocr_hwnd: Rc<Cell<isize>>,
    ocr_target: Option<config::TargetSnapshot>,
    rows: Rc<Vec<RowModel>>,
    sources: Rc<Vec<String>>,
    // Captures must not move shortcuts while the panel is open.
    panel_max_id: i64,
    numbered_ids: Vec<i64>,
    checked: Vec<i64>,
    filters_open: bool,
    selected: Option<usize>,
    query: String,
    status: Option<String>,
    status_until: Option<i64>,
    history_ready: bool,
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
    search_failed: bool,
    update_status: String,
    update_release: Option<platform::update::ReleaseInfo>,
    update_busy: bool,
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
    row_thumbnails: Rc<std::collections::HashMap<i64, Rc<config::Thumbnail>>>,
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
        let text = text.into();
        clear_paste_error_for_status(self.strings, &mut self.action_error, &text);
        self.status = Some(text);
        self.status_until = Some(now_millis() + STATUS_TRANSIENT_DURATION.as_millis() as i64);
    }

    fn start_search(&mut self) {
        self.search_failed = false;
        platform::panel_keys::rows_ready(false);
        self.checked.clear();
        self.thumbnail_anchor = 0;
        let token = self.search_token.fetch_add(1, Ordering::SeqCst) + 1;
        let max_id = self.panel_max_id;
        let query = self.query.trim().to_string();
        if query.is_empty() {
            self.searching = false;
            self.reload_rows();
            return;
        }
        let Some(history) = self.runtime.history() else {
            self.searching = false;
            self.search_failed = true;
            self.rows = Rc::default();
            self.sources = Rc::default();
            self.row_thumbnails = Rc::default();
            self.selected = None;
            self.request_thumbnails();
            self.assign_numbers();
            return;
        };
        let (text, filters) =
            core::filters::Filters::parse_query_with_sources(&query, &self.sources);
        let text = text.trim().to_string();
        let now = now_millis();
        self.searching = true;
        self.rows = Rc::default();
        self.request_thumbnails();
        self.selected = None;
        let tx = self.tx.clone();
        let tokens = Arc::clone(&self.search_token);
        let version = self.runtime.history_version.load(Ordering::SeqCst);
        let task: WorkerTask = Box::new(move || {
            if tokens.load(Ordering::SeqCst) != token {
                return;
            }
            let is_current = || tokens.load(Ordering::SeqCst) == token;
            let outcome = if text.is_empty() {
                history.search_hits(
                    "",
                    SNAPSHOT_LIMIT,
                    |summary| summary.id <= max_id && filters.matches(summary, now),
                    is_current,
                )
            } else {
                history.search_hits_matching(
                    &text,
                    SNAPSHOT_LIMIT,
                    |summary| summary.id <= max_id && filters.matches(summary, now),
                    Some(&mut |source: &str| {
                        Some(
                            platform::process::app_name(std::path::Path::new(source))
                                .unwrap_or_else(|| source.to_string()),
                        )
                    }),
                    is_current,
                )
            };
            match outcome {
                Ok(Some(rows)) => {
                    let _ = tx.send(UiEvent::SearchReady {
                        token,
                        version,
                        query,
                        rows,
                    });
                }
                Ok(None) => {}
                Err(_) => {
                    let _ = tx.send(UiEvent::SearchFailed {
                        token,
                        version,
                        query,
                    });
                }
            }
        });
        if self.searches.is_none() {
            self.searches = LatestWorker::start("clipmini-search");
        }
        if self
            .searches
            .as_ref()
            .is_none_or(|worker| !worker.submit(task))
        {
            self.searches = None;
            self.searching = false;
            self.rows = Rc::default();
            self.row_thumbnails = Rc::default();
            self.selected = None;
            self.search_failed = true;
            self.assign_numbers();
        }
    }

    fn refresh_usage(&mut self) {
        if let Some(history) = self.runtime.history()
            && let Ok(usage) = history.usage_and_expiration()
        {
            self.next_expiration = usage.next_expiration;
            self.usage_text = self.strings.usage_summary(usage.entries, usage.bytes);
            if let Some(bytes) = platform::storage::database_size() {
                let label = self.strings.t("数据库文件", "Database files");
                self.usage_text
                    .push_str(&format!(" · {label} {:.1} MiB", bytes as f64 / 1_048_576.0));
            }
        }
    }

    // A capture can evict an existing row. Never reassign its shortcut while
    // the user is selecting a result in the open panel.
    fn reconcile_history(&mut self) {
        if !self.panel_open && !self.ocr_open && !self.compose_open && self.sequence.is_none() {
            self.rows = Rc::default();
            return;
        }
        let Some(history) = self.runtime.history() else {
            return;
        };
        let Ok(ids) = history.existing_ids() else {
            self.action_error = Some(self.strings.history_error().to_owned());
            return;
        };
        let current: std::collections::HashSet<_> = ids.into_iter().collect();
        let removed: Vec<_> = self
            .rows
            .iter()
            .map(|r| r.summary.id)
            .chain(self.compose_entries.iter().map(|e| e.id))
            .chain(self.ocr_open.then_some(self.ocr_id))
            .filter(|id| !current.contains(id))
            .collect();
        if !removed.is_empty() {
            self.forget_ids(&removed);
            let selected_id = self
                .selected
                .and_then(|index| self.rows.get(index))
                .map(|row| row.summary.id);
            Rc::make_mut(&mut self.rows).retain(|r| current.contains(&r.summary.id));
            self.selected =
                selected_id.and_then(|id| self.rows.iter().position(|row| row.summary.id == id));
            self.close_hover();
            self.request_thumbnails();
        }
        if self.panel_open && self.searching {
            self.start_search();
        }
    }

    fn assign_numbers(&mut self) {
        self.numbered_ids = self
            .rows
            .iter()
            .take(10)
            .map(|row| row.summary.id)
            .collect();
        platform::panel_keys::rows_ready(self.panel_open);
    }

    fn reload_rows(&mut self) {
        self.search_failed = false;
        self.sources = Rc::default();
        let Some(history) = self.runtime.history() else {
            self.search_failed = self.panel_open;
            self.rows = Rc::default();
            self.row_thumbnails = Rc::default();
            self.selected = None;
            self.request_thumbnails();
            self.assign_numbers();
            return;
        };
        let Ok(summaries) = history.summaries(SNAPSHOT_LIMIT, 0) else {
            self.search_failed = true;
            self.rows = Rc::default();
            self.row_thumbnails = Rc::default();
            self.selected = None;
            self.request_thumbnails();
            self.assign_numbers();
            return;
        };
        let strings = self.strings;
        self.rows = summaries
            .into_iter()
            .filter(|summary| summary.id <= self.panel_max_id)
            .map(|summary| RowModel {
                source_label: summary
                    .source_app
                    .as_deref()
                    .and_then(|path| platform::process::app_name(std::path::Path::new(path)))
                    .or_else(|| summary.source_app.clone())
                    .unwrap_or_else(|| strings.source_unknown().to_owned()),
                time_label: relative_time(summary.created_at, strings),
                kind: RowKind::from_entry(&summary),
                hit: None,
                summary,
            })
            .collect::<Vec<_>>()
            .into();
        // Keep the unfiltered snapshot in recency order while searches replace the rows.
        let mut seen = std::collections::HashSet::new();
        self.sources = Rc::new(
            self.rows
                .iter()
                .filter(|row| row.summary.source_app.is_some())
                .map(|row| row.source_label.trim())
                .filter(|name| !name.is_empty() && seen.insert(name.to_lowercase()))
                .map(str::to_owned)
                .collect(),
        );
        if self.rows.is_empty() {
            self.selected = None;
        } else {
            self.selected = Some(self.selected.unwrap_or(0).min(self.rows.len() - 1));
        }
        let visible: std::collections::HashSet<i64> =
            self.rows.iter().map(|row| row.summary.id).collect();
        Rc::make_mut(&mut self.row_thumbnails).retain(|id, _| visible.contains(id));
        self.checked.retain(|id| visible.contains(id));
        self.request_thumbnails();
        self.assign_numbers();
    }

    fn request_thumbnails(&mut self) {
        let Some(queue) = self.thumbnails.as_ref().cloned() else {
            return;
        };
        let token = self.thumbnail_token.fetch_add(1, Ordering::SeqCst) + 1;
        let settings = self.settings();
        if !self.panel_open || settings.hide_previews || self.searching {
            queue.clear();
            self.row_thumbnails = Rc::default();
            return;
        }
        let keep = queue.request(
            self.rows.as_slice(),
            &self.row_thumbnails,
            self.thumbnail_anchor,
            settings.visible_rows,
            token,
        );
        Rc::make_mut(&mut self.row_thumbnails).retain(|id, _| keep.contains(id));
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
        self.runtime
            .capture_before_panel(self.panel_target.as_ref());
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
        self.details_token.fetch_add(1, Ordering::SeqCst);
        self.close_hover();
        self.quicklook = None;
        self.quicklook_hwnd.set(0);
        self.panel_max_id = i64::MAX;
        self.reload_rows();
        self.panel_max_id = self.rows.first().map_or(0, |row| row.summary.id);
        self.selected = (!self.rows.is_empty()).then_some(0);
        context.show_window("panel");
    }

    fn close_quicklook(&mut self) {
        let hwnd = self.quicklook_hwnd.replace(0);
        if hwnd != 0 {
            platform::process::hide_window(hwnd);
        }
        self.quicklook = None;
        self.quicklook_copy_task = None;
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
        self.panel_max_id = i64::MAX;
        self.numbered_ids.clear();
        self.search_token.fetch_add(1, Ordering::SeqCst);
        self.searching = false;
        self.search_failed = false;
        // Sequential paste still needs the selected summaries for its menu.
        if self.sequence.is_none() {
            self.rows = Rc::default();
        }
        self.request_thumbnails();
        self.actions_serial = 0;
        platform::panel_keys::set_details(false);
        self.details = None;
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
        self.hover_epoch = self.hover_epoch.wrapping_add(1);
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
            loaded: !is_image,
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
        if is_image {
            if let Some(thumb) = self.row_thumbnails.get(&id).cloned() {
                self.set_hover_image(&thumb);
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
                    .and_then(|history| history.load(id).ok().flatten())
                    .filter(|_| current())
                    .and_then(|capture| {
                        capture
                            .representations
                            .into_iter()
                            .find(|rep| rep.uti == clipmini::UTI_PNG)
                            .and_then(|rep| platform::image::thumbnail_png(&rep.data, 1024))
                    });
                if current() {
                    let _ = tx.send(UiEvent::HoverReady { id, token, image });
                }
            });
            if self.hover_images.is_none() {
                self.hover_images = LatestWorker::start("clipmini-hover-image");
            }
            if self
                .hover_images
                .as_ref()
                .is_none_or(|worker| !worker.submit(task))
            {
                self.hover_images = None;
                let _ = self.tx.send(UiEvent::HoverReady {
                    id,
                    token,
                    image: None,
                });
            }
        }
    }

    fn set_hover_image(&mut self, thumb: &config::Thumbnail) {
        let Some(hover) = self.hover.as_ref() else {
            return;
        };
        let panel = self.panel_hwnd.get();
        let (work, dpi) = platform::process::window_work_area(panel)
            .unwrap_or_else(|| platform::process::work_area(self.panel_target.as_ref()));
        let source = (thumb.width, thumb.height);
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
            hover.image = Some(EncodedImage::new(thumb.png.as_slice()));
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
        self.close_hover();
        let (text, mut filters) =
            core::filters::Filters::parse_query_with_sources(&self.query, &self.sources);
        let token = filter.trim();
        if token.is_empty() {
            filters = core::filters::Filters::default();
        } else {
            let (_, parsed) = core::filters::Filters::parse_query(token);
            if let Some(kind) = parsed.kind {
                filters.kind = if filters.kind == Some(kind) {
                    None
                } else {
                    Some(kind)
                };
            }
            if let Some(day) = parsed.day {
                filters.day = if filters.day == Some(day) {
                    None
                } else {
                    Some(day)
                };
            }
            if let Some(source) = parsed.source {
                filters.source = if filters
                    .source
                    .as_deref()
                    .is_some_and(|active| active.eq_ignore_ascii_case(&source))
                {
                    None
                } else {
                    Some(source)
                };
            }
        }
        let mut parts = Vec::new();
        if !text.trim().is_empty() {
            parts.push(text.trim().to_string());
        }
        if let Some(kind) = filters.kind {
            parts.push(
                match (kind, self.strings.zh()) {
                    (core::filters::Kind::Text, true) => "#文本",
                    (core::filters::Kind::Text, false) => "#text",
                    (core::filters::Kind::Rich, true) => "#富文本",
                    (core::filters::Kind::Rich, false) => "#rich",
                    (core::filters::Kind::Image, true) => "#图片",
                    (core::filters::Kind::Image, false) => "#image",
                    (core::filters::Kind::Table, true) => "#表格",
                    (core::filters::Kind::Table, false) => "#table",
                }
                .to_string(),
            );
        }
        if let Some(day) = filters.day {
            parts.push(
                match (day, self.strings.zh()) {
                    (core::filters::Day::Today, true) => "#今天",
                    (core::filters::Day::Today, false) => "#today",
                    (core::filters::Day::Yesterday, true) => "#昨天",
                    (core::filters::Day::Yesterday, false) => "#yesterday",
                }
                .to_string(),
            );
        }
        if let Some(source) = filters.source {
            parts.push(core::filters::source_token(&source));
        }
        self.query = parts.join(" ");
        self.start_search();
    }

    fn escape_panel(&mut self, _context: &ApplicationContext<Self>) {
        if self.quicklook.is_some() {
            self.close_quicklook();
            if self.panel_open {
                platform::process::activate_window(self.panel_hwnd.get());
                self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
            }
        } else if !self.checked.is_empty() {
            self.checked.clear();
            self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
        } else if !self.query.trim().is_empty() || self.filters_open {
            self.search_token.fetch_add(1, Ordering::SeqCst);
            self.searching = false;
            self.query.clear();
            self.filters_open = false;
            self.selected = Some(0);
            self.close_hover();
            self.reload_rows();
            self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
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
        if !row.has_text() {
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
        let token = self.details_token.fetch_add(1, Ordering::SeqCst) + 1;
        self.close_hover();
        let tx = self.tx.clone();
        let strings = self.strings;
        let source = row.source_label.clone();
        let time = platform::time::format_datetime(row.summary.created_at);
        let mode = strings.mode_label(row.summary.mode, row.summary.kind);
        let id = row.summary.id;
        let _ = std::thread::Builder::new()
            .name("clipmini-details".into())
            .spawn(move || {
                let text = history
                    .load(id)
                    .ok()
                    .flatten()
                    .map(|capture| details_text(&capture, &source, &time, &mode, strings));
                let _ = tx.send(UiEvent::DetailsReady { token, text });
            });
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
                let Ok(Some(capture)) = history.load(id) else {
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
            self.show_sequence_menu();
            return;
        }
        if self.panel_open {
            self.close_panel(true);
        } else {
            self.open_panel(context, from_tray);
        }
    }

    fn check_for_updates(&mut self, manual: bool) {
        if self.update_busy || self.settings_error.is_some() {
            return;
        }
        let mut settings = self.settings();
        let now = now_millis();
        if !manual && update_deadline(&settings, now).is_none_or(|deadline| deadline > now) {
            return;
        }
        settings.last_update_check_ms = Some(now);
        self.runtime.update_settings(settings.clone());
        self.persist_settings(&settings);
        self.update_status = self.strings.checking_updates().to_string();
        self.update_error = None;
        self.update_release = None;
        self.update_busy = true;
        platform::update::spawn_check(Arc::clone(&self.runtime));
    }

    fn pause_resume(&mut self) {
        let mut settings = self.settings();
        settings.paused = !settings.paused;
        settings.pause_until_ms = None;
        self.runtime.update_settings(settings.clone());
        self.runtime.set_paused(settings.paused);
        self.persist_settings(&settings);
        self.set_transient_status(if settings.paused {
            self.strings.paused()
        } else {
            self.strings.resumed()
        });
    }

    fn skip_next(&mut self) {
        let armed = {
            let mut coord = self.runtime.coord.lock().unwrap_or_else(|e| e.into_inner());
            coord.skip_once = !coord.skip_once;
            if coord.skip_once
                && let Some(sequence) = platform::clipboard::sequence()
            {
                coord.last_seen = sequence;
                coord.baseline_ready = true;
            }
            coord.skip_once
        };
        self.set_transient_status(if armed {
            self.strings.skip_armed()
        } else {
            self.strings.skip_canceled()
        });
    }

    fn pause_minutes(&mut self, minutes: u64) {
        let mut settings = self.settings();
        let until = now_millis() + Duration::from_secs(minutes * 60).as_millis() as i64;
        settings.paused = true;
        settings.pause_until_ms = Some(until);
        self.runtime.update_settings(settings.clone());
        self.runtime.set_paused(true);
        self.persist_settings(&settings);
        let local = platform::time::local_system_time(until);
        let label = format!("{:02}:{:02}", local.wHour, local.wMinute);
        self.set_transient_status(self.strings.paused_until(&label));
    }

    fn persist_settings(&mut self, settings: &Settings) {
        if self.settings_error.is_none() {
            self.settings_unsaved = runtime::save_settings_file(settings).is_err();
        }
    }

    fn open_history(&mut self) {
        let runtime = Arc::clone(&self.runtime);
        let strings = self.strings;
        let worker = std::thread::Builder::new()
            .name("clipmini-storage".into())
            .spawn(move || {
                let event = match platform::storage::load_or_create_history() {
                    Ok(history) => {
                        runtime.install_history(history);
                        UiEvent::StorageReady
                    }
                    Err(error) => UiEvent::StorageError(strings.storage_error(error)),
                };
                runtime.ui.send(event);
            });
        if worker.is_err() {
            self.storage_error =
                Some(strings.storage_error(platform::storage::HistoryOpenError::Worker));
        }
    }

    fn retry_history(&mut self) {
        // Taking the error disables both retry entry points until this attempt finishes.
        if self.storage_error.take().is_some() {
            self.runtime.reset_baseline();
            self.open_history();
        }
    }

    fn history_for_edit(&mut self) -> Option<Arc<clipmini::History>> {
        let history = self.runtime.history();
        if history.is_none() {
            self.action_error = Some(self.strings.storage_unavailable().to_owned());
        }
        history
    }

    fn has_capture_error(&self) -> bool {
        self.action_error.as_deref().is_some_and(|error| {
            error == self.strings.capture_save_failed()
                || error == self.strings.storage_unavailable()
        })
    }

    fn pending_error(&self) -> Option<String> {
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
            self.persist_settings(&self.settings());
        }
        if self.cleanup_failed {
            self.prune_history();
        }
    }

    fn prune_history(&mut self) {
        let Some(history) = self.runtime.history() else {
            return;
        };
        self.cleanup_failed = history.prune(&self.runtime.retention()).is_err();
        self.refresh_usage();
        if self.cleanup_failed {
            self.next_expiration = Some(now_millis() + 30_000);
        } else {
            self.runtime.invalidate();
            self.reconcile_history();
        }
    }

    fn confirm_capacity(&mut self, settings: &Settings, previous: &Settings) -> bool {
        let Some(limit) = settings.retention.max_bytes else {
            return true;
        };
        if previous.retention.max_bytes.is_some_and(|old| limit >= old) {
            return true;
        }
        let Some(history) = self.runtime.history() else {
            self.action_error = Some(self.strings.storage_unavailable().to_owned());
            return false;
        };
        let Ok(count) = history.prune_count(&settings.retention.retention()) else {
            self.action_error = Some(self.strings.history_error().to_owned());
            return false;
        };
        if count == 0 {
            return true;
        }
        let message = if self.strings.zh() {
            format!("按新上限预计删除 {count} 条最早的记录。确定继续？")
        } else {
            format!("The new limit would remove approximately {count} oldest entries. Continue?")
        };
        platform::process::confirm_dialog(
            self.strings.t("调整历史容量", "Change History Limit"),
            &message,
        )
    }

    fn offer_excluded_cleanup(&mut self, source: &str) {
        let Some(history) = self.runtime.history() else {
            return;
        };
        let Ok(rows) = history.summaries(SNAPSHOT_LIMIT, 0) else {
            self.action_error = Some(self.strings.history_error().to_owned());
            return;
        };
        let filter = Settings {
            excluded_apps: vec![source.to_owned()],
            ..Settings::default()
        };
        let ids: Vec<_> = rows
            .iter()
            .filter(|row| filter.excludes_app(row.source_app.as_deref()))
            .map(|row| row.id)
            .collect();
        if ids.is_empty() {
            return;
        }
        let count = ids.len();
        let message = if self.strings.zh() {
            format!("已排除 {source}。同时删除该来源的 {count} 条历史记录？")
        } else {
            format!("Excluded {source}. Also delete the {count} existing entries from this app?")
        };
        let now = now_millis();
        if platform::process::confirm_dialog(
            self.strings.t("清理旧记录", "Remove Existing Entries"),
            &message,
        ) {
            self.delete_confirmed(&ids, i64::MIN, now);
        }
    }

    fn toggle_previews(&mut self) {
        let mut settings = self.settings();
        settings.hide_previews = !settings.hide_previews;
        self.save_settings(settings);
    }

    fn skip_armed(&self) -> bool {
        self.runtime
            .coord
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .skip_once
    }

    fn save_settings(&mut self, mut settings: Settings) {
        let previous = self.settings();
        if self.settings_error.is_some() {
            settings.capture_enabled = self.runtime.capture_enabled.load(Ordering::SeqCst);
        }
        if !self.confirm_capacity(&settings, &previous) {
            return;
        }
        let inactive = self.hotkeys.inactive(&settings.shortcuts);
        let mut recovered_inactive = false;
        // Register changed shortcuts first before committing state, so a
        // conflict leaves every setting and runtime flag untouched.
        for action in Shortcut::ALL {
            let next_key = settings.shortcut(action);
            if next_key == previous.shortcut(action) {
                // Re-recording a previously unavailable shortcut retries it. A
                // continuing conflict must not block unrelated settings edits.
                if inactive[action as usize] && self.hotkeys.register(action, next_key).is_ok() {
                    recovered_inactive = true;
                }
                continue;
            }
            if self.hotkeys.register(action, next_key).is_err() {
                for rollback in Shortcut::ALL {
                    let _ = self.hotkeys.register(rollback, previous.shortcut(rollback));
                }
                self.action_error = Some(
                    self.strings
                        .hotkey_unavailable(&next_key.map(display_hotkey).unwrap_or_default()),
                );
                return;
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
        self.runtime.update_settings(settings.clone());
        if self.settings_error.is_none() && settings.capture_enabled != previous.capture_enabled {
            self.runtime.set_capture_enabled(settings.capture_enabled);
        }
        if settings.paused != previous.paused {
            self.runtime.set_paused(settings.paused);
        }
        if settings.excluded_apps != previous.excluded_apps
            || settings.excluded_file_types != previous.excluded_file_types
            || settings.max_entry_mib != previous.max_entry_mib
            || settings.table_mode != previous.table_mode
        {
            self.runtime.reset_baseline();
        }
        if settings.hide_previews != previous.hide_previews {
            self.close_hover();
            self.request_thumbnails();
        }
        if settings.font_family != previous.font_family || settings.theme != previous.theme {
            self.visual_epoch = self.visual_epoch.wrapping_add(1);
        }
        self.persist_settings(&settings);
        if self.settings_error.is_none() && settings.retention != previous.retention {
            self.prune_history();
        }
        for source in settings.excluded_apps.iter().filter(|source| {
            !previous
                .excluded_apps
                .iter()
                .any(|item| item.eq_ignore_ascii_case(source))
        }) {
            if let Some(history) = self.runtime.history() {
                history.discard_undo();
            }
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
        if text_only && !row.has_text() {
            self.set_transient_status(self.strings.paste_no_text());
            return;
        }
        self.replay_entry(row.summary.id, text_only, copy_only);
    }

    fn clear_paste_error(&mut self) {
        take_paste_error(self.strings, &mut self.action_error);
    }

    fn replay_entry(&mut self, id: i64, text_only: bool, copy_only: bool) {
        self.clear_paste_error();
        let Some(task) = PasteTask::new(&self.runtime) else {
            self.action_error = Some(self.strings.paste_failed().to_owned());
            return;
        };
        let explicit_copy = copy_only;
        let target = self.panel_target.clone().filter(|_| !copy_only);
        let copy_only = copy_only || target.is_none();
        if !platform::process::foreground_is_own()
            && target
                .as_ref()
                .is_some_and(|target| !platform::process::is_foreground(target))
        {
            self.set_transient_status(self.strings.paste_target_changed());
            return;
        }
        self.close_panel(true);
        let runtime = Arc::clone(&self.runtime);
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new()
            .name("clipmini-paste".into())
            .spawn(move || {
                let outcome =
                    platform::paste::run(&runtime, id, text_only, copy_only, target.as_ref(), task)
                        .map_or_else(|error| error, |(outcome, _)| outcome);
                let _ = tx.send(UiEvent::PasteOutcome {
                    task: task.serial,
                    outcome,
                    explicit_copy,
                });
            });
        if spawned.is_err() {
            self.action_error = Some(self.strings.paste_failed().to_owned());
        }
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
        self.quicklook_copy_task = None;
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
        std::thread::Builder::new()
            .name("clipmini-quicklook".into())
            .spawn(move || {
                let Ok(Some(capture)) = history.load(id) else {
                    return;
                };
                let payload = if kind == RowKind::Image {
                    capture
                        .representations
                        .iter()
                        .find(|rep| rep.uti == clipmini::UTI_PNG)
                        .map(|rep| {
                            if let Some(preview) = platform::image::preview_png(&rep.data) {
                                QuickLookPayload::Image(preview)
                            } else {
                                QuickLookPayload::Text(
                                    strings
                                        .t("图片过大，无法预览", "Image is too large to preview")
                                        .to_owned(),
                                )
                            }
                        })
                        .unwrap_or(QuickLookPayload::Text(String::new()))
                } else {
                    let text = capture_text(&capture).unwrap_or_default();
                    if kind == RowKind::Table {
                        QuickLookPayload::Table(text)
                    } else {
                        QuickLookPayload::Text(text)
                    }
                };
                if tokens.load(Ordering::SeqCst) == token {
                    let _ = tx.send(UiEvent::QuickLookReady {
                        id,
                        token,
                        preview: payload,
                    });
                }
            })
            .ok();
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
                self.settings_open = true;
                context.show_window("settings");
            }
        }
    }

    fn open_compose(&mut self, context: &ApplicationContext<Self>) {
        let (entries, skipped) =
            match core::compose::selection(&self.rows, &self.checked, self.strings.zh()) {
                Ok(entries) => entries,
                Err(message) => {
                    self.set_transient_status(message);
                    return;
                }
            };
        self.compose_skipped_images = skipped;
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
        self.clear_paste_error();
        let Some(target) = platform::process::foreground_target()
            .filter(|target| target.pid != self.runtime.own_pid)
        else {
            self.action_error = Some(self.strings.paste_target_changed().to_owned());
            return;
        };
        let Some(task) = PasteTask::new(&self.runtime) else {
            self.action_error = Some(self.strings.paste_failed().to_owned());
            return;
        };
        let runtime = Arc::clone(&self.runtime);
        let worker = std::thread::Builder::new()
            .name("clipmini-plain-text".into())
            .spawn(move || {
                let outcome = platform::paste::paste_current_plain_text(&runtime, &target, task)
                    .map_or_else(|error| error, |(outcome, _)| outcome);
                runtime.ui.send(UiEvent::PasteOutcome {
                    task: task.serial,
                    outcome,
                    explicit_copy: false,
                });
            });
        if worker.is_err() {
            self.action_error = Some(self.strings.paste_failed().to_owned());
        }
    }

    fn copy_text(&mut self, text: &str) -> Option<u64> {
        self.clear_paste_error();
        let Some(task) = PasteTask::new(&self.runtime) else {
            self.action_error = Some(self.strings.copy_failed().to_owned());
            return None;
        };
        let serial = task.serial;
        let runtime = Arc::clone(&self.runtime);
        let tx = self.tx.clone();
        let text = text.to_owned();
        let spawned = std::thread::Builder::new()
            .name("clipmini-copy-text".into())
            .spawn(move || {
                let outcome = platform::paste::write_text(&runtime, &text, None, task)
                    .map_or_else(|error| error, |(outcome, _)| outcome);
                let _ = tx.send(UiEvent::PasteOutcome {
                    task: task.serial,
                    outcome,
                    explicit_copy: true,
                });
            });
        if spawned.is_err() {
            self.action_error = Some(self.strings.copy_failed().to_owned());
            None
        } else {
            Some(serial)
        }
    }

    fn paste_plain_text_to(
        &mut self,
        text: String,
        target: Option<config::TargetSnapshot>,
        source: TextSource,
    ) {
        self.clear_paste_error();
        // Hand off while the initiating window still owns the foreground.
        // Editors stay mounted with their draft until delivery is confirmed.
        let origin = match source {
            TextSource::Compose(hwnd) => hwnd,
            TextSource::Ocr => self.ocr_hwnd.get(),
            TextSource::QuickLook => self.quicklook_hwnd.get(),
        };
        if let Some(target) = target.as_ref()
            && !platform::process::is_foreground(target)
            && (origin == 0
                || platform::process::root_hwnd(origin) != platform::process::foreground_hwnd())
        {
            self.action_error = Some(self.strings.paste_target_changed().to_owned());
            return;
        }
        let Some(task) = PasteTask::new(&self.runtime) else {
            self.action_error = Some(self.strings.paste_failed().to_owned());
            return;
        };
        if source == TextSource::QuickLook {
            self.close_panel(true);
        } else {
            if let Some(target) = target.as_ref()
                && !platform::process::hand_off_foreground(target)
            {
                self.action_error = Some(
                    if platform::process::is_alive(target) {
                        self.strings.paste_target_changed()
                    } else {
                        self.strings.paste_target_exited()
                    }
                    .to_owned(),
                );
                return;
            }
            if source == TextSource::Ocr {
                self.close_panel(false);
            }
            if let Some(target) = target.as_ref() {
                platform::process::settle_restored_focus(target);
            }
        }
        let runtime = Arc::clone(&self.runtime);
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new()
            .name("clipmini-text-paste".into())
            .spawn(move || {
                let outcome = platform::paste::write_text(&runtime, &text, target.as_ref(), task)
                    .map_or_else(|error| error, |(outcome, _)| outcome);
                let _ = tx.send(UiEvent::PasteOutcome {
                    task: task.serial,
                    outcome,
                    explicit_copy: false,
                });
            });
        if spawned.is_err() {
            self.action_error = Some(self.strings.paste_failed().to_owned());
        } else if matches!(source, TextSource::Compose(_)) {
            self.compose_task = Some(task.serial);
        } else if source == TextSource::Ocr {
            self.ocr_paste_task = Some(task.serial);
            self.ocr_busy = true;
        }
    }

    fn toggle_checked(&mut self, index: usize) {
        let Some(row) = self.rows.get(index).cloned() else {
            return;
        };
        if let Some(position) = self.checked.iter().position(|id| *id == row.summary.id) {
            self.checked.remove(position);
        } else {
            self.checked.push(row.summary.id);
        }
    }

    fn start_sequence(&mut self, _context: &ApplicationContext<Self>) {
        self.clear_paste_error();
        let ids = self.checked.clone();
        if ids.len() < 2 {
            self.set_transient_status(self.strings.select_items_first());
            return;
        }
        let target = self.panel_target.clone();
        let Some(target) = target.filter(platform::process::is_alive) else {
            self.set_transient_status(self.strings.paste_target_exited());
            return;
        };
        let Some(task) = PasteTask::new(&self.runtime) else {
            self.action_error = Some(self.strings.paste_failed().to_owned());
            return;
        };
        if !platform::process::foreground_is_own() && !platform::process::is_foreground(&target) {
            self.set_transient_status(self.strings.paste_target_changed());
            return;
        }
        self.sequence = Some(SequenceState {
            ids,
            item: 0,
            target,
            copied_current: false,
            sending_item: None,
            task,
        });
        self.close_panel(true);
        self.send_sequence_current(false);
    }

    fn check_sequence(&mut self) {
        let invalid = if let Some(sequence) = self.sequence.as_ref() {
            if sequence.sending_item.is_some() {
                false
            } else {
                let foreground_allowed = platform::process::is_foreground(&sequence.target)
                    || (platform::process::is_alive(&sequence.target)
                        && (platform::process::foreground_is_tray()
                            || (platform::process::foreground_is_own()
                                && !self.standalone_window_open())));
                !sequence.task.current(&self.runtime)
                    || !foreground_allowed
                    || platform::clipboard::sequence() != Some(sequence.task.expected)
            }
        } else {
            false
        };
        if invalid {
            self.sequence = None;
            self.set_transient_status(self.strings.t("逐项粘贴已停止", "Sequential paste stopped"));
        }
    }

    fn send_sequence_current(&mut self, force_copy: bool) {
        self.clear_paste_error();
        let Some(sequence) = self.sequence.as_mut() else {
            return;
        };
        if sequence.sending_item.is_some() {
            return;
        }
        let Some(&id) = sequence.ids.get(sequence.item) else {
            self.sequence = None;
            return;
        };
        if !platform::process::is_alive(&sequence.target) {
            self.sequence = None;
            self.set_transient_status(self.strings.paste_target_exited());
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
                let result =
                    platform::paste::run(&runtime, id, false, copy_only, Some(&target), task);
                let (outcome, written_sequence) = match result {
                    Ok((outcome, sequence)) => (outcome, Some(sequence)),
                    Err(error) => (error, None),
                };
                let _ = tx.send(UiEvent::SequenceOutcome {
                    task: task.serial,
                    written_sequence,
                    item,
                    outcome,
                });
            });
        if spawned.is_err() {
            self.sequence = None;
            self.action_error = Some(self.strings.paste_failed().to_owned());
        }
    }

    fn sequence_snippet(&self, id: i64) -> String {
        if self.settings().hide_previews {
            return String::new();
        }
        let Some(row) = self.rows.iter().find(|row| row.summary.id == id) else {
            return String::new();
        };
        let text = row
            .summary
            .summary
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if text.is_empty() {
            return row.mode_label(self.strings);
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
            let total = sequence.ids.len();
            let item = sequence.item;
            let item_label = |action: &str, index: usize| {
                let mut label = format!("{action}  {} / {total}", index + 1);
                let snippet = self.sequence_snippet(sequence.ids[index]);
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
            match platform::sequence_menu::show(&entries, &sequence.target) {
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
                        self.sequence = None;
                        self.set_transient_status(
                            self.strings
                                .t("逐项粘贴已结束", "Sequential paste finished"),
                        );
                        return;
                    }
                    continue;
                }
                Some(SEQ_STOP) => {
                    self.sequence = None;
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
        Rc::make_mut(&mut self.row_thumbnails).retain(|id, _| !removed.contains(id));
        self.checked.retain(|id| !removed.contains(id));
        if self
            .sequence
            .as_ref()
            .is_some_and(|sequence| sequence.ids.iter().any(|id| removed.contains(id)))
        {
            self.sequence = None;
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

    fn delete(&mut self, index: usize) {
        let Some(history) = self.history_for_edit() else {
            return;
        };
        let Some(row) = self.rows.get(index).cloned() else {
            return;
        };
        self.close_hover();
        platform::panel_keys::set_details(false);
        self.details = None;
        if history.delete_with_undo(row.summary.id).is_ok() {
            if !self.session_active() {
                history.discard_undo();
            }
            self.forget_ids(&[row.summary.id]);
            self.runtime.invalidate();
            self.refresh_usage();
            if self.query.trim().is_empty() {
                self.reload_rows();
                self.selected = (!self.rows.is_empty()).then(|| index.min(self.rows.len() - 1));
            } else {
                self.start_search();
            }
            self.set_transient_status(self.strings.deleted());
        } else {
            self.action_error = Some(self.strings.history_error().to_owned());
        }
    }

    fn session_active(&self) -> bool {
        self.runtime.session_active.load(Ordering::SeqCst)
            && !self.runtime.locked.load(Ordering::SeqCst)
    }

    fn can_undo(&self) -> bool {
        self.session_active()
            && self
                .runtime
                .history()
                .is_some_and(|history| history.undo_available())
    }

    fn undo_delete(&mut self) {
        let Some(history) = self.history_for_edit() else {
            return;
        };
        if !self.session_active() {
            history.discard_undo();
            return;
        }
        match history.undo_delete(&self.runtime.retention()) {
            Ok(true) => {
                self.runtime.invalidate();
                self.refresh_usage();
                if self.panel_open {
                    self.start_search();
                }
                self.set_transient_status(self.strings.t("已撤销删除", "Deletion undone"));
            }
            Ok(false) => self.set_transient_status(self.strings.t(
                "撤销已过期或超出保留限制",
                "Undo expired or exceeds retention limits",
            )),
            Err(_) => self.action_error = Some(self.strings.history_error().to_owned()),
        }
    }

    fn shutdown_and_exit(&mut self, context: &ApplicationContext<Self>) {
        if let Some(history) = self.runtime.history() {
            history.discard_undo();
        }
        self.runtime.shutdown();
        platform::panel_keys::uninstall();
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
                self.settings_open = true;
                context.show_window("settings");
            }
            Some("clearHour") => self.clear_since(now_millis() - 3_600_000, true),
            Some("clearToday") => {
                let start = platform::time::start_of_day(now_millis());
                self.clear_since(start, false);
            }
            Some("clearAll") => {
                if platform::process::confirm_dialog(
                    self.strings.clear_title(),
                    self.strings.clear_message(),
                ) {
                    self.clear_all();
                }
            }
            Some("quit") => self.shutdown_and_exit(context),
            _ => {}
        }
    }

    fn clear_since(&mut self, start: i64, last_hour: bool) {
        let now = now_millis();
        let Some(history) = self.history_for_edit() else {
            return;
        };
        let Ok(summaries) = history.summaries(SNAPSHOT_LIMIT, 0) else {
            self.action_error = Some(self.strings.history_error().to_owned());
            return;
        };
        let ids: Vec<i64> = summaries
            .iter()
            .filter(|summary| (start..=now).contains(&summary.created_at))
            .map(|summary| summary.id)
            .collect();
        if ids.is_empty() {
            history.discard_undo();
            self.set_transient_status(
                self.strings
                    .t("该时间段没有复制记录", "No entries in that time range"),
            );
            return;
        }
        let title = if last_hour {
            self.strings.t("清理最近一小时？", "Clear last hour?")
        } else {
            self.strings.t("清理今天？", "Clear today?")
        };
        let count = ids.len();
        let message = if self.strings.zh() {
            format!("将删除这 {count} 条记录，删除后无法恢复。")
        } else if count == 1 {
            "Delete 1 entry? This cannot be undone.".to_owned()
        } else {
            format!("Delete {count} entries? This cannot be undone.")
        };
        if !platform::process::confirm_dialog(title, &message) {
            return;
        }
        self.delete_confirmed(&ids, start, now);
    }

    fn delete_confirmed(&mut self, ids: &[i64], start: i64, end: i64) {
        let Some(history) = self.history_for_edit() else {
            return;
        };
        match self
            .runtime
            .with_history_clear(|| history.delete_ids(ids, start, end))
        {
            Ok(deleted) => {
                self.forget_ids(&deleted);
                self.set_transient_status(self.strings.history_cleared());
            }
            Err(_) => self.action_error = Some(self.strings.history_error().to_owned()),
        }
        self.refresh_usage();
        self.start_search();
    }

    fn clear_all(&mut self) {
        let Some(history) = self.history_for_edit() else {
            return;
        };
        if self.runtime.with_history_clear(|| history.clear()).is_ok() {
            if let Some(queue) = self.thumbnails.as_ref() {
                queue.clear();
            }
            self.row_thumbnails = Rc::default();
            self.thumbnail_token.fetch_add(1, Ordering::SeqCst);
            self.sequence = None;
            self.close_quicklook();
            self.close_hover();
            self.cancel_compose();
            self.close_ocr(true);
            self.details = None;
            platform::panel_keys::set_details(false);
            self.details_token.fetch_add(1, Ordering::SeqCst);
            self.search_token.fetch_add(1, Ordering::SeqCst);
            self.refresh_usage();
            self.searching = false;
            self.search_failed = false;
            self.rows = Rc::default();
            self.sources = Rc::default();
            self.checked.clear();
            self.selected = None;
            self.assign_numbers();
            self.set_transient_status(self.strings.history_cleared());
        } else {
            self.refresh_usage();
            self.start_search();
            self.action_error = Some(self.strings.history_error().to_owned());
        }
    }

    fn handle_event(&mut self, event: UiEvent, context: &ApplicationContext<Self>) {
        match event {
            UiEvent::OpenRequested => self.toggle_panel(context, false),
            UiEvent::PanelMoved { x, y } => {
                self.close_hover();
                let position = PanelPosition { x, y };
                let mut settings = self.settings();
                if settings.panel_position != Some(position) {
                    settings.panel_position = Some(position);
                    self.runtime.update_settings(settings.clone());
                    self.persist_settings(&settings);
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
                            && !platform::process::foreground_is_own()
                            && !platform::process::menu_active()))
                {
                    self.dismiss_panel();
                }
            }
            UiEvent::PanelKey { generation, key } => {
                self.handle_panel_key(generation, key, context)
            }
            UiEvent::StorageReady => {
                self.history_ready = true;
                self.storage_error = None;
                if self.action_error.as_deref() == Some(self.strings.storage_unavailable()) {
                    self.action_error = None;
                }
                if let Some(history) = self.runtime.history() {
                    if self.settings_error.is_none() {
                        self.prune_history();
                    }
                    self.thumbnails = Some(core::thumbnail::ThumbnailQueue::new(
                        history,
                        self.tx.clone(),
                    ));
                }
                if self.settings_error.is_some() {
                    self.refresh_usage();
                }
                self.runtime.start_capture();
            }
            UiEvent::StorageError(error) => self.storage_error = Some(error),
            UiEvent::Captured => {
                if self.has_capture_error() {
                    self.action_error = None;
                }
                self.refresh_usage();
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
            UiEvent::CaptureFinished => {}
            UiEvent::SkippedCopy => {
                self.set_transient_status(self.strings.t("已跳过一次复制", "Skipped one copy"));
            }
            UiEvent::SequenceOutcome {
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
                let total = sequence.ids.len();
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
                        self.sequence = None;
                        self.set_transient_status(message);
                        return;
                    }
                };
                if finished {
                    self.sequence = None;
                    self.set_transient_status(
                        self.strings
                            .t("逐项粘贴已结束", "Sequential paste finished"),
                    );
                } else if matches!(outcome, PasteOutcome::CopiedElevation) {
                    self.set_transient_status(self.strings.paste_requires_elevation());
                } else if matches!(outcome, PasteOutcome::Copied) {
                    self.set_transient_status(self.strings.paste_copied());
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
                task,
                outcome,
                explicit_copy,
            } => {
                let current = task == self.runtime.paste_serial.load(Ordering::SeqCst);
                let succeeded = paste_outcome_succeeded(outcome);
                let delivered = current && succeeded;
                if self.ocr_paste_task == Some(task) {
                    self.ocr_paste_task = None;
                    self.ocr_busy = false;
                    if delivered {
                        self.close_ocr(true);
                    } else if self.ocr_open {
                        self.ocr_error = Some(
                            self.strings
                                .t(
                                    "粘贴未完成，可重试或复制编辑后的文字。",
                                    "Paste did not complete. Retry or copy your edited text.",
                                )
                                .to_owned(),
                        );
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
                let failure = if explicit_copy && outcome == PasteOutcome::Failed {
                    Some(self.strings.copy_failed())
                } else {
                    paste_failure_message(self.strings, outcome)
                };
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
                        self.ocr_error = Some(self.strings.copy_failed().to_owned());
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
                if !current {
                    return;
                }
                clear_paste_error_for_outcome(self.strings, &mut self.action_error, outcome);
                if let Some(message) = failure {
                    if matches!(
                        outcome,
                        PasteOutcome::NoClipboardText
                            | PasteOutcome::TargetExcluded
                            | PasteOutcome::ClipboardProtected
                    ) {
                        self.set_transient_status(message);
                    } else {
                        self.action_error = Some(message.to_owned());
                    }
                } else if outcome == PasteOutcome::Copied {
                    self.set_transient_status(if explicit_copy {
                        self.strings.copied()
                    } else {
                        self.strings.paste_copied()
                    });
                } else if outcome == PasteOutcome::CopiedElevation {
                    self.set_transient_status(self.strings.paste_requires_elevation());
                }
            }
            UiEvent::SearchReady {
                token,
                version,
                query,
                rows,
            } => {
                if token != self.search_token.load(Ordering::SeqCst)
                    || version != self.runtime.history_version.load(Ordering::SeqCst)
                    || query != self.query.trim()
                {
                    return;
                }
                self.searching = false;
                self.search_failed = false;
                let strings = self.strings;
                self.rows = rows
                    .into_iter()
                    .map(|result| row_from_result(result, strings))
                    .collect::<Vec<_>>()
                    .into();
                self.selected = (!self.rows.is_empty()).then_some(0);
                self.checked.clear();
                let visible: std::collections::HashSet<i64> =
                    self.rows.iter().map(|row| row.summary.id).collect();
                Rc::make_mut(&mut self.row_thumbnails).retain(|id, _| visible.contains(id));
                if self.status_until.is_none() {
                    self.status = None;
                }
                self.request_thumbnails();
                self.assign_numbers();
            }
            UiEvent::SearchFailed {
                token,
                version,
                query,
            } => {
                if token != self.search_token.load(Ordering::SeqCst)
                    || version != self.runtime.history_version.load(Ordering::SeqCst)
                    || query != self.query.trim()
                {
                    return;
                }
                self.searching = false;
                self.rows = Rc::default();
                self.selected = None;
                self.search_failed = true;
                self.assign_numbers();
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
                let preview = match preview {
                    QuickLookPayload::Text(text) => ui::quicklook::Preview::Text(text),
                    QuickLookPayload::Image(data) => ui::quicklook::Preview::Image(data),
                    QuickLookPayload::Table(text) => ui::quicklook::Preview::Table(text),
                };
                state.title = match &preview {
                    ui::quicklook::Preview::Text(text) => {
                        text.lines().next().unwrap_or("Clipmini").to_string()
                    }
                    ui::quicklook::Preview::Table(text) => {
                        text.lines().next().unwrap_or("Clipmini").to_string()
                    }
                    ui::quicklook::Preview::Image(_) => self.strings.hover_image_note().to_string(),
                };
                state.preview = Rc::new(preview);
            }
            UiEvent::HoverReady { id, token, image } => {
                if token != self.hover_token.load(Ordering::SeqCst) {
                    return;
                }
                if let Some(hover) = self.hover.as_mut().filter(|h| h.id == id) {
                    hover.loaded = true;
                    if let Some(thumb) = image {
                        self.set_hover_image(&thumb);
                    }
                }
            }
            UiEvent::DetailsReady { token, text } => {
                if token != self.details_token.load(Ordering::SeqCst) || !self.panel_open {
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
                        Some(image) => {
                            let thumb = Rc::new(image);
                            Rc::make_mut(&mut self.row_thumbnails)
                                .insert(id, Rc::clone(&thumb));
                            Some(thumb)
                        }
                        None => {
                            Rc::make_mut(&mut self.row_thumbnails).remove(&id);
                            None
                        }
                    };
                    if let Some(thumb) = hover_thumb
                        && self
                            .hover
                            .as_ref()
                            .is_some_and(|h| h.id == id && h.image.is_none())
                    {
                        self.set_hover_image(&thumb);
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
                self.set_transient_status(status);
            }
            UiEvent::UpdateFailed(message) => {
                self.update_busy = false;
                if message == "Update cancelled." {
                    self.update_status = self
                        .strings
                        .t("已取消更新", "Update cancelled.")
                        .to_string();
                } else {
                    self.update_status = message;
                    self.update_error = Some(self.update_status.clone());
                }
            }
            UiEvent::UpdateAvailable(release) => {
                self.update_release = release;
                self.update_busy = false;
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

    fn panel_input(&self, context: &ApplicationViewContext<Self>) -> PanelInput {
        let rows = Rc::clone(&self.rows);
        let strings = self.strings;
        let target = self.panel_target.clone();
        let (target_work, target_dpi) = platform::process::work_area(target.as_ref());
        let settings = self.settings();
        let scale = settings.panel_scale as f64 / 100.0;
        let width = PANEL_WIDTH;
        let filter_height = if self.filters_open {
            FILTER_HEIGHT
        } else {
            0.0
        };
        let body_height = if rows.is_empty() {
            EMPTY_LIST_HEIGHT
        } else {
            let visible = rows
                .len()
                .min(settings.visible_rows)
                .min(*config::VISIBLE_ROWS.end());
            visible as f64 * ROW_HEIGHT
        };
        let height = panel_fixed_height(filter_height) + body_height;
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
        let (scale, height) = fit_panel(work, dpi, scale, height, filter_height);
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
            can_undo: self.can_undo(),
            shortcuts: self.hotkeys.bindings(),
            checked: Rc::new(self.checked.iter().copied().collect()),
            filters_open: self.filters_open,
            quicklook_open: self.quicklook.is_some(),
            selected: self.selected,
            query: self.query.clone(),
            search_failed: self.search_failed,
            status: if self.searching && self.rows.is_empty() {
                Some(self.strings.searching().to_string())
            } else if self.status.is_some() {
                self.status.clone()
            } else if let Some(error) = self.pending_error() {
                Some(error)
            } else if settings.paused {
                Some(self.strings.paused().to_string())
            } else if self.skip_armed() {
                Some(self.strings.skip_armed().to_string())
            } else if !settings.capture_enabled {
                Some(
                    self.strings
                        .t("已关闭记录", "Recording disabled")
                        .to_owned(),
                )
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
            hover_epoch: self.hover_epoch,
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
    type Input = ();
    type Message = RootMsg;

    fn create(_input: &(), context: &ApplicationContext<Self>) -> Self {
        let (raw_tx, rx) = mpsc::channel();
        let tx = UiSender::new(raw_tx);
        use platform::storage::SettingsLoad;
        let (settings, settings_error) = match platform::storage::load_settings() {
            SettingsLoad::Loaded(mut settings) => {
                if !settings.has_seen_onboarding {
                    settings.capture_enabled = false;
                }
                (*settings, None)
            }
            SettingsLoad::Missing => (
                Settings {
                    capture_enabled: false,
                    ..Settings::default()
                },
                None,
            ),
            SettingsLoad::Failed(error) => (
                Settings {
                    capture_enabled: false,
                    paused: true,
                    auto_check_updates: false,
                    has_seen_onboarding: true,
                    ..Settings::default()
                },
                Some(error),
            ),
        };
        ui::font::set_family(settings.font_family.clone());
        ui::theme::set(settings.theme);
        let strings = Strings::new(platform::time::preferred_chinese());
        let runtime = Runtime::new(settings.clone(), tx.clone());
        let hotkeys = Hotkeys::new(tx.clone());
        let mut app = Self {
            runtime: Arc::clone(&runtime),
            tx: tx.clone(),
            rx,
            ticker: None,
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
            hover_epoch: 0,
            hover_token: Arc::new(AtomicU64::new(0)),
            ocr_hwnd: Rc::new(Cell::new(0)),
            ocr_target: None,
            rows: Rc::default(),
            sources: Rc::default(),
            panel_max_id: i64::MAX,
            numbered_ids: Vec::new(),
            checked: Vec::new(),
            filters_open: false,
            selected: Some(0),
            query: String::new(),
            status: None,
            status_until: None,
            history_ready: false,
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
            search_failed: false,
            update_status: String::new(),
            update_release: None,
            update_busy: false,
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
        for action in Shortcut::ALL {
            // Inactive configured bindings remain visible in the tray and Settings.
            let _ = app.hotkeys.register(action, settings.shortcut(action));
        }
        platform::session::start(Arc::clone(&runtime));
        platform::panel_keys::install(tx.clone());
        if let Some(instance) = INSTANCE.get() {
            let tx = tx.clone();
            instance.on_open(move || {
                let _ = tx.send(UiEvent::OpenRequested);
            });
        }
        if app.settings_error.is_some() {
            app.settings_open = true;
            context.show_window("settings");
        }
        app.check_for_updates(false);
        let sender = context.sender();
        app.ticker = Ticker::new(UI_TICK_INTERVAL, move || {
            let _ = sender.send(RootMsg::Tick);
        });
        if !settings.has_seen_onboarding {
            app.onboarding_open = true;
            context.show_window("onboarding");
        }
        app.open_history();
        app
    }

    fn update(&mut self, message: RootMsg, context: &ApplicationContext<Self>) {
        match message {
            RootMsg::Tick => {
                let _ = platform::process::remember_external_foreground();
                if self.panel_open
                    && platform::panel_keys::current(self.panel_generation)
                    && self.panel_hwnd.get() != 0
                {
                    platform::process::enforce_tool_window(self.panel_hwnd.get());
                }
                while let Ok(event) = self.rx.try_recv() {
                    self.handle_event(event, context);
                }
                let settings = self.settings();
                if settings.paused
                    && settings
                        .pause_until_ms
                        .is_some_and(|until| now_millis() >= until)
                {
                    self.pause_resume();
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
                if self.settings_error.is_none()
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
                    } else if platform::process::foreground_is_own() {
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
            RootMsg::Panel(event) => match event {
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
                    if query != self.query || self.search_failed {
                        self.query = query;
                        self.close_hover();
                        if self.quicklook.is_some() {
                            self.close_quicklook();
                        }
                        self.start_search();
                    } else if !self.searching {
                        platform::panel_keys::rows_ready(true);
                    }
                }
                PanelEvent::Select(index) | PanelEvent::Navigate(index) => {
                    if matches!(event, PanelEvent::Navigate(_)) {
                        self.navigation_serial = self.navigation_serial.wrapping_add(1);
                    }
                    self.selected = Some(index);
                    self.close_hover();
                    if self.quicklook.is_some() {
                        self.open_quicklook(index, context, false);
                    }
                }
                PanelEvent::Toggle(index) => self.toggle_checked(index),
                PanelEvent::ToggleFilters => {
                    self.filters_open = !self.filters_open;
                    self.close_hover();
                }
                PanelEvent::SetFilter(filter) => self.apply_filter(&filter),
                PanelEvent::Sequence => self.start_sequence(context),
                PanelEvent::Compose => self.open_compose(context),
                PanelEvent::ClearSelection => {
                    self.checked.clear();
                    self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
                }
                PanelEvent::Paste(index, plain) => self.paste(index, plain, false, context),
                PanelEvent::Escape => self.escape_panel(context),
                PanelEvent::Settings => {
                    self.close_panel(true);
                    self.settings_open = true;
                    context.show_window("settings");
                }
                PanelEvent::Filters => {
                    self.filters_open = !self.filters_open;
                    self.close_hover();
                }
                PanelEvent::OpenActions => self.open_actions(context),
                PanelEvent::Action(key) => {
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
                PanelEvent::RowContext(index) => {
                    self.selected = Some(index);
                    self.close_hover();
                }
                PanelEvent::RowHover(index, row_top) => {
                    if self.details.is_none() && !platform::process::menu_active() {
                        self.hover_enter(index, row_top);
                    }
                }
                PanelEvent::RowLeave(index) => self.hover_leave(index),
                PanelEvent::CloseDetails => {
                    platform::panel_keys::set_details(false);
                    self.details = None;
                    self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
                }
                PanelEvent::QuickLook(index) => self.toggle_quicklook(index, context),
                PanelEvent::QuickLookHover(index) => {
                    let pending = self.hover_target.filter(|(id, target, _)| {
                        self.rows
                            .get(*target)
                            .is_some_and(|row| row.summary.id == *id)
                    });
                    let index = if let Some(hover) = &self.hover {
                        // Space during the switch delay should open the row under the pointer.
                        let pointed = pending.map_or(hover.index, |(_, target, _)| target);
                        self.selected = Some(pointed);
                        pointed
                    } else {
                        index
                    };
                    self.toggle_quicklook(index, context);
                }
                PanelEvent::Delete(index) => self.delete(index),
            },
            RootMsg::Tray(key) => self.tray(key, context),
            RootMsg::OpenDataDir => platform::storage::open_data_dir(),
            RootMsg::RetrySettings => self.retry_settings(),
            RootMsg::RetryHistory => self.retry_history(),
            RootMsg::SaveRecoveredSettings => {
                let settings = self.settings();
                self.settings_error = runtime::save_settings_file(&settings).err();
                if self.settings_error.is_none() {
                    self.runtime.set_capture_enabled(settings.capture_enabled);
                    self.runtime.set_paused(settings.paused);
                    self.next_expiration = Some(now_millis());
                }
            }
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
                if self.quicklook.is_some() && !self.rows.is_empty() {
                    let current = self.selected.unwrap_or(0) as i32;
                    let next = (current + delta).clamp(0, (self.rows.len() - 1) as i32) as usize;
                    self.navigation_serial = self.navigation_serial.wrapping_add(1);
                    self.selected = Some(next);
                    self.open_quicklook(next, context, false);
                }
            }
            RootMsg::QuickLookCopy((id, text)) => {
                let Some((current_id, loaded)) = self
                    .quicklook
                    .as_ref()
                    .map(|state| (state.id, state.loaded))
                else {
                    return;
                };
                if id != current_id {
                    return;
                }
                if let Some(text) = text {
                    if loaded {
                        self.quicklook_error = None;
                        self.quicklook_copied_until = None;
                        match self.copy_text(&text) {
                            Some(serial) => self.quicklook_copy_task = Some(serial),
                            None => {
                                self.quicklook_error = Some(self.strings.copy_failed().to_owned());
                            }
                        }
                    }
                } else {
                    self.replay_entry(id, false, true);
                }
            }
            RootMsg::QuickLookCopyImage((id, rect)) => {
                let Some((current_id, loaded)) = self
                    .quicklook
                    .as_ref()
                    .map(|state| (state.id, state.loaded))
                else {
                    return;
                };
                if id != current_id || !loaded {
                    return;
                }
                self.clear_paste_error();
                self.quicklook_error = None;
                self.quicklook_copied_until = None;
                let Some(history) = self.runtime.history() else {
                    let message = self.strings.storage_unavailable();
                    self.set_transient_status(message);
                    self.quicklook_error = Some(message.to_owned());
                    return;
                };
                let Some(task) = PasteTask::new(&self.runtime) else {
                    let message = self.strings.copy_failed().to_owned();
                    self.action_error = Some(message.clone());
                    self.quicklook_error = Some(message);
                    return;
                };
                let serial = task.serial;
                let runtime = Arc::clone(&self.runtime);
                let spawned = std::thread::Builder::new()
                    .name("clipmini-copy-crop".into())
                    .spawn(move || {
                        let cropped = history
                            .load(id)
                            .ok()
                            .flatten()
                            .and_then(|capture| {
                                capture
                                    .representations
                                    .into_iter()
                                    .find(|rep| rep.uti == clipmini::UTI_PNG)
                            })
                            .and_then(|rep| {
                                platform::image::crop_preview_png(
                                    &rep.data, rect[0], rect[1], rect[2], rect[3],
                                )
                            });
                        let outcome = cropped
                            .ok_or(PasteOutcome::Failed)
                            .and_then(|data| {
                                platform::paste::copy_image(
                                    &runtime,
                                    clipmini::Representation {
                                        uti: clipmini::UTI_PNG.to_string(),
                                        data,
                                    },
                                    task,
                                )
                            })
                            .map_or_else(|error| error, |(outcome, _)| outcome);
                        let _ = runtime.ui.send(UiEvent::PasteOutcome {
                            task: task.serial,
                            outcome,
                            explicit_copy: true,
                        });
                    });
                if spawned.is_ok() {
                    self.quicklook_copy_task = Some(serial);
                } else {
                    let message = self.strings.copy_failed().to_owned();
                    self.action_error = Some(message.clone());
                    self.quicklook_error = Some(message);
                }
            }
            RootMsg::QuickLookPaste(id) => {
                if self.quicklook.as_ref().is_none_or(|state| state.id != id) {
                    return;
                }
                if let Some(index) = self.rows.iter().position(|row| row.summary.id == id) {
                    // Let close_panel(true) restore target focus before hiding
                    // Quick Look and the panel so foreground is handed off cleanly.
                    self.paste(index, false, false, context);
                }
            }
            RootMsg::QuickLookPasteText((id, text)) => {
                if self.quicklook.as_ref().is_none_or(|state| state.id != id) {
                    return;
                }
                let target = self.panel_target.clone();
                self.paste_plain_text_to(text, target, TextSource::QuickLook);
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
            RootMsg::ComposeCopy(text) => {
                if self.compose_open && self.compose_task.is_none() {
                    self.compose_error = None;
                    self.compose_task = self.copy_text(&text);
                    if self.compose_task.is_none() {
                        self.compose_error = Some(self.strings.copy_failed().to_owned());
                    }
                }
            }
            RootMsg::ComposePaste((hwnd, text)) => {
                if self.compose_open && self.compose_task.is_none() {
                    self.compose_error = None;
                    self.paste_plain_text_to(
                        text,
                        self.compose_target.clone(),
                        TextSource::Compose(hwnd),
                    );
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
                    match self.copy_text(&text) {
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
                self.ocr_text = Rc::from(text.as_str());
                self.paste_plain_text_to(text, self.ocr_target.clone(), TextSource::Ocr);
                if self.ocr_paste_task.is_none() {
                    self.ocr_error.clone_from(&self.action_error);
                }
            }
            RootMsg::SettingsChanged(settings) => self.save_settings(*settings),
            RootMsg::ClearHistory => self.clear_all(),
            RootMsg::CheckUpdates => self.check_for_updates(true),
            RootMsg::InstallUpdate => {
                let Some(release) = self.update_release.clone() else {
                    return;
                };
                if self.update_busy {
                    if platform::update::cancel_install() {
                        self.update_status = self
                            .strings
                            .t("正在取消更新…", "Cancelling update…")
                            .to_string();
                    }
                    return;
                }
                self.update_error = None;
                self.update_busy = true;
                self.update_status = self
                    .strings
                    .t("正在下载更新…", "Downloading update…")
                    .to_string();
                platform::update::spawn_install(Arc::clone(&self.runtime), release);
            }
            RootMsg::OnboardingDone(enable) => {
                self.onboarding_open = false;
                let mut settings = self.settings();
                settings.has_seen_onboarding = true;
                settings.capture_enabled = enable;
                self.save_settings(settings);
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
        let interval = if self.panel_open || self.sequence.is_some() {
            UI_TICK_INTERVAL
        } else {
            let now = now_millis();
            let settings = self.settings();
            let update = if self.update_busy || self.settings_error.is_some() {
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
                    self.next_expiration
                        .filter(|_| self.settings_error.is_none()),
                    settings.pause_until_ms.filter(|_| settings.paused),
                    update,
                ],
            )
        };
        let interval = if self.can_undo() {
            interval.min(Duration::from_millis(250))
        } else {
            interval
        };
        if let Some(ticker) = &mut self.ticker {
            ticker.set_interval(interval);
        }
    }

    fn view(&self, _input: &(), context: &ApplicationViewContext<Self>) -> ApplicationView {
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
            MenuItem::item("pause", pause_label),
            MenuItem::item("pause5", strings.pause_for(5)),
            MenuItem::item("pause15", strings.pause_for(15)),
            MenuItem::item("pause60", strings.pause_for(60)),
            MenuItem::item(
                "skip",
                if skip_armed {
                    strings.t("取消跳过下次复制", "Cancel Skip Next Copy")
                } else {
                    strings.skip_next()
                },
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
        if let Some(text) = &error {
            let label = if self.settings_unsaved || self.cleanup_failed {
                strings.retry()
            } else {
                strings.t("知道了", "Dismiss")
            };
            items.insert(0, MenuItem::item("recover", format!("{text} · {label}")));
        }
        if self.can_undo() {
            items.insert(
                1,
                MenuItem::item("undo_delete", strings.t("撤销删除", "Undo Delete")),
            );
        }
        let menu = Menu::new(items, context.callback(RootMsg::Tray));
        let tooltip = if let Some(text) = self.status.as_deref().filter(|_| !self.panel_open) {
            format!("Clipmini — {text}")
        } else if let Some(text) = self.storage_error.as_ref().or(error.as_ref()) {
            format!("Clipmini — {text}")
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
            view = view.window::<Panel>("panel", self.panel_input(context));
        }
        if self.settings_open {
            view = view.window::<ui::settings::SettingsWindow>(
                "settings",
                ui::settings::SettingsInput {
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
                    on_event: context.callback(RootMsg::SettingsChanged),
                    on_close: context.callback(|_| RootMsg::CloseSettings),
                    on_open_dir: context.callback(|_| RootMsg::OpenDataDir),
                    on_clear: context.callback(|_| RootMsg::ClearHistory),
                    on_check_updates: context.callback(|_| RootMsg::CheckUpdates),
                    on_install_update: context.callback(|_| RootMsg::InstallUpdate),
                    update_available: self.update_release.as_ref().is_some_and(|release| {
                        release.download_url.is_some()
                            && release.checksums_url.is_some()
                            && !release.invalid_checksums
                    }),
                    update_busy: self.update_busy,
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
            view = view.window::<ui::onboarding::OnboardingWindow>(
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
                    on_copy: context.callback(RootMsg::ComposeCopy),
                    on_paste: context.callback(RootMsg::ComposePaste),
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
                    position: self.ocr_geometry(),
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
                    title: quicklook.title.clone(),
                    strings,
                    position: quicklook.position,
                    size: quicklook.size,
                    hwnd: Rc::clone(&self.quicklook_hwnd),
                    on_close: context.callback(|_| RootMsg::CloseQuickLook),
                    on_copy: context.callback(RootMsg::QuickLookCopy),
                    on_copy_image_selection: context.callback(RootMsg::QuickLookCopyImage),
                    on_paste: context.callback(RootMsg::QuickLookPaste),
                    on_paste_text: context.callback(RootMsg::QuickLookPasteText),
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

fn capture_text(capture: &clipmini::Capture) -> Option<String> {
    if let Some(text) = capture
        .representations
        .iter()
        .find(|rep| rep.uti == clipmini::UTI_UTF16_PLAIN_TEXT)
        .and_then(decode_representations)
    {
        return Some(text);
    }
    if let Some(text) = capture
        .representations
        .iter()
        .find(|rep| clipmini::is_plain_text_uti(&rep.uti))
        .and_then(decode_representations)
    {
        return Some(text);
    }
    capture
        .representations
        .iter()
        .find(|rep| rep.uti == clipmini::UTI_WINDOWS_CF_HTML || rep.uti == clipmini::UTI_HTML)
        .map(|rep| platform::formats::plain_text(&rep.data))
        .filter(|text| !text.is_empty())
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
                if let Some(table) = clipmini::table::Table::parse(&text) {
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

fn is_paste_message(strings: Strings, text: &str) -> bool {
    [
        strings.paste_failed(),
        strings.copy_failed(),
        strings.paste_copied(),
        strings.paste_requires_elevation(),
        strings.paste_stale(),
        strings.paste_clipboard_changed(),
        strings.paste_target_changed(),
        strings.paste_target_exited(),
        strings.paste_modifiers_held(),
    ]
    .contains(&text)
}

fn paste_outcome_succeeded(outcome: PasteOutcome) -> bool {
    matches!(
        outcome,
        PasteOutcome::Copied | PasteOutcome::Pasted | PasteOutcome::CopiedElevation
    )
}

fn paste_failure_message(strings: Strings, outcome: PasteOutcome) -> Option<&'static str> {
    match outcome {
        PasteOutcome::Pasted | PasteOutcome::Copied | PasteOutcome::CopiedElevation => None,
        PasteOutcome::CancelStale => Some(strings.paste_stale()),
        PasteOutcome::CancelClipboardChanged => Some(strings.paste_clipboard_changed()),
        PasteOutcome::CancelTargetChanged => Some(strings.paste_target_changed()),
        PasteOutcome::CancelTargetExited => Some(strings.paste_target_exited()),
        PasteOutcome::NoClipboardText => Some(strings.clipboard_no_text()),
        PasteOutcome::TargetExcluded => Some(strings.target_excluded()),
        PasteOutcome::ClipboardProtected => Some(strings.clipboard_protected()),
        PasteOutcome::Failed => Some(strings.paste_failed()),
    }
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
    let Some(instance) = platform::single_instance::acquire() else {
        return;
    };
    let _ = INSTANCE.set(Arc::new(instance));
    App::run_application::<RootApp>(()).unwrap();
}

#[cfg(test)]
mod tests {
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
            ids: vec![1, 2, 3],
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
