//! Quick look window for text, images and table text.

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;

use clipmini::table::Table;
use clipmini::transform::Transform;
use windows_reactor::*;

use crate::config::{PANEL_CORNER_RADIUS, QUICKLOOK_HEIGHT, QUICKLOOK_WIDTH};
use crate::ui::font::{self, WithUiFont};
use crate::ui::strings::Strings;

const TEXT_LINE_HEIGHT: f64 = 20.0;
const TEXT_PADDING: f64 = 12.0;
const TEXT_FONT_SIZE: f64 = 13.0;
/// Consolas advance width at [`TEXT_FONT_SIZE`], in DIPs.
const TEXT_CELL_WIDTH: f64 = 7.8;
const IMAGE_MARGIN: f64 = 8.0;
const GRID_CELL_WIDTH: f64 = 132.0;
const GRID_CELL_HEIGHT: f64 = 26.0;
const GRID_GUTTER: f64 = 66.0;
const GRID_LABEL_MAX_BYTES: usize = 1024;
const FIND_HIGHLIGHT: Color = Color::argb(0x55, 0, 120, 215);
const IMAGE_SELECTION_FILL: Color = Color::argb(0x33, 0, 120, 215);
const ZOOM_MIN: f64 = 0.1;
const ZOOM_MAX: f64 = 8.0;
const ZOOM_STEP: f64 = 1.25;
const VK_F3: VirtualKey = VirtualKey(0x72);

#[derive(Clone, PartialEq)]
pub enum Preview {
    Text(String),
    Image(Vec<u8>),
    Table(String),
}

#[derive(Clone)]
pub struct QuickLookInput {
    pub id: i64,
    pub loaded: bool,
    /// Shared so rebuilding the root view does not copy a large preview.
    pub preview: Rc<Preview>,
    pub title: String,
    pub strings: Strings,
    pub position: ScreenPoint,
    pub size: (f64, f64),
    pub hwnd: Rc<Cell<isize>>,
    pub on_close: Callback<()>,
    /// `Some` copies the given text; `None` lets the parent copy the entry
    /// in its original formats by [`QuickLookInput::id`].
    pub on_copy: Callback<(i64, Option<String>)>,
    pub on_paste: Callback<i64>,
    /// `None` selects the whole image, `Some([x, y, w, h])` a rectangle in
    /// original image pixels.
    pub on_ocr: Callback<(i64, Option<[u32; 4]>)>,
    /// Pastes arbitrary text into the target application.
    pub on_paste_text: Callback<(i64, String)>,
    /// Crops the original image to `[x, y, w, h]` pixels and copies the PNG.
    pub on_copy_image_selection: Callback<(i64, [u32; 4])>,
    pub on_navigate: Callback<i32>,
    pub visual_epoch: u64,
}

pub type WindowInput = QuickLookInput;

