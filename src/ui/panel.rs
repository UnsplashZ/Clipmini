//! The glass history panel and its reusable NSTableView rows.

use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::rc::{Rc, Weak};

use block2::StackBlock;
use objc2::rc::{Retained, Weak as ObjcWeak};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSAutoresizingMaskOptions, NSBackingStoreType, NSBezierPath, NSBorderType,
    NSColor, NSControlTextEditingDelegate, NSEvent, NSFocusRingType, NSFont, NSGlassEffectView,
    NSGlassEffectViewStyle, NSImage, NSImageScaling, NSImageView, NSLineBreakMode, NSMenu,
    NSMenuItem, NSPanel, NSScrollView, NSSearchField, NSSearchFieldDelegate, NSTableColumn,
    NSTableRowView, NSTableView, NSTableViewColumnAutoresizingStyle, NSTableViewDataSource,
    NSTableViewDelegate, NSTableViewGridLineStyle, NSTableViewSelectionHighlightStyle,
    NSTableViewStyle, NSTextAlignment, NSTextField, NSTextFieldDelegate, NSTrackingArea,
    NSTrackingAreaOptions, NSView, NSViewBoundsDidChangeNotification, NSWindow,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSMouseInRect, NSNotification, NSNotificationCenter, NSObject,
    NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
};

use crate::app::App;
use crate::config::{
    PreviewBody, RowModel, CONTENT_VERTICAL_PADDING, EMPTY_LIST_HEIGHT, FOOTER_HEIGHT,
    PANEL_CORNER_RADIUS, PANEL_HORIZONTAL_INSET, PANEL_WIDTH, ROW_HEIGHT, SEARCH_HEIGHT,
};
use crate::macos::glass;
use crate::ui::preview::HoverPreview;
use crate::ui::strings::Strings;

#[derive(Clone, Copy)]
struct PanelLayout {
    scale: f64,
    row_height: f64,
    search_height: f64,
    horizontal: f64,
    vertical: f64,
    footer: f64,
    gap: f64,
}

impl PanelLayout {
    fn new(scale: f64, search_minimum: f64) -> Self {
        let scaled = |size: f64| (size * scale).round();
        Self {
            scale,
            row_height: scaled(ROW_HEIGHT),
            search_height: scaled(SEARCH_HEIGHT).max(search_minimum.ceil()),
            horizontal: scaled(PANEL_HORIZONTAL_INSET),
            vertical: scaled(CONTENT_VERTICAL_PADDING),
            footer: scaled(FOOTER_HEIGHT),
            gap: scaled(10.0),
        }
    }

    fn table_bottom(self) -> f64 {
        self.vertical + self.footer + (8.0 * self.scale).round()
    }

    fn table_top(self, height: f64) -> f64 {
        height - self.vertical - self.search_height - self.gap
    }

    fn preferred_size(self, rows: usize, limit: usize, available_height: f64) -> NSSize {
        let chrome = self.table_bottom() + self.gap + self.search_height + self.vertical;
        let table = if rows == 0 {
            (EMPTY_LIST_HEIGHT * self.scale).round()
        } else {
            let fitting = ((available_height - chrome) / self.row_height)
                .floor()
                .max(1.0);
            (rows.min(limit) as f64).min(fitting) * self.row_height
        };
        NSSize::new(
            (PANEL_WIDTH * self.scale).round(),
            (chrome + table).min(available_height),
        )
    }
}

