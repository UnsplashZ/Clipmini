//! The glass history panel and its reusable NSTableView rows.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use objc2::rc::{Retained, Weak as ObjcWeak};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSAutoresizingMaskOptions, NSBackingStoreType, NSBorderType, NSColor,
    NSControlTextEditingDelegate, NSEvent, NSFocusRingType, NSFont, NSGlassEffectView,
    NSGlassEffectViewStyle, NSImage, NSImageScaling, NSImageView, NSLineBreakMode, NSMenu,
    NSMenuItem, NSPanel, NSScrollView, NSSearchField, NSSearchFieldDelegate, NSTableColumn,
    NSTableView, NSTableViewColumnAutoresizingStyle, NSTableViewDataSource, NSTableViewDelegate,
    NSTableViewGridLineStyle, NSTableViewSelectionHighlightStyle, NSTableViewStyle,
    NSTextAlignment, NSTextField, NSTextFieldDelegate, NSTrackingArea, NSTrackingAreaOptions,
    NSView, NSViewBoundsDidChangeNotification, NSWindow, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSMouseInRect, NSNotification, NSNotificationCenter, NSObject,
    NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
};

use crate::app::App;
use crate::config::{
    RowModel, CONTENT_VERTICAL_PADDING, FOOTER_HEIGHT, PANEL_CORNER_RADIUS, PANEL_HORIZONTAL_INSET,
    ROW_HEIGHT, SEARCH_HEIGHT,
};
use crate::macos::glass;
use crate::ui::preview::HoverPreview;
use crate::ui::strings::Strings;

pub const PANEL_TABLE_TOP: f64 = CONTENT_VERTICAL_PADDING + FOOTER_HEIGHT + 8.0;

fn as_any<T: objc2::Message>(value: &T) -> &AnyObject {
    unsafe { &*(value as *const T as *const AnyObject) }
}

fn row_as_nsview(row: &ClipRowView) -> &NSView {
    unsafe { &*(row as *const ClipRowView as *const NSView) }
}

fn set_identifier(view: &NSView, value: &str) {
    let identifier = NSString::from_str(value);
    objc2_app_kit::NSUserInterfaceItemIdentification::setIdentifier(
        view,
        Some(identifier.as_ref()),
    );
}

struct RowIvars {
    icon: Retained<NSImageView>,
    summary: Retained<NSTextField>,
    meta: Retained<NSTextField>,
    digit: Retained<NSTextField>,
    controller: ObjcWeak<PanelDataSource>,
    entry_id: Cell<Option<i64>>,
}

define_class!(
    // SAFETY: NSView has no subclassing requirements for this plain row view.
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = RowIvars]
    struct ClipRowView;

    impl ClipRowView {
        #[unsafe(method(layout))]
        fn layout_row(&self) {
            self.arrange();
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, event: &NSEvent) {
            self.preview_at(event.locationInWindow());
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.preview_at(event.locationInWindow());
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.close_preview();
        }

        #[unsafe(method(viewWillMoveToWindow:))]
        fn will_move_to_window(&self, window: Option<&NSWindow>) {
            if window.is_none() {
                self.close_preview();
            }
            unsafe { msg_send![super(self), viewWillMoveToWindow: window] }
        }
    }
);