impl PartialEq for QuickLookInput {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.loaded == other.loaded
            && Rc::ptr_eq(&self.preview, &other.preview)
            && self.title == other.title
            && self.strings == other.strings
            && self.position == other.position
            && self.size == other.size
            && Rc::ptr_eq(&self.hwnd, &other.hwnd)
            && self.on_close == other.on_close
            && self.on_copy == other.on_copy
            && self.on_paste == other.on_paste
            && self.on_ocr == other.on_ocr
            && self.on_paste_text == other.on_paste_text
            && self.on_copy_image_selection == other.on_copy_image_selection
            && self.on_navigate == other.on_navigate
            && self.visual_epoch == other.visual_epoch
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BodyMode {
    Text,
    Image,
    Grid,
    TableRaw,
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
enum GridHit {
    Cell(usize, usize),
    Column(usize),
    Row(usize),
    All,
    Outside,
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

pub struct QuickLookWindow {
    entry_id: i64,
    preview: Rc<Preview>,
    image: Option<EncodedImage>,
    image_size: Option<(u32, u32)>,
    table: Option<Table>,
    zoom: f64,
    fit_image: bool,
    find_open: bool,
    find_query: String,
    find_matches: Vec<(usize, usize)>,
    find_count: usize,
    find_index: usize,
    find_line: usize,
    find_revision: u64,
    find_serial: u64,
    grid_find_count: usize,
    grid_find_index: usize,
    grid_find_cell: Option<(usize, usize)>,
    grid_scroll: Option<ScrollViewMetrics>,
    selection: Option<(usize, usize)>,
    text_anchor: Option<usize>,
    text_dragging: bool,
    grid_selection: Option<GridRegion>,
    grid_anchor: Option<GridAnchor>,
    grid_dragging: bool,
    image_selection: Option<[u32; 4]>,
    image_drag_anchor: Option<(f64, f64)>,
    image_drag_rect: Option<(f64, f64, f64, f64)>,
    image_dragging: bool,
    grid_output: Option<String>,
    table_error: Option<String>,
    selection_status: Option<String>,
    scroll_serial: u64,
    find_ref: ElementRef<TextBox>,
    scroll_ref: ElementRef<ScrollView>,
    root_ref: ElementRef<Border>,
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
    ToggleTranspose,
    Copy,
    CopyKey,
    CopySelection,
    Paste,
    PasteSelection,
    CopyResult,
    PasteResult,
    ClearSelection,
    Ocr,
    OcrSelection,
    CopyImageSelection,
    TextPressed(PointerEventInfo),
    TextMoved(PointerEventInfo),
    TextReleased(PointerEventInfo),
    GridPressed(PointerEventInfo),
    GridMoved(PointerEventInfo),
    GridReleased(PointerEventInfo),
    ImagePressed(PointerEventInfo),
    ImageMoved(PointerEventInfo),
    ImageReleased(PointerEventInfo),
    PointerCancelled,
    Viewport(u64, ScrollViewMetrics),
    Close,
}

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
        let mut window = Self {
            entry_id: input.id,
            preview: input.preview.clone(),
            image: None,
            image_size: None,
            table: None,
            zoom: 1.0,
            fit_image: false,
            find_open: false,
            find_query: String::new(),
            find_matches: Vec::new(),
            find_count: 0,
            find_index: 0,
            find_line: 0,
            find_revision: 0,
            find_serial: 0,
            grid_find_count: 0,
            grid_find_index: 0,
            grid_find_cell: None,
            grid_scroll: None,
            selection: None,
            text_anchor: None,
            text_dragging: false,
            grid_selection: None,
            grid_anchor: None,
            grid_dragging: false,
            image_selection: None,
            image_drag_anchor: None,
            image_drag_rect: None,
            image_dragging: false,
            grid_output: None,
            table_error: None,
            selection_status: None,
            scroll_serial: 0,
            find_ref: ElementRef::new(),
            scroll_ref: ElementRef::new(),
            root_ref: ElementRef::new(),
        };
        window.load(input);
        window
    }

    fn input_changed(&mut self, input: &Self::Input, _: &ComponentContext<Self>) {
        // Root callbacks can change on each tick while the image is still the same.
        if input.id == self.entry_id && Rc::ptr_eq(&input.preview, &self.preview) {
            return;
        }
        if input.id != self.entry_id
            || std::mem::discriminant(&*input.preview) != std::mem::discriminant(&*self.preview)
        {
            self.load(input);
            return;
        }
        self.preview = input.preview.clone();
        // The first render carries the summary; the worker delivers the full
        // payload later under the same id and kind.
        match &*input.preview {
            Preview::Text(_) => {
                self.clear_text_selection();
                self.selection_status = None;
                let query = self.find_query.clone();
                if self.find_open && !query.is_empty() {
                    self.apply_query(input, &query);
                }
            }
            Preview::Table(text) => {
                self.table = Table::parse(text);
                self.clear_grid_selection();
                self.clear_text_selection();
                self.grid_scroll = None;
                self.scroll_serial = self.scroll_serial.wrapping_add(1);
                if self.grid_output.is_some() {
                    self.grid_output = self.table.as_ref().and_then(|table| {
                        table.export(text, 0..table.rows(), 0..table.cols(), true)
                    });
                    if self.grid_output.is_none() && self.table.is_none() {
                        self.grid_output = Transform::Transpose.apply(text).ok();
                    }
                    self.reset_find();
                } else {
                    let query = self.find_query.clone();
                    if self.find_open && !query.is_empty() {
                        self.apply_query(input, &query);
                    }
                }
            }
            Preview::Image(data) => {
                self.image = Some(EncodedImage::new(data.clone()));
                self.image_size = crate::platform::image::dimensions(data);
                self.clear_image_state();
            }
        }
    }

    fn update(&mut self, message: QuickLookMessage, context: &ComponentContext<Self>) {
        let input = context.input();
        let mode = self.body_mode(input);
        match message {
            QuickLookMessage::Ready => {
                let hwnd = input.hwnd.get();
                if hwnd != 0 {
                    crate::platform::process::activate_window(hwnd);
                }
                let _ = self.root_ref.request_focus();
                // Bump the effect serial so focus is retried after the first
                // native visual tree has finished binding the root border.
                self.find_serial = self.find_serial.wrapping_add(1);
            }
            QuickLookMessage::ToggleFind => {
                if matches!(&*input.preview, Preview::Text(_) | Preview::Table(_)) {
                    self.find_open = true;
                    self.find_serial = self.find_serial.wrapping_add(1);
                }
            }
            QuickLookMessage::CloseFind => {
                self.clear_find();
                self.find_serial = self.find_serial.wrapping_add(1);
                let _ = self.root_ref.request_focus();
            }
            QuickLookMessage::Query(query) => {
                self.apply_query(input, &query);
            }
            QuickLookMessage::Next => self.step_find(input, true),
            QuickLookMessage::Previous => self.step_find(input, false),
            QuickLookMessage::Escape => {
                if self.find_open {
                    self.clear_find();
                    self.find_serial = self.find_serial.wrapping_add(1);
                    let _ = self.root_ref.request_focus();
                } else if self.selection.is_some()
                    || self.grid_selection.is_some()
                    || self.image_selection.is_some()
                {
                    self.clear_text_selection();
                    self.clear_grid_selection();
                    self.clear_image_state();
                } else {
                    input.on_close.call(());
                }
            }
            QuickLookMessage::ZoomIn => {
                self.image_drag_anchor = None;
                self.image_drag_rect = None;
                self.image_dragging = false;
                self.fit_image = false;
                self.zoom = (self.zoom * ZOOM_STEP).min(ZOOM_MAX);
            }
            QuickLookMessage::ZoomOut => {
                self.image_drag_anchor = None;
                self.image_drag_rect = None;
                self.image_dragging = false;
                self.fit_image = false;
                self.zoom = (self.zoom / ZOOM_STEP).max(ZOOM_MIN);
            }
            QuickLookMessage::ResetZoom => {
                self.image_drag_anchor = None;
                self.image_drag_rect = None;
                self.image_dragging = false;
                self.fit_image = false;
                self.zoom = 1.0;
            }
            QuickLookMessage::ToggleTranspose => {
                if matches!(&*input.preview, Preview::Table(_)) {
                    self.toggle_transpose(input.strings, input);
                }
            }
            QuickLookMessage::Copy => input.on_copy.call((input.id, None)),
            QuickLookMessage::CopyKey if !input.loaded && self.selection.is_some() => {
                self.selection_status = Some(
                    input
                        .strings
                        .t("请等待完整内容加载", "Wait for the full preview to load.")
                        .to_owned(),
                );
            }
            QuickLookMessage::CopyKey if !input.loaded => input.on_copy.call((input.id, None)),
            QuickLookMessage::CopyKey => self.copy_key(input),
            QuickLookMessage::CopySelection | QuickLookMessage::PasteSelection if !input.loaded => {
            }
            QuickLookMessage::CopySelection => self.copy_selection(input, mode),
            QuickLookMessage::Paste => input.on_paste.call(input.id),
            QuickLookMessage::PasteSelection => self.paste_selection(input, mode),
            QuickLookMessage::CopyResult => {
                if let Some(output) = self.grid_output.clone() {
                    input.on_copy.call((input.id, Some(output)));
                    self.selection_status = None;
                }
            }
            QuickLookMessage::PasteResult => {
                if let Some(output) = self.grid_output.clone() {
                    input.on_paste_text.call((input.id, output));
                    self.selection_status = None;
                }
            }
            QuickLookMessage::ClearSelection => {
                self.clear_text_selection();
                self.clear_grid_selection();
                self.clear_image_state();
                self.selection_status = None;
            }
            QuickLookMessage::Ocr => {
                if mode == BodyMode::Image {
                    input.on_ocr.call((input.id, None));
                }
            }
            QuickLookMessage::OcrSelection => {
                if let Some(rect) = self.image_selection {
                    input.on_ocr.call((input.id, Some(rect)));
                }
            }
            QuickLookMessage::CopyImageSelection => {
                if let Some(rect) = self.image_selection {
                    input.on_copy_image_selection.call((input.id, rect));
                }
            }
            QuickLookMessage::TextPressed(event) => {
                if event.is_left_button_pressed
                    && let Some(offset) = self.pointer_text_offset(input, event.x, event.y)
                {
                    self.selection = None;
                    self.text_anchor = Some(offset);
                    self.text_dragging = true;
                    self.selection_status = None;
                }
            }
            QuickLookMessage::TextMoved(event) => {
                if self.text_dragging
                    && event.is_left_button_pressed
                    && let Some(anchor) = self.text_anchor
                    && let Some(offset) = self.pointer_text_offset(input, event.x, event.y)
                {
                    self.selection =
                        (anchor != offset).then_some((anchor.min(offset), anchor.max(offset)));
                }
            }
            QuickLookMessage::TextReleased(event) => {
                if self.text_dragging {
                    if let Some(anchor) = self.text_anchor
                        && let Some(offset) = self.pointer_text_offset(input, event.x, event.y)
                    {
                        self.selection =
                            (anchor != offset).then_some((anchor.min(offset), anchor.max(offset)));
                    }
                    self.text_anchor = None;
                    self.text_dragging = false;
                }
            }
            QuickLookMessage::GridPressed(event) => {
                if event.is_left_button_pressed {
                    self.grid_pointer_down(event);
                }
            }
            QuickLookMessage::GridMoved(event) => {
                if self.grid_dragging && event.is_left_button_pressed {
                    self.grid_pointer_move(event.x, event.y);
                }
            }
            QuickLookMessage::GridReleased(event) => {
                if self.grid_dragging {
                    self.grid_pointer_move(event.x, event.y);
                    self.grid_dragging = false;
                    self.grid_anchor = None;
                }
            }
            QuickLookMessage::ImagePressed(event) => {
                if event.is_left_button_pressed {
                    self.image_pointer_down(event.x, event.y);
                }
            }
            QuickLookMessage::ImageMoved(event) => {
                if self.image_dragging && event.is_left_button_pressed {
                    self.image_pointer_move(event.x, event.y);
                }
            }
            QuickLookMessage::ImageReleased(event) => {
                if self.image_dragging {
                    self.image_pointer_up(event.x, event.y);
                }
            }
            QuickLookMessage::PointerCancelled => {
                self.text_dragging = false;
                self.text_anchor = None;
                self.grid_dragging = false;
                self.grid_anchor = None;
                self.image_dragging = false;
                self.image_drag_anchor = None;
                self.image_drag_rect = None;
            }
            QuickLookMessage::Viewport(serial, metrics) => match viewport_update(
                self.scroll_serial,
                serial,
                mode,
                self.fit_image,
                self.image_size,
                metrics,
            ) {
                ViewportUpdate::None => {}
                ViewportUpdate::Grid(metrics) => self.grid_scroll = Some(metrics),
                ViewportUpdate::ImageZoom(zoom) => self.zoom = zoom,
            },
            QuickLookMessage::Close => input.on_close.call(()),
        }
    }

    fn view(&self, input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        let strings = input.strings;
        let mode = self.body_mode(input);
        context.window_title(input.title.clone());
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
            .text(input.title.clone())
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

        let is_text = matches!(&*input.preview, Preview::Text(_));
        let is_image = matches!(&*input.preview, Preview::Image(_));
        let is_table = matches!(&*input.preview, Preview::Table(_));
        let is_grid = mode == BodyMode::Grid;
        let is_table_output = mode == BodyMode::TableOutput;
        let is_table_raw = mode == BodyMode::TableRaw;

        let find_status = self.find_status_text(mode, strings);
        let find_bar: View = if (is_text || is_table) && self.find_open {
            let editor = TextBox::new()
                .placeholder_text(strings.t("查找", "Find"))
                .text(self.find_query.clone())
                .width(220.0)
                .element_ref(&self.find_ref)
                .on_text_changed(context.callback(|text: Rc<str>| QuickLookMessage::Query(text)));
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(8.0)
                .children((
                    editor,
                    TextBlock::new()
                        .text(find_status)
                        .font_size(12.0)
                        .width(190.0)
                        .foreground(ThemeBrush::PrimaryText)
                        .opacity(0.7)
                        .ui_font(),
                    Button::new()
                        .content(font::label(strings.t("上一个", "Previous")))
                        .is_enabled(self.find_result_count(mode) > 0)
                        .on_click(context.message(QuickLookMessage::Previous)),
                    Button::new()
                        .content(font::label(strings.t("下一个", "Next")))
                        .is_enabled(self.find_result_count(mode) > 0)
                        .on_click(context.message(QuickLookMessage::Next)),
                    Button::new()
                        .content(font::label("\u{2715}"))
                        .on_click(context.message(QuickLookMessage::CloseFind)),
                ))
                .into()
        } else {
            StackPanel::new().into()
        };

        let body: View = match &*input.preview {
            Preview::Text(text) => self.text_surface_view(text, context),
            Preview::Image(_) => self.image_view(context),
            Preview::Table(text) => {
                if is_table_output {
                    let output = self.grid_output.as_deref().unwrap_or_default();
                    self.text_surface_view(output, context)
                } else if is_grid {
                    self.grid_view(text, context)
                } else {
                    self.text_surface_view(text, context)
                }
            }
        };

        let error_bar = InfoBar::new()
            .title(strings.t("无法转置", "Can't transpose"))
            .message(self.table_error.as_deref().unwrap_or_default())
            .severity(InfoBarSeverity::Warning)
            .is_open(self.table_error.is_some())
            .is_closable(false);

        let mut actions: Vec<View> = Vec::new();
        if is_image {
            actions.push(
                Button::new()
                    .content("\u{2212}")
                    .on_click(context.message(QuickLookMessage::ZoomOut))
                    .into(),
            );
            actions.push(
                TextBlock::new()
                    .text(format!("{}%", (self.zoom * 100.0).round() as i32))
                    .font_size(12.0)
                    .vertical_alignment(VerticalAlignment::Center)
                    .ui_font()
                    .into(),
            );
            actions.push(
                Button::new()
                    .content(font::label("+"))
                    .on_click(context.message(QuickLookMessage::ZoomIn))
                    .into(),
            );
            actions.push(
                Button::new()
                    .content(font::label(strings.t("原始大小", "Actual size")))
                    .on_click(context.message(QuickLookMessage::ResetZoom))
                    .into(),
            );
        }
        actions.push(
            Button::new()
                .content(font::label(strings.t("复制", "Copy")))
                .style(ButtonStyle::Accent)
                .on_click(context.message(QuickLookMessage::Copy))
                .into(),
        );
        actions.push(
            Button::new()
                .content(font::label(strings.t("粘贴", "Paste")))
                .on_click(context.message(QuickLookMessage::Paste))
                .into(),
        );
        if is_image {
            actions.push(
                Button::new()
                    .content(font::label(strings.t("识别文字…", "Recognize Text…")))
                    .on_click(context.message(QuickLookMessage::Ocr))
                    .into(),
            );
        }
        actions.push(
            Button::new()
                .content(font::label(strings.t("关闭", "Close")))
                .on_click(context.message(QuickLookMessage::Close))
                .into(),
        );
        let main_row = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(8.0)
            .children(actions);

        let mut selection_actions: Vec<View> = Vec::new();
        if is_image {
            if self.image_selection.is_some() {
                selection_actions.push(
                    Button::new()
                        .content(font::label(strings.t("复制选区", "Copy Selection")))
                        .on_click(context.message(QuickLookMessage::CopyImageSelection))
                        .into(),
                );
                selection_actions.push(
                    Button::new()
                        .content(font::label(
                            strings.t("识别选区文字", "Recognize Selection"),
                        ))
                        .on_click(context.message(QuickLookMessage::OcrSelection))
                        .into(),
                );
                selection_actions.push(
                    Button::new()
                        .content(font::label(strings.t("取消选择", "Cancel Selection")))
                        .on_click(context.message(QuickLookMessage::ClearSelection))
                        .into(),
                );
            }
        } else if is_table_output {
            selection_actions.push(
                Button::new()
                    .content(font::label(strings.t("复制结果", "Copy Result")))
                    .on_click(context.message(QuickLookMessage::CopyResult))
                    .into(),
            );
            selection_actions.push(
                Button::new()
                    .content(font::label(strings.t("粘贴结果", "Paste Result")))
                    .on_click(context.message(QuickLookMessage::PasteResult))
                    .into(),
            );
            selection_actions.push(
                Button::new()
                    .content(font::label(strings.t("返回表格", "Back to Table")))
                    .on_click(context.message(QuickLookMessage::ToggleTranspose))
                    .into(),
            );
        } else if is_grid {
            selection_actions.push(
                Button::new()
                    .content(font::label(strings.t("复制选区", "Copy Selection")))
                    .is_enabled(input.loaded)
                    .on_click(context.message(QuickLookMessage::CopySelection))
                    .into(),
            );
            selection_actions.push(
                Button::new()
                    .content(font::label(strings.t("粘贴选区", "Paste Selection")))
                    .is_enabled(input.loaded)
                    .on_click(context.message(QuickLookMessage::PasteSelection))
                    .into(),
            );
            selection_actions.push(
                Button::new()
                    .content(font::label(strings.t("取消选择", "Cancel Selection")))
                    .on_click(context.message(QuickLookMessage::ClearSelection))
                    .into(),
            );
            selection_actions.push(
                Button::new()
                    .content(font::label(strings.t("转置预览", "Preview Transpose")))
                    .on_click(context.message(QuickLookMessage::ToggleTranspose))
                    .into(),
            );
        } else if is_text || is_table_raw {
            selection_actions.push(
                Button::new()
                    .content(font::label(strings.t("复制选区", "Copy Selection")))
                    .is_enabled(input.loaded)
                    .on_click(context.message(QuickLookMessage::CopySelection))
                    .into(),
            );
            selection_actions.push(
                Button::new()
                    .content(font::label(strings.t("粘贴选区", "Paste Selection")))
                    .is_enabled(input.loaded)
                    .on_click(context.message(QuickLookMessage::PasteSelection))
                    .into(),
            );
            selection_actions.push(
                Button::new()
                    .content(font::label(strings.t("取消选择", "Cancel Selection")))
                    .on_click(context.message(QuickLookMessage::ClearSelection))
                    .into(),
            );
            if is_table_raw {
                selection_actions.push(
                    Button::new()
                        .content(font::label(strings.t("转置预览", "Preview Transpose")))
                        .on_click(context.message(QuickLookMessage::ToggleTranspose))
                        .into(),
                );
            }
        }
        if let Some(status) = &self.selection_status {
            selection_actions.push(
                TextBlock::new()
                    .text(status.clone())
                    .font_size(12.0)
                    .foreground(ThemeBrush::PrimaryText)
                    .opacity(0.75)
                    .vertical_alignment(VerticalAlignment::Center)
                    .ui_font()
                    .into(),
            );
        }
        let mut footer_children: Vec<View> = Vec::new();
        if !selection_actions.is_empty() {
            footer_children.push(
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(8.0)
                    .children(selection_actions)
                    .into(),
            );
        }
        footer_children.push(main_row.into());
        let footer = StackPanel::new().spacing(8.0).children(footer_children);

        let find_ref = self.find_ref.clone();
        let root_focus_ref = self.root_ref.clone();
        let should_focus_find = self.find_open;
        context.use_effect(
            "quicklook-find-focus",
            (self.find_serial, self.find_open, input.id),
            move || {
                if should_focus_find {
                    let _ = find_ref.request_focus();
                } else {
                    let _ = root_focus_ref.request_focus();
                }
                None
            },
        );

        let scroll_ref = self.scroll_ref.clone();
        let scroll_target = self.find_scroll_target(mode);
        let scroll_serial = self.scroll_serial;
        let find_revision = self.find_revision;
        let scroll_mode = mode as u8;
        let should_scroll = self.find_open && scroll_target.is_some();
        context.use_effect(
            "quicklook-find-scroll",
            (find_revision, scroll_mode, scroll_serial, self.find_open),
            move || {
                if should_scroll && let Some((x, y)) = scroll_target {
                    let _ = scroll_ref.request_scroll_to(x, y, false, |_| {});
                }
                None
            },
        );

        let reset_scroll_ref = self.scroll_ref.clone();
        let reset_scroll_serial = self.scroll_serial;
        context.use_effect("quicklook-scroll-reset", reset_scroll_serial, move || {
            let _ = reset_scroll_ref.request_scroll_to(0.0, 0.0, false, |_| {});
            None
        });

        let viewport_ref = self.scroll_ref.clone();
        let observe = is_grid || (is_image && self.fit_image);
        let viewport_serial = self.scroll_serial;
        let viewport_callback = context.callback(move |metrics| {
            QuickLookMessage::Viewport(viewport_serial, metrics)
        });
        context.use_effect_guard(
            "quicklook-viewport",
            (observe, self.scroll_serial),
            move || {
                observe.then(|| {
                    viewport_ref.observe_view(move |metrics| {
                        viewport_callback.call(metrics);
                    })
                })
            },
        );

        let content = Grid::new()
            .rows([
                GridLength::Auto,
                GridLength::Auto,
                GridLength::STAR,
                GridLength::Auto,
                GridLength::Auto,
            ])
            .children((
                Border::new().content(header).grid_row(0),
                Border::new().content(find_bar).grid_row(1),
                Border::new().content(body).grid_row(2),
                Border::new().content(error_bar).grid_row(3),
                Border::new().content(footer).grid_row(4),
            ));

        let toggle_find = context.message(QuickLookMessage::ToggleFind);
        let escape = context.message(QuickLookMessage::Escape);
        let next = context.message(QuickLookMessage::Next);
        let previous = context.message(QuickLookMessage::Previous);
        let paste = context.message(QuickLookMessage::Paste);
        let copy_key = context.message(QuickLookMessage::CopyKey);
        let zoom_in = context.message(QuickLookMessage::ZoomIn);
        let zoom_out = context.message(QuickLookMessage::ZoomOut);
        let reset_zoom = context.message(QuickLookMessage::ResetZoom);
        let navigate = input.on_navigate.clone();
        let find_open = self.find_open;
        let is_image = self.image.is_some();
        let root_ref = self.root_ref.clone();
        Border::new()
            .element_ref(&root_ref)
            .is_tab_stop(true)
            .allow_focus_on_interaction(true)
            .background(Color::transparent())
            .border_brush(ThemeBrush::CardStroke)
            .border_thickness(Thickness::uniform(1.0))
            .corner_radius(CornerRadius::uniform(PANEL_CORNER_RADIUS))
            .content(content.margin(16.0))
            .on_preview_key_down(RoutedCallback::new(move |event: KeyEventInfo| {
                let ctrl = event.modifiers.contains(InputModifiers::CONTROL);
                let shift = event.modifiers.contains(InputModifiers::SHIFT);
                if event.key == VirtualKey::F && ctrl {
                    toggle_find.call(());
                    true
                } else if event.key == VK_F3 {
                    if shift {
                        previous.call(());
                    } else {
                        next.call(());
                    }
                    true
                } else if ctrl && event.key.0 == 0x47 && !shift {
                    // Ctrl+G: next find match.
                    next.call(());
                    true
                } else if ctrl && shift && event.key.0 == 0x47 {
                    previous.call(());
                    true
                } else if is_image && ctrl && (event.key.0 == 0xBB || event.key.0 == 0x6B) {
                    zoom_in.call(());
                    true
                } else if is_image && ctrl && (event.key.0 == 0xBD || event.key.0 == 0x6D) {
                    zoom_out.call(());
                    true
                } else if is_image && ctrl && event.key.0 == 0x30 {
                    reset_zoom.call(());
                    true
                } else if ctrl && !shift && !find_open && event.key == VirtualKey::C {
                    copy_key.call(());
                    true
                } else if event.key == VirtualKey::ESCAPE
                    || (event.key == VirtualKey::SPACE && !find_open)
                {
                    escape.call(());
                    true
                } else if !find_open && event.key == VirtualKey::UP {
                    navigate.call(-1);
                    true
                } else if !find_open && event.key == VirtualKey::DOWN {
                    navigate.call(1);
                    true
                } else if !find_open && event.key == VirtualKey::ENTER {
                    paste.call(());
                    true
                } else {
                    false
                }
            }))
            .into()
    }
}

impl QuickLookWindow {
    fn load(&mut self, input: &QuickLookInput) {
        self.entry_id = input.id;
        self.preview = input.preview.clone();
        self.reset_find();
        self.find_open = false;
        self.find_serial = 0;
        self.zoom = 1.0;
        self.fit_image = matches!(&*input.preview, Preview::Image(_));
        self.clear_text_selection();
        self.clear_grid_selection();
        self.clear_image_state();
        self.grid_scroll = None;
        self.grid_output = None;
        self.table_error = None;
        self.selection_status = None;
        self.image = None;
        self.image_size = None;
        self.table = None;
        self.scroll_serial = self.scroll_serial.wrapping_add(1);
        match &*input.preview {
            Preview::Text(_) => {}
            Preview::Image(data) => {
                self.image = Some(EncodedImage::new(data.clone()));
                self.image_size = crate::platform::image::dimensions(data);
            }
            Preview::Table(text) => {
                self.table = Table::parse(text);
            }
        }
    }

