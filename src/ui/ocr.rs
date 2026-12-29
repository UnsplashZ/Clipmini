//! Small glass result window for explicit image OCR. The recognized text is
//! editable and selectable, but exists only in this window and in an in-memory
//! paste request; it never becomes a history entry.

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSAutoresizingMaskOptions, NSBackingStoreType, NSBorderType, NSButton,
    NSColor, NSControlSize, NSEventModifierFlags, NSFont, NSGlassEffectView,
    NSGlassEffectViewStyle, NSLineBreakMode, NSPanel, NSProgressIndicator,
    NSProgressIndicatorStyle, NSScrollView, NSTextDelegate, NSTextField, NSTextView,
    NSTextViewDelegate, NSView, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect,
    NSSize, NSString,
};

use crate::config::{
    FOOTER_HEIGHT, OCR_HEIGHT, OCR_SIDE_MARGIN, OCR_VERTICAL_MARGIN, OCR_WIDTH,
    PANEL_CORNER_RADIUS, PANEL_HORIZONTAL_INSET,
};
use crate::macos::glass;
use crate::ui::actions::Actions;
use crate::ui::font;
use crate::ui::strings::Strings;

fn as_any<T: objc2::Message>(value: &T) -> &AnyObject {
    unsafe { &*(value as *const T as *const AnyObject) }
}

pub struct OcrPanelIvars;

struct OcrFields {
    text: Retained<NSTextView>,
    copy: Retained<NSButton>,
    paste: Retained<NSButton>,
}

define_class!(
    // SAFETY: NSPanel has no subclassing requirements for this result panel.
    #[unsafe(super = NSPanel)]
    #[thread_kind = MainThreadOnly]
    #[ivars = OcrPanelIvars]
    pub struct OcrPanel;

    impl OcrPanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key(&self) -> bool {
            true
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main(&self) -> bool {
            false
        }
    }
);

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = OcrFields]
    struct OcrEditor;

    unsafe impl NSObjectProtocol for OcrEditor {}
    unsafe impl NSTextViewDelegate for OcrEditor {}
    unsafe impl NSTextDelegate for OcrEditor {
        #[unsafe(method(textDidChange:))]
        fn text_did_change(&self, _notification: &NSNotification) {
            self.set_actions_enabled(self.ivars().text.string().length() > 0);
        }
    }
);

impl OcrEditor {
    fn set_actions_enabled(&self, enabled: bool) {
        self.ivars().copy.setEnabled(enabled);
        self.ivars().paste.setEnabled(enabled);
    }
}

impl OcrPanel {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(OCR_WIDTH, OCR_HEIGHT));
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let this = Self::alloc(mtm).set_ivars(OcrPanelIvars);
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
        window.setMovableByWindowBackground(true);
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
        window.setBecomesKeyOnlyIfNeeded(false);
        window.setHidesOnDeactivate(false);
        window
    }
}

pub struct OcrWindow {
    pub window: Retained<OcrPanel>,
    pub content: Retained<NSView>,
    title_label: Retained<NSTextField>,
    status_label: Retained<NSTextField>,
    progress: Retained<NSProgressIndicator>,
    scroll: Retained<NSScrollView>,
    editor: Retained<OcrEditor>,
    close_button: Retained<NSButton>,
}

impl OcrWindow {
    pub fn new(mtm: MainThreadMarker, actions: &Actions, strings: Strings) -> Self {
        let window = OcrPanel::new(mtm);
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(OCR_WIDTH, OCR_HEIGHT));
        let glass = NSGlassEffectView::initWithFrame(NSGlassEffectView::alloc(mtm), rect);
        glass.setStyle(NSGlassEffectViewStyle::Regular);
        glass.setCornerRadius(PANEL_CORNER_RADIUS);
        glass::set_effect_interactive(&glass);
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
        glass::set_rounded_window_content(mtm, &window, &glass);