impl ClipRowView {
    fn new(mtm: MainThreadMarker, controller: &PanelDataSource) -> Retained<Self> {
        let icon = NSImageView::initWithFrame(
            NSImageView::alloc(mtm),
            NSRect::new(NSPoint::new(14.0, 17.0), NSSize::new(24.0, 24.0)),
        );
        icon.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        icon.setContentTintColor(Some(&NSColor::secondaryLabelColor()));

        let summary = NSTextField::labelWithString(ns_string!(""), mtm);
        summary.setFont(Some(&NSFont::systemFontOfSize(13.0)));
        summary.setTextColor(Some(&NSColor::labelColor()));
        summary.setMaximumNumberOfLines(2);
        summary.setUsesSingleLineMode(false);
        summary.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        if let Some(cell) = summary.cell() {
            cell.setWraps(true);
        }
        summary.setSelectable(false);

        let meta = NSTextField::labelWithString(ns_string!(""), mtm);
        meta.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        meta.setTextColor(Some(&NSColor::secondaryLabelColor()));
        meta.setMaximumNumberOfLines(1);
        meta.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        meta.setSelectable(false);

        let digit = NSTextField::labelWithString(ns_string!(""), mtm);
        digit.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        digit.setTextColor(Some(&NSColor::secondaryLabelColor()));
        digit.setAlignment(NSTextAlignment::Right);
        digit.setSelectable(false);

        let this = Self::alloc(mtm).set_ivars(RowIvars {
            icon,
            summary,
            meta,
            digit,
            controller: ObjcWeak::new(controller),
            entry_id: Cell::new(None),
        });
        let view: Retained<Self> = unsafe {
            msg_send![
                super(this),
                initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(440.0, ROW_HEIGHT))
            ]
        };
        set_identifier(&view, "ClipRow");
        let row = row_as_nsview(&view);
        row.addSubview(&view.ivars().icon);
        row.addSubview(&view.ivars().summary);
        row.addSubview(&view.ivars().meta);
        row.addSubview(&view.ivars().digit);
        // InVisibleRect makes AppKit keep the area in sync with clipping and scrolling.
        let tracking = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                NSRect::ZERO,
                NSTrackingAreaOptions::MouseEnteredAndExited
                    | NSTrackingAreaOptions::MouseMoved
                    | NSTrackingAreaOptions::ActiveInKeyWindow
                    | NSTrackingAreaOptions::InVisibleRect,
                Some(as_any(&*view)),
                None,
            )
        };
        row.addTrackingArea(&tracking);
        view.arrange();
        view
    }

    fn preview_at(&self, window_point: NSPoint) {
        let ivars = self.ivars();
        let (Some(id), Some(controller)) = (ivars.entry_id.get(), ivars.controller.load()) else {
            return;
        };
        let data = controller.ivars();
        if data.preview.shows(id) {
            return;
        }
        let visible = self.visibleRect();
        let point = self.convertPoint_fromView(window_point, None);
        if !NSMouseInRect(point, visible, self.isFlipped()) {
            return;
        }
        let Some(table) = data.table.load() else {
            return;
        };
        let view = row_as_nsview(self);
        let index = table.rowForView(view);
        let rows = data.rows.borrow();
        if let Some(model) = rows.get(index as usize).filter(|row| row.summary.id == id) {
            data.preview.show(model, view, visible);
        }
    }

    fn close_preview(&self) {
        let ivars = self.ivars();
        if let (Some(id), Some(controller)) = (ivars.entry_id.get(), ivars.controller.load()) {
            controller.ivars().preview.close_for(id);
        }
    }

    fn configure(&self, row: &RowModel, strings: &Strings, selected: bool) {
        let ivars = self.ivars();
        if ivars.entry_id.get() != Some(row.summary.id) {
            self.close_preview();
            ivars.entry_id.set(Some(row.summary.id));
        }
        let preview = if row.summary.summary.is_empty() {
            match row.summary.kind {
                clipmini::EntryKind::Image => strings.t("图片", "Image"),
                clipmini::EntryKind::RichText => strings.t("富文本", "Rich text"),
                clipmini::EntryKind::Text => strings.t("没有可显示的文本预览", "No text preview"),
            }
        } else {
            row.summary.summary.as_str()
        };
        ivars.summary.setStringValue(&NSString::from_str(preview));
        let meta = format!(
            "{} · {} · {}",
            row.source_name, row.time_label, row.mode_label
        );
        ivars.meta.setStringValue(&NSString::from_str(&meta));
        if let Some(digit) = row.digit {
            ivars
                .digit
                .setStringValue(&NSString::from_str(&format!("⌘{digit}")));
        } else {
            ivars.digit.setStringValue(ns_string!(""));
        }

        if let Some(thumbnail) = &row.thumbnail {
            ivars.icon.setImage(Some(thumbnail));
            ivars.icon.setHidden(false);
            ivars.icon.setContentTintColor(None);
        } else {
            let symbol = match (row.summary.kind, row.summary.mode) {
                (clipmini::EntryKind::Image, _) => "photo",
                (clipmini::EntryKind::RichText, _) => "doc.richtext",
                (_, clipmini::SaveMode::TableText) => "tablecells",
                _ => "text.alignleft",
            };
            let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str(symbol),
                Some(ns_string!("History item")),
            );
            ivars.icon.setImage(image.as_deref());
            ivars.icon.setHidden(image.is_none());
        }

        let primary;
        let secondary;
        if selected {
            primary = NSColor::alternateSelectedControlTextColor();
            secondary = primary.colorWithAlphaComponent(0.82);
        } else {
            primary = NSColor::labelColor();
            secondary = NSColor::secondaryLabelColor();
        }
        ivars.summary.setTextColor(Some(&primary));
        ivars.meta.setTextColor(Some(&secondary));
        ivars.digit.setTextColor(Some(&secondary));
        if row.thumbnail.is_none() {
            ivars.icon.setContentTintColor(Some(&secondary));
        }
        let label = match row.digit {
            Some(digit) => format!("{preview} · {meta} · ⌘{digit}"),
            None => format!("{preview} · {meta}"),
        };
        row_as_nsview(self).setAccessibilityLabel(Some(&NSString::from_str(&label)));
        self.arrange();
    }

    fn arrange(&self) {
        let bounds = self.bounds();
        let width = bounds.size.width.max(120.0);
        let height = bounds.size.height;
        let ivars = self.ivars();

        let icon_x = 14.0;
        let icon_size = 24.0;
        ivars.icon.setFrame(NSRect::new(
            NSPoint::new(icon_x, (height - icon_size) / 2.0),
            NSSize::new(icon_size, icon_size),
        ));

        let digit_width = 48.0;
        let digit_x = width - digit_width - 12.0;
        ivars.digit.setFrame(NSRect::new(
            NSPoint::new(digit_x, (height - 16.0) / 2.0),
            NSSize::new(digit_width, 16.0),
        ));

        let text_x = 50.0;
        let text_width = (digit_x - text_x - 8.0).max(80.0);
        ivars.meta.setFrame(NSRect::new(
            NSPoint::new(text_x, 7.0),
            NSSize::new(text_width, 14.0),
        ));
        ivars.summary.setFrame(NSRect::new(
            NSPoint::new(text_x, 21.0),
            NSSize::new(text_width, (height - 27.0).max(20.0)),
        ));
    }
}

