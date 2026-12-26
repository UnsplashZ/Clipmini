//! Native confirmation window for merging selections and previewing transforms.

mod job;
mod merge;

use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::rc::Weak;

use block2::RcBlock;
use objc2::rc::{Retained, Weak as ObjcWeak};
use objc2::runtime::{AnyObject, Bool, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadOnly, Message};
use objc2_app_kit::{
    NSAccessibility, NSAutoresizingMaskOptions, NSBackingStoreType, NSBeep, NSBezelStyle,
    NSBorderType, NSButton, NSColor, NSEventModifierFlags, NSFont, NSFontAttributeName,
    NSForegroundColorAttributeName, NSPanel, NSPopUpButton, NSScrollView, NSStringDrawing,
    NSTextDelegate, NSTextField, NSTextView, NSTextViewDelegate, NSView,
    NSWindowCollectionBehavior, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSCopying, NSDictionary, NSNotification, NSObjectProtocol,
    NSPoint, NSRange, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize, NSString, NSTimer,
    NSUTF8StringEncoding,
};

use self::job::{Job, JOB_FAILED};
use self::merge::{prefix, Merge, Order};
use crate::app::App;
use crate::macos::screen::active_screen;
use crate::ui::font;
use crate::ui::strings::Strings;
use clipmini::table::MAX_OUTPUT_BYTES;
use clipmini::transform::{
    Transform, INVALID_JSON, INVALID_TABLE, INVALID_URL_ESCAPE, INVALID_URL_UTF8, OUTPUT_TOO_LARGE,
};

const WIDTH: f64 = 640.0;
const INSET: f64 = 18.0;
const CONTENT_WIDTH: f64 = WIDTH - 2.0 * INSET;
const INVALID_SELECTION: &str = "Couldn't preview the selected text";
const INVALID_SEPARATOR: &str = "Invalid separator. Try another";

enum Session {
    Merge(Merge),
    Conversion(String),
}

enum Separator {
    Preset(&'static str),
    Custom(SeparatorSnapshot),
}

struct SeparatorSnapshot(Retained<NSString>);

// SAFETY: Only an immutable Foundation copy of the editable text enters this type.
unsafe impl Send for SeparatorSnapshot {}

impl Separator {
    fn with_text<T>(
        self,
        merge: &Merge,
        use_text: impl FnOnce(&str) -> T,
    ) -> Result<T, &'static str> {
        match self {
            Self::Preset(text) => Ok(use_text(text)),
            Self::Custom(SeparatorSnapshot(text)) => {
                let bytes = text.lengthOfBytesUsingEncoding(NSUTF8StringEncoding);
                merge.output_bytes(bytes)?;
                let data = text
                    .dataUsingEncoding(NSUTF8StringEncoding)
                    .ok_or(INVALID_SEPARATOR)?;
                let text = std::str::from_utf8(unsafe { data.as_bytes_unchecked() })
                    .map_err(|_| INVALID_SEPARATOR)?;
                Ok(use_text(text))
            }
        }
    }
}

