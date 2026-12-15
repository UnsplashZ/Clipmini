//! Native settings window. The application validates and saves edits.

use std::cell::{Cell, RefCell};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass, MainThreadOnly, Message};
use objc2_app_kit::{
    NSAccessibility, NSApplication, NSBackingStoreType, NSBox, NSBoxType, NSButton, NSButtonType,
    NSCellImagePosition, NSColor, NSControl, NSControlStateValueOff, NSControlStateValueOn,
    NSControlTextEditingDelegate, NSEvent, NSEventType, NSFont, NSFontManager, NSFontTraitMask,
    NSImage, NSMenuItem, NSPopUpButton, NSSlider, NSTabView, NSTabViewDelegate, NSTabViewItem,
    NSTextAlignment, NSTextField, NSTextFieldDelegate, NSView, NSWindow,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect,
    NSSize, NSString,
};

use clipmini::constants::MIB;
use clipmini::Retention;
use global_hotkey::hotkey::HotKey;

use crate::config::{
    format_excluded_file_types, ClipboardAccess, Shortcut, TableMode, MAX_ENTRY_MAX_MIB,
    MAX_ENTRY_MIN_MIB, RETENTION_MAX_DAYS, RETENTION_MAX_ENTRIES, RETENTION_MIN_DAYS,
    RETENTION_MIN_ENTRIES, SCALE_MAX, SCALE_MIN, SCALE_STEP, SETTINGS_HEIGHT, SETTINGS_WIDTH,
    VISIBLE_ROWS,
};
use crate::macos::login::LoginStatus;
use crate::macos::system;
use crate::ui::about::AboutTab;
use crate::ui::actions::Actions;
use crate::ui::font;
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

const BOLD_TAG: isize = 700;

impl Page {
    const INSET: f64 = 24.0;
    const CONTROL: f64 = 224.0;
    const ROW: f64 = 38.0;
    const FIRST: f64 = 58.0;
    const SECOND: f64 = 264.0;

