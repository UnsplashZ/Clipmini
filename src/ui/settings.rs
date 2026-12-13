//! Three-page native settings window. The application validates and saves edits.

use std::cell::Cell;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass, MainThreadOnly, Message};
use objc2_app_kit::{
    NSAccessibility, NSApplication, NSBackingStoreType, NSBox, NSBoxType, NSButton, NSButtonType,
    NSColor, NSControlStateValueOff, NSControlStateValueOn, NSControlTextEditingDelegate, NSEvent,
    NSEventType, NSFont, NSMenuItem, NSPopUpButton, NSSlider, NSTabView, NSTabViewDelegate,
    NSTabViewItem, NSTextAlignment, NSTextField, NSTextFieldDelegate, NSView, NSWindow,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect,
    NSSize, NSString,
};

use clipmini::constants::{DEFAULT_MAX_BYTES, MIB};
use clipmini::Retention;

use crate::config::{
    ClipboardAccess, Shortcut, TableMode, RETENTION_MAX_DAYS, RETENTION_MAX_ENTRIES,
    RETENTION_MIN_DAYS, RETENTION_MIN_ENTRIES, SCALE_MAX, SCALE_MIN, SCALE_STEP, SETTINGS_HEIGHT,
    SETTINGS_WIDTH, VISIBLE_ROWS,
};
use crate::macos::login::LoginStatus;
use crate::macos::system;
use crate::ui::actions::Actions;
use crate::ui::strings::Strings;

fn as_any<T: objc2::Message>(value: &T) -> &AnyObject {
    unsafe { &*(value as *const T as *const AnyObject) }
}

// Each tab uses the same top-down baseline grid inside AppKit's tab content rect.
struct Page {
    view: Retained<NSView>,
    width: f64,
    height: f64,
}

impl Page {
    const INSET: f64 = 24.0;
    const CONTROL: f64 = 224.0;
    const ROW: f64 = 38.0;
    const FIRST: f64 = 58.0;
    const SECOND: f64 = 248.0;

    fn new(tabs: &NSTabView, first: &str, second: &str) -> Self {
        let size = tabs.contentRect().size;
        let view =
            NSView::initWithFrame(NSView::alloc(tabs.mtm()), NSRect::new(NSPoint::ZERO, size));
        let page = Self {
            view,
            width: size.width - 2.0 * Self::INSET,
            height: size.height,
        };
        for (text, row) in [(first, Self::FIRST), (second, Self::SECOND)] {
            let title = page.label(text, page.leading(row - 34.0, page.width, 20.0));
            title.setFont(Some(
                &NSFont::boldSystemFontOfSize(NSFont::systemFontSize()),
            ));
        }
        let divider = NSBox::initWithFrame(
            NSBox::alloc(tabs.mtm()),
            page.leading(Self::SECOND - 58.0, page.width, 1.0),
        );
        divider.setBoxType(NSBoxType::Separator);
        page.view.addSubview(&divider);
        page
    }

    fn leading(&self, y: f64, width: f64, height: f64) -> NSRect {
        NSRect::new(
            NSPoint::new(Self::INSET, (self.height - y - height / 2.0).round()),
            NSSize::new(width, height),
        )
    }

    fn trailing(&self, y: f64, width: f64, height: f64) -> NSRect {
        let mut frame = self.leading(y, width, height);
        frame.origin.x += self.width - width;
        frame
    }

    fn control(&self, y: f64) -> NSRect {
        self.trailing(y, Self::CONTROL, 28.0)
    }

    fn label(&self, text: &str, frame: NSRect) -> Retained<NSTextField> {
        let field = NSTextField::labelWithString(&NSString::from_str(text), self.view.mtm());
        field.setFrame(frame);
        self.view.addSubview(&field);
        field
    }

    fn row(&self, y: f64, text: &str) {
        self.label(
            text,
            self.leading(y, self.width - Self::CONTROL - 12.0, 18.0),
        );
    }

