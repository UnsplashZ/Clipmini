//! Three-page native settings window. Values are written to NSUserDefaults by
//! the application layer when the user applies them.

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AllocAnyThread, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSBackingStoreType, NSButton, NSButtonType, NSColor, NSControlStateValueOff,
    NSControlStateValueOn, NSFont, NSMenuItem, NSPopUpButton, NSTabView, NSTabViewItem,
    NSTextField, NSView, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{ns_string, MainThreadMarker, NSPoint, NSRect, NSSize, NSString};

use clipmini::constants::{DEFAULT_MAX_BYTES, MIB};
use clipmini::Retention;

use crate::config::{
    ClipboardAccess, TableMode, RETENTION_MAX_DAYS, RETENTION_MAX_ENTRIES, RETENTION_MIN_DAYS,
    RETENTION_MIN_ENTRIES, SETTINGS_HEIGHT, SETTINGS_WIDTH,
};
use crate::macos::login::LoginStatus;
use crate::macos::system;
use crate::ui::actions::Actions;
use crate::ui::strings::Strings;

fn as_any<T: objc2::Message>(value: &T) -> &AnyObject {
    unsafe { &*(value as *const T as *const AnyObject) }
}

fn label(mtm: MainThreadMarker, text: &str, frame: NSRect, bold: bool) -> Retained<NSTextField> {
    let field = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    field.setFrame(frame);
    let font = if bold {
        NSFont::boldSystemFontOfSize(NSFont::systemFontSize())
    } else {
        NSFont::systemFontOfSize(NSFont::smallSystemFontSize())
    };
    field.setFont(Some(&font));
    if !bold {
        field.setTextColor(Some(&NSColor::secondaryLabelColor()));
    }
    field
}

fn wrapping(mtm: MainThreadMarker, text: &str, frame: NSRect) -> Retained<NSTextField> {
    let field = NSTextField::wrappingLabelWithString(&NSString::from_str(text), mtm);
    field.setFrame(frame);
    field.setFont(Some(&NSFont::systemFontOfSize(
        NSFont::smallSystemFontSize(),
    )));
    field.setTextColor(Some(&NSColor::secondaryLabelColor()));
    field
}

fn button(
    mtm: MainThreadMarker,
    title: &str,
    action: objc2::runtime::Sel,
    actions: &Actions,
    frame: NSRect,
) -> Retained<NSButton> {
    let button = unsafe {
        NSButton::buttonWithTitle_target_action(
            &NSString::from_str(title),
            Some(as_any(actions)),
            Some(action),
            mtm,
        )
    };
    button.setFrame(frame);
    button.setBezelStyle(objc2_app_kit::NSBezelStyle::Push);
    button
}

fn value_field(mtm: MainThreadMarker, frame: NSRect, value: &str) -> Retained<NSTextField> {
    let field = NSTextField::initWithFrame(NSTextField::alloc(mtm), frame);
    field.setStringValue(&NSString::from_str(value));
    field.setEditable(true);
    field.setSelectable(true);
    field.setBezeled(true);
    field.setDrawsBackground(true);
    field
}

pub struct SettingsWindow {
    pub window: Retained<NSWindow>,
    clipboard_status: Retained<NSTextField>,
    clipboard_guidance: Retained<NSTextField>,
    access_button: Retained<NSButton>,
    accessibility_status: Retained<NSTextField>,
    shortcut_value: Retained<NSTextField>,
    shortcut_note: Retained<NSTextField>,
    record_button: Retained<NSButton>,
    login_checkbox: Retained<NSButton>,
    login_status: Retained<NSTextField>,
    pub entries_field: Retained<NSTextField>,
    pub days_field: Retained<NSTextField>,
    usage_label: Retained<NSTextField>,
    pub mode_popup: Retained<NSPopUpButton>,
    pub exclusions_popup: Retained<NSPopUpButton>,
    remove_button: Retained<NSButton>,
    pub exclusions_status: Retained<NSTextField>,
    settings_status: Retained<NSTextField>,
    _data_path: Retained<NSTextField>,
}

impl SettingsWindow {
    pub fn new(mtm: MainThreadMarker, actions: &Actions, strings: Strings) -> Self {
        let rect = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(SETTINGS_WIDTH, SETTINGS_HEIGHT),
        );
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect,
                NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setDelegate(Some(ProtocolObject::from_ref(actions)));
        window.setAutorecalculatesKeyViewLoop(true);
        window.setTitle(&NSString::from_str(
            strings.t("Clipmini 设置", "Clipmini Settings"),
        ));
        let content = window.contentView().expect("settings content view");