#[cfg(test)]
#[test]
fn panel_height_fits_complete_rows_at_each_scale() {
    use crate::config::{SCALE_MAX, SCALE_MIN, SCALE_STEP, VISIBLE_ROWS};
    for percent in (SCALE_MIN..=SCALE_MAX).step_by(SCALE_STEP as usize) {
        let scale = percent as f64 / 100.0;
        let layout = PanelLayout::new(scale, SEARCH_HEIGHT);
        for limit in VISIBLE_ROWS {
            let viewport = |rows, height| {
                layout.table_top(layout.preferred_size(rows, limit, height).height)
                    - layout.table_bottom()
            };
            let row = (ROW_HEIGHT * scale).round();
            assert_eq!(viewport(0, 1400.0), (EMPTY_LIST_HEIGHT * scale).round());
            assert_eq!(viewport(1, 1400.0), row);
            assert_eq!(viewport(limit + 1, 1400.0), row * limit as f64);
            let short = layout.preferred_size(limit, limit, 1400.0).height - 1.0;
            assert_eq!(viewport(limit, short), row * (limit - 1) as f64);
        }
    }
}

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

struct PanelFonts {
    scale: f64,
    body: Retained<NSFont>,
    summary: Retained<NSFont>,
    secondary: Retained<NSFont>,
    summary_height: f64,
    secondary_height: f64,
}

impl PanelFonts {
    fn new(scale: f64) -> Self {
        let body = NSFont::systemFontOfSize(NSFont::systemFontSize() * scale);
        let summary = NSFont::systemFontOfSize((NSFont::systemFontSize() + 1.0) * scale);
        let secondary = NSFont::systemFontOfSize(NSFont::smallSystemFontSize() * scale);
        let line_height = |font: &NSFont| {
            font.ascender().ceil() - font.descender().floor() + font.leading().ceil()
        };
        let summary_height = 2.0 * line_height(&summary) + 2.0;
        let secondary_height = line_height(&secondary);
        Self {
            scale,
            body,
            summary,
            secondary,
            summary_height,
            secondary_height,
        }
    }
}

struct RowIvars {
    icon: Retained<NSImageView>,
    summary: Retained<NSTextField>,
    meta: Retained<NSTextField>,
    digit: Retained<NSTextField>,
    controller: ObjcWeak<PanelDataSource>,
    entry_id: Cell<Option<i64>>,
    selected: Cell<bool>,
    text_heights: Cell<(f64, f64)>,
}

