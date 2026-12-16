//! Native AppKit surfaces: glass panel, menu bar, settings, onboarding.

pub(crate) mod about;
pub mod actions;
pub mod compose;
pub(crate) mod font;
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
mod zoom;

use std::cell::RefCell;
use std::rc::Rc;

use objc2::MainThreadMarker;

use crate::ui::actions::Actions;
use crate::ui::menu::StatusMenu;
use crate::ui::ocr::OcrWindow;
use crate::ui::onboarding::OnboardingWindow;
use crate::ui::panel::Panel;
use crate::ui::settings::SettingsWindow;
use crate::ui::strings::Strings;
use crate::ui::time::TimeFormatter;

pub struct Ui {
    pub strings: Strings,
    pub panel: RefCell<Option<Rc<Panel>>>,
    pub menu: StatusMenu,
    pub time: TimeFormatter,
    pub settings: RefCell<Option<SettingsWindow>>,
    pub onboarding: RefCell<Option<OnboardingWindow>>,
    pub ocr: RefCell<Option<OcrWindow>>,
}

impl Ui {
    pub fn new(mtm: MainThreadMarker, actions: &Actions, strings: Strings) -> Self {
        let menu = StatusMenu::new(mtm, actions, strings);
        Self {
            strings,
            panel: RefCell::default(),
            menu,
            time: TimeFormatter::new(),
            settings: RefCell::new(None),
            onboarding: RefCell::new(None),
            ocr: RefCell::new(None),
        }
    }
}