        let title_label =
            NSTextField::labelWithString(&NSString::from_str(strings.ocr_title()), mtm);
        title_label.setFont(Some(&font::bold(15.0)));
        title_label.setFrame(NSRect::new(
            NSPoint::new(PANEL_HORIZONTAL_INSET, OCR_HEIGHT - 38.0),
            NSSize::new(OCR_WIDTH - PANEL_HORIZONTAL_INSET * 2.0, 22.0),
        ));

        let status_label = NSTextField::wrappingLabelWithString(ns_string!(""), mtm);
        status_label.setFont(Some(&font::regular(11.0)));
        status_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        status_label.setMaximumNumberOfLines(2);
        status_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        status_label.setFrame(NSRect::new(
            NSPoint::new(PANEL_HORIZONTAL_INSET, OCR_HEIGHT - 68.0),
            NSSize::new(OCR_WIDTH - PANEL_HORIZONTAL_INSET * 2.0, 28.0),
        ));

        let progress = NSProgressIndicator::initWithFrame(
            NSProgressIndicator::alloc(mtm),
            NSRect::new(
                NSPoint::new(OCR_WIDTH - 16.0 - PANEL_HORIZONTAL_INSET, OCR_HEIGHT - 42.0),
                NSSize::new(16.0, 16.0),
            ),
        );
        progress.setStyle(NSProgressIndicatorStyle::Spinning);
        progress.setControlSize(NSControlSize::Small);
        progress.setIndeterminate(true);
        progress.setDisplayedWhenStopped(false);
        progress.setHidden(true);