enum Completion {
    Conversion(Result<String, (&'static str, String)>),
    MergePreview(String, Result<usize, &'static str>),
    Submit(Result<String, &'static str>, bool),
}

define_class!(
    #[unsafe(super = NSTextView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = Strings]
    struct SeparatorView;

    impl SeparatorView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, dirty: NSRect) {
            let _: () = unsafe { msg_send![super(self), drawRect: dirty] };
            if self.string().length() == 0 {
                let placeholder = NSString::from_str(self.ivars().t("例如 “,” 或 “|”", "Try “,” or “|”"));
                // Follow the separator field's own face so the hint matches it.
                let hint_font = self.font().unwrap_or_else(|| font::regular(12.0));
                unsafe {
                    let attributes = NSDictionary::<NSString, AnyObject>::from_slices(
                        &[NSFontAttributeName, NSForegroundColorAttributeName],
                        &[&hint_font, &NSColor::placeholderTextColor()],
                    );
                    placeholder.drawAtPoint_withAttributes(NSPoint::new(10.0, 4.0), Some(&attributes));
                }
            }
        }
    }
);

fn separator_fits(merge: &Merge, text: &NSString, range: NSRange, replacement: &NSString) -> bool {
    let preserved = text.length() - range.length;
    let units = preserved.saturating_add(replacement.length());
    // UTF-8 needs one to three bytes per UTF-16 unit. Only scan ambiguous edits.
    if merge.output_bytes(units).is_err() {
        return false;
    }
    if merge.output_bytes(units.saturating_mul(3)).is_ok() {
        return true;
    }
    let kept = if preserved == 0 {
        0
    } else {
        text.lengthOfBytesUsingEncoding(NSUTF8StringEncoding)
            - text
                .substringWithRange(range)
                .lengthOfBytesUsingEncoding(NSUTF8StringEncoding)
    };
    merge
        .output_bytes(kept + replacement.lengthOfBytesUsingEncoding(NSUTF8StringEncoding))
        .is_ok()
}

struct MergeControls {
    order: Retained<NSPopUpButton>,
    separator: Retained<NSPopUpButton>,
    custom: Retained<NSTextView>,
    custom_scroll: Retained<NSScrollView>,
    sources: Retained<NSTextView>,
}

impl MergeControls {
    fn new(content: &NSView, height: f64, strings: Strings) -> Self {
        let y = height - 48.0;
        let order = popup(
            content,
            rect(INSET, y, 193.0, 30.0),
            strings.t("记录顺序", "Entry Order"),
            &[
                strings.t("选择顺序", "Selection Order"),
                strings.t("最早复制的在前", "Oldest First"),
                strings.t("最近复制的在前", "Newest First"),
            ],
        );
        if let Some(menu) = order.menu() {
            menu.setAutoenablesItems(false);
        }
        for index in [1, 2] {
            if let Some(item) = order.itemAtIndex(index) {
                item.setEnabled(false);
            }
        }
        let separator = popup(
            content,
            rect(222.0, y, 145.0, 30.0),
            strings.t("分隔符", "Separator"),
            &[
                strings.t("换行", "Line Break"),
                strings.t("制表符", "Tab"),
                strings.t("逗号", "Comma"),
                strings.t("空格", "Space"),
                strings.t("自定义", "Custom"),
            ],
        );
        let (custom_scroll, custom) = text_box(
            content,
            rect(376.0, y, WIDTH - INSET - 376.0, 32.0),
            strings.t("自定义分隔符", "Custom Separator"),
            Some(strings),
            &font::regular(12.0),
        );
        custom.setAllowsUndo(true);
        custom.setAutomaticQuoteSubstitutionEnabled(false);
        custom.setAutomaticDashSubstitutionEnabled(false);
        custom.setAutomaticTextReplacementEnabled(false);
        custom.setAutomaticSpellingCorrectionEnabled(false);
        custom.setSmartInsertDeleteEnabled(false);
        custom_scroll.setHidden(true);

        let heading = NSTextField::labelWithString(
            &NSString::from_str(strings.t("合并顺序", "Merge Order")),
            content.mtm(),
        );
        heading.setFont(Some(&font::regular(NSFont::systemFontSize())));
        heading.setFrame(rect(INSET, height - 74.0, CONTENT_WIDTH, 20.0));
        content.addSubview(&heading);
        let (source_scroll, sources) = text_box(
            content,
            rect(INSET, height - 165.0, CONTENT_WIDTH, 88.0),
            strings.t("待合并的记录", "Entries in merge order"),
            None,
            &font::regular(12.0),
        );
        for popup in [&order, &separator] {
            popup.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
        }
        let top =
            NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMinYMargin;
        custom_scroll.setAutoresizingMask(top);
        heading.setAutoresizingMask(top);
        source_scroll.setAutoresizingMask(top);
        Self {
            order,
            separator,
            custom,
            custom_scroll,
            sources,
        }
    }

    fn order(&self) -> Order {
        match self.order.indexOfSelectedItem() {
            1 => Order::OldestFirst,
            2 => Order::NewestFirst,
            _ => Order::Selection,
        }
    }

    fn separator(&self) -> Separator {
        Separator::Preset(match self.separator.indexOfSelectedItem() {
            1 => "\t",
            2 => ",",
            3 => " ",
            4 => return Separator::Custom(SeparatorSnapshot(self.custom.string().copy())),
            _ => "\n",
        })
    }
}

struct ComposeIvars {
    app: Weak<App>,
    strings: Strings,
    session: RefCell<Option<Session>>,
    closed: Cell<bool>,
    can_confirm: Cell<bool>,
    submitting: Cell<bool>,
    job: RefCell<Option<Job<Completion>>>,
    timer: RefCell<Option<Retained<NSTimer>>>,
    merge: Option<MergeControls>,
    status: Retained<NSTextField>,
    preview: Retained<NSTextView>,
    copy: Retained<NSButton>,
    paste: Retained<NSButton>,
}

define_class!(
    // SAFETY: NSPanel delegate and responder callbacks run on the main thread.
    #[unsafe(super = NSPanel)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ComposeIvars]
    struct ComposePanel;

    unsafe impl NSObjectProtocol for ComposePanel {}

    unsafe impl NSWindowDelegate for ComposePanel {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            if self.isKeyWindow() {
                self.end(false, |app| app.finish_compose(None));
            } else {
                self.end(false, App::abandon_compose);
            }
        }
    }

    unsafe impl NSTextDelegate for ComposePanel {
        #[unsafe(method(textDidChange:))]
        fn text_did_change(&self, _notification: &NSNotification) {
            if let Some(controls) = &self.ivars().merge {
                NSView::setNeedsDisplay(&controls.custom, true);
            }
            self.refresh_merge();
        }
    }

    unsafe impl NSTextViewDelegate for ComposePanel {
        #[unsafe(method(textView:shouldChangeTextInRange:replacementString:))]
        fn should_change_separator(
            &self,
            view: &NSTextView,
            range: NSRange,
            replacement: Option<&NSString>,
        ) -> bool {
            if self.ivars().submitting.get() {
                false
            } else {
                replacement.is_none_or(|replacement| {
                    let session = self.ivars().session.borrow();
                    let Some(Session::Merge(merge)) = session.as_ref() else { return false };
                    let valid = separator_fits(merge, &view.string(), range, replacement);
                    if !valid {
                        NSBeep();
                    }
                    valid
                })
            }
        }

        #[unsafe(method(textView:doCommandBySelector:))]
        unsafe fn text_view_command(&self, view: &NSTextView, command: Sel) -> bool {
            if command == sel!(cancelOperation:) {
                self.finish(None);
                true
            } else if command == sel!(insertTab:) {
                self.selectNextKeyView(Some(view));
                true
            } else if command == sel!(insertBacktab:) {
                self.selectPreviousKeyView(Some(view));
                true
            } else {
                false
            }
        }
    }

    impl ComposePanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> Bool {
            Bool::YES
        }

        #[unsafe(method(clipminiComposeOrder:))]
        fn choose_order(&self, _sender: &AnyObject) {
            if !self.ivars().submitting.get() {
                self.refresh_order();
                self.refresh_merge();
            }
        }

        #[unsafe(method(clipminiComposeSeparator:))]
        fn choose_separator(&self, _sender: &AnyObject) {
            let ivars = self.ivars();
            if ivars.submitting.get() {
                return;
            }
            if let Some(controls) = &ivars.merge {
                let custom = controls.separator.indexOfSelectedItem() == 4;
                controls.custom_scroll.setHidden(!custom);
                if custom {
                    self.makeFirstResponder(Some(&controls.custom));
                }
            }
            self.refresh_merge();
        }

        #[unsafe(method(clipminiComposeCopy:))]
        fn copy_result(&self, _sender: &AnyObject) {
            self.confirm(true);
        }

        #[unsafe(method(clipminiComposePaste:))]
        fn paste_result(&self, _sender: &AnyObject) {
            self.confirm(false);
        }

        #[unsafe(method(clipminiComposeCancel:))]
        fn cancel(&self, _sender: &AnyObject) {
            self.finish(None);
        }

        #[unsafe(method(cancelOperation:))]
        fn cancel_operation(&self, _sender: Option<&AnyObject>) {
            self.finish(None);
        }
    }
);

