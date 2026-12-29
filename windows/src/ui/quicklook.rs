//! Quick look window for text, images and table text.

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use super::quicklook_doc::*;
use clipmini::table::Table;
use windows_reactor::*;

use crate::config::{PANEL_CORNER_RADIUS, QUICKLOOK_HEIGHT, QUICKLOOK_WIDTH};
use crate::ui::font::{self, WithUiFont};
use crate::ui::strings::Strings;

const IMAGE_MARGIN: f64 = 8.0;
const TRACK: f64 = 12.0;
const FIND_HIGHLIGHT: Color = Color::argb(0x55, 0, 120, 215);
const IMAGE_SELECTION_FILL: Color = Color::argb(0x33, 0, 120, 215);
const ZOOM_MIN: f64 = 0.1;
const ZOOM_MAX: f64 = 8.0;
const ZOOM_STEP: f64 = 1.25;
const VK_F3: VirtualKey = VirtualKey(0x72);

#[derive(Clone, PartialEq)]
pub enum Preview {
    Text(String),
    Image(EncodedImage),
    Table(String),
}

impl Preview {
    fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) | Self::Table(text) => Some(text),
            Self::Image(_) => None,
        }
    }
}

#[derive(Clone)]
pub enum ExportSlice {
    Text {
        doc: Arc<TextDocument>,
        range: Range<usize>,
    },
    Grid {
        grid: Arc<GridIndex>,
        rows: Range<usize>,
        cols: Range<usize>,
    },
}

impl ExportSlice {
    /// Call on the paste or copy worker, after freezing the clipboard baseline.
    pub fn materialize(self) -> Option<String> {
        match self {
            Self::Text { doc, range } => doc.text().get(range).map(str::to_owned),
            Self::Grid { grid, rows, cols } => grid.export_range(rows, cols),
        }
    }
}

#[derive(Clone)]
pub struct QuickLookSelectionAction {
    pub id: i64,
    pub paste: bool,
    pub slice: ExportSlice,
}

fn same_arc<T>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

#[derive(Clone)]
pub struct QuickLookInput {
    pub id: i64,
    pub loaded: bool,
    /// Shared so rebuilding the root view does not copy a large preview.
    pub preview: Rc<Preview>,
    /// The root builds the full document and optional grid on its preview worker.
    pub doc: Option<Arc<TextDocument>>,
    pub grid: Option<Arc<GridIndex>>,
    pub on_export_slice: Callback<QuickLookSelectionAction>,
    pub on_paste_image: Callback<(i64, [u32; 4])>,
    pub title: String,
    pub strings: Strings,
    pub position: ScreenPoint,
    pub size: (f64, f64),
    pub hwnd: Rc<Cell<isize>>,
    pub on_close: Callback<()>,
    pub on_copy: Callback<i64>,
    pub on_paste: Callback<i64>,
    /// `None` selects the whole image, `Some([x, y, w, h])` a rectangle in
    /// preview pixels.
    pub on_ocr: Callback<(i64, Option<[u32; 4]>)>,
    /// Crops the preview image to `[x, y, w, h]` pixels and copies the PNG.
    pub on_copy_image_selection: Callback<(i64, [u32; 4])>,
    pub on_navigate: Callback<i32>,
    pub feedback: Option<(String, bool)>,
    pub visual_epoch: u64,
}

pub type WindowInput = QuickLookInput;

