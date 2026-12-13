//! Native application menus and the menu-bar status item.

use std::cell::Cell;

use objc2::rc::Retained;
use objc2::runtime::Sel;
use objc2::MainThreadOnly;
use objc2_app_kit::{
    NSApplication, NSControlStateValueOff, NSControlStateValueOn, NSEvent, NSEventModifierFlags,
    NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem,
};
use objc2_foundation::{ns_string, MainThreadMarker, NSString};

use global_hotkey::hotkey::HotKey;

use crate::config::Shortcut;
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
    item: Retained<NSStatusItem>,
    strings: Strings,
    indicator: Cell<Option<(bool, bool, bool)>>,
    _menu: Retained<NSMenu>,
    file_menu: Retained<NSMenu>,
    open_item: Retained<NSMenuItem>,
    pub pause_item: Retained<NSMenuItem>,
    skip_item: Retained<NSMenuItem>,
    update_item: Retained<NSMenuItem>,
    app_update_item: Retained<NSMenuItem>,
}

impl StatusMenu {
    pub fn new(mtm: MainThreadMarker, actions: &Actions, strings: Strings) -> Self {
        let bar = NSStatusBar::systemStatusBar();
        let item = bar.statusItemWithLength(objc2_app_kit::NSVariableStatusItemLength);
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);

        let settings = strings.t("Clipmini 设置…", "Clipmini Settings…");
        let about = strings.t("关于 Clipmini", "About Clipmini");
        let quit = strings.t("退出 Clipmini", "Quit Clipmini");
        let add_update_item = |menu: &NSMenu| {
            add_action(
                menu,
                "",
                objc2::sel!(checkForUpdates:),
                ns_string!(""),
                actions,
            )
        };

        let open_item = add_action(
            &menu,
            strings.t("打开历史", "Open History"),
            objc2::sel!(openHistory:),
            ns_string!(""),
            actions,
        );
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let pause_item = add_action(
            &menu,
            strings.pause_menu(false),
            objc2::sel!(pauseResume:),
            ns_string!(""),
            actions,
        );
        let timed_pause = add_submenu(
            &menu,
            &NSString::from_str(strings.t("定时暂停", "Pause for")),
            mtm,
        );
        timed_pause.setAutoenablesItems(false);
        for (title, selector) in [
            (strings.t("5 分钟", "5 Minutes"), objc2::sel!(pauseFive:)),
            (
                strings.t("15 分钟", "15 Minutes"),
                objc2::sel!(pauseFifteen:),
            ),
            (strings.t("1 小时", "1 Hour"), objc2::sel!(pauseHour:)),
        ] {
            add_action(&timed_pause, title, selector, ns_string!(""), actions);
        }
        let skip_item = add_action(
            &menu,
            strings.t("跳过下一次复制", "Skip Next Copy"),
            objc2::sel!(skipNext:),
            ns_string!(""),
            actions,
        );
        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let clear_menu = add_submenu(
            &menu,
            &NSString::from_str(strings.t("清理历史", "Clear History")),
            mtm,
        );
        clear_menu.setAutoenablesItems(false);
        add_action(
            &clear_menu,
            strings.t("最近一小时…", "Last Hour…"),
            objc2::sel!(clearHour:),
            ns_string!(""),
            actions,
        );
        add_action(
            &clear_menu,
            strings.t("今天…", "Today…"),
            objc2::sel!(clearToday:),
            ns_string!(""),
            actions,
        );
        clear_menu.addItem(&NSMenuItem::separatorItem(mtm));
        add_action(
            &clear_menu,
            strings.t("清空全部历史…", "Clear All History…"),
            objc2::sel!(clearHistory:),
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
        let update_item = add_update_item(&menu);
        add_action(
            &menu,
            about,
            objc2::sel!(showAbout:),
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
        let app_update_item = add_update_item(&app_menu);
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
        let edit = add_submenu(
            &main_menu,
            &NSString::from_str(strings.t("编辑", "Edit")),
            mtm,
        );
        for (title, action, key) in [
            (strings.t("撤销", "Undo"), objc2::sel!(undo:), "z"),
            (strings.t("重做", "Redo"), objc2::sel!(redo:), "z"),
            (strings.t("剪切", "Cut"), objc2::sel!(cut:), "x"),
            (strings.t("复制", "Copy"), objc2::sel!(copy:), "c"),
            (strings.t("粘贴", "Paste"), objc2::sel!(paste:), "v"),
            (
                strings.t("全选", "Select All"),
                objc2::sel!(selectAll:),
                "a",
            ),
        ] {
            if key == "x" || key == "a" {
                edit.addItem(&NSMenuItem::separatorItem(mtm));
            }
            // AppKit resolves these standard actions against the current first responder.
            unsafe {
                let item = edit.addItemWithTitle_action_keyEquivalent(
                    &NSString::from_str(title),
                    Some(action),
                    &NSString::from_str(key),
                );
                item.setTarget(None);
                if action == objc2::sel!(redo:) {
                    item.setKeyEquivalentModifierMask(
                        NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
                    );
                }
            }
        }
        NSApplication::sharedApplication(mtm).setMainMenu(Some(&main_menu));

        let status = Self {
            item,
            strings,
            indicator: Cell::new(None),
            _menu: menu,
            file_menu,
            open_item,
            pause_item,
            skip_item,
            update_item,
            app_update_item,
        };
        status.set_available_update(None);
        status.set_paused(false, strings);
        status
    }

    pub fn set_available_update(&self, tag: Option<&str>) {
        let title = match tag {
            Some(tag) if self.strings.zh() => format!("发现新版本 {tag}…"),
            Some(tag) => format!("Update Available ({tag})…"),
            None => self.strings.t("检查更新…", "Check for Updates…").to_owned(),
        };
        let title = NSString::from_str(&title);
        self.update_item.setTitle(&title);
        self.app_update_item.setTitle(&title);
    }

    pub fn set_status_indicator(&self, paused: bool, skip_next: bool, sequence_active: bool) {
        let state = (paused, skip_next, sequence_active);
        if self.indicator.get() == Some(state) {
            return;
        }
        let Some(button) = self.item.button(self.file_menu.mtm()) else {
            return;
        };
        self.indicator.set(Some(state));
        let strings = self.strings;
        let mut labels = vec!["Clipmini"];
        let mut symbol = "doc.on.clipboard";
        if paused {
            labels.push(strings.paused());
            symbol = "pause.circle.fill";
        }
        if skip_next {
            labels.push(strings.t("将跳过下一次复制", "Skipping next copy"));
            symbol = "forward.end.fill";
        }
        if sequence_active {
            labels.push(strings.t("顺序粘贴中", "Sequential paste active"));
            symbol = "list.number";
        }
        if labels.len() == 1 {
            labels.push(strings.t("剪贴板历史", "Clipboard history"));
        }
        let tip = NSString::from_str(&labels.join(" · "));
        let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str(symbol),
            Some(&tip),
        );
        if let Some(image) = &image {
            image.setTemplate(true);
            button.setTitle(ns_string!(""));
        } else {
            button.setTitle(ns_string!("C"));
        }
        button.setImage(image.as_deref());
        button.setAppearsDisabled(paused);
        button.setToolTip(Some(&tip));
    }

