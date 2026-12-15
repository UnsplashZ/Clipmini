//! Merge and transform preview window.

use std::rc::Rc;

use clipmini::transform::Transform;
use windows_reactor::*;

use crate::config::{COMPOSE_HEIGHT, COMPOSE_WIDTH};
use crate::core::compose::{
    self, ComposeEntry, ComposeError, ComposePreview, MergeOrder, Separator,
};
use crate::ui::font::{self, WithUiFont};
use crate::ui::strings::Strings;

const SOURCE_LINES: usize = 6;
const SNIPPET_BYTES: usize = 72;

#[derive(Clone)]
pub struct ComposeInput {
    /// Selected entries in selection order.
    pub entries: Rc<Vec<ComposeEntry>>,
    pub order: MergeOrder,
    pub separator: Separator,
    pub transform: Option<Transform>,
    pub strings: Strings,
    pub on_order: Callback<MergeOrder>,
    pub on_separator: Callback<Separator>,
    pub on_transform: Callback<Option<Transform>>,
    pub on_copy: Callback<String>,
    pub on_paste: Callback<String>,
    pub on_cancel: Callback<()>,
    pub visual_epoch: u64,
}

pub type WindowInput = ComposeInput;

impl PartialEq for ComposeInput {
    fn eq(&self, other: &Self) -> bool {
        self.order == other.order
            && self.separator == other.separator
            && self.transform == other.transform
            && self.strings == other.strings
            && Rc::ptr_eq(&self.entries, &other.entries)
            && self.on_order == other.on_order
            && self.on_separator == other.on_separator
            && self.on_transform == other.on_transform
            && self.on_copy == other.on_copy
            && self.on_paste == other.on_paste
            && self.on_cancel == other.on_cancel
            && self.visual_epoch == other.visual_epoch
    }
}

pub struct ComposeWindow {
    custom: String,
    error: Option<ComposeError>,
}

#[derive(Clone)]
pub enum ComposeMessage {
    Order(MergeOrder),
    Separator(Separator),
    Transform(Option<Transform>),
    Custom(Rc<str>),
    Copy,
    Paste,
    Cancel,
    Noop,
}

impl Component for ComposeWindow {
    type Input = WindowInput;
    type Message = ComposeMessage;

    fn create(input: &Self::Input, _: &ComponentContext<Self>) -> Self {
        Self {
            custom: match &input.separator {
                Separator::Custom(text) => text.clone(),
                _ => String::new(),
            },
            error: None,
        }
    }

    fn input_changed(&mut self, input: &Self::Input, _: &ComponentContext<Self>) {
        if let Separator::Custom(text) = &input.separator {
            self.custom.clone_from(text);
        }
        self.error = None;
    }

    fn update(&mut self, message: ComposeMessage, context: &ComponentContext<Self>) {
        let input = context.input();
        match message {
            ComposeMessage::Order(order) => input.on_order.call(order),
            ComposeMessage::Separator(separator) => input.on_separator.call(separator),
            ComposeMessage::Transform(transform) => input.on_transform.call(transform),
            ComposeMessage::Custom(text) => {
                self.custom.clear();
                self.custom.push_str(&text);
                input.on_separator.call(Separator::Custom(text.to_string()));
            }
            ComposeMessage::Copy => match compose::output(
                &input.entries,
                input.order,
                input.separator.text(),
                input.transform,
            ) {
                Ok(text) => {
                    self.error = None;
                    input.on_copy.call(text);
                }
                Err(error) => self.error = Some(error),
            },
            ComposeMessage::Paste => match compose::output(
                &input.entries,
                input.order,
                input.separator.text(),
                input.transform,
            ) {
                Ok(text) => {
                    self.error = None;
                    input.on_paste.call(text);
                }
                Err(error) => self.error = Some(error),
            },
            ComposeMessage::Cancel => input.on_cancel.call(()),
            ComposeMessage::Noop => {}
        }
    }

