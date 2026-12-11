//! Native application menus and the menu-bar status item.

use objc2::rc::Retained;
use objc2::runtime::Sel;
use objc2::MainThreadOnly;
use objc2_app_kit::{
    NSApplication, NSEvent, NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem,
};
use objc2_foundation::{ns_string, MainThreadMarker, NSString};

use global_hotkey::hotkey::HotKey;

use crate::ui::actions::Actions;
use crate::ui::strings::Strings;

fn add_action(
    menu: &NSMenu,
    title: &str,
    action: Sel,
    key: &NSString,
    target: &Actions,
) -> Retained<NSMenuItem> {
    unsafe {
        let item = menu.addItemWithTitle_action_keyEquivalent(
            &NSString::from_str(title),
            Some(action),
            key,
        );
        item.setTarget(Some(target));
        item
    }
}

fn add_submenu(menu: &NSMenu, title: &NSString, mtm: MainThreadMarker) -> Retained<NSMenu> {
    let item = unsafe { menu.addItemWithTitle_action_keyEquivalent(title, None, ns_string!("")) };
    let submenu = NSMenu::initWithTitle(NSMenu::alloc(mtm), title);
    item.setSubmenu(Some(&submenu));
    submenu
}

pub struct StatusMenu {
    _item: Retained<NSStatusItem>,
    _menu: Retained<NSMenu>,
    file_menu: Retained<NSMenu>,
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

        let settings = strings.t("Clipmini 设置…", "Clipmini Settings…");
        let about = strings.t("关于 Clipmini", "About Clipmini");
        let quit = strings.t("退出 Clipmini", "Quit Clipmini");

        let open_item = add_action(
            &menu,
            strings.t("打开历史", "Open History"),
            objc2::sel!(openHistory:),
            ns_string!(""),
            actions,
        );
        let pause_item = add_action(
            &menu,
            strings.pause_menu(false),
            objc2::sel!(pauseResume:),
            ns_string!(""),
            actions,
        );
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        add_action(
            &menu,
            settings,
            objc2::sel!(openSettings:),
            ns_string!(","),
            actions,
        );
        add_action(
            &menu,
            about,
            objc2::sel!(showAbout:),
            ns_string!(""),
            actions,
        );
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        add_action(
            &menu,
            strings.t("清空历史…", "Clear History…"),
            objc2::sel!(clearHistory:),
            ns_string!(""),
            actions,
        );
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        add_action(&menu, quit, objc2::sel!(quitApp:), ns_string!("q"), actions);
        item.setMenu(Some(&menu));

        let main_menu = NSMenu::new(mtm);
        let app_menu = add_submenu(&main_menu, ns_string!("Clipmini"), mtm);
        add_action(
            &app_menu,
            about,
            objc2::sel!(showAbout:),
            ns_string!(""),
            actions,
        );
        app_menu.addItem(&NSMenuItem::separatorItem(mtm));
        add_action(
            &app_menu,
            settings,
            objc2::sel!(openSettings:),
            ns_string!(","),
            actions,
        );
        app_menu.addItem(&NSMenuItem::separatorItem(mtm));
        add_action(
            &app_menu,
            quit,
            objc2::sel!(quitApp:),
            ns_string!("q"),
            actions,
        );

        let file_title = NSString::from_str(strings.t("文件", "File"));
        let file_menu = add_submenu(&main_menu, &file_title, mtm);
        add_action(
            &file_menu,
            strings.t("关闭窗口", "Close Window"),
            objc2::sel!(performClose:),
            ns_string!("w"),
            actions,
        );
        NSApplication::sharedApplication(mtm).setMainMenu(Some(&main_menu));

        Self {
            _item: item,
            _menu: menu,
            file_menu,
            open_item,
            pause_item,
        }
    }

    pub(crate) fn perform_close_key_equivalent(&self, event: &NSEvent) -> bool {
        // Accessory apps have no visible application menu bar. Let the menu
        // item match the key equivalent and dispatch its native close action.
        self.file_menu.performKeyEquivalent(event)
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
