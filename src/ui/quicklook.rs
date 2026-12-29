//! A child panel keeps typing, selection and paste targeting in the history window.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::ptr::NonNull;
use std::rc::Weak as AppWeak;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use block2::RcBlock;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, Sel};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSBackingStoreType, NSButton, NSColor, NSEvent, NSEventModifierFlags,
    NSEventType, NSFont, NSGlassEffectView, NSGlassEffectViewStyle, NSImage, NSLineBreakMode,
    NSPanel, NSSearchField, NSTextAlignment, NSTextField, NSView, NSWindow, NSWindowOrderingMode,
    NSWindowStyleMask,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSPoint, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize,
    NSString, NSTimer,
};

use super::reading::find::{Direction, Pattern};
use super::reading::ReadingView;
use super::strings::Strings;
use super::zoom::ZoomView;
use crate::app::App;
use crate::config::{PreviewBody, RowModel, PANEL_CORNER_RADIUS, PANEL_HORIZONTAL_INSET};
use crate::macos::{glass, text_input};
use crate::ui::font;
use clipmini::table::Table;

mod grid;
mod task;

use grid::{GridView, Source};
use task::{Lane, Task};

struct TextPreview {
    text: Arc<String>,
    raw: ReadingView,
    parsed: Option<Option<Arc<Table>>>,
    grid: Option<GridView>,
    output: Option<(Arc<String>, ReadingView)>,
    query: String,
    found: Option<SearchHit>,
}

#[derive(Clone)]
enum Match {
    Text(Range<usize>),
    Cell(usize, usize),
}

#[derive(Clone)]
struct SearchHit {
    location: Match,
    index: usize,
    total: usize,
}

impl SearchHit {
    fn new(location: Match, direction: Direction, current: Option<&Self>, total: usize) -> Self {
        let index = match (direction, current) {
            (Direction::Next, Some(hit)) if hit.index < total => hit.index + 1,
            (Direction::Next, _) => 1,
            (Direction::Previous, Some(hit)) if hit.index > 1 => hit.index - 1,
            (Direction::Previous, _) => total,
        };
        Self {
            location,
            index,
            total,
        }
    }

    fn status(&self) -> String {
        let count = format!("{} / {}", self.index, self.total);
        match self.location {
            Match::Text(_) => count,
            Match::Cell(row, col) => format!("{count} · {}{}", grid::column_name(col), row + 1),
        }
    }
}

#[derive(Default)]
struct Jobs {
    parse: Option<Task<Option<Table>>>,
    search: Option<Task<Option<SearchHit>>>,
    export: Option<(grid::Region, Task<Option<String>>)>,
}

impl Jobs {
    fn pending(&self) -> bool {
        self.parse.is_some() || self.search.is_some() || self.export.is_some()
    }
}

struct Toolbar {
    header: Retained<NSView>,
    footer: Retained<NSView>,
    find: Retained<ClipPreviewFind>,
    navigation: [Retained<NSButton>; 2],
    mode: Retained<NSButton>,
    dimensions: Retained<NSTextField>,
    copy: Retained<NSButton>,
    paste: Retained<NSButton>,
    transpose: Retained<NSButton>,
    status: Retained<NSTextField>,
}

pub(super) struct PreviewIvars {
    content: Retained<NSView>,
    title: Retained<NSTextField>,
    message: Retained<NSTextField>,
    controls: Retained<NSView>,
    hints: Retained<NSTextField>,
    toolbar: RefCell<Option<Toolbar>>,
    viewport: NSRect,
    text_viewport: NSRect,
    strings: Strings,
    scale: f64,
    app: RefCell<AppWeak<App>>,
    zoom: RefCell<Option<ZoomView>>,
    text: RefCell<Option<TextPreview>>,
    jobs: RefCell<Jobs>,
    polling: Cell<bool>,
    editing_find: Cell<bool>,
    transferring_focus: Cell<bool>,
}

define_class!(
    #[unsafe(super = NSSearchField)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    struct ClipPreviewFind;

    impl ClipPreviewFind {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool { true }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            if let Some(panel) = self.window().and_then(|window| window.downcast::<QuickPanel>().ok()) {
                panel.begin_find_editing();
            }
            unsafe { msg_send![super(self), mouseDown: event] }
        }
    }
);