    fn body_mode(&self, input: &QuickLookInput) -> BodyMode {
        match &*input.preview {
            Preview::Text(_) => BodyMode::Text,
            Preview::Image(_) => BodyMode::Image,
            Preview::Table(_) => {
                if self.grid_output.is_some() {
                    BodyMode::TableOutput
                } else if self.table.is_some() {
                    BodyMode::Grid
                } else {
                    BodyMode::TableRaw
                }
            }
        }
    }

    fn reset_find(&mut self) {
        self.find_query.clear();
        self.find_matches.clear();
        self.find_count = 0;
        self.find_index = 0;
        self.find_line = 0;
        self.grid_find_count = 0;
        self.grid_find_index = 0;
        self.grid_find_cell = None;
        self.find_revision = self.find_revision.wrapping_add(1);
    }

    fn clear_find(&mut self) {
        self.find_open = false;
        self.reset_find();
    }

    fn clear_text_selection(&mut self) {
        self.selection = None;
        self.text_anchor = None;
        self.text_dragging = false;
    }

    fn clear_grid_selection(&mut self) {
        self.grid_selection = None;
        self.grid_anchor = None;
        self.grid_dragging = false;
    }

    fn clear_image_state(&mut self) {
        self.image_selection = None;
        self.image_drag_anchor = None;
        self.image_drag_rect = None;
        self.image_dragging = false;
    }