    fn view(&self, input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        let strings = input.strings;
        let zh = strings.zh();
        context.window_title(strings.t("合并与转换", "Merge and Transform"));
        context.window_visuals(crate::ui::with_window_icon(
            WindowVisuals::new()
                .client_size(COMPOSE_WIDTH, COMPOSE_HEIGHT)
                .backdrop(SystemBackdrop::Mica)
                .theme(crate::ui::theme::window()),
        ));

        let preview = compose::preview(
            &input.entries,
            input.order,
            input.separator.text(),
            input.transform,
        );
        let can_submit = preview.is_ok();
        let preview_text = preview
            .as_ref()
            .map(|preview| preview.text.as_str())
            .unwrap_or_default();
        let status = match &self.error {
            Some(error) => error.message(zh).to_owned(),
            None => status_text(strings, input.entries.len(), &preview),
        };

        let sources = TextBlock::new()
            .text(sources_text(&input.entries, input.order, strings))
            .font_size(11.0)
            .max_lines(SOURCE_LINES as i32)
            .foreground(ThemeBrush::PrimaryText)
            .opacity(0.7)
            .ui_font();

        let order_index = input.order.index();
        let order = ComboBox::new()
            .header(TextBlock::new().text(strings.t("排序", "Order")).ui_font())
            .items_source(MergeOrder::ALL.iter().map(|order| order.label(zh)))
            .selected_index(order_index)
            .on_selection_changed(context.callback(|index: Option<usize>| {
                index
                    .map(|index| ComposeMessage::Order(MergeOrder::from_index(index)))
                    .unwrap_or(ComposeMessage::Noop)
            }));
        let custom = self.custom.clone();
        let separator = ComboBox::new()
            .header(
                TextBlock::new()
                    .text(strings.t("分隔符", "Separator"))
                    .ui_font(),
            )
            .items_source(
                Separator::PRESETS
                    .iter()
                    .map(|separator| separator.label(zh))
                    .chain(std::iter::once(Separator::Custom(String::new()).label(zh))),
            )
            .selected_index(input.separator.index())
            .on_selection_changed(context.callback(move |index: Option<usize>| {
                index
                    .map(|index| {
                        ComposeMessage::Separator(Separator::from_index(index, custom.clone()))
                    })
                    .unwrap_or(ComposeMessage::Noop)
            }));
        let transform = ComboBox::new()
            .header(
                TextBlock::new()
                    .text(strings.t("转换", "Transform"))
                    .ui_font(),
            )
            .items_source(
                std::iter::once(strings.t("不转换", "No Transform"))
                    .chain(Transform::ALL.iter().map(|transform| transform.label(zh))),
            )
            .selected_index(transform_index(input.transform))
            .on_selection_changed(context.callback(|index: Option<usize>| {
                ComposeMessage::Transform(
                    index
                        .and_then(|index| index.checked_sub(1))
                        .and_then(|index| Transform::ALL.get(index).copied()),
                )
            }));
        let single_entry = input.entries.len() <= 1;
        let controls: View = if single_entry {
            transform.into()
        } else {
            Grid::new()
                .columns([GridLength::STAR, GridLength::STAR, GridLength::STAR])
                .column_spacing(8.0)
                .children((
                    order.grid_column(0),
                    separator.grid_column(1),
                    transform.grid_column(2),
                ))
                .into()
        };

        let custom_row: View = if !single_entry && matches!(input.separator, Separator::Custom(_)) {
            TextBox::new()
                .placeholder_text(strings.t("自定义分隔符", "Custom separator"))
                .text(self.custom.clone())
                .on_text_changed(context.callback(|text: Rc<str>| ComposeMessage::Custom(text)))
                .into()
        } else {
            StackPanel::new().into()
        };

        let preview_box = TextBox::new()
            .text(preview_text)
            .is_read_only(true)
            .accepts_return(true)
            .text_wrapping(TextWrapping::Wrap);

        let copy = Button::new()
            .content(font::label(strings.copy()))
            .is_enabled(can_submit)
            .on_click(context.message(ComposeMessage::Copy));
        let paste = Button::new()
            .content(font::label(strings.paste()))
            .style(ButtonStyle::Accent)
            .is_enabled(can_submit)
            .on_click(context.message(ComposeMessage::Paste));
        let cancel = Button::new()
            .content(font::label(strings.cancel()))
            .on_click(context.message(ComposeMessage::Cancel));
        let buttons = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(8.0)
            .horizontal_alignment(HorizontalAlignment::Right)
            .children((copy, paste, cancel));

        let status_text = TextBlock::new()
            .text(status)
            .font_size(12.0)
            .foreground(if self.error.is_some() || !can_submit {
                ThemeBrush::SystemCritical
            } else {
                ThemeBrush::PrimaryText
            })
            .ui_font();
        let content = Grid::new()
            .rows([
                GridLength::Auto,
                GridLength::Auto,
                GridLength::Auto,
                GridLength::Auto,
                GridLength::STAR,
                GridLength::Auto,
                GridLength::Auto,
            ])
            .row_spacing(8.0)
            .children((
                sources.grid_row(0),
                Border::new().content(controls).grid_row(1),
                Border::new().content(custom_row).grid_row(2),
                TextBlock::new()
                    .text(strings.t("结果预览", "Preview"))
                    .font_size(12.0)
                    .foreground(ThemeBrush::PrimaryText)
                    .opacity(0.7)
                    .ui_font()
                    .grid_row(3),
                preview_box.grid_row(4),
                status_text.grid_row(5),
                buttons.grid_row(6),
            ));

        let on_cancel = input.on_cancel.clone();
        Border::new()
            .content(content.margin(20.0))
            .on_preview_key_down(RoutedCallback::new(move |event: KeyEventInfo| {
                if event.key == VirtualKey::ESCAPE {
                    on_cancel.call(());
                    true
                } else {
                    false
                }
            }))
            .into()
    }
}

