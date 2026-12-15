//! Non-activating, non-interactive glass toast used for concise outcomes
//! when the history panel is not open.

use std::cell::Cell;
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::{define_class, msg_send, MainThreadOnly};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSBackingStoreType, NSColor, NSGlassEffectView,
    NSGlassEffectViewStyle, NSPanel, NSTextAlignment, NSTextField, NSView,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{ns_string, MainThreadMarker, NSPoint, NSRect, NSSize, NSString};

use crate::config::PANEL_CORNER_RADIUS;
use crate::ui::font;

const WIDTH: f64 = 420.0;
const HEIGHT: f64 = 42.0;

struct ToastPanelIvars;

define_class!(
    // SAFETY: NSPanel has no subclassing requirements for this toast panel.
    #[unsafe(super = NSPanel)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ToastPanelIvars]
    struct ToastPanel;

    impl ToastPanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key(&self) -> bool {
            false
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main(&self) -> bool {
            false
        }
    }
);

impl ToastPanel {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WIDTH, HEIGHT));
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let this = Self::alloc(mtm).set_ivars(ToastPanelIvars);
        let window: Retained<Self> = unsafe {
            msg_send![
                super(this),
                initWithContentRect: rect,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        };
        unsafe {
            window.setReleasedWhenClosed(false);
            window.setStyleMask(style);
        }
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setHasShadow(true);
        window.setLevel(objc2_app_kit::NSFloatingWindowLevel);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        window.setFloatingPanel(true);
        window.setHidesOnDeactivate(false);
        window.setIgnoresMouseEvents(true);
        window
    }
}

pub struct ToastWindow {
    window: Retained<ToastPanel>,
    label: Retained<NSTextField>,
    shown_at: Cell<Option<Instant>>,
}

impl ToastWindow {
    pub fn new(mtm: MainThreadMarker) -> Self {
        let window = ToastPanel::new(mtm);
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WIDTH, HEIGHT));
        let glass = NSGlassEffectView::initWithFrame(NSGlassEffectView::alloc(mtm), rect);
        glass.setStyle(NSGlassEffectViewStyle::Regular);
        glass.setCornerRadius(PANEL_CORNER_RADIUS * 0.55);
        glass.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        let content = NSView::initWithFrame(NSView::alloc(mtm), rect);
        content.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        glass.setContentView(Some(&content));
        window.setContentView(Some(&glass));

        let label = NSTextField::labelWithString(ns_string!(""), mtm);
        label.setTextColor(Some(&NSColor::labelColor()));
        label.setAlignment(NSTextAlignment::Center);
        label.setMaximumNumberOfLines(1);
        label.setFrame(NSRect::new(
            NSPoint::new(16.0, 12.0),
            NSSize::new(WIDTH - 32.0, 18.0),
        ));
        label.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
        content.addSubview(&label);

        Self {
            window,
            label,
            shown_at: Cell::new(None),
        }
    }

    pub fn show(&self, text: &str, visible_frame: NSRect) {
        self.label.setFont(Some(&font::regular(12.0)));
        self.label.setStringValue(&NSString::from_str(text));
        let x = visible_frame.origin.x + (visible_frame.size.width - WIDTH) / 2.0;
        let y = visible_frame.origin.y + 96.0;
        self.window.setFrame_display(
            NSRect::new(NSPoint::new(x, y), NSSize::new(WIDTH, HEIGHT)),
            true,
        );
        self.window.orderFrontRegardless();
        self.shown_at.set(Some(Instant::now()));
    }

    pub fn hide(&self) {
        self.shown_at.set(None);
        self.window.orderOut(None);
    }

    pub fn expire_if_needed(&self, lifetime: Duration) {
        if let Some(shown) = self.shown_at.get() {
            if shown.elapsed() >= lifetime {
                self.hide();
            }
        }
    }
}