        let tab_view = NSTabView::initWithFrame(
            NSTabView::alloc(mtm),
            NSRect::new(
                NSPoint::new(16.0, 16.0),
                NSSize::new(SETTINGS_WIDTH - 32.0, SETTINGS_HEIGHT - 32.0),
            ),
        );

        let general = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(500.0, 400.0)),
        );
        let clipboard_title = label(
            mtm,
            strings.t("自动记录", "Automatic recording"),
            NSRect::new(NSPoint::new(20.0, 374.0), NSSize::new(460.0, 18.0)),
            true,
        );
        let clipboard_status = label(
            mtm,
            "",
            NSRect::new(NSPoint::new(20.0, 352.0), NSSize::new(460.0, 18.0)),
            false,
        );
        let clipboard_guidance = wrapping(
            mtm,
            "",
            NSRect::new(NSPoint::new(20.0, 316.0), NSSize::new(460.0, 34.0)),
        );
        let access_button = button(
            mtm,
            strings.t("启用剪贴板记录", "Enable clipboard recording"),
            objc2::sel!(enableRecording:),
            actions,
            NSRect::new(NSPoint::new(20.0, 280.0), NSSize::new(220.0, 28.0)),
        );
        let refresh = button(
            mtm,
            strings.t("重新检查", "Check Again"),
            objc2::sel!(refreshPermissions:),
            actions,
            NSRect::new(NSPoint::new(248.0, 280.0), NSSize::new(108.0, 28.0)),
        );

        let accessibility_title = label(
            mtm,
            strings.t("自动粘贴", "Automatic pasting"),
            NSRect::new(NSPoint::new(20.0, 246.0), NSSize::new(460.0, 18.0)),
            true,
        );
        let accessibility_guidance = wrapping(
            mtm,
            strings.t(
                "允许 Clipmini 控制其他应用，用于自动粘贴；不影响剪贴板记录。",
                "Allow Clipmini to control other apps for automatic pasting. Clipboard recording works independently.",
            ),
            NSRect::new(NSPoint::new(20.0, 206.0), NSSize::new(460.0, 36.0)),
        );
        let accessibility_status = wrapping(
            mtm,
            "",
            NSRect::new(NSPoint::new(20.0, 170.0), NSSize::new(230.0, 32.0)),
        );
        let accessibility_button = button(
            mtm,
            strings.t("系统控制权限…", "System Control Permissions…"),
            objc2::sel!(openAccessibilitySettings:),
            actions,
            NSRect::new(NSPoint::new(258.0, 172.0), NSSize::new(222.0, 28.0)),
        );
        let shortcut_title = label(
            mtm,
            strings.t("显示历史的快捷键", "Show history shortcut"),
            NSRect::new(NSPoint::new(20.0, 138.0), NSSize::new(460.0, 18.0)),
            true,
        );
        let default_display =
            crate::macos::hotkey::display(&crate::macos::hotkey::default_hotkey());
        let shortcut_value = label(
            mtm,
            &default_display,
            NSRect::new(NSPoint::new(20.0, 114.0), NSSize::new(140.0, 18.0)),
            false,
        );
        let record_button = button(
            mtm,
            strings.hotkey_record(),
            objc2::sel!(recordHotkey:),
            actions,
            NSRect::new(NSPoint::new(170.0, 110.0), NSSize::new(170.0, 28.0)),
        );
        record_button.setAccessibilityLabel(Some(&NSString::from_str(strings.hotkey_record())));
        let shortcut_note = wrapping(
            mtm,
            &strings.shortcut_note(&default_display),
            NSRect::new(NSPoint::new(20.0, 78.0), NSSize::new(460.0, 30.0)),
        );

        let login_title = label(
            mtm,
            strings.login_title(),
            NSRect::new(NSPoint::new(20.0, 56.0), NSSize::new(460.0, 18.0)),
            true,
        );
        let login_checkbox = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(strings.login_checkbox()),
                Some(as_any(actions)),
                Some(objc2::sel!(toggleLoginItem:)),
                mtm,
            )
        };
        login_checkbox.setButtonType(NSButtonType::Switch);
        login_checkbox.setFrame(NSRect::new(
            NSPoint::new(20.0, 33.0),
            NSSize::new(300.0, 20.0),
        ));
        login_checkbox.setState(NSControlStateValueOff);
        login_checkbox
            .setAccessibilityHelp(Some(&NSString::from_str(strings.login_checkbox_help())));
        let login_status = wrapping(
            mtm,
            "",
            NSRect::new(NSPoint::new(20.0, 4.0), NSSize::new(280.0, 28.0)),
        );
        login_status.setMaximumNumberOfLines(2);
        let login_button = button(
            mtm,
            strings.login_open_settings(),
            objc2::sel!(openLoginItemsSettings:),
            actions,
            NSRect::new(NSPoint::new(310.0, 4.0), NSSize::new(170.0, 28.0)),
        );

        for view in [
            &clipboard_title as &NSView,
            &clipboard_status,
            &clipboard_guidance,
            &access_button,
            &refresh,
            &accessibility_title,
            &accessibility_guidance,
            &accessibility_status,
            &accessibility_button,
            &shortcut_title,
            &shortcut_value,
            &record_button,
            &shortcut_note,
            &login_title,
            &login_checkbox,
            &login_status,
            &login_button,
        ] {
            general.addSubview(view);
        }

        let history = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(500.0, 400.0)),
        );
        let entries_title = label(
            mtm,
            strings.t("保留条数", "Entries kept"),
            NSRect::new(NSPoint::new(20.0, 374.0), NSSize::new(116.0, 18.0)),
            true,
        );
        let defaults = Retention::default();
        let entries_field = value_field(
            mtm,
            NSRect::new(NSPoint::new(144.0, 370.0), NSSize::new(80.0, 24.0)),
            &defaults.max_entries.to_string(),
        );
        let entries_hint = label(
            mtm,
            &format!("{RETENTION_MIN_ENTRIES}–{RETENTION_MAX_ENTRIES}"),
            NSRect::new(NSPoint::new(232.0, 374.0), NSSize::new(100.0, 18.0)),
            false,
        );
        let days_title = label(
            mtm,
            strings.t("保留天数", "Days kept"),
            NSRect::new(NSPoint::new(20.0, 338.0), NSSize::new(116.0, 18.0)),
            true,
        );
        let days_field = value_field(
            mtm,
            NSRect::new(NSPoint::new(144.0, 334.0), NSSize::new(80.0, 24.0)),
            &defaults.max_age_days.to_string(),
        );
        entries_field.setAccessibilityLabel(Some(&NSString::from_str(
            strings.t("保留条数", "Entries kept"),
        )));
        days_field.setAccessibilityLabel(Some(&NSString::from_str(
            strings.t("保留天数", "Days kept"),
        )));
        let days_hint = label(
            mtm,
            &format!("{RETENTION_MIN_DAYS}–{RETENTION_MAX_DAYS}"),
            NSRect::new(NSPoint::new(232.0, 338.0), NSSize::new(100.0, 18.0)),
            false,
        );
        let bytes_title = label(
            mtm,
            strings.t("历史内容上限", "History size limit"),
            NSRect::new(NSPoint::new(20.0, 302.0), NSSize::new(116.0, 18.0)),
            true,
        );
        let bytes_value = label(
            mtm,
            &format!("{} MiB", DEFAULT_MAX_BYTES / MIB),
            NSRect::new(NSPoint::new(144.0, 302.0), NSSize::new(120.0, 18.0)),
            false,
        );
        let usage_label = label(
            mtm,
            "",
            NSRect::new(NSPoint::new(20.0, 278.0), NSSize::new(460.0, 18.0)),
            false,
        );
        let mode_title = label(
            mtm,
            strings.t("表格记录", "Table recording"),
            NSRect::new(NSPoint::new(20.0, 236.0), NSSize::new(116.0, 18.0)),
            true,
        );
        let mode_popup = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(mtm),
            NSRect::new(NSPoint::new(144.0, 232.0), NSSize::new(220.0, 26.0)),
            false,
        );
        mode_popup.addItemWithTitle(&NSString::from_str(strings.t("文本优先", "Text first")));
        mode_popup.addItemWithTitle(&NSString::from_str(
            strings.t("保留格式", "Keep formatting"),
        ));
        mode_popup.setAccessibilityLabel(Some(&NSString::from_str(
            strings.t("表格记录", "Table recording"),
        )));
        let mode_hint = wrapping(
            mtm,
            strings.t(
                "只影响之后的 Excel 和 Numbers 复制。文本优先保存单元格文字和换行，不保留字体、颜色；保留格式可能让大表格复制变慢。",
                "Applies to future copies from Excel and Numbers. Text first saves cell text and line breaks only, without fonts, colors, or other formatting; keeping formatting can make large copies slower.",
            ),
            NSRect::new(NSPoint::new(20.0, 174.0), NSSize::new(460.0, 52.0)),
        );
        let apply_button = button(
            mtm,
            strings.t("保存设置", "Save"),
            objc2::sel!(applyHistorySettings:),
            actions,
            NSRect::new(NSPoint::new(20.0, 134.0), NSSize::new(120.0, 28.0)),
        );
        let clear_button = button(
            mtm,
            strings.t("清空历史…", "Clear History…"),
            objc2::sel!(clearFromSettings:),
            actions,
            NSRect::new(NSPoint::new(360.0, 134.0), NSSize::new(120.0, 28.0)),
        );
        let settings_status = label(
            mtm,
            "",
            NSRect::new(NSPoint::new(20.0, 106.0), NSSize::new(460.0, 18.0)),
            false,
        );
        for view in [
            &entries_title as &NSView,
            &entries_field,
            &entries_hint,
            &days_title,
            &days_field,
            &days_hint,
            &bytes_title,
            &bytes_value,
            &usage_label,
            &mode_title,
            &mode_popup,
            &mode_hint,
            &apply_button,
            &clear_button,
            &settings_status,
        ] {
            history.addSubview(view);
        }

        let privacy = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(500.0, 400.0)),
        );
        let exclusions_title = label(
            mtm,
            strings.t("排除的应用", "Excluded apps"),
            NSRect::new(NSPoint::new(20.0, 374.0), NSSize::new(460.0, 18.0)),
            true,
        );
        let exclusions_popup = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(mtm),
            NSRect::new(NSPoint::new(20.0, 336.0), NSSize::new(310.0, 26.0)),
            false,
        );
        exclusions_popup.setAccessibilityLabel(Some(&NSString::from_str(
            strings.t("排除的应用", "Excluded apps"),
        )));
        let add_button = button(
            mtm,
            strings.t("添加应用…", "Add App…"),
            objc2::sel!(addExclusion:),
            actions,
            NSRect::new(NSPoint::new(338.0, 335.0), NSSize::new(142.0, 28.0)),
        );
        let remove_button = button(
            mtm,
            strings.t("移除所选", "Remove Selected"),
            objc2::sel!(removeExclusion:),
            actions,
            NSRect::new(NSPoint::new(338.0, 299.0), NSSize::new(142.0, 28.0)),
        );
        let exclusions_hint = wrapping(
            mtm,
            strings.t(
                "添加应用时，可选择同时删除它已有的历史。",
                "When adding an app, you can also delete its saved history.",
            ),
            NSRect::new(NSPoint::new(20.0, 290.0), NSSize::new(310.0, 40.0)),
        );
        let exclusions_status = label(
            mtm,
            "",
            NSRect::new(NSPoint::new(20.0, 266.0), NSSize::new(460.0, 18.0)),
            false,
        );
        let data_title = label(
            mtm,
            strings.t("本地数据位置", "Local data location"),
            NSRect::new(NSPoint::new(20.0, 222.0), NSSize::new(460.0, 18.0)),
            true,
        );
        let data_path = wrapping(
            mtm,
            strings.t(
                "~/Library/Application Support/Clipmini/history.db",
                "~/Library/Application Support/Clipmini/history.db",
            ),
            NSRect::new(NSPoint::new(20.0, 198.0), NSSize::new(460.0, 20.0)),
        );
        let privacy_note = wrapping(
            mtm,
            strings.t(
                "历史只保存在这台 Mac，并自动加密；不上传、不联网。",
                "History stays encrypted on this Mac. Nothing is uploaded and the app stays offline.",
            ),
            NSRect::new(NSPoint::new(20.0, 128.0), NSSize::new(460.0, 56.0)),
        );
        for view in [
            &exclusions_title as &NSView,
            &exclusions_popup,
            &add_button,
            &remove_button,
            &exclusions_hint,
            &exclusions_status,
            &data_title,
            &data_path,
            &privacy_note,
        ] {
            privacy.addSubview(view);
        }

        for (index, (title, view)) in [
            (strings.t("通用", "General"), &general as &NSView),
            (strings.t("历史", "History"), &history),
            (strings.t("隐私", "Privacy"), &privacy),
        ]
        .into_iter()
        .enumerate()
        {
            let identifier = NSString::from_str(&format!("tab{index}"));
            let item = unsafe {
                NSTabViewItem::initWithIdentifier(
                    NSTabViewItem::alloc(),
                    Some(as_any(&*identifier)),
                )
            };
            item.setLabel(&NSString::from_str(title));
            item.setView(Some(view));
            tab_view.addTabViewItem(&item);
        }
        content.addSubview(&tab_view);
        window.center();

        Self {
            window,
            clipboard_status,
            clipboard_guidance,
            access_button,
            accessibility_status,
            shortcut_value,
            shortcut_note,
            record_button,
            login_checkbox,
            login_status,
            entries_field,
            days_field,
            usage_label,
            mode_popup,
            exclusions_popup,
            remove_button,
            exclusions_status,
            settings_status,
            _data_path: data_path,
        }
    }

    pub fn show(&self, mtm: MainThreadMarker) {
        self.window.makeKeyAndOrderFront(None);
        objc2_app_kit::NSApplication::sharedApplication(mtm).activate();
    }

    pub fn update_permissions(&self, access: ClipboardAccess, ax_trusted: bool, strings: Strings) {
        self.clipboard_status
            .setStringValue(&NSString::from_str(strings.clipboard_access_label(access)));
        self.clipboard_guidance
            .setStringValue(&NSString::from_str(strings.clipboard_guidance(access)));
        match access {
            ClipboardAccess::Default => {
                self.access_button.setTitle(&NSString::from_str(
                    strings.t("启用剪贴板记录", "Enable clipboard recording"),
                ));
                unsafe {
                    self.access_button
                        .setAction(Some(objc2::sel!(enableRecording:)));
                }
                self.access_button.setEnabled(true);
            }
            ClipboardAccess::Ask
            | ClipboardAccess::AlwaysDeny
            | ClipboardAccess::AlwaysAllow
            | ClipboardAccess::Unknown => {
                self.access_button.setTitle(&NSString::from_str(
                    strings.t("系统剪贴板权限…", "Clipboard Permissions…"),
                ));
                unsafe {
                    self.access_button
                        .setAction(Some(objc2::sel!(openClipboardSettings:)));
                }
                self.access_button.setEnabled(true);
            }
        }
        self.accessibility_status
            .setStringValue(&NSString::from_str(if ax_trusted {
                strings.t(
                    "已允许，可将历史内容粘贴回原来的应用。",
                    "Allowed. Paste history into the app you were using.",
                )
            } else {
                strings.t(
                    "未允许，选择历史后需按 ⌘V 手动粘贴。",
                    "Not allowed. Press ⌘V after choosing an entry.",
                )
            }));
    }

    pub fn update_shortcut(&self, display: &str, strings: Strings) {
        self.shortcut_value
            .setStringValue(&NSString::from_str(display));
        self.shortcut_note
            .setStringValue(&NSString::from_str(&strings.shortcut_note(display)));
    }

    pub fn set_recording(&self, recording: bool, strings: Strings) {
        let title = if recording {
            strings.hotkey_stop_recording()
        } else {
            strings.hotkey_record()
        };
        self.record_button.setTitle(&NSString::from_str(title));
        self.record_button
            .setAccessibilityLabel(Some(&NSString::from_str(title)));
    }

    pub fn set_shortcut_feedback(&self, text: &str) {
        self.shortcut_note.setStringValue(&NSString::from_str(text));
    }

    pub fn set_login_message(&self, text: &str) {
        self.login_status.setStringValue(&NSString::from_str(text));
    }

    pub fn update_login(&self, status: LoginStatus, strings: Strings) {
        let enabled = matches!(
            &status,
            LoginStatus::Enabled | LoginStatus::RequiresApproval
        );
        let supported = !matches!(&status, LoginStatus::NotFound);
        self.login_checkbox.setState(if enabled {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        self.login_checkbox.setEnabled(supported);
        self.login_status
            .setStringValue(&NSString::from_str(strings.login_status(status)));
    }

    pub fn update_history(
        &self,
        retention: Retention,
        mode: TableMode,
        usage: Option<(usize, u64)>,
        strings: Strings,
    ) {
        self.entries_field
            .setStringValue(&NSString::from_str(&retention.max_entries.to_string()));
        self.days_field
            .setStringValue(&NSString::from_str(&retention.max_age_days.to_string()));
        let usage_text = match usage {
            Some((entries, bytes)) => {
                let mib = bytes as f64 / (1024.0 * 1024.0);
                if strings.zh() {
                    format!("当前占用：{entries} 项，约 {mib:.1} MiB")
                } else {
                    format!("Currently using {entries} entries, about {mib:.1} MiB")
                }
            }
            None => strings
                .t("当前占用：读取中…", "Currently using: reading…")
                .to_owned(),
        };
        self.usage_label
            .setStringValue(&NSString::from_str(&usage_text));
        self.mode_popup.selectItemAtIndex(match mode {
            TableMode::TextFirst => 0,
            TableMode::RichText => 1,
        });
    }

    pub fn update_usage(&self, usage: Option<(usize, u64)>, strings: Strings) {
        let text = match usage {
            Some((entries, bytes)) => {
                let mib = bytes as f64 / (1024.0 * 1024.0);
                if strings.zh() {
                    format!("当前占用：{entries} 项，约 {mib:.1} MiB")
                } else {
                    format!("Currently using {entries} entries, about {mib:.1} MiB")
                }
            }
            None => strings
                .t("当前占用：读取中…", "Currently using: reading…")
                .to_owned(),
        };
        self.usage_label.setStringValue(&NSString::from_str(&text));
    }

    pub fn update_exclusions(&self, bundle_ids: &[String], strings: Strings) {
        self.exclusions_popup.removeAllItems();
        if bundle_ids.is_empty() {
            self.exclusions_popup.addItemWithTitle(&NSString::from_str(
                strings.t("未排除任何应用", "No excluded apps"),
            ));
            self.exclusions_popup.setEnabled(false);
            self.remove_button.setEnabled(false);
            self.exclusions_status.setStringValue(ns_string!(""));
        } else {
            self.exclusions_popup.setEnabled(true);
            self.remove_button.setEnabled(true);
            let menu = self
                .exclusions_popup
                .menu()
                .expect("exclusions popup has a menu");
            let mtm = MainThreadMarker::new().expect("exclusions update runs on the main thread");
            for bundle in bundle_ids {
                let name = system::app_name_for_bundle(bundle).unwrap_or_else(|| bundle.clone());
                let item = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        NSMenuItem::alloc(mtm),
                        &NSString::from_str(&name),
                        None,
                        ns_string!(""),
                    )
                };
                item.setToolTip(Some(&NSString::from_str(bundle)));
                menu.addItem(&item);
            }
            // Keep one item per excluded bundle ID, even when display names repeat.
            self.exclusions_popup.selectItemAtIndex(0);
            self.exclusions_status
                .setStringValue(&NSString::from_str(strings.t(
                    "来自列表应用的新复制不会被记录。",
                    "New copies from the listed apps are not recorded.",
                )));
        }
    }

    pub fn entries_value(&self) -> String {
        self.entries_field.stringValue().to_string()
    }

    pub fn days_value(&self) -> String {
        self.days_field.stringValue().to_string()
    }

    pub fn selected_table_mode(&self) -> TableMode {
        if self.mode_popup.indexOfSelectedItem() == 1 {
            TableMode::RichText
        } else {
            TableMode::TextFirst
        }
    }

    pub fn selected_exclusion(&self) -> Option<usize> {
        if !self.exclusions_popup.isEnabled() {
            return None;
        }
        let index = self.exclusions_popup.indexOfSelectedItem();
        (index >= 0).then_some(index as usize)
    }

    pub fn set_status(&self, text: Option<&str>) {
        match text {
            Some(text) => self
                .settings_status
                .setStringValue(&NSString::from_str(text)),
            None => self.settings_status.setStringValue(ns_string!("")),
        }
    }

    pub fn set_exclusions_status(&self, text: Option<&str>) {
        match text {
            Some(text) => self
                .exclusions_status
                .setStringValue(&NSString::from_str(text)),
            None => self.exclusions_status.setStringValue(ns_string!("")),
        }
    }
}