pub struct PanelIvars {
    app: Weak<App>,
    rows: RefCell<Vec<RowModel>>,
    strings: Strings,
    table: ObjcWeak<NSTableView>,
    preview: Rc<HoverPreview>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = PanelIvars]
    struct PanelDataSource;

    unsafe impl NSObjectProtocol for PanelDataSource {}

    impl PanelDataSource {
        #[unsafe(method(clipBoundsChanged:))]
        fn clip_bounds_changed(&self, _notification: &NSNotification) {
            self.ivars().preview.close();
        }
    }

    // SAFETY: Optional protocol methods are implemented with correct selectors.
    unsafe impl NSTableViewDataSource for PanelDataSource {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn number_of_rows(&self, _table_view: &NSTableView) -> isize {
            self.ivars().rows.borrow().len() as isize
        }
    }

    unsafe impl NSControlTextEditingDelegate for PanelDataSource {
        #[unsafe(method(controlTextDidChange:))]
        fn control_text_changed(&self, _notification: &NSNotification) {
            self.ivars().preview.close();
            if let Some(app) = self.ivars().app.upgrade() {
                app.search_typed();
            }
        }
    }

    // SAFETY: Row views are reused from the table view's identifier queue.
    unsafe impl NSTableViewDelegate for PanelDataSource {
        #[unsafe(method_id(tableView:viewForTableColumn:row:))]
        fn view_for_row(
            &self,
            table_view: &NSTableView,
            _table_column: Option<&NSTableColumn>,
            row: isize,
        ) -> Option<Retained<NSView>> {
            (|| {
                if row < 0 {
                    return None;
                }
                let mtm = MainThreadMarker::new()?;
                let identifier = ns_string!("ClipRow");
                let reused = unsafe { table_view.makeViewWithIdentifier_owner(identifier, None) };
                let view = if let Some(view) = reused {
                    view.downcast::<ClipRowView>().ok()?
                } else {
                    ClipRowView::new(mtm, self)
                };
                if let Some(app) = self.ivars().app.upgrade() {
                    let mut rows = self.ivars().rows.borrow_mut();
                    app.prepare_row_thumbnail(rows.get_mut(row as usize)?);
                }
                let rows = self.ivars().rows.borrow();
                let model = rows.get(row as usize)?;
                let selected = table_view.selectedRow() == row;
                view.configure(model, &self.ivars().strings, selected);
                Some(view.into_super())
            })()
        }

        #[unsafe(method(tableViewSelectionDidChange:))]
        fn selection_changed(&self, notification: &NSNotification) {
            if let Some(table) = notification
                .object()
                .and_then(|object| object.downcast::<NSTableView>().ok())
            {
                self.refresh_selection(&table);
            }
            if let Some(app) = self.ivars().app.upgrade() {
                app.panel_selection_changed();
            }
        }
    }

    unsafe impl NSTextFieldDelegate for PanelDataSource {}

    unsafe impl NSSearchFieldDelegate for PanelDataSource {}
);

