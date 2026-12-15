//! OCR result window. Recognition is started by the parent; this window only
//! shows progress, errors and the text produced by an explicit request.

use std::cell::Cell;
use std::rc::Rc;

use windows_reactor::*;

use crate::config::{OCR_HEIGHT, OCR_WIDTH};
use crate::ui::font::{self, WithUiFont};
use crate::ui::strings::Strings;

#[derive(Clone)]
pub struct OcrInput {
    pub text: Rc<str>,
    pub status: String,
    pub busy: bool,
    pub error: Option<String>,
    pub position: ScreenPoint,
    pub hwnd: Rc<Cell<isize>>,
    pub strings: Strings,
    pub on_copy: Callback<String>,
    pub on_paste: Callback<String>,
    pub on_close: Callback<()>,
}

pub type WindowInput = OcrInput;

impl PartialEq for OcrInput {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.text, &other.text)
            && self.status == other.status
            && self.busy == other.busy
            && self.error == other.error
            && self.position == other.position
            && Rc::ptr_eq(&self.hwnd, &other.hwnd)
            && self.strings == other.strings
            && self.on_copy == other.on_copy
            && self.on_paste == other.on_paste
            && self.on_close == other.on_close
    }
}

pub struct OcrWindow;

impl Component for OcrWindow {
    type Input = WindowInput;
    type Message = ();

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let hwnd = Rc::clone(&input.hwnd);
        let _ = context.run_window(move |handle| {
            hwnd.set(handle.as_raw() as isize);
        });
        Self
    }

    fn update(&mut self, _: (), _: &ComponentContext<Self>) {}

    fn view(&self, input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        let strings = input.strings;
        context.window_title(strings.t("识别文字", "Recognize Text"));
        context.window_visuals(crate::ui::with_window_icon(
            WindowVisuals::new()
                .client_size(OCR_WIDTH, OCR_HEIGHT)
                .initial_position(input.position)
                .backdrop(SystemBackdrop::Mica)
                .always_on_top(true)
                .theme(crate::ui::theme::window()),
        ));

        let mut status: Vec<View> = Vec::new();
        if !input.status.is_empty() {
            status.push(
                TextBlock::new()
                    .text(&input.status)
                    .font_size(12.0)
                    .foreground(ThemeBrush::PrimaryText)
                    .opacity(0.7)
                    .ui_font()
                    .into(),
            );
        }
        if input.busy {
            status.push(ProgressBar::new().is_indeterminate(true).height(4.0).into());
        }
        let status = StackPanel::new().spacing(6.0).children(status);

        let error = InfoBar::new()
            .title(strings.t("识别失败", "Recognition Failed"))
            .message(input.error.as_deref().unwrap_or_default())
            .severity(InfoBarSeverity::Error)
            .is_open(input.error.is_some())
            .is_closable(false);

        let has_text = !input.text.is_empty();
        let copy_text = input.text.clone();
        let on_copy = input.on_copy.clone();
        let copy = Button::new()
            .content(font::label(strings.t("复制", "Copy")))
            .style(ButtonStyle::Accent)
            .is_enabled(has_text)
            .on_click(move || on_copy.call(copy_text.to_string()));
        let paste_text = input.text.clone();
        let on_paste = input.on_paste.clone();
        let paste = Button::new()
            .content(font::label(strings.t("粘贴", "Paste")))
            .is_enabled(has_text)
            .on_click(move || on_paste.call(paste_text.to_string()));
        let close = Button::new()
            .content(font::label(strings.t("关闭", "Close")))
            .on_click(input.on_close.clone());
        let buttons = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(8.0)
            .horizontal_alignment(HorizontalAlignment::Right)
            .children((copy, paste, close));

        let text = TextBox::new()
            .text(input.text.as_ref())
            .is_read_only(true)
            .accepts_return(true)
            .text_wrapping(TextWrapping::Wrap);

        let content = Grid::new()
            .rows([
                GridLength::Auto,
                GridLength::Auto,
                GridLength::STAR,
                GridLength::Auto,
            ])
            .row_spacing(8.0)
            .children((
                status.grid_row(0),
                error.grid_row(1),
                text.grid_row(2),
                buttons.grid_row(3),
            ));
        content.margin(20.0).into()
    }
}