pub struct Compose {
    window: Retained<ComposePanel>,
}

impl Compose {
    pub fn new(
        mtm: MainThreadMarker,
        app: Weak<App>,
        strings: Strings,
        entries: Vec<(i64, String)>,
        transform: Option<Transform>,
    ) -> Self {
        let (session, conversion, error) = match prepare(entries, transform) {
            Ok(Preparation::Merge(merge)) => (Some(Session::Merge(merge)), None, None),
            Ok(Preparation::Conversion(original, transform)) => {
                (None, Some((original, transform)), None)
            }
            Err(error) => (None, None, Some(error)),
        };
        let screen = active_screen(mtm).map(|screen| screen.visibleFrame());
        let desired_height: f64 = if transform.is_some() { 402.0 } else { 500.0 };
        let height = screen.map_or(desired_height, |frame| {
            desired_height.min((frame.size.height - 36.0).max(300.0))
        });
        let frame = rect(0.0, 0.0, WIDTH, height);
        let content = NSView::initWithFrame(NSView::alloc(mtm), frame);
        let merge = transform
            .is_none()
            .then(|| MergeControls::new(&content, height, strings));
        let status_y = if merge.is_some() {
            height - 207.0
        } else {
            height - 53.0
        };
        let status = NSTextField::wrappingLabelWithString(ns_string!(""), mtm);
        status.setFont(Some(&font::regular(NSFont::systemFontSize())));
        status.setFrame(rect(INSET, status_y, CONTENT_WIDTH, 36.0));
        status.setMaximumNumberOfLines(2);
        content.addSubview(&status);
        status.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMinYMargin,
        );
        // JSON indentation and transposed tables only line up in a fixed-pitch face.
        let preview_font = if matches!(
            transform,
            Some(Transform::FormatJson | Transform::Transpose)
        ) {
            font::monospaced(12.0)
        } else {
            font::regular(12.0)
        };
        let (preview_scroll, preview) = text_box(
            &content,
            rect(INSET, 57.0, CONTENT_WIDTH, status_y - 60.0),
            strings.t("结果预览", "Result Preview"),
            None,
            &preview_font,
        );
        preview_scroll.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        let (copy, paste, cancel) = footer(&content, strings);