impl PanelDataSource {
    fn new(
        mtm: MainThreadMarker,
        app: Weak<App>,
        strings: Strings,
        table: &NSTableView,
        preview: Rc<HoverPreview>,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(PanelIvars {
            app,
            rows: RefCell::new(Vec::new()),
            strings,
            table: ObjcWeak::new(table),
            preview,
        });
        unsafe { msg_send![super(this), init] }
    }

    pub fn set_rows(&self, rows: Vec<crate::config::RowModel>) {
        *self.ivars().rows.borrow_mut() = rows;
    }

    pub fn len(&self) -> usize {
        self.ivars().rows.borrow().len()
    }

    pub fn row_at(&self, index: usize) -> Option<crate::config::RowModel> {
        self.ivars().rows.borrow().get(index).cloned()
    }

    pub fn rows(&self) -> Vec<crate::config::RowModel> {
        self.ivars().rows.borrow().clone()
    }

    /// Replaces one row's thumbnail without touching row order or metadata.
    fn set_thumbnail(
        &self,
        id: i64,
        thumbnail: Retained<NSImage>,
    ) -> Option<(usize, crate::config::RowModel)> {
        let mut rows = self.ivars().rows.borrow_mut();
        let index = rows.iter().position(|row| row.summary.id == id)?;
        rows[index].thumbnail = Some(thumbnail);
        Some((index, rows[index].clone()))
    }

    /// Drops one row's thumbnail while preserving its id, order and metadata.
    fn clear_thumbnail(&self, id: i64) -> Option<(usize, crate::config::RowModel)> {
        let mut rows = self.ivars().rows.borrow_mut();
        let index = rows.iter().position(|row| row.summary.id == id)?;
        rows[index].thumbnail.take()?;
        Some((index, rows[index].clone()))
    }

    /// Drops every row thumbnail and returns the affected row indices.
    fn clear_all_thumbnails(&self) -> Vec<usize> {
        let mut rows = self.ivars().rows.borrow_mut();
        let mut cleared = Vec::new();
        for (index, row) in rows.iter_mut().enumerate() {
            if row.thumbnail.take().is_some() {
                cleared.push(index);
            }
        }
        cleared
    }

    pub fn selected_row(&self, table: &NSTableView) -> Option<(usize, crate::config::RowModel)> {
        let selected = table.selectedRow();
        if selected < 0 {
            return None;
        }
        let rows = self.ivars().rows.borrow();
        rows.get(selected as usize)
            .cloned()
            .map(|row| (selected as usize, row))
    }

    pub fn selected_index(&self, table: &NSTableView) -> Option<usize> {
        let selected = table.selectedRow();
        (selected >= 0).then_some(selected as usize)
    }