fn transform_index(transform: Option<Transform>) -> usize {
    transform
        .and_then(|transform| {
            Transform::ALL
                .iter()
                .position(|candidate| *candidate == transform)
                .map(|index| index + 1)
        })
        .unwrap_or(0)
}

fn status_text(
    strings: Strings,
    count: usize,
    preview: &Result<ComposePreview, ComposeError>,
) -> String {
    match preview {
        Ok(preview) => {
            if strings.zh() {
                if preview.truncated {
                    format!(
                        "共 {count} 项 · 共 {} 字节 · 预览前 {} 字节",
                        preview.bytes,
                        preview.text.len()
                    )
                } else {
                    format!("共 {count} 项 · {} 字节", preview.bytes)
                }
            } else if preview.truncated {
                format!(
                    "{count} items · {} bytes total · showing the first {} bytes",
                    preview.bytes,
                    preview.text.len()
                )
            } else {
                format!("{count} items · {} bytes", preview.bytes)
            }
        }
        Err(error) => error.message(strings.zh()).to_owned(),
    }
}

fn sources_text(entries: &[ComposeEntry], order: MergeOrder, strings: Strings) -> String {
    let mut text = String::new();
    for (position, index) in compose::ordered_indices(entries, order)
        .into_iter()
        .take(SOURCE_LINES)
        .enumerate()
    {
        if position > 0 {
            text.push('\n');
        }
        let entry = &entries[index];
        let line = entry.text.lines().next().unwrap_or_default();
        if line.is_empty() {
            text.push_str(&format!(
                "{}. {}",
                position + 1,
                strings.t("（空）", "(empty)")
            ));
            continue;
        }
        let snippet = truncate(line, SNIPPET_BYTES);
        text.push_str(&format!("{}. {snippet}", position + 1));
        if snippet.len() < line.len() {
            text.push('…');
        }
    }
    if entries.len() > SOURCE_LINES {
        text.push_str("\n…");
    }
    text
}

fn truncate(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