        let allocated = ComposePanel::alloc(mtm).set_ivars(ComposeIvars {
            app,
            strings,
            session: RefCell::new(session),
            closed: Cell::new(false),
            can_confirm: Cell::new(false),
            submitting: Cell::new(false),
            job: RefCell::new(None),
            timer: RefCell::new(None),
            merge,
            status,
            preview,
            copy,
            paste,
        });
        let window: Retained<ComposePanel> = unsafe {
            msg_send![
                super(allocated),
                initWithContentRect: frame,
                styleMask: NSWindowStyleMask::Titled | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Resizable | NSWindowStyleMask::NonactivatingPanel,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setDelegate(Some(ProtocolObject::from_ref(&*window)));
        window.setContentMinSize(NSSize::new(
            WIDTH,
            if transform.is_some() { 200.0 } else { 300.0 },
        ));
        window.setContentView(Some(&content));
        window.setFloatingPanel(true);
        window.setBecomesKeyOnlyIfNeeded(false);
        window.setHidesOnDeactivate(false);
        window.setLevel(objc2_app_kit::NSFloatingWindowLevel);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        let title = transform.map_or_else(
            || strings.t("合并预览", "Merge Preview"),
            |op| op.label(strings.zh()),
        );
        window.setTitle(&NSString::from_str(title));
        window.setAccessibilityLabel(Some(&NSString::from_str(title)));
        if let Some(screen) = screen {
            let frame = window.frame();
            window.setFrameOrigin(NSPoint::new(
                screen.origin.x + ((screen.size.width - frame.size.width) / 2.0).max(0.0),
                screen.origin.y + ((screen.size.height - frame.size.height) / 2.0).max(0.0),
            ));
        } else {
            window.center();
        }

        let ivars = window.ivars();
        bind(&ivars.copy, &window, sel!(clipminiComposeCopy:));
        bind(&ivars.paste, &window, sel!(clipminiComposePaste:));
        bind(&cancel, &window, sel!(clipminiComposeCancel:));
        if let Some(controls) = &ivars.merge {
            bind(&controls.order, &window, sel!(clipminiComposeOrder:));
            bind(
                &controls.separator,
                &window,
                sel!(clipminiComposeSeparator:),
            );
            controls
                .custom
                .setDelegate(Some(ProtocolObject::from_ref(&*window)));
            window.setInitialFirstResponder(Some(&controls.separator));
        } else {
            window.setInitialFirstResponder(Some(&ivars.preview));
        }
        if let Some(error) = error {
            window.render("", Err(error), false);
        } else if let Some((original, transform)) = conversion {
            window.start_job(move || Completion::Conversion(convert(original, transform)));
        } else {
            window.refresh_order();
            window.refresh_merge();
        }
        window.recalculateKeyViewLoop();
        window.makeKeyAndOrderFront(None);
        Self { window }
    }

    pub fn set_copy_times(&self, times: &[(i64, i64)]) {
        let ivars = self.window.ivars();
        let Some(controls) = &ivars.merge else { return };
        let available = match ivars.session.borrow_mut().as_mut() {
            Some(Session::Merge(merge)) => merge.set_copy_times(times),
            _ => return,
        };
        if !available {
            controls.order.selectItemAtIndex(0);
        }
        for index in [1, 2] {
            if let Some(item) = controls.order.itemAtIndex(index) {
                item.setEnabled(available);
            }
        }
        self.window.refresh_order();
        self.window.refresh_merge();
    }

    pub fn dismiss(&self) {
        self.window.hide();
    }

    pub fn is_visible(&self) -> bool {
        self.window.isVisible()
    }
}

impl Drop for Compose {
    fn drop(&mut self) {
        self.window.hide();
    }
}

impl ComposePanel {
    fn refresh_order(&self) {
        let ivars = self.ivars();
        let Some(controls) = &ivars.merge else { return };
        let mut session = ivars.session.borrow_mut();
        let Some(Session::Merge(merge)) = session.as_mut() else {
            return;
        };
        merge.set_order(controls.order());
        let mut sources = String::new();
        for (index, (_, text)) in merge.entries().enumerate() {
            use std::fmt::Write;
            let end = text.floor_char_boundary(88);
            let line = text[..end].split(['\r', '\n']).next().unwrap_or_default();
            let snippet = if text.is_empty() {
                ivars.strings.t("（空）", "(empty)")
            } else {
                line
            };
            let ellipsis = if line.len() < text.len() { "…" } else { "" };
            let _ = writeln!(sources, "{}. {snippet}{ellipsis}", index + 1);
        }
        set_text(&controls.sources, &sources);
    }