    fn refresh_selection(&self, table: &NSTableView) {
        let selected = table.selectedRow();
        let rows = self.ivars().rows.borrow();
        for row in 0..table.numberOfRows() {
            let Some(view) = table.viewAtColumn_row_makeIfNecessary(0, row, false) else {
                continue;
            };
            let Ok(row_view) = view.downcast::<ClipRowView>() else {
                continue;
            };
            if let Some(model) = rows.get(row as usize) {
                row_view.configure(model, &self.ivars().strings, selected == row);
            }
        }
    }
}

pub struct Panel {
    pub window: Retained<ClipPanel>,
    pub content: Retained<NSView>,
    pub search: Retained<NSSearchField>,
    pub table: Retained<NSTableView>,
    pub scroll: Retained<NSScrollView>,
    pub empty_label: Retained<NSTextField>,
    pub status_label: Retained<NSTextField>,
    pub help_label: Retained<NSTextField>,
    controller: Retained<PanelDataSource>,
    pub context_menu: Retained<NSMenu>,
    ocr_item: Retained<NSMenuItem>,
}

pub struct ClipPanelIvars {
    preview: Rc<HoverPreview>,
}

define_class!(
    // SAFETY: NSPanel has no subclassing requirements for this panel.
    #[unsafe(super = NSPanel)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ClipPanelIvars]
    pub struct ClipPanel;

    impl ClipPanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key(&self) -> bool {
            true
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main(&self) -> bool {
            false
        }

        #[unsafe(method(orderOut:))]
        fn order_out(&self, sender: Option<&AnyObject>) {
            self.ivars().preview.close();
            unsafe { msg_send![super(self), orderOut: sender] }
        }

        #[unsafe(method(resignKeyWindow))]
        fn resign_key_window(&self) {
            unsafe { msg_send![super(self), resignKeyWindow] }
            self.ivars().preview.close();
        }
    }
);

impl ClipPanel {
    fn new(mtm: MainThreadMarker, preview: Rc<HoverPreview>) -> Retained<Self> {
        let rect = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(crate::config::PANEL_WIDTH, 400.0),
        );
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let this = Self::alloc(mtm).set_ivars(ClipPanelIvars { preview });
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
        window.setBecomesKeyOnlyIfNeeded(false);
        window.setMovableByWindowBackground(true);
        window.setHidesOnDeactivate(false);
        window.setAcceptsMouseMovedEvents(true);
        window
    }
}