    fn assign_text_matches(&mut self, matches: Vec<(usize, usize)>, line: usize) {
        self.find_count = matches.len();
        self.find_index = 0;
        self.find_line = if matches.is_empty() { 0 } else { line };
        self.find_matches = matches;
    }

    fn apply_query(&mut self, input: &QuickLookInput, query: &str) {
        self.find_query.clear();
        self.find_query.push_str(query);
        self.find_matches.clear();
        self.find_count = 0;
        self.find_index = 0;
        self.find_line = 0;
        self.grid_find_count = 0;
        self.grid_find_index = 0;
        self.grid_find_cell = None;
        self.find_revision = self.find_revision.wrapping_add(1);
        if query.is_empty() {
            return;
        }
        match self.body_mode(input) {
            BodyMode::Grid => {
                let found = match (&self.table, &*input.preview) {
                    (Some(table), Preview::Table(text)) => grid_find_scan(table, text, query),
                    _ => (0, None),
                };
                self.grid_find_count = found.0;
                self.grid_find_cell = found.1;
                self.grid_find_index = 0;
            }
            BodyMode::Text => {
                if let Preview::Text(text) = &*input.preview {
                    let matches = collect_matches(text, query);
                    let line = matches
                        .first()
                        .map_or(0, |&(offset, _)| line_of(text, offset));
                    self.assign_text_matches(matches, line);
                }
            }
            BodyMode::TableRaw => {
                if let Preview::Table(text) = &*input.preview {
                    let matches = collect_matches(text, query);
                    let line = matches
                        .first()
                        .map_or(0, |&(offset, _)| line_of(text, offset));
                    self.assign_text_matches(matches, line);
                }
            }
            BodyMode::TableOutput => {
                let data = match self.grid_output.as_deref() {
                    Some(source) => {
                        let matches = collect_matches(source, query);
                        let line = matches
                            .first()
                            .map_or(0, |&(offset, _)| line_of(source, offset));
                        (matches, line)
                    }
                    None => (Vec::new(), 0),
                };
                self.assign_text_matches(data.0, data.1);
            }
            BodyMode::Image => {}
        }
    }

    fn step_find(&mut self, input: &QuickLookInput, forward: bool) {
        match self.body_mode(input) {
            BodyMode::Grid => {
                if self.grid_find_count == 0 || self.find_query.is_empty() {
                    return;
                }
                let Preview::Table(text) = &*input.preview else {
                    return;
                };
                let Some(table) = self.table.as_ref() else {
                    return;
                };
                let query = self.find_query.clone();
                if let Some(cell) =
                    grid_find_step(table, text, &query, self.grid_find_cell, forward)
                {
                    self.grid_find_cell = Some(cell);
                    let count = self.grid_find_count;
                    self.grid_find_index = if forward {
                        (self.grid_find_index + 1) % count
                    } else {
                        (self.grid_find_index + count - 1) % count
                    };
                    self.find_revision = self.find_revision.wrapping_add(1);
                }
            }
            mode @ (BodyMode::Text | BodyMode::TableRaw | BodyMode::TableOutput) => {
                if self.find_count == 0 || self.find_matches.is_empty() {
                    return;
                }
                let index = if forward {
                    (self.find_index + 1) % self.find_count
                } else {
                    (self.find_index + self.find_count - 1) % self.find_count
                };
                let offset = self.find_matches[index].0;
                let line = match mode {
                    BodyMode::Text => match &*input.preview {
                        Preview::Text(text) => line_of(text, offset),
                        _ => 0,
                    },
                    BodyMode::TableRaw => match &*input.preview {
                        Preview::Table(text) => line_of(text, offset),
                        _ => 0,
                    },
                    BodyMode::TableOutput => self
                        .grid_output
                        .as_deref()
                        .map_or(0, |source| line_of(source, offset)),
                    _ => 0,
                };
                self.find_index = index;
                self.find_line = line;
                self.find_revision = self.find_revision.wrapping_add(1);
            }
            BodyMode::Image => {}
        }
    }

    fn find_result_count(&self, mode: BodyMode) -> usize {
        match mode {
            BodyMode::Grid => self.grid_find_count,
            BodyMode::Image => 0,
            _ => self.find_count,
        }
    }