define_class!(
    // SAFETY: NSView has no subclassing requirements for this plain row view.
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = RowIvars]
    struct ClipRowView;

    impl ClipRowView {
        #[unsafe(method(drawRect:))]
        fn draw_row(&self, _dirty: NSRect) {
            let size = self.bounds().size;
            let scale = size.height / ROW_HEIGHT;
            if self.ivars().selected.get() {
                let inset = (2.0 * scale).round();
                let rect = NSRect::new(NSPoint::new(0.0, inset), NSSize::new(size.width, size.height - 2.0 * inset));
                let radius = 10.0 * scale;
                NSColor::selectedContentBackgroundColor().colorWithAlphaComponent(0.18).setFill();
                NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, radius, radius).fill();
            } else {
                let start = self.ivars().summary.frame().origin.x;
                NSColor::separatorColor().colorWithAlphaComponent(0.14).setFill();
                NSBezierPath::fillRect(NSRect::new(NSPoint::new(start, 0.0), NSSize::new((size.width - start - 12.0 * scale).max(0.0), 0.5)));
            }
        }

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
            let ivars = self.ivars();
            if let (Some(id), Some(controller)) = (ivars.entry_id.get(), ivars.controller.load()) {
                controller.ivars().preview.leave_row(id);
            }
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
        let icon = NSImageView::initWithFrame(NSImageView::alloc(mtm), NSRect::ZERO);
        icon.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        icon.setContentTintColor(Some(&NSColor::secondaryLabelColor()));

        let summary = NSTextField::labelWithString(ns_string!(""), mtm);
        summary.setTextColor(Some(&NSColor::labelColor()));
        summary.setMaximumNumberOfLines(2);
        summary.setUsesSingleLineMode(false);
        summary.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        if let Some(cell) = summary.cell() {
            cell.setWraps(true);
        }
        summary.setSelectable(false);

        let meta = NSTextField::labelWithString(ns_string!(""), mtm);
        meta.setTextColor(Some(&NSColor::secondaryLabelColor()));
        meta.setMaximumNumberOfLines(1);
        meta.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        meta.setSelectable(false);

        let digit = NSTextField::labelWithString(ns_string!(""), mtm);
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
            selected: Cell::new(false),
            text_heights: Cell::new((0.0, 0.0)),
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
        view
    }

    fn preview_at(&self, window_point: NSPoint) {
        let ivars = self.ivars();
        let (Some(id), Some(controller)) = (ivars.entry_id.get(), ivars.controller.load()) else {
            return;
        };
        let data = controller.ivars();
        if data.preview.tracks(id) {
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
        let request = {
            let rows = data.rows.borrow();
            rows.get(index as usize)
                .filter(|row| row.summary.id == id)
                .and_then(|model| data.preview.show(model, view, visible))
        };
        if let (Some((request, kind)), Some(app)) = (request, data.app.upgrade()) {
            app.request_preview(id, request, kind);
        }
    }

    fn close_preview(&self) {
        let ivars = self.ivars();
        if let (Some(id), Some(controller)) = (ivars.entry_id.get(), ivars.controller.load()) {
            controller.ivars().preview.close_for(id);
        }
    }

    fn set_fonts(&self, fonts: &PanelFonts) {
        let ivars = self.ivars();
        ivars.summary.setFont(Some(&fonts.summary));
        ivars.meta.setFont(Some(&fonts.secondary));
        ivars.digit.setFont(Some(&fonts.secondary));
        ivars
            .text_heights
            .set((fonts.summary_height, fonts.secondary_height));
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
            ivars
                .icon
                .setContentTintColor(Some(&NSColor::secondaryLabelColor()));
        }

        self.set_selected(selected);
        let label = match row.digit {
            Some(digit) => format!("{preview} · {meta} · ⌘{digit}"),
            None => format!("{preview} · {meta}"),
        };
        row_as_nsview(self).setAccessibilityLabel(Some(&NSString::from_str(&label)));
        self.arrange();
    }

    fn set_selected(&self, selected: bool) {
        if self.ivars().selected.replace(selected) != selected {
            self.setNeedsDisplay(true);
        }
    }

    fn arrange(&self) {
        let bounds = self.bounds();
        let width = bounds.size.width.max(120.0);
        let height = bounds.size.height;
        let ivars = self.ivars();

        let scaled = |size: f64| (size * height / ROW_HEIGHT).round();
        let icon_x = scaled(14.0);
        let icon_size = scaled(30.0);
        ivars.icon.setFrame(NSRect::new(
            NSPoint::new(icon_x, (height - icon_size) / 2.0),
            NSSize::new(icon_size, icon_size),
        ));

        let (summary_height, secondary_height) = ivars.text_heights.get();
        let digit_width = scaled(48.0);
        let digit_x = width - digit_width - scaled(12.0);
        ivars.digit.setFrame(NSRect::new(
            NSPoint::new(digit_x, ((height - secondary_height) / 2.0).floor()),
            NSSize::new(digit_width, secondary_height),
        ));

        let text_x = scaled(56.0);
        let text_width = (digit_x - text_x - scaled(8.0)).max(80.0);
        let gap = scaled(3.0);
        let summary_height = summary_height.min((height - secondary_height - gap).max(0.0));
        let summary_height = ivars.summary.cell().map_or(summary_height, |cell| {
            let bounds = NSRect::new(NSPoint::ZERO, NSSize::new(text_width, summary_height));
            cell.cellSizeForBounds(bounds)
                .height
                .ceil()
                .min(summary_height)
        });
        let text_y = ((height - secondary_height - gap - summary_height) / 2.0).floor();
        ivars.meta.setFrame(NSRect::new(
            NSPoint::new(text_x, text_y),
            NSSize::new(text_width, secondary_height),
        ));
        ivars.summary.setFrame(NSRect::new(
            NSPoint::new(text_x, text_y + secondary_height + gap),
            NSSize::new(text_width, summary_height),
        ));
    }
}

