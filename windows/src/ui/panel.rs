//! History panel.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use clipmini::transform::Transform;
use windows_reactor::*;

use crate::config::{
    DRAG_HANDLE_HEIGHT, FILTER_HEIGHT, FOOTER_BUTTON_HEIGHT, FOOTER_HEIGHT, LIST_VERTICAL_INSET,
    PANEL_BORDER, PANEL_CORNER_RADIUS, PANEL_HORIZONTAL_INSET, PANEL_WIDTH, ROW_HEIGHT, RowModel,
    SEARCH_BOX_HEIGHT, Shortcut, ShortcutSettings, Thumbnail,
};
use crate::platform::panel_keys;
use crate::ui::font::{self, WithUiFont};
use crate::ui::strings::Strings;

#[derive(Clone)]
pub enum PanelEvent {
    Viewport(usize),
    Query(String),
    RetrySearch,
    Select(usize),
    Navigate(usize),
    Paste(usize, bool),
    Escape,
    Settings,
    Filters,
    Action(String),
    QuickLook(usize),
    QuickLookHover(usize),
    Delete(usize),
    Toggle(usize),
    ToggleFilters,
    SetFilter(String),
    Sequence,
    Compose,
    ClearSelection,
    CloseHover,
    RowContext(usize),
    RowHover(usize, f64),
    RowLeave(usize),
    OpenActions,
    CloseDetails,
}