    fn new(tabs: &NSTabView, first: &str, second: &str, second_row: f64) -> Self {
        let size = tabs.contentRect().size;
        let view =
            NSView::initWithFrame(NSView::alloc(tabs.mtm()), NSRect::new(NSPoint::ZERO, size));
        let page = Self {
            view,
            width: size.width - 2.0 * Self::INSET,
            height: size.height,
        };
        for (text, row) in [(first, Self::FIRST), (second, second_row)] {
            let title = page.label(text, page.leading(row - 34.0, page.width, 20.0));
            title.setFont(Some(&font::bold(NSFont::systemFontSize())));
            title.setTag(BOLD_TAG);
        }
        let divider = NSBox::initWithFrame(
            NSBox::alloc(tabs.mtm()),
            page.leading(second_row - 58.0, page.width, 1.0),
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
        field.setFont(Some(&font::regular(NSFont::systemFontSize())));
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
        field.setFont(Some(&font::regular(NSFont::smallSystemFontSize())));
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
        popup.setFont(Some(&font::regular(NSFont::systemFontSize())));
        popup.setAccessibilityLabel(Some(&NSString::from_str(title)));
        self.view.addSubview(&popup);
        popup
    }
}

/// Re-applies the family to text already on screen, keeping each point size
/// and whether the control was bold (tracked by `BOLD_TAG` so switching through
/// a family without a bold face does not permanently strip section headings).
fn refresh_fonts(view: &NSView, mtm: MainThreadMarker) {
    let manager = NSFontManager::sharedFontManager(mtm);
    for subview in view.subviews().iter() {
        if let Some(control) = subview.downcast_ref::<NSControl>() {
            if let Some(font) = control.font() {
                let bold = control.tag() == BOLD_TAG
                    || manager
                        .traitsOfFont(&font)
                        .contains(NSFontTraitMask::BoldFontMask);
                let size = font.pointSize();
                let replacement = if bold {
                    font::bold(size)
                } else {
                    font::regular(size)
                };
                control.setFont(Some(&replacement));
            }
        }
        refresh_fonts(&subview, mtm);
    }
}

/// The first row keeps the system font. A saved family that is no longer
/// installed stays visible so the stored setting does not silently change.
fn fill_font_popup(popup: &NSPopUpButton, family: Option<&str>, strings: Strings) {
    popup.removeAllItems();
    popup.addItemWithTitle(&NSString::from_str(strings.t("系统默认", "System Default")));
    let families = font::available_families();
    let mut selected = None;
    for name in &families {
        popup.addItemWithTitle(&NSString::from_str(name));
        let Some(item) = popup.lastItem() else {
            continue;
        };
        let value = NSString::from_str(name);
        unsafe { item.setRepresentedObject(Some(as_any(&*value))) };
        if family == Some(name.as_str()) {
            selected = Some(item);
        }
    }
    if let Some(missing) = family {
        if !families.iter().any(|name| name.as_str() == missing) {
            let title = format!("{missing} ({})", strings.t("不可用", "Unavailable"));
            popup.addItemWithTitle(&NSString::from_str(&title));
            if let Some(item) = popup.lastItem() {
                let value = NSString::from_str(missing);
                unsafe { item.setRepresentedObject(Some(as_any(&*value))) };
                selected = Some(item);
            }
        }
    }
    match selected {
        Some(item) => popup.selectItem(Some(&item)),
        None => popup.selectItemAtIndex(0),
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
    button.setFont(Some(&font::regular(NSFont::systemFontSize())));
    button.setFrame(frame);
    button.setBezelStyle(objc2_app_kit::NSBezelStyle::Push);
    button
}

fn value_field(page: &Page, y: f64, title: &str, range: String) -> Retained<NSTextField> {
    page.row(y, title);
    let mut hint_frame = page.trailing(y, Page::CONTROL, 18.0);
    let input_frame = page.trailing(y, 100.0, 24.0);
    hint_frame.size.width -= input_frame.size.width + 12.0;
    let hint = page.label(&range, hint_frame);
    hint.setTextColor(Some(&NSColor::secondaryLabelColor()));
    hint.setFont(Some(&font::regular(NSFont::smallSystemFontSize())));
    let field = editable_field(page, input_frame, title);
    field.setAlignment(NSTextAlignment::Right);
    field.setAccessibilityHelp(Some(&NSString::from_str(&range)));
    field
}

fn editable_field(page: &Page, frame: NSRect, title: &str) -> Retained<NSTextField> {
    let field = NSTextField::initWithFrame(NSTextField::alloc(page.view.mtm()), frame);
    field.setFont(Some(&font::regular(NSFont::systemFontSize())));
    field.setUsesSingleLineMode(true);
    field.setAccessibilityLabel(Some(&NSString::from_str(title)));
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
    max_entry: Retained<NSTextField>,
    file_types: Retained<NSTextField>,
    saved_file_types: RefCell<String>,
    mode: Retained<NSPopUpButton>,
    actions: Retained<Actions>,
    status: Retained<NSTextField>,
    saved: Cell<Option<(Retention, u32, TableMode)>>,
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
            if let Some(window) = tabs.window() {
                self.commit_pending_edits(&window, &self.ivars().actions);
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
        [
            &*fields.entries,
            &*fields.days,
            &*fields.max_entry,
            &*fields.file_types,
        ]
        .into_iter()
        .find(|field| field.currentEditor().is_some())
    }

    fn changed(&self) -> bool {
        let fields = self.ivars();
        let Some((retention, max_entry_mib, mode)) = fields.saved.get() else {
            return false;
        };
        field_value(&fields.entries).trim().parse() != Ok(retention.max_entries)
            || field_value(&fields.days).trim().parse() != Ok(retention.max_age_days)
            || field_value(&fields.max_entry).trim().parse() != Ok(max_entry_mib)
            || self.mode() != mode
    }

    fn commit_pending_edits(&self, window: &NSWindow, actions: &Actions) {
        if self.active_field().is_some() {
            // Ending editing synchronously sends controlTextDidEndEditing:.
            window.makeFirstResponder(None);
        } else {
            self.apply_if_changed(actions);
        }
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
        } else {
            self.ivars().status.setStringValue(ns_string!(""));
        }
        let fields = self.ivars();
        if field_value(&fields.file_types) != *fields.saved_file_types.borrow() {
            unsafe {
                NSApplication::sharedApplication(self.mtm()).sendAction_to_from(
                    objc2::sel!(applyExcludedFileTypes:),
                    Some(actions),
                    Some(self),
                );
            }
        }
    }

    fn display(&self, retention: Retention, max_entry_mib: u32, mode: TableMode) {
        let fields = self.ivars();
        fields.status.setStringValue(ns_string!(""));
        fields
            .entries
            .setStringValue(&NSString::from_str(&retention.max_entries.to_string()));
        fields
            .days
            .setStringValue(&NSString::from_str(&retention.max_age_days.to_string()));
        fields
            .max_entry
            .setStringValue(&NSString::from_str(&max_entry_mib.to_string()));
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

struct ShortcutControls {
    recorder: Retained<NSButton>,
    clear: Retained<NSButton>,
}

pub struct SettingsWindow {
    pub window: Retained<NSWindow>,
    access_button: Retained<NSButton>,
    accessibility_status: Retained<NSTextField>,
    accessibility_button: Retained<NSButton>,
    shortcut_fields: [ShortcutControls; 2],
    shortcut_note: Retained<NSTextField>,
    login_checkbox: Retained<NSButton>,
    login_button: Retained<NSButton>,
    login_status: Retained<NSTextField>,
    tab_view: Retained<NSTabView>,
    about: Retained<AboutTab>,
    scale_slider: Retained<NSSlider>,
    scale_popup: Retained<NSPopUpButton>,
    font_popup: Retained<NSPopUpButton>,
    history: Retained<HistoryEditor>,
    usage_label: Retained<NSTextField>,
    exclusions_popup: Retained<NSPopUpButton>,
    remove_button: Retained<NSButton>,
    exclusions_status: Retained<NSTextField>,
}

impl SettingsWindow {
    pub fn new(mtm: MainThreadMarker, actions: &Actions, strings: Strings) -> Self {
        let tab_view = NSTabView::initWithFrame(
            NSTabView::alloc(mtm),
            NSRect::new(
                NSPoint::new(16.0, 16.0),
                NSSize::new(SETTINGS_WIDTH - 32.0, SETTINGS_HEIGHT - 32.0),
            ),
        );

        // Appearance and shortcuts need one more row than the shared second
        // section offset, so the error note below them keeps its usual place.
        let second = Page::SECOND - Page::ROW;
        let general = Page::new(
            &tab_view,
            strings.t("启动与权限", "Startup & Permissions"),
            strings.t("外观与快捷键", "Appearance & Shortcuts"),
            second,
        );
        let first = Page::FIRST;
        let row = Page::ROW;
        let login_checkbox = unsafe {
            NSButton::checkboxWithTitle_target_action(
                &NSString::from_str(strings.login_title()),
                Some(as_any(actions)),
                Some(objc2::sel!(toggleLoginItem:)),
                mtm,
            )
        };
        login_checkbox.setFont(Some(&font::regular(NSFont::systemFontSize())));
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
        let login_status = general.note("", first + row);
        let access_y = first + 2.0 * row;
        let button_width = 176.0;
        let status_width = 110.0;
        general.label(
            strings.t("辅助功能", "Accessibility"),
            general.leading(
                access_y,
                general.width - button_width - status_width - 24.0,
                18.0,
            ),
        );
        let mut status_frame = general.trailing(access_y, status_width, 18.0);
        status_frame.origin.x -= button_width + 12.0;
        let accessibility_status = general.label("", status_frame);
        accessibility_status.setAlignment(NSTextAlignment::Right);
        accessibility_status.setTextColor(Some(&NSColor::secondaryLabelColor()));
        let accessibility_button = button(
            mtm,
            strings.t("打开系统设置…", "Open System Settings…"),
            objc2::sel!(openAccessibilitySettings:),
            actions,
            general.trailing(access_y, button_width, 28.0),
        );
        accessibility_button.setAccessibilityHelp(Some(&NSString::from_str(strings.t(
            "允许 Clipmini 自动粘贴到其他应用。",
            "Allow Clipmini to paste into other apps.",
        ))));
        for view in [
            &login_checkbox as &NSView,
            &login_button,
            &accessibility_button,
        ] {
            general.view.addSubview(view);
        }

        let font_title = strings.t("字体", "Font");
        general.row(second, font_title);
        let font_popup = general.popup(font_title, general.control(second));
        fill_font_popup(&font_popup, font::current_family().as_deref(), strings);
        unsafe {
            font_popup.setTarget(Some(as_any(actions)));
            font_popup.setAction(Some(objc2::sel!(chooseFontFamily:)));
        }
        let scale_title = strings.t("面板缩放", "Panel scale");
        general.row(second + row, scale_title);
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
        let mut track = general.control(second + row);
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
            general.trailing(second + row, menu_width, 28.0),
        );
        for percent in (SCALE_MIN..=SCALE_MAX).step_by(SCALE_STEP as usize) {
            scale_popup.addItemWithTitle(&NSString::from_str(&format!("{percent}%")));
            scale_popup.lastItem().unwrap().setTag(percent);
        }
        unsafe {
            scale_popup.setTarget(Some(as_any(actions)));
            scale_popup.setAction(Some(objc2::sel!(choosePanelScale:)));
        }
        let rows_title = strings.t("显示条数", "Items per page");
        general.row(second + 2.0 * row, rows_title);
        let rows_popup = general.popup(
            rows_title,
            general.trailing(second + 2.0 * row, menu_width, 28.0),
        );
        for count in VISIBLE_ROWS {
            rows_popup.addItemWithTitle(&NSString::from_str(&count.to_string()));
            rows_popup.lastItem().unwrap().setTag(count as isize);
        }
        rows_popup.selectItemWithTag(crate::macos::defaults::visible_rows() as isize);
        unsafe {
            rows_popup.setTarget(Some(as_any(actions)));
            rows_popup.setAction(Some(objc2::sel!(chooseVisibleRows:)));
        }

        let clear_label = NSString::from_str(strings.hotkey_clear());
        let clear_icon = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            ns_string!("xmark.circle.fill"),
            Some(&clear_label),
        );
        let shortcut_fields = Shortcut::ALL.map(|action| {
            let (title, y, selector, clear_selector) = match action {
                Shortcut::Panel => (
                    strings.t("打开历史", "Open history"),
                    second + 3.0 * row,
                    objc2::sel!(recordHotkey:),
                    objc2::sel!(clearHotkey:),
                ),
                Shortcut::Pause => (
                    strings.t("暂停记录", "Pause recording"),
                    second + 4.0 * row,
                    objc2::sel!(recordPauseHotkey:),
                    objc2::sel!(clearPauseHotkey:),
                ),
            };
            general.row(y, title);
            let clear_frame = general.trailing(y, 24.0, 24.0);
            let mut frame = general.control(y);
            frame.size.width -= clear_frame.size.width + 6.0;
            let recorder = button(mtm, strings.hotkey_not_set(), selector, actions, frame);
            recorder.setButtonType(NSButtonType::PushOnPushOff);
            recorder.setAccessibilityLabel(Some(&NSString::from_str(title)));
            recorder.setAccessibilityHelp(Some(&NSString::from_str(strings.hotkey_recording())));
            general.view.addSubview(&recorder);

            let clear = button(mtm, "×", clear_selector, actions, clear_frame);
            clear.setBordered(false);
            if let Some(icon) = &clear_icon {
                clear.setImage(Some(icon));
                clear.setImagePosition(NSCellImagePosition::ImageOnly);
            }
            clear.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
            clear.setAccessibilityLabel(Some(&clear_label));
            clear.setToolTip(Some(&clear_label));
            clear.setHidden(true);
            general.view.addSubview(&clear);
            ShortcutControls { recorder, clear }
        });
        let shortcut_note = general.note("", second + 4.0 * row + 34.0);

        // Only the General page's second section moves up for the font row.
        // History and Privacy keep the shared offset and its row geometry.
        let second = Page::SECOND;
        let history = Page::new(
            &tab_view,
            strings.t("保留规则", "Retention"),
            strings.t("表格复制", "Spreadsheet Copies"),
            Page::SECOND,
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
        let max_entry_field = value_field(
            &history,
            first + 2.0 * row,
            strings.t("单条上限 (MiB)", "Max item size (MiB)"),
            format!("{MAX_ENTRY_MIN_MIB}–{MAX_ENTRY_MAX_MIB}"),
        );
        let settings_status = history.label(
            "",
            history.leading(first + 2.0 * row + 27.0, history.width, 18.0),
        );
        settings_status.setFont(Some(&font::regular(NSFont::smallSystemFontSize())));
        settings_status.setTextColor(Some(&NSColor::systemRedColor()));
        let usage_label = history.label(
            "",
            history.leading(first + 3.0 * row + 12.0, history.width, 18.0),
        );
        usage_label.setFont(Some(&font::regular(NSFont::smallSystemFontSize())));
        usage_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        let mode_title = strings.t("记录方式", "Save as");
        history.row(second, mode_title);
        let mode_popup = history.popup(mode_title, history.control(second));
        mode_popup.addItemWithTitle(&NSString::from_str(strings.t("文本优先", "Text first")));
        mode_popup.addItemWithTitle(&NSString::from_str(
            strings.t("保留格式", "Keep formatting"),
        ));
        history.note(
            strings.t(
                "适用于 Excel、Numbers 和 WPS 表格，大表格建议“文本优先”",
                "Applies to Excel, Numbers, and WPS spreadsheets. Text first is recommended for large tables.",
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

        let privacy = Page::new(
            &tab_view,
            strings.t("记录范围", "Recording"),
            strings.t("本地存储", "Local storage"),
            Page::SECOND,
        );
        let title = strings.t("排除应用", "Excluded apps");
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
        let file_types_title = strings.t("排除文件类型", "Excluded file types");
        let file_types_y = first + 2.0 * row;
        let label_width = 150.0;
        privacy.label(
            file_types_title,
            privacy.leading(file_types_y, label_width, 18.0),
        );
        let file_types = editable_field(
            &privacy,
            privacy.trailing(file_types_y, privacy.width - label_width - 12.0, 24.0),
            file_types_title,
        );
        file_types.setPlaceholderString(Some(&NSString::from_str(strings.t(
            "逗号分隔，如 png, html, pdf",
            "Comma-separated, e.g. png, html, pdf",
        ))));
        let exclusions_status = privacy.note("", first + 3.0 * row);
        privacy.row(second, strings.t("历史记录", "History"));
        let storage = privacy.label(
            strings.t("仅在本机加密保存", "Encrypted locally on this Mac"),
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
            strings.t("历史记录位置", "History database location"),
        )));
        let access_button = button(
            mtm,
            "",
            objc2::sel!(enableRecording:),
            actions,
            privacy.trailing(second + 2.0 * row, Page::CONTROL, 28.0),
        );
        privacy.view.addSubview(&access_button);

        let editor = HistoryEditor::alloc(mtm).set_ivars(HistoryFields {
            entries: entries_field,
            days: days_field,
            max_entry: max_entry_field,
            file_types,
            saved_file_types: RefCell::new(String::new()),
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
            fields.max_entry.setDelegate(Some(delegate));
            fields.file_types.setDelegate(Some(delegate));
            fields.mode.setTarget(Some(actions));
            fields
                .mode
                .setAction(Some(objc2::sel!(applyHistorySettings:)));
        }

        let about = AboutTab::new(mtm, tab_view.contentRect().size, actions, strings);
        for (index, (title, view)) in [
            (strings.t("通用", "General"), &*general.view),
            (strings.t("历史", "History"), &*history.view),
            (strings.t("隐私", "Privacy"), &*privacy.view),
            (strings.t("关于", "About"), about.view()),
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
        let rect = NSRect::new(NSPoint::ZERO, NSSize::new(SETTINGS_WIDTH, SETTINGS_HEIGHT));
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
            font_popup,
            access_button,
            accessibility_status,
            accessibility_button,
            shortcut_fields,
            shortcut_note,
            login_checkbox,
            login_button,
            login_status,
            tab_view,
            about,
            history: editor,
            usage_label,
            exclusions_popup,
            remove_button,
            exclusions_status,
        };
        settings.update_scale(crate::macos::defaults::panel_scale());
        settings
    }

    pub fn update_font_family(&self, family: Option<&str>, strings: Strings) {
        fill_font_popup(&self.font_popup, family, strings);
        // Only the selected tab is installed in the view hierarchy. Refresh
        // every tab's page so switching tabs does not resurrect old fonts.
        for index in 0..self.tab_view.numberOfTabViewItems() {
            let item = self.tab_view.tabViewItemAtIndex(index);
            if let Some(view) = item.view(self.window.mtm()) {
                refresh_fonts(&view, self.window.mtm());
            }
        }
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
        let field = &self.shortcut_fields[action as usize].recorder;
        let point = field.convertPoint_fromView(event.locationInWindow(), None);
        objc2_foundation::NSMouseInRect(point, field.visibleRect(), field.isFlipped())
    }

    pub fn update_shortcut(
        &self,
        action: Shortcut,
        key: Option<HotKey>,
        recording: bool,
        strings: Strings,
    ) {
        let controls = &self.shortcut_fields[action as usize];
        controls.clear.setHidden(recording || key.is_none());
        let field = &controls.recorder;
        field.setState(if recording {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        let title = match (recording, key) {
            (true, _) => NSString::from_str(strings.hotkey_record()),
            (false, Some(key)) => NSString::from_str(&crate::macos::hotkey::display(&key)),
            (false, None) => NSString::from_str(strings.hotkey_not_set()),
        };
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
                "请在系统设置中允许 Clipmini 登录时启动",
                "Allow Clipmini to open at login in System Settings",
            )
        } else {
            ""
        });
    }

    pub fn about(&self) -> &AboutTab {
        &self.about
    }

    pub fn select_about_tab(&self) {
        self.tab_view.selectTabViewItemAtIndex(3);
    }

    pub fn update_auto_check_updates(&self, enabled: bool) {
        self.about.set_auto_check_updates(enabled);
    }

    pub fn commit_pending_edits(&self, actions: &Actions) {
        self.history.commit_pending_edits(&self.window, actions);
        // A rejected edit still differs from the last saved values after dispatch.
        if let Some((retention, max_entry_mib, mode)) = self.history.ivars().saved.get() {
            self.history.display(retention, max_entry_mib, mode);
        }
    }

    pub fn update_history(
        &self,
        retention: Retention,
        max_entry_mib: u32,
        mode: TableMode,
        usage: Option<(usize, u64)>,
        strings: Strings,
    ) {
        self.history
            .ivars()
            .saved
            .set(Some((retention, max_entry_mib, mode)));
        self.history.display(retention, max_entry_mib, mode);
        self.update_usage(usage, strings);
    }

    pub fn update_usage(&self, usage: Option<(usize, u64)>, strings: Strings) {
        let usage = match usage {
            Some((entries, bytes)) => {
                let mib = bytes as f64 / MIB as f64;
                if strings.zh() {
                    format!("共 {entries} 条，占用 {mib:.1} MiB")
                } else {
                    let unit = if entries == 1 { "entry" } else { "entries" };
                    format!("{entries} {unit} · {mib:.1} MiB")
                }
            }
            None => strings.t("正在读取用量…", "Reading usage…").to_owned(),
        };
        self.usage_label.setStringValue(&NSString::from_str(&usage));
    }

    pub fn update_exclusions(&self, bundle_ids: &[String], strings: Strings) {
        self.exclusions_status
            .setStringValue(&NSString::from_str(strings.t(
                "从排除应用复制的内容不会被记录",
                "Clipmini skips copies from excluded apps",
            )));
        self.exclusions_popup.removeAllItems();
        if bundle_ids.is_empty() {
            self.exclusions_popup.addItemWithTitle(&NSString::from_str(
                strings.t("未排除任何应用", "No excluded apps"),
            ));
            self.exclusions_popup.setEnabled(false);
            self.remove_button.setEnabled(false);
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
        }
    }

    pub fn entries_value(&self) -> String {
        field_value(&self.history.ivars().entries)
    }

    pub fn days_value(&self) -> String {
        field_value(&self.history.ivars().days)
    }

    pub fn max_entry_value(&self) -> String {
        field_value(&self.history.ivars().max_entry)
    }

    pub fn excluded_file_types_value(&self) -> String {
        field_value(&self.history.ivars().file_types)
    }

    pub fn update_excluded_file_types(&self, types: &[String]) {
        let fields = self.history.ivars();
        let value = format_excluded_file_types(types);
        fields
            .file_types
            .setStringValue(&NSString::from_str(&value));
        fields.saved_file_types.replace(value);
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

    pub fn set_history_error(&self, text: &str) {
        self.history
            .ivars()
            .status
            .setStringValue(&NSString::from_str(text));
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use objc2_foundation::{NSContainsRect, NSIntersectsRect};

    pub fn check_shortcut_controls(mtm: MainThreadMarker, actions: &Actions, strings: Strings) {
        let settings = SettingsWindow::new(mtm, actions, strings);
        for action in Shortcut::ALL {
            let controls = &settings.shortcut_fields[action as usize];
            let key = crate::macos::hotkey::default_hotkey(action);
            let label = strings.t("清除快捷键", "Clear shortcut");
            assert_eq!(
                controls.clear.accessibilityLabel().unwrap().to_string(),
                label
            );
            assert_eq!(controls.clear.toolTip().unwrap().to_string(), label);
            assert_eq!(controls.clear.frame().size, NSSize::new(24.0, 24.0));
            let recorder = &controls.recorder;
            assert_eq!(
                recorder.accessibilityHelp().unwrap().to_string(),
                strings.t(
                    "按下组合键，⌫ 清除，Esc 取消",
                    "Press shortcut, ⌫ to clear, or Esc to cancel"
                )
            );
            let clear = controls.clear.frame();
            assert_eq!(
                clear.origin.x + clear.size.width - recorder.frame().origin.x,
                Page::CONTROL
            );
            assert!(!NSIntersectsRect(recorder.frame(), clear));
            for key in [Some(key), None] {
                settings.update_shortcut(action, key, true, strings);
                assert!(controls.clear.isHidden());
                assert_eq!(recorder.state(), NSControlStateValueOn);
                assert_eq!(recorder.title().to_string(), strings.hotkey_record());
                settings.update_shortcut(action, key, false, strings);
                assert_eq!(controls.clear.isHidden(), key.is_none());
                assert_eq!(recorder.state(), NSControlStateValueOff);
                assert!(recorder.isEnabled());
                let title = key.as_ref().map_or_else(
                    || strings.t("未设置", "Not Set").to_owned(),
                    crate::macos::hotkey::display,
                );
                assert_eq!(recorder.title().to_string(), title);
                assert_eq!(
                    recorder
                        .accessibilityValueDescription()
                        .unwrap()
                        .to_string(),
                    title
                );
            }
        }
    }

    pub fn click_clear(settings: &SettingsWindow, action: Shortcut) {
        let controls = &settings.shortcut_fields[action as usize];
        assert!(!controls.clear.isHidden());
        unsafe { controls.clear.performClick(None) };
        assert!(controls.clear.isHidden());
    }

    pub fn check_history_edits(settings: &SettingsWindow, app: &crate::app::App) {
        use crate::macos::defaults::load_settings;
        use objc2_app_kit::{NSStandardKeyBindingResponding, NSTextView};
        use std::sync::atomic::Ordering;

        let strings = app.ui.strings;
        settings.update_history(
            Retention::default(),
            64,
            TableMode::TextFirst,
            None,
            strings,
        );
        let editor = &settings.history;
        let fields = editor.ivars();
        let status = || fields.status.stringValue().to_string();
        for invalid in ["abc", "0", "366"] {
            fields.days.setStringValue(&NSString::from_str(invalid));
            editor.apply_if_changed(&fields.actions);
            assert_eq!(status(), strings.settings_invalid_numbers());
            assert_eq!(
                app.runtime.settings.read().unwrap().retention,
                Retention::default()
            );
        }
        let edit = unsafe {
            NSNotification::notificationWithName_object(
                ns_string!("NSControlTextDidChangeNotification"),
                Some(&fields.days),
            )
        };
        editor.controlTextDidChange(&edit);
        assert_eq!(status(), "");
        fields.days.setStringValue(ns_string!("14"));
        editor.controlTextDidEndEditing(&edit);
        assert_eq!(status(), "");
        assert_eq!(
            crate::macos::defaults::load_settings()
                .retention
                .max_age_days,
            14
        );
        fields.entries.setStringValue(ns_string!("9"));
        app.apply_history_settings();
        assert_eq!(status(), strings.settings_invalid_numbers());
        fields.entries.setStringValue(ns_string!("500"));
        app.apply_history_settings();
        assert_eq!(status(), "");
        fields.entries.setStringValue(ns_string!("250"));
        unsafe {
            fields
                .mode
                .sendAction_to(fields.mode.action(), fields.mode.target().as_deref())
        };
        assert_eq!(status(), "");
        assert_eq!(
            crate::macos::defaults::load_settings()
                .retention
                .max_entries,
            250
        );

        settings.tab_view.selectTabViewItemAtIndex(1);
        let epoch = || app.runtime.epoch.load(Ordering::SeqCst);
        let initial = epoch();
        for invalid in ["", "0", "257", "4294967297", "1.5"] {
            fields
                .max_entry
                .setStringValue(&NSString::from_str(invalid));
            editor.controlTextDidEndEditing(&edit);
            assert_eq!(status(), strings.settings_invalid_numbers());
            assert_eq!(app.runtime.settings.read().unwrap().max_entry_mib, 64);
            assert_eq!(epoch(), initial);
        }
        fields.max_entry.setStringValue(ns_string!("128"));
        settings.tab_view.selectTabViewItemAtIndex(2);
        assert_eq!(status(), "");
        assert_eq!(load_settings().max_entry_mib, 128);
        assert_eq!(app.runtime.settings.read().unwrap().max_entry_mib, 128);
        assert_eq!(epoch(), initial + 1);

        fields
            .file_types
            .setStringValue(ns_string!(" .PNG，pdf; png "));
        editor.controlTextDidEndEditing(&edit);
        assert_eq!(settings.excluded_file_types_value(), "png, pdf");
        assert_eq!(load_settings().excluded_file_types, ["png", "pdf"]);
        assert_eq!(
            app.runtime.settings.read().unwrap().excluded_file_types,
            ["png", "pdf"]
        );
        assert_eq!(epoch(), initial + 2);
        fields.file_types.setStringValue(ns_string!("PNG,.PDF"));
        settings.tab_view.selectTabViewItemAtIndex(1);
        assert_eq!(settings.excluded_file_types_value(), "png, pdf");
        assert_eq!(epoch(), initial + 2);

        fields.max_entry.setStringValue(ns_string!("256"));
        fields.file_types.setStringValue(ns_string!(" .html,RTF"));
        app.settings_will_close();
        assert_eq!(load_settings().max_entry_mib, 256);
        assert_eq!(load_settings().excluded_file_types, ["html", "rtf"]);
        assert_eq!(settings.excluded_file_types_value(), "html, rtf");
        assert_eq!(status(), "");
        fields.file_types.setStringValue(ns_string!(""));
        settings.tab_view.selectTabViewItemAtIndex(2);
        assert!(load_settings().excluded_file_types.is_empty());

        let edit_field = |field: &NSTextField, value: &str| {
            assert!(settings.window.makeFirstResponder(Some(field)));
            let text = field
                .currentEditor()
                .unwrap()
                .downcast::<NSTextView>()
                .unwrap();
            text.setString(&NSString::from_str(value));
            text.didChangeText();
            text
        };
        unsafe { edit_field(&fields.file_types, ".PDF，png,pdf").insertNewline(None) };
        assert_eq!(settings.excluded_file_types_value(), "pdf, png");
        assert_eq!(load_settings().excluded_file_types, ["pdf", "png"]);
        edit_field(&fields.file_types, ".JPG");
        settings.tab_view.selectTabViewItemAtIndex(1);
        assert_eq!(load_settings().excluded_file_types, ["jpg"]);
        unsafe { edit_field(&fields.max_entry, "1").insertTab(None) };
        assert_eq!(load_settings().max_entry_mib, 1);
        edit_field(&fields.max_entry, "32");
        assert!(settings.window.makeFirstResponder(None));
        assert_eq!(load_settings().max_entry_mib, 32);
        edit_field(&fields.max_entry, "64");
        app.settings_will_close();
        assert_eq!(load_settings().max_entry_mib, 64);
        assert_eq!(status(), "");
    }

    pub fn check_tabs(mtm: MainThreadMarker, actions: &Actions, strings: Strings) {
        let settings = SettingsWindow::new(mtm, actions, strings);
        let tabs = &settings.tab_view;
        let titles = if strings.zh() {
            ["通用", "历史", "隐私", "关于"]
        } else {
            ["General", "History", "Privacy", "About"]
        };
        assert_eq!(tabs.numberOfTabViewItems(), 4);
        let fields = settings.history.ivars();
        assert_eq!(
            fields.max_entry.accessibilityLabel().unwrap().to_string(),
            strings.t("单条上限 (MiB)", "Max item size (MiB)")
        );
        assert_eq!(
            fields.max_entry.accessibilityHelp().unwrap().to_string(),
            "1–256"
        );
        assert_eq!(
            fields.file_types.accessibilityLabel().unwrap().to_string(),
            strings.t("排除文件类型", "Excluded file types")
        );
        assert!(fields.file_types.usesSingleLineMode());
        assert_eq!(
            fields.file_types.placeholderString().unwrap().to_string(),
            strings.t(
                "逗号分隔，如 png, html, pdf",
                "Comma-separated, e.g. png, html, pdf"
            )
        );
        settings.update_login(LoginStatus::RequiresApproval, strings);
        settings.update_exclusions(&[], strings);
        settings.update_usage(None, strings);
        assert_eq!(
            settings.usage_label.stringValue().to_string(),
            strings.t("正在读取用量…", "Reading usage…")
        );
        let retention = Retention::default();
        settings.update_history(
            retention,
            64,
            TableMode::TextFirst,
            Some((1, MIB / 2)),
            strings,
        );
        assert_eq!(
            settings.usage_label.stringValue().to_string(),
            strings.t("共 1 条，占用 0.5 MiB", "1 entry · 0.5 MiB")
        );
        settings.update_usage(Some((2, MIB)), strings);
        assert_eq!(
            settings.usage_label.stringValue().to_string(),
            strings.t("共 2 条，占用 1.0 MiB", "2 entries · 1.0 MiB")
        );
        settings.update_auto_check_updates(true);
        for action in Shortcut::ALL {
            let key = crate::macos::hotkey::default_hotkey(action);
            settings.update_shortcut(action, Some(key), false, strings);
        }
        for (index, title) in titles.into_iter().enumerate() {
            tabs.selectTabViewItemAtIndex(index as isize);
            let item = tabs.selectedTabViewItem().unwrap();
            assert_eq!(item.label().to_string(), title);
            let view = item.view(mtm).unwrap();
            let controls = view.subviews();
            let auto_checks: Vec<_> = controls
                .iter()
                .filter_map(|control| control.downcast::<NSButton>().ok())
                .filter(|button| button.action() == Some(objc2::sel!(toggleAutoCheckUpdates:)))
                .collect();
            assert_eq!(auto_checks.len(), usize::from(index == 3));
            if let Some(button) = auto_checks.first() {
                assert_eq!(button.state(), NSControlStateValueOn);
                settings.update_auto_check_updates(false);
                assert_eq!(button.state(), NSControlStateValueOff);
            }
            for trusted in [false, true] {
                settings.update_permissions(ClipboardAccess::Default, trusted, strings);
                view.layoutSubtreeIfNeeded();
                let mut frames = Vec::new();
                for control in controls.iter().filter(|control| !control.isHidden()) {
                    let frame = control.frame();
                    assert!(
                        NSContainsRect(view.bounds(), frame),
                        "{title}: {frame:?} outside {:?}",
                        view.bounds()
                    );
                    for &other in &frames {
                        assert!(
                            !NSIntersectsRect(frame, other),
                            "{title}: {frame:?} overlaps {other:?}"
                        );
                    }
                    frames.push(frame);
                }
            }
        }
        tabs.selectTabViewItemAtIndex(0);
        settings.select_about_tab();
        assert_eq!(
            tabs.selectedTabViewItem().unwrap().view(mtm).as_deref(),
            Some(settings.about().view())
        );
    }
}