pub struct PanelIvars {
    app: Weak<App>,
    rows: RefCell<Vec<RowModel>>,
    strings: Strings,
    table: ObjcWeak<NSTableView>,
    preview: Rc<HoverPreview>,
    fonts: RefCell<PanelFonts>,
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
            self.ivars().preview.close_hover();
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
                view.set_fonts(&self.ivars().fonts.borrow());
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
            fonts: RefCell::new(PanelFonts::new(1.0)),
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
        let update = StackBlock::new(|view: NonNull<NSTableRowView>, index: isize| {
            // AppKit retains each available row during enumeration.
            let row = unsafe { view.as_ref() };
            if let Some(cell) = row
                .viewAtColumn(0)
                .and_then(|v| v.downcast::<ClipRowView>().ok())
            {
                cell.set_selected(index == selected);
            }
        });
        table.enumerateAvailableRowViewsUsingBlock(&update);
    }
}

pub struct Panel {
    metrics: Cell<PanelLayout>,
    visible_rows: Cell<usize>,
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
        glass::set_rounded_window_content(mtm, &window, &glass);

        let search = NSSearchField::initWithFrame(
            NSSearchField::alloc(mtm),
            NSRect::new(
                NSPoint::new(PANEL_HORIZONTAL_INSET, 280.0),
                NSSize::new(444.0, SEARCH_HEIGHT),
            ),
        );
        search.setPlaceholderString(Some(&NSString::from_str(strings.search_placeholder())));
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
        table.setStyle(NSTableViewStyle::Plain);
        table.setSelectionHighlightStyle(NSTableViewSelectionHighlightStyle::None);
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
        empty_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        empty_label.setAlignment(NSTextAlignment::Center);

