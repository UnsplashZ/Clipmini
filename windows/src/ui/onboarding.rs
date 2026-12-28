//! First-run onboarding.

use windows_reactor::*;

use crate::config::{ONBOARDING_HEIGHT, ONBOARDING_WIDTH};
use crate::ui::font::{self, WithUiFont};
use crate::ui::strings::Strings;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnboardingOutcome {
    Enable,
    Decline,
    Dismissed,
}

#[derive(Clone, PartialEq)]
pub struct OnboardingInput<T = OnboardingOutcome> {
    pub strings: Strings,
    pub on_done: Callback<T>,
    pub visual_epoch: u64,
}

pub struct OnboardingWindow<T: From<OnboardingOutcome> = OnboardingOutcome> {
    pending: Option<Callback<T>>,
}

impl<T: From<OnboardingOutcome>> OnboardingWindow<T> {
    fn finish(&mut self, outcome: OnboardingOutcome) {
        if let Some(done) = self.pending.take() {
            done.call(outcome.into());
        }
    }
}

impl<T: From<OnboardingOutcome>> Drop for OnboardingWindow<T> {
    fn drop(&mut self) {
        self.finish(OnboardingOutcome::Dismissed);
    }
}

impl<T: From<OnboardingOutcome> + Clone + PartialEq + 'static> Component for OnboardingWindow<T> {
    type Input = OnboardingInput<T>;
    type Message = OnboardingOutcome;

    fn create(input: &Self::Input, _: &ComponentContext<Self>) -> Self {
        Self {
            pending: Some(input.on_done.clone()),
        }
    }

    fn update(&mut self, outcome: OnboardingOutcome, _: &ComponentContext<Self>) {
        self.finish(outcome);
    }

    fn view(&self, input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        let strings = input.strings;
        context.window_title("Clipmini");
        context.window_visuals(crate::ui::with_window_icon(
            WindowVisuals::new()
                .client_size(ONBOARDING_WIDTH, ONBOARDING_HEIGHT)
                .backdrop(SystemBackdrop::Mica)
                .theme(crate::ui::theme::window()),
        ));

        let icon = Border::new()
            .width(64.0)
            .height(64.0)
            .corner_radius(16.0)
            .background(ThemeBrush::Accent)
            .content(
                FontIcon::new()
                    .glyph("\u{E8C8}")
                    .font_size(30.0)
                    .foreground(ThemeBrush::TextOnAccent),
            );

        let bullet = |text: &'static str| -> View {
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(10.0)
                .children((
                    FontIcon::new()
                        .glyph("\u{E73E}")
                        .font_size(14.0)
                        .foreground(ThemeBrush::Accent),
                    TextBlock::new()
                        .text(text)
                        .text_wrapping(TextWrapping::Wrap)
                        .vertical_alignment(VerticalAlignment::Center)
                        .ui_font(),
                ))
                .into()
        };

        let content = StackPanel::new()
            .spacing(14.0)
            .margin(28.0)
            .children((
                icon,
                TextBlock::new().text("Clipmini").font_size(30.0).ui_font(),
                bullet(strings.t(
                    "历史仅保存在本机并加密。",
                    "History stays on this PC, encrypted.",
                )),
                bullet(strings.t("可排除应用与文件类型。", "Exclude apps and file types.")),
                TextBlock::new()
                    .text(strings.t(
                        "启用后才会记录接下来的复制内容。稍后可在设置的「隐私」页开启。",
                        "Recording starts with your next copy after you enable it. You can also turn it on later in Settings under Privacy.",
                    ))
                    .text_wrapping(TextWrapping::Wrap)
                    .ui_font(),
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(12.0)
                    .children((
                        Button::new()
                            .content(font::label(strings.t("启用记录", "Enable recording")))
                            .style(ButtonStyle::Accent)
                            .on_click(context.message(OnboardingOutcome::Enable)),
                        Button::new()
                            .content(font::label(strings.t("暂不开启", "Not now")))
                            .on_click(context.message(OnboardingOutcome::Decline)),
                    )),
            ));
        ScrollViewer::new().content(content).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    #[test]
    fn button_or_close_delivers_exactly_one_outcome() {
        use OnboardingOutcome::*;
        for outcome in [Enable, Decline, Dismissed] {
            let events = Rc::new(RefCell::new(Vec::new()));
            let sink = events.clone();
            let mut window = OnboardingWindow::<OnboardingOutcome> {
                pending: Some(Callback::new(move |event| sink.borrow_mut().push(event))),
            };
            if outcome != Dismissed {
                window.finish(outcome);
            }
            drop(window);
            assert_eq!(*events.borrow(), [outcome]);
        }
    }
}
