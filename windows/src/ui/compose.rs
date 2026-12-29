//! Merge and transform preview window.

use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use clipmini::History;

use clipmini::transform::Transform;
use windows_reactor::*;

use crate::config::{COMPOSE_HEIGHT, COMPOSE_WIDTH};
use crate::core::compose::{
    self, ComposeEntry, ComposeError, ComposePreview, ComposeRequest, MergeOrder, Separator,
};
use crate::ui::font::{self, WithUiFont};
use crate::ui::strings::Strings;

const SOURCE_LINES: usize = 5;
const SOURCE_MAX_LINES: i32 = (SOURCE_LINES + 2) as i32;
const SNIPPET_BYTES: usize = 72;

#[derive(Clone)]
pub struct ComposeInput {
    /// Selected entries in selection order.
    pub entries: Rc<Vec<ComposeEntry>>,
    pub history: Arc<History>,
    pub skipped_images: usize,
    pub order: MergeOrder,
    pub separator: Separator,
    pub transform: Option<Transform>,
    pub strings: Strings,
    pub error: Option<String>,
    pub submitting: bool,
    pub on_order: Callback<MergeOrder>,
    pub on_separator: Callback<Separator>,
    pub on_transform: Callback<Option<Transform>>,
    pub on_submit: Callback<(Option<isize>, ComposeRequest)>,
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
            && self.error == other.error
            && self.submitting == other.submitting
            && Rc::ptr_eq(&self.entries, &other.entries)
            && Arc::ptr_eq(&self.history, &other.history)
            && self.skipped_images == other.skipped_images
            && self.on_order == other.on_order
            && self.on_separator == other.on_separator
            && self.on_transform == other.on_transform
            && self.on_submit == other.on_submit
            && self.on_cancel == other.on_cancel
            && self.visual_epoch == other.visual_epoch
    }
}

pub struct ComposeWindow {
    hwnd: isize,
    custom: String,
    request: ComposeRequest,
    preview_worker: Option<crate::LatestWorker>,
    preview_gen: Arc<AtomicU64>,
    pending_preview_id: Option<u64>,
    preview: Option<Result<ComposePreview, ComposeError>>,
    on_cancel: crate::WindowClose,
}

impl Drop for ComposeWindow {
    fn drop(&mut self) {
        self.cancel_task();
    }
}

#[derive(Clone)]
pub enum ComposeMessage {
    WindowReady(isize),
    Order(MergeOrder),
    Separator(Separator),
    Transform(Option<Transform>),
    Custom(String),
    Ready(u64, Result<ComposePreview, ComposeError>),
    Copy,
    Paste,
    Cancel,
    Noop,
}

impl ComposeInput {
    fn request(&self) -> ComposeRequest {
        ComposeRequest::new(
            &self.entries,
            self.order,
            self.separator.text(),
            self.transform,
        )
    }
}

impl ComposeWindow {
    fn cancel_task(&mut self) {
        self.preview_gen.fetch_add(1, Ordering::AcqRel);
        self.pending_preview_id = None;
    }

    fn start_preview(&mut self, context: &ComponentContext<Self>) {
        // Reuse a single latest-request worker so rapid typing in the custom
        // separator field never spawns unbounded OS threads.
        let id = self.preview_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.pending_preview_id = Some(id);
        let request = self.request.clone();
        let history = Arc::clone(&context.input().history);
        let generation = Arc::clone(&self.preview_gen);
        let completion = context.completion();
        if self.preview_worker.is_none() {
            self.preview_worker = crate::LatestWorker::start("clipmini-compose");
        }
        let queued = self.preview_worker.as_ref().is_some_and(|worker| {
            worker.submit(Box::new(move || {
                if generation.load(Ordering::Acquire) != id {
                    return;
                }
                let result =
                    request.load(&history, true, || generation.load(Ordering::Acquire) != id);
                if generation.load(Ordering::Acquire) == id {
                    let _ = completion.complete_with(move || ComposeMessage::Ready(id, result));
                }
            }))
        });
        if !queued {
            self.preview_worker = None;
            self.pending_preview_id = None;
            self.preview = Some(Err(ComposeError::Unreadable));
        }
    }

    fn can_submit(&self) -> bool {
        self.pending_preview_id.is_none() && matches!(self.preview, Some(Ok(_)))
    }
}