    pub(crate) fn perform_close_key_equivalent(&self, event: &NSEvent) -> bool {
        // Accessory apps have no visible application menu bar. Let the menu
        // item match the key equivalent and dispatch its native close action.
        self.file_menu.performKeyEquivalent(event)
    }

    pub fn set_shortcut(&self, action: Shortcut, hotkey: HotKey) {
        let item = match action {
            Shortcut::Panel => &self.open_item,
            Shortcut::Pause => &self.pause_item,
        };
        if let Some((key, mask)) = crate::macos::hotkey::menu_key_equivalent(&hotkey) {
            item.setKeyEquivalent(&NSString::from_str(&key));
            item.setKeyEquivalentModifierMask(mask);
        } else {
            item.setKeyEquivalent(ns_string!(""));
        }
    }

    pub fn set_paused(&self, paused: bool, strings: Strings) {
        let (_, skip, _) = self.indicator.get().unwrap_or_default();
        self.set_pause_state(paused, None, skip, strings);
    }

    pub fn set_pause_state(
        &self,
        paused: bool,
        until: Option<&str>,
        skip_next: bool,
        strings: Strings,
    ) {
        let (_, _, sequence) = self.indicator.get().unwrap_or_default();
        self.set_status_indicator(paused, skip_next, sequence);
        let title = match (paused, until) {
            (true, Some(time)) if strings.zh() => {
                format!("立即恢复记录（已暂停至 {time}）")
            }
            (true, Some(time)) => format!("Resume Now (Paused until {time})"),
            (true, None) => strings.t("立即恢复记录", "Resume Now").to_owned(),
            (false, _) => strings.pause_menu(false).to_owned(),
        };
        self.pause_item.setTitle(&NSString::from_str(&title));
        self.skip_item.setEnabled(!paused);
        self.skip_item.setState(if skip_next {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
    }
}