        let status_label = NSTextField::labelWithString(ns_string!(""), mtm);
        status_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        status_label.setMaximumNumberOfLines(1);
        status_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);

        let help_label =
            NSTextField::labelWithString(&NSString::from_str(strings.panel_help()), mtm);
        help_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        help_label.setAlignment(NSTextAlignment::Right);
        help_label.setMaximumNumberOfLines(1);
        help_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);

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
            metrics: Cell::new(PanelLayout::new(1.0, 0.0)),
            visible_rows: Cell::new(crate::macos::defaults::visible_rows()),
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
        panel.apply_fonts();
        panel.layout();
        panel
    }

    pub fn close_preview(&self) {
        self.controller.ivars().preview.close();
    }

    pub fn set_preview(&self, id: i64, request: u64, body: Option<PreviewBody>) {
        self.controller
            .ivars()
            .preview
            .set_preview(id, request, body);
    }

    pub fn expire_hover(&self) {
        self.controller.ivars().preview.expire_hover();
    }

    pub fn expanded(&self) -> bool {
        self.controller.ivars().preview.is_expanded()
    }

    pub fn toggle_preview(&self) {
        if self.expanded() {
            self.close_preview();
            return;
        }
        let data = self.controller.ivars();
        if let Some(id) = data.preview.hovered() {
            let index = data.rows.borrow().iter().position(|r| r.summary.id == id);
            if let Some(index) = index {
                self.select_index(index);
            }
        }
        self.preview_selection();
    }

    fn preview_selection(&self) {
        let data = self.controller.ivars();
        if let (Some(row), Some(app)) = (self.selected(), data.app.upgrade()) {
            if let Some((request, kind)) = data.preview.expand(&self.window, &row) {
                app.request_preview(row.summary.id, request, kind);
            }
        }
    }

    pub fn preferred_size(&self, available_height: f64) -> NSSize {
        self.metrics.get().preferred_size(
            self.row_count(),
            self.visible_rows.get(),
            available_height,
        )
    }

    pub fn set_visible_rows(&self, rows: usize) {
        self.visible_rows.set(rows);
    }

    pub fn set_scale(&self, percent: isize) -> bool {
        let scale = percent as f64 / 100.0;
        if self.metrics.get().scale == scale {
            return false;
        }
        self.close_preview();
        *self.controller.ivars().fonts.borrow_mut() = PanelFonts::new(scale);
        self.apply_fonts();
        true
    }

    fn apply_fonts(&self) {
        let data = self.controller.ivars();
        let fonts = data.fonts.borrow();
        self.search.setFont(Some(&fonts.body));
        if let Some(editor) = self.search.currentEditor() {
            editor.setFont(Some(&fonts.body));
        }
        self.empty_label.setFont(Some(&fonts.body));
        self.status_label.setFont(Some(&fonts.secondary));
        self.help_label.setFont(Some(&fonts.secondary));
        data.preview
            .set_fonts(&fonts.body, &fonts.secondary, fonts.scale);
        let metrics = PanelLayout::new(fonts.scale, self.search.intrinsicContentSize().height);
        self.metrics.set(metrics);
        self.table.setRowHeight(metrics.row_height);

        let update_row = StackBlock::new(|view: NonNull<NSTableRowView>, _index: isize| {
            // AppKit keeps the row view alive for the duration of the callback.
            let view = unsafe { view.as_ref() };
            if let Some(row) = view
                .viewAtColumn(0)
                .and_then(|view| view.downcast::<ClipRowView>().ok())
            {
                row.set_fonts(&fonts);
                row.arrange();
            }
        });
        self.table.enumerateAvailableRowViewsUsingBlock(&update_row);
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
    }

    /// Drops one evicted thumbnail from its row model and any existing cell.
    pub fn clear_row_thumbnail(&self, id: i64) {
        let Some((index, model)) = self.controller.clear_thumbnail(id) else {
            return;
        };
        self.configure_row(index, &model);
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
        self.status_label
            .setStringValue(&NSString::from_str(text.unwrap_or_default()));
        self.layout_footer();
    }

    fn layout_footer(&self) {
        let metrics = self.metrics.get();
        let available = self.content.bounds().size.width - 2.0 * metrics.horizontal;
        let status_width = self.status_label.fittingSize().width.ceil().min(available);
        let help_start = (status_width + metrics.gap).min(available);
        self.status_label.setFrame(NSRect::new(
            NSPoint::new(metrics.horizontal, metrics.vertical),
            NSSize::new(status_width, metrics.footer),
        ));
        self.help_label.setFrame(NSRect::new(
            NSPoint::new(metrics.horizontal + help_start, metrics.vertical),
            NSSize::new(available - help_start, metrics.footer),
        ));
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
        let metrics = self.metrics.get();
        let horizontal = metrics.horizontal;
        let content_width = (width - horizontal * 2.0).max(120.0);
        let search_height = metrics.search_height;
        let search_y = height - metrics.vertical - search_height;
        self.search.setFrame(NSRect::new(
            NSPoint::new(horizontal, search_y),
            NSSize::new(content_width, search_height),
        ));
        self.layout_footer();

        let table_bottom = metrics.table_bottom();
        let table_height = (metrics.table_top(height) - table_bottom).max(20.0);
        let table_width = (width - 2.0 * metrics.gap).max(120.0);
        let scroll_frame = NSRect::new(
            NSPoint::new(metrics.gap, table_bottom),
            NSSize::new(table_width, table_height),
        );
        self.scroll.setFrame(scroll_frame);
        let empty_height = self.empty_label.intrinsicContentSize().height.ceil();
        self.empty_label.setFrame(NSRect::new(
            NSPoint::new(
                horizontal,
                table_bottom + (table_height - empty_height) / 2.0,
            ),
            NSSize::new(content_width, empty_height),
        ));

        let row_count = self.controller.len();
        let table_width = self.scroll.contentSize().width;
        let content_height = (row_count as f64 * metrics.row_height).max(table_height);
        self.table.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(table_width, content_height),
        ));
        self.table.sizeLastColumnToFit();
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
        self.controller.ivars().preview.close_hover();
        self.select_index(target as usize);
        if current != target && self.expanded() {
            self.preview_selection();
        }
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