    fn refresh_merge(&self) {
        let ivars = self.ivars();
        if ivars.closed.get() || ivars.submitting.get() {
            return;
        }
        let (Some(controls), Some(Session::Merge(merge))) =
            (&ivars.merge, &*ivars.session.borrow())
        else {
            return;
        };
        match controls.separator() {
            Separator::Preset(separator) => {
                self.stop_job();
                let (preview, bytes) = merge.preview(separator);
                self.render(&preview, bytes, false);
            }
            separator => {
                let merge = merge.clone();
                self.start_job(move || {
                    match separator.with_text(&merge, |text| merge.preview(text)) {
                        Ok((preview, bytes)) => Completion::MergePreview(preview, bytes),
                        Err(error) => Completion::MergePreview(String::new(), Err(error)),
                    }
                });
            }
        }
    }

    fn start_job(&self, work: impl FnOnce() -> Completion + Send + 'static) {
        let ivars = self.ivars();
        ivars.job.replace(Some(Job::new(work)));
        self.set_can_confirm(false);
        self.poll_job();
        if ivars.job.borrow().is_none() {
            return;
        }
        if ivars.timer.borrow().is_none() {
            let weak = ObjcWeak::new(self);
            let first_tick = Cell::new(true);
            let update = RcBlock::new(move |timer: NonNull<NSTimer>| {
                if let Some(panel) = weak.load() {
                    panel.poll_job();
                    let ui = panel.ivars();
                    if first_tick.replace(false) && ui.job.borrow().is_some() {
                        ui.status.setTextColor(Some(&NSColor::labelColor()));
                        ui.status.setStringValue(&NSString::from_str(
                            ui.strings.t("正在处理文本…", "Processing text…"),
                        ));
                    }
                } else {
                    unsafe { timer.as_ref() }.invalidate();
                }
            });
            let timer = unsafe {
                let timer = NSTimer::timerWithTimeInterval_repeats_block(1.0 / 30.0, true, &update);
                NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
                timer
            };
            ivars.timer.replace(Some(timer));
        }
    }

    fn poll_job(&self) {
        let ivars = self.ivars();
        let result = ivars.job.borrow_mut().as_mut().and_then(Job::poll);
        let Some(result) = result else {
            return;
        };
        self.stop_job();
        match result {
            Ok(Completion::Conversion(Ok(output))) => {
                let preview = prefix([output.as_str()]);
                let bytes = output.len();
                ivars.session.replace(Some(Session::Conversion(output)));
                self.render(&preview, Ok(bytes), false);
            }
            Ok(Completion::Conversion(Err((error, source)))) => {
                self.render(&source, Err(error), !source.is_empty());
            }
            Ok(Completion::MergePreview(preview, bytes)) => self.render(&preview, bytes, false),
            Ok(Completion::Submit(Ok(output), copy_only)) => {
                if self.isKeyWindow() {
                    self.finish(Some((output, copy_only)));
                } else {
                    self.set_submitting(false);
                    self.set_can_confirm(true);
                    ivars
                        .status
                        .setStringValue(&NSString::from_str(ivars.strings.t(
                            "窗口已切换，请再次选择复制或粘贴",
                            "Window changed. Choose Copy or Paste again",
                        )));
                }
            }
            Ok(Completion::Submit(Err(error), _)) => {
                self.set_submitting(false);
                self.render("", Err(error), false);
            }
            Err(error) => {
                if ivars.submitting.get() {
                    self.set_submitting(false);
                    self.set_can_confirm(true);
                    ivars.status.setTextColor(Some(&NSColor::systemRedColor()));
                    ivars
                        .status
                        .setStringValue(&NSString::from_str(error_message(ivars.strings, error)));
                } else {
                    self.render("", Err(error), false);
                }
            }
        }
    }