    fn find_status_text(&self, mode: BodyMode, strings: Strings) -> String {
        if self.find_query.is_empty() {
            return String::new();
        }
        match mode {
            BodyMode::Grid => {
                if self.grid_find_count == 0 {
                    return strings.t("无匹配", "No matches").to_owned();
                }
                let (row, col) = self.grid_find_cell.unwrap_or((0, 0));
                if strings.zh() {
                    format!(
                        "{}/{} · 行{} 列{}",
                        self.grid_find_index + 1,
                        self.grid_find_count,
                        row + 1,
                        col + 1
                    )
                } else {
                    format!(
                        "{}/{} · row {} col {}",
                        self.grid_find_index + 1,
                        self.grid_find_count,
                        row + 1,
                        col + 1
                    )
                }
            }
            BodyMode::Image => String::new(),
            _ => {
                if self.find_count == 0 {
                    return strings.t("无匹配", "No matches").to_owned();
                }
                if strings.zh() {
                    format!(
                        "{}/{} · 第 {} 行",
                        self.find_index + 1,
                        self.find_count,
                        self.find_line + 1
                    )
                } else {
                    format!(
                        "{}/{} · line {}",
                        self.find_index + 1,
                        self.find_count,
                        self.find_line + 1
                    )
                }
            }
        }
    }

    fn find_scroll_target(&self, mode: BodyMode) -> Option<(f64, f64)> {
        match mode {
            BodyMode::Grid => {
                if self.grid_find_count == 0 {
                    return None;
                }
                let (row, col) = self.grid_find_cell?;
                Some((
                    GRID_GUTTER + col as f64 * GRID_CELL_WIDTH,
                    GRID_CELL_HEIGHT + row as f64 * GRID_CELL_HEIGHT,
                ))
            }
            BodyMode::Text | BodyMode::TableRaw | BodyMode::TableOutput => {
                if self.find_count == 0 {
                    return None;
                }
                Some((0.0, self.find_line as f64 * TEXT_LINE_HEIGHT))
            }
            BodyMode::Image => None,
        }
    }

    fn pointer_text_offset(&self, input: &QuickLookInput, x: f64, y: f64) -> Option<usize> {
        match self.body_mode(input) {
            BodyMode::Text => match &*input.preview {
                Preview::Text(text) => Some(text_offset_at(text, x, y)),
                _ => None,
            },
            BodyMode::TableRaw => match &*input.preview {
                Preview::Table(text) => Some(text_offset_at(text, x, y)),
                _ => None,
            },
            BodyMode::TableOutput => self
                .grid_output
                .as_deref()
                .map(|source| text_offset_at(source, x, y)),
            _ => None,
        }
    }

    fn selected_text_from(&self, input: &QuickLookInput) -> Option<String> {
        let selection = self.selection?;
        match self.body_mode(input) {
            BodyMode::Text => match &*input.preview {
                Preview::Text(text) => selected_text(text, Some(selection)),
                _ => None,
            },
            BodyMode::TableRaw => match &*input.preview {
                Preview::Table(text) => selected_text(text, Some(selection)),
                _ => None,
            },
            BodyMode::TableOutput => self
                .grid_output
                .as_deref()
                .and_then(|source| selected_text(source, Some(selection))),
            _ => None,
        }
    }

    fn copy_selection(&mut self, input: &QuickLookInput, mode: BodyMode) {
        let strings = input.strings;
        match mode {
            BodyMode::Grid => {
                if let Some(text) = self.export_grid_selection(input, false) {
                    input.on_copy.call((input.id, Some(text)));
                    self.selection_status = None;
                } else {
                    self.selection_status = Some(
                        if self.grid_selection.is_some() {
                            strings.t(
                                "选区超过 64 MiB，请缩小选区",
                                "Selection exceeds 64 MiB. Select fewer cells.",
                            )
                        } else {
                            strings.t("请选择单元格或整列", "Select cells or a whole column first")
                        }
                        .to_owned(),
                    );
                }
            }
            BodyMode::Text | BodyMode::TableRaw | BodyMode::TableOutput => {
                if let Some(text) = self.selected_text_from(input) {
                    input.on_copy.call((input.id, Some(text)));
                    self.selection_status = None;
                } else {
                    self.selection_status =
                        Some(strings.t("请先选择文字", "Select text first").to_owned());
                }
            }
            BodyMode::Image => {}
        }
    }

    fn paste_selection(&mut self, input: &QuickLookInput, mode: BodyMode) {
        let strings = input.strings;
        match mode {
            BodyMode::Grid => {
                if let Some(text) = self.export_grid_selection(input, false) {
                    input.on_paste_text.call((input.id, text));
                    self.selection_status = None;
                } else {
                    self.selection_status = Some(
                        if self.grid_selection.is_some() {
                            strings.t(
                                "选区超过 64 MiB，请缩小选区",
                                "Selection exceeds 64 MiB. Select fewer cells.",
                            )
                        } else {
                            strings.t("请选择单元格或整列", "Select cells or a whole column first")
                        }
                        .to_owned(),
                    );
                }
            }
            BodyMode::Text | BodyMode::TableRaw | BodyMode::TableOutput => {
                if let Some(text) = self.selected_text_from(input) {
                    input.on_paste_text.call((input.id, text));
                    self.selection_status = None;
                } else {
                    self.selection_status =
                        Some(strings.t("请先选择文字", "Select text first").to_owned());
                }
            }
            BodyMode::Image => {}
        }
    }

    fn copy_key(&mut self, input: &QuickLookInput) {
        match self.body_mode(input) {
            BodyMode::Grid => {
                if self.grid_selection.is_some() {
                    self.copy_selection(input, BodyMode::Grid);
                } else {
                    input.on_copy.call((input.id, None));
                }
            }
            BodyMode::Text | BodyMode::TableRaw => {
                if let Some(text) = self.selected_text_from(input) {
                    input.on_copy.call((input.id, Some(text)));
                    self.selection_status = None;
                } else {
                    input.on_copy.call((input.id, None));
                }
            }
            BodyMode::TableOutput => {
                if let Some(text) = self.selected_text_from(input) {
                    input.on_copy.call((input.id, Some(text)));
                    self.selection_status = None;
                } else if let Some(output) = self.grid_output.clone() {
                    input.on_copy.call((input.id, Some(output)));
                    self.selection_status = None;
                } else {
                    input.on_copy.call((input.id, None));
                }
            }
            BodyMode::Image => {
                if let Some(rect) = self.image_selection {
                    input.on_copy_image_selection.call((input.id, rect));
                } else {
                    input.on_copy.call((input.id, None));
                }
            }
        }
    }

    fn export_grid_selection(&self, input: &QuickLookInput, transpose: bool) -> Option<String> {
        let Preview::Table(text) = &*input.preview else {
            return None;
        };
        let table = self.table.as_ref()?;
        let region = self.grid_selection.as_ref()?;
        if region.rows.is_empty() || region.cols.is_empty() {
            return None;
        }
        table.export(text, region.rows.clone(), region.cols.clone(), transpose)
    }

    fn toggle_transpose(&mut self, strings: Strings, input: &QuickLookInput) {
        if self.grid_output.is_some() {
            self.grid_output = None;
            self.table_error = None;
            self.clear_text_selection();
            self.clear_find();
            self.grid_scroll = None;
            self.selection_status = None;
            self.scroll_serial = self.scroll_serial.wrapping_add(1);
            return;
        }
        let Preview::Table(text) = &*input.preview else {
            return;
        };
        let output = if let Some(table) = self.table.as_ref() {
            let (rows, cols) = match self.grid_selection.as_ref() {
                Some(region) => (region.rows.clone(), region.cols.clone()),
                None => (0..table.rows(), 0..table.cols()),
            };
            table.export(text, rows, cols, true)
        } else {
            Transform::Transpose.apply(text).ok()
        };
        match output {
            Some(output) => {
                self.grid_output = Some(output);
                self.table_error = None;
                self.clear_text_selection();
                self.clear_find();
                self.grid_scroll = None;
                self.selection_status = None;
                self.scroll_serial = self.scroll_serial.wrapping_add(1);
            }
            None => {
                self.table_error = Some(
                    strings
                        .t(
                            "请使用每行列数相同的 CSV 或 TSV 表格",
                            "Use CSV or TSV with the same number of columns in every row",
                        )
                        .to_owned(),
                );
            }
        }
    }

    fn grid_pointer_down(&mut self, event: PointerEventInfo) {
        let Some((rows, cols)) = self
            .table
            .as_ref()
            .map(|table| (table.rows(), table.cols()))
        else {
            return;
        };
        let hit = grid_hit_at(event.x, event.y, rows, cols);
        let Some(anchor) = GridAnchor::from_hit(hit) else {
            self.clear_grid_selection();
            self.selection_status = None;
            return;
        };
        let to = grid_point_to_cell(event.x, event.y, rows, cols);
        self.grid_anchor = Some(anchor);
        self.grid_dragging = true;
        self.grid_selection = Some(anchor.region(to, rows, cols));
        self.selection_status = None;
    }

    fn grid_pointer_move(&mut self, x: f64, y: f64) {
        let Some(anchor) = self.grid_anchor else {
            return;
        };
        let Some((rows, cols)) = self
            .table
            .as_ref()
            .map(|table| (table.rows(), table.cols()))
        else {
            return;
        };
        let to = grid_point_to_cell(x, y, rows, cols);
        self.grid_selection = Some(anchor.region(to, rows, cols));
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
            self.image_dragging = true;
            self.selection_status = None;
        }
    }