#[derive(Clone)]
pub struct PanelInput {
    pub generation: u64,
    pub rows: Rc<Vec<RowModel>>,
    pub sources: Rc<Vec<String>>,
    pub thumbnails: Rc<std::collections::HashMap<i64, Rc<Thumbnail>>>,
    pub numbered_ids: Vec<i64>,
    pub checked: Rc<std::collections::HashSet<i64>>,
    pub filters_open: bool,
    pub hide_previews: bool,
    pub can_undo: bool,
    pub shortcuts: ShortcutSettings,
    pub quicklook_open: bool,
    pub selected: Option<usize>,
    pub query: String,
    pub status: Option<String>,
    pub search_failed: bool,
    pub height: f64,
    pub width: f64,
    pub scale: f64,
    pub focus_serial: u64,
    pub navigation_serial: u64,
    pub actions_serial: u64,
    pub visual_epoch: u64,
    pub hover_epoch: u64,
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
            && self.checked == other.checked
            && self.filters_open == other.filters_open
            && self.hide_previews == other.hide_previews
            && self.can_undo == other.can_undo
            && self.shortcuts == other.shortcuts
            && self.quicklook_open == other.quicklook_open
            && self.selected == other.selected
            && self.query == other.query
            && self.status == other.status
            && self.search_failed == other.search_failed
            && self.height == other.height
            && self.width == other.width
            && self.scale == other.scale
            && self.focus_serial == other.focus_serial
            && self.navigation_serial == other.navigation_serial
            && self.actions_serial == other.actions_serial
            && self.visual_epoch == other.visual_epoch
            && Rc::ptr_eq(&self.thumbnails, &other.thumbnails)
            && self.hover_epoch == other.hover_epoch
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
    Checkbox(usize),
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

fn delete_key(focus: PanelFocus, event: KeyEventInfo, query_empty: bool) -> bool {
    focus == PanelFocus::List
        && event.key == VirtualKey::DELETE
        && (event.modifiers == InputModifiers::SHIFT
            || (event.modifiers == InputModifiers::CONTROL && query_empty))
}

fn first_press(event: KeyEventInfo) -> bool {
    !event.status.is_released && !event.status.was_down && event.status.repeat_count <= 1
}

pub struct Panel {
    search_ref: ElementRef<TextBox>,
    list_ref: ElementRef<ListView>,
    actions_ref: ElementRef<Button>,
    hwnd: Rc<std::cell::Cell<isize>>,
    focus_attempts: u8,
    focus: Rc<Cell<PanelFocus>>,
    help_open: bool,
}

#[derive(Clone)]
pub enum PanelMessage {
    Select(Option<usize>),
    Paste(usize, bool),
    QuickLook(usize),
    Action(String),
    CloseHover,
    RowContext(usize),
    CloseDetails,
    Noop,
    Ready(u64, isize),
    Focus(u64),
    Toggle(usize),
    ToggleFilters,
    SetFilter(String),
    Sequence,
    Compose,
    ClearSelection,
}

impl Panel {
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
            search_ref: ElementRef::new(),
            list_ref: ElementRef::new(),
            actions_ref: ElementRef::new(),
            hwnd,
            focus_attempts: 0,
            focus: Rc::new(Cell::new(PanelFocus::Search)),
            help_open: false,
        }
    }

    fn input_changed(&mut self, input: &Self::Input, context: &ComponentContext<Self>) {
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
            PanelMessage::Select(index) => {
                if let Some(index) = index {
                    input.on_event.call(PanelEvent::Select(index));
                }
            }
            PanelMessage::Action(key) if key == "shortcut_help" => {
                input.on_event.call(PanelEvent::CloseHover);
                self.help_open = true;
                panel_keys::set_details(true);
            }
            PanelMessage::Action(key) => input.on_event.call(PanelEvent::Action(key)),
            PanelMessage::CloseHover => input.on_event.call(PanelEvent::CloseHover),
            PanelMessage::RowContext(index) => input.on_event.call(PanelEvent::RowContext(index)),
            PanelMessage::CloseDetails if self.help_open => {
                self.help_open = false;
                panel_keys::set_details(input.details.is_some());
                let _ = self.search_ref.request_focus();
            }
            PanelMessage::CloseDetails => input.on_event.call(PanelEvent::CloseDetails),
            PanelMessage::Paste(index, plain) => {
                input.on_event.call(PanelEvent::Paste(index, plain))
            }
            PanelMessage::QuickLook(index) => input.on_event.call(PanelEvent::QuickLook(index)),
            PanelMessage::Toggle(index) => input.on_event.call(PanelEvent::Toggle(index)),
            PanelMessage::ToggleFilters => input.on_event.call(PanelEvent::ToggleFilters),
            PanelMessage::SetFilter(filter) => input.on_event.call(PanelEvent::SetFilter(filter)),
            PanelMessage::Sequence => input.on_event.call(PanelEvent::Sequence),
            PanelMessage::Compose => input.on_event.call(PanelEvent::Compose),
            PanelMessage::ClearSelection => input.on_event.call(PanelEvent::ClearSelection),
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
                crate::platform::process::hide_from_taskbar(self.hwnd.get());
                let _ = self.search_ref.request_focus();
                self.focus_attempts = 1;
                let _ = context.set_timeout(
                    std::time::Duration::from_millis(25),
                    PanelMessage::Focus(generation),
                );
            }
            PanelMessage::Focus(generation) => {
                if self.focus.get() != PanelFocus::Search || !panel_keys::can_focus(generation) {
                    return;
                }
                crate::platform::process::hide_from_taskbar(self.hwnd.get());
                let _ = self.search_ref.request_focus();
                self.focus_attempts = self.focus_attempts.saturating_add(1);
                if self.focus_attempts < 3 {
                    let _ = context.set_timeout(
                        std::time::Duration::from_millis(25),
                        PanelMessage::Focus(generation),
                    );
                }
            }
        }
    }

    fn view(&self, input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        let strings = input.strings;
        let s = input.scale;
        let rows = input.rows.clone();
        let on_event = input.on_event.clone();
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
        let checked = input.checked.clone();
        let row_count = rows.len();
        let panel_hwnd = Rc::clone(&self.hwnd);
        let key_handler = {
            let on_event = on_event.clone();
            let details = input.details.is_some() || self.help_open;
            let focus = Rc::clone(&self.focus);
            let query_empty = input.query.trim().is_empty();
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
                let focused = focus.get();
                if matches!(focused, PanelFocus::Button | PanelFocus::Checkbox(_))
                    && matches!(
                        event.key,
                        VirtualKey::ENTER | VirtualKey::SPACE | VirtualKey::UP | VirtualKey::DOWN
                    )
                {
                    if let PanelFocus::Checkbox(index) = focused
                        && event.key == VirtualKey::ENTER
                    {
                        if first_press(event) && panel_keys::can_use_rows() {
                            on_event.call(PanelEvent::Toggle(index));
                        }
                        return true;
                    }
                    return false;
                }
                if event.key == VirtualKey::ESCAPE {
                    on_event.call(PanelEvent::Escape);
                    return true;
                }
                if event.modifiers.contains(InputModifiers::ALT)
                    || event.modifiers.contains(InputModifiers::WINDOWS)
                {
                    return false;
                }
                if event.key == VirtualKey::ENTER {
                    if !panel_keys::can_use_rows() {
                        return true;
                    }
                    if shift {
                        if let Some(index) = selected {
                            on_event.call(PanelEvent::Paste(index, true));
                        }
                    } else if ctrl {
                        if multi_count >= 2 {
                            on_event.call(PanelEvent::Sequence);
                        } else if let Some(index) = selected {
                            on_event.call(PanelEvent::Paste(index, false));
                        }
                    } else if multi_count >= 2 {
                        on_event.call(PanelEvent::Compose);
                    } else if let Some(index) = selected {
                        on_event.call(PanelEvent::Paste(index, false));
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
                        on_event.call(PanelEvent::Navigate(next));
                    }
                    return true;
                }
                if delete_key(focused, event, query_empty) {
                    if first_press(event)
                        && panel_keys::can_use_rows()
                        && let Some(index) = selected
                    {
                        on_event.call(PanelEvent::Delete(index));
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
                        if multi_count == 0
                            && panel_keys::can_use_rows()
                            && let Some(index) = crate::digit_row(
                                number,
                                &numbered_ids,
                                displayed_rows.iter().map(|row| row.summary.id),
                            )
                        {
                            on_event.call(PanelEvent::Paste(index, shift));
                        }
                        return true;
                    }
                    match event.key {
                        VirtualKey::M => {
                            if first_press(event)
                                && panel_keys::can_use_rows()
                                && let Some(index) = selected
                            {
                                on_event.call(PanelEvent::Toggle(index));
                            }
                            return true;
                        }
                        VirtualKey::F => {
                            on_event.call(PanelEvent::Filters);
                            return true;
                        }
                        VirtualKey::K => {
                            on_event.call(PanelEvent::OpenActions);
                            return true;
                        }
                        VirtualKey::Y => {
                            if let Some(index) = selected {
                                on_event.call(PanelEvent::QuickLook(index));
                            }
                            return true;
                        }
                        key if key.0 == 0xBC => {
                            on_event.call(PanelEvent::Settings);
                            return true;
                        }
                        _ => {}
                    }
                }
                if (ctrl || query_empty || quicklook_open) && event.key == VirtualKey::SPACE {
                    if let Some(index) = selected {
                        on_event.call(PanelEvent::QuickLookHover(index));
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
            .on_click(context.message(PanelMessage::ToggleFilters));
        let mut search_actions: Vec<View> = vec![filter.into()];
        if input.can_undo {
            let undo = input.on_event.clone();
            search_actions.push(
                Button::new()
                    .min_height(0.0)
                    .height(SEARCH_BOX_HEIGHT * s)
                    .content(panel_label(strings.t("撤销删除", "Undo delete"), 14.0 * s))
                    .on_click(Callback::new(move |_| {
                        undo.call(PanelEvent::Action("undo_delete".into()));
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
            let sources = input.sources.iter().map(|name| {
                MenuItem::item(crate::core::filters::source_token(name), name.as_str())
            });
            let source_filter = filter_control(strings.t("来源 ▾", "Source ▾"), s)
                .automation_name(strings.t("筛选来源", "Filter by source"))
                .is_enabled(!input.sources.is_empty())
                .menu(Menu::new(
                    sources,
                    context.callback(|key: Key| {
                        key.as_str().map_or(PanelMessage::Noop, |token| {
                            PanelMessage::SetFilter(token.to_owned())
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
        let menu_click: Callback<Key> = context
            .callback(|key: Key| PanelMessage::Action(key.as_str().unwrap_or_default().to_owned()));
        let multi_active = !checked.is_empty();
        // Deliver pointer changes directly to the root. A panel message would
        // rebuild every list item on each row crossing.
        let hover_enabled = !input.hide_previews && !self.help_open && input.details.is_none();
        let on_hover = hover_events(input.on_event.clone(), hover_enabled);
        let on_hover = Callback::new(move |event| {
            if panel_keys::current(generation) {
                on_hover.call(event);
            }
        });
        let items: Vec<DataItem> = rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let (title, highlight) = row_title(row, strings, input.hide_previews);
                let thumbnail = input.thumbnails.get(&row.summary.id).cloned();
                DataItem::new(index.to_string(), &title).content(row_view(
                    row,
                    RowViewParams {
                        thumbnail,
                        shortcut: input
                            .numbered_ids
                            .iter()
                            .position(|&id| id == row.summary.id),
                        index,
                        checked: checked.contains(&row.summary.id),
                        multi_active,
                        focus: Rc::clone(&self.focus),
                        title,
                        highlight,
                        hide_previews: input.hide_previews,
                        on_hover: on_hover.clone(),
                        scale: s,
                        strings,
                    },
                    menu_click.clone(),
                    context,
                ))
            })
            .collect();
        let list = ListView::new()
            .element_ref(&self.list_ref)
            .items(items)
            .on_viewport(Callback::new(move |index| {
                on_hover.call(PanelEvent::Viewport(index));
            }))
            .selection_mode(ListViewSelectionMode::Single)
            .selected_index(selected)
            .on_selection_changed(context.callback(PanelMessage::Select))
            .margin(Thickness {
                left: 8.0 * s,
                top: 0.0,
                right: 8.0 * s,
                bottom: 0.0,
            });
        let footer_text = input.status.clone().unwrap_or_else(|| {
            strings
                .footer(input.query.trim().is_empty(), input.quicklook_open)
                .to_string()
        });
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
            menu_click.clone(),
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
            .on_click(context.message(PanelMessage::CloseHover))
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
            .on_click(context.callback(move |_| PanelMessage::QuickLook(selected.unwrap_or(0))))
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
                        .on_click(context.message(PanelMessage::Sequence))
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
                        .on_click(context.message(PanelMessage::Compose))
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
                        .on_click(context.message(PanelMessage::ClearSelection))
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
        let footer = Border::new()
            .height(FOOTER_HEIGHT * s)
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
            .content(
                Grid::new()
                    .columns([GridLength::STAR, GridLength::Auto])
                    .children((
                        footer_text.grid_column(0),
                        Grid::new()
                            .children((footer_actions,))
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(1),
                    )),
            );
        let empty_text = if input.query.trim().is_empty() {
            strings.empty_history()
        } else {
            strings.no_search_matches()
        };
        let body: View = if rows.is_empty() && input.search_failed {
            let retry = input.on_event.clone();
            let failure = StackPanel::new()
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center)
                .spacing(8.0 * s)
                .children((
                    TextBlock::new()
                        .text(strings.search_failed())
                        .font_size(13.0 * s)
                        .foreground(ThemeBrush::SystemCritical)
                        .ui_font(),
                    Button::new()
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .content(font::label(strings.retry()))
                        .on_click(Callback::new(move |()| retry.call(PanelEvent::RetrySearch))),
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
            list.into()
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
    let raw = row.summary.summary.trim();
    let line = raw.split_once(['\r', '\n']).map_or(raw, |(line, _)| line);
    let text = line.replace('\t', " ");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        (
            strings
                .mode_label(row.summary.mode, row.summary.kind)
                .to_owned(),
            None,
        )
    } else {
        (text, None)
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
    let enabled = row.has_text();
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
    let mut items = vec![
        MenuItem::item(format!("c:{index}:paste"), strings.paste()),
        if row.has_text() {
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
    Menu::new(items, on_click)
}

fn hover_events(on_event: Callback<PanelEvent>, enabled: bool) -> Callback<PanelEvent> {
    let pointed = Cell::new(None);
    Callback::new(move |event| {
        match event {
            // A scroll invalidates the row position even when its index stays the same.
            PanelEvent::Viewport(_) => pointed.set(None),
            PanelEvent::RowHover(index, _) => {
                if !enabled || pointed.replace(Some(index)) == Some(index) {
                    return;
                }
            }
            PanelEvent::RowLeave(index) if pointed.get() == Some(index) => pointed.set(None),
            _ => {}
        }
        on_event.call(event);
    })
}

struct RowViewParams {
    thumbnail: Option<Rc<Thumbnail>>,
    shortcut: Option<usize>,
    index: usize,
    checked: bool,
    multi_active: bool,
    focus: Rc<Cell<PanelFocus>>,
    title: String,
    highlight: Option<std::ops::Range<usize>>,
    hide_previews: bool,
    on_hover: Callback<PanelEvent>,
    scale: f64,
    strings: Strings,
}

fn row_view(
    row: &RowModel,
    params: RowViewParams,
    menu_click: Callback<Key>,
    context: &mut ViewContext<Panel>,
) -> View {
    let RowViewParams {
        thumbnail,
        shortcut,
        index,
        checked,
        multi_active,
        focus,
        title,
        highlight,
        hide_previews,
        on_hover,
        scale: s,
        strings,
    } = params;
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
    let size_suffix = thumbnail
        .map(|thumb| format!(" · {} × {}", thumb.width, thumb.height))
        .unwrap_or_default();
    let mode = row.mode_label(strings);
    let meta = format!(
        "{} · {} · {mode}{size_suffix}",
        row.source_label, row.time_label
    );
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
            .source_data(EncodedImage::new(thumbnail.png.as_slice()))
            .stretch(Stretch::Uniform)
            .into()
    } else {
        icon
    };
    let checkbox = CheckBox::new()
        .automation_name(selection_name)
        .is_checked(checked)
        .on_click(context.message(PanelMessage::Toggle(index)))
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
            focus_region(checkbox, &focus, PanelFocus::Checkbox(index)).grid_column(0),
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
    let hover = Callback::new(move |event: PointerEventInfo| {
        enter.call(PanelEvent::RowHover(index, event.window_y - event.y));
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
        .on_pointer_exited(Callback::new(move |_: PointerEventInfo| {
            on_hover.call(PanelEvent::RowLeave(index));
        }))
        .on_pointer_pressed(context.callback(move |event: PointerEventInfo| {
            if event.is_right_button_pressed {
                PanelMessage::RowContext(index)
            } else {
                PanelMessage::Noop
            }
        }))
        .on_double_tapped(context.callback(move |_| PanelMessage::Paste(index, false)))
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
    filter_control(label, s).on_click(context.message(PanelMessage::SetFilter(token.to_owned())))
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
            checked: Rc::default(),
            filters_open: false,
            hide_previews: false,
            can_undo: false,
            shortcuts: ShortcutSettings::default(),
            quicklook_open: false,
            selected: None,
            query: String::new(),
            status: None,
            search_failed: false,
            height: 1.0,
            width: 1.0,
            scale: 1.0,
            focus_serial: 0,
            navigation_serial: 0,
            actions_serial: 0,
            visual_epoch: 0,
            hover_epoch: 0,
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
        let mut hovered = input.clone();
        hovered.hover_epoch = 1;
        assert!(!(input == hovered));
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
    fn hover_resumes_on_the_same_row_after_scrolling_and_ignores_repeated_moves() {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let events = seen.clone();
        let send = Callback::new(move |event| {
            if let PanelEvent::RowHover(index, top) = event {
                events.borrow_mut().push((index, top));
            }
        });
        let hover = hover_events(send.clone(), true);
        for index in 0..100 {
            hover.call(PanelEvent::RowHover(index, 120.0));
            hover.call(PanelEvent::RowHover(index, 120.0));
        }
        hover.call(PanelEvent::RowLeave(98));
        hover.call(PanelEvent::RowHover(99, 120.0));
        hover.call(PanelEvent::Viewport(97));
        hover.call(PanelEvent::RowHover(99, 116.5));
        hover.call(PanelEvent::RowLeave(99));
        hover.call(PanelEvent::RowHover(99, 116.5));
        hover_events(send, false).call(PanelEvent::RowHover(100, 180.0));
        assert_eq!(seen.borrow().len(), 102);
        assert_eq!(seen.borrow()[100..], [(99, 116.5), (99, 116.5)]);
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
}