    fn note(&self, text: &str, y: f64) -> Retained<NSTextField> {
        let field =
            NSTextField::wrappingLabelWithString(&NSString::from_str(text), self.view.mtm());
        field.setFont(Some(&NSFont::systemFontOfSize(
            NSFont::smallSystemFontSize(),
        )));
        field.setTextColor(Some(&NSColor::secondaryLabelColor()));
        field.setFrame(self.leading(y, self.width, 32.0));
        self.view.addSubview(&field);
        field
    }

    fn popup(&self, title: &str, frame: NSRect) -> Retained<NSPopUpButton> {
        let popup = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(self.view.mtm()),
            frame,
            false,
        );
        popup.setAccessibilityLabel(Some(&NSString::from_str(title)));
        self.view.addSubview(&popup);
        popup
    }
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

fn value_field(page: &Page, y: f64, title: &str, range: String) -> Retained<NSTextField> {
    page.row(y, title);
    let hint = page.label(&range, page.trailing(y, Page::CONTROL, 18.0));
    hint.setTextColor(Some(&NSColor::secondaryLabelColor()));
    hint.setFont(Some(&NSFont::systemFontOfSize(
        NSFont::smallSystemFontSize(),
    )));
    let field = NSTextField::initWithFrame(
        NSTextField::alloc(page.view.mtm()),
        page.trailing(y, 100.0, 24.0),
    );
    field.setAlignment(NSTextAlignment::Right);
    field.setAccessibilityLabel(Some(&NSString::from_str(title)));
    field.setAccessibilityHelp(Some(&NSString::from_str(&range)));
    page.view.addSubview(&field);
    field.setEditable(true);
    field.setSelectable(true);
    field.setBezeled(true);
    field.setDrawsBackground(true);
    field
}

pub(crate) fn present(window: &NSWindow, mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    app.activate();
    window.makeKeyAndOrderFront(None);
    if !app.isActive() {
        // Accessory app activation can lag the window ordering request.
        window.orderFrontRegardless();
    }
}

struct HistoryFields {
    entries: Retained<NSTextField>,
    days: Retained<NSTextField>,
    mode: Retained<NSPopUpButton>,
    actions: Retained<Actions>,
    status: Retained<NSTextField>,
    saved: Cell<Option<(Retention, TableMode)>>,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = HistoryFields]
    struct HistoryEditor;

    unsafe impl NSObjectProtocol for HistoryEditor {}
    unsafe impl NSTextFieldDelegate for HistoryEditor {}
    unsafe impl NSControlTextEditingDelegate for HistoryEditor {
        #[unsafe(method(controlTextDidChange:))]
        fn text_changed(&self, _notification: &NSNotification) {
            self.ivars().status.setStringValue(ns_string!(""));
        }

        #[unsafe(method(controlTextDidEndEditing:))]
        fn editing_ended(&self, _notification: &NSNotification) {
            self.apply_if_changed(&self.ivars().actions);
        }
    }

    unsafe impl NSTabViewDelegate for HistoryEditor {
        #[unsafe(method(tabView:willSelectTabViewItem:))]
        fn tab_will_change(&self, tabs: &NSTabView, _item: Option<&NSTabViewItem>) {
            if let (Some(_), Some(window)) = (self.active_field(), tabs.window()) {
                window.makeFirstResponder(None);
            }
        }
    }
);

fn field_value(field: &NSTextField) -> String {
    field
        .currentEditor()
        .map_or_else(|| field.stringValue(), |editor| editor.string())
        .to_string()
}

impl HistoryEditor {
    fn mode(&self) -> TableMode {
        if self.ivars().mode.indexOfSelectedItem() == 1 {
            TableMode::RichText
        } else {
            TableMode::TextFirst
        }
    }

    fn active_field(&self) -> Option<&NSTextField> {
        let fields = self.ivars();
        [&*fields.entries, &*fields.days]
            .into_iter()
            .find(|field| field.currentEditor().is_some())
    }

