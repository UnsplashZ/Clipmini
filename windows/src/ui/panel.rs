//! History panel.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use clipmini::transform::Transform;
use windows_reactor::*;

use crate::config::{
    DRAG_HANDLE_HEIGHT, FILTER_HEIGHT, FOOTER_BUTTON_HEIGHT, FOOTER_HEIGHT, LIST_VERTICAL_INSET,
    PANEL_BORDER, PANEL_CORNER_RADIUS, PANEL_HORIZONTAL_INSET, PANEL_WIDTH, ROW_HEIGHT, RowModel,
    SEARCH_BOX_HEIGHT, Shortcut, ShortcutSettings,
};
use crate::core::filters::{self, Filters};
use crate::core::thumbnail::Thumbnail;
use crate::platform::panel_keys;
use crate::ui::font::{self, WithUiFont};
use crate::ui::strings::Strings;

impl RowModel {
    pub fn can_extract_text(&self) -> bool {
        self.has_text() || self.kind == crate::config::RowKind::Rich
    }

    fn list_key(&self) -> Key {
        (self.summary.id as u64).into()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowTarget {
    pub panel_generation: u64,
    pub list_generation: u64,
    pub row_id: i64,
    pub index: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchTarget {
    pub panel_generation: u64,
    pub checked_generation: u64,
    pub checked_ids: Arc<[i64]>,
}

#[derive(Clone)]
pub enum PanelEvent {
    Viewport(usize),
    Query(String),
    SetLiteralSearch(bool),
    RetrySearch,
    Select(RowTarget),
    Navigate(RowTarget),
    Paste(RowTarget, bool),
    Escape,
    Settings,
    Filters,
    Action(Option<RowTarget>, String),
    QuickLook(RowTarget),
    QuickLookHover {
        panel_generation: u64,
        list_generation: u64,
        sync_pointed_row_id: Option<i64>,
    },
    Delete(RowTarget),
    Toggle(RowTarget),
    ToggleFilters,
    SetFilter(String),
    Sequence(BatchTarget),
    Compose(BatchTarget),
    ClearSelection(BatchTarget),
    CloseHover,
    RowContext(RowTarget),
    RowHover(RowTarget, f64),
    RowLeave(RowTarget),
    OpenActions(Option<RowTarget>),
    CloseDetails,
}

impl PanelEvent {
    pub fn is_current(
        &self,
        panel: u64,
        list: u64,
        rows: &[RowModel],
        checked_generation: u64,
        checked: &[i64],
    ) -> bool {
        match self {
            Self::Select(t)
            | Self::Navigate(t)
            | Self::Paste(t, _)
            | Self::Action(Some(t), _)
            | Self::QuickLook(t)
            | Self::Delete(t)
            | Self::Toggle(t)
            | Self::RowContext(t)
            | Self::RowHover(t, _)
            | Self::RowLeave(t)
            | Self::OpenActions(Some(t)) => {
                (t.panel_generation, t.list_generation) == (panel, list)
                    && rows
                        .get(t.index)
                        .is_some_and(|row| row.summary.id == t.row_id)
            }
            Self::QuickLookHover {
                panel_generation,
                list_generation,
                ..
            } => (*panel_generation, *list_generation) == (panel, list),
            Self::Sequence(t) | Self::Compose(t) | Self::ClearSelection(t) => {
                t.panel_generation == panel
                    && t.checked_generation == checked_generation
                    && t.checked_ids.as_ref() == checked
            }
            _ => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchFailure {
    Search,
    LiteralMigration,
}

impl SearchFailure {
    fn retry(self) -> PanelEvent {
        match self {
            Self::Search => PanelEvent::RetrySearch,
            Self::LiteralMigration => PanelEvent::SetLiteralSearch(true),
        }
    }
}

#[derive(Clone)]
pub struct PanelInput {
    pub generation: u64,
    pub rows: Rc<Vec<RowModel>>,
    pub sources: Rc<Vec<String>>,
    pub thumbnails: Rc<std::collections::HashMap<i64, Arc<Thumbnail>>>,
    pub numbered_ids: Vec<i64>,
    pub list_generation: u64,
    pub checked_generation: u64,
    pub checked_ids: Arc<[i64]>,
    pub batch_feedback: Option<String>,
    pub literal_search: bool,
    pub filters: Filters,
    pub filters_open: bool,
    pub hide_previews: bool,
    pub can_undo: bool,
    pub shortcuts: ShortcutSettings,
    pub quicklook_open: bool,
    pub selected: Option<usize>,
    pub query: String,
    pub status: Option<String>,
    pub search_failure: Option<SearchFailure>,
    pub searching: bool,
    pub height: f64,
    pub width: f64,
    pub scale: f64,
    pub focus_serial: u64,
    pub navigation_serial: u64,
    pub actions_serial: u64,
    pub visual_epoch: u64,
    pub hover_epoch: Rc<Cell<u64>>,
    pub details: Option<String>,
    pub position: ScreenPoint,
    pub strings: Strings,
    pub on_event: Callback<PanelEvent>,
    pub hwnd: Rc<std::cell::Cell<isize>>,
}

impl PartialEq for PanelInput {
    fn eq(&self, other: &Self) -> bool {
        self.generation == other.generation
            && Rc::ptr_eq(&self.rows, &other.rows)
            && Rc::ptr_eq(&self.sources, &other.sources)
            && self.numbered_ids == other.numbered_ids
            && self.list_generation == other.list_generation
            && self.checked_generation == other.checked_generation
            && self.checked_ids == other.checked_ids
            && self.batch_feedback == other.batch_feedback
            && self.literal_search == other.literal_search
            && self.filters == other.filters
            && self.filters_open == other.filters_open
            && self.hide_previews == other.hide_previews
            && self.can_undo == other.can_undo
            && self.shortcuts == other.shortcuts
            && self.quicklook_open == other.quicklook_open
            && self.selected == other.selected
            && self.query == other.query
            && self.status == other.status
            && self.search_failure == other.search_failure
            && self.searching == other.searching
            && self.height == other.height
            && self.width == other.width
            && self.scale == other.scale
            && self.focus_serial == other.focus_serial
            && self.navigation_serial == other.navigation_serial
            && self.actions_serial == other.actions_serial
            && self.visual_epoch == other.visual_epoch
            && Rc::ptr_eq(&self.thumbnails, &other.thumbnails)
            && Rc::ptr_eq(&self.hover_epoch, &other.hover_epoch)
            && self.details == other.details
            && self.position == other.position
            && self.strings == other.strings
            && self.on_event == other.on_event
            && Rc::ptr_eq(&self.hwnd, &other.hwnd)
    }
}

impl std::fmt::Debug for PanelInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PanelInput")
            .field("rows", &self.rows.len())
            .field("selected", &self.selected)
            .field("query", &self.query)
            .field("height", &self.height)
            .field("scale", &self.scale)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PanelFocus {
    Search,
    List,
    Button,
    Checkbox(i64),
}

fn focus_region(
    content: impl Into<View>,
    focus: &Rc<Cell<PanelFocus>>,
    region: PanelFocus,
) -> Border {
    let entered = Rc::clone(focus);
    let left = Rc::clone(focus);
    Border::new()
        .content(content)
        .on_got_focus(Callback::new(move |_| entered.set(region)))
        .on_lost_focus(Callback::new(move |_| {
            if left.get() == region {
                left.set(PanelFocus::List);
            }
        }))
}

fn sequence_key(event: KeyEventInfo, count: usize) -> bool {
    count >= 2 && event.key == VirtualKey::ENTER && event.modifiers == InputModifiers::CONTROL
}

fn delete_key(focus: PanelFocus, event: KeyEventInfo, unfiltered: bool) -> bool {
    focus == PanelFocus::List
        && event.key == VirtualKey::DELETE
        && (event.modifiers == InputModifiers::SHIFT
            || (event.modifiers == InputModifiers::CONTROL && unfiltered))
}

pub fn first_press(event: KeyEventInfo) -> bool {
    !event.status.is_released && !event.status.was_down && event.status.repeat_count <= 1
}

type PointedRow = (i64, usize, u64, u64);

#[derive(Clone, Default)]
struct PointerState {
    sync_pointed_row: Rc<Cell<Option<PointedRow>>>,
    scroll_generation: Rc<Cell<u64>>,
    last_hover_epoch: Rc<Cell<u64>>,
}

impl PointerState {
    fn scroll(&self) {
        self.scroll_generation
            .set(self.scroll_generation.get().wrapping_add(1));
        self.sync_pointed_row.set(None);
    }

    fn snapshot(&self, target: RowTarget) -> PointedRow {
        (
            target.row_id,
            target.index,
            target.list_generation,
            self.scroll_generation.get(),
        )
    }

    fn enter(&self, target: RowTarget, hover_epoch: u64) -> bool {
        let row = Some(self.snapshot(target));
        // Closing the delayed preview must allow another move over the same row
        // without invalidating Space's synchronous hit test.
        let closed = self.last_hover_epoch.replace(hover_epoch) != hover_epoch;
        self.sync_pointed_row.replace(row) != row || closed
    }

    fn leave(&self, target: RowTarget) {
        if self.sync_pointed_row.get() == Some(self.snapshot(target)) {
            self.sync_pointed_row.set(None);
        }
    }

    fn quicklook(&self, panel_generation: u64, list_generation: u64) -> PanelEvent {
        let sync_pointed_row_id = self
            .sync_pointed_row
            .get()
            .filter(|&(_, _, list, scroll)| {
                list == list_generation && scroll == self.scroll_generation.get()
            })
            .map(|(id, ..)| id);
        PanelEvent::QuickLookHover {
            panel_generation,
            list_generation,
            sync_pointed_row_id,
        }
    }
}

fn space_previews(focus: PanelFocus, literal: bool, empty: bool, ctrl: bool, open: bool) -> bool {
    ctrl || ((focus != PanelFocus::Search || !literal) && (empty || open))
}

impl PanelInput {
    fn key_snapshot(&self) -> panel_keys::PanelKeySnapshot {
        panel_keys::PanelKeySnapshot {
            panel_generation: self.generation,
            list_generation: self.list_generation,
            checked_generation: self.checked_generation,
            rows_ready: !self.searching && self.search_failure.is_none(),
            numbered_ids: std::array::from_fn(|index| self.numbered_ids.get(index).copied()),
            selected_id: self
                .selected
                .and_then(|index| self.rows.get(index))
                .map(|row| row.summary.id),
            checked_ids: self.checked_ids.clone(),
        }
    }

    fn batch(&self) -> BatchTarget {
        BatchTarget {
            panel_generation: self.generation,
            checked_generation: self.checked_generation,
            checked_ids: self.checked_ids.clone(),
        }
    }

    fn footer_lines(&self, visible_checked: usize) -> (String, Option<String>, Option<&str>) {
        let total = self.checked_ids.len();
        let status = self.status.clone().unwrap_or_else(|| {
            self.strings
                .footer(
                    self.query.is_empty() && !self.literal_search,
                    self.quicklook_open,
                )
                .to_owned()
        });
        let count = (total > 0).then(|| {
            self.strings
                .checked_count(total, total.saturating_sub(visible_checked))
        });
        (status, count, self.batch_feedback.as_deref())
    }
}

pub struct Panel {
    pointer: PointerState,
    generations: (u64, u64),
    search_ref: ElementRef<TextBox>,
    list_ref: ElementRef<ListView>,
    actions_ref: ElementRef<Button>,
    hwnd: Rc<std::cell::Cell<isize>>,
    focus_retry_timer: Option<ComponentTimer>,
    focus: Rc<Cell<PanelFocus>>,
    help_open: bool,
}

#[derive(Clone)]
pub enum PanelMessage {
    Emit(PanelEvent),
    CloseDetails,
    Noop,
    Ready(u64, isize),
    Focus(u64, u8),
}

impl Panel {
    fn focus_search(&mut self, context: &ComponentContext<Self>, generation: u64, attempt: u8) {
        crate::platform::process::hide_from_taskbar(self.hwnd.get());
        let _ = self.search_ref.request_focus();
        self.focus_retry_timer = (attempt < 3).then(|| {
            context.set_timeout(
                std::time::Duration::from_millis(25),
                PanelMessage::Focus(generation, attempt + 1),
            )
        });
    }

    fn bind_window(generation: u64, context: &ComponentContext<Self>) {
        let _ = context
            .run_window(move |handle| PanelMessage::Ready(generation, handle.as_raw() as isize));
    }
}

impl Component for Panel {
    type Input = PanelInput;
    type Message = PanelMessage;

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let hwnd = Rc::clone(&input.hwnd);
        Self::bind_window(input.generation, context);
        Self {
            pointer: PointerState::default(),
            generations: (input.generation, input.list_generation),
            search_ref: ElementRef::new(),
            list_ref: ElementRef::new(),
            actions_ref: ElementRef::new(),
            hwnd,
            focus_retry_timer: None,
            focus: Rc::new(Cell::new(PanelFocus::Search)),
            help_open: false,
        }
    }

    fn input_changed(&mut self, input: &Self::Input, context: &ComponentContext<Self>) {
        let generations = (input.generation, input.list_generation);
        if self.generations.0 != input.generation {
            self.focus_retry_timer = None;
        }
        if self.generations != generations || input.hide_previews || input.details.is_some() {
            self.generations = generations;
            self.pointer = PointerState::default();
        }
        if !Rc::ptr_eq(&self.hwnd, &input.hwnd) {
            self.hwnd = Rc::clone(&input.hwnd);
            self.focus.set(PanelFocus::Search);
            self.help_open = false;
            Self::bind_window(input.generation, context);
        }
    }

    fn update(&mut self, message: PanelMessage, context: &ComponentContext<Self>) {
        let input = context.input().clone();
        match message {
            PanelMessage::Emit(PanelEvent::Action(_, key)) if key == "shortcut_help" => {
                input.on_event.call(PanelEvent::CloseHover);
                self.pointer.scroll();
                self.help_open = true;
                panel_keys::set_details(true);
            }
            PanelMessage::Emit(event) => input.on_event.call(event),
            PanelMessage::CloseDetails if self.help_open => {
                self.help_open = false;
                panel_keys::set_details(input.details.is_some());
                let _ = self.search_ref.request_focus();
            }
            PanelMessage::CloseDetails => input.on_event.call(PanelEvent::CloseDetails),
            PanelMessage::Noop => {}
            PanelMessage::Ready(generation, raw) => {
                if input.generation != generation
                    || !crate::platform::panel_keys::current(generation)
                {
                    return;
                }
                let hwnd = crate::platform::process::root_hwnd(raw);
                self.hwnd.set(hwnd);
                crate::platform::process::make_tool_window(self.hwnd.get(), true);
                crate::platform::panel_keys::attach(hwnd, generation);
                let _ = context.activate_window();
                crate::platform::process::activate_window(self.hwnd.get());
                crate::platform::process::enforce_tool_window(self.hwnd.get());
                crate::platform::process::set_client_size(
                    self.hwnd.get(),
                    input.width,
                    input.height,
                );
                self.focus_search(context, generation, 1);
            }
            PanelMessage::Focus(generation, attempt) => {
                if generation != input.generation {
                    return;
                }
                self.focus_retry_timer = None;
                if self.focus.get() != PanelFocus::Search || !panel_keys::can_focus(generation) {
                    return;
                }
                self.focus_search(context, generation, attempt);
            }
        }
    }

    fn view(&self, input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        let strings = input.strings;
        let s = input.scale;
        let rows = input.rows.clone();
        let on_event = input.on_event.clone();
        // The hook must only see IDs from a committed ListView.
        let keys = input.key_snapshot();
        context.use_effect(
            "panel-keys",
            (
                keys.panel_generation,
                keys.list_generation,
                keys.checked_generation,
                keys.selected_id,
                keys.rows_ready,
            ),
            move || {
                panel_keys::set_snapshot(keys);
                None
            },
        );
        let position = input.position;
        let hwnd = self.hwnd.clone();
        context.use_effect(
            "panel-position",
            (position, input.height, input.width),
            move || {
                panel_keys::apply_position(hwnd.get(), position);
                None
            },
        );
        let focus_ref = self.search_ref.clone();
        let focus_serial = input.focus_serial;
        let generation = input.generation;
        context.use_effect("panel-refocus", focus_serial, move || {
            if focus_serial > 0 && panel_keys::can_focus(generation) {
                let _ = focus_ref.request_focus();
            }
            None
        });
        let actions_ref = self.actions_ref.clone();
        let actions_serial = input.actions_serial;
        context.use_effect("panel-show-actions", actions_serial, move || {
            if actions_serial > 0 {
                let _ = actions_ref.request_show_menu();
            }
            None
        });
        let selected = input.selected;
        let list_ref = self.list_ref.clone();
        let navigation = input.navigation_serial;
        context.use_effect("panel-reveal-selection", navigation, move || {
            if navigation != 0
                && let Some(index) = selected
            {
                let _ = list_ref.request_scroll_selected_into_view(index, |result| {
                    if let Err(IntegrationError::Native(code)) = result {
                        eprintln!("ListView.ScrollIntoView failed: {code:#x}");
                    }
                });
            }
            None
        });
        let checked: std::collections::HashSet<_> = input.checked_ids.iter().copied().collect();
        let list_generation = input.list_generation;
        let target = move |index: usize, row: &RowModel| RowTarget {
            panel_generation: generation,
            list_generation,
            row_id: row.summary.id,
            index,
        };
        let selected_target =
            selected.and_then(|index| rows.get(index).map(|row| target(index, row)));
        let row_count = rows.len();
        let panel_hwnd = Rc::clone(&self.hwnd);
        let key_handler = {
            let on_event = on_event.clone();
            let details = input.details.is_some() || self.help_open;
            let focus = Rc::clone(&self.focus);
            let query_empty = input.query.is_empty();
            let unfiltered = !filters::has_active_query_or_filters(&input.query, &input.filters);
            let literal = input.literal_search;
            let pointer = self.pointer.clone();
            let batch = input.batch();
            let quicklook_open = input.quicklook_open;
            let multi_count = checked.len();
            let numbered_ids = input.numbered_ids.clone();
            let displayed_rows = Rc::clone(&rows);
            RoutedCallback::new(move |event: KeyEventInfo| {
                if details || crate::platform::process::menu_active() {
                    return false;
                }
                let ctrl = event.modifiers.contains(InputModifiers::CONTROL);
                let shift = event.modifiers.contains(InputModifiers::SHIFT);
                if panel_keys::ime_owns_key(panel_hwnd.get(), event) {
                    return false;
                }
                if sequence_key(event, multi_count) {
                    if first_press(event) {
                        on_event.call(PanelEvent::Sequence(batch.clone()));
                    }
                    return true;
                }
                let focused = focus.get();
                if matches!(focused, PanelFocus::Button | PanelFocus::Checkbox(_))
                    && matches!(
                        event.key,
                        VirtualKey::ENTER | VirtualKey::SPACE | VirtualKey::UP | VirtualKey::DOWN
                    )
                {
                    if let PanelFocus::Checkbox(row_id) = focused
                        && matches!(event.key, VirtualKey::ENTER | VirtualKey::SPACE)
                    {
                        if event.modifiers == InputModifiers::NONE
                            && first_press(event)
                            && panel_keys::can_use_rows()
                            && let Some((index, row)) = displayed_rows
                                .iter()
                                .enumerate()
                                .find(|(_, row)| row.summary.id == row_id)
                        {
                            on_event.call(PanelEvent::Toggle(target(index, row)));
                        }
                        return true;
                    }
                    return false;
                }
                if event.key == VirtualKey::ESCAPE {
                    if first_press(event) {
                        on_event.call(PanelEvent::Escape);
                    }
                    return true;
                }
                if event.modifiers.contains(InputModifiers::ALT)
                    || event.modifiers.contains(InputModifiers::WINDOWS)
                {
                    return false;
                }
                if event.key == VirtualKey::ENTER {
                    if first_press(event) {
                        if !shift && multi_count >= 2 {
                            on_event.call(PanelEvent::Compose(batch.clone()));
                        } else if panel_keys::can_use_rows()
                            && let Some(target) = selected_target
                        {
                            on_event.call(PanelEvent::Paste(target, shift));
                        }
                    }
                    return true;
                }
                if event.key == VirtualKey::UP || event.key == VirtualKey::DOWN {
                    if row_count > 0 {
                        let current = selected.unwrap_or(0);
                        let next = if event.key == VirtualKey::UP {
                            current.saturating_sub(1)
                        } else {
                            (current + 1).min(row_count - 1)
                        };
                        if selected != Some(next) {
                            on_event.call(PanelEvent::Navigate(target(next, &displayed_rows[next])));
                        }
                    }
                    return true;
                }
                if delete_key(focused, event, unfiltered) {
                    if first_press(event)
                        && panel_keys::can_use_rows()
                        && let Some(target) = selected_target
                    {
                        on_event.call(PanelEvent::Delete(target));
                    }
                    return true;
                }
                if ctrl {
                    let number = match event.key.0 {
                        0x31..=0x39 => Some((event.key.0 - 0x30) as u8),
                        0x30 => Some(10),
                        _ => None,
                    };
                    if let Some(number) = number {
                        if first_press(event)
                            && multi_count == 0
                            && panel_keys::can_use_rows()
                            && let Some(index) = crate::digit_row(
                                number,
                                &numbered_ids,
                                displayed_rows.iter().map(|row| row.summary.id),
                            )
                        {
                            on_event.call(PanelEvent::Paste(
                                target(index, &displayed_rows[index]),
                                shift,
                            ));
                        }
                        return true;
                    }
                    match event.key {
                        VirtualKey::M => {
                            if first_press(event)
                                && panel_keys::can_use_rows()
                                && let Some(target) = selected_target
                            {
                                on_event.call(PanelEvent::Toggle(target));
                            }
                            return true;
                        }
                        VirtualKey::F => {
                            if first_press(event) {
                                on_event.call(PanelEvent::Filters);
                            }
                            return true;
                        }
                        VirtualKey::K => {
                            if first_press(event) {
                                on_event.call(if multi_count >= 2 {
                                    PanelEvent::Compose(batch.clone())
                                } else {
                                    PanelEvent::OpenActions(selected_target)
                                });
                            }
                            return true;
                        }
                        VirtualKey::Y => {
                            if first_press(event)
                                && let Some(target) = selected_target
                            {
                                on_event.call(PanelEvent::QuickLook(target));
                            }
                            return true;
                        }
                        key if key.0 == 0xBC => {
                            if first_press(event) {
                                on_event.call(PanelEvent::Settings);
                            }
                            return true;
                        }
                        _ => {}
                    }
                }
                if event.key == VirtualKey::SPACE
                    && space_previews(focused, literal, query_empty, ctrl, quicklook_open)
                {
                    if first_press(event) {
                        on_event.call(pointer.quicklook(generation, list_generation));
                    }
                    return true;
                }
                false
            })
        };
        let search_ref = self.search_ref.clone();
        let query = RefCell::new(input.query.clone());
        let query_event = input.on_event.clone();
        let generation = input.generation;
        let search = TextBox::new()
            .automation_name(strings.search_placeholder())
            .placeholder_text(strings.search_placeholder())
            .text(input.query.clone())
            .font_size(14.0 * s)
            .padding(Thickness {
                left: 10.0,
                top: 6.0 * s,
                right: 6.0,
                bottom: 6.0 * s,
            })
            .element_ref(&search_ref)
            .on_text_changed(Callback::new(move |text: Rc<str>| {
                if !panel_keys::current(generation) || query.borrow().as_str() == text.as_ref() {
                    return;
                }
                panel_keys::rows_ready(false);
                query.replace(text.to_string());
                query_event.call(PanelEvent::Query(text.to_string()));
            }))
            .min_height(0.0)
            .height(SEARCH_BOX_HEIGHT * s)
            .vertical_alignment(VerticalAlignment::Center)
            .margin(Thickness {
                left: 0.0,
                top: 0.0,
                right: 8.0 * s,
                bottom: 0.0,
            });
        let search_icon = FontIcon::new()
            .glyph("\u{E721}")
            .font_size(16.0 * s)
            .foreground(ThemeBrush::PrimaryText)
            .opacity(0.65)
            .margin(Thickness {
                left: PANEL_HORIZONTAL_INSET * s,
                top: 0.0,
                right: 8.0 * s,
                bottom: 0.0,
            });
        let search_box = Grid::new()
            .columns([GridLength::Auto, GridLength::STAR])
            .children((
                search_icon
                    .grid_column(0)
                    .vertical_alignment(VerticalAlignment::Center),
                focus_region(search, &self.focus, PanelFocus::Search).grid_column(1),
            ));
        let filter = Button::new()
            .style(ButtonStyle::Subtle)
            .min_height(0.0)
            .height(SEARCH_BOX_HEIGHT * s)
            .padding(Thickness {
                left: 12.0 * s,
                top: 0.0,
                right: 12.0 * s,
                bottom: 0.0,
            })
            .content(
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(6.0 * s)
                    .children((
                        FontIcon::new()
                            .glyph("\u{E71C}")
                            .font_size(14.0 * s)
                            .vertical_alignment(VerticalAlignment::Center),
                        panel_label(strings.filters(), 14.0 * s),
                    )),
            )
            .on_click(context.message(PanelMessage::Emit(PanelEvent::ToggleFilters)));
        let literal = input.literal_search;
        let toggle = ToggleButton::new()
            .is_checked(literal)
            .min_width(0.0)
            .height(SEARCH_BOX_HEIGHT * s)
            .automation_help_text(strings.literal_hint())
            .content(panel_label(strings.literal_search(), 13.0 * s))
            .on_is_checked_changed(context.callback(move |value| match value {
                Some(value) if value != literal => {
                    PanelMessage::Emit(PanelEvent::SetLiteralSearch(value))
                }
                _ => PanelMessage::Noop,
            }))
            .tooltip(strings.literal_hint());
        let mut search_actions: Vec<View> = vec![toggle, filter.into()];
        if input.can_undo {
            let undo = input.on_event.clone();
            search_actions.push(
                Button::new()
                    .min_height(0.0)
                    .height(SEARCH_BOX_HEIGHT * s)
                    .content(panel_label(strings.t("撤销删除", "Undo delete"), 14.0 * s))
                    .on_click(Callback::new(move |_| {
                        undo.call(PanelEvent::Action(None, "undo_delete".into()));
                    }))
                    .into(),
            );
        }
        let search_actions = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(8.0 * s)
            .children(search_actions);
        let search_row = Grid::new()
            .columns([GridLength::STAR, GridLength::Auto])
            .children((
                search_box.grid_column(0),
                focus_region(search_actions, &self.focus, PanelFocus::Button)
                    .grid_column(1)
                    .vertical_alignment(VerticalAlignment::Center)
                    .margin(Thickness {
                        left: 8.0 * s,
                        top: 0.0,
                        right: PANEL_HORIZONTAL_INSET * s,
                        bottom: 0.0,
                    }),
            ));
        let filters_row: View = if input.filters_open {
            let sources = input
                .sources
                .iter()
                .map(|name| source_item(name, input.filters.source.as_deref()));
            let source_filter = filter_control(
                if input.filters.source.is_some() {
                    strings.t("✓ 来源 ▾", "✓ Source ▾")
                } else {
                    strings.t("来源 ▾", "Source ▾")
                },
                s,
            )
            .automation_name(strings.t("筛选来源", "Filter by source"))
            .is_enabled(!input.sources.is_empty())
            .menu(Menu::new(
                sources,
                context.callback(|key: Key| {
                    key.as_str().map_or(PanelMessage::Noop, |token| {
                        PanelMessage::Emit(PanelEvent::SetFilter(token.to_owned()))
                    })
                }),
            ));
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(2.0 * s)
                .height(FILTER_HEIGHT * s)
                .vertical_alignment(VerticalAlignment::Center)
                .margin(Thickness {
                    left: PANEL_HORIZONTAL_INSET * s,
                    top: 0.0,
                    right: PANEL_HORIZONTAL_INSET * s,
                    bottom: 0.0,
                })
                .children(vec![
                    filter_button(strings.t("全部", "All"), "", s, context).into(),
                    source_filter,
                    filter_button(
                        strings.t("#今天", "#Today"),
                        strings.t("#今天", "#today"),
                        s,
                        context,
                    )
                    .into(),
                    filter_button(
                        strings.t("#昨天", "#Yesterday"),
                        strings.t("#昨天", "#yesterday"),
                        s,
                        context,
                    )
                    .into(),
                    filter_button(
                        strings.t("#图片", "#Image"),
                        strings.t("#图片", "#image"),
                        s,
                        context,
                    )
                    .into(),
                    filter_button(
                        strings.t("#表格", "#Table"),
                        strings.t("#表格", "#table"),
                        s,
                        context,
                    )
                    .into(),
                    filter_button(
                        strings.t("#富文本", "#Rich"),
                        strings.t("#富文本", "#rich"),
                        s,
                        context,
                    )
                    .into(),
                    filter_button(
                        strings.t("#文本", "#Text"),
                        strings.t("#文本", "#text"),
                        s,
                        context,
                    )
                    .into(),
                ])
                .into()
        } else {
            Grid::new().into()
        };
        let menu_click = |target: Option<RowTarget>| {
            context.callback(move |key: Key| {
                let key = key.as_str().unwrap_or_default();
                let row = target.filter(|_| key.starts_with("a:") || key.starts_with("c:"));
                PanelMessage::Emit(PanelEvent::Action(row, key.to_owned()))
            })
        };
        let multi_active = !checked.is_empty();
        // Deliver pointer changes directly to the root. A panel message would
        // rebuild every list item on each row crossing.
        let hover_enabled = !input.hide_previews && !self.help_open && input.details.is_none();
        let show_list = input.search_failure.is_none() && !rows.is_empty();
        let mut visible_checked = 0;
        let list_view: Option<View> = if show_list {
            let items: Vec<DataItem> = rows
                .iter()
                .enumerate()
                .map(|(index, row)| {
                    let (title, highlight) = row_title(row, strings, input.hide_previews);
                    let thumbnail = input.thumbnails.get(&row.summary.id).cloned();
                    let target = target(index, row);
                    let is_checked = checked.contains(&target.row_id);
                    visible_checked += usize::from(is_checked);
                    DataItem::new(row.list_key(), &title).content(row_view(
                        row,
                        RowViewParams {
                            thumbnail,
                            shortcut: input
                                .numbered_ids
                                .iter()
                                .position(|&id| id == row.summary.id),
                            target,
                            checked: is_checked,
                            multi_active,
                            focus: Rc::clone(&self.focus),
                            title,
                            highlight,
                            hide_previews: input.hide_previews,
                            pointer: self.pointer.clone(),
                            hover_enabled,
                            hover_epoch: Rc::clone(&input.hover_epoch),
                            on_hover: on_event.clone(),
                            scale: s,
                            strings,
                        },
                        menu_click(Some(target)),
                        context,
                    ))
                })
                .collect();
            let pointer = self.pointer.clone();
            let selection_rows = rows.clone();
            let scroll_event = on_event.clone();
            Some(
                ListView::new()
                    .element_ref(&self.list_ref)
                    .items(items)
                    .on_vertical_offset_changed_sync(move || {
                        pointer.scroll();
                        scroll_event.call(PanelEvent::CloseHover);
                    })
                    .on_viewport(Callback::new(move |index| {
                        if panel_keys::current(generation) {
                            on_event.call(PanelEvent::Viewport(index));
                        }
                    }))
                    .selection_mode(ListViewSelectionMode::Single)
                    .selected_index(selected)
                    .on_selection_changed(context.callback(move |index: Option<usize>| {
                        index
                            .and_then(|i| selection_rows.get(i).map(|row| target(i, row)))
                            .map_or(PanelMessage::Noop, |t| {
                                PanelMessage::Emit(PanelEvent::Select(t))
                            })
                    }))
                    .margin(Thickness {
                        left: 8.0 * s,
                        top: 0.0,
                        right: 8.0 * s,
                        bottom: 0.0,
                    })
                    .into(),
            )
        } else {
            if !checked.is_empty() && !rows.is_empty() {
                visible_checked = rows
                    .iter()
                    .filter(|row| checked.contains(&row.summary.id))
                    .count();
            }
            None
        };
        let (footer_text, count, feedback) = input.footer_lines(visible_checked);
        let footer_text = TextBlock::new()
            .automation_live_setting(AutomationLiveSetting::Polite)
            .text(footer_text)
            .font_size(12.0 * s)
            .foreground(ThemeBrush::PrimaryText)
            .opacity(0.65)
            .text_wrapping(TextWrapping::NoWrap)
            .text_trimming(TextTrimming::CharacterEllipsis)
            .margin(Thickness {
                left: 0.0,
                top: 0.0,
                right: 8.0 * s,
                bottom: 0.0,
            })
            .vertical_alignment(VerticalAlignment::Center)
            .ui_font();
        let checked_count = checked.len();
        let selected_checked = selected
            .and_then(|index| rows.get(index))
            .is_some_and(|row| checked.contains(&row.summary.id));
        let actions_menu = build_actions_menu(
            selected.and_then(|index| rows.get(index)),
            selected,
            selected_checked,
            input.hide_previews,
            strings,
            menu_click(selected_target),
        );
        let actions_button: View = Button::new()
            .style(ButtonStyle::Subtle)
            .min_height(0.0)
            .height(FOOTER_BUTTON_HEIGHT * s)
            .padding(Thickness {
                left: 10.0 * s,
                top: 0.0,
                right: 10.0 * s,
                bottom: 0.0,
            })
            .content(panel_label(strings.actions(), 13.0 * s))
            .element_ref(&self.actions_ref)
            .on_click(context.message(PanelMessage::Emit(PanelEvent::CloseHover)))
            .menu(actions_menu);
        let preview_button: View = Button::new()
            .style(ButtonStyle::Subtle)
            .min_height(0.0)
            .height(FOOTER_BUTTON_HEIGHT * s)
            .padding(Thickness {
                left: 10.0 * s,
                top: 0.0,
                right: 10.0 * s,
                bottom: 0.0,
            })
            .content(panel_label(strings.preview(), 13.0 * s))
            .is_enabled(selected.is_some())
            .on_click(context.callback(move |_| {
                selected_target.map_or(PanelMessage::Noop, |t| {
                    PanelMessage::Emit(PanelEvent::QuickLook(t))
                })
            }))
            .into();
        let footer_actions: View = if checked_count > 0 {
            let can_batch = checked_count >= 2;
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(8.0 * s)
                .children(vec![
                    Button::new()
                        .style(ButtonStyle::Accent)
                        .min_height(0.0)
                        .height(FOOTER_BUTTON_HEIGHT * s)
                        .padding(Thickness {
                            left: 12.0 * s,
                            top: 0.0,
                            right: 12.0 * s,
                            bottom: 0.0,
                        })
                        .content(panel_label(
                            format!("{} ({checked_count})", strings.paste_sequence()),
                            14.0 * s,
                        ))
                        .is_enabled(can_batch)
                        .on_click(
                            context
                                .message(PanelMessage::Emit(PanelEvent::Sequence(input.batch()))),
                        )
                        .into(),
                    Button::new()
                        .min_height(0.0)
                        .height(FOOTER_BUTTON_HEIGHT * s)
                        .padding(Thickness {
                            left: 12.0 * s,
                            top: 0.0,
                            right: 12.0 * s,
                            bottom: 0.0,
                        })
                        .content(panel_label(strings.merge_selected(), 14.0 * s))
                        .is_enabled(can_batch)
                        .on_click(
                            context.message(PanelMessage::Emit(PanelEvent::Compose(input.batch()))),
                        )
                        .into(),
                    Button::new()
                        .style(ButtonStyle::Subtle)
                        .min_height(0.0)
                        .height(FOOTER_BUTTON_HEIGHT * s)
                        .padding(Thickness {
                            left: 10.0 * s,
                            top: 0.0,
                            right: 10.0 * s,
                            bottom: 0.0,
                        })
                        .content(panel_label(strings.cancel(), 13.0 * s))
                        .on_click(
                            context.message(PanelMessage::Emit(PanelEvent::ClearSelection(
                                input.batch(),
                            ))),
                        )
                        .into(),
                    actions_button,
                ])
                .into()
        } else {
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(8.0 * s)
                .children(vec![preview_button, actions_button])
                .into()
        };
        // Keep validation and selection visible even while the status changes.
        let mut footer_rows = Vec::<View>::new();
        if let Some(message) = feedback {
            footer_rows.push(
                panel_label(message, 12.0 * s)
                    .foreground(ThemeBrush::SystemCritical)
                    .automation_live_setting(AutomationLiveSetting::Polite)
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
        }
        if let Some(count) = count {
            footer_rows.push(
                Grid::new()
                    .columns([GridLength::Auto, GridLength::STAR])
                    .column_spacing(8.0 * s)
                    .children((panel_label(count, 12.0 * s), footer_text.grid_column(1)))
                    .into(),
            );
            footer_rows.push(footer_actions);
        } else {
            footer_rows.push(
                Grid::new()
                    .columns([GridLength::STAR, GridLength::Auto])
                    .children((
                        footer_text,
                        Grid::new().children((footer_actions,)).grid_column(1),
                    ))
                    .into(),
            );
        }
        let footer = Border::new()
            .min_height(FOOTER_HEIGHT * s)
            .border_brush(ThemeBrush::CardStroke)
            .border_thickness(Thickness {
                left: 0.0,
                top: PANEL_BORDER * s,
                right: 0.0,
                bottom: 0.0,
            })
            .padding(Thickness {
                left: PANEL_HORIZONTAL_INSET * s,
                top: 8.0 * s,
                right: PANEL_HORIZONTAL_INSET * s,
                bottom: 8.0 * s,
            })
            .content(StackPanel::new().spacing(3.0 * s).children(footer_rows));
        let empty_text = if !filters::has_active_query_or_filters(&input.query, &input.filters) {
            strings.empty_history()
        } else {
            strings.no_search_matches()
        };
        let body: View = if let Some(error) = input.search_failure {
            let retry = input.on_event.clone();
            let failure = StackPanel::new()
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center)
                .spacing(8.0 * s)
                .children((
                    TextBlock::new()
                        .text(match error {
                            SearchFailure::Search => strings.search_failed(),
                            SearchFailure::LiteralMigration => strings
                                .t("切换到原文搜索失败", "Could not switch to literal search"),
                        })
                        .font_size(13.0 * s)
                        .foreground(ThemeBrush::SystemCritical)
                        .ui_font(),
                    Button::new()
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .content(font::label(strings.retry()))
                        .on_click(Callback::new(move |()| retry.call(error.retry()))),
                ));
            focus_region(failure, &self.focus, PanelFocus::Button).into()
        } else if rows.is_empty() {
            StackPanel::new()
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center)
                .spacing(6.0 * s)
                .children((
                    FontIcon::new()
                        .glyph("\u{E8C8}")
                        .font_size(28.0 * s)
                        .foreground(ThemeBrush::PrimaryText)
                        .opacity(0.35),
                    TextBlock::new()
                        .text(empty_text)
                        .font_size(13.0 * s)
                        .foreground(ThemeBrush::PrimaryText)
                        .opacity(0.65)
                        .ui_font(),
                ))
                .into()
        } else {
            list_view.expect("list is built when rows are non-empty and search succeeded")
        };
        let drag_hwnd = Rc::clone(&self.hwnd);
        let drag_handle = Border::new()
            .height(DRAG_HANDLE_HEIGHT * s)
            .background(Color::transparent())
            .pointer_cursor(InputSystemCursorShape::SizeAll)
            .on_pointer_pressed(RoutedCallback::new(move |event: PointerEventInfo| {
                if event.is_left_button_pressed {
                    crate::platform::panel_keys::begin_drag(drag_hwnd.get());
                    true
                } else {
                    false
                }
            }))
            .content(
                Border::new()
                    .width(36.0 * s)
                    .height(4.0 * s)
                    .corner_radius(CornerRadius::uniform(2.0 * s))
                    .background(ThemeBrush::PrimaryText)
                    .opacity(0.28)
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center),
            );
        let header = StackPanel::new()
            .spacing(0.0)
            .children((drag_handle, search_row));
        let content = Grid::new()
            .rows([
                GridLength::Auto,
                GridLength::Auto,
                GridLength::STAR,
                GridLength::Auto,
            ])
            .children((
                header.grid_row(0),
                focus_region(filters_row, &self.focus, PanelFocus::Button).grid_row(1),
                Border::new()
                    .padding(Thickness {
                        left: 0.0,
                        top: LIST_VERTICAL_INSET * s,
                        right: 0.0,
                        bottom: LIST_VERTICAL_INSET * s,
                    })
                    .content(body)
                    .grid_row(2),
                focus_region(footer, &self.focus, PanelFocus::Button).grid_row(3),
            ));
        // Desktop Acrylic is the transient-surface material; do not layer a
        // second Acrylic element inside it (Fluent guidance).
        context.window_visuals(
            WindowVisuals::new()
                .client_size(input.width, input.height)
                .initial_position(input.position)
                .backdrop(SystemBackdrop::Acrylic)
                .always_on_top(true)
                .theme(crate::ui::theme::window()),
        );
        let (title, dialog_body) = if self.help_open {
            (
                strings.shortcut_help(),
                shortcut_help(strings, &input.shortcuts),
            )
        } else {
            let text = TextBlock::new()
                .text(input.details.clone().unwrap_or_default())
                .font_family("Consolas")
                .font_size(13.0 * s)
                .is_text_selection_enabled(true)
                .text_wrapping(TextWrapping::Wrap);
            (strings.entry_details(), text.into())
        };
        let details_dialog = ContentDialog::new()
            .title(title)
            .content(
                ScrollViewer::new()
                    .max_height(360.0 * s)
                    .content(dialog_body),
            )
            .close_button_text(strings.close())
            .default_button(ContentDialogButton::Close)
            .is_open(self.help_open || input.details.is_some())
            .on_closed(context.callback(|_: ContentDialogResult| PanelMessage::CloseDetails));
        Border::new()
            .background(Color::transparent())
            .border_brush(ThemeBrush::CardStroke)
            .border_thickness(Thickness::uniform(PANEL_BORDER * s))
            .corner_radius(CornerRadius::uniform(PANEL_CORNER_RADIUS * s))
            .content(content)
            .on_preview_key_down(key_handler)
            .content_dialog(details_dialog)
    }
}

/// Returns the single-line row title and the byte range of the first search
/// match. Newlines and tabs are replaced one-for-one with spaces so a
/// `SearchHit::range` stays valid.
fn row_title(
    row: &RowModel,
    strings: Strings,
    hide_previews: bool,
) -> (String, Option<std::ops::Range<usize>>) {
    if hide_previews {
        return (strings.t("预览已隐藏", "Preview hidden").into(), None);
    }
    if let Some(hit) = row
        .hit
        .as_ref()
        .filter(|hit| !hit.source && !hit.snippet.is_empty())
    {
        let text = hit.snippet.replace(['\r', '\n', '\t'], " ");
        let range = (hit.range.start < hit.range.end
            && hit.range.end <= text.len()
            && text.is_char_boundary(hit.range.start)
            && text.is_char_boundary(hit.range.end))
        .then(|| hit.range.clone());
        return (text, range);
    }
    if row.display_title.is_empty() {
        (
            strings
                .mode_label(row.summary.mode, row.summary.kind)
                .to_owned(),
            None,
        )
    } else {
        (row.display_title.clone(), None)
    }
}

fn row_title_view(text: &str, highlight: Option<std::ops::Range<usize>>, s: f64) -> View {
    let font = 14.0 * s;
    let max_width = ((PANEL_WIDTH - 176.0) * s).max(80.0);
    let budget = (max_width - font * 0.85).max(40.0);
    let measure = |ch: char| {
        if ch.is_ascii() {
            font * 0.64
        } else {
            font * 1.08
        }
    };
    // If the highlighted match starts past the visible budget, trim leading
    // context with an ellipsis so the match itself remains visible.
    let mut lead_start = 0usize;
    if let Some(range) = highlight.as_ref()
        && range.start < range.end
        && range.end <= text.len()
        && text.is_char_boundary(range.start)
    {
        let width_to_end: f64 = text[..range.end].chars().map(measure).sum();
        if width_to_end > budget {
            let lead_budget = (budget * 0.35).max(font * 2.0);
            let mut acc = 0.0;
            for (offset, ch) in text[..range.start].char_indices().rev() {
                acc += measure(ch);
                if acc > lead_budget {
                    break;
                }
                lead_start = offset;
            }
        }
    }
    let slice = &text[lead_start..];
    let prefix = if lead_start > 0 { "…" } else { "" };
    let available = (budget - if lead_start > 0 { font * 0.85 } else { 0.0 }).max(40.0);
    let mut cut = slice.len();
    let mut used = 0.0;
    let mut truncated = false;
    for (offset, ch) in slice.char_indices() {
        let width = measure(ch);
        if used + width > available {
            cut = offset;
            truncated = true;
            break;
        }
        used += width;
    }
    let (display, highlight) = if lead_start > 0 || truncated {
        let mut display = String::with_capacity(prefix.len() + cut + 3);
        display.push_str(prefix);
        display.push_str(&slice[..cut]);
        if truncated {
            display.push('…');
        }
        let shift = prefix.len();
        let range = highlight.and_then(|range| {
            let start = range.start.saturating_sub(lead_start).min(cut);
            let end = range.end.saturating_sub(lead_start).min(cut);
            let start = if slice.is_char_boundary(start) {
                start + shift
            } else {
                cut + shift
            };
            let end = if slice.is_char_boundary(end) {
                end + shift
            } else {
                cut + shift
            };
            (start < end).then_some(start..end)
        });
        (display, range)
    } else {
        (text.to_owned(), highlight)
    };
    let Some(range) = highlight.filter(|range| {
        range.start < range.end
            && range.end <= display.len()
            && display.is_char_boundary(range.start)
            && display.is_char_boundary(range.end)
    }) else {
        return TextBlock::new()
            .text(display)
            .font_size(font)
            .font_weight(FontWeight::SEMI_BOLD)
            .text_wrapping(TextWrapping::NoWrap)
            .text_trimming(TextTrimming::CharacterEllipsis)
            .ui_font()
            .into();
    };
    let mut segments: Vec<View> = Vec::with_capacity(3);
    let mut push = |text: &str, matched: bool| {
        if text.is_empty() {
            return;
        }
        let mut label = TextBlock::new()
            .text(text)
            .font_size(font)
            .font_weight(FontWeight::SEMI_BOLD)
            .text_wrapping(TextWrapping::NoWrap)
            .ui_font();
        if matched {
            label = label.foreground(ThemeBrush::AccentText);
        }
        segments.push(label.into());
    };
    push(&display[..range.start], false);
    push(&display[range.start..range.end], true);
    push(&display[range.end..], false);
    StackPanel::new()
        .orientation(Orientation::Horizontal)
        .spacing(0.0)
        .children(segments)
        .into()
}

fn shortcut_help(strings: Strings, shortcuts: &ShortcutSettings) -> View {
    let mut lines = vec![strings.t("全局快捷键", "Global shortcuts").to_owned()];
    for action in Shortcut::ALL {
        lines.push(format!(
            "{}    {}",
            strings.shortcut_value(shortcuts, action),
            strings.shortcut_label(action)
        ));
    }
    lines.push(String::new());
    lines.push(strings.t("历史面板", "History panel").to_owned());
    for (key, label) in [
        ("↑ ↓", strings.t("切换记录", "Navigate entries")),
        ("Enter", strings.paste()),
        ("Shift+Enter", strings.paste_plain()),
        (
            "Ctrl+1…9 / 0",
            strings.t("粘贴第 1 至 10 条", "Paste entry 1 through 10"),
        ),
        (
            "Ctrl+Shift+1…9 / 0",
            strings.t("按编号粘贴纯文本", "Paste plain text by number"),
        ),
        ("Ctrl+Y / Ctrl+Space", strings.preview()),
        ("Ctrl+F", strings.filters()),
        ("Ctrl+M", strings.t("勾选或取消当前项", "Toggle selection")),
        (
            "Enter / Ctrl+Enter",
            strings.t(
                "多选时合并或逐项粘贴",
                "Merge or paste multiple entries in sequence",
            ),
        ),
        (
            "Ctrl+K",
            strings.t("操作菜单，多选时合并", "Actions or merge multiple entries"),
        ),
        (
            "Shift+Delete",
            strings.t("在列表中删除记录", "Delete an entry in the list"),
        ),
        ("Ctrl+,", strings.settings()),
        ("Esc", strings.t("返回或关闭", "Go back or close")),
    ] {
        lines.push(format!("{key}    {label}"));
    }
    TextBlock::new()
        .text(lines.join("\n"))
        .text_wrapping(TextWrapping::Wrap)
        .ui_font()
        .into()
}

fn build_actions_menu(
    row: Option<&RowModel>,
    index: Option<usize>,
    checked: bool,
    hide_previews: bool,
    strings: Strings,
    on_click: Callback<Key>,
) -> Menu {
    let mut items = Vec::new();
    if let Some((row, index)) = row.zip(index) {
        items = entry_actions(row, index, checked, strings);
        items.push(MenuItem::separator("a:panel"));
    }
    let previews = if hide_previews {
        strings.t("显示预览", "Show previews")
    } else {
        strings.t("隐藏预览", "Hide previews")
    };
    items.push(MenuItem::item("toggle_previews", previews));
    items.push(MenuItem::item("shortcut_help", strings.shortcut_help()));
    Menu::new(items, on_click)
}

fn entry_actions(row: &RowModel, index: usize, checked: bool, strings: Strings) -> Vec<MenuItem> {
    // Compose validates transposition against the full text loaded by ID.
    let enabled = row.can_extract_text();
    let mut transforms = Vec::new();
    for (transform_index, transform) in Transform::ALL.iter().enumerate() {
        let key = format!("a:{index}:transform:{transform_index}");
        let label = transform.label(strings.zh());
        transforms.push(if enabled {
            MenuItem::item(key, label)
        } else {
            MenuItem::disabled(key, label)
        });
    }
    let mut items = vec![
        MenuItem::item(
            format!("a:{index}:multi"),
            if checked {
                strings.cancel_multi()
            } else {
                strings.select_multiple()
            },
        ),
        MenuItem::separator("a:sep1"),
        MenuItem::Submenu {
            key: format!("a:{index}:transform-root").into(),
            label: strings.transform_text().into(),
            items: Rc::new(transforms),
        },
        MenuItem::separator("a:sep2"),
    ];
    items.extend(ocr_action(row, index, strings));
    if row.summary.source_app.is_some() {
        items.push(MenuItem::item(
            format!("a:{index}:exclude"),
            strings.exclude_app(),
        ));
    }
    items.push(MenuItem::item(
        format!("a:{index}:details"),
        strings.entry_details(),
    ));
    items
}

fn ocr_action(row: &RowModel, index: usize, strings: Strings) -> Option<MenuItem> {
    (row.kind == crate::config::RowKind::Image).then(|| {
        MenuItem::item(
            format!("c:{index}:ocr"),
            strings.t("识别文字…", "Recognize Text…"),
        )
    })
}

fn build_row_menu(row: &RowModel, index: usize, strings: Strings, on_click: Callback<Key>) -> Menu {
    Menu::new(row_menu_items(row, index, strings), on_click)
}

fn row_menu_items(row: &RowModel, index: usize, strings: Strings) -> Vec<MenuItem> {
    let mut items = vec![
        MenuItem::item(format!("c:{index}:paste"), strings.paste()),
        if row.can_extract_text() {
            MenuItem::item(format!("c:{index}:plain"), strings.paste_plain())
        } else {
            MenuItem::disabled(format!("c:{index}:plain"), strings.paste_plain())
        },
        MenuItem::item(format!("c:{index}:copy"), strings.copy()),
    ];
    items.extend(ocr_action(row, index, strings));
    items.push(MenuItem::separator("c:sep1"));
    items.push(MenuItem::item(
        format!("c:{index}:delete"),
        strings.delete(),
    ));
    items.push(MenuItem::separator("c:sep2"));
    items.push(MenuItem::item(
        format!("c:{index}:actions"),
        strings.t("操作…", "Actions…"),
    ));
    items
}

fn source_item(name: &str, active: Option<&str>) -> MenuItem {
    if let Some(source) = active.filter(|source| filters::source_eq_folded(source, name)) {
        // Emit the active spelling as well, so reselecting removes that exact token.
        MenuItem::item(filters::source_token(source), format!("✓ {name}"))
    } else {
        MenuItem::item(filters::source_token(name), name)
    }
}

struct RowViewParams {
    thumbnail: Option<Arc<Thumbnail>>,
    shortcut: Option<usize>,
    target: RowTarget,
    checked: bool,
    multi_active: bool,
    focus: Rc<Cell<PanelFocus>>,
    title: String,
    highlight: Option<std::ops::Range<usize>>,
    hide_previews: bool,
    pointer: PointerState,
    hover_enabled: bool,
    hover_epoch: Rc<Cell<u64>>,
    on_hover: Callback<PanelEvent>,
    scale: f64,
    strings: Strings,
}

fn row_view(
    row: &RowModel,
    params: RowViewParams,
    menu_click: Callback<Key>,
    context: &ViewContext<Panel>,
) -> View {
    let RowViewParams {
        thumbnail,
        shortcut,
        target,
        checked,
        multi_active,
        pointer,
        hover_enabled,
        hover_epoch,
        focus,
        title,
        highlight,
        hide_previews,
        on_hover,
        scale: s,
        strings,
    } = params;
    let index = target.index;
    let icon: View = match row.kind {
        crate::config::RowKind::Image => FontIcon::new()
            .glyph("\u{E91B}")
            .font_size(20.0 * s)
            .foreground(ThemeBrush::AccentText)
            .into(),
        crate::config::RowKind::Table => FontIcon::new()
            .glyph("\u{E80A}")
            .font_size(20.0 * s)
            .foreground(ThemeBrush::SystemSuccess)
            .into(),
        crate::config::RowKind::Rich => FontIcon::new()
            .glyph("\u{E8D2}")
            .font_size(20.0 * s)
            .foreground(ThemeBrush::SystemCaution)
            .into(),
        crate::config::RowKind::Text => FontIcon::new()
            .glyph("\u{E8C8}")
            .font_size(20.0 * s)
            .foreground(ThemeBrush::PrimaryText)
            .opacity(0.85)
            .into(),
    };
    let title_view = row_title_view(&title, highlight, s);
    let thumbnail = thumbnail.as_deref().filter(|_| !hide_previews);
    let mode = row.mode_label(strings);
    let mut meta = String::with_capacity(
        row.source_label.len() + row.time_label.len() + mode.len() + 24,
    );
    meta.push_str(&row.source_label);
    meta.push_str(" · ");
    meta.push_str(&row.time_label);
    meta.push_str(" · ");
    meta.push_str(&mode);
    if let Some(thumb) = thumbnail {
        use std::fmt::Write;
        let _ = write!(meta, " · {} × {}", thumb.width, thumb.height);
    }
    let description = if hide_previews {
        format!("{mode} · {}", row.source_label)
    } else {
        title
    };
    let selection_name = strings.select_entry(index + 1, &description);
    let shortcut_label = if multi_active {
        String::new()
    } else {
        shortcut
            .and_then(|number| strings.shortcut_number(number))
            .unwrap_or_default()
    };
    let shortcut = TextBlock::new()
        .text(shortcut_label)
        .font_size(12.0 * s)
        .foreground(ThemeBrush::PrimaryText)
        .opacity(0.65)
        .text_wrapping(TextWrapping::NoWrap)
        .ui_font();
    let text = StackPanel::new()
        .vertical_alignment(VerticalAlignment::Center)
        .spacing(2.0 * s)
        .children((
            title_view,
            TextBlock::new()
                .text(meta)
                .font_size(12.0 * s)
                .foreground(ThemeBrush::PrimaryText)
                .opacity(0.65)
                .text_wrapping(TextWrapping::NoWrap)
                .text_trimming(TextTrimming::CharacterEllipsis)
                .ui_font(),
        ));
    let leading: View = if let Some(thumbnail) = thumbnail {
        Image::new()
            .automation_name(strings.t("图片缩略图", "Image thumbnail"))
            .source_data(thumbnail.encoded.clone())
            .stretch(Stretch::Uniform)
            .into()
    } else {
        icon
    };
    let checkbox = CheckBox::new()
        .automation_name(selection_name)
        .is_checked(checked)
        .on_click(context.message(PanelMessage::Emit(PanelEvent::Toggle(target))))
        .min_width(0.0)
        .width(28.0 * s)
        .min_height(0.0)
        .height(28.0 * s)
        .vertical_alignment(VerticalAlignment::Center);
    let row_grid = Grid::new()
        .columns([
            GridLength::Auto,
            GridLength::Auto,
            GridLength::STAR,
            GridLength::Auto,
        ])
        .children((
            focus_region(checkbox, &focus, PanelFocus::Checkbox(target.row_id)).grid_column(0),
            Border::new()
                .width(32.0 * s)
                .height(32.0 * s)
                .corner_radius(CornerRadius::uniform(8.0 * s))
                .background(ThemeBrush::CardBackground)
                .border_brush(ThemeBrush::CardStroke)
                .border_thickness(Thickness::uniform(1.0))
                .content(leading)
                .vertical_alignment(VerticalAlignment::Center)
                .margin(Thickness {
                    left: 6.0 * s,
                    top: 0.0,
                    right: 0.0,
                    bottom: 0.0,
                })
                .grid_column(1),
            text.grid_column(2).margin(Thickness {
                left: 12.0 * s,
                top: 0.0,
                right: 12.0 * s,
                bottom: 0.0,
            }),
            shortcut
                .grid_column(3)
                .vertical_alignment(VerticalAlignment::Center)
                .margin(Thickness {
                    left: 0.0,
                    top: 0.0,
                    right: 0.0,
                    bottom: 0.0,
                }),
        ));
    // Let the native ListViewItem own hover, focus and selected visuals; its
    // built-in Fluent state styling avoids a duplicate accent bar.
    let row_menu = build_row_menu(row, index, strings, menu_click);
    let enter = on_hover.clone();
    let pointed = pointer.clone();
    let hover = RoutedCallback::new(move |event: PointerEventInfo| {
        if hover_enabled
            && panel_keys::current(target.panel_generation)
            && pointed.enter(target, hover_epoch.get())
        {
            enter.call(PanelEvent::RowHover(target, event.window_y - event.y));
        }
        false
    });
    Border::new()
        .height(ROW_HEIGHT * s)
        .padding(Thickness {
            left: 8.0 * s,
            top: 8.0 * s,
            right: 12.0 * s,
            bottom: 8.0 * s,
        })
        .corner_radius(CornerRadius::uniform(6.0 * s))
        .background(Color::transparent())
        .content(row_grid)
        .on_pointer_entered(hover.clone())
        .on_pointer_moved(hover)
        .on_pointer_exited(RoutedCallback::new(move |_: PointerEventInfo| {
            pointer.leave(target);
            if hover_enabled && panel_keys::current(target.panel_generation) {
                on_hover.call(PanelEvent::RowLeave(target));
            }
            false
        }))
        .on_pointer_pressed(context.callback(move |event: PointerEventInfo| {
            if event.is_right_button_pressed {
                PanelMessage::Emit(PanelEvent::RowContext(target))
            } else {
                PanelMessage::Noop
            }
        }))
        .on_double_tapped(
            context.callback(move |_| PanelMessage::Emit(PanelEvent::Paste(target, false))),
        )
        .menu(row_menu)
}

fn filter_control(label: &str, s: f64) -> Button {
    Button::new()
        .style(ButtonStyle::Subtle)
        .min_width(0.0)
        .min_height(0.0)
        .height(32.0 * s)
        .padding(Thickness {
            left: 4.0 * s,
            top: 0.0,
            right: 4.0 * s,
            bottom: 0.0,
        })
        .content(panel_label(label, 13.0 * s))
}

fn filter_button(
    label: &str,
    token: &'static str,
    s: f64,
    context: &mut ViewContext<Panel>,
) -> Button {
    filter_control(label, s)
        .on_click(context.message(PanelMessage::Emit(PanelEvent::SetFilter(token.to_owned()))))
}

fn panel_label(text: impl AsRef<str>, size: f64) -> TextBlock {
    font::label(text).font_size(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel_input() -> PanelInput {
        PanelInput {
            generation: 1,
            rows: Rc::new(Vec::new()),
            sources: Rc::default(),
            thumbnails: Rc::default(),
            numbered_ids: Vec::new(),
            list_generation: 2,
            checked_generation: 3,
            checked_ids: Arc::default(),
            batch_feedback: None,
            literal_search: false,
            filters: Filters::default(),
            filters_open: false,
            hide_previews: false,
            can_undo: false,
            shortcuts: ShortcutSettings::default(),
            quicklook_open: false,
            selected: None,
            query: String::new(),
            status: None,
            search_failure: None,
            searching: false,
            height: 1.0,
            width: 1.0,
            scale: 1.0,
            focus_serial: 0,
            navigation_serial: 0,
            actions_serial: 0,
            visual_epoch: 0,
            hover_epoch: Rc::new(Cell::new(0)),
            details: None,
            position: ScreenPoint::new(0, 0),
            strings: Strings::new(false),
            on_event: Callback::new(|_| ()),
            hwnd: Rc::new(Cell::new(0)),
        }
    }

    #[test]
    fn panel_input_compares_hover_epoch_and_shared_collections_by_pointer() {
        let input = panel_input();
        assert!(input == input.clone());
        let hovered = input.clone();
        hovered.hover_epoch.set(1);
        assert!(input == hovered);
        let mut replaced_epoch = input.clone();
        replaced_epoch.hover_epoch = Rc::new(Cell::new(1));
        assert!(!(input == replaced_epoch));
        let mut rows = input.clone();
        rows.rows = Rc::new(Vec::new());
        assert!(!(input == rows));
        let mut navigated = input.clone();
        navigated.navigation_serial = 1;
        assert!(!(input == navigated));
        let mut sources = input.clone();
        sources.sources = Rc::new(vec!["Google Chrome".into()]);
        assert!(!(input == sources));
        let mut thumbnails = input.clone();
        thumbnails.thumbnails = Rc::default();
        assert!(!(input == thumbnails));
    }

    #[test]
    fn hover_is_synchronous_without_selection_and_resets_on_leave_or_scroll() {
        let state = PointerState::default();
        let target = RowTarget {
            panel_generation: 1,
            list_generation: 2,
            row_id: 55,
            index: 3,
        };
        let pointed = || match state.quicklook(1, 2) {
            PanelEvent::QuickLookHover {
                sync_pointed_row_id,
                ..
            } => sync_pointed_row_id,
            _ => unreachable!(),
        };
        assert!(state.enter(target, 0));
        assert!(!state.enter(target, 0));
        assert!(state.enter(target, 1));
        assert_eq!(pointed(), Some(55));
        assert!(!state.enter(target, 1));
        state.leave(RowTarget {
            row_id: 23,
            ..target
        });
        assert_eq!(pointed(), Some(55));
        assert!(matches!(
            state.quicklook(1, 3),
            PanelEvent::QuickLookHover {
                sync_pointed_row_id: None,
                ..
            }
        ));
        state.scroll();
        assert_eq!(pointed(), None);
        assert!(state.enter(target, 1));
        state.leave(target);
        assert_eq!(pointed(), None);
    }

    #[test]
    fn committed_keys_and_retry_follow_the_displayed_search() {
        let mut input = panel_input();
        input.rows = Rc::new(vec![text_row()]);
        input.selected = Some(0);
        input.numbered_ids = vec![1];
        let committed = input.key_snapshot();
        assert!(committed.rows_ready);
        assert_eq!(committed.selected_id, Some(1));
        input.searching = true;
        assert!(!input.key_snapshot().rows_ready);
        input.searching = false;
        input.search_failure = Some(SearchFailure::LiteralMigration);
        assert!(!input.key_snapshot().rows_ready);
        assert!(matches!(
            SearchFailure::LiteralMigration.retry(),
            PanelEvent::SetLiteralSearch(true)
        ));
        assert!(matches!(
            SearchFailure::Search.retry(),
            PanelEvent::RetrySearch
        ));
        input.search_failure = None;
        input.list_generation += 1;
        input.numbered_ids = vec![2];
        assert_eq!(committed.numbered_ids[0], Some(1));
        assert_eq!(input.key_snapshot().numbered_ids[0], Some(2));
    }

    #[test]
    fn ctrl_enter_precedes_checkbox_activation_and_filters_block_ctrl_delete() {
        let mut event = KeyEventInfo {
            key: VirtualKey::ENTER,
            original_key: VirtualKey::ENTER,
            modifiers: InputModifiers::CONTROL,
            status: PhysicalKeyStatus::default(),
        };
        assert!(sequence_key(event, 2));
        assert!(!sequence_key(event, 1));
        event.modifiers = InputModifiers::NONE;
        assert!(!sequence_key(event, 2));
        event.key = VirtualKey::DELETE;
        event.modifiers = InputModifiers::CONTROL;
        let (_, filters) = Filters::parse_query("#text");
        assert!(!delete_key(
            PanelFocus::List,
            event,
            !filters::has_active_query_or_filters("", &filters)
        ));
        assert!(delete_key(PanelFocus::List, event, true));
    }

    #[test]
    fn shift_delete_cuts_in_search_and_only_deletes_once_in_the_list() {
        let mut event = KeyEventInfo {
            key: VirtualKey::DELETE,
            original_key: VirtualKey::DELETE,
            modifiers: InputModifiers::SHIFT,
            status: PhysicalKeyStatus {
                repeat_count: 1,
                ..Default::default()
            },
        };
        assert!(!delete_key(PanelFocus::Search, event, false));
        assert!(!delete_key(PanelFocus::Search, event, true));
        assert!(!delete_key(PanelFocus::Button, event, true));
        assert!(delete_key(PanelFocus::List, event, false) && first_press(event));
        event.status.was_down = true;
        assert!(!first_press(event));
        event.status.was_down = false;
        event.status.repeat_count = 2;
        assert!(!first_press(event));
    }

    fn text_row() -> RowModel {
        RowModel {
            summary: clipmini::EntrySummary {
                id: 1,
                created_at: 0,
                source_app: None,
                kind: clipmini::EntryKind::Text,
                mode: clipmini::SaveMode::Standard,
                summary: "private".into(),
                size_bytes: 7,
                has_text: true,
            },
            display_title: "private".into(),
            hit: Some(clipmini::history::SearchHit {
                snippet: "match".into(),
                range: 0..5,
                source: false,
            }),
            source_label: String::new(),
            time_label: String::new(),
            kind: crate::config::RowKind::Text,
        }
    }

    #[test]
    fn pure_rtf_enables_transform_and_plain_paste_but_images_do_not() {
        let strings = Strings::new(false);
        let mut row = text_row();
        row.summary.has_text = false;
        row.summary.kind = clipmini::EntryKind::RichText;
        for (kind, allowed) in [
            (crate::config::RowKind::Rich, true),
            (crate::config::RowKind::Image, false),
        ] {
            row.kind = kind;
            assert_eq!(row.can_extract_text(), allowed);
            let actions = entry_actions(&row, 4, false, strings);
            let MenuItem::Submenu { items, .. } = &actions[2] else {
                panic!("missing transforms")
            };
            assert!(
                !items.is_empty()
                    && items.iter().all(
                        |item| matches!(item, MenuItem::Item { enabled, .. } if *enabled == allowed)
                    )
            );
            assert!(matches!(&row_menu_items(&row, 4, strings)[1],
                MenuItem::Item { enabled, key, .. } if *enabled == allowed && key.as_str() == Some("c:4:plain")));
        }
    }

    #[test]
    fn stable_keys_and_row_targets_reject_recycled_positions() {
        let mut rows = [text_row(), text_row()];
        rows[1].summary.id = 83;
        let key = rows[1].list_key();
        assert_eq!(key, Key::from(83u64));
        let event = PanelEvent::Delete(RowTarget {
            panel_generation: 4,
            list_generation: 5,
            row_id: 83,
            index: 1,
        });
        assert!(event.is_current(4, 5, &rows, 0, &[]));
        assert!(!event.is_current(4, 6, &rows, 0, &[]));
        assert!(!event.is_current(5, 5, &rows, 0, &[]));
        rows.swap(0, 1);
        assert_eq!(key, rows[0].list_key());
        assert!(!event.is_current(4, 5, &rows, 0, &[]));
    }

    #[test]
    fn selection_snapshot_survives_search_but_rejects_changes_to_membership_or_order() {
        let mut input = panel_input();
        input.checked_ids = Arc::from([8, 4, 1]);
        input.status = Some(input.strings.searching().into());
        input.batch_feedback = Some(input.strings.merge_too_few().into());
        let event = PanelEvent::Compose(input.batch());
        let (status, count, feedback) = input.footer_lines(1);
        assert_eq!(status, input.strings.searching());
        assert_eq!(count.as_deref(), Some("3 selected (2 hidden)"));
        assert_eq!(feedback, Some(input.strings.merge_too_few()));
        assert!(event.is_current(1, 77, &[], 3, &[8, 4, 1]));
        assert!(!event.is_current(1, 77, &[], 4, &[8, 4, 1]));
        assert!(!event.is_current(1, 77, &[], 3, &[4, 8, 1]));
        assert!(!event.is_current(1, 77, &[], 3, &[8, 4]));
    }

    #[test]
    fn literal_search_allows_leading_and_repeated_spaces() {
        for empty in [true, false] {
            for open in [true, false] {
                assert!(!space_previews(
                    PanelFocus::Search,
                    true,
                    empty,
                    false,
                    open
                ));
                assert!(space_previews(PanelFocus::Search, true, empty, true, open));
            }
        }
        assert!(space_previews(PanelFocus::List, true, true, false, false));
        assert!(space_previews(
            PanelFocus::Search,
            false,
            true,
            false,
            false
        ));
    }

    #[test]
    fn active_source_highlight_and_toggle_use_the_same_unicode_fold() {
        for (shown, active) in [
            ("Éditeur Pro", "éditeur pro"),
            ("Straße", "STRASSE"),
            ("İ", "i\u{307}"),
        ] {
            let token = filters::source_token(active);
            assert_eq!(
                source_item(shown, Some(active)),
                MenuItem::item(token.clone(), format!("✓ {shown}"))
            );
            assert_eq!(
                filters::apply_filter(&token, &token, &[shown.to_owned()]),
                ""
            );
            assert_eq!(
                source_item(shown, Some("Other")),
                MenuItem::item(filters::source_token(shown), shown)
            );
        }
    }

    #[test]
    fn actions_offer_ocr_only_for_images_with_the_row_menu_key() {
        let strings = Strings::new(false);
        let mut row = text_row();
        let action = MenuItem::item("c:3:ocr", "Recognize Text…");
        assert!(!entry_actions(&row, 3, false, strings).contains(&action));
        row.kind = crate::config::RowKind::Image;
        row.summary.kind = clipmini::EntryKind::Image;
        row.summary.has_text = false;
        assert!(entry_actions(&row, 3, false, strings).contains(&action));
    }

    #[test]
    fn hidden_title_replaces_both_search_hits_and_summaries() {
        let strings = Strings::new(false);
        let mut row = text_row();
        assert_eq!(
            row_title(&row, strings, false),
            ("match".into(), Some(0..5))
        );
        assert_eq!(
            row_title(&row, strings, true),
            ("Preview hidden".into(), None)
        );
        row.hit = None;
        assert_eq!(
            row_title(&row, strings, true),
            ("Preview hidden".into(), None)
        );
    }

    #[test]
    fn normalize_single_line_collapses_whitespace_and_uses_first_line() {
        assert_eq!(
            crate::config::normalize_single_line("  hello\t\t world  \nsecond line"),
            "hello world"
        );
        assert_eq!(crate::config::normalize_single_line("  \r\n  "), "");
    }
}