    fn image_pointer_move(&mut self, x: f64, y: f64) {
        if let Some((ax, ay)) = self.image_drag_anchor
            && let Some((px, py)) = self.image_point(x, y)
        {
            self.image_drag_rect = Some((ax.min(px), ay.min(py), ax.max(px), ay.max(py)));
        }
    }

    fn image_pointer_up(&mut self, x: f64, y: f64) {
        self.image_dragging = false;
        let anchor = self.image_drag_anchor.take();
        self.image_drag_rect = None;
        if let (Some((ax, ay)), Some((px, py)), Some((width, height))) =
            (anchor, self.image_point(x, y), self.image_size)
        {
            let rect = (ax.min(px), ay.min(py), ax.max(px), ay.max(py));
            self.image_selection = display_rect_to_image_pixels(rect, self.zoom, width, height);
        }
    }

    fn text_surface_view(&self, source: &str, context: &mut ViewContext<Self>) -> View {
        let spans = line_spans(source);
        let line_count = spans.len().max(1);
        let max_width = spans
            .iter()
            .map(|&(start, end)| line_visual_width(&source[start..end]))
            .fold(0.0_f64, f64::max);
        let content_width = max_width + TEXT_PADDING * 2.0 + 4.0;
        let content_height = line_count as f64 * TEXT_LINE_HEIGHT + TEXT_PADDING * 2.0;
        let query_active = !self.find_query.is_empty();
        let mut lines: Vec<View> = Vec::with_capacity(spans.len());
        for &(start, end) in spans.iter() {
            let line = &source[start..end];
            let runs = text_line_runs(
                line,
                start,
                self.selection,
                &self.find_matches,
                self.find_index,
                query_active,
            );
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
            let line_panel = StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(0.0)
                .height(TEXT_LINE_HEIGHT)
                .horizontal_alignment(HorizontalAlignment::Left)
                .is_hit_test_visible(false)
                .children(run_views);
            lines.push(line_panel.into());
        }
        let surface = Border::new()
            .width(content_width)
            .height(content_height)
            .padding(TEXT_PADDING)
            .background(Color::transparent())
            .horizontal_alignment(HorizontalAlignment::Left)
            .vertical_alignment(VerticalAlignment::Top)
            .capture_pointer_on_press(true)
            .pointer_cursor(InputSystemCursorShape::IBeam)
            .on_pointer_pressed(context.callback(QuickLookMessage::TextPressed))
            .on_pointer_moved(context.callback(QuickLookMessage::TextMoved))
            .on_pointer_released(context.callback(QuickLookMessage::TextReleased))
            .on_pointer_capture_lost(context.message(QuickLookMessage::PointerCancelled))
            .on_pointer_canceled(context.message(QuickLookMessage::PointerCancelled))
            .content(
                StackPanel::new()
                    .spacing(0.0)
                    .is_hit_test_visible(false)
                    .children(lines),
            );
        ScrollView::new()
            .content(surface)
            .horizontal_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
            .vertical_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
            .element_ref(&self.scroll_ref)
            .into()
    }