    fn stop_job(&self) {
        let ivars = self.ivars();
        ivars.job.take();
        if let Some(timer) = ivars.timer.take() {
            timer.invalidate();
        }
    }

    fn set_can_confirm(&self, enabled: bool) {
        let ivars = self.ivars();
        ivars.can_confirm.set(enabled);
        ivars.copy.setEnabled(enabled);
        ivars.paste.setEnabled(enabled);
    }

    fn set_submitting(&self, submitting: bool) {
        let ivars = self.ivars();
        ivars.submitting.set(submitting);
        if let Some(controls) = &ivars.merge {
            controls.order.setEnabled(!submitting);
            controls.separator.setEnabled(!submitting);
            controls.custom.setEditable(!submitting);
        }
    }

    fn render(&self, preview: &str, bytes: Result<usize, &'static str>, original: bool) {
        let ivars = self.ivars();
        self.set_can_confirm(bytes.is_ok());
        let status = match bytes {
            Ok(bytes) => output_status(ivars.strings, bytes, preview.len()),
            Err(error) => {
                let message = error_message(ivars.strings, error);
                if original {
                    format!(
                        "{message} · {}",
                        ivars.strings.t("下方为原文", "Original text below")
                    )
                } else {
                    message.into()
                }
            }
        };
        let color = if bytes.is_ok() {
            NSColor::labelColor()
        } else {
            NSColor::systemRedColor()
        };
        ivars.status.setTextColor(Some(&color));
        ivars.status.setStringValue(&NSString::from_str(&status));
        set_text(&ivars.preview, preview);
    }

    fn confirm(&self, copy_only: bool) {
        let ivars = self.ivars();
        if ivars.closed.get() || !ivars.can_confirm.get() || !self.isKeyWindow() {
            return;
        }
        let output = {
            let mut session = ivars.session.borrow_mut();
            match session.as_mut() {
                Some(Session::Conversion(output)) => std::mem::take(output),
                Some(Session::Merge(merge)) => {
                    let Some(controls) = &ivars.merge else { return };
                    let separator = controls.separator();
                    let merge = merge.clone();
                    drop(session);
                    self.set_can_confirm(false);
                    self.set_submitting(true);
                    self.start_job(move || {
                        let output = separator
                            .with_text(&merge, |text| merge.output(text))
                            .and_then(|result| result);
                        Completion::Submit(output, copy_only)
                    });
                    return;
                }
                None => return,
            }
        };
        self.finish(Some((output, copy_only)));
    }

    fn finish(&self, result: Option<(String, bool)>) {
        self.end(true, |app| app.finish_compose(result));
    }

    fn end(&self, order_out: bool, notify: impl FnOnce(&App)) {
        let _window = self.retain();
        if self.close_session() {
            if let Some(app) = self.ivars().app.upgrade() {
                notify(&app);
            }
            // The callback yields activation while the panel still owns focus.
            if order_out {
                self.orderOut(None);
            }
        }
    }

    fn hide(&self) {
        if self.close_session() {
            self.orderOut(None);
        }
    }

    fn close_session(&self) -> bool {
        let ivars = self.ivars();
        if ivars.closed.replace(true) {
            return false;
        }
        self.stop_job();
        ivars.session.borrow_mut().take();
        ivars.preview.setString(ns_string!(""));
        if let Some(controls) = &ivars.merge {
            controls.sources.setString(ns_string!(""));
            controls.custom.setString(ns_string!(""));
        }
        true
    }
}

enum Preparation {
    Merge(Merge),
    Conversion(String, Transform),
}

fn prepare(
    mut entries: Vec<(i64, String)>,
    transform: Option<Transform>,
) -> Result<Preparation, &'static str> {
    match transform {
        Some(transform) if entries.len() == 1 => {
            let (_, original) = entries.pop().unwrap();
            Ok(Preparation::Conversion(original, transform))
        }
        None if entries.len() >= 2 => Merge::new(entries).map(Preparation::Merge),
        _ => Err(INVALID_SELECTION),
    }
}

fn convert(original: String, transform: Transform) -> Result<String, (&'static str, String)> {
    if transform == Transform::PlainText && original.len() <= MAX_OUTPUT_BYTES {
        return Ok(original);
    }
    transform
        .apply(&original)
        .map_err(|error| (error, prefix([original.as_str()])))
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(width, height))
}

