//! Native AppKit surfaces: glass panel, menu bar, settings, About, onboarding, toast.

pub(crate) mod about;
pub mod actions;
pub mod compose;
pub mod menu;
pub mod ocr;
pub mod onboarding;
pub mod panel;
mod preview;
mod quicklook;
pub(crate) mod reading;
pub mod settings;
pub mod strings;
pub mod time;
pub mod toast;
mod zoom;

use std::cell::RefCell;
use std::rc::Weak;

use objc2::rc::Retained;
use objc2::MainThreadMarker;
use objc2_app_kit::NSWindow;

use crate::app::App;
use crate::ui::actions::Actions;
use crate::ui::menu::StatusMenu;
use crate::ui::ocr::OcrWindow;
use crate::ui::onboarding::OnboardingWindow;
use crate::ui::panel::Panel;
use crate::ui::settings::SettingsWindow;
use crate::ui::strings::Strings;
use crate::ui::time::TimeFormatter;
use crate::ui::toast::ToastWindow;

pub struct Ui {
    pub strings: Strings,
    pub panel: Panel,
    pub menu: StatusMenu,
    pub toast: ToastWindow,
    pub time: TimeFormatter,
    pub(crate) about: RefCell<Option<Retained<NSWindow>>>,
    pub settings: RefCell<Option<SettingsWindow>>,
    pub onboarding: RefCell<Option<OnboardingWindow>>,
    pub ocr: RefCell<Option<OcrWindow>>,
}

impl Ui {
    pub fn new(mtm: MainThreadMarker, actions: &Actions, app: Weak<App>, strings: Strings) -> Self {
        let panel = Panel::new(mtm, actions, app, strings);
        let menu = StatusMenu::new(mtm, actions, strings);
        let toast = ToastWindow::new(mtm);
        Self {
            strings,
            panel,
            menu,
            toast,
            time: TimeFormatter::new(),
            about: RefCell::new(None),
            settings: RefCell::new(None),
            onboarding: RefCell::new(None),
            ocr: RefCell::new(None),
        }
    }

    pub fn show_toast(&self, text: &str, visible_frame: objc2_foundation::NSRect) {
        self.toast.show(text, visible_frame);
    }

    pub fn expire_toast(&self, lifetime: std::time::Duration) {
        self.toast.expire_if_needed(lifetime);
    }
}
