//! A child panel keeps typing, selection and paste targeting in the history window.

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSBackingStoreType, NSButton, NSColor, NSFont, NSGlassEffectView,
    NSGlassEffectViewStyle, NSImage, NSLineBreakMode, NSPanel, NSTextAlignment, NSTextField,
    NSView, NSWindow, NSWindowOrderingMode, NSWindowStyleMask,
};
use objc2_foundation::{ns_string, MainThreadMarker, NSPoint, NSRect, NSSize, NSString};

use super::reading::ReadingView;
use super::strings::Strings;
use super::zoom::ZoomView;
use crate::config::{PreviewBody, RowModel, PANEL_CORNER_RADIUS, PANEL_HORIZONTAL_INSET};
use crate::macos::glass;

pub(super) struct PreviewIvars {
    content: Retained<NSView>,
    title: Retained<NSTextField>,
    message: Retained<NSTextField>,
    controls: Retained<NSView>,
    viewport: NSRect,
    strings: Strings,
    scale: f64,
    zoom: RefCell<Option<ZoomView>>,
    reader: RefCell<Option<ReadingView>>,
}

define_class!(
    // SAFETY: This NSPanel subclass and its target/action methods run on the main thread.
    #[unsafe(super = NSPanel)]
    #[thread_kind = MainThreadOnly]
    #[ivars = PreviewIvars]
    pub(super) struct QuickPanel;

    impl QuickPanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key(&self) -> bool { false }

        #[unsafe(method(dismissPreview:))]
        fn dismiss_preview(&self, _sender: &AnyObject) { self.dismiss(); }

        #[unsafe(method(zoomIn:))]
        fn zoom_in(&self, _sender: &AnyObject) {
            if let Some(zoom) = self.ivars().zoom.borrow().as_ref() { zoom.zoom_in(); }
        }

        #[unsafe(method(zoomOut:))]
        fn zoom_out(&self, _sender: &AnyObject) {
            if let Some(zoom) = self.ivars().zoom.borrow().as_ref() { zoom.zoom_out(); }
        }

        #[unsafe(method(toggleFit:))]
        fn toggle_fit(&self, _sender: &AnyObject) {
            if let Some(zoom) = self.ivars().zoom.borrow().as_ref() { zoom.toggle_fit(); }
        }
    }
);

impl QuickPanel {
    pub(super) fn new(parent: &NSWindow, scale: f64, strings: Strings) -> Option<Retained<Self>> {
        let mtm = parent.mtm();
        let screen = parent.screen()?.visibleFrame();
        let width = (screen.size.width * 0.8).min(1200.0 * scale).round();
        let height = (screen.size.height * 0.84).round();
        let frame = NSRect::new(
            NSPoint::new(
                screen.origin.x + ((screen.size.width - width) / 2.0).round(),
                screen.origin.y + ((screen.size.height - height) / 2.0).round(),
            ),
            NSSize::new(width, height),
        );
        let bounds = NSRect::new(NSPoint::ZERO, frame.size);
        let inset = PANEL_HORIZONTAL_INSET;
        let header = 48.0;
        let footer = 36.0;
        let viewport = NSRect::new(
            NSPoint::new(inset, footer),
            NSSize::new(width - inset * 2.0, height - header - footer),
        );
        let content = NSView::initWithFrame(NSView::alloc(mtm), bounds);
        let title = label(
            mtm,
            NSRect::new(
                NSPoint::new(120.0, height - 34.0),
                NSSize::new(width - 240.0, 20.0),
            ),
        );
        title.setFont(Some(
            &NSFont::boldSystemFontOfSize(NSFont::systemFontSize()),
        ));
        let message = label(
            mtm,
            NSRect::new(
                NSPoint::new(inset, height / 2.0 - 10.0),
                NSSize::new(viewport.size.width, 20.0),
            ),
        );
        let hints = label(
            mtm,
            NSRect::new(
                NSPoint::new(inset, 10.0),
                NSSize::new(viewport.size.width, 18.0),
            ),
        );
        hints.setStringValue(&NSString::from_str(strings.t(
            "↑↓ 切换    ↩ 粘贴    空格或 Esc 返回",
            "↑↓ Browse    ↩ Paste    Space or Esc to return",
        )));
        hints.setTextColor(Some(&NSColor::secondaryLabelColor()));
        hints.setFont(Some(&NSFont::systemFontOfSize(
            NSFont::smallSystemFontSize(),
        )));
        let controls = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(
                NSPoint::new(width - inset - 96.0, height - 40.0),
                NSSize::new(96.0, 32.0),
            ),
        );
        content.addSubview(&title);
        content.addSubview(&message);
        content.addSubview(&hints);
        content.addSubview(&controls);
        let glass = NSGlassEffectView::initWithFrame(NSGlassEffectView::alloc(mtm), bounds);
        glass.setStyle(NSGlassEffectViewStyle::Regular);
        glass.setCornerRadius(PANEL_CORNER_RADIUS);
        glass.setContentView(Some(&content));
        let this = Self::alloc(mtm).set_ivars(PreviewIvars {
            content,
            title,
            message,
            controls,
            viewport,
            strings,
            scale,
            zoom: RefCell::new(None),
            reader: RefCell::new(None),
        });
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let panel: Retained<Self> = unsafe {
            msg_send![super(this), initWithContentRect: frame, styleMask: style, backing: NSBackingStoreType::Buffered, defer: false]
        };
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setOpaque(false);
        panel.setHasShadow(true);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHidesOnDeactivate(false);
        panel.setLevel(parent.level());
        panel.setCollectionBehavior(parent.collectionBehavior());
        glass::set_rounded_window_content(mtm, &panel, &glass);
        let ui = panel.ivars();
        panel.button(
            &ui.content,
            NSPoint::new(inset - 4.0, height - 40.0),
            "xmark.circle.fill",
            strings.t("关闭预览", "Close preview"),
            sel!(dismissPreview:),
        );
        for (i, (symbol, name, action)) in [
            (
                "minus.magnifyingglass",
                strings.t("缩小", "Zoom out"),
                sel!(zoomOut:),
            ),
            (
                "arrow.up.left.and.arrow.down.right",
                strings.t("适应窗口或实际大小", "Fit or actual size"),
                sel!(toggleFit:),
            ),
            (
                "plus.magnifyingglass",
                strings.t("放大", "Zoom in"),
                sel!(zoomIn:),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            panel.button(
                &ui.controls,
                NSPoint::new(i as f64 * 32.0, 0.0),
                symbol,
                name,
                action,
            );
        }
        Some(panel)
    }