    fn changed(&self) -> bool {
        let fields = self.ivars();
        let Some((retention, mode)) = fields.saved.get() else {
            return false;
        };
        field_value(&fields.entries).trim().parse() != Ok(retention.max_entries)
            || field_value(&fields.days).trim().parse() != Ok(retention.max_age_days)
            || self.mode() != mode
    }

    fn apply_if_changed(&self, actions: &Actions) {
        if self.changed() {
            // Actions validates synchronously and updates `saved` only on success.
            unsafe {
                NSApplication::sharedApplication(self.mtm()).sendAction_to_from(
                    objc2::sel!(applyHistorySettings:),
                    Some(actions),
                    Some(self),
                );
            }
        }
    }

    fn display(&self, retention: Retention, mode: TableMode) {
        let fields = self.ivars();
        fields
            .entries
            .setStringValue(&NSString::from_str(&retention.max_entries.to_string()));
        fields
            .days
            .setStringValue(&NSString::from_str(&retention.max_age_days.to_string()));
        fields.mode.selectItemAtIndex(mode as isize);
    }
}

define_class!(
    #[unsafe(super = NSWindow)]
    #[thread_kind = MainThreadOnly]
    #[ivars = Retained<HistoryEditor>]
    struct ClipSettingsWindow;

    impl ClipSettingsWindow {
        #[unsafe(method(sendEvent:))]
        fn send_event(&self, event: &NSEvent) {
            // Clicking a label or empty space doesn't normally move AppKit's field editor.
            if event.r#type() == NSEventType::LeftMouseDown {
                if let Some(field) = self.ivars().active_field() {
                    let point = field.convertPoint_fromView(event.locationInWindow(), None);
                    if !objc2_foundation::NSMouseInRect(point, field.bounds(), field.isFlipped()) {
                        self.makeFirstResponder(None);
                    }
                }
            }
            unsafe { msg_send![super(self), sendEvent: event] }
        }
    }
);

pub struct SettingsWindow {
    pub window: Retained<NSWindow>,
    access_button: Retained<NSButton>,
    accessibility_status: Retained<NSTextField>,
    accessibility_button: Retained<NSButton>,
    shortcut_fields: [Retained<NSButton>; 2],
    shortcut_note: Retained<NSTextField>,
    login_checkbox: Retained<NSButton>,
    login_button: Retained<NSButton>,
    login_status: Retained<NSTextField>,
    auto_check_updates: Retained<NSButton>,
    scale_slider: Retained<NSSlider>,
    scale_popup: Retained<NSPopUpButton>,
    history: Retained<HistoryEditor>,
    usage_label: Retained<NSTextField>,
    exclusions_popup: Retained<NSPopUpButton>,
    remove_button: Retained<NSButton>,
    exclusions_status: Retained<NSTextField>,
}

