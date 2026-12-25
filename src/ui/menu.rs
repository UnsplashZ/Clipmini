//! Native application menus and the menu-bar status item.

use std::cell::{Cell, RefCell};

use objc2::rc::Retained;
use objc2::runtime::Sel;
use objc2::MainThreadOnly;
use objc2_app_kit::{
    NSApplication, NSControlStateValueOff, NSControlStateValueOn, NSEvent, NSEventModifierFlags,
    NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem,
};
use objc2_foundation::{ns_string, MainThreadMarker, NSString};

use global_hotkey::hotkey::HotKey;

use crate::config::{FeedbackKind, Shortcut};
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
    capture_restriction: Cell<Option<&'static str>>,
    feedback: RefCell<Option<(FeedbackKind, String)>>,
    _menu: Retained<NSMenu>,
    file_menu: Retained<NSMenu>,
    open_item: Retained<NSMenuItem>,
    pub pause_item: Retained<NSMenuItem>,
    skip_item: Retained<NSMenuItem>,
    hide_previews_item: Retained<NSMenuItem>,
    error_item: Retained<NSMenuItem>,
    undo_item: Retained<NSMenuItem>,
    settings_item: Retained<NSMenuItem>,
    app_settings_item: Retained<NSMenuItem>,
}

impl StatusMenu {
    pub fn new(mtm: MainThreadMarker, actions: &Actions, strings: Strings) -> Self {
        let item = if cfg!(test) {
            NSStatusItem::new()
        } else {
            NSStatusBar::systemStatusBar()
                .statusItemWithLength(objc2_app_kit::NSVariableStatusItemLength)
        };
        Self::with_item(mtm, actions, strings, item)
    }

    fn with_item(
        mtm: MainThreadMarker,
        actions: &Actions,
        strings: Strings,
        item: Retained<NSStatusItem>,
    ) -> Self {
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);

