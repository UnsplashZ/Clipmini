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
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use clipmini::constants::SUMMARY_MAX_CHARS;
use clipmini::now_millis;
use clipmini::transform::Transform;
use core::compose::{ComposeEntry, MergeOrder, Separator};
use windows_reactor::*;

use config::{
    CaptureProblem, EMPTY_LIST_HEIGHT, FOOTER_HEIGHT, HOVER_HEADER_GAP, HOVER_HEADER_HEIGHT,
    HOVER_IMAGE_HEIGHT, HOVER_LEAVE_DELAY_MS, HOVER_MIN_WIDTH, HOVER_PADDING, HOVER_SHOW_DELAY_MS,
    HOVER_TEXT_HEIGHT, HOVER_WIDTH, OCR_HEIGHT, OCR_WIDTH, PANEL_SIDE_MARGIN, PANEL_TOP_MARGIN,
    PANEL_WIDTH, PanelPosition, PasteOutcome, QUICKLOOK_HEIGHT, QUICKLOOK_WIDTH, ROW_HEIGHT,
    RowKind, RowModel, SEARCH_HEIGHT, SNAPSHOT_LIMIT, STATUS_TRANSIENT_DURATION, Settings,
    Shortcut, UI_TICK_INTERVAL, display_hotkey,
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
    OnboardingDone,
    QuickLookNavigate(i32),
    CloseQuickLook,
    QuickLookCopy(i64, Option<String>),
    QuickLookCopyImage(i64, [u32; 4]),
    QuickLookPaste,
    QuickLookPasteText(String),
    QuickLookOcr(Option<[u32; 4]>),
    CloseOcr,
    OcrCopy(String),
    OcrPaste(String),
    ComposeOrder(MergeOrder),
    ComposeSeparator(Separator),
    ComposeTransform(Option<Transform>),
    ComposeCopy(String),
    ComposePaste(String),
    CloseCompose,
    ClearHistory,
    CheckUpdates,
    InstallUpdate,
}