impl PartialEq for QuickLookInput {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.loaded == other.loaded
            && Rc::ptr_eq(&self.preview, &other.preview)
            && same_arc(&self.doc, &other.doc)
            && same_arc(&self.grid, &other.grid)
            && self.on_export_slice == other.on_export_slice
            && self.on_paste_image == other.on_paste_image
            && self.title == other.title
            && self.strings == other.strings
            && self.position == other.position
            && self.size == other.size
            && Rc::ptr_eq(&self.hwnd, &other.hwnd)
            && self.on_close == other.on_close
            && self.on_copy == other.on_copy
            && self.on_paste == other.on_paste
            && self.on_ocr == other.on_ocr
            && self.on_copy_image_selection == other.on_copy_image_selection
            && self.on_navigate == other.on_navigate
            && self.feedback == other.feedback
            && self.visual_epoch == other.visual_epoch
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BodyMode {
    Text,
    Image,
    Grid,
    TableOutput,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GridRegion {
    rows: Range<usize>,
    cols: Range<usize>,
}

impl GridRegion {
    fn corners(first: (usize, usize), last: (usize, usize)) -> Self {
        Self {
            rows: first.0.min(last.0)..first.0.max(last.0) + 1,
            cols: first.1.min(last.1)..first.1.max(last.1) + 1,
        }
    }

    fn contains(&self, row: usize, col: usize) -> bool {
        self.rows.contains(&row) && self.cols.contains(&col)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GridAnchor {
    Cell(usize, usize),
    Column(usize),
    Row(usize),
    All,
}

impl GridAnchor {
    fn from_hit(hit: GridHit) -> Option<Self> {
        match hit {
            GridHit::Cell(row, col) => Some(Self::Cell(row, col)),
            GridHit::Column(col) => Some(Self::Column(col)),
            GridHit::Row(row) => Some(Self::Row(row)),
            GridHit::All => Some(Self::All),
            GridHit::Outside => None,
        }
    }

    fn region(self, to: (usize, usize), rows: usize, cols: usize) -> GridRegion {
        if rows == 0 || cols == 0 {
            return GridRegion {
                rows: 0..0,
                cols: 0..0,
            };
        }
        match self {
            Self::Cell(row, col) => GridRegion::corners((row, col), to),
            Self::Column(col) => GridRegion::corners((0, col), (rows - 1, to.1)),
            Self::Row(row) => GridRegion::corners((row, 0), (to.0, cols - 1)),
            Self::All => GridRegion {
                rows: 0..rows,
                cols: 0..cols,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunKind {
    Normal,
    Find,
    Current,
    Selected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RunStyle {
    kind: RunKind,
    bold: bool,
}

type Point = (f64, f64);
type DragId = (u32, u64);
type FocusedAction = Rc<Cell<Option<&'static str>>>;

#[derive(Default, Clone)]
struct DragGuard {
    drag_seq: Rc<Cell<u64>>,
    pointer_drag_guard: Rc<Cell<Option<DragId>>>,
}

impl DragGuard {
    fn press(&self, pointer: u32) -> DragId {
        let seq = self.drag_seq.get().wrapping_add(1);
        self.drag_seq.set(seq);
        self.pointer_drag_guard.set(Some((pointer, seq)));
        (pointer, seq)
    }
    fn current(&self) -> Option<DragId> {
        self.pointer_drag_guard.get()
    }
    fn blocked(&self) -> bool {
        self.current().is_some()
    }
    fn commit(&self, id: DragId) {
        if self.current() == Some(id) {
            self.pointer_drag_guard.set(None);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DragPhase {
    Press,
    Move,
    Release,
    Lost,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScrollInput {
    Delta(f64, f64),
    Page(f64),
    Edge { end: bool, both: bool },
    Track { horizontal: bool, fraction: f64 },
}

impl ScrollInput {
    fn key(event: KeyEventInfo) -> Option<Self> {
        let ctrl = event.modifiers.contains(InputModifiers::CONTROL);
        Some(match event.key {
            VirtualKey::PAGE_UP => Self::Page(-1.0),
            VirtualKey::PAGE_DOWN => Self::Page(1.0),
            VirtualKey::LEFT => Self::Delta(-4.0 * TEXT_CELL_WIDTH, 0.0),
            VirtualKey::RIGHT => Self::Delta(4.0 * TEXT_CELL_WIDTH, 0.0),
            VirtualKey::HOME | VirtualKey::END => Self::Edge {
                end: event.key == VirtualKey::END,
                both: ctrl,
            },
            _ => return None,
        })
    }
    fn wheel(event: PointerWheelEventInfo) -> Self {
        let step = event.delta as f64 / 120.0 * (3.0 * TEXT_LINE_HEIGHT);
        if event.horizontal {
            Self::Delta(step, 0.0)
        } else if event.modifiers.contains(InputModifiers::SHIFT) {
            Self::Delta(-step, 0.0)
        } else {
            Self::Delta(0.0, -step)
        }
    }
    fn target(self, mut view: Viewport, extent: Point) -> Point {
        let (dx, dy) = match self {
            Self::Delta(x, y) => (x, y),
            Self::Page(n) => (0.0, view.height * n),
            Self::Edge { end, both } => {
                view.x = if end { extent.0 } else { 0.0 };
                if both {
                    view.y = if end { extent.1 } else { 0.0 };
                }
                (0.0, 0.0)
            }
            Self::Track {
                horizontal,
                fraction,
            } => {
                if horizontal {
                    view.x = (extent.0 - view.width) * fraction;
                } else {
                    view.y = (extent.1 - view.height) * fraction;
                }
                (0.0, 0.0)
            }
        };
        view.scroll_by(dx, dy, extent);
        (view.x, view.y)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ScrollId {
    req_id: u64,
    doc_gen: u64,
    scroll_serial: u64,
}

#[derive(Clone, Copy, Debug)]
struct PendingScroll {
    hit: (usize, usize),
    retried: bool,
}

#[derive(Default)]
struct ScrollState {
    view: Viewport,
    scroll_serial: u64,
    user_scroll_epoch: u64,
    req_id: u64,
    pending_find_scroll: Option<PendingScroll>,
    in_flight_programmatic_target: Rc<Cell<Option<Point>>>,
    pending_user_scroll_target: Option<Point>,
}

impl ScrollState {
    fn ready(&self) -> bool {
        self.view.width > 0.0 && self.view.height > 0.0
    }
    fn invalidate(&mut self) {
        self.req_id = self.req_id.wrapping_add(1);
        self.pending_find_scroll = None;
        self.pending_user_scroll_target = None;
        self.in_flight_programmatic_target.set(None);
    }
    fn reset(&mut self) {
        self.invalidate();
        self.view = Viewport::default();
        self.scroll_serial = self.scroll_serial.wrapping_add(1);
    }
    fn user_scrolled(&mut self) {
        self.user_scroll_epoch = self.user_scroll_epoch.wrapping_add(1);
        self.invalidate();
    }
    fn observe(&mut self, serial: u64, m: ScrollViewMetrics) -> bool {
        if serial != self.scroll_serial {
            return false;
        }
        if m.user_initiated {
            self.user_scrolled();
        }
        self.view = Viewport {
            x: m.horizontal_offset,
            y: m.vertical_offset,
            width: m.viewport_width,
            height: m.viewport_height,
        };
        true
    }
    fn queue_find(&mut self, hit: (usize, usize), started: Option<u64>) {
        if started.is_none_or(|epoch| epoch == self.user_scroll_epoch) {
            // A new hit can arrive between a zero-size layout and completion
            // of the previous request. Retire that completion immediately.
            self.invalidate();
            self.pending_find_scroll = Some(PendingScroll {
                hit,
                retried: false,
            });
        }
    }
    fn relative(&mut self, input: ScrollInput, extent: Point, virtual_mode: bool) -> Point {
        // The first override is relative to the visible viewport, never an
        // outstanding find target. Later deltas accumulate until completion.
        let mut base = self.view;
        if let Some((x, y)) = self.pending_user_scroll_target {
            base.x = x;
            base.y = y;
        }
        let target = input.target(base, extent);
        self.user_scrolled();
        if virtual_mode {
            (self.view.x, self.view.y) = target;
        } else {
            self.pending_user_scroll_target = Some(target);
        }
        target
    }
    fn id(&self, doc_gen: u64) -> ScrollId {
        ScrollId {
            req_id: self.req_id,
            doc_gen,
            scroll_serial: self.scroll_serial,
        }
    }
    fn begin(&mut self, doc_gen: u64, target: Point) -> ScrollId {
        self.req_id = self.req_id.wrapping_add(1);
        self.in_flight_programmatic_target.set(Some(target));
        self.id(doc_gen)
    }
    fn finish(&mut self, id: ScrollId, doc_gen: u64, metrics: Option<ScrollViewMetrics>) -> bool {
        if id != self.id(doc_gen) || self.in_flight_programmatic_target.take().is_none() {
            return false;
        }
        self.pending_user_scroll_target = None;
        if let Some(m) = metrics {
            self.observe(id.scroll_serial, m);
        }
        if (metrics.is_none() || !self.ready())
            && let Some(pending) = &mut self.pending_find_scroll
            && !pending.retried
        {
            pending.retried = true;
            return true;
        }
        self.pending_find_scroll = None;
        false
    }
}

#[derive(Default)]
struct Generation(Arc<AtomicU64>);
impl Generation {
    fn id(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
    fn bump(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
    fn cancellation(&self) -> impl Fn() -> bool + Send + 'static {
        let id = self.id();
        let current = self.0.clone();
        move || current.load(Ordering::Relaxed) != id
    }
}
impl Drop for Generation {
    fn drop(&mut self) {
        self.bump();
    }
}

#[derive(Default)]
struct Search {
    generation: Generation,
    timer: Option<ComponentTimer>,
    query: Rc<str>,
    started_scroll_epoch: u64,
    busy: bool,
    failed: bool,
    results: Arc<FindResult>,
    index: usize,
}
impl Search {
    fn cancel(&mut self) {
        self.generation.bump();
        self.timer = None;
        self.busy = false;
        self.failed = false;
        self.results = Arc::default();
        self.index = 0;
    }
    fn hit(&self) -> Option<(usize, usize)> {
        self.results.indexed_matches.get(self.index).copied()
    }
    fn complete(&mut self, id: u64, result: Option<Arc<FindResult>>) -> bool {
        if id != self.generation.id() {
            return false;
        }
        self.busy = false;
        self.failed = result.is_none();
        self.results = result.unwrap_or_default();
        true
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct TransposeRequest {
    req_id: u64,
    doc_gen: u64,
    mode: BodyMode,
    selection: Option<GridRegion>,
}

pub struct QuickLookWindow {
    entry_id: i64,
    loaded: bool,
    preview: Rc<Preview>,
    supplied_doc: Option<Arc<TextDocument>>,
    supplied_grid: Option<Arc<GridIndex>>,
    doc: Option<Arc<TextDocument>>,
    grid: Option<Arc<GridIndex>>,
    doc_gen: Generation,
    show_grid: bool,
    grid_output: Option<Arc<TextDocument>>,
    transpose_gen: Generation,
    transposing: bool,
    table_error: Option<String>,
    find_worker: Option<crate::LatestWorker>,
    transpose_worker: Option<crate::LatestWorker>,

    image: Option<EncodedImage>,
    image_size: Option<(u32, u32)>,
    zoom: f64,
    fit_image: bool,
    find_open: bool,
    find_focused: Rc<Cell<bool>>,
    focused_action: FocusedAction,
    focus_serial: u64,
    search: Search,
    scroll: ScrollState,
    drag: DragGuard,
    active_drag: Option<DragId>,
    selection: Option<(usize, usize)>,
    text_anchor: Option<usize>,
    grid_selection: Option<GridRegion>,
    grid_anchor: Option<GridAnchor>,
    image_selection: Option<[u32; 4]>,
    image_drag_anchor: Option<Point>,
    image_drag_rect: Option<(f64, f64, f64, f64)>,
    track_grab: Rc<Cell<Option<(bool, u32, f64)>>>,
    viewport_ref: ElementRef<Grid>,
    find_ref: ElementRef<TextBox>,
    scroll_ref: ElementRef<ScrollView>,
    root_ref: ElementRef<Border>,
    on_close: crate::WindowClose,
}

#[derive(Clone)]
pub enum QuickLookMessage {
    Ready,
    ToggleFind,
    CloseFind,
    Query(Rc<str>),
    Next,
    Previous,
    Escape,
    ZoomIn,
    ZoomOut,
    ResetZoom,
    ToggleGrid,
    ToggleTranspose,
    Copy,
    CopyKey,
    PasteKey,
    CopySelection,
    Paste,
    PasteSelection,
    CopyResult,
    PasteResult,
    ClearSelection,
    Ocr,
    OcrSelection,

    Drag(u64, DragPhase, DragId, PointerEventInfo, Viewport),
    Scroll(u64, ScrollInput),
    Viewport(u64, ScrollViewMetrics),
    Resize(u64, Point),
    Scrolled(ScrollId, Option<ScrollViewMetrics>),
    Find(u64),
    Found(u64, Option<Arc<FindResult>>),
    Transposed(TransposeRequest, Option<Arc<TextDocument>>),

    Close,
}

use QuickLookMessage as Msg;

type Ctx<'a> = ComponentContext<'a, QuickLookWindow>;

impl Component for QuickLookWindow {
    type Input = WindowInput;
    type Message = QuickLookMessage;

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let hwnd = Rc::clone(&input.hwnd);
        let _ = context.run_window(move |handle| {
            let raw = handle.as_raw() as isize;
            hwnd.set(raw);
            crate::platform::process::make_quicklook_window(raw);
            QuickLookMessage::Ready
        });

        let mut window = Self::initial(input);
        window.load(input, context);
        window
    }

    fn input_changed(&mut self, input: &Self::Input, context: &Ctx) {
        self.on_close.update(&input.on_close);
        if input.id != self.entry_id
            || self.loaded != input.loaded
            || !Rc::ptr_eq(&input.preview, &self.preview)
            || !same_arc(&input.doc, &self.supplied_doc)
            || !same_arc(&input.grid, &self.supplied_grid)
        {
            self.load(input, context);
        }
    }

    fn update(&mut self, message: Msg, context: &Ctx) {
        let input = context.input();
        let serial = self.scroll.scroll_serial;
        let mode = self.mode();
        if self.blocked(&message) {
            return;
        }
        match message {
            Msg::Ready => {
                if input.hwnd.get() != 0 {
                    crate::platform::process::activate_window(input.hwnd.get());
                }
                if self.focused_action.get().is_none() {
                    self.focus_serial += 1;
                }
            }
            Msg::ToggleFind => {
                if mode != BodyMode::Image && self.document().is_some() {
                    self.find_open = true;
                    self.find_focused.set(true);
                    self.focus_serial += 1;
                }
            }
            Msg::CloseFind | Msg::Escape if self.find_open => self.close_find(),
            Msg::CloseFind => {}
            Msg::Escape => {
                if self.has_selection() {
                    self.clear_selection();
                } else {
                    self.close();
                }
            }
            Msg::Close => self.close(),
            Msg::Query(query) => {
                if self.find_open && self.search.query != query {
                    self.search.query = query;
                    self.schedule_find(context);
                }
            }
            Msg::Find(id) => self.start_find(id, context),
            Msg::Found(id, result) => {
                if self.search.complete(id, result)
                    && let Some(hit) = self.search.hit()
                {
                    self.scroll
                        .queue_find(hit, Some(self.search.started_scroll_epoch));
                    self.reveal(context);
                }
            }
            Msg::Next | Msg::Previous => {
                if let Some(i) = self
                    .search
                    .results
                    .step(self.search.index, matches!(message, Msg::Next))
                {
                    self.search.index = i;
                    self.scroll
                        .queue_find(self.search.results.indexed_matches[i], None);
                    self.reveal(context);
                }
            }
            Msg::ZoomIn | Msg::ZoomOut | Msg::ResetZoom => {
                self.fit_image = false;
                self.zoom = match message {
                    Msg::ZoomIn => (self.zoom * ZOOM_STEP).min(ZOOM_MAX),
                    Msg::ZoomOut => (self.zoom / ZOOM_STEP).max(ZOOM_MIN),
                    _ => 1.0,
                };
            }
            Msg::ToggleGrid => {
                if self.grid.is_some() && self.grid_output.is_none() {
                    self.show_grid = !self.show_grid;
                    self.grid_selection = None;
                    self.reset_surface(context);
                }
            }
            Msg::ToggleTranspose => {
                if mode == BodyMode::TableOutput {
                    self.grid_output = None;
                    self.reset_surface(context);
                } else if mode == BodyMode::Grid && !self.transposing {
                    self.start_transpose(context);
                }
            }
            Msg::Transposed(request, output) => {
                if !self.accept_transpose(&request) {
                    return;
                }
                self.transposing = false;
                if let Some(doc) = output {
                    self.grid_output = Some(doc);
                    self.reset_surface(context);
                } else {
                    self.table_error = Some(
                        input
                            .strings
                            .t(
                                "无法转置，请缩小选区（上限 64 MiB）",
                                "Try a smaller selection (64 MiB limit).",
                            )
                            .into(),
                    );
                }
            }
            Msg::Copy
            | Msg::Paste
            | Msg::CopyKey
            | Msg::PasteKey
            | Msg::CopySelection
            | Msg::PasteSelection
            | Msg::CopyResult
            | Msg::PasteResult => {
                self.transfer(message, context);
            }
            Msg::ClearSelection => self.clear_selection(),
            Msg::Ocr | Msg::OcrSelection => {
                if mode == BodyMode::Image && input.loaded {
                    if matches!(message, Msg::Ocr) {
                        input.on_ocr.call((input.id, None));
                    } else if let Some(rect) = self.image_selection {
                        input.on_ocr.call((input.id, Some(rect)));
                    }
                }
            }
            Msg::Drag(s, phase, id, event, view) => {
                if s == serial && self.loaded {
                    self.handle_drag(phase, id, event, view);
                }
            }
            Msg::Viewport(s, m) => {
                if !self.scroll.observe(s, m) {
                    return;
                }
                if mode == BodyMode::Image {
                    if self.fit_image
                        && !self.drag.blocked()
                        && !self.has_selection()
                        && input.feedback.is_none()
                        && let Some(size) = self.image_size
                        && let Some(zoom) =
                            fit_image_zoom(size, m.viewport_width, m.viewport_height)
                    {
                        self.zoom = zoom;
                    }
                } else if self.scroll.in_flight_programmatic_target.get().is_none() {
                    self.reveal(context);
                }
            }
            Msg::Resize(s, (width, height)) => {
                if s != serial || width <= 0.0 || height <= 0.0 {
                    return;
                }
                let view = &mut self.scroll.view;
                view.width = width;
                view.height = height;
                let extent = self.extent();
                self.scroll.view.scroll_by(0.0, 0.0, extent);
                self.reveal(context);
            }
            Msg::Scroll(s, action) => {
                if s != serial || !self.scroll.ready() {
                    return;
                }
                let virtual_mode = self.virtual_mode();
                let target = self.scroll.relative(action, self.extent(), virtual_mode);
                if !virtual_mode {
                    self.issue_scroll(target, context);
                }
            }
            Msg::Scrolled(id, metrics) => {
                if self.scroll.finish(id, self.doc_gen.id(), metrics) {
                    self.reveal(context);
                }
            }
        }
    }

    fn view(&self, input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        let strings = input.strings;
        let mode = self.mode();
        let title = self.doc.as_ref().map_or_else(
            || input.title.chars().take(256).collect(),
            |doc| doc.title.clone(),
        );
        context.window_title(title.clone());
        let hwnd = input.hwnd.clone();
        let position = input.position;
        context.use_effect("quicklook-position", position, move || {
            crate::platform::process::move_window(hwnd.get(), position);
            None
        });
        context.window_visuals(
            WindowVisuals::new()
                .client_size(input.size.0, input.size.1)
                .initial_position(input.position)
                .backdrop(SystemBackdrop::Acrylic)
                .always_on_top(true)
                .minimizable(false)
                .maximizable(false)
                .theme(crate::ui::theme::window()),
        );
        let header = TextBlock::new()
            .text(title)
            .font_size(15.0)
            .foreground(ThemeBrush::PrimaryText)
            .text_wrapping(TextWrapping::NoWrap)
            .text_trimming(TextTrimming::CharacterEllipsis)
            .margin(Thickness {
                left: 0.0,
                top: 0.0,
                right: 0.0,
                bottom: 8.0,
            })
            .ui_font();

        let find_bar = self.find_bar(strings, context);
        let body = if mode == BodyMode::Image {
            self.image_view(strings, context)
        } else if self.document().is_none() {
            TextBlock::new()
                .text(input.preview.text().unwrap_or_default())
                .text_wrapping(TextWrapping::Wrap)
                .ui_font()
                .into()
        } else {
            self.document_view(context)
        };
        let error_bar = InfoBar::new()
            .title(strings.t("无法转置", "Can't transpose"))
            .message(self.table_error.as_deref().unwrap_or_default())
            .severity(InfoBarSeverity::Warning)
            .is_open(self.table_error.is_some())
            .is_closable(false);

        let footer = self.footer(input, context);
        self.effects(context);
        let content = Grid::new()
            .rows([
                GridLength::Auto,
                GridLength::Auto,
                GridLength::STAR,
                GridLength::Auto,
                GridLength::Auto,
            ])
            .keyed_children([
                keyed("title", Border::new().content(header).grid_row(0)),
                keyed("find", Border::new().content(find_bar).grid_row(1)),
                // Remount just the scroller on a new document or mode so its
                // native offsets and observers can't leak into the next surface.
                keyed(
                    format!("body-{}", self.scroll.scroll_serial),
                    Border::new().content(body).grid_row(2),
                ),
                keyed("error", Border::new().content(error_bar).grid_row(3)),
                keyed("footer", Border::new().content(footer).grid_row(4)),
            ]);
        Border::new()
            .element_ref(&self.root_ref)
            .is_tab_stop(true)
            .allow_focus_on_interaction(true)
            .background(Color::transparent())
            .border_brush(ThemeBrush::CardStroke)
            .border_thickness(Thickness::uniform(1.0))
            .corner_radius(CornerRadius::uniform(PANEL_CORNER_RADIUS))
            .content(content.margin(16.0))
            .on_preview_key_down(self.keys(input, context))
            .into()
    }
}

impl QuickLookWindow {
    fn initial(input: &WindowInput) -> Self {
        Self {
            entry_id: input.id,
            loaded: input.loaded,
            preview: input.preview.clone(),
            supplied_doc: input.doc.clone(),
            supplied_grid: input.grid.clone(),
            doc: None,
            grid: None,
            doc_gen: Generation::default(),
            show_grid: false,
            grid_output: None,
            transpose_gen: Generation::default(),
            transposing: false,
            table_error: None,
            find_worker: None,
            transpose_worker: None,

            image: None,
            image_size: None,
            zoom: 1.0,
            fit_image: false,
            find_open: false,
            find_focused: Rc::default(),
            focused_action: Rc::default(),
            focus_serial: 0,
            search: Search::default(),
            scroll: ScrollState::default(),
            drag: DragGuard::default(),
            active_drag: None,
            selection: None,
            text_anchor: None,
            grid_selection: None,
            grid_anchor: None,
            image_selection: None,
            image_drag_anchor: None,
            image_drag_rect: None,
            track_grab: Rc::default(),
            viewport_ref: ElementRef::new(),
            find_ref: ElementRef::new(),
            scroll_ref: ElementRef::new(),
            root_ref: ElementRef::new(),
            on_close: crate::WindowClose::new(&input.on_close),
        }
    }
    fn close(&mut self) {
        self.doc_gen.bump();

        self.cancel_transpose();
        self.search.cancel();
        self.scroll.invalidate();
        self.on_close.notify();
    }
    fn close_find(&mut self) {
        self.find_open = false;
        self.find_focused.set(false);
        self.search.query = Rc::default();
        self.search.cancel();
        self.scroll.pending_find_scroll = None;
        self.focus_serial += 1;
    }
    fn load(&mut self, input: &WindowInput, context: &Ctx) {
        self.doc_gen.bump();

        if self.find_open && (self.entry_id != input.id || input.preview.text().is_none()) {
            self.close_find();
        }
        self.entry_id = input.id;
        self.loaded = input.loaded;
        self.preview = input.preview.clone();
        self.supplied_doc = input.doc.clone();
        self.supplied_grid = input.grid.clone();
        self.zoom = 1.0;
        self.image = None;
        self.image_size = None;
        self.fit_image = matches!(*input.preview, Preview::Image(_));
        self.grid_output = None;
        self.grid_selection = None;
        self.doc = input.doc.clone();
        self.grid = if input.loaded {
            input.grid.clone()
        } else {
            None
        };
        if let Preview::Image(data) = &*input.preview {
            self.image = Some(data.clone());
            self.image_size = crate::platform::image::dimensions(data.as_bytes());
        }
        self.show_grid = self.grid.is_some() && matches!(*self.preview, Preview::Table(_));
        self.reset_surface(context);
    }
    fn reset_surface(&mut self, context: &Ctx) {
        self.cancel_transpose();
        self.selection = None;
        self.image_selection = None;
        self.end_drag();
        self.drag.pointer_drag_guard.set(None);
        self.table_error = None;
        self.track_grab.set(None);
        self.scroll.reset();
        self.schedule_find(context);
    }
    fn mode(&self) -> BodyMode {
        if self.image.is_some() {
            BodyMode::Image
        } else if self.grid_output.is_some() {
            BodyMode::TableOutput
        } else if self.show_grid {
            BodyMode::Grid
        } else {
            BodyMode::Text
        }
    }
    fn document(&self) -> Option<&Arc<TextDocument>> {
        self.grid_output.as_ref().or(self.doc.as_ref())
    }
    fn extent(&self) -> Point {
        match self.mode() {
            BodyMode::Grid => self.grid.as_ref().unwrap().extent(),
            _ => self.document().map_or((0.0, 0.0), |doc| doc.extent()),
        }
    }
    fn virtual_mode(&self) -> bool {
        ViewportMode::for_extent(self.extent()) == ViewportMode::Virtual
    }
    fn schedule_find(&mut self, context: &Ctx) {
        self.search.cancel();
        self.scroll.pending_find_scroll = None;
        if !self.find_open || self.search.query.is_empty() {
            return;
        }
        self.search.busy = true;
        self.search.started_scroll_epoch = self.scroll.user_scroll_epoch;
        let id = self.search.generation.id();
        self.search.timer =
            Some(context.set_local_timeout(Duration::from_millis(60), move || Msg::Find(id)));
    }
    fn start_find(&mut self, id: u64, context: &Ctx) {
        if id != self.search.generation.id() {
            return;
        }
        self.search.timer = None;
        let query = self.search.query.to_string();
        let grid = if self.mode() == BodyMode::Grid {
            self.grid.clone()
        } else {
            None
        };
        let doc = self.document().cloned();
        if grid.is_none() && doc.is_none() {
            self.search.busy = false;
            return;
        }
        let cancel = self.search.generation.cancellation();
        let completion = context.completion();
        if !submit(&mut self.find_worker, "quicklook-find", move || {
            let result = try_work(|| match grid {
                Some(grid) => grid.find(&query, &cancel),
                None => doc?.find(&query, &cancel),
            })
            .map(Arc::new);
            if !cancel() {
                let _ = completion.complete_with(move || Msg::Found(id, result));
            }
        }) {
            self.search.complete(id, None);
        }
    }
    fn reveal(&mut self, context: &Ctx) {
        let Some(pending) = self.scroll.pending_find_scroll else {
            return;
        };
        let view = self.scroll.view;
        let target = match self.mode() {
            BodyMode::Grid => self
                .grid
                .as_ref()
                .and_then(|grid| grid.find_target(view, pending.hit)),
            _ => self
                .document()
                .and_then(|doc| doc.find_target(view, pending.hit)),
        };
        let Some(target) = target else {
            return;
        };
        if self.virtual_mode() {
            (self.scroll.view.x, self.scroll.view.y) = target;
            self.scroll.pending_find_scroll = None;
        } else {
            // Issue even if already visible: this hit may supersede a queued ScrollTo.
            self.issue_scroll(target, context);
        }
    }
    fn issue_scroll(&mut self, target: Point, context: &Ctx) {
        let id = self.scroll.begin(self.doc_gen.id(), target);
        let sender = context.sender();
        if !self
            .scroll_ref
            .request_scroll_to(target.0, target.1, false, move |result| {
                let _ = sender.send(Msg::Scrolled(id, result.ok()));
            })
        {
            let _ = context.sender().send(Msg::Scrolled(id, None));
        }
    }
    fn cancel_transpose(&mut self) {
        self.transpose_gen.bump();
        self.transposing = false;
    }
    fn transpose_request(&self) -> TransposeRequest {
        TransposeRequest {
            req_id: self.transpose_gen.id(),
            doc_gen: self.doc_gen.id(),
            mode: self.mode(),
            selection: self.grid_selection.clone(),
        }
    }
    fn accept_transpose(&self, request: &TransposeRequest) -> bool {
        self.transposing && !self.drag.blocked() && &self.transpose_request() == request
    }
    fn start_transpose(&mut self, context: &Ctx) {
        let Some(doc) = self.doc.clone() else {
            return;
        };
        self.transpose_gen.bump();
        self.transposing = true;
        self.table_error = None;
        let request = self.transpose_request();
        let failed = request.clone();
        let cancel = self.transpose_gen.cancellation();
        let completion = context.completion();
        if !submit(
            &mut self.transpose_worker,
            "quicklook-transpose",
            move || {
                let output = try_work(|| transpose(&doc, request.selection.clone(), &cancel));
                if !cancel() {
                    let _ = completion.complete_with(move || Msg::Transposed(request, output));
                }
            },
        ) {
            let _ = context.sender().send(Msg::Transposed(failed, None));
        }
    }

    fn has_selection(&self) -> bool {
        self.loaded
            && match self.mode() {
                BodyMode::Grid => self.grid_selection.is_some(),
                BodyMode::Image => self.image_selection.is_some(),
                _ => self.selection.is_some(),
            }
    }
    fn clear_selection(&mut self) {
        if self.mode() == BodyMode::Grid {
            self.cancel_transpose();
            self.grid_selection = None;
        }
        self.selection = None;
        self.image_selection = None;
    }
    fn blocked(&self, msg: &Msg) -> bool {
        if self.transposing && matches!(msg, Msg::PasteKey) {
            return true;
        }
        self.drag.blocked()
            && matches!(
                msg,
                Msg::CopyKey
                    | Msg::PasteKey
                    | Msg::Copy
                    | Msg::Paste
                    | Msg::CopySelection
                    | Msg::PasteSelection
                    | Msg::CopyResult
                    | Msg::PasteResult
                    | Msg::ZoomIn
                    | Msg::ZoomOut
                    | Msg::ResetZoom
                    | Msg::Ocr
                    | Msg::OcrSelection
                    | Msg::ToggleTranspose
                    | Msg::ToggleGrid
            )
    }
    fn transfer_target(&self, msg: &Msg) -> Option<Transfer> {
        if self.blocked(msg) {
            return None;
        }
        match msg {
            Msg::Copy | Msg::Paste => return Some(Transfer::Original),
            Msg::CopyKey | Msg::PasteKey
                if !self.has_selection() && self.mode() != BodyMode::TableOutput =>
            {
                return Some(Transfer::Original);
            }
            _ => {}
        }
        if !self.loaded {
            return None;
        }
        let result = matches!(msg, Msg::CopyResult | Msg::PasteResult);
        let shortcut = matches!(msg, Msg::CopyKey | Msg::PasteKey);
        if result && self.mode() != BodyMode::TableOutput {
            return None;
        }
        let slice = match self.mode() {
            BodyMode::Image => return self.image_selection.map(Transfer::Image),
            BodyMode::Grid => {
                let region = self.grid_selection.clone()?;
                ExportSlice::Grid {
                    grid: self.grid.clone()?,
                    rows: region.rows,
                    cols: region.cols,
                }
            }
            BodyMode::Text | BodyMode::TableOutput => {
                let doc = self.document()?.clone();
                let range = if result || (shortcut && self.selection.is_none()) {
                    0..doc.text().len()
                } else {
                    let (a, b) = self.selection?;
                    let range = a.min(b)..a.max(b);
                    doc.selection(range.clone())?;
                    range
                };
                ExportSlice::Text { doc, range }
            }
        };
        Some(Transfer::Slice(slice))
    }
    fn transfer(&mut self, msg: Msg, context: &Ctx) {
        let Some(target) = self.transfer_target(&msg) else {
            return;
        };
        let paste = matches!(
            msg,
            Msg::Paste | Msg::PasteKey | Msg::PasteSelection | Msg::PasteResult
        );
        let input = context.input();
        let id = input.id;

        match target {
            Transfer::Original if paste => input.on_paste.call(id),
            Transfer::Original => input.on_copy.call(id),
            Transfer::Image(rect) => send_image(input, paste, rect),
            Transfer::Slice(slice) => {
                let action = QuickLookSelectionAction { id, paste, slice };
                input.on_export_slice.call(action);
            }
        }
    }

    fn end_drag(&mut self) {
        self.active_drag = None;
        self.image_drag_anchor = None;
        self.image_drag_rect = None;
        self.grid_anchor = None;
        self.text_anchor = None;
    }

    fn handle_drag(
        &mut self,
        phase: DragPhase,
        id: DragId,
        event: PointerEventInfo,
        view: Viewport,
    ) {
        if !self.loaded || self.drag.current() != Some(id) || id.0 != event.pointer_id {
            return;
        }
        let (x, y) = (event.x, event.y);
        if phase == DragPhase::Press {
            self.end_drag();
            self.active_drag = Some(id);
            match self.mode() {
                BodyMode::Image => self.image_pointer_down(x, y),
                BodyMode::Grid => {
                    self.cancel_transpose();
                    self.grid_selection = None;
                    self.grid_anchor = self
                        .grid
                        .as_ref()
                        .and_then(|g| GridAnchor::from_hit(g.hit_test(view, x, y)));
                }
                _ => {
                    self.selection = None;
                    self.text_anchor = self.document().and_then(|doc| doc.hit_test(view, x, y));
                }
            }
        }
        if self.active_drag != Some(id) {
            return;
        }
        if phase == DragPhase::Lost {
            // External capture loss (window switch, system UI, etc.) must not
            // permanently lock out actions. Clear both active_drag and the drag
            // guard so a late Release is rejected while commands recover.
            self.end_drag();
            self.drag.commit(id);
            return;
        }
        match self.mode() {
            BodyMode::Image if phase == DragPhase::Release => self.image_pointer_up(x, y),
            BodyMode::Image => self.image_pointer_move(x, y),
            BodyMode::Grid => {
                if let (Some(anchor), Some(grid)) = (self.grid_anchor, &self.grid) {
                    let cell = grid_point_to_cell(view.x + x, view.y + y, grid.rows, grid.cols);
                    let next = Some(anchor.region(cell, grid.rows, grid.cols));
                    if self.grid_selection != next {
                        self.grid_selection = next;
                    }
                }
            }
            _ => {
                if let Some(a) = self.text_anchor
                    && let Some(b) = self.document().and_then(|doc| doc.hit_test(view, x, y))
                {
                    let next = (a != b).then_some((a.min(b), a.max(b)));
                    if self.selection != next {
                        self.selection = next;
                    }
                }
            }
        }
        if phase == DragPhase::Release {
            self.end_drag();
            self.drag.commit(id);
            // Handled pointer events bypass the ScrollView's native focus transfer.
            self.focused_action.set(None);
            let _ = self.root_ref.request_focus();
        }
    }
    fn selection_surface(&self, border: Border, context: &ViewContext<Self>) -> Border {
        if !self.loaded {
            return border;
        }
        let serial = self.scroll.scroll_serial;
        // Resolve the pointer against the submitted surface, even if a newer
        // viewport observation is ahead of this message in the UI queue.
        let mut view = self.scroll.view;
        if !self.virtual_mode() {
            (view.x, view.y) = local_origin(view);
        }
        let handler = |phase| {
            let drag = self.drag.clone();
            let send = context.forward();
            RoutedCallback::new(move |event: PointerEventInfo| {
                let id = match phase {
                    DragPhase::Press if event.is_left_button_pressed => {
                        drag.press(event.pointer_id)
                    }
                    DragPhase::Press => return false,
                    DragPhase::Move if !event.is_left_button_pressed => return false,
                    _ => {
                        let Some(id) = drag.current().filter(|id| id.0 == event.pointer_id) else {
                            return false;
                        };
                        id
                    }
                };
                send.call(Msg::Drag(serial, phase, id, event, view));
                true
            })
        };
        border
            .capture_pointer_on_press(true)
            .on_pointer_pressed(handler(DragPhase::Press))
            .on_pointer_moved(handler(DragPhase::Move))
            .on_pointer_released(handler(DragPhase::Release))
            .on_pointer_capture_lost_info(handler(DragPhase::Lost))
            .on_pointer_canceled_info(handler(DragPhase::Lost))
    }

    fn image_point(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        let (width, height) = self.image_size?;
        let display_width = width as f64 * self.zoom;
        let display_height = height as f64 * self.zoom;
        if display_width <= 0.0 || display_height <= 0.0 {
            return None;
        }
        Some((
            (x - IMAGE_MARGIN).clamp(0.0, display_width),
            (y - IMAGE_MARGIN).clamp(0.0, display_height),
        ))
    }

    fn image_pointer_down(&mut self, x: f64, y: f64) {
        if let Some(point) = self.image_point(x, y) {
            self.image_selection = None;
            self.image_drag_anchor = Some(point);
            self.image_drag_rect = Some((point.0, point.1, point.0, point.1));
        }
    }

    fn image_pointer_move(&mut self, x: f64, y: f64) {
        if let Some((ax, ay)) = self.image_drag_anchor
            && let Some((px, py)) = self.image_point(x, y)
        {
            let next = Some((ax.min(px), ay.min(py), ax.max(px), ay.max(py)));
            if self.image_drag_rect != next {
                self.image_drag_rect = next;
            }
        }
    }

    fn image_pointer_up(&mut self, x: f64, y: f64) {
        let anchor = self.image_drag_anchor.take();
        self.image_drag_rect = None;
        if let (Some((ax, ay)), Some((px, py)), Some((width, height))) =
            (anchor, self.image_point(x, y), self.image_size)
        {
            let rect = (ax.min(px), ay.min(py), ax.max(px), ay.max(py));
            self.image_selection = display_rect_to_image_pixels(rect, self.zoom, width, height);
            if self.image_selection.is_some() {
                self.fit_image = false;
            }
        }
    }

    fn effects(&self, context: &mut ViewContext<Self>) {
        let serial = self.scroll.scroll_serial;
        let viewport = self.viewport_ref.clone();
        let scroll = self.scroll_ref.clone();
        let send = context.forward();
        let virtual_mode = self.virtual_mode();
        context.use_effect_guard("quicklook-viewport", serial, move || {
            if virtual_mode {
                viewport.observe_composition_host(move |event| {
                    let (CompositionHostEvent::Ready { width, height, .. }
                    | CompositionHostEvent::Metrics { width, height, .. }) = event;
                    send.call(Msg::Resize(serial, (width, height)));
                })
            } else {
                scroll.observe_view(move |metrics| send.call(Msg::Viewport(serial, metrics)))
            }
        });
        let focused = self.focused_action.clone();
        let root = self.root_ref.clone();
        let find = self.find_ref.clone();
        let open = self.find_open;
        let removed = focused.get().filter(|key| !self.action_enabled(key));
        let restore = move || {
            if open {
                let _ = find.request_focus();
            } else if focused.get().is_none() {
                let _ = root.request_focus();
            }
        };
        let explicit = restore.clone();
        context.use_effect("quicklook-focus", self.focus_serial, move || {
            explicit();
            None
        });
        let focused = self.focused_action.clone();
        context.use_effect("quicklook-lost-action", removed, move || {
            if let Some(key) = removed
                && focused.get().is_none_or(|current| current == key)
            {
                focused.set(None);
                restore();
            }
            None
        });
    }
    fn keys(
        &self,
        input: &WindowInput,
        context: &ViewContext<Self>,
    ) -> RoutedCallback<KeyEventInfo> {
        let hwnd = input.hwnd.clone();
        let navigate = input.on_navigate.clone();
        let send = context.forward();
        let gate = KeyGate {
            focused: self.focused_action.clone(),
            drag: self.drag.clone(),
            editor: self.find_focused.clone(),
            open: self.find_open,
            image: self.mode() == BodyMode::Image,
            transposing: self.transposing,
        };
        let serial = self.scroll.scroll_serial;
        RoutedCallback::new(move |event: KeyEventInfo| {
            if crate::platform::panel_keys::ime_owns_key(hwnd.get(), event) {
                return false;
            }
            match gate.route(event) {
                KeyAction::Pass => return false,
                KeyAction::Consume => {}
                KeyAction::Message(msg) => send.call(msg),
                KeyAction::Navigate(delta) => navigate.call(delta),
                KeyAction::Scroll(action) => send.call(Msg::Scroll(serial, action)),
            }
            true
        })
    }
    fn action_enabled(&self, key: &str) -> bool {
        let mode = self.mode();
        match key {
            "copy_all" | "paste_all" | "close" => true,
            "zoom_in" | "zoom_out" | "zoom_reset" => {
                mode == BodyMode::Image && !self.drag.blocked()
            }
            "ocr" => mode == BodyMode::Image && self.loaded,
            "toggle_grid" => self.grid.is_some() && mode != BodyMode::TableOutput,
            "copy_result" | "paste_result" | "back_table" => mode == BodyMode::TableOutput,
            "copy_sel" | "paste_sel" | "clear_sel" => self.has_selection(),
            "ocr_sel" => mode == BodyMode::Image && self.has_selection(),
            "transpose" => mode == BodyMode::Grid && !self.transposing,
            "next" | "previous" => self.find_open && self.search.hit().is_some(),
            "close_find" => self.find_open,
            _ => false,
        }
    }
    fn button(
        &self,
        s: Strings,
        context: &ViewContext<Self>,
        key: &'static str,
        label: &'static str,
        msg: Msg,
    ) -> KeyedView {
        let focus = self.focused_action.clone();
        let mut button = Button::new()
            .is_enabled(self.action_enabled(key))
            .content(font::label(label))
            .on_click(context.message(msg))
            .on_focus_changed_sync(move |entered| focus_changed(&focus, key, entered));
        if matches!(key, "copy_result" | "paste_result")
            || key == "copy_all" && self.mode() != BodyMode::TableOutput
        {
            button = button.style(ButtonStyle::Accent);
        }
        button = match key {
            "zoom_in" => button.automation_name(s.t("放大", "Zoom in")),
            "zoom_out" => button.automation_name(s.t("缩小", "Zoom out")),
            "close_find" => button.automation_name(s.t("关闭查找", "Close find")),
            _ => button,
        };
        keyed(key, button)
    }
    fn find_status(&self, s: Strings) -> String {
        if self.search.busy {
            return s.t("正在查找…", "Finding…").into();
        }
        if self.search.failed {
            return s.t("查找失败", "Find failed").into();
        }
        if self.search.query.is_empty() {
            return String::new();
        }
        let Some((a, b)) = self.search.hit() else {
            return s.t("无匹配", "No matches").into();
        };
        let where_text = if self.search.results.truncated {
            s.t("显示已截断", "truncated").into()
        } else if self.mode() == BodyMode::Grid {
            format!(
                "{}{} {}{}",
                s.t("行", "row "),
                a + 1,
                s.t("列", "col "),
                b + 1
            )
        } else {
            format!(
                "{}{}",
                s.t("行", "line "),
                self.document().and_then(|d| d.line_of(a)).unwrap_or(0) + 1
            )
        };
        format!(
            "{}/{} · {}",
            self.search.index + 1,
            self.search.results.total_matches,
            where_text
        )
    }
    fn find_bar(&self, s: Strings, context: &ViewContext<Self>) -> View {
        if !self.find_open {
            return StackPanel::new().into();
        }
        let enter = self.find_focused.clone();
        let leave = self.find_focused.clone();
        let editor = Border::new()
            .on_got_focus(move |_| enter.set(true))
            .on_lost_focus(move |_| leave.set(false))
            .content(
                TextBox::new()
                    .automation_name(s.t("查找", "Find"))
                    .placeholder_text(s.t("查找", "Find"))
                    .text(self.search.query.clone())
                    .width(195.0)
                    .element_ref(&self.find_ref)
                    .on_text_changed(context.callback(Msg::Query)),
            );
        StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(6.0)
            .keyed_children([
                keyed("editor", editor),
                keyed(
                    "status",
                    TextBlock::new()
                        .text(self.find_status(s))
                        .font_size(12.0)
                        .width(202.0)
                        .ui_font(),
                ),
                self.button(
                    s,
                    context,
                    "previous",
                    s.t("上一个", "Previous"),
                    Msg::Previous,
                ),
                self.button(s, context, "next", s.t("下一个", "Next"), Msg::Next),
                self.button(s, context, "close_find", "✕", Msg::CloseFind),
            ])
            .into()
    }
    fn footer(&self, input: &WindowInput, context: &ViewContext<Self>) -> View {
        let s = input.strings;
        let mode = self.mode();
        let output = mode == BodyMode::TableOutput;
        let button = |key, label, msg| self.button(s, context, key, label, msg);
        let mut main = Vec::new();
        if mode == BodyMode::Image {
            main.extend([
                button("zoom_out", "−", Msg::ZoomOut),
                keyed(
                    "zoom",
                    TextBlock::new()
                        .text(format!("{:.0}%", self.zoom * 100.0))
                        .font_size(12.0)
                        .vertical_alignment(VerticalAlignment::Center)
                        .ui_font(),
                ),
                button("zoom_in", "+", Msg::ZoomIn),
                button("zoom_reset", s.t("原始大小", "Actual size"), Msg::ResetZoom),
            ]);
        } else if output {
            main.extend([
                button(
                    "copy_result",
                    s.t("复制结果", "Copy Result"),
                    Msg::CopyResult,
                ),
                button(
                    "paste_result",
                    s.t("粘贴结果", "Paste Result"),
                    Msg::PasteResult,
                ),
            ]);
        } else if self.grid.is_some() {
            main.push(button(
                "toggle_grid",
                if self.show_grid {
                    s.t("显示原文", "Show Text")
                } else {
                    s.t("显示表格", "Show Table")
                },
                Msg::ToggleGrid,
            ));
        }
        main.extend([
            button(
                "copy_all",
                if output {
                    s.t("复制原记录", "Copy Original")
                } else {
                    s.t("复制全部", "Copy All")
                },
                Msg::Copy,
            ),
            button(
                "paste_all",
                if output {
                    s.t("粘贴原记录", "Paste Original")
                } else {
                    s.t("粘贴全部", "Paste All")
                },
                Msg::Paste,
            ),
        ]);
        if mode == BodyMode::Image {
            main.push(button("ocr", s.t("识别文字…", "Recognize Text…"), Msg::Ocr));
        }
        main.push(button("close", s.t("关闭", "Close"), Msg::Close));
        let mut selection = Vec::new();
        if mode != BodyMode::Image || self.has_selection() {
            selection.extend([
                button(
                    "copy_sel",
                    s.t("复制选区", "Copy Selection"),
                    Msg::CopySelection,
                ),
                button(
                    "paste_sel",
                    s.t("粘贴选区", "Paste Selection"),
                    Msg::PasteSelection,
                ),
                button(
                    "clear_sel",
                    s.t("取消选择", "Clear Selection"),
                    Msg::ClearSelection,
                ),
            ]);
        }
        if mode == BodyMode::Image && self.has_selection() {
            selection.push(button(
                "ocr_sel",
                s.t("识别选区文字", "Recognize Selection"),
                Msg::OcrSelection,
            ));
        } else if output {
            selection.push(button(
                "back_table",
                s.t("返回表格", "Back to Table"),
                Msg::ToggleTranspose,
            ));
        } else if mode == BodyMode::Grid {
            selection.push(button(
                "transpose",
                if self.transposing {
                    s.t("正在转置…", "Transposing…")
                } else {
                    s.t("转置预览", "Transpose Preview")
                },
                Msg::ToggleTranspose,
            ));
        }
        let row = |children: Vec<KeyedView>| {
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .keyed_children(children)
        };
        let mut rows = Vec::new();
        if let Some((status, error)) = input
            .feedback
            .as_ref()
            .map(|(text, error)| (text.as_str(), *error))
        {
            rows.push(keyed(
                "feedback",
                TextBlock::new()
                    .text(status)
                    .font_size(12.0)
                    .foreground(if error {
                        ThemeBrush::SystemCritical
                    } else {
                        ThemeBrush::PrimaryText
                    })
                    .ui_font(),
            ));
        }
        if !selection.is_empty() {
            rows.push(keyed("selection", row(selection)));
        }
        rows.push(keyed("main", row(main)));
        StackPanel::new().spacing(8.0).keyed_children(rows).into()
    }

    fn document_view(&self, context: &ViewContext<Self>) -> View {
        let virtual_mode = self.virtual_mode();
        let extent = self.extent();
        let view = if self.scroll.ready() {
            self.scroll.view
        } else {
            Viewport {
                width: QUICKLOOK_WIDTH - 32.0,
                height: QUICKLOOK_HEIGHT - 190.0,
                ..Default::default()
            }
        };
        let origin = if virtual_mode {
            (view.x, view.y)
        } else {
            local_origin(view)
        };
        let offset = (view.x - origin.0, view.y - origin.1);
        let is_grid = self.mode() == BodyMode::Grid;
        let canvas = if is_grid {
            self.grid_cells(view, offset)
        } else {
            self.text_lines(view, offset)
        };
        let serial = self.scroll.scroll_serial;
        let send = context.forward();
        let in_flight = self.scroll.in_flight_programmatic_target.clone();
        let wheel = RoutedCallback::new(move |event: PointerWheelEventInfo| {
            if !virtual_mode && in_flight.get().is_none() {
                return false;
            }
            send.call(Msg::Scroll(serial, ScrollInput::wheel(event)));
            true
        });
        let surface = Border::new()
            .background(Color::transparent())
            .is_tab_stop(virtual_mode)
            .allow_focus_on_interaction(true)
            .pointer_cursor(if is_grid {
                InputSystemCursorShape::Arrow
            } else {
                InputSystemCursorShape::IBeam
            });
        let surface = self.selection_surface(surface, context);
        if virtual_mode {
            // A left/top aligned child larger than its Grid slot gets a native
            // layout clip. This keeps overscan out of the header and footer.
            let canvas = canvas
                .width(view.width + 2.0 * GRID_CELL_WIDTH)
                .height(view.height + 8.0 * GRID_CELL_HEIGHT)
                .horizontal_alignment(HorizontalAlignment::Left)
                .vertical_alignment(VerticalAlignment::Top);
            let host = Grid::new()
                .element_ref(&self.viewport_ref)
                .children([View::from(
                    surface.content(Grid::new().children([View::from(canvas)])),
                )]);
            let layout = Grid::new()
                .rows([GridLength::STAR, GridLength::Pixel(TRACK)])
                .columns([GridLength::STAR, GridLength::Pixel(TRACK)])
                .children((
                    host,
                    self.track(true, view, context).grid_row(1),
                    self.track(false, view, context).grid_column(1),
                ));
            return Border::new()
                .on_pointer_wheel_changed(wheel)
                .content(layout)
                .into();
        }
        // Only the empty spacer and this one placement use native document
        // coordinates. Descendants and pointer input stay near the viewport.
        let (doc_w, doc_h) = if is_grid {
            extent
        } else {
            (extent.0.max(view.width), extent.1.max(view.height))
        };
        let surface = surface
            .canvas_left(origin.0)
            .canvas_top(origin.1)
            .width(
                (doc_w - origin.0)
                    .max(0.0)
                    .min(view.width + offset.0 + 2.0 * GRID_CELL_WIDTH),
            )
            .height(
                (doc_h - origin.1)
                    .max(0.0)
                    .min(view.height + offset.1 + 8.0 * GRID_CELL_HEIGHT),
            )
            .content(canvas);
        self.document_scroller(
            Border::new()
                .background(Color::transparent())
                .on_pointer_wheel_changed(wheel)
                .content(Canvas::new().children([View::from(surface)])),
        )
        .into()
    }

    fn document_scroller(&self, content: Border) -> ScrollView {
        // WinUI measures the direct child along the enabled content axes.
        let (width, height) = self.extent();
        let (width, height) = if self.mode() == BodyMode::Grid {
            (width, height)
        } else {
            (
                width.max(self.scroll.view.width),
                height.max(self.scroll.view.height),
            )
        };
        ScrollView::new()
            .content_orientation(ScrollingContentOrientation::Both)
            .content(
                content
                    .width(width)
                    .height(height)
                    .horizontal_alignment(HorizontalAlignment::Left)
                    .vertical_alignment(VerticalAlignment::Top),
            )
            .horizontal_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
            .vertical_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
            .element_ref(&self.scroll_ref)
    }

    fn track(&self, horizontal: bool, view: Viewport, context: &ViewContext<Self>) -> Border {
        let extent = self.extent();
        let (size, total, pos) = if horizontal {
            (view.width, extent.0, view.x)
        } else {
            (view.height, extent.1, view.y)
        };
        let track = Border::new().background(ThemeBrush::CardBackground);
        if total <= size {
            return track;
        }
        let length = (size * size / total).max(24.0).min(size);
        let travel = size - length;
        let start = pos / (total - size) * travel;
        let thumb = Border::new()
            .background(ThemeBrush::PrimaryText)
            .opacity(0.45)
            .corner_radius(CornerRadius::uniform(4.0))
            .is_hit_test_visible(false);
        let thumb = if horizontal {
            thumb
                .canvas_left(start)
                .canvas_top(2.0)
                .width(length)
                .height(TRACK - 4.0)
        } else {
            thumb
                .canvas_top(start)
                .canvas_left(2.0)
                .height(length)
                .width(TRACK - 4.0)
        };
        let serial = self.scroll.scroll_serial;
        let handler = |phase| {
            let grab = self.track_grab.clone();
            let send = context.forward();
            RoutedCallback::new(move |event: PointerEventInfo| {
                let coord = if horizontal { event.x } else { event.y };
                let pointer = event.pointer_id;
                if phase == DragPhase::Press && event.is_left_button_pressed {
                    let offset = if (start..=start + length).contains(&coord) {
                        coord - start
                    } else {
                        length / 2.0
                    };
                    grab.set(Some((horizontal, pointer, offset)));
                }
                let Some((axis, id, offset)) = grab.get() else {
                    return false;
                };
                if axis != horizontal || id != pointer {
                    return false;
                }
                if matches!(phase, DragPhase::Release | DragPhase::Lost) {
                    grab.set(None);
                }
                if phase != DragPhase::Lost && travel > 0.0 {
                    let fraction = ((coord - offset) / travel).clamp(0.0, 1.0);
                    send.call(Msg::Scroll(
                        serial,
                        ScrollInput::Track {
                            horizontal,
                            fraction,
                        },
                    ));
                }
                true
            })
        };
        track
            .capture_pointer_on_press(true)
            .on_pointer_pressed(handler(DragPhase::Press))
            .on_pointer_moved(handler(DragPhase::Move))
            .on_pointer_released(handler(DragPhase::Release))
            .on_pointer_capture_lost_info(handler(DragPhase::Lost))
            .on_pointer_canceled_info(handler(DragPhase::Lost))
            .content(
                Canvas::new()
                    .is_hit_test_visible(false)
                    .children([View::from(thumb)]),
            )
    }

    fn text_lines(&self, view: Viewport, offset: Point) -> Grid {
        let Some(doc) = self.document() else {
            return Grid::new().is_hit_test_visible(false);
        };
        let visible = doc.visible_lines(view);
        let slot_count = ((view.height / TEXT_LINE_HEIGHT).ceil() as usize + 18)
            .max(visible.len())
            .min(doc.total_lines.max(1));
        let mut plain_slots: Vec<Option<(f64, f64, String)>> = vec![None; slot_count];
        let mut styled_slots: Vec<Option<(f64, f64, Vec<View>)>> = vec![None; slot_count];
        let anchor = self.search.hit();
        for row in visible {
            let Some(slice) = doc.line_slice(row, view, anchor) else {
                continue;
            };
            if slice.range.is_empty() {
                continue;
            }
            let line = &doc.text()[slice.range.clone()];
            let runs = text_line_runs(
                line,
                slice.range.start,
                self.selection,
                &self.search.results.indexed_matches,
                self.search.index,
                anchor.is_some(),
            );
            let slot = row % slot_count;
            let x = slice.local_x + offset.0;
            let y = slice.local_y + offset.1;
            if runs.len() == 1 && runs[0].1.kind == RunKind::Normal && !runs[0].1.bold {
                let text = runs.into_iter().next().unwrap().0;
                plain_slots[slot] = Some((x, y, text));
                continue;
            }
            let mut run_views: Vec<View> = Vec::with_capacity(runs.len());
            for (text, style) in runs {
                let background: Brush = match style.kind {
                    RunKind::Normal => Color::transparent().into(),
                    RunKind::Find => FIND_HIGHLIGHT.into(),
                    RunKind::Current | RunKind::Selected => ThemeBrush::Accent.into(),
                };
                let foreground: Brush = match style.kind {
                    RunKind::Current | RunKind::Selected => ThemeBrush::TextOnAccent.into(),
                    RunKind::Normal | RunKind::Find => ThemeBrush::PrimaryText.into(),
                };
                let mut block = TextBlock::new()
                    .text(text)
                    .font_family("Consolas")
                    .font_size(TEXT_FONT_SIZE)
                    .foreground(foreground)
                    .height(TEXT_LINE_HEIGHT)
                    .line_height(TEXT_LINE_HEIGHT)
                    .vertical_alignment(VerticalAlignment::Center)
                    .text_wrapping(TextWrapping::NoWrap)
                    .is_hit_test_visible(false);
                if style.bold {
                    block = block.font_weight(FontWeight::BOLD);
                }
                let run = Border::new()
                    .height(TEXT_LINE_HEIGHT)
                    .background(background)
                    .padding(0.0)
                    .border_thickness(0.0)
                    .is_hit_test_visible(false)
                    .content(block);
                run_views.push(run.into());
            }
            styled_slots[slot] = Some((x, y, run_views));
        }
        let plain_children: Vec<View> = plain_slots
            .into_iter()
            .map(|entry| {
                let (x, y, text, opacity) = match entry {
                    Some((x, y, text)) => (x, y, text, 1.0),
                    None => (0.0, 0.0, String::new(), 0.0),
                };
                TextBlock::new()
                    .canvas_left(x)
                    .canvas_top(y)
                    .opacity(opacity)
                    .text(text)
                    .font_family("Consolas")
                    .font_size(TEXT_FONT_SIZE)
                    .foreground(ThemeBrush::PrimaryText)
                    .height(TEXT_LINE_HEIGHT)
                    .line_height(TEXT_LINE_HEIGHT)
                    .vertical_alignment(VerticalAlignment::Center)
                    .text_wrapping(TextWrapping::NoWrap)
                    .is_hit_test_visible(false)
                    .into()
            })
            .collect();
        let styled_children: Vec<View> = styled_slots
            .into_iter()
            .map(|entry| {
                let (x, y, runs, opacity) = match entry {
                    Some((x, y, runs)) => (x, y, runs, 1.0),
                    None => (0.0, 0.0, Vec::new(), 0.0),
                };
                StackPanel::new()
                    .canvas_left(x)
                    .canvas_top(y)
                    .opacity(opacity)
                    .orientation(Orientation::Horizontal)
                    .spacing(0.0)
                    .height(TEXT_LINE_HEIGHT)
                    .horizontal_alignment(HorizontalAlignment::Left)
                    .is_hit_test_visible(false)
                    .children(runs)
                    .into()
            })
            .collect();
        let plain_canvas = Canvas::new()
            .is_hit_test_visible(false)
            .children(plain_children);
        let styled_canvas = Canvas::new()
            .is_hit_test_visible(false)
            .children(styled_children);
        Grid::new()
            .is_hit_test_visible(false)
            .children((plain_canvas, styled_canvas))
    }
    fn grid_cells(&self, view: Viewport, offset: Point) -> Grid {
        let grid = self.grid.as_ref().unwrap();
        let (rows, cols) = (grid.rows, grid.cols);
        let (visible_rows, visible_cols) = grid.visible_cells(view);
        let row_slots = ((view.height / GRID_CELL_HEIGHT).ceil() as usize + 6)
            .max(visible_rows.len())
            .min(rows.max(1));
        let col_slots = ((view.width / GRID_CELL_WIDTH).ceil() as usize + 4)
            .max(visible_cols.len())
            .min(cols.max(1));
        let mut body_slots: Vec<Option<View>> = vec![None; row_slots * col_slots];
        for row in visible_rows.clone() {
            for col in visible_cols.clone() {
                let Some((x, y)) = grid.cell_origin(view, row, col) else {
                    continue;
                };
                let Some(label) = grid.label(row, col) else {
                    continue;
                };
                let slot = (row % row_slots) * col_slots + (col % col_slots);
                body_slots[slot] = Some(grid_cell_view(
                    &label,
                    GridCellBox {
                        x: x + offset.0,
                        y: y + offset.1,
                        width: GRID_CELL_WIDTH,
                        height: GRID_CELL_HEIGHT,
                    },
                    GridCellState {
                        selected: self
                            .grid_selection
                            .as_ref()
                            .is_some_and(|region| region.contains(row, col)),
                        current: self.search.hit() == Some((row, col)),
                        matched: self
                            .search
                            .results
                            .indexed_matches
                            .binary_search(&(row, col))
                            .is_ok(),
                        header: false,
                    },
                ));
            }
        }
        let body_children: Vec<View> = body_slots
            .into_iter()
            .map(|slot| slot.unwrap_or_else(grid_empty_slot))
            .collect();
        let left = offset.0 - view.x;
        let top = offset.1 - view.y;
        let mut col_header_slots: Vec<Option<View>> = vec![None; col_slots];
        if view.y < GRID_CELL_HEIGHT {
            for col in visible_cols {
                let selected = self.grid_selection.as_ref().is_some_and(|region| {
                    region.cols.contains(&col) && region.rows.start == 0 && region.rows.end == rows
                });
                let label = column_label(col);
                col_header_slots[col % col_slots] = Some(grid_cell_view(
                    &label,
                    GridCellBox {
                        x: left + GRID_GUTTER + col as f64 * GRID_CELL_WIDTH,
                        y: top,
                        width: GRID_CELL_WIDTH,
                        height: GRID_CELL_HEIGHT,
                    },
                    GridCellState {
                        selected,
                        current: false,
                        matched: false,
                        header: true,
                    },
                ));
            }
        }
        let col_header_children: Vec<View> = col_header_slots
            .into_iter()
            .map(|slot| slot.unwrap_or_else(grid_empty_slot))
            .collect();
        let mut row_header_slots: Vec<Option<View>> = vec![None; row_slots];
        if view.x < GRID_GUTTER {
            for row in visible_rows {
                let selected = self.grid_selection.as_ref().is_some_and(|region| {
                    region.rows.contains(&row) && region.cols.start == 0 && region.cols.end == cols
                });
                let label = (row + 1).to_string();
                row_header_slots[row % row_slots] = Some(grid_cell_view(
                    &label,
                    GridCellBox {
                        x: left,
                        y: top + GRID_CELL_HEIGHT + row as f64 * GRID_CELL_HEIGHT,
                        width: GRID_GUTTER,
                        height: GRID_CELL_HEIGHT,
                    },
                    GridCellState {
                        selected,
                        current: false,
                        matched: false,
                        header: true,
                    },
                ));
            }
        }
        let row_header_children: Vec<View> = row_header_slots
            .into_iter()
            .map(|slot| slot.unwrap_or_else(grid_empty_slot))
            .collect();
        let corner_cell = if view.x < GRID_GUTTER && view.y < GRID_CELL_HEIGHT {
            let all_selected = self.grid_selection.as_ref().is_some_and(|region| {
                region.rows.start == 0
                    && region.rows.end == rows
                    && region.cols.start == 0
                    && region.cols.end == cols
            });
            grid_cell_view(
                "",
                GridCellBox {
                    x: left,
                    y: top,
                    width: GRID_GUTTER,
                    height: GRID_CELL_HEIGHT,
                },
                GridCellState {
                    selected: all_selected,
                    current: false,
                    matched: false,
                    header: true,
                },
            )
        } else {
            grid_empty_slot()
        };
        Grid::new().is_hit_test_visible(false).children((
            Canvas::new()
                .is_hit_test_visible(false)
                .children(body_children),
            Canvas::new()
                .is_hit_test_visible(false)
                .children(col_header_children),
            Canvas::new()
                .is_hit_test_visible(false)
                .children(row_header_children),
            Canvas::new()
                .is_hit_test_visible(false)
                .children([corner_cell]),
        ))
    }
    fn image_view(&self, strings: Strings, context: &mut ViewContext<Self>) -> View {
        let encoded = self.image.clone().expect("image preview has encoded data");
        let image = Image::new()
            .automation_name(strings.hover_image_note())
            .source_data(encoded)
            .stretch(Stretch::Uniform);
        let Some((width, height)) = self.image_size else {
            let image = image
                .horizontal_alignment(HorizontalAlignment::Left)
                .vertical_alignment(VerticalAlignment::Top)
                .margin(IMAGE_MARGIN);
            return ScrollView::new()
                .content_orientation(ScrollingContentOrientation::Both)
                .content(image)
                .horizontal_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
                .vertical_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
                .element_ref(&self.scroll_ref)
                .into();
        };
        let display_width = width as f64 * self.zoom;
        let display_height = height as f64 * self.zoom;
        let content_width = display_width + IMAGE_MARGIN * 2.0;
        let content_height = display_height + IMAGE_MARGIN * 2.0;
        let (viewport_w, viewport_h) = if self.scroll.ready() {
            (self.scroll.view.width, self.scroll.view.height)
        } else {
            (0.0, 0.0)
        };
        let h_align = if content_width > viewport_w {
            HorizontalAlignment::Left
        } else {
            HorizontalAlignment::Center
        };
        let v_align = if content_height > viewport_h {
            VerticalAlignment::Top
        } else {
            VerticalAlignment::Center
        };
        let selection_rect = if self.image_drag_anchor.is_some() {
            self.image_drag_rect
        } else {
            self.image_selection.map(|rect| {
                let (x, y, w, h) = image_pixels_to_display(rect, self.zoom, width, height);
                (x, y, x + w, y + h)
            })
        };
        let (overlay_x, overlay_y, overlay_w, overlay_h, overlay_visible) = match selection_rect {
            Some((x0, y0, x1, y1)) => (
                IMAGE_MARGIN + x0.min(x1),
                IMAGE_MARGIN + y0.min(y1),
                (x1 - x0).abs(),
                (y1 - y0).abs(),
                true,
            ),
            None => (IMAGE_MARGIN, IMAGE_MARGIN, 0.0, 0.0, false),
        };
        let image = image
            .canvas_left(IMAGE_MARGIN)
            .canvas_top(IMAGE_MARGIN)
            .width(display_width)
            .height(display_height)
            .is_hit_test_visible(false);
        let overlay = Border::new()
            .canvas_left(overlay_x)
            .canvas_top(overlay_y)
            .width(overlay_w.max(0.0))
            .height(overlay_h.max(0.0))
            .background(IMAGE_SELECTION_FILL)
            .border_brush(ThemeBrush::Accent)
            .border_thickness(Thickness::uniform(1.5))
            .opacity(if overlay_visible { 1.0 } else { 0.0 })
            .is_hit_test_visible(false);
        let pointer_surface = Border::new()
            .canvas_left(0.0)
            .canvas_top(0.0)
            .width(content_width)
            .height(content_height)
            .background(Color::transparent())
            .pointer_cursor(InputSystemCursorShape::Cross);
        let pointer_surface = self.selection_surface(pointer_surface, context);
        let canvas = Canvas::new()
            .horizontal_alignment(h_align)
            .vertical_alignment(v_align)
            .width(content_width)
            .height(content_height)
            .children((image, overlay, pointer_surface));
        ScrollView::new()
            .content_orientation(ScrollingContentOrientation::Both)
            .content(canvas)
            .horizontal_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
            .vertical_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
            .element_ref(&self.scroll_ref)
            .into()
    }
}

enum Transfer {
    Original,
    Image([u32; 4]),
    Slice(ExportSlice),
}

fn send_image(input: &WindowInput, paste: bool, rect: [u32; 4]) {
    let callback = if paste {
        &input.on_paste_image
    } else {
        &input.on_copy_image_selection
    };
    callback.call((input.id, rect));
}

const LOCAL_ORIGIN_TILE: f64 = 2048.0;

fn local_origin(view: Viewport) -> Point {
    let snap = |offset: f64, overscan: f64| {
        let raw = (offset - overscan).max(0.0);
        (raw / LOCAL_ORIGIN_TILE).floor() * LOCAL_ORIGIN_TILE
    };
    (
        snap(view.x, 2.0 * GRID_CELL_WIDTH),
        snap(view.y, 9.0 * GRID_CELL_HEIGHT),
    )
}

fn submit(
    worker: &mut Option<crate::LatestWorker>,
    name: &str,
    job: impl FnOnce() + Send + 'static,
) -> bool {
    if worker.is_none() {
        *worker = crate::LatestWorker::start(name);
    }
    worker.as_ref().is_some_and(|w| w.submit(Box::new(job)))
}
fn try_work<T>(job: impl FnOnce() -> Option<T>) -> Option<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(job))
        .ok()
        .flatten()
}
fn transpose(
    doc: &TextDocument,
    region: Option<GridRegion>,
    cancel: impl Fn() -> bool,
) -> Option<Arc<TextDocument>> {
    let table = Table::parse_cancellable(doc.text(), true, &cancel)?;
    let region = region.unwrap_or_else(|| GridRegion {
        rows: 0..table.rows(),
        cols: 0..table.cols(),
    });
    let text = table.export_cancellable(doc.text(), region.rows, region.cols, true, &cancel)?;
    TextDocument::build(text, cancel).map(Arc::new)
}
fn first_press(event: KeyEventInfo) -> bool {
    !event.status.is_released && !event.status.was_down && event.status.repeat_count <= 1
}
fn focus_changed(focus: &FocusedAction, key: &'static str, entered: bool) {
    if entered {
        focus.set(Some(key));
    } else if focus.get() == Some(key) {
        focus.set(None);
    }
}

enum KeyAction {
    Pass,
    Consume,
    Message(Msg),
    Navigate(i32),
    Scroll(ScrollInput),
}
struct KeyGate {
    focused: FocusedAction,
    drag: DragGuard,
    editor: Rc<Cell<bool>>,
    open: bool,
    image: bool,
    transposing: bool,
}
impl KeyGate {
    fn route(&self, event: KeyEventInfo) -> KeyAction {
        use KeyAction::*;
        let ctrl = event.modifiers.contains(InputModifiers::CONTROL);
        let shift = event.modifiers.contains(InputModifiers::SHIFT);
        let key = event.key;
        let button = self.focused.get().is_some();
        let activation = matches!(key, VirtualKey::ENTER | VirtualKey::SPACE);
        let zoom = self.image && ctrl && matches!(key.0, 0xBB | 0x6B | 0xBD | 0x6D | 0x30 | 0x60);
        if self.drag.blocked() && (activation || ctrl && key == VirtualKey::C || zoom) {
            return Consume;
        }
        if button && activation {
            return Pass;
        }
        if key == VirtualKey::ESCAPE || key == VirtualKey::SPACE && !self.open {
            return if first_press(event) {
                Message(Msg::Escape)
            } else {
                Consume
            };
        }
        if ctrl && key == VirtualKey::F {
            return Message(Msg::ToggleFind);
        }
        if key == VK_F3 || ctrl && key == VirtualKey::G {
            return Message(if shift { Msg::Previous } else { Msg::Next });
        }
        if zoom {
            return Message(match key.0 {
                0xBB | 0x6B => Msg::ZoomIn,
                0xBD | 0x6D => Msg::ZoomOut,
                _ => Msg::ResetZoom,
            });
        }
        if !button && !self.editor.get() && !self.image && let Some(action) = ScrollInput::key(event) {
            return Scroll(action);
        }
        if !self.open {
            match key {
                VirtualKey::UP => return Navigate(-1),
                VirtualKey::DOWN => return Navigate(1),
                _ => {}
            }
        }
        if !self.editor.get() && !button {
            match key {
                VirtualKey::C if ctrl && !shift => return Message(Msg::CopyKey),
                VirtualKey::ENTER if self.transposing => return Consume,
                VirtualKey::ENTER => return Message(Msg::PasteKey),
                _ => {}
            }
        }
        Pass
    }
}

#[cfg(test)]
fn match_index_at(matches: &[(usize, usize)], position: usize) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    let next = matches.partition_point(|&(start, _)| start <= position);
    if next == 0 {
        return None;
    }
    let index = next - 1;
    (position < matches[index].1).then_some(index)
}

fn text_line_runs(
    line: &str,
    line_start: usize,
    selection: Option<(usize, usize)>,
    matches: &[(usize, usize)],
    find_index: usize,
    query_active: bool,
) -> Vec<(String, RunStyle)> {
    let line_end = line_start + line.len();
    let sel_range = selection.and_then(|(start, end)| {
        let (start, end) = (start.min(end), start.max(end));
        (start < line_end && end > line_start).then_some((start, end))
    });
    let mut match_cursor = if query_active && !matches.is_empty() {
        let next = matches.partition_point(|&(start, _)| start <= line_start);
        let mut cursor = next.saturating_sub(1);
        while cursor < matches.len() && matches[cursor].1 <= line_start {
            cursor += 1;
        }
        cursor
    } else {
        matches.len()
    };
    let has_match = match_cursor < matches.len() && matches[match_cursor].0 < line_end;
    if sel_range.is_none() && !has_match && !line.contains(['\t', '\r', '\u{2028}', '\u{2029}']) {
        if line.is_empty() {
            return Vec::new();
        }
        return vec![(
            line.to_owned(),
            RunStyle {
                kind: RunKind::Normal,
                bold: false,
            },
        )];
    }

    let mut runs: Vec<(String, RunStyle)> = Vec::new();
    let mut previous = None;
    let mut text = String::new();
    for (byte_index, ch) in line.char_indices() {
        let position = line_start + byte_index;
        let selected = sel_range.is_some_and(|(start, end)| start <= position && position < end);
        while match_cursor < matches.len() && matches[match_cursor].1 <= position {
            match_cursor += 1;
        }
        let match_index = (match_cursor < matches.len()
            && matches[match_cursor].0 <= position
            && position < matches[match_cursor].1)
            .then_some(match_cursor);
        let is_current = match_index == Some(find_index);
        let kind = if selected {
            RunKind::Selected
        } else if is_current {
            RunKind::Current
        } else if match_index.is_some() {
            RunKind::Find
        } else {
            RunKind::Normal
        };
        let style = RunStyle {
            kind,
            bold: is_current,
        };
        if let Some(previous_style) = previous
            && previous_style != style
        {
            runs.push((std::mem::take(&mut text), previous_style));
        }
        previous = Some(style);
        // Keep offsets in the original text, even when a highlight splits a line.
        if ch == '\t' {
            text.push_str(TAB_SPACES);
        } else if matches!(ch, '\r' | '\u{2028}' | '\u{2029}') {
            text.push(' ');
        } else {
            text.push(ch);
        }
    }
    if let Some(style) = previous {
        runs.push((text, style));
    }
    runs
}

fn grid_point_to_cell(x: f64, y: f64, rows: usize, cols: usize) -> (usize, usize) {
    if rows == 0 || cols == 0 {
        return (0, 0);
    }
    let col = if x < GRID_GUTTER {
        0
    } else {
        (((x - GRID_GUTTER) / GRID_CELL_WIDTH).floor().max(0.0) as usize).min(cols - 1)
    };
    let row = if y < GRID_CELL_HEIGHT {
        0
    } else {
        (((y - GRID_CELL_HEIGHT) / GRID_CELL_HEIGHT).floor().max(0.0) as usize).min(rows - 1)
    };
    (row, col)
}

fn column_label(mut index: usize) -> String {
    let mut chars = Vec::new();
    loop {
        chars.push((b'A' + (index % 26) as u8) as char);
        if index < 26 {
            break;
        }
        index = index / 26 - 1;
    }
    chars.into_iter().rev().collect()
}

struct GridCellBox {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

struct GridCellState {
    selected: bool,
    current: bool,
    matched: bool,
    header: bool,
}

fn grid_empty_slot() -> View {
    let text = TextBlock::new()
        .text("")
        .font_size(12.0)
        .width(0.0)
        .height(0.0)
        .text_wrapping(TextWrapping::NoWrap)
        .text_trimming(TextTrimming::CharacterEllipsis)
        .text_alignment(TextAlignment::Left)
        .vertical_alignment(VerticalAlignment::Center)
        .is_hit_test_visible(false)
        .ui_font();
    Border::new()
        .canvas_left(0.0)
        .canvas_top(0.0)
        .width(0.0)
        .height(0.0)
        .opacity(0.0)
        .background(Color::transparent())
        .border_brush(ThemeBrush::CardStroke)
        .border_thickness(Thickness::uniform(1.0))
        .padding(Thickness {
            left: 4.0,
            top: 2.0,
            right: 4.0,
            bottom: 2.0,
        })
        .is_hit_test_visible(false)
        .content(text)
        .into()
}

fn grid_cell_view(label: &str, rect: GridCellBox, state: GridCellState) -> View {
    let GridCellBox {
        x,
        y,
        width,
        height,
    } = rect;
    let GridCellState {
        selected,
        current,
        matched,
        header,
    } = state;
    let background: Brush = if selected || current {
        ThemeBrush::Accent.into()
    } else if matched {
        FIND_HIGHLIGHT.into()
    } else if header {
        ThemeBrush::CardBackground.into()
    } else {
        Color::transparent().into()
    };
    let foreground: Brush = if selected || current {
        ThemeBrush::TextOnAccent.into()
    } else {
        ThemeBrush::PrimaryText.into()
    };
    let text_width = (width - 8.0).max(0.0);
    let text = TextBlock::new()
        .text(label)
        .font_size(12.0)
        .foreground(foreground)
        .width(text_width)
        .height((height - 4.0).max(0.0))
        .text_wrapping(TextWrapping::NoWrap)
        .text_trimming(TextTrimming::CharacterEllipsis)
        .text_alignment(if header {
            TextAlignment::Center
        } else {
            TextAlignment::Left
        })
        .vertical_alignment(VerticalAlignment::Center)
        .is_hit_test_visible(false)
        .ui_font();
    let mut cell = Border::new()
        .canvas_left(x)
        .canvas_top(y)
        .width(width)
        .height(height)
        .background(background)
        .border_brush(ThemeBrush::CardStroke)
        .border_thickness(Thickness::uniform(1.0))
        .padding(Thickness {
            left: 4.0,
            top: 2.0,
            right: 4.0,
            bottom: 2.0,
        })
        .is_hit_test_visible(false)
        .content(text);
    if current {
        cell = cell
            .border_brush(ThemeBrush::SystemCaution)
            .border_thickness(Thickness::uniform(2.0));
    }
    cell.into()
}

fn fit_image_zoom(
    (width, height): (u32, u32),
    viewport_width: f64,
    viewport_height: f64,
) -> Option<f64> {
    // WinUI reports a zero viewport before the first layout pass.
    let available_width = viewport_width - 2.0 * IMAGE_MARGIN;
    let available_height = viewport_height - 2.0 * IMAGE_MARGIN;
    if available_width <= 0.0 || available_height <= 0.0 {
        return None;
    }
    Some(
        (available_width / f64::from(width))
            .min(available_height / f64::from(height))
            .clamp(ZOOM_MIN, 4.0),
    )
}

fn display_rect_to_image_pixels(
    rect: (f64, f64, f64, f64),
    zoom: f64,
    width: u32,
    height: u32,
) -> Option<[u32; 4]> {
    if width == 0 || height == 0 || !zoom.is_finite() || zoom <= 0.0 {
        return None;
    }
    let display_width = width as f64 * zoom;
    let display_height = height as f64 * zoom;
    let x0 = rect.0.min(rect.2).clamp(0.0, display_width);
    let y0 = rect.1.min(rect.3).clamp(0.0, display_height);
    let x1 = rect.0.max(rect.2).clamp(0.0, display_width);
    let y1 = rect.1.max(rect.3).clamp(0.0, display_height);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let px0 = (x0 / zoom).floor().clamp(0.0, width as f64) as u32;
    let py0 = (y0 / zoom).floor().clamp(0.0, height as f64) as u32;
    let px1 = (x1 / zoom).ceil().clamp(0.0, width as f64) as u32;
    let py1 = (y1 / zoom).ceil().clamp(0.0, height as f64) as u32;
    if px1 <= px0 || py1 <= py0 {
        return None;
    }
    Some([px0, py0, px1 - px0, py1 - py0])
}

fn image_pixels_to_display(
    rect: [u32; 4],
    zoom: f64,
    width: u32,
    height: u32,
) -> (f64, f64, f64, f64) {
    if !zoom.is_finite() || zoom <= 0.0 || width == 0 || height == 0 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let x = (rect[0] as f64 * zoom).clamp(0.0, width as f64 * zoom);
    let y = (rect[1] as f64 * zoom).clamp(0.0, height as f64 * zoom);
    let w = (rect[2] as f64 * zoom).clamp(0.0, width as f64 * zoom - x);
    let h = (rect[3] as f64 * zoom).clamp(0.0, height as f64 * zoom - y);
    (x, y, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> WindowInput {
        WindowInput {
            id: 42,
            loaded: true,
            preview: Rc::new(Preview::Text(String::new())),
            doc: None,
            grid: None,
            on_export_slice: Callback::new(|_| {}),
            on_paste_image: Callback::new(|_| {}),
            title: String::new(),
            strings: Strings::new(true),
            position: ScreenPoint::new(0, 0),
            size: (720.0, 560.0),
            hwnd: Rc::default(),
            on_close: Callback::new(|_| {}),
            on_copy: Callback::new(|_| {}),
            on_paste: Callback::new(|_| {}),
            on_ocr: Callback::new(|_| {}),

            on_copy_image_selection: Callback::new(|_| {}),
            on_navigate: Callback::new(|_| {}),
            feedback: None,
            visual_epoch: 0,
        }
    }
    fn doc(text: impl Into<String>) -> Arc<TextDocument> {
        Arc::new(TextDocument::build(text.into(), || false).unwrap())
    }
    fn window(text: &str) -> QuickLookWindow {
        let mut window = QuickLookWindow::initial(&input());
        let doc = doc(text);
        window.grid = GridIndex::build(doc.clone(), || false).map(Arc::new);
        window.doc = Some(doc);
        window
    }
    fn image_window() -> QuickLookWindow {
        let mut window = QuickLookWindow::initial(&input());
        window.image = Some(EncodedImage::new(vec![1u8]));
        window.image_size = Some((2048, 128));
        window.zoom = 0.5;
        window
    }
    fn key(key: VirtualKey, ctrl: bool) -> KeyEventInfo {
        KeyEventInfo {
            key,
            original_key: key,
            status: Default::default(),
            modifiers: if ctrl {
                InputModifiers::CONTROL
            } else {
                InputModifiers::NONE
            },
        }
    }
    fn gate(w: &QuickLookWindow) -> KeyGate {
        KeyGate {
            focused: w.focused_action.clone(),
            drag: w.drag.clone(),
            editor: w.find_focused.clone(),
            open: w.find_open,
            image: w.mode() == BodyMode::Image,
            transposing: w.transposing,
        }
    }
    fn pointer(id: u32, x: f64, y: f64) -> PointerEventInfo {
        PointerEventInfo {
            pointer_id: id,
            x,
            y,
            ..Default::default()
        }
    }
    fn metrics(x: f64, y: f64, user_initiated: bool) -> ScrollViewMetrics {
        ScrollViewMetrics {
            horizontal_offset: x,
            vertical_offset: y,
            viewport_width: 700.0,
            viewport_height: 300.0,
            extent_width: 5000.0,
            extent_height: 6000.0,
            user_initiated,
        }
    }

    #[test]
    fn line_and_cell_mapping_handles_crlf_and_multibyte() {
        let doc = doc("ab\ncd\r\nαβ\n");
        assert_eq!(
            (0..4)
                .map(|i| doc.line_range(i).unwrap())
                .collect::<Vec<_>>(),
            [0..2, 3..5, 7..11, 12..12]
        );
        for (line, byte) in [(1, 4), (2, 9)] {
            assert_eq!(doc.byte_at(line, TEXT_CELL_WIDTH), Some(byte));
            assert_eq!(doc.line_of(byte), Some(line));
        }
        assert_eq!(doc.byte_at(2, 999.0), Some(11));
        assert_eq!(doc.line_of(12), Some(3));
        assert_eq!(
            doc.hit_test(
                Viewport::default(),
                TEXT_PADDING + 1.5 * TEXT_CELL_WIDTH,
                TEXT_PADDING + 1.2 * TEXT_LINE_HEIGHT
            ),
            Some(4)
        );
    }

    #[test]
    fn long_line_hit_testing_uses_consolas_advance_and_full_width_cjk() {
        let source = format!("{}{}\tz", "a".repeat(128), "中".repeat(120));
        let doc = doc(source.clone());
        let hit = |x| {
            doc.hit_test(Viewport::default(), TEXT_PADDING + x, TEXT_PADDING)
                .unwrap()
        };
        let advance = 7.1474609375;
        let cjk_start = 128.0 * advance;
        let tab_start = cjk_start + 120.0 * 13.0;
        assert_eq!(hit(120.5 * advance), 120);
        assert_eq!(hit(cjk_start - 0.1), 127);
        assert_eq!(hit(cjk_start + 119.5 * 13.0), 128 + 119 * 3);
        assert_eq!(hit(tab_start + 3.9 * advance), 128 + 120 * 3);
        assert_eq!(hit(tab_start + 4.1 * advance), source.len() - 1);
        assert_eq!(doc.max_visual_width, tab_start + 5.0 * advance);
    }

    #[test]
    fn tab_expansion_is_only_for_display() {
        let source = "a\tb";
        let selection = Some((1, 2));
        let runs = text_line_runs(source, 0, selection, &[], 0, false);
        assert_eq!(runs[1].0, "    ");
        assert_eq!(runs[1].1.kind, RunKind::Selected);
        assert_eq!(doc(source).selection(1..2), Some("\t"));
    }

    #[test]
    fn only_loaded_rectangular_previews_offer_a_grid() {
        for text in ["a,b\n1,2", "a\tb"] {
            let w = window(text);
            assert!(w.action_enabled("toggle_grid"));
            let grid = w.grid.as_ref().unwrap();
            assert_eq!(grid.cols, 2);
            assert_eq!(grid.find("b", || false).unwrap().indexed_matches, [(0, 1)]);
        }
        assert!(!window("a\tb\n1").action_enabled("toggle_grid"));
        assert!(!window("plain text").action_enabled("toggle_grid"));
        assert!(!image_window().action_enabled("toggle_grid"));
    }
    #[test]
    fn selected_text_normalizes_and_rejects_empty_ranges() {
        let mut w = window("αβγ");
        for (range, expected) in [
            (Some((0, 4)), Some("αβ")),
            (Some((4, 0)), Some("αβ")),
            (Some((0, 1)), None),
            (Some((0, 0)), None),
            (None, None),
        ] {
            w.selection = range;
            let result = match w.transfer_target(&Msg::CopySelection) {
                Some(Transfer::Slice(slice)) => slice.materialize(),
                _ => None,
            };
            assert_eq!(result.as_deref(), expected);
        }
    }

    #[test]
    fn text_find_styles_selection_and_current_match() {
        let source = "ababa";
        let matches = doc(source).find("aba", || false).unwrap().indexed_matches;
        assert_eq!(matches, vec![(0, 3)]);
        let runs = text_line_runs(source, 0, Some((1, 2)), &matches, 0, true);
        let kinds: Vec<(String, RunStyle)> = runs;
        assert_eq!(kinds[0].0, "a");
        assert_eq!(kinds[0].1.kind, RunKind::Current);
        assert!(kinds[0].1.bold);
        assert_eq!(kinds[1].0, "b");
        assert_eq!(kinds[1].1.kind, RunKind::Selected);
        assert!(kinds[1].1.bold);
        assert_eq!(kinds[2].0, "a");
        assert_eq!(kinds[2].1.kind, RunKind::Current);
        assert_eq!(kinds[3].0, "ba");
        assert_eq!(kinds[3].1.kind, RunKind::Normal);
    }

    #[test]
    fn match_lookup_finds_covering_interval() {
        let matches = vec![(2, 5), (10, 12)];
        assert_eq!(match_index_at(&matches, 1), None);
        assert_eq!(match_index_at(&matches, 2), Some(0));
        assert_eq!(match_index_at(&matches, 4), Some(0));
        assert_eq!(match_index_at(&matches, 5), None);
        assert_eq!(match_index_at(&matches, 10), Some(1));
        assert_eq!(match_index_at(&matches, 12), None);
    }

    #[test]
    fn grid_hit_testing_covers_headers_cells_and_outside() {
        let w = window(&"a\tb\tc\td\n".repeat(5));
        let grid = w.grid.unwrap();
        let hit = |x, y| grid.hit_test(Viewport::default(), x, y);
        assert_eq!(hit(1.0, 1.0), GridHit::All);
        assert_eq!(
            hit(GRID_GUTTER + GRID_CELL_WIDTH * 2.2, 5.0),
            GridHit::Column(2)
        );
        assert_eq!(hit(5.0, GRID_CELL_HEIGHT * 4.2), GridHit::Row(3));
        assert_eq!(
            hit(GRID_GUTTER + GRID_CELL_WIDTH * 1.5, GRID_CELL_HEIGHT * 3.5),
            GridHit::Cell(2, 1)
        );
        assert_eq!(
            hit(GRID_GUTTER + 4.0 * GRID_CELL_WIDTH, 1.0),
            GridHit::Outside
        );
        assert_eq!(hit(-1.0, 1.0), GridHit::Outside);
    }
    #[test]
    fn grid_anchor_regions_select_rectangle_row_column_and_all() {
        let rows = 4;
        let cols = 3;
        let cell = GridAnchor::Cell(1, 1).region((2, 2), rows, cols);
        assert_eq!(cell.rows, 1..3);
        assert_eq!(cell.cols, 1..3);
        let column = GridAnchor::Column(1).region((0, 0), rows, cols);
        assert_eq!(column.rows, 0..4);
        assert_eq!(column.cols, 0..2);
        let row = GridAnchor::Row(2).region((2, 0), rows, cols);
        assert_eq!(row.rows, 2..3);
        assert_eq!(row.cols, 0..3);
        let all = GridAnchor::All.region((2, 2), rows, cols);
        assert_eq!(all.rows, 0..4);
        assert_eq!(all.cols, 0..3);
    }

    #[test]
    fn grid_point_clamps_to_table_bounds() {
        assert_eq!(grid_point_to_cell(-50.0, -50.0, 4, 3), (0, 0));
        assert_eq!(grid_point_to_cell(100_000.0, 100_000.0, 4, 3), (3, 2));
        assert_eq!(
            grid_point_to_cell(
                GRID_GUTTER + GRID_CELL_WIDTH * 1.1,
                GRID_CELL_HEIGHT + GRID_CELL_HEIGHT * 2.1,
                4,
                3
            ),
            (2, 1)
        );
    }

    #[test]
    fn grid_visible_range_covers_viewport_with_overscan() {
        let w = window(&format!("{}\n", "a\t".repeat(19)).repeat(100));
        let grid = w.grid.unwrap();
        let mut view = Viewport {
            width: 500.0,
            height: 300.0,
            ..Default::default()
        };
        let (rows, cols) = grid.visible_cells(view);
        assert!(rows.start == 0 && rows.end > 10 && cols.start == 0 && cols.end > 3);
        view.y = 51.0 * GRID_CELL_HEIGHT;
        let (rows, cols) = grid.visible_cells(view);
        assert!(
            rows.start > 40
                && rows.start < 51
                && rows.end > 60
                && rows.end <= 100
                && cols.end <= 20
        );
    }
    #[test]
    fn table_region_export_and_transpose() {
        let text = "a\tb\tc\n1\t2\t3\n4\t5\t6";
        let table = Table::parse_preserving_bom(text).unwrap();
        let region = GridAnchor::Cell(1, 1).region((2, 2), table.rows(), table.cols());
        assert_eq!(
            table
                .export(text, region.rows.clone(), region.cols.clone(), false)
                .as_deref(),
            Some("2\t3\n5\t6")
        );
        assert_eq!(
            table
                .export(text, region.rows, region.cols, true)
                .as_deref(),
            Some("2\t5\n3\t6")
        );
        assert_eq!(
            table.export(text, 0..3, 0..3, true).as_deref(),
            Some("a\t1\t4\nb\t2\t5\nc\t3\t6")
        );
    }

    #[test]
    fn grid_find_counts_and_steps_row_major_with_wrap() {
        let grid = window("a\tb\tc\nx\tb\ty\nb\tz\tb").grid.unwrap();
        let result = grid.find("b", || false).unwrap();
        assert_eq!(result.total_matches, 4);
        assert_eq!(result.indexed_matches, [(0, 1), (1, 1), (2, 0), (2, 2)]);
        assert_eq!(result.step(0, false), Some(3));
        assert_eq!(result.step(3, true), Some(0));
        assert_eq!(grid.find("missing", || false).unwrap().total_matches, 0);
    }
    #[test]
    fn cell_labels_stop_at_first_line_and_byte_limit() {
        let grid = window(&format!(
            "\"first\nsecond\"\tonly\t{}\t{}",
            "a".repeat(1100),
            "é".repeat(1024)
        ))
        .grid
        .unwrap();
        assert_eq!(&*grid.label(0, 0).unwrap(), "first…");
        assert_eq!(&*grid.label(0, 1).unwrap(), "only");
        for col in 2..4 {
            let label = grid.label(0, col).unwrap();
            assert_eq!(label.strip_suffix('…').unwrap().len(), 1024);
            assert!(Arc::ptr_eq(&label, &grid.label(0, col).unwrap()));
        }
    }
    #[test]
    fn quicklook_fits_the_measured_viewport_and_keeps_selection_in_image_pixels() {
        assert_eq!(fit_image_zoom((320, 180), 0.0, 0.0), None);
        assert_eq!(fit_image_zoom((320, 180), 976.0, 616.0), Some(3.0));
        assert_eq!(fit_image_zoom((8, 8), 976.0, 616.0), Some(4.0));
        let zoom = fit_image_zoom((1024, 2048), 976.0, 784.0).unwrap();
        assert_eq!(zoom, 0.375);
        assert_eq!(
            display_rect_to_image_pixels((0.0, 0.0, 384.0, 768.0), zoom, 1024, 2048),
            Some([0, 0, 1024, 2048])
        );
    }

    #[test]
    fn image_selection_maps_display_rect_to_original_pixels() {
        let rect = display_rect_to_image_pixels((0.0, 0.0, 200.0, 100.0), 2.0, 100, 50);
        assert_eq!(rect, Some([0, 0, 100, 50]));
        let rect = display_rect_to_image_pixels((50.0, 50.0, 150.0, 100.0), 2.0, 100, 50);
        assert_eq!(rect, Some([25, 25, 50, 25]));
        assert_eq!(
            display_rect_to_image_pixels((10.0, 10.0, 10.0, 20.0), 2.0, 100, 50),
            None
        );
        assert_eq!(
            display_rect_to_image_pixels((-10.0, -10.0, 10.0, 10.0), 2.0, 100, 50),
            Some([0, 0, 5, 5])
        );
        assert_eq!(
            display_rect_to_image_pixels((190.0, 90.0, 500.0, 500.0), 2.0, 100, 50),
            Some([95, 45, 5, 5])
        );
    }

    #[test]
    fn image_pixels_render_back_from_original_selection() {
        let (x, y, w, h) = image_pixels_to_display([25, 25, 50, 25], 2.0, 100, 50);
        assert_eq!((x, y, w, h), (50.0, 50.0, 100.0, 50.0));
    }

    #[test]
    fn stale_viewport_messages_are_ignored_after_scroll_serial_changes() {
        let mut state = ScrollState::default();
        state.reset();
        assert!(!state.observe(0, metrics(120.0, 104.0, true)));
        assert_eq!(state.user_scroll_epoch, 0);
        assert!(!state.ready());
        assert!(state.observe(1, metrics(120.0, 104.0, false)));
        assert_eq!(state.view.x, 120.0);
        assert_eq!(state.view.y, 104.0);
    }

    #[test]
    fn unmeasured_view_keeps_new_hit_and_defers_retry_until_valid_metrics() {
        let mut s = ScrollState::default();
        s.observe(0, metrics(0.0, 0.0, false));
        let old = s.begin(7, (200.0, 300.0));
        s.observe(0, ScrollViewMetrics::default());
        s.queue_find((9, 10), None);
        assert!(!s.finish(old, 7, Some(metrics(200.0, 300.0, false))));
        assert_eq!(s.pending_find_scroll.unwrap().hit, (9, 10));
        assert!(!s.ready());
        s.observe(0, metrics(0.0, 0.0, false));
        let id = s.begin(7, (30.0, 40.0));
        assert!(s.finish(id, 7, Some(ScrollViewMetrics::default())));
        assert!(!s.ready());
        assert!(s.pending_find_scroll.unwrap().retried);
        s.observe(0, metrics(0.0, 0.0, false));
        let retry = s.begin(7, (30.0, 40.0));
        assert!(!s.finish(retry, 7, Some(metrics(30.0, 40.0, false))));
        assert!(s.pending_find_scroll.is_none());
    }

    #[test]
    fn standard_scroller_exposes_full_width_for_text_output_and_grid() {
        let line = "x".repeat(300);
        let mut table = window(&"a\t".repeat(20));
        table.show_grid = true;
        let mut output = window("a\tb");
        output.grid_output = Some(doc(&line));
        for w in [window(&line), output, table] {
            let (width, height) = w.extent();
            assert!(!w.virtual_mode() && width > QUICKLOOK_WIDTH);
            assert_eq!(
                w.document_scroller(Border::new()),
                ScrollView::new()
                    .element_ref(&w.scroll_ref)
                    .content_orientation(ScrollingContentOrientation::Both)
                    .horizontal_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
                    .vertical_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
                    .content(
                        Border::new()
                            .width(width)
                            .height(height)
                            .horizontal_alignment(HorizontalAlignment::Left)
                            .vertical_alignment(VerticalAlignment::Top)
                    )
            );
        }
    }
    #[test]
    fn standard_drag_uses_submitted_local_origin_even_after_new_metrics() {
        let mut w = window(&"abcdefghij\n".repeat(20_000));
        let mut submitted = Viewport {
            x: 0.0,
            y: 200_000.0,
            width: 500.0,
            height: 300.0,
        };
        (submitted.x, submitted.y) = local_origin(submitted);
        w.scroll.observe(0, metrics(0.0, 300_000.0, false));
        let y = 200_000.0 + TEXT_PADDING - submitted.y;
        let id = w.drag.press(7);
        w.handle_drag(DragPhase::Press, id, pointer(7, TEXT_PADDING, y), submitted);
        w.handle_drag(
            DragPhase::Release,
            id,
            pointer(7, TEXT_PADDING + 2.5 * TEXT_CELL_WIDTH, y),
            submitted,
        );
        assert_eq!(w.selection, Some((110_000, 110_002)));
    }

    #[test]
    fn synchronous_tab_enter_and_semantic_keys_survive_summary_replacement() {
        let mut w = window("summary");
        w.loaded = false;
        let gate = gate(&w);
        let enter = key(VirtualKey::ENTER, false);
        assert!(matches!(
            gate.route(enter),
            KeyAction::Message(Msg::PasteKey)
        ));
        focus_changed(&w.focused_action, "close", true);
        focus_changed(&w.focused_action, "paste_all", false);
        assert!(matches!(gate.route(enter), KeyAction::Pass));
        assert!(matches!(
            gate.route(key(VirtualKey::SPACE, false)),
            KeyAction::Pass
        ));
        assert!(!w.action_enabled("toggle_grid"));
        w.loaded = true;
        w.grid = window("a\tb").grid;
        for name in ["toggle_grid", "copy_all", "paste_all", "close"] {
            assert!(w.action_enabled(name));
        }
        assert!(w.action_enabled(w.focused_action.get().unwrap()));
        assert!(matches!(gate.route(enter), KeyAction::Pass));
        w.grid_output = Some(doc("a\nb"));
        assert!(!w.action_enabled("toggle_grid"));
        for name in ["copy_result", "paste_result", "back_table", "close"] {
            assert!(w.action_enabled(name));
        }
        focus_changed(&w.focused_action, "close", false);
        assert!(matches!(
            gate.route(enter),
            KeyAction::Message(Msg::PasteKey)
        ));
        let mut esc = key(VirtualKey::ESCAPE, false);
        assert!(matches!(gate.route(esc), KeyAction::Message(Msg::Escape)));
        esc.status.was_down = true;
        assert!(matches!(gate.route(esc), KeyAction::Consume));
    }
    #[test]
    fn summary_cannot_create_or_export_selections() {
        let mut w = window("summary");
        w.loaded = false;
        let id = w.drag.press(7);
        w.handle_drag(DragPhase::Press, id, pointer(7, 12.0, 12.0), w.scroll.view);
        assert!(w.text_anchor.is_none());
        w.drag.commit(id);
        w.selection = Some((0, 5));
        for key in ["copy_sel", "paste_sel", "clear_sel"] {
            assert!(!w.action_enabled(key));
        }
        assert!(w.transfer_target(&Msg::CopySelection).is_none());
        assert!(matches!(
            w.transfer_target(&Msg::PasteKey),
            Some(Transfer::Original)
        ));
    }
    #[test]
    fn synchronous_drag_blocks_four_entries_button_activation_and_zoom() {
        let w = image_window();
        let gate = gate(&w);
        let id = w.drag.press(7);
        focus_changed(&w.focused_action, "paste_all", true);
        for msg in [
            Msg::CopyKey,
            Msg::PasteKey,
            Msg::Copy,
            Msg::Paste,
            Msg::ZoomIn,
            Msg::ZoomOut,
            Msg::ResetZoom,
        ] {
            assert!(w.blocked(&msg));
        }
        for k in [
            key(VirtualKey::C, true),
            key(VirtualKey::ENTER, false),
            key(VirtualKey::SPACE, false),
            key(VirtualKey(0xBB), true),
            key(VirtualKey(0xBD), true),
            key(VirtualKey(0x30), true),
        ] {
            assert!(matches!(gate.route(k), KeyAction::Consume));
        }
        assert!(!w.action_enabled("zoom_in"));
        w.drag.commit(id);
        assert!(w.action_enabled("zoom_in"));
        assert!(matches!(
            gate.route(key(VirtualKey(0xBB), true)),
            KeyAction::Message(Msg::ZoomIn)
        ));
    }
    #[test]
    fn selection_release_returns_enter_from_buttons_to_the_selection() {
        let mut grid = window("a\tb");
        grid.show_grid = true;
        let mut output = window("a\tb");
        output.grid_output = Some(doc("abc\ndef"));
        for (mut w, button) in [
            (window("abc\tdef"), "toggle_grid"),
            (output, "back_table"),
            (grid, "toggle_grid"),
            (image_window(), "zoom_in"),
        ] {
            let gate = gate(&w);
            let enter = key(VirtualKey::ENTER, false);
            focus_changed(&w.focused_action, button, true);
            assert!(matches!(gate.route(enter), KeyAction::Pass));
            let id = w.drag.press(7);
            w.handle_drag(DragPhase::Press, id, pointer(7, 12.0, 12.0), w.scroll.view);
            assert!(matches!(gate.route(enter), KeyAction::Consume));
            w.handle_drag(
                DragPhase::Release,
                id,
                pointer(7, 42.0, 30.0),
                w.scroll.view,
            );
            assert!(w.has_selection());
            assert!(matches!(
                gate.route(enter),
                KeyAction::Message(Msg::PasteKey)
            ));
            assert!(matches!(
                w.transfer_target(&Msg::PasteKey),
                Some(Transfer::Slice(_) | Transfer::Image(_))
            ));
        }
    }
    #[test]
    fn same_pointer_repress_and_external_loss_cannot_clear_new_drag() {
        let mut w = window("abcdef");
        focus_changed(&w.focused_action, "close", true);
        let e = pointer(9, 12.0, 12.0);
        let old = w.drag.press(9);
        w.handle_drag(DragPhase::Press, old, e, w.scroll.view);
        let current = w.drag.press(9);
        assert!(current.1 > old.1);
        w.handle_drag(DragPhase::Release, old, e, w.scroll.view);
        w.handle_drag(DragPhase::Lost, old, e, w.scroll.view);
        assert_eq!(w.drag.current(), Some(current));
        w.handle_drag(DragPhase::Press, current, e, w.scroll.view);
        w.handle_drag(
            DragPhase::Release,
            current,
            pointer(10, 60.0, 12.0),
            w.scroll.view,
        );
        assert!(w.drag.blocked());
        w.handle_drag(DragPhase::Lost, current, e, w.scroll.view);
        assert!(!w.drag.blocked());
        assert!(!w.blocked(&Msg::CopyKey));
        assert!(!w.blocked(&Msg::ZoomIn));
        w.handle_drag(DragPhase::Release, current, e, w.scroll.view);
        assert!(!w.drag.blocked());
        assert_eq!(w.focused_action.get(), Some("close"));
        let next = w.drag.press(9);
        w.handle_drag(DragPhase::Press, next, e, w.scroll.view);
        w.handle_drag(DragPhase::Move, next, pointer(9, 21.0, 12.0), w.scroll.view);
        w.handle_drag(
            DragPhase::Release,
            next,
            pointer(9, 30.0, 12.0),
            w.scroll.view,
        );
        w.handle_drag(DragPhase::Lost, next, e, w.scroll.view);
        assert!(!w.drag.blocked());
        assert_eq!(w.selection, Some((0, 2)));
    }
    #[test]
    fn copy_and_paste_share_preview_pixels_after_release_then_capture_loss() {
        let mut w = image_window();
        let id = w.drag.press(5);
        w.handle_drag(
            DragPhase::Press,
            id,
            pointer(5, 8.0 + 100.0, 8.0 + 10.0),
            w.scroll.view,
        );
        w.handle_drag(DragPhase::Move, id, pointer(5, 408.0, 48.0), w.scroll.view);
        w.handle_drag(
            DragPhase::Release,
            id,
            pointer(5, 908.0, 68.0),
            w.scroll.view,
        );
        w.handle_drag(DragPhase::Lost, id, pointer(5, 0.0, 0.0), w.scroll.view);
        let mut input = input();
        let copied = Rc::new(Cell::new(None));
        let pasted = Rc::new(Cell::new(None));
        let (a, b) = (copied.clone(), pasted.clone());
        input.on_copy_image_selection = Callback::new(move |value| a.set(Some(value)));
        input.on_paste_image = Callback::new(move |value| b.set(Some(value)));
        for (msg, paste) in [
            (Msg::CopyKey, false),
            (Msg::PasteKey, true),
            (Msg::CopySelection, false),
            (Msg::PasteSelection, true),
        ] {
            let Some(Transfer::Image(rect)) = w.transfer_target(&msg) else {
                panic!()
            };
            send_image(&input, paste, rect);
        }
        assert_eq!(copied.get(), Some((42, [200, 20, 1600, 100])));
        assert_eq!(copied.get(), pasted.get());
        w.clear_selection();
        for msg in [Msg::PasteKey, Msg::CopyKey] {
            assert!(matches!(w.transfer_target(&msg), Some(Transfer::Original)));
        }
    }
    #[test]
    fn symmetric_shortcuts_share_source_grid_and_transposed_snapshots() {
        let mut w = window("\u{feff}A\tB\n1\t2");
        let gate = gate(&w);
        assert!(matches!(
            gate.route(key(VirtualKey::C, true)),
            KeyAction::Message(Msg::CopyKey)
        ));
        assert!(matches!(
            gate.route(key(VirtualKey::ENTER, false)),
            KeyAction::Message(Msg::PasteKey)
        ));
        let check = |w: &QuickLookWindow, expected: &str| {
            for msg in [Msg::CopyKey, Msg::PasteKey] {
                let Some(Transfer::Slice(slice)) = w.transfer_target(&msg) else {
                    panic!()
                };
                let source = match &slice {
                    ExportSlice::Text { doc, .. } => doc,
                    ExportSlice::Grid { grid, .. } => grid.doc(),
                };
                assert!(Arc::ptr_eq(source, w.document().unwrap()));
                assert_eq!(slice.materialize().as_deref(), Some(expected));
            }
        };
        w.selection = Some((0, 4));
        check(&w, "\u{feff}A");
        w.selection = None;
        w.show_grid = true;
        for msg in [Msg::CopyKey, Msg::PasteKey] {
            assert!(matches!(w.transfer_target(&msg), Some(Transfer::Original)));
        }
        w.grid_selection = Some(GridAnchor::Column(0).region((0, 0), 2, 2));
        check(&w, "\u{feff}A\n1");
        w.grid_output = transpose(w.doc.as_ref().unwrap(), None, || false);
        check(&w, "\u{feff}A\t1\nB\t2");
        w.selection = Some((5, 6));
        check(&w, "1");
        for msg in [Msg::Copy, Msg::Paste] {
            assert!(matches!(w.transfer_target(&msg), Some(Transfer::Original)));
        }
        for msg in [Msg::CopyResult, Msg::PasteResult] {
            let Some(Transfer::Slice(slice)) = w.transfer_target(&msg) else {
                panic!()
            };
            assert_eq!(slice.materialize().as_deref(), Some("\u{feff}A\t1\nB\t2"));
        }
    }
    #[test]
    fn transpose_requires_same_request_document_mode_and_selection() {
        let mut w = window("a\tb");
        w.show_grid = true;
        w.transposing = true;
        assert!(w.blocked(&Msg::PasteKey));
        assert!(matches!(
            gate(&w).route(key(VirtualKey::ENTER, false)),
            KeyAction::Consume
        ));
        assert!(!w.action_enabled("transpose"));
        let request = w.transpose_request();
        assert!(w.accept_transpose(&request));
        w.grid_selection = Some(GridRegion::corners((0, 0), (0, 1)));
        assert!(!w.accept_transpose(&request));
        w.grid_selection = None;
        w.show_grid = false;
        assert!(!w.accept_transpose(&request));
        w.show_grid = true;
        w.doc_gen.bump();
        assert!(!w.accept_transpose(&request));
        let request = w.transpose_request();
        w.transpose_gen.bump();
        assert!(!w.accept_transpose(&request));
        let canceled = w.transpose_gen.cancellation();
        w.cancel_transpose();
        assert!(transpose(w.doc.as_ref().unwrap(), None, canceled).is_none());
    }
    #[test]
    fn modes_are_independent_and_grid_uses_local_f64_hit_testing() {
        let mut w = window(&"\t".repeat(10_000));
        assert!(!w.virtual_mode());
        w.show_grid = true;
        assert!(w.virtual_mode());
        w.scroll.view = Viewport {
            x: GRID_GUTTER + 9000.0 * GRID_CELL_WIDTH,
            y: 0.0,
            width: 700.0,
            height: 300.0,
        };
        let id = w.drag.press(8);
        w.handle_drag(DragPhase::Press, id, pointer(8, 1.0, 30.0), w.scroll.view);
        w.handle_drag(
            DragPhase::Release,
            id,
            pointer(8, 133.0, 30.0),
            w.scroll.view,
        );
        assert_eq!(
            w.grid_selection,
            Some(GridRegion {
                rows: 0..1,
                cols: 9000..9002
            })
        );
        w.grid_output = Some(doc("a\nb"));
        assert!(!w.virtual_mode());
        w.grid_output = Some(doc("\n".repeat(50_000)));
        assert!(w.virtual_mode());
        w.grid_output = None;
        w.show_grid = false;
        w.doc = Some(doc("x".repeat(150_000)));
        assert!(w.virtual_mode());
        assert_eq!(
            ViewportMode::for_extent((1_000_000.0, 1_000_000.0)),
            ViewportMode::Standard
        );
    }
    #[test]
    fn virtual_keyboard_scroll_preserves_history_buttons_and_editor() {
        let w = window(&"\n".repeat(50_000));
        let gate = gate(&w);
        let extent = (2_000_000.0, 3_000_000.0);
        let view = Viewport {
            x: 30.0,
            y: 500.0,
            width: 500.0,
            height: 300.0,
        };
        for (k, ctrl, expected) in [
            (VirtualKey::PAGE_UP, false, (30.0, 200.0)),
            (VirtualKey::PAGE_DOWN, false, (30.0, 800.0)),
            (
                VirtualKey::LEFT,
                false,
                (30.0 - 4.0 * TEXT_CELL_WIDTH, 500.0),
            ),
            (
                VirtualKey::RIGHT,
                false,
                (30.0 + 4.0 * TEXT_CELL_WIDTH, 500.0),
            ),
            (VirtualKey::HOME, false, (0.0, 500.0)),
            (VirtualKey::END, false, (1_999_500.0, 500.0)),
            (VirtualKey::HOME, true, (0.0, 0.0)),
            (VirtualKey::END, true, (1_999_500.0, 2_999_700.0)),
        ] {
            let KeyAction::Scroll(action) = gate.route(key(k, ctrl)) else {
                panic!()
            };
            assert_eq!(action.target(view, extent), expected);
        }
        assert!(matches!(
            gate.route(key(VirtualKey::UP, false)),
            KeyAction::Navigate(-1)
        ));
        assert!(matches!(
            gate.route(key(VirtualKey::DOWN, false)),
            KeyAction::Navigate(1)
        ));
        let page = key(VirtualKey::PAGE_DOWN, false);
        gate.editor.set(true);
        assert!(matches!(gate.route(page), KeyAction::Pass));
        gate.editor.set(false);
        gate.focused.set(Some("close"));
        assert!(matches!(gate.route(page), KeyAction::Pass));
    }

    #[test]
    fn actual_scroll_during_debounce_or_scan_suppresses_only_automatic_reveal() {
        let mut state = ScrollState::default();
        let started = state.user_scroll_epoch;
        state.observe(0, metrics(0.0, 0.0, false));
        state.queue_find((20, 21), Some(started));
        assert!(state.pending_find_scroll.is_some());
        state.observe(0, metrics(200.0, 10.0, true));
        assert!(state.pending_find_scroll.is_none());
        state.queue_find((20, 21), Some(started));
        assert!(state.pending_find_scroll.is_none());
        state.queue_find((20, 21), None);
        assert_eq!(state.pending_find_scroll.unwrap().hit, (20, 21));
        let extent = (2_300_000_000.0, 1_000_000.0);
        for action in [
            ScrollInput::Track {
                horizontal: true,
                fraction: 0.5,
            },
            ScrollInput::wheel(PointerWheelEventInfo {
                delta: 1,
                horizontal: true,
                ..Default::default()
            }),
            ScrollInput::Page(1.0),
        ] {
            state.relative(action, extent, true);
            assert!(state.pending_find_scroll.is_none());
        }
        assert_eq!(state.view.x, (extent.0 - 700.0) / 2.0 + 0.5);
        assert_eq!(state.view.y, 310.0);
        assert_eq!(state.user_scroll_epoch, started + 4);
    }
    #[test]
    fn inflight_find_is_overridden_from_actual_view_and_wheel_steps_accumulate() {
        let mut w = window("abc");
        let gate = gate(&w);
        let s = &mut w.scroll;
        let page = key(VirtualKey::PAGE_DOWN, false);
        assert!(matches!(
            gate.route(page),
            KeyAction::Scroll(ScrollInput::Page(1.0))
        ));
        let extent = (5000.0, 6000.0);
        s.observe(0, metrics(10.0, 20.0, false));
        s.queue_find((100, 102), None);
        let old = s.begin(8, (4000.0, 5000.0));
        let KeyAction::Scroll(action) = gate.route(page) else {
            panic!()
        };
        let target = s.relative(action, extent, false);
        assert_eq!(target, (10.0, 320.0));
        let first = s.begin(8, target);
        s.observe(0, metrics(4000.0, 5000.0, false));
        let wheel = ScrollInput::wheel(PointerWheelEventInfo {
            delta: -1,
            ..Default::default()
        });
        for i in 1..=12 {
            let target = s.relative(wheel, extent, false);
            assert_eq!(target, (10.0, 320.0 + i as f64 * 0.5));
            s.begin(8, target);
        }
        assert_eq!(s.user_scroll_epoch, 13);
        assert!(s.pending_find_scroll.is_none());
        assert!(!s.finish(old, 8, Some(metrics(4000.0, 5000.0, false))));
        assert!(!s.finish(first, 8, None));
        assert_eq!(s.pending_user_scroll_target, Some((10.0, 326.0)));
        assert_eq!(
            s.in_flight_programmatic_target.get(),
            s.pending_user_scroll_target
        );
        let last = s.id(8);
        s.finish(last, 8, Some(metrics(10.0, 326.0, false)));
        assert!(s.in_flight_programmatic_target.get().is_none());
        assert!(s.pending_user_scroll_target.is_none());
        assert_eq!(s.view.y, 326.0);
    }
    #[test]
    fn visible_next_overrides_queued_scroll_and_failures_retry_once() {
        let mut s = ScrollState::default();
        s.queue_find((42, 43), None);
        assert!(!s.ready());
        s.observe(0, metrics(0.0, 0.0, false));
        let old = s.begin(3, (4000.0, 0.0));
        s.queue_find((0, 1), None);
        let current = s.begin(3, (0.0, 0.0));
        assert!(!s.finish(old, 3, None));
        assert!(!s.finish(current, 4, None));
        assert_eq!(s.in_flight_programmatic_target.get(), Some((0.0, 0.0)));
        assert!(s.finish(current, 3, None));
        assert!(s.pending_find_scroll.unwrap().retried);
        let retry = s.begin(3, (0.0, 0.0));
        assert!(!s.finish(retry, 3, None));
        assert!(s.pending_find_scroll.is_none());
        s.reset();
        assert!(!s.finish(retry, 3, Some(metrics(20.0, 45.0, false))));
        assert!(!s.ready());
    }
    #[test]
    fn long_line_reveal_uses_both_axes_and_bounded_local_coordinates() {
        let doc = doc(format!(
            "{}{}{}hit",
            "\n".repeat(40_000),
            "a".repeat(300),
            "\u{301}".repeat(20_000)
        ));
        let hit = doc.find("hit", || false).unwrap().indexed_matches[0];
        let mut view = Viewport {
            width: 660.0,
            height: 360.0,
            ..Default::default()
        };
        (view.x, view.y) = doc.find_target(view, hit).unwrap();
        assert!(view.x > 1000.0 && view.y > 750_000.0);
        let origin = local_origin(view);
        let slice = doc.line_slice(40_000, view, Some(hit)).unwrap();
        assert!(slice.range.contains(&hit.0));
        assert!(slice.range.len() <= 16 * 1024);
        assert!((0.0..4096.0).contains(&(view.x - origin.0 + slice.local_x)));
        assert!((0.0..4096.0).contains(&(view.y - origin.1 + slice.local_y)));
    }
    #[test]
    fn stale_failed_and_truncated_find_results_settle_without_overflow() {
        let mut w = window(&"a".repeat(50_001));
        let stale = w.search.generation.id();
        let cancel = w.search.generation.cancellation();
        w.search.cancel();
        assert!(cancel());
        let id = w.search.generation.id();
        w.search.busy = true;
        assert!(!w.search.complete(stale, None));
        assert!(w.search.busy);
        assert!(w.search.complete(id, None));
        assert!(!w.search.busy && w.search.failed);
        w.search.query = Rc::from("a");
        let result = w.document().unwrap().find("a", || false).unwrap();
        w.search.complete(id, Some(Arc::new(result)));
        assert_eq!(w.search.results.step(0, false), Some(49_999));
        assert_eq!(w.search.results.step(49_999, true), Some(0));
        assert!(
            w.find_status(Strings::new(true))
                .contains("50001 · 显示已截断")
        );
    }

    #[test]
    fn text_line_runs_fast_paths_plain_lines_and_scans_matches_linearly() {
        let plain = text_line_runs("hello world", 10, None, &[(0, 5), (30, 35)], 0, true);
        assert_eq!(
            plain,
            vec![(
                "hello world".to_owned(),
                RunStyle {
                    kind: RunKind::Normal,
                    bold: false,
                }
            )]
        );

        let tabbed = text_line_runs("a\tb", 0, None, &[], 0, false);
        assert_eq!(
            tabbed,
            vec![(
                format!("a{TAB_SPACES}b"),
                RunStyle {
                    kind: RunKind::Normal,
                    bold: false,
                }
            )]
        );

        let separators = text_line_runs("a\u{2028}b\u{2029}c\rd", 0, None, &[], 0, false);
        assert_eq!(
            separators,
            vec![(
                "a b c d".to_owned(),
                RunStyle {
                    kind: RunKind::Normal,
                    bold: false,
                }
            )]
        );

        // Matches spanning before line_start, inside line, current, and selected overlap.
        let line = "alpha beta gamma";
        let line_start = 100;
        let matches = [(90, 102), (106, 110), (111, 116)];
        let runs = text_line_runs(line, line_start, Some((108, 113)), &matches, 1, true);
        assert_eq!(
            runs,
            vec![
                (
                    "al".to_owned(),
                    RunStyle {
                        kind: RunKind::Find,
                        bold: false,
                    }
                ),
                (
                    "pha ".to_owned(),
                    RunStyle {
                        kind: RunKind::Normal,
                        bold: false,
                    }
                ),
                (
                    "be".to_owned(),
                    RunStyle {
                        kind: RunKind::Current,
                        bold: true,
                    }
                ),
                (
                    "ta".to_owned(),
                    RunStyle {
                        kind: RunKind::Selected,
                        bold: true,
                    }
                ),
                (
                    " ga".to_owned(),
                    RunStyle {
                        kind: RunKind::Selected,
                        bold: false,
                    }
                ),
                (
                    "mma".to_owned(),
                    RunStyle {
                        kind: RunKind::Find,
                        bold: false,
                    }
                ),
            ]
        );
    }

    #[test]
    fn find_bar_open_keeps_copy_and_enter_outside_editor_and_gates_navigation() {
        let mut w = window("hello world");
        w.find_open = true;
        w.find_focused.set(false);
        let gate = gate(&w);
        assert!(matches!(
            gate.route(key(VirtualKey::C, true)),
            KeyAction::Message(Msg::CopyKey)
        ));
        assert!(matches!(
            gate.route(key(VirtualKey::ENTER, false)),
            KeyAction::Message(Msg::PasteKey)
        ));
        assert!(matches!(
            gate.route(key(VirtualKey::UP, false)),
            KeyAction::Pass
        ));
        assert!(matches!(
            gate.route(key(VirtualKey::DOWN, false)),
            KeyAction::Pass
        ));
        w.find_focused.set(true);
        assert!(matches!(
            gate.route(key(VirtualKey::C, true)),
            KeyAction::Pass
        ));
        assert!(matches!(
            gate.route(key(VirtualKey::ENTER, false)),
            KeyAction::Pass
        ));
    }

    #[test]
    fn image_selection_freezes_fit_zoom_and_local_origin_tiles_to_2048() {
        let mut w = image_window();
        w.fit_image = true;
        let id = w.drag.press(3);
        w.handle_drag(DragPhase::Press, id, pointer(3, 18.0, 18.0), w.scroll.view);
        w.handle_drag(
            DragPhase::Release,
            id,
            pointer(3, 118.0, 58.0),
            w.scroll.view,
        );
        assert!(w.image_selection.is_some());
        assert!(!w.fit_image);

        let a = local_origin(Viewport {
            x: 2500.0,
            y: 3000.0,
            width: 600.0,
            height: 400.0,
        });
        let b = local_origin(Viewport {
            x: 3500.0,
            y: 4000.0,
            width: 600.0,
            height: 400.0,
        });
        assert_eq!(a, (2048.0, 2048.0));
        assert_eq!(a, b);
    }

    #[test]
    fn export_slice_grid_uses_grid_index_without_reparsing() {
        let w = window("a\tb\tc\n1\t2\t3\n4\t5\t");
        let slice = ExportSlice::Grid {
            grid: w.grid.clone().unwrap(),
            rows: 1..3,
            cols: 2..3,
        };
        assert_eq!(slice.materialize().as_deref(), Some("3\n\"\""));
    }
}