define_class!(
    // SAFETY: This NSPanel subclass and its target/action methods run on the main thread.
    #[unsafe(super = NSPanel)]
    #[thread_kind = MainThreadOnly]
    #[ivars = PreviewIvars]
    pub(super) struct QuickPanel;

    impl QuickPanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key(&self) -> bool { self.ivars().editing_find.get() }

        #[unsafe(method(resignKeyWindow))]
        fn resign_key(&self) {
            let _: () = unsafe { msg_send![super(self), resignKeyWindow] };
            if self.ivars().editing_find.replace(false) {
                self.dismiss();
            }
        }

        #[unsafe(method(sendEvent:))]
        fn send_event(&self, event: &NSEvent) {
            if event.r#type() != NSEventType::KeyDown || !self.handle_key(event) {
                let _: () = unsafe { msg_send![super(self), sendEvent: event] };
            }
        }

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

        #[unsafe(method(findPreview:))]
        fn submit_find(&self, _sender: &AnyObject) {
            if self.ivars().editing_find.get() {
                self.find_from_field(Direction::Next, false);
            }
        }

        #[unsafe(method(previousPreviewMatch:))]
        fn previous_match(&self, _sender: &AnyObject) {
            self.find_from_field(Direction::Previous, true);
        }

        #[unsafe(method(nextPreviewMatch:))]
        fn next_match(&self, _sender: &AnyObject) {
            self.find_from_field(Direction::Next, true);
        }

        #[unsafe(method(togglePreviewTable:))]
        fn toggle_preview_table(&self, _sender: &AnyObject) { self.toggle_table(); }

        #[unsafe(method(copyPreviewSelection:))]
        fn copy_selection(&self, _sender: &AnyObject) { self.use_selection(true); }

        #[unsafe(method(pastePreviewSelection:))]
        fn paste_selection(&self, _sender: &AnyObject) { self.use_selection(false); }

        #[unsafe(method(transposePreviewSelection:))]
        fn transpose_selection(&self, _sender: &AnyObject) { self.export_selection(true); }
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
        let text_viewport = NSRect::new(
            viewport.origin,
            NSSize::new(viewport.size.width, viewport.size.height - 38.0),
        );
        let content = NSView::initWithFrame(NSView::alloc(mtm), bounds);
        let title = label(
            mtm,
            NSRect::new(
                NSPoint::new(120.0, height - 34.0),
                NSSize::new(width - 240.0, 20.0),
            ),
        );
        title.setFont(Some(&font::bold(NSFont::systemFontSize())));
        let message = label(
            mtm,
            NSRect::new(
                NSPoint::new(inset, height / 2.0 - 10.0),
                NSSize::new(viewport.size.width, 20.0),
            ),
        );
        message.setFont(Some(&font::regular(NSFont::systemFontSize())));
        let hints = label(
            mtm,
            NSRect::new(
                NSPoint::new(inset, 10.0),
                NSSize::new(viewport.size.width, 18.0),
            ),
        );
        hints.setStringValue(&NSString::from_str(strings.t(
            "↑↓ 切换记录    ↩ 粘贴    空格或 Esc 返回",
            "↑↓ Browse    ↩ Paste    Space or Esc to return",
        )));
        hints.setTextColor(Some(&NSColor::secondaryLabelColor()));
        hints.setFont(Some(&font::regular(NSFont::smallSystemFontSize())));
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
            hints,
            toolbar: RefCell::new(None),
            viewport,
            text_viewport,
            strings,
            scale,
            app: RefCell::new(AppWeak::new()),
            zoom: RefCell::new(None),
            text: RefCell::new(None),
            jobs: RefCell::new(Jobs::default()),
            polling: Cell::new(false),
            editing_find: Cell::new(false),
            transferring_focus: Cell::new(false),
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
                strings.t("适合窗口或实际大小", "Fit to window or actual size"),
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
        ui.toolbar.replace(Some(panel.text_toolbar()));
        Some(panel)
    }

    fn text_toolbar(&self) -> Toolbar {
        let ui = self.ivars();
        let mtm = self.mtm();
        let strings = ui.strings;
        let room = ui.text_viewport;
        let header = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(
                NSPoint::new(room.origin.x, room.max().y + 2.0),
                NSSize::new(room.size.width, 34.0),
            ),
        );
        let footer = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(
                NSPoint::new(room.origin.x, 2.0),
                NSSize::new(room.size.width, 32.0),
            ),
        );
        let target: &AnyObject = self;
        let button_font = font::regular(NSFont::systemFontSize());
        let text_button = |view: &NSView, title: &str, action| {
            let button = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str(title),
                    Some(target),
                    Some(action),
                    mtm,
                )
            };
            button.setFont(Some(&button_font));
            view.addSubview(&button);
            button
        };
        let mode = text_button(
            &header,
            strings.t("显示表格", "Show Table"),
            sel!(togglePreviewTable:),
        );
        let copy = text_button(
            &footer,
            strings.t("复制选区", "Copy Selection"),
            sel!(copyPreviewSelection:),
        );
        let paste = text_button(
            &footer,
            strings.t("粘贴选区", "Paste Selection"),
            sel!(pastePreviewSelection:),
        );
        let transpose = text_button(
            &footer,
            strings.t("转置预览", "Transpose Preview"),
            sel!(transposePreviewSelection:),
        );
        let find_width = (room.size.width * 0.43).min(360.0);
        let find_frame = NSRect::new(
            NSPoint::new(room.size.width - find_width - 64.0, 5.0),
            NSSize::new(find_width, 24.0),
        );
        let dimensions = label(mtm, NSRect::ZERO);
        dimensions.setFont(Some(&button_font));
        dimensions.setAlignment(NSTextAlignment::Left);
        dimensions.setTextColor(Some(&NSColor::secondaryLabelColor()));
        header.addSubview(&dimensions);
        let this = ClipPreviewFind::alloc(mtm).set_ivars(());
        let find: Retained<ClipPreviewFind> =
            unsafe { msg_send![super(this), initWithFrame: find_frame] };
        find.setFont(Some(&button_font));
        find.setPlaceholderString(Some(&NSString::from_str(strings.t("查找 ⌘F", "Find ⌘F"))));
        find.setSendsWholeSearchString(true);
        unsafe {
            find.setTarget(Some(target));
            find.setAction(Some(sel!(findPreview:)));
        }
        header.addSubview(&find);
        let navigation = [
            (
                64.0,
                "chevron.up",
                strings.t("上一处 ⌘⇧G", "Previous match ⌘⇧G"),
                sel!(previousPreviewMatch:),
            ),
            (
                32.0,
                "chevron.down",
                strings.t("下一处 ⌘G", "Next match ⌘G"),
                sel!(nextPreviewMatch:),
            ),
        ]
        .map(|(offset, symbol, title, selector)| {
            self.button(
                &header,
                NSPoint::new(room.size.width - offset, 0.0),
                symbol,
                title,
                selector,
            )
        });
        let status = label(mtm, NSRect::ZERO);
        status.setAlignment(NSTextAlignment::Right);
        status.setTextColor(Some(&NSColor::secondaryLabelColor()));
        status.setFont(Some(&font::regular(NSFont::smallSystemFontSize())));
        footer.addSubview(&status);
        header.setHidden(true);
        footer.setHidden(true);
        ui.content.addSubview(&header);
        ui.content.addSubview(&footer);
        Toolbar {
            header,
            footer,
            find,
            navigation,
            mode,
            dimensions,
            copy,
            paste,
            transpose,
            status,
        }
    }

    fn button(
        &self,
        view: &NSView,
        origin: NSPoint,
        symbol: &str,
        name: &str,
        selector: Sel,
    ) -> Retained<NSButton> {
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
        button
    }

    pub(super) fn present(&self, parent: &NSWindow, row: &RowModel) {
        self.finish_find_editing();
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
                zoom.set_app(ui.app.borrow().clone());
                ui.content.addSubview(zoom.container());
                ui.controls.setHidden(false);
                ui.zoom.replace(Some(zoom));
            }
            Some(PreviewBody::Text(text)) if !text.is_empty() => {
                let raw =
                    ReadingView::new(self.mtm(), ui.text_viewport, text.clone(), table, ui.scale);
                ui.content.addSubview(&raw.view);
                let query = ui
                    .app
                    .borrow()
                    .upgrade()
                    .map_or_else(String::new, |app| app.preview_query());
                let toolbar = ui.toolbar.borrow();
                let toolbar = toolbar.as_ref().unwrap();
                toolbar.find.setStringValue(&NSString::from_str(&query));
                toolbar.header.setHidden(false);
                toolbar.footer.setHidden(false);
                ui.hints.setHidden(true);
                ui.text.replace(Some(TextPreview {
                    text,
                    raw,
                    parsed: None,
                    grid: None,
                    output: None,
                    query: String::new(),
                    found: None,
                }));
                self.update_toolbar();
                self.start_find(query, Direction::Next, false);
            }
            _ => {
                ui.message.setStringValue(&NSString::from_str(
                    ui.strings.t("暂无预览", "No preview available"),
                ));
                ui.message.setHidden(false);
            }
        }
    }

    fn clear(&self) {
        let ui = self.ivars();
        if let Some(view) = ui.zoom.take() {
            view.container().removeFromSuperview();
        }
        if let Some(text) = ui.text.take() {
            text.raw.view.removeFromSuperview();
            if let Some(grid) = text.grid {
                grid.view.removeFromSuperview();
            }
            if let Some((_, output)) = text.output {
                output.view.removeFromSuperview();
            }
        }
        ui.jobs.replace(Jobs::default());
        if let Some(toolbar) = ui.toolbar.borrow().as_ref() {
            toolbar.header.setHidden(true);
            toolbar.footer.setHidden(true);
        }
        ui.controls.setHidden(true);
        ui.hints.setHidden(false);
        ui.message.setHidden(false);
    }

    pub(super) fn dismiss(&self) {
        self.finish_find_editing();
        if let Some(parent) = self.parentWindow() {
            parent.removeChildWindow(self);
        }
        self.orderOut(None);
        self.clear();
    }

    pub(super) fn set_app(&self, app: AppWeak<App>) {
        self.ivars().app.replace(app);
    }

    pub(super) fn is_transferring_find_focus(&self) -> bool {
        self.ivars().transferring_focus.get()
    }

    pub(super) fn handle_key(&self, event: &NSEvent) -> bool {
        let ui = self.ivars();
        let flags = event.modifierFlags();
        let command = flags.contains(NSEventModifierFlags::Command);
        let shift = flags.contains(NSEventModifierFlags::Shift);
        if flags.intersects(NSEventModifierFlags::Option | NSEventModifierFlags::Control) {
            return false;
        }
        if ui.editing_find.get()
            && text_input::responder_has_marked_text(self.firstResponder().as_deref())
        {
            return false;
        }
        if !command && !shift && event.keyCode() == 53 {
            return !event.isARepeat() && self.cancel_selection();
        }
        if ((!command && !shift) || (command && shift))
            && matches!(event.keyCode(), 36 | 76)
            && !ui.editing_find.get()
            && ui
                .text
                .borrow()
                .as_ref()
                .is_some_and(|text| text.output.is_some())
        {
            if !event.isARepeat() {
                self.use_selection(false);
            }
            return true;
        }
        if !command {
            return false;
        }
        let Some(key) = event.charactersIgnoringModifiers() else {
            return false;
        };
        let key = key.to_string().to_ascii_lowercase();
        // Copy can synchronously dismiss the preview, so release the ivar borrow first.
        let zoom = ui.zoom.borrow().clone();
        if let Some(zoom) = zoom {
            match key.as_str() {
                "c" if !shift => {
                    if !event.isARepeat() {
                        zoom.copy_image();
                    }
                }
                "+" | "=" => zoom.zoom_in(),
                "-" if !shift => zoom.zoom_out(),
                "0" if !shift => zoom.reset_zoom(),
                _ => return false,
            }
            return true;
        }
        if ui.text.borrow().is_none() {
            return matches!(key.as_str(), "+" | "=" | "-" | "0");
        }
        match key.as_str() {
            "f" if !shift => self.begin_find_editing(),
            "g" => {
                if !event.isARepeat() {
                    let direction = if shift {
                        Direction::Previous
                    } else {
                        Direction::Next
                    };
                    self.find_from_field(direction, true);
                }
            }
            "c" if !shift && !ui.editing_find.get() => {
                if !event.isARepeat() {
                    self.use_selection(true);
                }
            }
            "a" if !shift && !ui.editing_find.get() => {
                if let Some(text) = ui.text.borrow().as_ref() {
                    if let Some((_, output)) = &text.output {
                        output.select_all();
                    } else if let Some(grid) = &text.grid {
                        grid.select_all();
                    } else {
                        text.raw.select_all();
                    }
                }
            }
            _ => return false,
        }
        true
    }

    fn begin_find_editing(&self) {
        let find = {
            let toolbar = self.ivars().toolbar.borrow();
            toolbar.as_ref().map(|toolbar| toolbar.find.clone())
        };
        let ui = self.ivars();
        let Some(find) = find.filter(|find| find.isEnabled()) else {
            return;
        };
        if ui.editing_find.replace(true) {
            unsafe { find.selectText(None) };
            return;
        }
        ui.transferring_focus.set(true);
        self.makeKeyWindow();
        ui.transferring_focus.set(false);
        if self.isKeyWindow() {
            unsafe { find.selectText(None) };
        } else {
            ui.editing_find.set(false);
        }
    }

    fn finish_find_editing(&self) {
        if self.ivars().editing_find.replace(false) && self.isKeyWindow() {
            self.makeFirstResponder(None);
            if let Some(parent) = self.parentWindow().filter(|window| window.isVisible()) {
                parent.makeKeyWindow();
            }
        }
    }

    fn find_from_field(&self, direction: Direction, advance: bool) {
        let ui = self.ivars();
        if text_input::responder_has_marked_text(self.firstResponder().as_deref()) {
            return;
        }
        let find = ui.toolbar.borrow().as_ref().unwrap().find.clone();
        let query = find
            .currentEditor()
            .map_or_else(|| find.stringValue(), |editor| editor.string())
            .to_string();
        self.finish_find_editing();
        find.setStringValue(&NSString::from_str(&query));
        self.start_find(query, direction, advance);
    }

    fn start_find(&self, query: String, direction: Direction, advance: bool) {
        let ui = self.ivars();
        let mut state = ui.text.borrow_mut();
        let Some(text) = state.as_mut().filter(|text| text.output.is_none()) else {
            return;
        };
        if text.query != query {
            text.query = query;
            text.found = None;
            if let Some(grid) = &text.grid {
                grid.show_match(None);
            } else {
                text.raw.show_match(None);
            }
        } else if !advance && text.found.is_some() {
            return;
        }
        if text.query.is_empty() {
            ui.jobs.borrow_mut().search.take();
            self.set_status(ui.strings.t("↩ 粘贴整条记录", "↩ Paste entire entry"));
            return;
        }
        let query = text.query.clone();
        let current = text.found.clone();
        let source = text.grid.as_ref().map(|_| Source {
            text: text.text.clone(),
            table: text.parsed.as_ref().unwrap().as_ref().unwrap().clone(),
        });
        let raw = text.text.clone();
        ui.jobs.borrow_mut().search = Some(Task::start(Lane::Search, move |cancelled| {
            let (location, total) = if let Some(source) = source {
                let ((row, col), total) = match &current {
                    Some(SearchHit {
                        location: Match::Cell(row, col),
                        total,
                        ..
                    }) => (
                        source.find_cell(&query, direction, Some((*row, *col)), cancelled)?,
                        *total,
                    ),
                    _ => source.first_match(&query, direction, cancelled)?,
                };
                (Match::Cell(row, col), total)
            } else {
                let previous = match &current {
                    Some(SearchHit {
                        location: Match::Text(range),
                        ..
                    }) => Some(range),
                    _ => None,
                };
                let pattern = Pattern::new(&query, direction);
                let range = pattern.find(&raw, previous, cancelled)?;
                let total = current.as_ref().map_or_else(
                    || {
                        if direction == Direction::Next {
                            pattern.count(&raw, cancelled)
                        } else {
                            Pattern::new(&query, Direction::Next).count(&raw, cancelled)
                        }
                    },
                    |hit| hit.total,
                );
                (Match::Text(range), total)
            };
            Some(SearchHit::new(location, direction, current.as_ref(), total))
        }));
        self.set_status(ui.strings.t("正在查找…", "Finding…"));
        self.poll_jobs();
    }

    fn toggle_table(&self) {
        let ui = self.ivars();
        self.finish_find_editing();
        let mut state = ui.text.borrow_mut();
        let Some(text) = state.as_mut() else { return };
        if let Some((_, output)) = text.output.take() {
            output.view.removeFromSuperview();
            ui.content.addSubview(&text.grid.as_ref().unwrap().view);
            drop(state);
            self.update_toolbar();
            return;
        }
        if let Some(grid) = text.grid.take() {
            grid.view.removeFromSuperview();
            ui.content.addSubview(&text.raw.view);
        } else {
            match &text.parsed {
                Some(Some(table)) => {
                    let source = Source {
                        text: text.text.clone(),
                        table: table.clone(),
                    };
                    let grid =
                        GridView::new(self.mtm(), ui.text_viewport, source, ui.scale, ui.strings);
                    text.raw.view.removeFromSuperview();
                    ui.content.addSubview(&grid.view);
                    text.grid = Some(grid);
                }
                Some(None) => {
                    self.set_status(
                        ui.strings
                            .t("未识别到表格，已显示原文", "No table found. Showing text"),
                    );
                    return;
                }
                None => {
                    let mut jobs = ui.jobs.borrow_mut();
                    if jobs.parse.is_none() {
                        let raw = text.text.clone();
                        jobs.parse = Some(Task::start(Lane::Parse, move |cancelled| {
                            Table::parse_cancellable(&raw, false, || {
                                cancelled.load(Ordering::Relaxed)
                            })
                        }));
                        self.set_status(ui.strings.t("正在读取表格…", "Reading table…"));
                        self.poll_jobs();
                    }
                    return;
                }
            }
        }
        text.found = None;
        text.raw.show_match(None);
        let query = text.query.clone();
        drop(state);
        ui.jobs.borrow_mut().export.take();
        self.update_toolbar();
        if !query.is_empty() {
            self.start_find(query, Direction::Next, false);
        }
    }

    fn export_selection(&self, transpose: bool) {
        self.finish_find_editing();
        let ui = self.ivars();
        let state = ui.text.borrow();
        let Some(text) = state.as_ref().filter(|text| text.output.is_none()) else {
            return;
        };
        let Some(grid) = &text.grid else { return };
        let Some(region) = grid.region() else {
            self.set_status(
                ui.strings
                    .t("请选择单元格或整列", "Select cells or a column"),
            );
            return;
        };
        let table = text.parsed.as_ref().unwrap().as_ref().unwrap().clone();
        let source = text.text.clone();
        let expected = region.clone();
        ui.jobs.borrow_mut().export = Some((
            expected,
            Task::start(Lane::Export, move |cancelled| {
                table.export_cancellable(&source, region.rows, region.cols, transpose, || {
                    cancelled.load(Ordering::Relaxed)
                })
            }),
        ));
        self.set_status(ui.strings.t("正在准备预览…", "Preparing preview…"));
        self.poll_jobs();
    }

    fn use_selection(&self, copy_only: bool) {
        let ui = self.ivars();
        self.finish_find_editing();
        let selected = {
            let state = ui.text.borrow();
            let Some(text) = state.as_ref() else { return };
            if let Some((output, reader)) = &text.output {
                Some(reader.selected_text().unwrap_or_else(|| (**output).clone()))
            } else if text.grid.is_some() {
                drop(state);
                self.export_selection(false);
                return;
            } else {
                text.raw.selected_text()
            }
        };
        if let Some(text) = selected {
            let app = ui.app.borrow().upgrade();
            if let Some(app) = app {
                app.use_preview_text(text, copy_only);
            }
        } else {
            self.set_status(ui.strings.t("请先选择文字", "Select text first"));
        }
    }

    fn cancel_selection(&self) -> bool {
        let ui = self.ivars();
        if ui.editing_find.get() {
            self.finish_find_editing();
            if let Some(text) = ui.text.borrow().as_ref() {
                let toolbar = ui.toolbar.borrow();
                toolbar
                    .as_ref()
                    .unwrap()
                    .find
                    .setStringValue(&NSString::from_str(&text.query));
            }
            return true;
        }
        let mut jobs = ui.jobs.borrow_mut();
        if jobs.export.take().is_some() || jobs.parse.take().is_some() {
            drop(jobs);
            self.update_toolbar();
            return true;
        }
        drop(jobs);
        if let Some(zoom) = ui.zoom.borrow().as_ref() {
            return zoom.cancel_selection();
        }
        let state = ui.text.borrow();
        let Some(text) = state.as_ref() else {
            return false;
        };
        if text.output.is_some() {
            drop(state);
            self.toggle_table();
            true
        } else if let Some(grid) = &text.grid {
            grid.cancel_selection()
        } else {
            text.raw.cancel_selection()
        }
    }

    fn update_toolbar(&self) {
        let ui = self.ivars();
        let state = ui.text.borrow();
        let Some(text) = state.as_ref() else { return };
        let toolbar = ui.toolbar.borrow();
        let toolbar = toolbar.as_ref().unwrap();
        let strings = ui.strings;
        let grid = text.grid.is_some();
        let output = text.output.is_some();
        toolbar.find.setEnabled(!output);
        for button in &toolbar.navigation {
            button.setEnabled(!output);
        }
        toolbar.transpose.setHidden(!grid || output);
        toolbar.paste.setHidden(grid && !output);
        toolbar.mode.setTitle(&NSString::from_str(if output {
            strings.t("返回表格", "Back to Table")
        } else if grid {
            strings.t("显示原文", "Show Text")
        } else {
            strings.t("显示表格", "Show Table")
        }));
        toolbar.copy.setTitle(&NSString::from_str(if output {
            strings.t("复制结果", "Copy Result")
        } else if grid {
            strings.t("预览选区", "Preview Selection")
        } else {
            strings.t("复制选区", "Copy Selection")
        }));
        toolbar.paste.setTitle(&NSString::from_str(if output {
            strings.t("粘贴结果", "Paste Result")
        } else {
            strings.t("粘贴选区", "Paste Selection")
        }));
        let place = |button: &NSButton, x: f64, minimum: f64| {
            button.sizeToFit();
            let width = button.frame().size.width.ceil().max(minimum);
            button.setFrame(NSRect::new(NSPoint::new(x, 3.0), NSSize::new(width, 27.0)));
            x + width + 6.0
        };
        let left = place(&toolbar.mode, 0.0, 118.0);
        toolbar.dimensions.setFrame(NSRect::new(
            NSPoint::new(left, 8.0),
            NSSize::new((toolbar.find.frame().origin.x - left - 6.0).max(0.0), 18.0),
        ));
        let mut left = 0.0;
        for button in [&toolbar.copy, &toolbar.paste, &toolbar.transpose] {
            if !button.isHidden() {
                left = place(button, left, 96.0);
            }
        }
        toolbar.status.setFrame(NSRect::new(
            NSPoint::new(left, 8.0),
            NSSize::new(
                (toolbar.footer.bounds().size.width - left - 4.0).max(0.0),
                18.0,
            ),
        ));
        toolbar.dimensions.setHidden(!grid || output);
        if grid && !output {
            let table = text.parsed.as_ref().unwrap().as_ref().unwrap();
            toolbar
                .dimensions
                .setStringValue(&NSString::from_str(&format!(
                    "{} × {}",
                    table.rows(),
                    table.cols(),
                )));
        }
        if output {
            self.set_status(strings.t("选区预览", "Selection preview"));
        } else if let Some(hit) = &text.found {
            self.set_status(&hit.status());
        } else if grid {
            self.set_status(strings.t("点按列标选择整列", "Click a header to select a column"));
        } else {
            self.set_status(strings.t("↩ 粘贴整条记录", "↩ Paste entire entry"));
        }
    }

    fn set_status(&self, status: &str) {
        if let Some(toolbar) = self.ivars().toolbar.borrow().as_ref() {
            toolbar.status.setStringValue(&NSString::from_str(status));
        }
    }

    fn poll_jobs(&self) {
        if self.ivars().polling.replace(true) {
            return;
        }
        let weak = Weak::new(self);
        let update = RcBlock::new(move |timer: NonNull<NSTimer>| {
            let timer = unsafe { timer.as_ref() };
            let Some(panel) = weak.load() else {
                timer.invalidate();
                return;
            };
            panel.apply_job_results();
            if !panel.ivars().jobs.borrow().pending() {
                panel.ivars().polling.set(false);
                timer.invalidate();
            }
        });
        unsafe {
            let timer = NSTimer::timerWithTimeInterval_repeats_block(1.0 / 30.0, true, &update);
            NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
        }
    }

    fn poll_result<T: Send + 'static>(&self, slot: &mut Option<Task<T>>) -> Option<T> {
        let result = slot.as_ref()?.poll()?;
        slot.take();
        match result {
            Ok(value) => Some(value),
            Err(_) => {
                self.set_status(
                    self.ivars()
                        .strings
                        .t("处理失败，请重试", "Processing failed. Try again"),
                );
                None
            }
        }
    }

    fn apply_job_results(&self) {
        let ui = self.ivars();
        let parsed = self.poll_result(&mut ui.jobs.borrow_mut().parse);
        if let Some(table) = parsed {
            if let Some(text) = ui.text.borrow_mut().as_mut() {
                text.parsed = Some(table.map(Arc::new));
            }
            self.toggle_table();
        }
        let found = self.poll_result(&mut ui.jobs.borrow_mut().search);
        if let Some(found) = found {
            if let Some(text) = ui.text.borrow_mut().as_mut() {
                let location = found.as_ref().map(|hit| &hit.location);
                if let Some(grid) = &text.grid {
                    grid.show_match(match location {
                        Some(Match::Cell(row, col)) => Some((*row, *col)),
                        _ => None,
                    });
                } else {
                    text.raw.show_match(match location {
                        Some(Match::Text(range)) => Some(range.clone()),
                        _ => None,
                    });
                }
                if let Some(hit) = &found {
                    self.set_status(&hit.status());
                } else {
                    self.set_status(ui.strings.no_search_matches());
                }
                text.found = found;
            }
        }
        let exported = {
            let mut jobs = ui.jobs.borrow_mut();
            let polled = jobs.export.as_ref().and_then(|(_, task)| task.poll());
            polled.map(|result| {
                let (region, _) = jobs.export.take().unwrap();
                (region, result)
            })
        };
        if let Some((expected, result)) = exported {
            match result {
                Ok(exported) => {
                    let current = ui
                        .text
                        .borrow()
                        .as_ref()
                        .and_then(|text| text.grid.as_ref())
                        .and_then(GridView::region);
                    if current.as_ref() == Some(&expected) {
                        self.show_output(exported);
                    } else if ui.jobs.borrow().export.is_none() {
                        self.update_toolbar();
                    }
                }
                Err(_) => self.set_status(
                    ui.strings
                        .t("处理失败，请重试", "Processing failed. Try again"),
                ),
            }
        }
    }

    fn show_output(&self, output: Option<String>) {
        let ui = self.ivars();
        let Some(output) = output else {
            self.set_status(
                ui.strings
                    .t("无法预览选区", "Couldn't preview the selection"),
            );
            return;
        };
        self.finish_find_editing();
        let mut state = ui.text.borrow_mut();
        let Some(text) = state.as_mut() else { return };
        let Some(grid) = &text.grid else { return };
        let output = Arc::new(output);
        let reader = ReadingView::new(self.mtm(), ui.text_viewport, output.clone(), true, ui.scale);
        grid.view.removeFromSuperview();
        ui.content.addSubview(&reader.view);
        text.output = Some((output, reader));
        ui.jobs.borrow_mut().search.take();
        drop(state);
        self.update_toolbar();
    }
}

pub(super) fn end_find_on_click(view: &NSView) {
    if let Some(panel) = view
        .window()
        .and_then(|window| window.downcast::<QuickPanel>().ok())
    {
        panel.finish_find_editing();
    }
}

fn label(mtm: MainThreadMarker, frame: NSRect) -> Retained<NSTextField> {
    let label = NSTextField::labelWithString(ns_string!(""), mtm);
    label.setAlignment(NSTextAlignment::Center);
    label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    label.setFrame(frame);
    label
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_status_wraps_in_both_directions() {
        let first = SearchHit::new(Match::Text(0..2), Direction::Next, None, 3);
        let last = SearchHit::new(Match::Text(4..6), Direction::Previous, Some(&first), 3);
        assert_eq!(last.status(), "3 / 3");
        let wrapped = SearchHit::new(Match::Text(0..2), Direction::Next, Some(&last), 3);
        assert_eq!(wrapped.status(), "1 / 3");
        assert_eq!(
            SearchHit::new(Match::Cell(2, 26), Direction::Previous, None, 5).status(),
            "5 / 5 · AA3"
        );
    }
}