struct QuickLookState {
    loaded: bool,
    id: i64,
    preview: Rc<ui::quicklook::Preview>,
    title: String,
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
    image: Option<Rc<Vec<u8>>>,
    image_size: Option<(u32, u32)>,
    image_display: Option<(f64, f64)>,
    loaded: bool,
    scale: f64,
    width: f64,
    height: f64,
    position: ScreenPoint,
    indicator_side: i8,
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
    panel_generation: u64,
    panel_focus_seen: bool,
    actions_serial: u64,
    details: Option<String>,
    details_token: Arc<AtomicU64>,
    hover: Option<HoverState>,
    hover_target: Option<(i64, usize)>,
    hover_due: Option<i64>,
    hover_leave_at: Option<i64>,
    hover_hwnd: Rc<Cell<isize>>,
    hover_token: Arc<AtomicU64>,
    ocr_hwnd: Rc<Cell<isize>>,
    ocr_target: Option<config::TargetSnapshot>,
    rows: Vec<RowModel>,
    checked: Vec<i64>,
    filters_open: bool,
    selected: Option<usize>,
    query: String,
    status: Option<String>,
    status_until: Option<i64>,
    history_ready: bool,
    settings_error: Option<String>,
    settings_open: bool,
    visual_epoch: u64,
    onboarding_open: bool,
    sequence: Option<SequenceState>,
    quicklook: Option<QuickLookState>,
    compose_task: Option<u64>,
    search_token: Arc<AtomicU64>,
    searching: bool,
    update_status: String,
    update_release: Option<platform::update::ReleaseInfo>,
    update_busy: bool,
    next_expiration: Option<i64>,
    usage_text: String,
    ocr_open: bool,
    ocr_id: i64,
    ocr_generation: Arc<AtomicU64>,
    quicklook_token: Arc<AtomicU64>,
    thumbnails: Option<Arc<core::thumbnail::ThumbnailQueue>>,
    thumbnail_token: Arc<AtomicU64>,
    ocr_text: Rc<str>,
    ocr_status: String,
    ocr_busy: bool,
    ocr_error: Option<String>,
    compose_open: bool,
    compose_target: Option<config::TargetSnapshot>,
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
        self.status = Some(text.into());
        self.status_until = Some(now_millis() + STATUS_TRANSIENT_DURATION.as_millis() as i64);
    }

    fn start_search(&mut self) {
        let token = self.search_token.fetch_add(1, Ordering::SeqCst) + 1;
        let query = self.query.trim().to_string();
        if query.is_empty() {
            self.searching = false;
            self.reload_rows();
            return;
        }
        let Some(history) = self.runtime.history() else {
            return;
        };
        let (text, filters) = core::filters::Filters::parse_query(&query);
        let text = text.trim().to_string();
        let now = now_millis();
        self.searching = true;
        self.rows.clear();
        self.selected = None;
        let tx = self.tx.clone();
        let tokens = Arc::clone(&self.search_token);
        let version = self.runtime.history_version.load(Ordering::SeqCst);
        let spawned = std::thread::Builder::new()
            .name("clipmini-search".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(120));
                if tokens.load(Ordering::SeqCst) != token {
                    return;
                }
                let is_current = || tokens.load(Ordering::SeqCst) == token;
                let outcome = if text.is_empty() {
                    history.search_hits(
                        "",
                        SNAPSHOT_LIMIT,
                        |summary| filters.matches(summary, now),
                        is_current,
                    )
                } else {
                    history.search_hits_matching(
                        &text,
                        SNAPSHOT_LIMIT,
                        |summary| filters.matches(summary, now),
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
        if spawned.is_err() {
            self.searching = false;
            self.set_transient_status(self.strings.history_error());
        }
    }

    fn refresh_usage(&mut self) {
        if let Some(history) = self.runtime.history()
            && let Ok(usage) = history.usage_and_expiration()
        {
            self.next_expiration = usage.next_expiration;
            self.usage_text = self.strings.usage_summary(usage.entries, usage.bytes);
        }
    }

    fn reload_rows(&mut self) {
        let Some(history) = self.runtime.history() else {
            return;
        };
        let summaries = history.summaries(SNAPSHOT_LIMIT, 0).unwrap_or_default();
        let strings = self.strings;
        let thumbnails = self.cached_thumbnails();
        self.rows = summaries
            .into_iter()
            .map(|summary| RowModel {
                source_label: summary
                    .source_app
                    .as_deref()
                    .and_then(|path| platform::process::app_name(std::path::Path::new(path)))
                    .or_else(|| summary.source_app.clone())
                    .unwrap_or_else(|| strings.source_unknown().to_owned()),
                time_label: relative_time(summary.created_at, strings),
                kind: RowKind::from_entry(&summary),
                thumbnail: thumbnails.get(&summary.id).cloned(),
                hit: None,
                summary,
            })
            .collect();
        if self.rows.is_empty() {
            self.selected = None;
        } else {
            self.selected = Some(self.selected.unwrap_or(0).min(self.rows.len() - 1));
        }
        let visible: std::collections::HashSet<i64> =
            self.rows.iter().map(|row| row.summary.id).collect();
        self.checked.retain(|id| visible.contains(id));
        self.request_thumbnails();
    }

    fn cached_thumbnails(&self) -> std::collections::HashMap<i64, Rc<config::Thumbnail>> {
        self.rows
            .iter()
            .filter_map(|row| {
                row.thumbnail
                    .as_ref()
                    .map(|thumbnail| (row.summary.id, Rc::clone(thumbnail)))
            })
            .collect()
    }

    fn request_thumbnails(&self) {
        let Some(queue) = self.thumbnails.as_ref() else {
            return;
        };
        for row in &self.rows {
            if row.kind == RowKind::Image && row.thumbnail.is_none() {
                queue.push(core::thumbnail::ThumbnailJob {
                    id: row.summary.id,
                    token: self.thumbnail_token.fetch_add(1, Ordering::SeqCst) + 1,
                });
            }
        }
    }

    fn open_panel(&mut self, context: &ApplicationContext<Self>) {
        if self.panel_open {
            return;
        }
        if !self.history_ready {
            self.set_transient_status(self.strings.storage_unavailable());
            return;
        }
        self.panel_target = platform::process::foreground_target();
        self.panel_open = true;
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
        self.actions_serial = 0;
        platform::panel_keys::set_details(false);
        self.details = None;
        self.details_token.fetch_add(1, Ordering::SeqCst);
        self.close_hover();
        self.quicklook = None;
        self.quicklook_hwnd.set(0);
        self.reload_rows();
        self.selected = (!self.rows.is_empty()).then_some(0);
        context.show_window("panel");
    }

    fn close_quicklook(&mut self) {
        let hwnd = self.quicklook_hwnd.replace(0);
        if hwnd != 0 {
            platform::process::hide_window(hwnd);
        }
        self.quicklook = None;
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
        // Hide the HWND synchronously before Reactor tears down the WinUI tree
        // so the window never flashes a blank white frame during dismissal.
        let panel_hwnd = self.panel_hwnd.replace(0);
        platform::panel_keys::detach(self.panel_generation);
        if platform::process::visible(panel_hwnd) {
            platform::process::hide_window(panel_hwnd);
        }
        self.panel_open = false;
        self.close_quicklook();
        self.close_hover();
        self.actions_serial = 0;
        platform::panel_keys::set_details(false);
        self.details = None;
        self.details_token.fetch_add(1, Ordering::SeqCst);
        if restore_focus {
            if let Some(target) = self.panel_target.take() {
                let _ = platform::process::restore_foreground(&target);
            }
        } else {
            self.panel_target = None;
        }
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
        if hover_hwnd != 0 {
            platform::process::hide_window(hover_hwnd);
        }
        self.hover_token.fetch_add(1, Ordering::SeqCst);
    }

    fn hover_enter(&mut self, index: usize) {
        if !self.panel_open || self.quicklook.is_some() {
            return;
        }
        if self
            .hover
            .as_ref()
            .is_some_and(|hover| hover.index == index)
            || self.hover_target.is_some_and(|(_, target)| target == index)
        {
            self.hover_leave_at = None;
            return;
        }
        let Some(row) = self.rows.get(index).cloned() else {
            return;
        };
        let id = row.summary.id;
        self.hover_leave_at = None;
        if self.hover.as_ref().is_some_and(|hover| hover.id == id) {
            self.hover_leave_at = None;
            return;
        }
        if self.hover.is_some() {
            self.show_hover(index);
            return;
        }
        self.hover_target = Some((id, index));
        self.hover_due = Some(now_millis() + HOVER_SHOW_DELAY_MS);
    }

    fn hover_leave(&mut self, index: usize) {
        if self.hover_target.is_some_and(|(_, target)| target == index) {
            self.hover_target = None;
            self.hover_due = None;
        }
        if self
            .hover
            .as_ref()
            .is_some_and(|hover| hover.index == index)
            && self.hover_leave_at.is_none()
        {
            self.hover_leave_at = Some(now_millis() + HOVER_LEAVE_DELAY_MS);
        }
    }

    fn hover_moved_out(&mut self) {
        if let Some(index) = self.hover.as_ref().map(|hover| hover.index) {
            self.hover_leave(index);
        } else if let Some((_, index)) = self.hover_target {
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
            return;
        }
        let dpi = platform::process::window_work_area(panel)
            .map(|(_, dpi)| dpi)
            .unwrap_or(96) as f64;
        let s = self.settings().panel_scale as f64 / 100.0;
        let factor = dpi / 96.0 * s;
        let border = factor;
        let filters = if self.filters_open { 40.0 } else { 0.0 };
        let row_top = top as f64 + border + (crate::config::SEARCH_HEIGHT + filters) * factor;
        let footer_top = bottom as f64 - border - crate::config::FOOTER_HEIGHT * factor;
        let row_height = crate::config::ROW_HEIGHT * factor;
        let index = ((y as f64 - row_top) / row_height).floor();
        if (y as f64) < footer_top && index >= 0.0 && (index as usize) < self.rows.len() {
            self.hover_enter(index as usize);
        } else {
            self.hover_moved_out();
        }
    }

    fn hover_geometry(&self, index: usize, width: f64, height: f64) -> ScreenPoint {
        let panel = self.panel_hwnd.get();
        let (work, dpi) = platform::process::window_work_area(panel)
            .unwrap_or_else(|| platform::process::work_area(self.panel_target.as_ref()));
        let scale = dpi as f64 / 96.0;
        let panel_scale = self.settings().panel_scale as f64 / 100.0;
        let row_factor = scale * panel_scale;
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
            let header = (SEARCH_HEIGHT + if self.filters_open { 40.0 } else { 0.0 }) * row_factor;
            let row_top = top
                + header.round() as i32
                + (index as f64 * ROW_HEIGHT * row_factor).round() as i32
                + (8.0 * row_factor).round() as i32;
            ScreenPoint::new(x.clamp(min_x, max_x), row_top.clamp(min_y, max_y))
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

    fn show_hover(&mut self, index: usize) {
        let Some(row) = self.rows.get(index).cloned() else {
            return;
        };
        let scale = self.settings().panel_scale as f64 / 100.0;
        let kind = row.kind;
        let is_image = kind == RowKind::Image;
        let summary = row.summary.summary.clone();
        let excerpt = summary.chars().count() >= SUMMARY_MAX_CHARS;
        let (width, height) = if is_image {
            (
                HOVER_MIN_WIDTH * scale,
                (HOVER_PADDING * 2.0 + HOVER_HEADER_HEIGHT + HOVER_HEADER_GAP + 36.0) * scale,
            )
        } else {
            hover_text_metrics(&summary, excerpt, scale)
        };
        let position = self.hover_geometry(index, width, height);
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
        });
        self.hover_target = None;
        self.hover_due = None;
        self.hover_leave_at = None;
        if is_image {
            let tx = self.tx.clone();
            let history = self.runtime.history();
            let _ = std::thread::Builder::new()
                .name("clipmini-hover-image".into())
                .spawn(move || {
                    let image = history
                        .and_then(|history| history.load(id).ok().flatten())
                        .and_then(|capture| {
                            capture
                                .representations
                                .into_iter()
                                .find(|rep| rep.uti == clipmini::UTI_PNG)
                                .map(|rep| rep.data)
                        });
                    let _ = tx.send(UiEvent::HoverReady { id, token, image });
                });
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
        let (text, mut filters) = core::filters::Filters::parse_query(&self.query);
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
                filters.source = if filters.source.as_deref() == Some(source.as_str()) {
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
            parts.push(format!("@{source}"));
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
                        if let Some(id) = self.rows.get(index).map(|row| row.summary.id) {
                            self.selected = Some(index);
                            self.start_ocr(id, None, context);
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
        let Some(history) = self.runtime.history() else {
            return;
        };
        let Ok(Some(capture)) = history.load(row.summary.id) else {
            self.set_transient_status(self.strings.history_error());
            return;
        };
        let Some(text) = capture_text(&capture) else {
            self.set_transient_status(self.strings.no_transform_text());
            return;
        };
        self.compose_entries = Rc::new(vec![ComposeEntry {
            id: row.summary.id,
            text,
            copied_at: row.summary.created_at,
        }]);
        self.compose_order = MergeOrder::Selection;
        self.compose_separator = Separator::Newline;
        self.compose_transform = Some(transform);
        self.compose_task = None;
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
            self.runtime.update_settings(settings.clone());
            self.runtime.reset_baseline();
            self.persist_settings(&settings);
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
        let _ = std::thread::Builder::new()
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

    fn toggle_panel(&mut self, context: &ApplicationContext<Self>) {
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
            self.open_panel(context);
        }
    }

    fn pause_resume(&mut self) {
        let mut settings = self.settings();
        settings.paused = !settings.paused;
        settings.pause_until_ms = None;
        if !settings.paused {
            let mut coord = self.runtime.coord.lock().unwrap_or_else(|e| e.into_inner());
            coord.skip_once = false;
        }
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
        if self.settings_error.is_none() && runtime::save_settings_file(settings).is_err() {
            self.set_transient_status(self.strings.history_error());
        }
    }

    fn save_settings(&mut self, settings: Settings) {
        let previous = self.settings();
        // Register changed shortcuts first before committing state, so a
        // conflict leaves every setting and runtime flag untouched.
        for action in Shortcut::ALL {
            let next_key = settings.shortcut(action);
            if next_key != previous.shortcut(action)
                && self.hotkeys.register(action, next_key).is_err()
            {
                for rollback in Shortcut::ALL {
                    let _ = self.hotkeys.register(rollback, previous.shortcut(rollback));
                }
                self.set_transient_status(
                    self.strings
                        .hotkey_unavailable(&next_key.map(display_hotkey).unwrap_or_default()),
                );
                return;
            }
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
        if self.settings_error.is_none()
            && settings.retention != previous.retention
            && let Some(history) = self.runtime.history()
        {
            let _ = history.prune(&settings.retention.retention());
            self.runtime.invalidate();
            self.refresh_usage();
            if self.query.trim().is_empty() {
                self.reload_rows();
            } else {
                self.start_search();
            }
        }
        if settings.font_family != previous.font_family || settings.theme != previous.theme {
            self.visual_epoch = self.visual_epoch.wrapping_add(1);
        }
        self.persist_settings(&settings);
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
        if text_only && !row.has_text() {
            self.set_transient_status(self.strings.paste_no_text());
            return;
        }
        self.replay_entry(row.summary.id, text_only, copy_only);
    }

    fn replay_entry(&mut self, id: i64, text_only: bool, copy_only: bool) {
        let Some(task) = PasteTask::new(&self.runtime) else {
            self.set_transient_status(self.strings.paste_failed());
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
            self.set_transient_status(self.strings.paste_failed());
        }
    }

    fn copy(&mut self, index: usize, context: &ApplicationContext<Self>) {
        self.paste(index, false, true, context);
    }

    fn quicklook_geometry(&self) -> ScreenPoint {
        let panel = self.panel_hwnd.get();
        let (work, dpi) = platform::process::window_work_area(panel)
            .unwrap_or_else(|| platform::process::work_area(self.panel_target.as_ref()));
        let scale = dpi as f64 / 96.0;
        let width = (QUICKLOOK_WIDTH * scale).round() as i32;
        let height = (QUICKLOOK_HEIGHT * scale).round() as i32;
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
        ScreenPoint::new(x, y)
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
        let token = self.quicklook_token.fetch_add(1, Ordering::SeqCst) + 1;
        let preview = Rc::new(ui::quicklook::Preview::Text(row.summary.summary.clone()));
        let position = self
            .quicklook
            .as_ref()
            .map(|state| state.position)
            .unwrap_or_else(|| self.quicklook_geometry());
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
                            if platform::image::within_pixel_limit(&rep.data) {
                                QuickLookPayload::Image(rep.data.clone())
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
                if self.checked.is_empty() {
                    self.paste(digit_row(index), shift, false, context);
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
        if self.checked.len() < 2 {
            self.set_transient_status(self.strings.select_items_first());
            return;
        }
        let Some(history) = self.runtime.history() else {
            return;
        };
        let mut entries = Vec::new();
        for id in &self.checked {
            let Some(row) = self.rows.iter().find(|row| row.summary.id == *id) else {
                continue;
            };
            let Ok(Some(capture)) = history.load(*id) else {
                continue;
            };
            if let Some(text) = capture_text(&capture) {
                entries.push(ComposeEntry {
                    id: *id,
                    text,
                    copied_at: row.summary.created_at,
                });
            }
        }
        if entries.len() < 2 {
            self.set_transient_status(self.strings.select_items_first());
            return;
        }
        self.compose_entries = Rc::new(entries);
        self.compose_order = MergeOrder::Selection;
        self.compose_separator = Separator::Newline;
        self.compose_transform = None;
        self.compose_task = None;
        self.compose_open = true;
        self.compose_target = self.panel_target.take();
        self.close_panel(false);
        context.show_window("compose");
    }

    fn copy_text(&mut self, text: &str) -> bool {
        let copied = PasteTask::new(&self.runtime).is_some_and(|task| {
            platform::paste::write_text(&self.runtime, text, None, task).is_ok()
        });
        if !copied {
            self.set_transient_status(self.strings.paste_failed());
        }
        copied
    }

    fn paste_plain_text_to(
        &mut self,
        text: String,
        target: Option<config::TargetSnapshot>,
        compose: bool,
    ) {
        let Some(task) = PasteTask::new(&self.runtime) else {
            self.set_transient_status(self.strings.paste_failed());
            return;
        };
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
            self.set_transient_status(self.strings.paste_failed());
        } else if compose {
            self.compose_task = Some(task.serial);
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
            self.set_transient_status(self.strings.paste_failed());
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
                !sequence.task.current(&self.runtime)
                    || !platform::process::is_foreground(&sequence.target)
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
            self.set_transient_status(self.strings.paste_failed());
        }
    }

    fn sequence_snippet(&self, id: i64) -> String {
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
        self.check_sequence();
        loop {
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
            let hwnd = if self.panel_open {
                self.panel_hwnd.get()
            } else {
                0
            };
            match platform::sequence_menu::show(hwnd, &entries) {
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
            self.ocr_open = false;
            self.ocr_generation.fetch_add(1, Ordering::SeqCst);
            self.ocr_busy = false;
        }
        if self.compose_open
            && self
                .compose_entries
                .iter()
                .any(|entry| removed.contains(&entry.id))
        {
            self.compose_open = false;
        }
    }

    fn delete(&mut self, index: usize) {
        let Some(row) = self.rows.get(index).cloned() else {
            return;
        };
        self.close_hover();
        platform::panel_keys::set_details(false);
        self.details = None;
        let Some(history) = self.runtime.history() else {
            return;
        };
        if history.delete(row.summary.id).is_ok() {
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
            self.set_transient_status(self.strings.history_error());
        }
    }

    fn shutdown_and_exit(&mut self, context: &ApplicationContext<Self>) {
        self.runtime.shutdown();
        platform::panel_keys::uninstall();
        context.exit();
    }

    fn tray(&mut self, key: Key, context: &ApplicationContext<Self>) {
        match key.as_str() {
            Some("open") => self.toggle_panel(context),
            Some("pause") => self.pause_resume(),
            Some("pause5") => self.pause_minutes(5),
            Some("pause15") => self.pause_minutes(15),
            Some("pause60") => self.pause_minutes(60),
            Some("skip") => self.skip_next(),
            Some("settings") => {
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
        let Some(history) = self.runtime.history() else {
            return;
        };
        let Ok(summaries) = history.summaries(SNAPSHOT_LIMIT, 0) else {
            self.set_transient_status(self.strings.history_error());
            return;
        };
        let ids: Vec<i64> = summaries
            .iter()
            .filter(|summary| (start..=now).contains(&summary.created_at))
            .map(|summary| summary.id)
            .collect();
        if ids.is_empty() {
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
        if history.delete_ids(&ids, start, now).is_ok() {
            self.forget_ids(&ids);
            self.runtime.invalidate();
            self.refresh_usage();
            if self.query.trim().is_empty() {
                self.reload_rows();
            } else {
                self.start_search();
            }
            self.set_transient_status(self.strings.history_cleared());
        } else {
            self.set_transient_status(self.strings.history_error());
        }
    }

    fn clear_all(&mut self) {
        let Some(history) = self.runtime.history() else {
            return;
        };
        if history.clear().is_ok() {
            if let Some(queue) = self.thumbnails.as_ref() {
                queue.clear();
            }
            self.sequence = None;
            self.close_quicklook();
            self.close_hover();
            self.compose_open = false;
            if self.ocr_open {
                self.ocr_open = false;
                self.ocr_generation.fetch_add(1, Ordering::SeqCst);
                self.ocr_busy = false;
            }
            self.runtime.invalidate();
            self.refresh_usage();
            self.searching = false;
            self.rows.clear();
            self.checked.clear();
            self.selected = None;
            self.set_transient_status(self.strings.history_cleared());
        } else {
            self.set_transient_status(self.strings.history_error());
        }
    }

    fn handle_event(&mut self, event: UiEvent, context: &ApplicationContext<Self>) {
        match event {
            UiEvent::OpenRequested => self.toggle_panel(context),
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
                if let Some(history) = self.runtime.history() {
                    if self.settings_error.is_none() {
                        let _ = history.prune(&self.runtime.retention());
                    }
                    self.thumbnails = Some(core::thumbnail::ThumbnailQueue::new(
                        history,
                        self.tx.clone(),
                    ));
                }
                self.refresh_usage();
                self.reload_rows();
                self.runtime.start_capture();
            }
            UiEvent::StorageError => {
                self.set_transient_status(self.strings.storage_error());
            }
            UiEvent::Captured => {
                self.refresh_usage();
                if self.query.trim().is_empty() {
                    self.reload_rows();
                } else {
                    self.start_search();
                }
            }
            UiEvent::CaptureProblem(CaptureProblem::TooLarge) => {
                self.set_transient_status(self.strings.capture_too_large());
            }
            UiEvent::CaptureProblem(_) => {
                self.set_transient_status(self.strings.capture_read_failed());
            }
            UiEvent::CaptureSlow => {
                self.set_transient_status(self.strings.reading_slow());
            }
            UiEvent::CaptureFinished => {}
            UiEvent::SkippedCopy => {}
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
                        let message = match other {
                            PasteOutcome::CancelStale => self.strings.paste_stale(),
                            PasteOutcome::CancelClipboardChanged => {
                                self.strings.paste_clipboard_changed()
                            }
                            PasteOutcome::CancelTargetChanged => {
                                self.strings.paste_target_changed()
                            }
                            PasteOutcome::CancelTargetExited => self.strings.paste_target_exited(),
                            PasteOutcome::CancelModifiersHeld => {
                                self.strings.paste_modifiers_held()
                            }
                            PasteOutcome::Pasted
                            | PasteOutcome::Copied
                            | PasteOutcome::CopiedElevation => unreachable!(),
                            PasteOutcome::Failed => self.strings.paste_failed(),
                        };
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
                        .settings()
                        .shortcut(Shortcut::Panel)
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
                if task != self.runtime.paste_serial.load(Ordering::SeqCst) {
                    return;
                }
                if self.compose_task == Some(task) {
                    self.compose_task = None;
                    if matches!(
                        outcome,
                        PasteOutcome::Copied | PasteOutcome::Pasted | PasteOutcome::CopiedElevation
                    ) {
                        self.compose_open = false;
                        self.compose_target = None;
                    }
                }
                // Successful automatic paste and an explicit "copy" command
                // need no extra window; keep feedback only for failures and
                // the automatic-paste fallback to manual Ctrl+V.
                let text = match outcome {
                    PasteOutcome::Pasted => return,
                    PasteOutcome::Copied if explicit_copy => return,
                    PasteOutcome::Copied => self.strings.paste_copied(),
                    PasteOutcome::CopiedElevation => self.strings.paste_requires_elevation(),
                    PasteOutcome::CancelStale => self.strings.paste_stale(),
                    PasteOutcome::CancelClipboardChanged => self.strings.paste_clipboard_changed(),
                    PasteOutcome::CancelTargetChanged => self.strings.paste_target_changed(),
                    PasteOutcome::CancelTargetExited => self.strings.paste_target_exited(),
                    PasteOutcome::CancelModifiersHeld => self.strings.paste_modifiers_held(),
                    PasteOutcome::Failed => self.strings.paste_failed(),
                };
                self.set_transient_status(text);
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
                let thumbnails = self.cached_thumbnails();
                let strings = self.strings;
                self.rows = rows
                    .into_iter()
                    .map(|result| {
                        let id = result.summary.id;
                        let mut row = row_from_result(result, strings);
                        row.thumbnail = thumbnails.get(&id).cloned();
                        row
                    })
                    .collect();
                self.selected = (!self.rows.is_empty()).then_some(0);
                self.checked.clear();
                if self.status_until.is_none() {
                    self.status = None;
                }
                self.request_thumbnails();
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
                self.rows.clear();
                self.selected = None;
                self.set_transient_status(self.strings.history_error());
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
                let image = image.map(Rc::new);
                let dimensions = image
                    .as_ref()
                    .and_then(|data| platform::image::dimensions(data.as_slice()));
                let dpi = platform::process::window_work_area(self.panel_hwnd.get())
                    .map(|(_, dpi)| dpi)
                    .unwrap_or(96) as f64
                    / 96.0;
                let mut resize = None;
                if let Some(hover) = self.hover.as_mut() {
                    if hover.id != id {
                        return;
                    }
                    hover.loaded = true;
                    hover.image = image;
                    hover.image_size = dimensions;
                    let s = hover.scale;
                    let pad = HOVER_PADDING * s;
                    let header = HOVER_HEADER_HEIGHT * s;
                    let gap = HOVER_HEADER_GAP * s;
                    let mut width = hover.width;
                    let mut height = hover.height;
                    let mut display = None;
                    if hover.image.is_some() {
                        if let Some((pixel_width, pixel_height)) = dimensions {
                            let natural_width = (pixel_width as f64 / dpi).max(1.0);
                            let natural_height = (pixel_height as f64 / dpi).max(1.0);
                            let max_width = (HOVER_WIDTH * s - 2.0 * pad).max(40.0);
                            let max_height = (HOVER_IMAGE_HEIGHT * s).max(40.0);
                            let fit = (max_width / natural_width)
                                .min(max_height / natural_height)
                                .min(1.0);
                            let display_width = (natural_width * fit).max(1.0);
                            let display_height = (natural_height * fit).max(1.0);
                            width = (display_width + 2.0 * pad).max(HOVER_MIN_WIDTH * s);
                            height = 2.0 * pad + header + gap + display_height;
                            display = Some((display_width, display_height));
                        }
                    } else {
                        width = HOVER_MIN_WIDTH * s;
                        height =
                            (HOVER_PADDING * 2.0 + HOVER_HEADER_HEIGHT + HOVER_HEADER_GAP + 36.0)
                                * s;
                    }
                    resize = Some((hover.index, width, height, display));
                }
                if let Some((index, width, height, display)) = resize {
                    let position = self.hover_geometry(index, width, height);
                    let indicator_side = self.hover_indicator_side(position, width);
                    if let Some(hover) = self.hover.as_mut() {
                        hover.width = width;
                        hover.height = height;
                        hover.image_display = display;
                        hover.position = position;
                        hover.indicator_side = indicator_side;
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
            UiEvent::ThumbnailReady { id, image } => {
                if let Some(row) = self.rows.iter_mut().find(|row| row.summary.id == id) {
                    row.thumbnail = image.map(Rc::new);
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
                HotkeyAction::Panel => self.toggle_panel(context),
                HotkeyAction::Pause => self.pause_resume(),
            },
            UiEvent::UpdateStatus(status) => {
                let updating = status.starts_with("Downloading update")
                    || status.starts_with("Verifying update")
                    || status.starts_with("Extracting update")
                    || status.starts_with("Installing update");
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
                if !updating {
                    self.update_busy = false;
                }
                self.update_status = status.clone();
                self.set_transient_status(status);
            }
            UiEvent::UpdateAvailable(release) => {
                self.update_release = release;
                if self.update_release.is_none() {
                    self.update_busy = false;
                }
            }
            UiEvent::UpdateInstalled => {
                self.update_busy = false;
                self.update_status = self
                    .strings
                    .t("更新已就绪，正在重启…", "Update ready, restarting…")
                    .to_string();
                context.exit();
            }
        }
    }

    fn panel_input(&self, context: &ApplicationViewContext<Self>) -> PanelInput {
        let rows = self.rows.clone();
        let strings = self.strings;
        let target = self.panel_target.clone();
        let (target_work, target_dpi) = platform::process::work_area(target.as_ref());
        let scale = self.settings().panel_scale as f64 / 100.0;
        let width = PANEL_WIDTH;
        let filter_height = if self.filters_open { 40.0 } else { 0.0 };
        let height = if rows.is_empty() {
            EMPTY_LIST_HEIGHT + SEARCH_HEIGHT + filter_height + FOOTER_HEIGHT
        } else {
            let visible = rows
                .len()
                .min(self.settings().visible_rows)
                .min(*config::VISIBLE_ROWS.end());
            SEARCH_HEIGHT + filter_height + visible as f64 * ROW_HEIGHT + FOOTER_HEIGHT
        } + 2.0; // Outer 1 px stroke on both sides.
        let saved = self.settings().panel_position;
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
        let physical_width = (width * scale * dpi as f64 / 96.0) as i32;
        let physical_height = (height * scale * dpi as f64 / 96.0) as i32;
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
            rows: Rc::new(rows),
            checked: Rc::new(self.checked.iter().copied().collect()),
            filters_open: self.filters_open,
            quicklook_open: self.quicklook.is_some(),
            selected: self.selected,
            query: self.query.clone(),
            status: if self.searching && self.rows.is_empty() {
                Some(self.strings.searching().to_string())
            } else if self.status.is_some() {
                self.status.clone()
            } else if self.settings().paused {
                Some(self.strings.paused().to_string())
            } else {
                None
            },
            height: height * scale,
            width: width * scale,
            scale,
            focus_serial: self.panel_focus_serial,
            actions_serial: self.actions_serial,
            visual_epoch: self.visual_epoch,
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
        let (mut settings, settings_error) = match platform::storage::load_settings() {
            SettingsLoad::Loaded(settings) => (*settings, None),
            SettingsLoad::Missing => (Settings::default(), None),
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
            hover_token: Arc::new(AtomicU64::new(0)),
            ocr_hwnd: Rc::new(Cell::new(0)),
            ocr_target: None,
            rows: Vec::new(),
            checked: Vec::new(),
            filters_open: false,
            selected: Some(0),
            query: String::new(),
            status: None,
            status_until: None,
            history_ready: false,
            settings_error,
            settings_open: false,
            visual_epoch: 0,
            onboarding_open: false,
            sequence: None,
            quicklook: None,
            compose_task: None,
            search_token: Arc::new(AtomicU64::new(0)),
            searching: false,
            update_status: String::new(),
            update_release: None,
            update_busy: false,
            next_expiration: None,
            usage_text: String::new(),
            ocr_open: false,
            ocr_id: 0,
            ocr_generation: Arc::new(AtomicU64::new(0)),
            quicklook_token: Arc::new(AtomicU64::new(0)),
            thumbnails: None,
            thumbnail_token: Arc::new(AtomicU64::new(0)),
            ocr_text: Rc::from(""),
            ocr_status: String::new(),
            ocr_busy: false,
            ocr_error: None,
            compose_open: false,
            compose_target: None,
            compose_entries: Rc::new(Vec::new()),
            compose_order: MergeOrder::Selection,
            compose_separator: Separator::Newline,
            compose_transform: None,
            strings,
        };
        for action in Shortcut::ALL {
            let key = settings.shortcut(action);
            if app.hotkeys.register(action, key).is_err() {
                app.set_transient_status(
                    app.strings
                        .hotkey_unavailable(&key.map(display_hotkey).unwrap_or_default()),
                );
            }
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
        let due = app.settings_error.is_none()
            && settings.auto_check_updates
            && settings
                .last_update_check_ms
                .is_none_or(|last| now_millis() - last > 86_400_000);
        if due {
            settings.last_update_check_ms = Some(now_millis());
            app.runtime.update_settings(settings.clone());
            app.persist_settings(&settings);
            platform::update::spawn_check(Arc::clone(&runtime));
        }
        let sender = context.sender();
        app.ticker = Ticker::new(UI_TICK_INTERVAL, move || {
            let _ = sender.send(RootMsg::Tick);
        });
        if !settings.has_seen_onboarding {
            app.onboarding_open = true;
            context.show_window("onboarding");
        }
        let init_runtime = Arc::clone(&runtime);
        let init_tx = tx.clone();
        std::thread::Builder::new()
            .name("clipmini-storage".into())
            .spawn(move || match platform::storage::load_or_create_history() {
                Ok(history) => {
                    init_runtime.install_history(Arc::new(history));
                    let _ = init_tx.send(UiEvent::StorageReady);
                }
                Err(_) => {
                    let _ = init_tx.send(UiEvent::StorageError);
                }
            })
            .ok();
        app
    }

    fn update(&mut self, message: RootMsg, context: &ApplicationContext<Self>) {
        match message {
            RootMsg::Tick => {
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
                    let mut next = settings;
                    next.paused = false;
                    next.pause_until_ms = None;
                    self.runtime.update_settings(next.clone());
                    self.runtime.set_paused(false);
                    self.persist_settings(&next);
                    self.set_transient_status(self.strings.resumed());
                }
                if let Some(until) = self.status_until
                    && (now_millis() >= until || self.status.is_none())
                {
                    self.status_until = None;
                    self.status = None;
                }
                if self.settings_error.is_none()
                    && self
                        .next_expiration
                        .is_some_and(|deadline| deadline <= now_millis())
                    && let Some(history) = self.runtime.history()
                {
                    self.next_expiration = Some(now_millis() + 30_000);
                    if history.prune(&self.runtime.retention()).is_ok() {
                        self.runtime.invalidate();
                        self.refresh_usage();
                        self.start_search();
                    } else {
                        self.set_transient_status(self.strings.history_error());
                    }
                }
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
                if self.panel_open && self.quicklook.is_none() {
                    self.poll_hover();
                    let hover_hwnd = self.hover_hwnd.get();
                    if self.hover.is_some()
                        && hover_hwnd != 0
                        && platform::process::foreground_hwnd() == hover_hwnd
                    {
                        platform::process::activate_window(self.panel_hwnd.get());
                    }
                    if self.hover.is_none() {
                        if let (Some((id, index)), Some(due)) = (self.hover_target, self.hover_due)
                            && now_millis() >= due
                            && self.rows.get(index).is_some_and(|row| row.summary.id == id)
                        {
                            self.show_hover(index);
                            if self.hover.is_some() {
                                context.show_window("hover");
                            }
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
            RootMsg::TogglePanel => self.toggle_panel(context),
            RootMsg::Panel(event) => match event {
                PanelEvent::Query(query) => {
                    if query != self.query {
                        self.query = query;
                        self.close_hover();
                        if self.quicklook.is_some() {
                            self.close_quicklook();
                        }
                        self.start_search();
                    }
                }
                PanelEvent::Select(index) => {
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
                    if self.panel_open && self.details.is_none() && !key.ends_with(":actions") {
                        self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
                    }
                }
                PanelEvent::CloseHover => self.close_hover(),
                PanelEvent::RowContext(index) => {
                    self.selected = Some(index);
                    self.close_hover();
                }
                PanelEvent::CloseDetails => {
                    platform::panel_keys::set_details(false);
                    self.details = None;
                    self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
                }
                PanelEvent::QuickLook(index) => self.toggle_quicklook(index, context),
                PanelEvent::QuickLookHover(index) => {
                    let index = self.hover.as_ref().map_or(index, |hover| hover.index);
                    if self.hover.is_some() && self.rows.get(index).is_some() {
                        self.selected = Some(index);
                    }
                    self.toggle_quicklook(index, context);
                }
                PanelEvent::Delete(index) => self.delete(index),
            },
            RootMsg::Tray(key) => self.tray(key, context),
            RootMsg::OpenDataDir => platform::storage::open_data_dir(),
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
                self.close_quicklook();
                if self.panel_open {
                    platform::process::activate_window(self.panel_hwnd.get());
                    self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
                }
            }
            RootMsg::QuickLookNavigate(delta) => {
                if self.quicklook.is_some() && !self.rows.is_empty() {
                    let current = self.selected.unwrap_or(0) as i32;
                    let next = (current + delta).clamp(0, (self.rows.len() - 1) as i32) as usize;
                    self.selected = Some(next);
                    self.open_quicklook(next, context, false);
                }
            }
            RootMsg::QuickLookCopy(id, text) => {
                let Some(state) = self.quicklook.as_ref().filter(|state| state.id == id) else {
                    return;
                };
                if let Some(text) = text {
                    if state.loaded {
                        self.copy_text(&text);
                    }
                } else {
                    self.replay_entry(id, false, true);
                }
            }
            RootMsg::QuickLookCopyImage(id, rect) => {
                if !self
                    .quicklook
                    .as_ref()
                    .is_some_and(|state| state.id == id && state.loaded)
                {
                    return;
                }
                let Some(history) = self.runtime.history() else {
                    self.set_transient_status(self.strings.storage_unavailable());
                    return;
                };
                let Some(task) = PasteTask::new(&self.runtime) else {
                    self.set_transient_status(self.strings.paste_failed());
                    return;
                };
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
                                platform::image::crop_png(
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
                if spawned.is_err() {
                    self.set_transient_status(self.strings.paste_failed());
                }
            }
            RootMsg::QuickLookPaste => {
                if let Some(state) = self.quicklook.as_ref() {
                    let id = state.id;
                    if let Some(index) = self.rows.iter().position(|row| row.summary.id == id) {
                        self.close_quicklook();
                        self.paste(index, false, false, context);
                    }
                }
            }
            RootMsg::QuickLookPasteText(text) => {
                let target = self.panel_target.clone();
                self.close_quicklook();
                if self.panel_open {
                    self.close_panel(false);
                }
                self.paste_plain_text_to(text, target, false);
            }
            RootMsg::QuickLookOcr(selection) => {
                let Some(quicklook) = self.quicklook.as_ref() else {
                    return;
                };
                let id = quicklook.id;
                self.start_ocr(id, selection, context);
            }
            RootMsg::ComposeOrder(order) => self.compose_order = order,
            RootMsg::ComposeSeparator(separator) => self.compose_separator = separator,
            RootMsg::ComposeTransform(transform) => self.compose_transform = transform,
            RootMsg::ComposeCopy(text) => {
                if self.copy_text(&text) {
                    self.compose_open = false;
                    self.compose_target = None;
                }
            }
            RootMsg::ComposePaste(text) => {
                self.paste_plain_text_to(text, self.compose_target.clone(), true)
            }
            RootMsg::CloseCompose => {
                self.compose_open = false;
                self.compose_target = None;
                if let Some(task) = self.compose_task.take() {
                    let _ = self.runtime.paste_serial.compare_exchange(
                        task,
                        task.wrapping_add(1),
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    );
                }
            }
            RootMsg::CloseOcr => {
                self.ocr_open = false;
                self.ocr_generation.fetch_add(1, Ordering::SeqCst);
                self.ocr_target = None;
                self.ocr_busy = false;
                if self.panel_open {
                    platform::process::activate_window(self.panel_hwnd.get());
                    self.panel_focus_serial = self.panel_focus_serial.wrapping_add(1);
                }
            }
            RootMsg::OcrCopy(text) => {
                self.copy_text(&text);
            }
            RootMsg::OcrPaste(text) => {
                let target = self.ocr_target.take();
                self.ocr_open = false;
                if self.panel_open {
                    self.close_panel(false);
                    self.checked.clear();
                    self.status_until = None;
                    self.status = None;
                }
                self.paste_plain_text_to(text, target, false);
            }
            RootMsg::SettingsChanged(settings) => self.save_settings(*settings),
            RootMsg::ClearHistory => self.clear_all(),
            RootMsg::CheckUpdates => {
                if self.update_busy {
                    return;
                }
                self.update_status = self.strings.checking_updates().to_string();
                self.update_release = None;
                platform::update::spawn_check(Arc::clone(&self.runtime));
            }
            RootMsg::InstallUpdate => {
                let Some(release) = self.update_release.clone() else {
                    return;
                };
                if self.update_busy {
                    return;
                }
                self.update_busy = true;
                self.update_status = self
                    .strings
                    .t("正在下载更新…", "Downloading update…")
                    .to_string();
                platform::update::spawn_install(Arc::clone(&self.runtime), release);
            }
            RootMsg::OnboardingDone => {
                self.onboarding_open = false;
                let mut settings = self.settings();
                settings.has_seen_onboarding = true;
                self.save_settings(settings);
            }
        }
    }

    fn view(&self, _input: &(), context: &ApplicationViewContext<Self>) -> ApplicationView {
        let icon = icon_path();
        let strings = self.strings;
        let paused = self.settings().paused;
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
        let menu = Menu::new(
            [
                MenuItem::item("open", strings.open_history()),
                MenuItem::separator("sep1"),
                MenuItem::item("pause", pause_label),
                MenuItem::item("pause5", strings.pause_for(5)),
                MenuItem::item("pause15", strings.pause_for(15)),
                MenuItem::item("pause60", strings.pause_for(60)),
                MenuItem::item("skip", strings.skip_next()),
                MenuItem::separator("sep2"),
                MenuItem::item("settings", settings_label),
                MenuItem::separator("sep3"),
                MenuItem::item("clearHour", strings.clear_hour()),
                MenuItem::item("clearToday", strings.clear_today()),
                MenuItem::item("clearAll", strings.clear_all()),
                MenuItem::separator("sep4"),
                MenuItem::item("quit", strings.quit()),
            ],
            context.callback(RootMsg::Tray),
        );
        let tooltip = if let Some(text) = self.status.as_deref().filter(|_| !self.panel_open) {
            format!("Clipmini — {text}")
        } else if paused {
            format!("Clipmini — {}", strings.paused())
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
                    on_recover: context.callback(|_| RootMsg::SaveRecoveredSettings),
                    settings: self.settings(),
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
                    update_status: self.update_status.clone(),
                    usage: if self.usage_text.is_empty() {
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
                    on_done: context.callback(|_| RootMsg::OnboardingDone),
                    visual_epoch: self.visual_epoch,
                },
            );
        }
        if self.compose_open {
            view = view.window::<ui::compose::ComposeWindow>(
                "compose",
                ui::compose::ComposeInput {
                    entries: Rc::clone(&self.compose_entries),
                    order: self.compose_order,
                    separator: self.compose_separator.clone(),
                    transform: self.compose_transform,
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
                    status: self.ocr_status.clone(),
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
                    image: hover.image.as_ref().map(Rc::clone),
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
            let id = quicklook.id;
            view = view.window::<ui::quicklook::QuickLookWindow>(
                "quicklook",
                ui::quicklook::QuickLookInput {
                    id: quicklook.id,
                    loaded: quicklook.loaded,
                    preview: Rc::clone(&quicklook.preview),
                    title: quicklook.title.clone(),
                    strings,
                    position: quicklook.position,
                    hwnd: Rc::clone(&self.quicklook_hwnd),
                    on_close: context.callback(|_| RootMsg::CloseQuickLook),
                    on_copy: context.callback(move |text| RootMsg::QuickLookCopy(id, text)),
                    on_copy_image_selection: context
                        .callback(move |rect| RootMsg::QuickLookCopyImage(id, rect)),
                    on_paste: context.callback(|_| RootMsg::QuickLookPaste),
                    on_paste_text: context.callback(RootMsg::QuickLookPasteText),
                    on_ocr: context.callback(RootMsg::QuickLookOcr),
                    on_navigate: context.callback(RootMsg::QuickLookNavigate),
                    visual_epoch: self.visual_epoch,
                },
            );
        }
        view
    }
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
                if capture.mode == clipmini::SaveMode::TableText
                    && let Some(table) = clipmini::table::Table::parse(&text)
                {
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

fn digit_row(index: u8) -> usize {
    usize::from(index).saturating_sub(1)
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
        thumbnail: None,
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
    fn ctrl_digits_are_one_based_in_the_message() {
        assert_eq!(super::digit_row(1), 0);
        assert_eq!(super::digit_row(9), 8);
        assert_eq!(super::digit_row(10), 9);
    }

    #[test]
    fn sequence_advance_resets_manual_copy_and_clamps_back() {
        let mut sequence = super::SequenceState {
            ids: vec![1, 2, 3],
            item: 0,
            target: crate::config::TargetSnapshot {
                pid: 1,
                hwnd: 1,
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