fn popup(content: &NSView, frame: NSRect, label: &str, items: &[&str]) -> Retained<NSPopUpButton> {
    let popup =
        NSPopUpButton::initWithFrame_pullsDown(NSPopUpButton::alloc(content.mtm()), frame, false);
    popup.setFont(Some(&font::regular(NSFont::systemFontSize())));
    popup.setAccessibilityLabel(Some(&NSString::from_str(label)));
    for item in items {
        popup.addItemWithTitle(&NSString::from_str(item));
    }
    content.addSubview(&popup);
    popup
}

fn text_box(
    content: &NSView,
    frame: NSRect,
    label: &str,
    separator: Option<Strings>,
    text_font: &NSFont,
) -> (Retained<NSScrollView>, Retained<NSTextView>) {
    let mtm = content.mtm();
    let bounds = rect(0.0, 0.0, frame.size.width, frame.size.height);
    let text = if let Some(strings) = separator {
        let this = SeparatorView::alloc(mtm).set_ivars(strings);
        let view: Retained<SeparatorView> =
            unsafe { msg_send![super(this), initWithFrame: bounds] };
        view.into_super()
    } else {
        NSTextView::initWithFrame(NSTextView::alloc(mtm), bounds)
    };
    text.setEditable(separator.is_some());
    text.setSelectable(true);
    text.setRichText(false);
    text.setImportsGraphics(false);
    text.setFont(Some(text_font));
    text.setTextContainerInset(NSSize::new(5.0, 4.0));
    text.setVerticallyResizable(true);
    text.setHorizontallyResizable(false);
    text.setMinSize(NSSize::new(0.0, 0.0));
    text.setMaxSize(NSSize::new(f64::MAX, f64::MAX));
    text.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
    if let Some(container) = unsafe { text.textContainer() } {
        container.setWidthTracksTextView(true);
        container.setContainerSize(NSSize::new(frame.size.width, f64::MAX));
    }
    text.setAccessibilityLabel(Some(&NSString::from_str(label)));
    let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), frame);
    scroll.setBorderType(NSBorderType::BezelBorder);
    scroll.setHasVerticalScroller(true);
    scroll.setAutohidesScrollers(true);
    scroll.setDocumentView(Some(&text));
    content.addSubview(&scroll);
    (scroll, text)
}

fn set_text(view: &NSTextView, text: &str) {
    view.setString(&NSString::from_str(text));
    view.setSelectedRange(NSRange::new(0, 0));
    view.scrollRangeToVisible(NSRange::new(0, 0));
}

fn footer(
    content: &NSView,
    strings: Strings,
) -> (Retained<NSButton>, Retained<NSButton>, Retained<NSButton>) {
    let button = |title, x, width| {
        let button = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(title),
                None,
                None,
                content.mtm(),
            )
        };
        button.setFont(Some(&font::regular(NSFont::systemFontSize())));
        button.setBezelStyle(NSBezelStyle::Push);
        button.setFrame(rect(x, 13.0, width, 30.0));
        content.addSubview(&button);
        button
    };
    let copy = button(
        strings.t("复制 ⌘⇧↩", "Copy ⌘⇧↩"),
        WIDTH - INSET - 264.0,
        146.0,
    );
    copy.setKeyEquivalent(ns_string!("\r"));
    copy.setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Shift);
    let paste = button(
        strings.t("粘贴 ⌘↩", "Paste ⌘↩"),
        WIDTH - INSET - 112.0,
        112.0,
    );
    copy.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
    paste.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
    paste.setKeyEquivalent(ns_string!("\r"));
    paste.setKeyEquivalentModifierMask(NSEventModifierFlags::Command);
    let cancel = button(strings.cancel(), INSET, 94.0);
    (copy, paste, cancel)
}

fn bind(control: &objc2_app_kit::NSControl, window: &ComposePanel, action: Sel) {
    // SAFETY: The controls and their target share the lifetime of this panel.
    unsafe {
        control.setTarget(Some(window.as_ref()));
        control.setAction(Some(action));
    }
}

fn output_status(strings: Strings, bytes: usize, visible: usize) -> String {
    match (strings.zh(), bytes == visible) {
        (true, true) => format!("结果预览 · {bytes} 字节"),
        (true, false) => format!("共 {bytes} 字节 · 预览前 {visible} 字节"),
        (false, true) if bytes == 1 => "Preview · 1 byte".into(),
        (false, true) => format!("Preview · {bytes} bytes"),
        (false, false) => format!("{bytes} bytes · Showing the first {visible} bytes"),
    }
}

