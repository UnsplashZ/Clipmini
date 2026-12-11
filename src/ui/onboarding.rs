//! Concise first-run onboarding and real pasteboard permission status.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::MainThreadOnly;
use objc2_app_kit::{
    NSBackingStoreType, NSButton, NSColor, NSFont, NSTextField, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{ns_string, MainThreadMarker, NSPoint, NSRect, NSSize, NSString};

use crate::config::{ClipboardAccess, ONBOARDING_WIDTH};
use crate::ui::actions::Actions;
use crate::ui::strings::Strings;

fn as_any<T: objc2::Message>(value: &T) -> &AnyObject {
    unsafe { &*(value as *const T as *const AnyObject) }
}

pub struct OnboardingWindow {
    pub window: Retained<NSWindow>,
    status: Retained<NSTextField>,
    guidance: Retained<NSTextField>,
    accessibility_status: Retained<NSTextField>,
    enable_button: Retained<NSButton>,
    later_button: Retained<NSButton>,
}

impl OnboardingWindow {
    pub fn new(mtm: MainThreadMarker, actions: &Actions, strings: Strings) -> Self {
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(ONBOARDING_WIDTH, 330.0));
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
        window.setTitle(ns_string!("Clipmini"));

        let content = window.contentView().expect("onboarding content view");

        let title = NSTextField::labelWithString(
            &NSString::from_str(strings.t("欢迎使用 Clipmini", "Welcome to Clipmini")),
            mtm,
        );
        title.setFont(Some(&NSFont::boldSystemFontOfSize(20.0)));
        title.setFrame(NSRect::new(
            NSPoint::new(24.0, 288.0),
            NSSize::new(472.0, 28.0),
        ));

        let body = NSTextField::wrappingLabelWithString(
            &NSString::from_str(strings.t(
                "读取剪贴板用于保存历史；控制其他应用用于自动粘贴。按 ⌘⇧V 打开历史。",
                "Clipboard access saves copies; system control pastes them into other apps. Press ⌘⇧V to open history.",
            )),
            mtm,
        );
        body.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        body.setTextColor(Some(&NSColor::secondaryLabelColor()));
        body.setFrame(NSRect::new(
            NSPoint::new(24.0, 228.0),
            NSSize::new(472.0, 50.0),
        ));

        let status = NSTextField::wrappingLabelWithString(ns_string!(""), mtm);
        status.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        status.setFrame(NSRect::new(
            NSPoint::new(24.0, 176.0),
            NSSize::new(472.0, 36.0),
        ));

        let guidance = NSTextField::wrappingLabelWithString(ns_string!(""), mtm);
        guidance.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        guidance.setTextColor(Some(&NSColor::secondaryLabelColor()));
        guidance.setFrame(NSRect::new(
            NSPoint::new(24.0, 134.0),
            NSSize::new(472.0, 38.0),
        ));

        let enable_button = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(strings.t("启用剪贴板记录", "Enable clipboard recording")),
                Some(as_any(actions)),
                Some(objc2::sel!(enableRecording:)),
                mtm,
            )
        };
        enable_button.setFrame(NSRect::new(
            NSPoint::new(24.0, 58.0),
            NSSize::new(190.0, 30.0),
        ));
        enable_button.setBezelStyle(objc2_app_kit::NSBezelStyle::Push);
        enable_button.setKeyEquivalent(ns_string!("\r"));

        let clipboard_button = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(strings.t("系统剪贴板权限…", "Clipboard Permissions…")),
                Some(as_any(actions)),
                Some(objc2::sel!(openClipboardSettings:)),
                mtm,
            )
        };
        clipboard_button.setFrame(NSRect::new(
            NSPoint::new(22.0, 16.0),
            NSSize::new(190.0, 28.0),
        ));
        clipboard_button.setBezelStyle(objc2_app_kit::NSBezelStyle::Push);

        let later_button = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(strings.t("稍后", "Later")),
                Some(as_any(actions)),
                Some(objc2::sel!(onboardingLater:)),
                mtm,
            )
        };
        later_button.setFrame(NSRect::new(
            NSPoint::new(382.0, 16.0),
            NSSize::new(114.0, 28.0),
        ));
        later_button.setBezelStyle(objc2_app_kit::NSBezelStyle::Push);

        let accessibility_status = NSTextField::wrappingLabelWithString(ns_string!(""), mtm);
        accessibility_status.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        accessibility_status.setTextColor(Some(&NSColor::secondaryLabelColor()));
        accessibility_status.setMaximumNumberOfLines(2);
        accessibility_status.setFrame(NSRect::new(
            NSPoint::new(24.0, 96.0),
            NSSize::new(256.0, 30.0),
        ));

        let accessibility_button = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(strings.t("系统控制权限…", "System Control Permissions…")),
                Some(as_any(actions)),
                Some(objc2::sel!(openAccessibilitySettings:)),
                mtm,
            )
        };
        accessibility_button.setFrame(NSRect::new(
            NSPoint::new(286.0, 99.0),
            NSSize::new(210.0, 24.0),
        ));
        accessibility_button.setBezelStyle(objc2_app_kit::NSBezelStyle::Push);

        content.addSubview(&title);
        content.addSubview(&body);
        content.addSubview(&status);
        content.addSubview(&guidance);
        content.addSubview(&enable_button);
        content.addSubview(&accessibility_status);
        content.addSubview(&accessibility_button);
        content.addSubview(&clipboard_button);
        content.addSubview(&later_button);
        window.center();

        Self {
            window,
            status,
            guidance,
            accessibility_status,
            enable_button,
            later_button,
        }
    }

    pub fn update(&self, access: ClipboardAccess, ax_trusted: bool, strings: Strings) {
        self.status
            .setStringValue(&NSString::from_str(strings.clipboard_access_label(access)));
        self.guidance
            .setStringValue(&NSString::from_str(strings.clipboard_guidance(access)));
        let later_title = if access == ClipboardAccess::AlwaysAllow {
            strings.t("开始使用", "Start Using")
        } else {
            strings.t("稍后", "Later")
        };
        self.later_button.setTitle(&NSString::from_str(later_title));
        let allowed = access == ClipboardAccess::AlwaysAllow;
        self.enable_button.setHidden(allowed);
        self.enable_button.setKeyEquivalent(if allowed {
            ns_string!("")
        } else {
            ns_string!("\r")
        });
        self.later_button.setKeyEquivalent(if allowed {
            ns_string!("\r")
        } else {
            ns_string!("")
        });
        match access {
            ClipboardAccess::Default => {
                self.enable_button.setTitle(&NSString::from_str(
                    strings.t("启用剪贴板记录", "Enable clipboard recording"),
                ));
                self.enable_button.setEnabled(true);
            }
            ClipboardAccess::Ask | ClipboardAccess::AlwaysDeny | ClipboardAccess::Unknown => {
                self.enable_button.setTitle(&NSString::from_str(
                    strings.t("系统剪贴板权限…", "Clipboard Permissions…"),
                ));
                self.enable_button.setEnabled(true);
            }
            ClipboardAccess::AlwaysAllow => {
                self.enable_button.setTitle(&NSString::from_str(
                    strings.t("已允许读取", "Reading allowed"),
                ));
                self.enable_button.setEnabled(false);
            }
        }
        self.accessibility_status
            .setStringValue(&NSString::from_str(if ax_trusted {
                strings.t(
                    "系统控制已允许，可自动粘贴",
                    "System control allowed for automatic paste",
                )
            } else {
                strings.t(
                    "自动粘贴需要系统控制权限；也可手动粘贴",
                    "Automatic paste needs system control; manual paste is available",
                )
            }));
    }

    pub fn show(&self, mtm: MainThreadMarker) {
        self.window.makeKeyAndOrderFront(None);
        objc2_app_kit::NSApplication::sharedApplication(mtm).activate();
    }
}
