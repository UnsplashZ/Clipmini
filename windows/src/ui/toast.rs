//! Small non-activating status toast shown over the target application.

use std::rc::Rc;

use windows_reactor::*;

use crate::config::TOAST_DURATION;
use crate::ui::font::WithUiFont;
use crate::ui::strings::Strings;

#[derive(Clone, PartialEq)]
pub struct ToastInput {
    pub text: Rc<str>,
    pub width: f64,
    pub height: f64,
    pub position: ScreenPoint,
    pub strings: Strings,
}

pub struct ToastWindow;

impl Component for ToastWindow {
    type Input = ToastInput;
    type Message = ();

    fn create(_input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let _ = context.run_window(|handle| {
            crate::platform::process::make_toast_window(handle.as_raw() as isize);
        });
        Self
    }

    fn update(&mut self, _message: (), _context: &ComponentContext<Self>) {}

    fn view(&self, input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        context.window_visuals(
            WindowVisuals::new()
                .client_size(input.width, input.height)
                .initial_position(input.position)
                .backdrop(SystemBackdrop::Acrylic)
                .always_on_top(true)
                .non_activating(true)
                .theme(crate::ui::theme::window()),
        );
        Border::new()
            .background(ThemeBrush::CardBackground)
            .border_brush(ThemeBrush::CardStroke)
            .border_thickness(Thickness::uniform(1.0))
            .corner_radius(CornerRadius::uniform(10.0))
            .padding(Thickness {
                left: 14.0,
                top: 9.0,
                right: 14.0,
                bottom: 9.0,
            })
            .content(
                TextBlock::new()
                    .text(input.text.to_string())
                    .font_size(13.0)
                    .foreground(ThemeBrush::PrimaryText)
                    .text_wrapping(TextWrapping::Wrap)
                    .vertical_alignment(VerticalAlignment::Center)
                    .ui_font(),
            )
            .into()
    }
}

pub fn toast_geometry(text: &str) -> (f64, f64, ScreenPoint) {
    let visible = (text.chars().count() as f64 * 13.0 + 52.0).clamp(280.0, 560.0);
    let height = 54.0;
    let (work, dpi) = crate::platform::process::work_area(None);
    let scale = dpi as f64 / 96.0;
    let physical_width = (visible * scale) as i32;
    let physical_height = (height * scale) as i32;
    let x = work[0] + (work[2] - physical_width) / 2;
    let y = work[1] + work[3] - physical_height - (56.0 * scale) as i32;
    (visible, height, ScreenPoint::new(x, y))
}

#[allow(dead_code)]
pub fn lifetime() -> std::time::Duration {
    TOAST_DURATION
}