impl Component for ComposeWindow {
    type Input = WindowInput;
    type Message = ComposeMessage;

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let _ = context.run_window(|handle| ComposeMessage::WindowReady(handle.as_raw() as isize));
        let mut window = Self {
            hwnd: 0,
            custom: match &input.separator {
                Separator::Custom(text) => text.clone(),
                _ => String::new(),
            },
            request: input.request(),
            preview_worker: None,
            preview_gen: Arc::new(AtomicU64::new(0)),
            pending_preview_id: None,
            preview: None,
            on_cancel: crate::WindowClose::new(&input.on_cancel),
        };
        window.start_preview(context);
        window
    }

    fn input_changed(&mut self, input: &Self::Input, context: &ComponentContext<Self>) {
        self.on_cancel.update(&input.on_cancel);
        if let Separator::Custom(text) = &input.separator {
            self.custom.clone_from(text);
        }
        let request = input.request();
        if self.request != request {
            self.request = request;
            self.preview = None;
            self.start_preview(context);
        }
    }

    fn update(&mut self, message: ComposeMessage, context: &ComponentContext<Self>) {
        let input = context.input();
        match message {
            ComposeMessage::WindowReady(hwnd) => self.hwnd = hwnd,
            ComposeMessage::Order(order) => input.on_order.call(order),
            ComposeMessage::Separator(separator) => input.on_separator.call(separator),
            ComposeMessage::Transform(transform) => input.on_transform.call(transform),
            ComposeMessage::Custom(text) => {
                self.custom.clone_from(&text);
                input.on_separator.call(Separator::Custom(text));
            }
            ComposeMessage::Copy if self.can_submit() && !input.submitting => {
                input.on_submit.call((None, self.request.clone()))
            }
            ComposeMessage::Paste if self.can_submit() && !input.submitting => input
                .on_submit
                .call((Some(self.hwnd), self.request.clone())),
            ComposeMessage::Ready(id, result) => {
                if self.pending_preview_id == Some(id) {
                    self.pending_preview_id = None;
                    self.preview = Some(result);
                }
            }
            ComposeMessage::Cancel => {
                self.cancel_task();
                self.preview = None;
                self.on_cancel.notify();
            }
            ComposeMessage::Copy | ComposeMessage::Paste | ComposeMessage::Noop => {}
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

        let can_submit = self.can_submit() && !input.submitting;
        let preview_text = match &self.preview {
            Some(Ok(preview)) => preview.text.as_str(),
            _ => "",
        };
        let status = match &self.preview {
            Some(Err(error)) => strings.compose_error(*error).to_owned(),
            Some(Ok(preview)) if !input.submitting => status_text(strings, preview),
            Some(Ok(_)) => strings
                .t("正在生成完整文本…", "Preparing full text…")
                .to_owned(),
            None => strings
                .t("正在读取所选文本…", "Loading selected text…")
                .to_owned(),
        };

        let sources = TextBlock::new()
            .text(format!(
                "{}\n{}",
                compose::selection_counts(input.entries.len(), input.skipped_images, zh),
                sources_text(&input.entries, input.order, strings)
            ))
            .font_size(11.0)
            .max_lines(SOURCE_MAX_LINES)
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
                .automation_name(strings.t("自定义分隔符", "Custom separator"))
                .placeholder_text(strings.t("自定义分隔符", "Custom separator"))
                .text(self.custom.clone())
                .on_text_changed(
                    context.callback(|text: Rc<str>| ComposeMessage::Custom(text.to_string())),
                )
                .into()
        } else {
            StackPanel::new().into()
        };

        let preview_box = TextBox::new()
            .automation_name(strings.t("结果预览", "Result preview"))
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

        let error = input.error.as_deref().filter(|_| can_submit);
        let status_text = TextBlock::new()
            .text(error.unwrap_or(&status))
            .text_wrapping(TextWrapping::Wrap)
            .font_size(12.0)
            .foreground(if error.is_some() || matches!(self.preview, Some(Err(_))) {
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

        let on_cancel = context.message(ComposeMessage::Cancel);
        let hwnd = self.hwnd;
        Border::new()
            .content(content.margin(20.0))
            .on_preview_key_down(RoutedCallback::new(move |event: KeyEventInfo| {
                if crate::platform::panel_keys::ime_owns_key(hwnd, event) {
                    return false;
                }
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

fn status_text(strings: Strings, preview: &ComposePreview) -> String {
    let bytes = preview.bytes;
    if strings.zh() {
        if preview.truncated {
            format!("共 {bytes} 字节 · 预览前 {} 字节", preview.text.len())
        } else {
            format!("{bytes} 字节")
        }
    } else if preview.truncated {
        format!(
            "{bytes} bytes total · showing the first {} bytes",
            preview.text.len()
        )
    } else {
        format!("{bytes} bytes")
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
        let line = entry
            .text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_preview_blocks_both_submission_paths() {
        let mut window = ComposeWindow {
            hwnd: 0,
            custom: String::new(),
            request: ComposeRequest::new(&[], MergeOrder::Selection, "", None),
            preview_worker: None,
            preview_gen: Arc::new(AtomicU64::new(0)),
            pending_preview_id: None,
            preview: None,
            on_cancel: crate::WindowClose(None),
        };
        for error in [ComposeError::ContainsNull, ComposeError::NoExtractableText] {
            window.preview = Some(Err(error));
            assert!(!window.can_submit());
            for zh in [false, true] {
                assert_eq!(Strings::new(zh).compose_error(error), error.message(zh));
            }
        }
        window.preview = Some(Ok(ComposePreview {
            text: "ok".into(),
            bytes: 2,
            truncated: false,
        }));
        assert!(window.can_submit());
    }

    #[test]
    fn sources_max_lines_fits_header_entries_and_ellipsis() {
        assert_eq!(SOURCE_MAX_LINES, (SOURCE_LINES + 2) as i32);
    }

    #[test]
    fn sources_text_skips_leading_empty_lines() {
        let entries = [
            ComposeEntry {
                id: 1,
                text: "\n  \n  first non-empty\nsecond".into(),
                copied_at: 0,
            },
            ComposeEntry {
                id: 2,
                text: "   \n\t".into(),
                copied_at: 0,
            },
        ];
        let text = sources_text(&entries, MergeOrder::Selection, Strings::new(false));
        assert_eq!(text, "1. first non-empty\n2. (empty)");
    }
}