    fn grid_view(&self, text: &str, context: &mut ViewContext<Self>) -> View {
        let Some(table) = self.table.as_ref() else {
            return self.text_surface_view(text, context);
        };
        let rows = table.rows();
        let cols = table.cols();
        let total_width = GRID_GUTTER + cols as f64 * GRID_CELL_WIDTH;
        let total_height = GRID_CELL_HEIGHT + rows as f64 * GRID_CELL_HEIGHT;
        let metrics = self.grid_scroll.unwrap_or(ScrollViewMetrics {
            horizontal_offset: 0.0,
            vertical_offset: 0.0,
            viewport_width: QUICKLOOK_WIDTH - 32.0,
            viewport_height: QUICKLOOK_HEIGHT - 190.0,
            extent_width: total_width,
            extent_height: total_height,
        });
        let (visible_rows, visible_cols) = grid_visible_range(
            metrics.horizontal_offset,
            metrics.vertical_offset,
            metrics.viewport_width,
            metrics.viewport_height,
            rows,
            cols,
        );
        let query_active = !self.find_query.is_empty();
        let query_lower = self.find_query.to_lowercase();
        let mut cells: Vec<(usize, usize, String, bool)> =
            Vec::with_capacity(visible_rows.len().saturating_mul(visible_cols.len()));
        table.visit_range(
            text,
            visible_rows.clone(),
            visible_cols.clone(),
            |row, col, value| {
                let label = cell_label(&value);
                let matched = query_active && value.to_lowercase().contains(&query_lower);
                cells.push((row, col, label, matched));
                Some(())
            },
        );

        let mut children: Vec<View> = Vec::new();
        for (row, col, label, matched) in cells {
            let selected = self
                .grid_selection
                .as_ref()
                .is_some_and(|region| region.contains(row, col));
            let current = query_active && self.grid_find_cell == Some((row, col));
            let view = grid_cell_view(
                &label,
                GridCellBox {
                    x: GRID_GUTTER + col as f64 * GRID_CELL_WIDTH,
                    y: GRID_CELL_HEIGHT + row as f64 * GRID_CELL_HEIGHT,
                    width: GRID_CELL_WIDTH,
                    height: GRID_CELL_HEIGHT,
                },
                GridCellState {
                    selected,
                    current,
                    matched: query_active && matched,
                    header: false,
                },
            );
            children.push(view);
        }
        for col in visible_cols {
            let selected = self.grid_selection.as_ref().is_some_and(|region| {
                region.cols.contains(&col) && region.rows.start == 0 && region.rows.end == rows
            });
            let label = column_label(col);
            children.push(grid_cell_view(
                &label,
                GridCellBox {
                    x: GRID_GUTTER + col as f64 * GRID_CELL_WIDTH,
                    y: 0.0,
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
        for row in visible_rows {
            let selected = self.grid_selection.as_ref().is_some_and(|region| {
                region.rows.contains(&row) && region.cols.start == 0 && region.cols.end == cols
            });
            let label = (row + 1).to_string();
            children.push(grid_cell_view(
                &label,
                GridCellBox {
                    x: 0.0,
                    y: GRID_CELL_HEIGHT + row as f64 * GRID_CELL_HEIGHT,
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
        let all_selected = self.grid_selection.as_ref().is_some_and(|region| {
            region.rows.start == 0
                && region.rows.end == rows
                && region.cols.start == 0
                && region.cols.end == cols
        });
        children.push(grid_cell_view(
            "",
            GridCellBox {
                x: 0.0,
                y: 0.0,
                width: GRID_GUTTER,
                height: GRID_CELL_HEIGHT,
            },
            GridCellState {
                selected: all_selected,
                current: false,
                matched: false,
                header: true,
            },
        ));

        let canvas = Canvas::new()
            .width(total_width)
            .height(total_height)
            .is_hit_test_visible(false)
            .children(children);
        let surface = Border::new()
            .width(total_width)
            .height(total_height)
            .background(Color::transparent())
            .capture_pointer_on_press(true)
            .pointer_cursor(InputSystemCursorShape::Arrow)
            .on_pointer_pressed(context.callback(QuickLookMessage::GridPressed))
            .on_pointer_moved(context.callback(QuickLookMessage::GridMoved))
            .on_pointer_released(context.callback(QuickLookMessage::GridReleased))
            .on_pointer_capture_lost(context.message(QuickLookMessage::PointerCancelled))
            .on_pointer_canceled(context.message(QuickLookMessage::PointerCancelled))
            .content(canvas);
        ScrollView::new()
            .content(surface)
            .horizontal_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
            .vertical_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
            .element_ref(&self.scroll_ref)
            .into()
    }

    fn image_view(&self, context: &mut ViewContext<Self>) -> View {
        let encoded = self.image.clone().expect("image preview has encoded data");
        let Some((width, height)) = self.image_size else {
            let image = Image::new()
                .source_data(encoded)
                .stretch(Stretch::Uniform)
                .horizontal_alignment(HorizontalAlignment::Left)
                .vertical_alignment(VerticalAlignment::Top)
                .margin(IMAGE_MARGIN);
            return ScrollView::new()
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
        let selection_rect = if self.image_dragging {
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
        let image = Image::new()
            .source_data(encoded)
            .stretch(Stretch::Uniform)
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
            .capture_pointer_on_press(true)
            .pointer_cursor(InputSystemCursorShape::Cross)
            .on_pointer_pressed(context.callback(QuickLookMessage::ImagePressed))
            .on_pointer_moved(context.callback(QuickLookMessage::ImageMoved))
            .on_pointer_released(context.callback(QuickLookMessage::ImageReleased))
            .on_pointer_capture_lost(context.message(QuickLookMessage::PointerCancelled))
            .on_pointer_canceled(context.message(QuickLookMessage::PointerCancelled));
        let canvas = Canvas::new()
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center)
            .width(content_width)
            .height(content_height)
            .children((image, overlay, pointer_surface));
        ScrollView::new()
            .content(canvas)
            .horizontal_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
            .vertical_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
            .element_ref(&self.scroll_ref)
            .into()
    }
}

fn line_spans(source: &str) -> Vec<(usize, usize)> {
    let bytes = source.as_bytes();
    let mut spans = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index <= bytes.len() {
        if index == bytes.len() || bytes[index] == b'\n' {
            let mut end = index;
            if end > start && bytes[end - 1] == b'\r' {
                end -= 1;
            }
            spans.push((start, end));
            start = index + 1;
            if index == bytes.len() {
                break;
            }
        }
        index += 1;
    }
    if spans.is_empty() {
        spans.push((0, 0));
    }
    spans
}

fn line_of(source: &str, offset: usize) -> usize {
    let offset = offset.min(source.len());
    source[..offset]
        .bytes()
        .filter(|&byte| byte == b'\n')
        .count()
}

#[cfg(test)]
fn cell_to_offset(source: &str, line: usize, col: usize) -> usize {
    let spans = line_spans(source);
    let Some(&(start, end)) = spans.get(line) else {
        return source.len();
    };
    let slice = &source[start..end];
    match slice.char_indices().nth(col) {
        Some((byte_index, _)) => start + byte_index,
        None => end,
    }
}

#[cfg(test)]
fn offset_to_cell(source: &str, offset: usize) -> (usize, usize) {
    let spans = line_spans(source);
    let offset = offset.min(source.len());
    let line = spans
        .partition_point(|&(start, _)| start <= offset)
        .saturating_sub(1);
    let Some(&(start, end)) = spans.get(line) else {
        return (0, 0);
    };
    let clamped = offset.clamp(start, end);
    (line, source[start..clamped].chars().count())
}

fn char_visual_width(ch: char) -> f64 {
    if ch == '\t' {
        TEXT_CELL_WIDTH * 4.0
    } else if ch.is_ascii() {
        TEXT_CELL_WIDTH
    } else {
        TEXT_CELL_WIDTH * 1.75
    }
}

fn line_visual_width(line: &str) -> f64 {
    line.chars().map(char_visual_width).sum()
}

fn text_offset_at(source: &str, x: f64, y: f64) -> usize {
    let spans = line_spans(source);
    let line = if y <= TEXT_PADDING {
        0
    } else {
        ((y - TEXT_PADDING) / TEXT_LINE_HEIGHT).floor().max(0.0) as usize
    };
    let line = line.min(spans.len().saturating_sub(1));
    let Some(&(start, end)) = spans.get(line) else {
        return source.len();
    };
    if x <= TEXT_PADDING {
        return start;
    }
    let target = x - TEXT_PADDING;
    let slice = &source[start..end];
    let mut acc = 0.0;
    for (byte_index, ch) in slice.char_indices() {
        let w = char_visual_width(ch);
        if acc + w > target {
            return start + byte_index;
        }
        acc += w;
    }
    end
}

fn selected_text(source: &str, range: Option<(usize, usize)>) -> Option<String> {
    let (a, b) = range?;
    let start = a.min(b);
    let end = a.max(b);
    if start == end || start >= source.len() {
        return None;
    }
    let end = end.min(source.len());
    let text = source.get(start..end)?;
    (!text.is_empty()).then(|| text.to_owned())
}

fn collect_matches(source: &str, query: &str) -> Vec<(usize, usize)> {
    let mut matches = Vec::new();
    if query.is_empty() {
        return matches;
    }
    let query_lower = query.to_lowercase();
    if query_lower.is_empty() {
        return matches;
    }
    let mut lowered = String::with_capacity(source.len());
    let mut starts = Vec::with_capacity(source.len());
    let mut ends = Vec::with_capacity(source.len());
    for (byte_pos, ch) in source.char_indices() {
        let byte_end = byte_pos + ch.len_utf8();
        for lch in ch.to_lowercase() {
            let lstart = lowered.len();
            lowered.push(lch);
            for _ in lstart..lowered.len() {
                starts.push(byte_pos);
                ends.push(byte_end);
            }
        }
    }
    for (offset, matched) in lowered.match_indices(&query_lower) {
        if let (Some(&orig_start), Some(&orig_end)) =
            (starts.get(offset), ends.get(offset + matched.len() - 1))
        {
            matches.push((orig_start, orig_end));
        }
    }
    matches
}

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
    let mut runs: Vec<(String, RunStyle)> = Vec::new();
    let mut current: Option<(RunStyle, String)> = None;
    for (byte_index, ch) in line.char_indices() {
        let position = line_start + byte_index;
        let selected = selection.is_some_and(|(start, end)| {
            let (start, end) = (start.min(end), start.max(end));
            start <= position && position < end
        });
        let match_index = query_active
            .then(|| match_index_at(matches, position))
            .flatten();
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
        match &mut current {
            Some((current_style, text)) if *current_style == style => text.push(ch),
            Some((current_style, text)) => {
                runs.push((std::mem::take(text), *current_style));
                current = Some((style, ch.to_string()));
            }
            None => current = Some((style, ch.to_string())),
        }
    }
    if let Some((style, text)) = current {
        runs.push((text, style));
    }
    runs
}

fn grid_hit_at(x: f64, y: f64, rows: usize, cols: usize) -> GridHit {
    if rows == 0 || cols == 0 || !x.is_finite() || !y.is_finite() {
        return GridHit::Outside;
    }
    let total_width = GRID_GUTTER + cols as f64 * GRID_CELL_WIDTH;
    let total_height = GRID_CELL_HEIGHT + rows as f64 * GRID_CELL_HEIGHT;
    if x < 0.0 || y < 0.0 || x >= total_width || y >= total_height {
        return GridHit::Outside;
    }
    let header_row = y < GRID_CELL_HEIGHT;
    let gutter = x < GRID_GUTTER;
    let col = if gutter {
        0
    } else {
        (((x - GRID_GUTTER) / GRID_CELL_WIDTH).floor() as usize).min(cols - 1)
    };
    let row = if header_row {
        0
    } else {
        (((y - GRID_CELL_HEIGHT) / GRID_CELL_HEIGHT).floor() as usize).min(rows - 1)
    };
    if header_row && gutter {
        GridHit::All
    } else if header_row {
        GridHit::Column(col)
    } else if gutter {
        GridHit::Row(row)
    } else {
        GridHit::Cell(row, col)
    }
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

fn grid_visible_range(
    horizontal_offset: f64,
    vertical_offset: f64,
    viewport_width: f64,
    viewport_height: f64,
    rows: usize,
    cols: usize,
) -> (Range<usize>, Range<usize>) {
    if rows == 0 || cols == 0 {
        return (0..0, 0..0);
    }
    let viewport_width = viewport_width.max(GRID_CELL_WIDTH);
    let viewport_height = viewport_height.max(GRID_CELL_HEIGHT);
    let first_row = if vertical_offset <= GRID_CELL_HEIGHT {
        0
    } else {
        ((vertical_offset - GRID_CELL_HEIGHT) / GRID_CELL_HEIGHT).floor() as usize
    };
    let last_row = if vertical_offset + viewport_height <= GRID_CELL_HEIGHT {
        first_row + 1
    } else {
        (((vertical_offset + viewport_height - GRID_CELL_HEIGHT) / GRID_CELL_HEIGHT).ceil()
            as usize)
            .max(first_row + 1)
    };
    let first_col = if horizontal_offset <= GRID_GUTTER {
        0
    } else {
        ((horizontal_offset - GRID_GUTTER) / GRID_CELL_WIDTH).floor() as usize
    };
    let last_col = if horizontal_offset + viewport_width <= GRID_GUTTER {
        first_col + 1
    } else {
        (((horizontal_offset + viewport_width - GRID_GUTTER) / GRID_CELL_WIDTH).ceil() as usize)
            .max(first_col + 1)
    };
    let first_row = first_row.saturating_sub(2).min(rows - 1);
    let last_row = (last_row + 2).min(rows);
    let first_col = first_col.saturating_sub(1).min(cols - 1);
    let last_col = (last_col + 1).min(cols);
    (first_row..last_row, first_col..last_col)
}

fn cell_label(value: &str) -> String {
    let limit = value.len().min(GRID_LABEL_MAX_BYTES);
    let mut end = limit;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    let text = &value[..end];
    let first_line = text.split(['\r', '\n']).next().unwrap_or_default();
    let mut label = first_line.to_owned();
    if first_line.len() < value.len() {
        label.push('…');
    }
    label
}

fn grid_find_scan(table: &Table, text: &str, query: &str) -> (usize, Option<(usize, usize)>) {
    if query.is_empty() || table.rows() == 0 || table.cols() == 0 {
        return (0, None);
    }
    let query_lower = query.to_lowercase();
    let mut count = 0usize;
    let mut first = None;
    table.visit_range(text, 0..table.rows(), 0..table.cols(), |row, col, value| {
        if value.to_lowercase().contains(&query_lower) {
            count += 1;
            if first.is_none() {
                first = Some((row, col));
            }
        }
        Some(())
    });
    (count, first)
}

fn grid_find_step(
    table: &Table,
    text: &str,
    query: &str,
    current: Option<(usize, usize)>,
    forward: bool,
) -> Option<(usize, usize)> {
    if query.is_empty() || table.rows() == 0 || table.cols() == 0 {
        return None;
    }
    let query_lower = query.to_lowercase();
    let cols = table.cols();
    let total = table.rows() * cols;
    let current_index = current.map(|(row, col)| row * cols + col);
    let mut after = None;
    let mut before = None;
    let mut first = None;
    let mut last = None;
    if forward {
        let start = current_index.map_or(0, |index| index + 1);
        table.visit_range(text, 0..table.rows(), 0..table.cols(), |row, col, value| {
            if value.to_lowercase().contains(&query_lower) {
                let index = row * cols + col;
                if first.is_none() {
                    first = Some((row, col));
                }
                if after.is_none() && index >= start {
                    after = Some((row, col));
                }
            }
            Some(())
        });
        after.or(first)
    } else {
        let start = current_index.unwrap_or(total);
        table.visit_range(text, 0..table.rows(), 0..table.cols(), |row, col, value| {
            if value.to_lowercase().contains(&query_lower) {
                let index = row * cols + col;
                if index < start {
                    before = Some((row, col));
                }
                last = Some((row, col));
            }
            Some(())
        });
        before.or(last)
    }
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

#[derive(Clone, Copy, Debug, PartialEq)]
enum ViewportUpdate {
    None,
    Grid(ScrollViewMetrics),
    ImageZoom(f64),
}

fn viewport_update(
    current_serial: u64,
    message_serial: u64,
    mode: BodyMode,
    fit_image: bool,
    image_size: Option<(u32, u32)>,
    metrics: ScrollViewMetrics,
) -> ViewportUpdate {
    if message_serial != current_serial {
        return ViewportUpdate::None;
    }
    if mode == BodyMode::Grid {
        ViewportUpdate::Grid(metrics)
    } else if fit_image
        && let Some(size) = image_size
        && let Some(zoom) = fit_image_zoom(size, metrics.viewport_width, metrics.viewport_height)
    {
        ViewportUpdate::ImageZoom(zoom)
    } else {
        ViewportUpdate::None
    }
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

    #[test]
    fn line_and_cell_mapping_handles_crlf_and_multibyte() {
        let source = "ab\ncd\r\nαβ\n";
        assert_eq!(line_spans(source), vec![(0, 2), (3, 5), (7, 11), (12, 12)]);
        assert_eq!(cell_to_offset(source, 1, 1), 4);
        assert_eq!(offset_to_cell(source, 4), (1, 1));
        assert_eq!(cell_to_offset(source, 2, 1), 9);
        assert_eq!(offset_to_cell(source, 9), (2, 1));
        assert_eq!(cell_to_offset(source, 2, 99), 11);
        assert_eq!(offset_to_cell(source, source.len()), (3, 0));
        assert_eq!(
            text_offset_at(
                source,
                TEXT_PADDING + TEXT_CELL_WIDTH * 1.5,
                TEXT_PADDING + TEXT_LINE_HEIGHT * 1.2
            ),
            4
        );
    }

    #[test]
    fn selected_text_normalizes_and_rejects_empty_ranges() {
        let source = "hello\nworld";
        assert_eq!(selected_text(source, Some((1, 4))).as_deref(), Some("ell"));
        assert_eq!(selected_text(source, Some((4, 1))).as_deref(), Some("ell"));
        assert_eq!(selected_text(source, Some((2, 2))), None);
        assert_eq!(selected_text(source, None), None);
        assert_eq!(selected_text("αβγ", Some((0, 4))).as_deref(), Some("αβ"));
        assert_eq!(selected_text("αβγ", Some((0, 1))), None);
    }

    #[test]
    fn text_find_styles_selection_and_current_match() {
        let source = "ababa";
        let matches = collect_matches(source, "aba");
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
        assert_eq!(grid_hit_at(1.0, 1.0, 5, 4), GridHit::All);
        assert_eq!(
            grid_hit_at(GRID_GUTTER + GRID_CELL_WIDTH * 2.2, 5.0, 5, 4),
            GridHit::Column(2)
        );
        assert_eq!(
            grid_hit_at(5.0, GRID_CELL_HEIGHT + GRID_CELL_HEIGHT * 3.2, 5, 4),
            GridHit::Row(3)
        );
        assert_eq!(
            grid_hit_at(
                GRID_GUTTER + GRID_CELL_WIDTH * 1.5,
                GRID_CELL_HEIGHT + GRID_CELL_HEIGHT * 2.5,
                5,
                4
            ),
            GridHit::Cell(2, 1)
        );
        assert_eq!(
            grid_hit_at(GRID_GUTTER + GRID_CELL_WIDTH * 4.0, 1.0, 5, 4),
            GridHit::Outside
        );
        assert_eq!(grid_hit_at(-1.0, 1.0, 5, 4), GridHit::Outside);
        assert_eq!(grid_hit_at(1.0, 1.0, 0, 4), GridHit::Outside);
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
        let (rows, cols) = grid_visible_range(0.0, 0.0, 500.0, 300.0, 100, 20);
        assert_eq!(rows.start, 0);
        assert!(rows.end > 10);
        assert_eq!(cols.start, 0);
        assert!(cols.end > 3);
        let (rows, cols) = grid_visible_range(
            0.0,
            GRID_CELL_HEIGHT + GRID_CELL_HEIGHT * 50.0,
            500.0,
            300.0,
            100,
            20,
        );
        assert!(rows.start > 40 && rows.start < 51);
        assert!(rows.end > 60 && rows.end <= 100);
        assert!(cols.end <= 20);
    }

    #[test]
    fn table_region_export_and_transpose() {
        let text = "a\tb\tc\n1\t2\t3\n4\t5\t6";
        let table = Table::parse(text).unwrap();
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
        let text = "a\tb\tc\nx\tb\ty\nb\tz\tb";
        let table = Table::parse(text).unwrap();
        assert_eq!(grid_find_scan(&table, text, "b"), (4, Some((0, 1))));
        assert_eq!(grid_find_scan(&table, text, "missing"), (0, None));
        let first = grid_find_step(&table, text, "b", None, true);
        assert_eq!(first, Some((0, 1)));
        let second = grid_find_step(&table, text, "b", first, true);
        assert_eq!(second, Some((1, 1)));
        let third = grid_find_step(&table, text, "b", second, true);
        assert_eq!(third, Some((2, 0)));
        let fourth = grid_find_step(&table, text, "b", third, true);
        assert_eq!(fourth, Some((2, 2)));
        assert_eq!(
            grid_find_step(&table, text, "b", fourth, true),
            Some((0, 1))
        );
        assert_eq!(
            grid_find_step(&table, text, "b", first, false),
            Some((2, 2))
        );
    }

    #[test]
    fn cell_labels_stop_at_first_line_and_byte_limit() {
        assert_eq!(cell_label("first\nsecond"), "first…");
        assert_eq!(cell_label("only"), "only");
        let long = "a".repeat(GRID_LABEL_MAX_BYTES + 50);
        let label = cell_label(&long);
        assert_eq!(label.len(), GRID_LABEL_MAX_BYTES + "…".len());
        assert!(label.ends_with('…'));
        let mut unicode = "é".repeat(GRID_LABEL_MAX_BYTES);
        unicode.push('x');
        let label = cell_label(&unicode);
        assert!(label.ends_with('…'));
        assert!(label.trim_end_matches('…').len() <= GRID_LABEL_MAX_BYTES);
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
        let grid_metrics = ScrollViewMetrics {
            horizontal_offset: 120.0,
            vertical_offset: 104.0,
            viewport_width: 700.0,
            viewport_height: 300.0,
            extent_width: 2000.0,
            extent_height: 4000.0,
        };
        let image_metrics = ScrollViewMetrics {
            horizontal_offset: 0.0,
            vertical_offset: 0.0,
            viewport_width: 976.0,
            viewport_height: 616.0,
            extent_width: 976.0,
            extent_height: 616.0,
        };

        // A queued grid viewport must not drive image-fit zoom after navigation.
        assert_eq!(
            viewport_update(5, 4, BodyMode::Image, true, Some((320, 180)), grid_metrics),
            ViewportUpdate::None
        );
        assert_eq!(
            viewport_update(5, 5, BodyMode::Image, true, Some((320, 180)), image_metrics),
            ViewportUpdate::ImageZoom(3.0)
        );
        // A superseded grid observation must not overwrite newer grid metrics.
        assert_eq!(
            viewport_update(5, 4, BodyMode::Grid, false, None, grid_metrics),
            ViewportUpdate::None
        );
        assert_eq!(
            viewport_update(5, 5, BodyMode::Grid, false, None, grid_metrics),
            ViewportUpdate::Grid(grid_metrics)
        );
        assert_eq!(
            viewport_update(5, 5, BodyMode::Text, false, Some((320, 180)), image_metrics),
            ViewportUpdate::None
        );
        assert_eq!(
            viewport_update(5, 5, BodyMode::Image, false, Some((320, 180)), image_metrics),
            ViewportUpdate::None
        );
    }
}
