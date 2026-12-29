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
    pub visual_epoch: u64,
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
            && self.visual_epoch == other.visual_epoch
    }
}

pub struct OcrWindow {
    edited: Rc<str>,
    source: Rc<str>,
    on_close: crate::WindowClose,
}

#[derive(Clone)]
pub enum OcrMessage {
    Edit(Rc<str>),
    Copy,
    Paste,
    Close,
    Noop,
}

impl OcrWindow {
    fn sync_text(&mut self, text: &Rc<str>, failed: bool, busy: bool) {
        if !Rc::ptr_eq(&self.source, text) {
            // A failed write can echo the submitted text after a newer edit.
            self.source = Rc::clone(text);
            if !failed && !busy {
                self.edited = Rc::clone(text);
            }
        }
    }
}

impl Component for OcrWindow {
    type Input = WindowInput;
    type Message = OcrMessage;

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let hwnd = Rc::clone(&input.hwnd);
        let _ = context.run_window(move |handle| {
            hwnd.set(handle.as_raw() as isize);
            OcrMessage::Noop
        });
        Self {
            edited: Rc::clone(&input.text),
            source: Rc::clone(&input.text),
            on_close: crate::WindowClose::new(&input.on_close),
        }
    }

    fn input_changed(&mut self, input: &Self::Input, _: &ComponentContext<Self>) {
        self.on_close.update(&input.on_close);
        self.sync_text(&input.text, input.error.is_some(), input.busy);
    }

    fn update(&mut self, message: OcrMessage, context: &ComponentContext<Self>) {
        let input = context.input();
        match message {
            OcrMessage::Edit(text) => self.edited = text,
            OcrMessage::Copy => input.on_copy.call(self.edited.to_string()),
            OcrMessage::Paste => input.on_paste.call(self.edited.to_string()),
            OcrMessage::Close => self.on_close.notify(),
            OcrMessage::Noop => {}
        }
    }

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
            .title(strings.t("操作未完成", "Action Incomplete"))
            .message(input.error.as_deref().unwrap_or_default())
            .severity(InfoBarSeverity::Error)
            .is_open(input.error.is_some())
            .is_closable(false);

        let has_text = !self.edited.is_empty();
        let copy = Button::new()
            .content(font::label(strings.copy()))
            .is_enabled(has_text && !input.busy)
            .on_click(context.message(OcrMessage::Copy));
        let paste = Button::new()
            .content(font::label(strings.paste()))
            .style(ButtonStyle::Accent)
            .is_enabled(has_text && !input.busy)
            .on_click(context.message(OcrMessage::Paste));
        let close = Button::new()
            .content(font::label(strings.close()))
            .on_click(context.message(OcrMessage::Close));
        let buttons = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(8.0)
            .horizontal_alignment(HorizontalAlignment::Right)
            .children((copy, paste, close));

        let text = TextBox::new()
            .automation_name(strings.t("识别结果", "Recognized text"))
            .text(&self.edited)
            .is_read_only(input.busy)
            .accepts_return(true)
            .text_wrapping(TextWrapping::Wrap)
            .on_text_changed(context.callback(OcrMessage::Edit));

        let on_close = context.message(OcrMessage::Close);
        let hwnd = Rc::clone(&input.hwnd);
        let key_handler = RoutedCallback::new(move |event: KeyEventInfo| {
            if crate::platform::panel_keys::ime_owns_key(hwnd.get(), event) {
                return false;
            }
            if event.key == VirtualKey::ESCAPE {
                on_close.call(());
                true
            } else {
                false
            }
        });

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
        Border::new()
            .background(Color::transparent())
            .padding(20.0)
            .content(content)
            .on_preview_key_down(key_handler)
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_write_and_error_dismissal_preserve_newer_edits() {
        let mut window = OcrWindow {
            source: Rc::from("recognized"),
            edited: Rc::from("more edits"),
            on_close: crate::WindowClose(None),
        };
        let submitted = Rc::from("submitted");
        window.sync_text(&submitted, true, false);
        window.sync_text(&submitted, false, false);
        assert_eq!(window.edited.as_ref(), "more edits");
        let busy_text = Rc::from("busy echo");
        window.sync_text(&busy_text, false, true);
        assert_eq!(window.edited.as_ref(), "more edits");
        window.sync_text(&Rc::from("new result"), false, false);
        assert_eq!(window.edited.as_ref(), "new result");
    }
}