    fn button(&self, view: &NSView, origin: NSPoint, symbol: &str, name: &str, selector: Sel) {
        let name = NSString::from_str(name);
        let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str(symbol),
            Some(&name),
        )
        .expect("system preview symbol");
        let target: &AnyObject = self;
        let button = unsafe {
            NSButton::buttonWithImage_target_action(
                &image,
                Some(target),
                Some(selector),
                self.mtm(),
            )
        };
        button.setBordered(false);
        button.setToolTip(Some(&name));
        button.setAccessibilityLabel(Some(&name));
        button.setFrame(NSRect::new(origin, NSSize::new(32.0, 32.0)));
        view.addSubview(&button);
    }

    pub(super) fn present(&self, parent: &NSWindow, row: &RowModel) {
        self.clear();
        let ui = self.ivars();
        let title = NSString::from_str(&format!(
            "{} · {} · {}",
            row.mode_label, row.source_name, row.time_label
        ));
        ui.title.setStringValue(&title);
        self.setTitle(&title);
        ui.message
            .setStringValue(&NSString::from_str(ui.strings.t("正在载入…", "Loading…")));
        if self.parentWindow().is_none() {
            // The history panel stays key, including when a zoom button is clicked.
            unsafe { parent.addChildWindow_ordered(self, NSWindowOrderingMode::Above) };
            self.orderFront(None);
        }
    }

    pub(super) fn render(&self, body: Option<PreviewBody>, table: bool) {
        let ui = self.ivars();
        ui.message.setHidden(true);
        match body {
            Some(PreviewBody::Image(image)) => {
                let zoom = ZoomView::new(
                    self.mtm(),
                    ui.viewport,
                    &image,
                    self.backingScaleFactor(),
                    ui.strings,
                );
                ui.content.addSubview(&zoom.view);
                ui.controls.setHidden(false);
                ui.zoom.replace(Some(zoom));
            }
            Some(PreviewBody::Text(text)) if !text.is_empty() => {
                let reader = ReadingView::new(self.mtm(), ui.viewport, text, table, ui.scale);
                ui.content.addSubview(&reader.view);
                ui.reader.replace(Some(reader));
            }
            _ => {
                ui.message.setStringValue(&NSString::from_str(
                    ui.strings.t("没有可预览的内容", "No preview available"),
                ));
                ui.message.setHidden(false);
            }
        }
    }

    fn clear(&self) {
        let ui = self.ivars();
        if let Some(view) = ui.zoom.take() {
            view.view.removeFromSuperview();
        }
        if let Some(view) = ui.reader.take() {
            view.view.removeFromSuperview();
        }
        ui.controls.setHidden(true);
        ui.message.setHidden(false);
    }

    pub(super) fn dismiss(&self) {
        if let Some(parent) = self.parentWindow() {
            parent.removeChildWindow(self);
        }
        self.orderOut(None);
        self.clear();
    }
}

fn label(mtm: MainThreadMarker, frame: NSRect) -> Retained<NSTextField> {
    let label = NSTextField::labelWithString(ns_string!(""), mtm);
    label.setAlignment(NSTextAlignment::Center);
    label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    label.setFrame(frame);
    label
}