        let text_view = NSTextView::initWithFrame(
            NSTextView::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(444.0, 228.0)),
        );
        text_view.setEditable(false);
        text_view.setSelectable(true);
        text_view.setRichText(false);
        text_view.setUsesFontPanel(false);
        text_view.setAllowsUndo(true);
        text_view.setDrawsBackground(false);
        text_view.setFont(Some(&font::regular(13.0)));
        text_view.setTextColor(Some(&NSColor::labelColor()));
        text_view.setTextContainerInset(NSSize::new(6.0, 6.0));
        text_view.setVerticallyResizable(true);
        text_view.setHorizontallyResizable(false);
        text_view.setMinSize(NSSize::new(0.0, 0.0));
        text_view.setMaxSize(NSSize::new(f64::MAX, f64::MAX));
        text_view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
        if let Some(container) = unsafe { text_view.textContainer() } {
            container.setWidthTracksTextView(true);
            container.setContainerSize(NSSize::new(444.0, f64::MAX));
        }
        text_view.setAccessibilityLabel(Some(&NSString::from_str(strings.ocr_text_label())));
        text_view.setAccessibilityHelp(Some(&NSString::from_str(strings.ocr_text_help())));

        let scroll = NSScrollView::initWithFrame(
            NSScrollView::alloc(mtm),
            NSRect::new(
                NSPoint::new(10.0, FOOTER_HEIGHT + 28.0),
                NSSize::new(OCR_WIDTH - 20.0, OCR_HEIGHT - 122.0),
            ),
        );
        scroll.setBorderType(NSBorderType::NoBorder);
        scroll.setDrawsBackground(false);
        scroll.setHasVerticalScroller(true);
        scroll.setHasHorizontalScroller(false);
        scroll.setAutohidesScrollers(true);
        scroll.setDocumentView(Some(&text_view));

        let copy_button = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(strings.ocr_copy()),
                Some(as_any(actions)),
                Some(objc2::sel!(copyOcrText:)),
                mtm,
            )
        };
        copy_button.setFont(Some(&font::regular(NSFont::systemFontSize())));
        copy_button.setBezelStyle(objc2_app_kit::NSBezelStyle::Push);
        copy_button.setAccessibilityHelp(Some(&NSString::from_str(strings.ocr_copy_help())));

        let paste_button = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(strings.ocr_paste()),
                Some(as_any(actions)),
                Some(objc2::sel!(pasteOcrText:)),
                mtm,
            )
        };
        paste_button.setFont(Some(&font::regular(NSFont::systemFontSize())));
        paste_button.setBezelStyle(objc2_app_kit::NSBezelStyle::Push);
        paste_button.setAccessibilityHelp(Some(&NSString::from_str(strings.ocr_paste_help())));

        let close_button = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(strings.ocr_close()),
                Some(as_any(actions)),
                Some(objc2::sel!(closeOcr:)),
                mtm,
            )
        };
        close_button.setFont(Some(&font::regular(NSFont::systemFontSize())));
        close_button.setBezelStyle(objc2_app_kit::NSBezelStyle::Push);

        for label in [&title_label, &status_label] {
            label.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewMinYMargin
                    | NSAutoresizingMaskOptions::ViewWidthSizable,
            );
        }
        progress.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewMinXMargin | NSAutoresizingMaskOptions::ViewMinYMargin,
        );
        scroll.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        for button in [&copy_button, &paste_button, &close_button] {
            button.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
        }
        copy_button.setKeyEquivalent(ns_string!("\r"));
        copy_button.setKeyEquivalentModifierMask(
            NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
        );
        paste_button.setKeyEquivalent(ns_string!("\r"));
        paste_button.setKeyEquivalentModifierMask(NSEventModifierFlags::Command);

        content.addSubview(&title_label);
        content.addSubview(&status_label);
        content.addSubview(&progress);
        content.addSubview(&scroll);
        content.addSubview(&copy_button);
        content.addSubview(&paste_button);
        content.addSubview(&close_button);

        window.setAccessibilityLabel(Some(&NSString::from_str(strings.ocr_title())));

        let editor = OcrEditor::alloc(mtm).set_ivars(OcrFields {
            text: text_view,
            copy: copy_button,
            paste: paste_button,
        });
        let editor: Retained<OcrEditor> = unsafe { msg_send![super(editor), init] };
        editor
            .ivars()
            .text
            .setDelegate(Some(ProtocolObject::from_ref(&*editor)));
        editor.set_actions_enabled(false);
        let window = Self {
            window,
            content,
            title_label,
            status_label,
            progress,
            scroll,
            editor,
            close_button,
        };
        window.layout();
        window
    }

    pub fn refresh_fonts(&self) {
        self.title_label.setFont(Some(&font::bold(15.0)));
        self.status_label.setFont(Some(&font::regular(11.0)));
        let fields = self.editor.ivars();
        fields.text.setFont(Some(&font::regular(13.0)));
        let button_font = font::regular(NSFont::systemFontSize());
        fields.copy.setFont(Some(&button_font));
        fields.paste.setFont(Some(&button_font));
        self.close_button.setFont(Some(&button_font));
        unsafe {
            if let (Some(layout), Some(container)) =
                (fields.text.layoutManager(), fields.text.textContainer())
            {
                layout.ensureLayoutForTextContainer(&container);
            }
        }
        self.layout();
    }

    fn clear_text(&self) {
        let text = &self.editor.ivars().text;
        text.setString(ns_string!(""));
        if let Some(undo) = text.undoManager() {
            undo.removeAllActions();
        }
        text.setEditable(false);
        self.editor.set_actions_enabled(false);
    }

    fn start_progress(&self) {
        unsafe { self.progress.startAnimation(None) };
        self.progress.setHidden(false);
    }

    fn stop_progress(&self) {
        unsafe { self.progress.stopAnimation(None) };
        self.progress.setHidden(true);
    }

    /// Shows indeterminate progress before the worker starts. This is the only
    /// path that raises the result window and takes key focus.
    pub fn show_progress(&self, mtm: MainThreadMarker, strings: Strings) {
        self.clear_text();
        self.status_label
            .setStringValue(&NSString::from_str(strings.ocr_progress()));
        self.start_progress();
        self.window.invalidateShadow();
        self.window.makeKeyAndOrderFront(None);
        objc2_app_kit::NSApplication::sharedApplication(mtm).activate();
    }

    /// Publishes recognized text without touching window key state, so a late
    /// result cannot steal focus from another app.
    pub fn present_result(&self, text: &str, strings: Strings) {
        self.stop_progress();
        let view = &self.editor.ivars().text;
        view.setString(&NSString::from_str(text));
        if let Some(undo) = view.undoManager() {
            undo.removeAllActions();
        }
        view.setEditable(true);
        view.setSelectable(true);
        self.editor.set_actions_enabled(!text.is_empty());
        self.status_label
            .setStringValue(&NSString::from_str(strings.ocr_done()));
    }

    pub fn present_empty(&self, strings: Strings) {
        self.stop_progress();
        self.clear_text();
        self.status_label
            .setStringValue(&NSString::from_str(strings.ocr_empty()));
    }

    pub fn present_error(&self, message: &str) {
        self.stop_progress();
        self.clear_text();
        self.status_label
            .setStringValue(&NSString::from_str(message));
    }

    pub fn text(&self) -> String {
        self.editor.ivars().text.string().to_string()
    }

    #[cfg(test)]
    pub(crate) fn status_text(&self) -> String {
        self.status_label.stringValue().to_string()
    }

    pub fn set_status(&self, message: &str) {
        self.status_label
            .setStringValue(&NSString::from_str(message));
    }

    pub fn hide_for_paste(&self) {
        self.window.orderOut(None);
    }

    pub fn restore_after_failure(&self, message: &str) {
        self.set_status(message);
        if !self.window.isVisible() {
            // A late failure must not steal focus from the paste target.
            self.window.orderFront(None);
        }
    }

    pub fn hide_and_clear(&self) {
        self.stop_progress();
        self.window.orderOut(None);
        self.clear_text();
    }

    /// Centers the window over the target screen's visible frame.
    pub fn place(&self, visible: NSRect) {
        let width = OCR_WIDTH.min((visible.size.width - OCR_SIDE_MARGIN * 2.0).max(360.0));
        let height = OCR_HEIGHT.min((visible.size.height - OCR_VERTICAL_MARGIN - 32.0).max(260.0));
        let x = visible.origin.x + (visible.size.width - width) / 2.0;
        let y = (visible.origin.y + visible.size.height - OCR_VERTICAL_MARGIN - height)
            .max(visible.origin.y + 32.0);
        self.window.setFrame_display(
            NSRect::new(NSPoint::new(x, y), NSSize::new(width, height)),
            true,
        );
        self.layout();
        self.window.invalidateShadow();
    }

    pub fn layout(&self) {
        let bounds = self.content.bounds();
        let width = bounds.size.width;
        let height = bounds.size.height;
        let horizontal = PANEL_HORIZONTAL_INSET;
        self.title_label.setFrame(NSRect::new(
            NSPoint::new(horizontal, height - 38.0),
            NSSize::new((width - horizontal * 2.0).max(120.0), 22.0),
        ));
        self.status_label.setFrame(NSRect::new(
            NSPoint::new(horizontal, height - 68.0),
            NSSize::new((width - horizontal * 2.0).max(120.0), 28.0),
        ));
        self.progress.setFrame(NSRect::new(
            NSPoint::new((width - horizontal - 16.0).max(120.0), height - 42.0),
            NSSize::new(16.0, 16.0),
        ));
        let footer = FOOTER_HEIGHT + 28.0;
        self.scroll.setFrame(NSRect::new(
            NSPoint::new(10.0, footer),
            NSSize::new(
                (width - 20.0).max(120.0),
                (height - 68.0 - footer - 6.0).max(60.0),
            ),
        ));
        let button_width = 112.0;
        let close_width = 72.0;
        self.close_button.setFrame(NSRect::new(
            NSPoint::new(width - horizontal - close_width, 20.0),
            NSSize::new(close_width, 28.0),
        ));
        self.editor.ivars().paste.setFrame(NSRect::new(
            NSPoint::new(width - horizontal - close_width - 10.0 - button_width, 20.0),
            NSSize::new(button_width, 28.0),
        ));
        self.editor.ivars().copy.setFrame(NSRect::new(
            NSPoint::new(
                width - horizontal - close_width - 20.0 - button_width * 2.0,
                20.0,
            ),
            NSSize::new(button_width, 28.0),
        ));
        let text_width = self.scroll.contentSize().width;
        let current_height = self.editor.ivars().text.frame().size.height;
        self.editor.ivars().text.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(text_width, current_height.max(self.scroll.contentSize().height)),
        ));
    }
}