impl Panel {
    pub fn new(
        mtm: MainThreadMarker,
        actions: &crate::ui::actions::Actions,
        app: Weak<App>,
        strings: Strings,
    ) -> Self {
        let preview = Rc::new(HoverPreview::new(mtm, strings));
        let window = ClipPanel::new(mtm, preview.clone());
        let content_rect = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(crate::config::PANEL_WIDTH, 400.0),
        );
        let glass = NSGlassEffectView::initWithFrame(NSGlassEffectView::alloc(mtm), content_rect);
        glass.setStyle(NSGlassEffectViewStyle::Regular);
        glass.setCornerRadius(PANEL_CORNER_RADIUS);
        glass::set_effect_interactive(&glass);
        glass.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );

        let content = NSView::initWithFrame(NSView::alloc(mtm), content_rect);
        content.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        glass.setContentView(Some(&content));
        window.setContentView(Some(&glass));

        let search = NSSearchField::initWithFrame(
            NSSearchField::alloc(mtm),
            NSRect::new(
                NSPoint::new(PANEL_HORIZONTAL_INSET, 280.0),
                NSSize::new(444.0, SEARCH_HEIGHT),
            ),
        );
        search.setPlaceholderString(Some(&NSString::from_str(strings.search_placeholder())));
        search.setFont(Some(&NSFont::systemFontOfSize(13.0)));
        search.setMaximumRecents(0);
        search.setAccessibilityLabel(Some(&NSString::from_str(strings.search_accessibility())));
        search.setAccessibilityHelp(Some(&NSString::from_str(strings.search_help())));

        let table = NSTableView::initWithFrame(
            NSTableView::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(444.0, 300.0)),
        );
        let column = NSTableColumn::initWithIdentifier(
            NSTableColumn::alloc(mtm),
            &NSString::from_str("entry"),
        );
        column.setWidth(444.0);
        table.addTableColumn(&column);
        table.setHeaderView(None);
        table.setBackgroundColor(&NSColor::clearColor());
        table.setUsesAlternatingRowBackgroundColors(false);
        table.setGridStyleMask(NSTableViewGridLineStyle::empty());
        table.setIntercellSpacing(NSSize::new(0.0, 0.0));
        table.setRowHeight(ROW_HEIGHT);
        table.setStyle(NSTableViewStyle::FullWidth);
        table.setSelectionHighlightStyle(NSTableViewSelectionHighlightStyle::Regular);
        table.setFocusRingType(NSFocusRingType::None);
        table.setAllowsMultipleSelection(false);
        table.setAllowsEmptySelection(false);
        table.setColumnAutoresizingStyle(
            NSTableViewColumnAutoresizingStyle::UniformColumnAutoresizingStyle,
        );
        table.setAccessibilityLabel(Some(&NSString::from_str(
            strings.history_list_accessibility(),
        )));

        let controller = PanelDataSource::new(mtm, app, strings, &table, preview);
        let data_source: &ProtocolObject<dyn NSTableViewDataSource> =
            ProtocolObject::from_ref(&*controller);
        let delegate: &ProtocolObject<dyn NSTableViewDelegate> =
            ProtocolObject::from_ref(&*controller);
        let search_delegate: &ProtocolObject<dyn NSSearchFieldDelegate> =
            ProtocolObject::from_ref(&*controller);
        unsafe {
            table.setDataSource(Some(data_source));
            table.setDelegate(Some(delegate));
            table.setTarget(Some(as_any(actions)));
            table.setDoubleAction(Some(sel!(pasteSelected:)));
            search.setDelegate(Some(search_delegate));
        }

        let scroll = NSScrollView::initWithFrame(
            NSScrollView::alloc(mtm),
            NSRect::new(NSPoint::new(10.0, 44.0), NSSize::new(460.0, 300.0)),
        );
        scroll.setBorderType(NSBorderType::NoBorder);
        scroll.setDrawsBackground(false);
        scroll.setHasVerticalScroller(true);
        scroll.setAutohidesScrollers(true);
        scroll.setDocumentView(Some(&table));
        let clip_view = scroll.contentView();
        clip_view.setPostsBoundsChangedNotifications(true);
        unsafe {
            NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
                as_any(&*controller),
                sel!(clipBoundsChanged:),
                Some(NSViewBoundsDidChangeNotification),
                Some(as_any(&*clip_view)),
            );
        }

        let empty_label = NSTextField::labelWithString(
            &NSString::from_str(strings.t("还没有复制记录", "No copies yet")),
            mtm,
        );
        empty_label.setFont(Some(&NSFont::systemFontOfSize(13.0)));
        empty_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        empty_label.setAlignment(NSTextAlignment::Center);

        let status_label = NSTextField::labelWithString(ns_string!(""), mtm);
        status_label.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        status_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        status_label.setMaximumNumberOfLines(1);
        status_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);

        let help_label = NSTextField::labelWithString(
            &NSString::from_str(strings.t(
                "↑↓ 选择   ↩ 粘贴   Esc 关闭",
                "↑↓ Select   ↩ Paste   Esc Close",
            )),
            mtm,
        );
        help_label.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        help_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        help_label.setAlignment(NSTextAlignment::Right);
        help_label.setMaximumNumberOfLines(1);

        content.addSubview(&search);
        content.addSubview(&scroll);
        content.addSubview(&empty_label);
        content.addSubview(&status_label);
        content.addSubview(&help_label);
        empty_label.setHidden(false);
        scroll.setHidden(true);

        let context_menu = NSMenu::new(mtm);
        context_menu.setAutoenablesItems(false);
        for (title, action) in [
            (strings.t("粘贴", "Paste"), sel!(pasteSelected:)),
            (
                strings.t("纯文本粘贴", "Paste as Plain Text"),
                sel!(textOnlySelected:),
            ),
            (strings.t("复制", "Copy"), sel!(copySelected:)),
        ] {
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(title),
                    Some(action),
                    ns_string!(""),
                )
            };
            unsafe {
                item.setTarget(Some(as_any(actions)));
            }
            context_menu.addItem(&item);
        }
        let ocr_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(strings.ocr_action()),
                Some(sel!(ocrSelected:)),
                ns_string!(""),
            )
        };
        unsafe {
            ocr_item.setTarget(Some(as_any(actions)));
        }
        ocr_item.setHidden(true);
        context_menu.addItem(&ocr_item);
        context_menu.addItem(&NSMenuItem::separatorItem(mtm));
        let delete_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(strings.t("删除", "Delete")),
                Some(sel!(deleteSelected:)),
                ns_string!(""),
            )
        };
        unsafe {
            delete_item.setTarget(Some(as_any(actions)));
        }
        context_menu.addItem(&delete_item);

        let panel = Self {
            window,
            content,
            search,
            table,
            scroll,
            empty_label,
            status_label,
            help_label,
            controller,
            context_menu,
            ocr_item,
        };
        panel.layout();
        panel
    }

    pub fn close_preview(&self) {
        self.controller.ivars().preview.close();
    }

    pub fn set_rows(&self, rows: Vec<crate::config::RowModel>) {
        self.close_preview();
        let is_empty = rows.is_empty();
        self.controller.set_rows(rows);
        self.table.reloadData();
        if is_empty {
            self.empty_label.setHidden(false);
            self.scroll.setHidden(true);
            unsafe { self.table.deselectAll(None) };
        } else {
            self.empty_label.setHidden(true);
            self.scroll.setHidden(false);
            self.table.selectRowIndexes_byExtendingSelection(
                &objc2_foundation::NSIndexSet::indexSetWithIndex(0),
                false,
            );
            self.table.scrollRowToVisible(0);
        }
        self.layout();
    }

    /// Updates one visible row in place. Row ids, order and digit labels stay
    /// untouched; rows outside the visible viewport update their stored model
    /// only and are configured on reuse.
    pub fn set_row_thumbnail(&self, id: i64, thumbnail: Retained<NSImage>) {
        let Some((index, model)) = self.controller.set_thumbnail(id, thumbnail) else {
            return;
        };
        self.configure_row(index, &model);
        self.controller.ivars().preview.update(&model);
    }

    /// Drops one evicted thumbnail from its row model and any existing cell.
    pub fn clear_row_thumbnail(&self, id: i64) {
        let Some((index, model)) = self.controller.clear_thumbnail(id) else {
            return;
        };
        self.configure_row(index, &model);
        self.controller.ivars().preview.update(&model);
    }

    /// Drops all row thumbnails without rebuilding rows or losing selection.
    pub fn clear_row_thumbnails(&self) {
        self.close_preview();
        for index in self.controller.clear_all_thumbnails() {
            let row = index as isize;
            let Some(view) = self.table.viewAtColumn_row_makeIfNecessary(0, row, false) else {
                continue;
            };
            let Some(model) = self.controller.row_at(index) else {
                continue;
            };
            self.configure_row_view(view, index, &model);
        }
    }

    fn configure_row(&self, index: usize, model: &crate::config::RowModel) {
        let row = index as isize;
        let Some(view) = self.table.viewAtColumn_row_makeIfNecessary(0, row, false) else {
            return;
        };
        self.configure_row_view(view, index, model);
    }

    fn configure_row_view(
        &self,
        view: Retained<NSView>,
        index: usize,
        model: &crate::config::RowModel,
    ) {
        let Ok(row_view) = view.downcast::<ClipRowView>() else {
            return;
        };
        row_view.configure(
            model,
            &self.controller.ivars().strings,
            self.table.selectedRow() == index as isize,
        );
    }

    pub fn reset_search(&self) {
        self.close_preview();
        self.search.setStringValue(ns_string!(""));
    }

    pub fn set_status(&self, text: Option<&str>) {
        match text {
            Some(text) if !text.is_empty() => {
                self.status_label.setStringValue(&NSString::from_str(text));
            }
            _ => self.status_label.setStringValue(ns_string!("")),
        }
    }

    pub fn set_help(&self, text: &str) {
        self.help_label.setStringValue(&NSString::from_str(text));
    }

    pub fn prepare_context_menu(&self, has_text: bool, is_image: bool) {
        self.close_preview();
        if let Some(item) = self.context_menu.itemAtIndex(1) {
            item.setEnabled(has_text);
        }
        self.ocr_item.setHidden(!is_image);
        self.ocr_item.setEnabled(is_image);
    }

    pub fn layout(&self) {
        let bounds = self.content.bounds();
        let width = bounds.size.width;
        let height = bounds.size.height;
        let horizontal = PANEL_HORIZONTAL_INSET;
        let search_y = height - CONTENT_VERTICAL_PADDING - SEARCH_HEIGHT;
        self.search.setFrame(NSRect::new(
            NSPoint::new(horizontal, search_y),
            NSSize::new((width - horizontal * 2.0).max(120.0), SEARCH_HEIGHT),
        ));
        self.status_label.setFrame(NSRect::new(
            NSPoint::new(horizontal, 16.0),
            NSSize::new((width - horizontal * 2.0 - 260.0).max(60.0), FOOTER_HEIGHT),
        ));
        self.help_label.setFrame(NSRect::new(
            NSPoint::new((width - horizontal - 250.0).max(0.0), 16.0),
            NSSize::new(250.0, FOOTER_HEIGHT),
        ));

        let table_top = search_y - 10.0;
        let table_bottom = PANEL_TABLE_TOP;
        let table_height = (table_top - table_bottom).max(20.0);
        let scroll_frame = NSRect::new(
            NSPoint::new(10.0, table_bottom),
            NSSize::new((width - 20.0).max(120.0), table_height),
        );
        self.scroll.setFrame(scroll_frame);
        self.empty_label.setFrame(NSRect::new(
            NSPoint::new(horizontal, table_bottom + table_height / 2.0 - 10.0),
            NSSize::new((width - horizontal * 2.0).max(120.0), 20.0),
        ));

        let row_count = self.controller.len();
        let content_height = (row_count as f64 * ROW_HEIGHT).max(table_height);
        self.table.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new((width - 20.0).max(120.0), content_height),
        ));
        if let Some(column) = self
            .table
            .tableColumnWithIdentifier(&NSString::from_str("entry"))
        {
            column.setWidth((width - 20.0).max(120.0));
        }
    }

    pub fn focus_search(&self) {
        let _ = self.window.makeFirstResponder(Some(&self.search));
    }

    pub fn select_relative(&self, delta: isize) {
        let count = self.controller.len();
        if count == 0 {
            return;
        }
        let current = self.table.selectedRow().max(0);
        let target = (current + delta).clamp(0, count as isize - 1);
        self.table.selectRowIndexes_byExtendingSelection(
            &objc2_foundation::NSIndexSet::indexSetWithIndex(target as usize),
            false,
        );
        self.table.scrollRowToVisible(target);
    }

    pub fn row_at(&self, index: usize) -> Option<crate::config::RowModel> {
        self.controller.row_at(index)
    }

    pub fn selected(&self) -> Option<crate::config::RowModel> {
        self.controller
            .selected_row(&self.table)
            .map(|(_, row)| row)
    }

    pub fn selected_index(&self) -> Option<usize> {
        self.controller.selected_index(&self.table)
    }

    pub fn select_index(&self, index: usize) {
        if index < self.controller.len() {
            self.table.selectRowIndexes_byExtendingSelection(
                &objc2_foundation::NSIndexSet::indexSetWithIndex(index),
                false,
            );
            self.table.scrollRowToVisible(index as isize);
        }
    }

    pub fn row_count(&self) -> usize {
        self.controller.len()
    }

    pub fn rows(&self) -> Vec<crate::config::RowModel> {
        self.controller.rows()
    }
}