        let add_settings_and_quit = |menu: &NSMenu| {
            let settings = add_action(
                menu,
                strings.t("设置…", "Settings…"),
                objc2::sel!(openSettings:),
                ns_string!(","),
                actions,
            );
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            add_action(
                menu,
                strings.t("退出 Clipmini", "Quit Clipmini"),
                objc2::sel!(quitApp:),
                ns_string!("q"),
                actions,
            );
            settings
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

        let undo_item = add_action(
            &menu,
            strings.t("撤销删除", "Undo Delete"),
            objc2::sel!(undoDelete:),
            ns_string!(""),
            actions,
        );
        undo_item.setHidden(true);
        let hide_previews_item = add_action(
            &menu,
            strings.t("隐藏预览", "Hide Previews"),
            objc2::sel!(toggleHidePreviews:),
            ns_string!(""),
            actions,
        );
        let error_item = add_action(
            &menu,
            strings.t("查看错误…", "Review Error…"),
            objc2::sel!(reviewError:),
            ns_string!(""),
            actions,
        );
        error_item.setHidden(true);
        let settings_item = add_settings_and_quit(&menu);
        item.setMenu(Some(&menu));

        let main_menu = NSMenu::new(mtm);
        let app_menu = add_submenu(&main_menu, ns_string!("Clipmini"), mtm);
        let app_settings_item = add_settings_and_quit(&app_menu);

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
            capture_restriction: Cell::new(None),
            feedback: RefCell::new(None),
            _menu: menu,
            file_menu,
            open_item,
            pause_item,
            skip_item,
            undo_item,
            hide_previews_item,
            error_item,
            settings_item,
            app_settings_item,
        };
        status.set_paused(false, strings);
        status
    }

    pub fn set_undo_available(&self, available: bool) {
        self.undo_item.setHidden(!available);
    }

    pub fn set_hide_previews(&self, hidden: bool) {
        self.hide_previews_item.setState(if hidden {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
    }

    pub fn set_error(&self, message: Option<&str>) {
        self.error_item.setHidden(message.is_none());
        self.error_item
            .setToolTip(message.map(NSString::from_str).as_deref());
        self.apply_indicator();
    }

    pub fn set_available_update(&self, tag: Option<&str>) {
        let title = match tag {
            Some(tag) if self.strings.zh() => format!("设置…（新版本 {tag}）"),
            Some(tag) => format!("Settings… ({tag} Available)"),
            None => self.strings.t("设置…", "Settings…").to_owned(),
        };
        let title = NSString::from_str(&title);
        self.settings_item.setTitle(&title);
        self.app_settings_item.setTitle(&title);
    }

    fn status_indicator(&self) -> (&'static str, String, bool) {
        let (paused, skip_next, sequence_active) = self.indicator.get().unwrap_or_default();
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
            labels.push(strings.t("逐项粘贴中", "Sequential paste active"));
            symbol = "list.number";
        }
        let restriction = self.capture_restriction.get();
        if let Some(reason) = restriction {
            labels.push(reason);
            if !paused && !skip_next && !sequence_active {
                symbol = "lock.fill";
            }
        }
        if labels.len() == 1 {
            labels.push(strings.t("剪贴板历史", "Clipboard history"));
        }
        if !self.error_item.isHidden() {
            if !paused && restriction.is_none() {
                symbol = "exclamationmark.triangle";
            }
            labels.push(self.strings.t("查看错误…", "Review Error…"));
        }
        let feedback = self.feedback.borrow();
        if let Some((kind, text)) = feedback.as_ref() {
            if !paused && restriction.is_none() && !skip_next && !sequence_active {
                symbol = match kind {
                    FeedbackKind::Success => "checkmark.circle",
                    FeedbackKind::Warning => "exclamationmark.triangle",
                };
            }
            labels.push(text);
        }
        (symbol, labels.join(" · "), paused)
    }

    pub fn set_capture_restriction(&self, reason: Option<&'static str>) {
        if self.capture_restriction.replace(reason) != reason {
            self.apply_indicator();
        }
    }

    pub fn set_status_indicator(&self, paused: bool, skip_next: bool, sequence_active: bool) {
        let state = (paused, skip_next, sequence_active);
        if self.indicator.get() == Some(state) {
            return;
        }
        self.indicator.set(Some(state));
        self.apply_indicator();
    }

    fn apply_indicator(&self) {
        let Some(button) = self.item.button(self.file_menu.mtm()) else {
            return;
        };
        let (symbol, tooltip, disabled) = self.status_indicator();
        let tip = NSString::from_str(&tooltip);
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
        button.setAppearsDisabled(disabled);
        button.setToolTip(Some(&tip));
    }

    pub fn flash_feedback(&self, text: &str, kind: FeedbackKind) {
        self.feedback.replace(Some((kind, text.to_owned())));
        self.apply_indicator();
    }

    pub fn clear_feedback(&self) {
        if self.feedback.take().is_some() {
            self.apply_indicator();
        }
    }

    pub(crate) fn perform_close_key_equivalent(&self, event: &NSEvent) -> bool {
        // Accessory apps have no visible application menu bar. Let the menu
        // item match the key equivalent and dispatch its native close action.
        self.file_menu.performKeyEquivalent(event)
    }

    pub fn set_shortcut(&self, action: Shortcut, hotkey: Option<HotKey>) {
        let item = match action {
            Shortcut::Panel => &self.open_item,
            Shortcut::Pause => &self.pause_item,
            Shortcut::PlainPaste => return,
        };
        if let Some((key, mask)) = hotkey
            .as_ref()
            .and_then(crate::macos::hotkey::menu_key_equivalent)
        {
            item.setKeyEquivalent(&NSString::from_str(&key));
            item.setKeyEquivalentModifierMask(mask);
        } else {
            item.setKeyEquivalent(ns_string!(""));
            item.setKeyEquivalentModifierMask(NSEventModifierFlags::empty());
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
        let action = strings.pause_menu(paused);
        let title = match (paused, until) {
            (true, Some(time)) if strings.zh() => format!("{action}（暂停至 {time}）"),
            (true, Some(time)) => format!("{action} (until {time})"),
            _ => action.to_owned(),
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn titles(menu: &NSMenu) -> Vec<String> {
        menu.itemArray()
            .iter()
            .map(|item| {
                if item.isSeparatorItem() {
                    "-".to_owned()
                } else {
                    item.title().to_string()
                }
            })
            .collect()
    }

    pub fn check_menus(mtm: MainThreadMarker, actions: &Actions, strings: Strings) {
        let status = StatusMenu::with_item(mtm, actions, strings, NSStatusItem::new());
        let menu = status.item.menu(mtm).unwrap();
        let main = NSApplication::sharedApplication(mtm).mainMenu().unwrap();
        let app = main.itemAtIndex(0).unwrap().submenu().unwrap();
        let settings = strings.t("设置…", "Settings…");
        let quit = strings.t("退出 Clipmini", "Quit Clipmini");
        assert_eq!(
            titles(&menu),
            [
                strings.t("打开历史", "Open History"),
                "-",
                strings.t("暂停记录", "Pause Recording"),
                strings.t("定时暂停", "Pause for"),
                strings.t("跳过下一次复制", "Skip Next Copy"),
                "-",
                strings.t("清理历史", "Clear History"),
                "-",
                strings.t("撤销删除", "Undo Delete"),
                strings.t("隐藏预览", "Hide Previews"),
                strings.t("查看错误…", "Review Error…"),
                settings,
                "-",
                quit,
            ]
        );
        assert_eq!(titles(&app), [settings, "-", quit]);
        assert!(status.undo_item.isHidden());
        status.set_undo_available(true);
        assert!(!status.undo_item.isHidden());
        assert_eq!(status.undo_item.action(), Some(objc2::sel!(undoDelete:)));
        status.set_undo_available(false);
        assert!(status.undo_item.isHidden());
        assert!(status.error_item.isHidden());
        status.set_error(Some("failed"));
        assert!(!status.error_item.isHidden());
        assert_eq!(status.status_indicator().0, "exclamationmark.triangle");
        status.set_paused(true, strings);
        assert_eq!(status.status_indicator().0, "pause.circle.fill");
        status.set_paused(false, strings);
        status.set_capture_restriction(Some(strings.locked()));
        let (symbol, tip, _) = status.status_indicator();
        assert_eq!(symbol, "lock.fill");
        assert!(tip.contains(strings.locked()));
        assert!(!status.error_item.isHidden());
        status.set_capture_restriction(None);
        status.set_error(None);
        assert!(status.error_item.isHidden());
        status.set_hide_previews(true);
        assert_eq!(status.hide_previews_item.state(), NSControlStateValueOn);
        status.set_hide_previews(false);
        assert_eq!(status.hide_previews_item.state(), NSControlStateValueOff);
        for (action, index, modifiers) in [
            (Shortcut::Panel, 0, NSEventModifierFlags::Shift),
            (
                Shortcut::Pause,
                2,
                NSEventModifierFlags::Control | NSEventModifierFlags::Option,
            ),
        ] {
            status.set_shortcut(action, crate::macos::hotkey::default_hotkey(action));
            let item = menu.itemAtIndex(index).unwrap();
            assert_eq!(item.keyEquivalent().to_string(), "v");
            assert_eq!(
                item.keyEquivalentModifierMask(),
                modifiers | NSEventModifierFlags::Command
            );
            status.set_shortcut(action, None);
            assert_eq!(item.keyEquivalent().to_string(), "");
            assert!(item.keyEquivalentModifierMask().is_empty());
        }
        for item in [menu.itemAtIndex(13).unwrap(), app.itemAtIndex(2).unwrap()] {
            assert_eq!(item.action(), Some(objc2::sel!(quitApp:)));
            assert_eq!(item.keyEquivalent().to_string(), "q");
        }
        let submenu = |index| menu.itemAtIndex(index).unwrap().submenu().unwrap();
        assert_eq!(
            titles(&submenu(3)),
            [
                strings.t("5 分钟", "5 Minutes"),
                strings.t("15 分钟", "15 Minutes"),
                strings.t("1 小时", "1 Hour")
            ]
        );
        assert_eq!(
            titles(&submenu(6)),
            [
                strings.t("最近一小时…", "Last Hour…"),
                strings.t("今天…", "Today…"),
                "-",
                strings.t("清空全部历史…", "Clear All History…")
            ]
        );
        for tag in [Some("v1.2.3"), None] {
            status.set_available_update(tag);
            let expected = if tag.is_some() {
                strings.t("设置…（新版本 v1.2.3）", "Settings… (v1.2.3 Available)")
            } else {
                settings
            };
            for item in [menu.itemAtIndex(11).unwrap(), app.itemAtIndex(0).unwrap()] {
                assert_eq!(item.title().to_string(), expected);
                assert_eq!(item.action(), Some(objc2::sel!(openSettings:)));
                assert_eq!(item.keyEquivalent().to_string(), ",");
            }
        }
        status.set_pause_state(true, Some("12:34"), false, strings);
        assert_eq!(
            status.pause_item.title().to_string(),
            strings.t("恢复记录（暂停至 12:34）", "Resume Recording (until 12:34)")
        );
        assert!(!status.skip_item.isEnabled());
        status.set_paused(true, strings);
        assert_eq!(
            status.pause_item.title().to_string(),
            strings.pause_menu(true)
        );
        status.set_paused(false, strings);
        assert!(status.skip_item.isEnabled());
        for (kind, idle) in [
            (FeedbackKind::Success, "checkmark.circle"),
            (FeedbackKind::Warning, "exclamationmark.triangle"),
        ] {
            status.flash_feedback("message", kind);
            for (paused, skip, sequence, symbol) in [
                (false, false, false, idle),
                (true, false, false, "pause.circle.fill"),
                (false, true, false, "forward.end.fill"),
                (false, false, true, "list.number"),
                (true, true, true, "list.number"),
            ] {
                status.set_status_indicator(paused, skip, sequence);
                let (actual, tip, disabled) = status.status_indicator();
                assert_eq!(actual, symbol);
                assert!(tip.ends_with(" · message"));
                assert_eq!(disabled, paused);
            }
            status.set_status_indicator(false, false, true);
            status.clear_feedback();
            assert_eq!(status.status_indicator().0, "list.number");
        }
        let (_, tip, _) = status.status_indicator();
        assert_eq!(
            tip,
            strings.t(
                "Clipmini · 逐项粘贴中",
                "Clipmini · Sequential paste active"
            )
        );
    }
}