impl SettingsWindow {
    pub fn new(mtm: MainThreadMarker, actions: &Actions, strings: Strings) -> Self {
        let height = SETTINGS_HEIGHT + Page::ROW + Page::INSET;
        let tab_view = NSTabView::initWithFrame(
            NSTabView::alloc(mtm),
            NSRect::new(
                NSPoint::new(16.0, 16.0),
                NSSize::new(SETTINGS_WIDTH - 32.0, height - 32.0),
            ),
        );

        let general = Page::new(
            &tab_view,
            strings.t("启动与权限", "Startup & Permissions"),
            strings.t("面板与快捷键", "Panel & Shortcuts"),
        );
        let first = Page::FIRST;
        let second = Page::SECOND;
        let row = Page::ROW;
        let login_checkbox = unsafe {
            NSButton::checkboxWithTitle_target_action(
                &NSString::from_str(strings.login_title()),
                Some(as_any(actions)),
                Some(objc2::sel!(toggleLoginItem:)),
                mtm,
            )
        };
        login_checkbox.setFrame(general.leading(first, 190.0, 24.0));
        login_checkbox
            .setAccessibilityHelp(Some(&NSString::from_str(strings.login_checkbox_help())));
        let login_button = button(
            mtm,
            strings.login_open_settings(),
            objc2::sel!(openLoginItemsSettings:),
            actions,
            general.control(first),
        );
        let login_status = general.note("", first + 32.0);
        let updates_y = first + 66.0;
        let auto_check_updates = unsafe {
            NSButton::checkboxWithTitle_target_action(
                &NSString::from_str(strings.t("自动检查更新", "Automatically check for updates")),
                Some(actions),
                Some(objc2::sel!(toggleAutoCheckUpdates:)),
                mtm,
            )
        };
        auto_check_updates.setFrame(general.leading(updates_y, general.width, 24.0));
        auto_check_updates.setAccessibilityHelp(Some(&NSString::from_str(strings.t(
            "定期静默查询 GitHub 公开发行版本，发现新正式版时在菜单栏提示。",
            "Periodically check public GitHub releases and notify in the menu bar when a new stable version is available.",
        ))));
        let access_y = updates_y + row;
        general.row(access_y, strings.t("辅助功能权限", "Accessibility"));
        let accessibility_status = general.label("", general.trailing(access_y, 110.0, 18.0));
        accessibility_status.setAlignment(NSTextAlignment::Right);
        accessibility_status.setTextColor(Some(&NSColor::secondaryLabelColor()));
        let accessibility_button = button(
            mtm,
            strings.t("打开系统设置…", "Open System Settings…"),
            objc2::sel!(openAccessibilitySettings:),
            actions,
            general.trailing(access_y, 176.0, 28.0),
        );
        accessibility_button.setAccessibilityHelp(Some(&NSString::from_str(strings.t(
            "允许 Clipmini 自动粘贴到其他应用。",
            "Allow Clipmini to paste into other apps.",
        ))));
        for view in [
            &login_checkbox as &NSView,
            &login_button,
            &auto_check_updates,
            &accessibility_button,
        ] {
            general.view.addSubview(view);
        }

        let scale_title = strings.t("历史面板缩放", "History panel scale");
        general.row(second, scale_title);
        let scale_slider = unsafe {
            NSSlider::sliderWithValue_minValue_maxValue_target_action(
                100.0,
                SCALE_MIN as f64,
                SCALE_MAX as f64,
                Some(as_any(actions)),
                Some(objc2::sel!(slidePanelScale:)),
                mtm,
            )
        };
        let mut track = general.control(second);
        let menu_width = 80.0;
        track.size.width -= menu_width + 12.0;
        scale_slider.setFrame(track);
        scale_slider.setNumberOfTickMarks((SCALE_MAX - SCALE_MIN) / SCALE_STEP + 1);
        scale_slider.setAllowsTickMarkValuesOnly(true);
        scale_slider.setContinuous(true);
        scale_slider.setAccessibilityLabel(Some(&NSString::from_str(scale_title)));
        general.view.addSubview(&scale_slider);
        let scale_popup = general.popup(
            strings.t("缩放比例", "Scale percentage"),
            general.trailing(second, menu_width, 28.0),
        );
        for percent in (SCALE_MIN..=SCALE_MAX).step_by(SCALE_STEP as usize) {
            scale_popup.addItemWithTitle(&NSString::from_str(&format!("{percent}%")));
            scale_popup.lastItem().unwrap().setTag(percent);
        }
        unsafe {
            scale_popup.setTarget(Some(as_any(actions)));
            scale_popup.setAction(Some(objc2::sel!(choosePanelScale:)));
        }
        let rows_title = strings.t("每页显示条数", "Items per page");
        general.row(second + row, rows_title);
        let rows_popup =
            general.popup(rows_title, general.trailing(second + row, menu_width, 28.0));
        for count in VISIBLE_ROWS {
            rows_popup.addItemWithTitle(&NSString::from_str(&count.to_string()));
            rows_popup.lastItem().unwrap().setTag(count as isize);
        }
        rows_popup.selectItemWithTag(crate::macos::defaults::visible_rows() as isize);
        unsafe {
            rows_popup.setTarget(Some(as_any(actions)));
            rows_popup.setAction(Some(objc2::sel!(chooseVisibleRows:)));
        }

        let shortcut_fields = Shortcut::ALL.map(|action| {
            let (title, y, selector) = match action {
                Shortcut::Panel => (
                    strings.t("显示或隐藏历史面板", "Show or hide history"),
                    second + 2.0 * row,
                    objc2::sel!(recordHotkey:),
                ),
                Shortcut::Pause => (
                    strings.t("暂停或继续记录", "Pause or resume recording"),
                    second + 3.0 * row,
                    objc2::sel!(recordPauseHotkey:),
                ),
            };
            general.row(y, title);
            let field = button(mtm, "", selector, actions, general.control(y));
            field.setButtonType(NSButtonType::PushOnPushOff);
            field.setAccessibilityLabel(Some(&NSString::from_str(title)));
            field.setAccessibilityHelp(Some(&NSString::from_str(strings.hotkey_recording())));
            general.view.addSubview(&field);
            field
        });
        let shortcut_note = general.note("", second + 3.0 * row + 34.0);

        let history = Page::new(
            &tab_view,
            strings.t("保留规则", "Retention"),
            strings.t("表格复制", "Spreadsheet Copies"),
        );
        let entries_field = value_field(
            &history,
            first,
            strings.t("保留条数", "Maximum entries"),
            format!("{RETENTION_MIN_ENTRIES}–{RETENTION_MAX_ENTRIES}"),
        );
        let days_field = value_field(
            &history,
            first + row,
            strings.t("保留天数", "Days to keep"),
            format!("{RETENTION_MIN_DAYS}–{RETENTION_MAX_DAYS}"),
        );
        let usage_label = history.note("", first + 2.0 * row);
        let mode_title = strings.t("记录方式", "Save as");
        history.row(second, mode_title);
        let mode_popup = history.popup(mode_title, history.control(second));
        mode_popup.addItemWithTitle(&NSString::from_str(strings.t("文本优先", "Text first")));
        mode_popup.addItemWithTitle(&NSString::from_str(
            strings.t("保留格式", "Keep formatting"),
        ));
        history.note(
            strings.t(
                "适用于新复制的 Excel、Numbers 和已识别的 WPS 表格。大表格建议选择“文本优先”。",
                "Applies to new Excel, Numbers, and recognized WPS spreadsheet copies. Choose Text first for large tables.",
            ),
            second + row,
        );
        let clear_button = button(
            mtm,
            strings.t("清空历史…", "Clear History…"),
            objc2::sel!(clearFromSettings:),
            actions,
            history.leading(second + 2.0 * row + 6.0, 130.0, 28.0),
        );
        history.view.addSubview(&clear_button);
        let settings_status = history.note("", second + 3.0 * row + 6.0);

        let editor = HistoryEditor::alloc(mtm).set_ivars(HistoryFields {
            entries: entries_field,
            days: days_field,
            mode: mode_popup,
            actions: actions.retain(),
            status: settings_status,
            saved: Cell::new(None),
        });
        let editor: Retained<HistoryEditor> = unsafe { msg_send![super(editor), init] };
        tab_view.setDelegate(Some(ProtocolObject::from_ref(&*editor)));
        unsafe {
            let fields = editor.ivars();
            let delegate = ProtocolObject::from_ref(&*editor);
            fields.entries.setDelegate(Some(delegate));
            fields.days.setDelegate(Some(delegate));
            fields.mode.setTarget(Some(actions));
            fields
                .mode
                .setAction(Some(objc2::sel!(applyHistorySettings:)));
        }

        let privacy = Page::new(
            &tab_view,
            strings.t("记录范围", "Recording"),
            strings.t("本地数据", "Local Data"),
        );
        let title = strings.t("排除的应用", "Excluded apps");
        privacy.row(first, title);
        let exclusions_popup = privacy.popup(title, privacy.control(first));
        let mut add_frame = privacy.control(first + row);
        add_frame.size.width = 108.0;
        let add_button = button(
            mtm,
            strings.t("添加应用…", "Add App…"),
            objc2::sel!(addExclusion:),
            actions,
            add_frame,
        );
        let remove_button = button(
            mtm,
            strings.t("移除所选", "Remove"),
            objc2::sel!(removeExclusion:),
            actions,
            privacy.trailing(first + row, 108.0, 28.0),
        );
        privacy.view.addSubview(&add_button);
        privacy.view.addSubview(&remove_button);
        let exclusions_status = privacy.note("", first + 2.0 * row);
        privacy.row(second, strings.t("历史记录", "History"));
        let storage = privacy.label(
            strings.t("仅在这台 Mac 上加密保存", "Encrypted on this Mac only"),
            privacy.trailing(second, Page::CONTROL, 18.0),
        );
        storage.setAlignment(NSTextAlignment::Right);
        storage.setTextColor(Some(&NSColor::secondaryLabelColor()));
        let data_path = privacy.note(
            "~/Library/Application Support/Clipmini/history.db",
            second + row,
        );
        data_path.setSelectable(true);
        data_path.setAccessibilityLabel(Some(&NSString::from_str(
            strings.t("本地数据位置", "Local data location"),
        )));
        let access_button = button(
            mtm,
            "",
            objc2::sel!(enableRecording:),
            actions,
            privacy.trailing(second + 2.0 * row, Page::CONTROL, 28.0),
        );
        privacy.view.addSubview(&access_button);

        for (index, (title, view)) in [
            (strings.t("通用", "General"), &general.view),
            (strings.t("历史", "History"), &history.view),
            (strings.t("隐私", "Privacy"), &privacy.view),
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
        let rect = NSRect::new(NSPoint::ZERO, NSSize::new(SETTINGS_WIDTH, height));
        let this = ClipSettingsWindow::alloc(mtm).set_ivars(editor.clone());
        let window: Retained<ClipSettingsWindow> = unsafe {
            msg_send![
                super(this),
                initWithContentRect: rect,
                styleMask: NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        };
        let window = window.into_super();
        unsafe { window.setReleasedWhenClosed(false) };
        window.setDelegate(Some(ProtocolObject::from_ref(actions)));
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::Auxiliary
                | NSWindowCollectionBehavior::MoveToActiveSpace
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        window.setAutorecalculatesKeyViewLoop(true);
        window.setTitle(&NSString::from_str(
            strings.t("Clipmini 设置", "Clipmini Settings"),
        ));
        let content = window.contentView().expect("settings content view");
        content.addSubview(&tab_view);
        window.center();

        let settings = Self {
            window,
            scale_slider,
            scale_popup,
            access_button,
            accessibility_status,
            accessibility_button,
            shortcut_fields,
            shortcut_note,
            login_checkbox,
            login_button,
            login_status,
            auto_check_updates,
            history: editor,
            usage_label,
            exclusions_popup,
            remove_button,
            exclusions_status,
        };
        settings.update_auto_check_updates(crate::macos::defaults::auto_check_updates());
        settings.update_scale(crate::macos::defaults::panel_scale());
        settings
    }

    pub fn update_scale(&self, percent: isize) {
        self.scale_slider.setIntegerValue(percent);
        self.scale_slider
            .setAccessibilityValueDescription(Some(&NSString::from_str(&format!("{percent}%"))));
        self.scale_popup.selectItemWithTag(percent);
    }

    pub fn update_permissions(&self, access: ClipboardAccess, ax_trusted: bool, strings: Strings) {
        let action = strings.clipboard_action(access);
        self.access_button.setHidden(action.is_none());
        if let Some(title) = action {
            self.access_button.setTitle(&NSString::from_str(title));
        }
        self.accessibility_button.setHidden(ax_trusted);
        self.accessibility_status
            .setStringValue(&NSString::from_str(if ax_trusted {
                strings.t("已授权", "Authorized")
            } else {
                strings.t("未授权", "Not authorized")
            }));
        let mut frame = self.accessibility_status.frame();
        let button = self.accessibility_button.frame();
        frame.origin.x =
            button.origin.x - frame.size.width + if ax_trusted { button.size.width } else { -12.0 };
        self.accessibility_status.setFrame(frame);
    }

    pub fn hits_shortcut(&self, action: Shortcut, event: &objc2_app_kit::NSEvent) -> bool {
        if event.window(self.window.mtm()).as_deref() != Some(&*self.window) {
            return false;
        }
        let field = &self.shortcut_fields[action as usize];
        let point = field.convertPoint_fromView(event.locationInWindow(), None);
        objc2_foundation::NSMouseInRect(point, field.visibleRect(), field.isFlipped())
    }

    pub fn update_shortcut(&self, action: Shortcut, display: &str, recording: bool) {
        let field = &self.shortcut_fields[action as usize];
        field.setState(if recording {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        let title = NSString::from_str(display);
        field.setTitle(&title);
        field.setAccessibilityValueDescription(Some(&title));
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
        self.login_button
            .setHidden(status != LoginStatus::RequiresApproval);
        self.login_checkbox.setState(if enabled {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        self.set_login_message(if status == LoginStatus::RequiresApproval {
            strings.t(
                "请在系统设置中允许 Clipmini 登录时启动。",
                "Allow Clipmini to open at login in System Settings.",
            )
        } else {
            ""
        });
    }

    pub fn update_auto_check_updates(&self, enabled: bool) {
        self.auto_check_updates.setState(if enabled {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
    }

    #[allow(dead_code, reason = "Called by App::settings_will_close when wired")]
    pub fn commit_pending_history_edits(&self, actions: &Actions) {
        if self.history.active_field().is_some() {
            self.window.makeFirstResponder(None);
        } else {
            self.history.apply_if_changed(actions);
        }
        // A rejected edit still differs from the last saved values after dispatch.
        if let Some((retention, mode)) = self.history.ivars().saved.get() {
            self.history.display(retention, mode);
            self.set_status(None);
        }
    }

    pub fn update_history(
        &self,
        retention: Retention,
        mode: TableMode,
        usage: Option<(usize, u64)>,
        strings: Strings,
    ) {
        self.history.ivars().saved.set(Some((retention, mode)));
        self.history.display(retention, mode);
        self.update_usage(usage, strings);
    }

    pub fn update_usage(&self, usage: Option<(usize, u64)>, strings: Strings) {
        let limit = self
            .history
            .ivars()
            .saved
            .get()
            .map_or(DEFAULT_MAX_BYTES, |(retention, _)| retention.max_bytes)
            / MIB;
        let usage = match usage {
            Some((entries, bytes)) => {
                let mib = bytes as f64 / MIB as f64;
                if strings.zh() {
                    format!("已保存 {entries} 条记录，占用 {mib:.1} MiB。")
                } else {
                    let unit = if entries == 1 { "entry" } else { "entries" };
                    format!("{entries} {unit} saved, using {mib:.1} MiB.")
                }
            }
            None => strings.t("正在读取用量…", "Reading usage…").to_owned(),
        };
        let text = if strings.zh() {
            format!("{usage}\n历史内容总量上限为 {limit} MiB，超出时会清理最早的记录。")
        } else {
            format!("{usage}\nOlder entries are removed when saved content exceeds {limit} MiB.")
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
            self.exclusions_status
                .setStringValue(&NSString::from_str(strings.t(
                    "添加应用后，Clipmini 将跳过从这些应用复制的内容。",
                    "Clipmini skips copies from apps you add here.",
                )));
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
        field_value(&self.history.ivars().entries)
    }

    pub fn days_value(&self) -> String {
        field_value(&self.history.ivars().days)
    }

    pub fn selected_table_mode(&self) -> TableMode {
        self.history.mode()
    }

    pub fn selected_exclusion(&self) -> Option<usize> {
        if !self.exclusions_popup.isEnabled() {
            return None;
        }
        let index = self.exclusions_popup.indexOfSelectedItem();
        (index >= 0).then_some(index as usize)
    }

    pub fn set_status(&self, text: Option<&str>) {
        self.history
            .ivars()
            .status
            .setStringValue(&NSString::from_str(text.unwrap_or_default()));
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