fn error_message(strings: Strings, error: &'static str) -> &'static str {
    match error {
        OUTPUT_TOO_LARGE => strings.t("文本超出大小限制", "Text exceeds the size limit"),
        INVALID_TABLE => strings.t(
            "请使用每行列数相同的 CSV 或 TSV 表格",
            "Use CSV or TSV with the same number of columns in each row",
        ),
        INVALID_JSON => strings.t("JSON 格式有误", "Invalid JSON"),
        INVALID_URL_ESCAPE => strings.t(
            "% 后需跟两位十六进制数字",
            "Each % must be followed by two hex digits",
        ),
        INVALID_URL_UTF8 => strings.t(
            "解码后的文字不是有效的 UTF-8",
            "Invalid UTF-8 after decoding",
        ),
        INVALID_SELECTION => strings.t("无法预览所选文本", error),
        INVALID_SEPARATOR => strings.t("分隔符无效，请换一个", error),
        JOB_FAILED => strings.t("处理失败，请重试", "Processing failed. Try again"),
        _ => error,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn check_key_notifications(app: &std::rc::Rc<App>, mtm: MainThreadMarker) {
        use objc2_app_kit::{NSWindowDidBecomeKeyNotification, NSWindowDidResignKeyNotification};
        use objc2_foundation::NSNotificationCenter;
        let compose = Compose::new(
            mtm,
            std::rc::Rc::downgrade(app),
            Strings::new(false),
            vec![(1, "one".into()), (2, "two".into())],
            None,
        );
        let window = &compose.window;
        // Synthesize key changes in this isolated process even on headless CI.
        let center = NSNotificationCenter::defaultCenter();
        unsafe {
            center.postNotificationName_object(NSWindowDidBecomeKeyNotification, Some(window));
        }
        assert!(app.runtime.coord.lock().nonactivating_panel_key);
        unsafe {
            center.postNotificationName_object(NSWindowDidResignKeyNotification, Some(window));
        }
        assert!(!app.runtime.coord.lock().nonactivating_panel_key);
        window.end(true, |_| assert!(window.isVisible()));
        assert!(!window.isVisible());
    }

    #[test]
    fn invalid_conversion_preserves_original_preview_and_disables_confirmation() {
        let input = "[1,]";
        assert_eq!(
            convert(input.into(), Transform::FormatJson),
            Err((INVALID_JSON, input.into()))
        );
    }

    #[test]
    fn preview_requires_all_expected_inputs_and_accepts_an_empty_conversion() {
        assert!(matches!(
            prepare(vec![(17, "001".into())], None),
            Err(INVALID_SELECTION)
        ));
        let preparation = prepare(vec![(17, " \n".into())], Some(Transform::Trim));
        let Ok(Preparation::Conversion(input, transform)) = preparation else {
            panic!("expected a pending conversion");
        };
        assert_eq!(convert(input, transform), Ok(String::new()));
    }

    #[test]
    fn separator_edit_checks_utf8_and_repeated_separators_before_replacing_text() {
        let merge = Merge::new(vec![
            (1, "x".repeat(MAX_OUTPUT_BYTES - 6)),
            (2, "".into()),
            (3, "".into()),
        ])
        .unwrap();
        let text = ns_string!("a,");
        let range = NSRange::new(1, 1);
        assert!(separator_fits(&merge, text, range, ns_string!("é")));
        assert!(!separator_fits(&merge, text, range, ns_string!("中")));
        assert!(!separator_fits(&merge, text, range, ns_string!("abcd")));
        assert_eq!(text.to_string(), "a,");
    }

    #[test]
    fn custom_separator_preserves_embedded_nul_and_counts_utf8_before_merging() {
        let merge = Merge::new(vec![(1, "001".into()), (2, "002".into())]).unwrap();
        let separator = Separator::Custom(SeparatorSnapshot(NSString::from_str("中\0😺")));
        assert_eq!(
            separator.with_text(&merge, |text| merge.output(text)),
            Ok(Ok("001中\0😺002".into()))
        );

        let merge =
            Merge::new(vec![(1, "x".repeat(MAX_OUTPUT_BYTES - 3)), (2, "".into())]).unwrap();
        let separator = Separator::Custom(SeparatorSnapshot(NSString::from_str("😺")));
        assert_eq!(
            separator.with_text(&merge, |_| unreachable!()),
            Err(OUTPUT_TOO_LARGE)
        );
    }
}
