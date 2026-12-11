//! Menu-bar status item and its native menu.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::MainThreadOnly;
use objc2_app_kit::{NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem};
use objc2_foundation::{ns_string, MainThreadMarker, NSString};

use global_hotkey::hotkey::HotKey;

use crate::ui::actions::Actions;
use crate::ui::strings::Strings;

fn as_any<T: objc2::Message>(value: &T) -> &AnyObject {
    unsafe { &*(value as *const T as *const AnyObject) }
}

pub struct StatusMenu {
    _item: Retained<NSStatusItem>,
    _menu: Retained<NSMenu>,
    open_item: Retained<NSMenuItem>,
    pub pause_item: Retained<NSMenuItem>,
}

impl StatusMenu {
    pub fn new(mtm: MainThreadMarker, actions: &Actions, strings: Strings) -> Self {
        let bar = NSStatusBar::systemStatusBar();
        let item = bar.statusItemWithLength(objc2_app_kit::NSVariableStatusItemLength);
        if let Some(button) = item.button(mtm) {
            let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                ns_string!("doc.on.clipboard"),
                Some(&NSString::from_str(
                    strings.t("剪贴板历史", "Clipboard history"),
                )),
            );
            if let Some(image) = image {
                image.setTemplate(true);
                button.setImage(Some(&image));
            } else {
                button.setTitle(ns_string!("C"));
            }
            button.setToolTip(Some(ns_string!("Clipmini")));
        }

        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);

        let open_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(strings.t("打开历史", "Open History")),
                Some(objc2::sel!(openHistory:)),
                ns_string!(""),
            )
        };
        unsafe {
            open_item.setTarget(Some(as_any(actions)));
        }
        menu.addItem(&open_item);

        let pause_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(strings.pause_menu(false)),
                Some(objc2::sel!(pauseResume:)),
                ns_string!(""),
            )
        };
        unsafe {
            pause_item.setTarget(Some(as_any(actions)));
        }
        menu.addItem(&pause_item);

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let settings_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(strings.t("Clipmini 设置…", "Clipmini Settings…")),
                Some(objc2::sel!(openSettings:)),
                ns_string!(","),
            )
        };
        settings_item.setKeyEquivalentModifierMask(objc2_app_kit::NSEventModifierFlags::Command);
        unsafe {
            settings_item.setTarget(Some(as_any(actions)));
        }
        menu.addItem(&settings_item);

        let about_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(strings.t("关于 Clipmini", "About Clipmini")),
                Some(objc2::sel!(showAbout:)),
                ns_string!(""),
            )
        };
        unsafe {
            about_item.setTarget(Some(as_any(actions)));
        }
        menu.addItem(&about_item);

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let clear_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(strings.t("清空历史…", "Clear History…")),
                Some(objc2::sel!(clearHistory:)),
                ns_string!(""),
            )
        };
        unsafe {
            clear_item.setTarget(Some(as_any(actions)));
        }
        menu.addItem(&clear_item);

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let quit_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(strings.t("退出 Clipmini", "Quit Clipmini")),
                Some(objc2::sel!(quitApp:)),
                ns_string!("q"),
            )
        };
        quit_item.setKeyEquivalentModifierMask(objc2_app_kit::NSEventModifierFlags::Command);
        unsafe {
            quit_item.setTarget(Some(as_any(actions)));
        }
        menu.addItem(&quit_item);

        item.setMenu(Some(&menu));

        Self {
            _item: item,
            _menu: menu,
            open_item,
            pause_item,
        }
    }

    pub fn set_shortcut(&self, hotkey: HotKey, strings: Strings) {
        let display = crate::macos::hotkey::display(&hotkey);
        if let Some((key, mask)) = crate::macos::hotkey::menu_key_equivalent(&hotkey) {
            self.open_item.setKeyEquivalent(&NSString::from_str(&key));
            self.open_item.setKeyEquivalentModifierMask(mask);
        } else {
            self.open_item.setKeyEquivalent(ns_string!(""));
        }
        self.open_item.setToolTip(Some(&NSString::from_str(
            &strings.open_history_help(&display),
        )));
    }

    pub fn set_paused(&self, paused: bool, strings: Strings) {
        self.pause_item
            .setTitle(&NSString::from_str(strings.pause_menu(paused)));
    }
}
