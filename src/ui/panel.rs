//! The glass history panel and its reusable NSTableView rows.

use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::rc::{Rc, Weak};

use block2::{RcBlock, StackBlock};
use objc2::rc::{Retained, Weak as ObjcWeak};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSApplication, NSAutoresizingMaskOptions, NSBackingStoreType, NSBezierPath,
    NSBorderType, NSButton, NSColor, NSControlTextEditingDelegate, NSEvent, NSEventModifierFlags,
    NSEventType, NSFont, NSGlassEffectView, NSGlassEffectViewStyle, NSImage, NSImageScaling,
    NSImageView, NSLineBreakMode, NSMenu, NSMenuItem, NSPanel, NSResponder, NSScrollView,
    NSSearchField, NSSearchFieldDelegate, NSTableColumn, NSTableRowView, NSTableView,
    NSTableViewColumnAutoresizingStyle, NSTableViewDataSource, NSTableViewDelegate,
    NSTableViewGridLineStyle, NSTableViewSelectionHighlightStyle, NSTableViewStyle,
    NSTextAlignment, NSTextField, NSTextFieldDelegate, NSTrackingArea, NSTrackingAreaOptions,
    NSView, NSViewBoundsDidChangeNotification, NSWindow, NSWindowCollectionBehavior,
    NSWindowStyleMask, NSWorkspace, NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSMouseInRect, NSNotification, NSNotificationCenter, NSNumber,
    NSObject, NSObjectProtocol, NSPoint, NSRect, NSRunLoop, NSSize, NSString,
};

use crate::app::App;
use crate::config::{
    PreviewBody, RowModel, Thumbnail, EMPTY_LIST_HEIGHT, PANEL_CORNER_RADIUS, PANEL_WIDTH,
    ROW_HEIGHT,
};
use crate::macos::glass;
use crate::ui::font;
use crate::ui::preview::HoverPreview;
use crate::ui::strings::Strings;
use crate::ui::time::TimeFormatter;

mod chrome;
mod row_content;
mod style;

use chrome::{button, centered, filter_symbol, SearchCell, SearchColumns, SearchHeader};
use style::{Palette, PanelSurface};

const HEADER_HEIGHT: f64 = 52.0;
const FOOTER_HEIGHT: f64 = 42.0;
const SECTION_GAP: f64 = 6.0;
const HORIZONTAL_INSET: f64 = 10.0;
const ICON_LEADING: f64 = 14.0;
const ICON_SIZE: f64 = 30.0;
const SYMBOL_SIZE: f64 = 23.0;
const TEXT_LEADING: f64 = 56.0;
const TRAILING_BUTTON_WIDTH: f64 = 32.0;
const TRAILING_INSET: f64 = 6.0;

fn frame(x: f64, y: f64, width: f64, height: f64) -> NSRect {
    NSRect::new(
        NSPoint::new(x, y),
        NSSize::new(width.max(0.0), height.max(0.0)),
    )
}

#[derive(Clone, Copy)]
struct PanelLayout {
    scale: f64,
    row_height: f64,
    header: f64,
    footer: f64,
}

impl PanelLayout {
    fn new(scale: f64, search_minimum: f64, button_minimum: f64) -> Self {
        Self {
            scale,
            row_height: (ROW_HEIGHT * scale).round(),
            header: (HEADER_HEIGHT * scale)
                .round()
                .max(search_minimum.ceil() + 10.0),
            footer: (FOOTER_HEIGHT * scale)
                .round()
                .max(button_minimum.ceil() + 8.0),
        }
    }

    fn scaled(self, size: f64) -> f64 {
        (size * self.scale).round()
    }

    fn table_top(self, height: f64) -> f64 {
        height - self.header - self.scaled(SECTION_GAP)
    }

    fn text_origin(self, label: &NSTextField) -> f64 {
        self.scaled(TEXT_LEADING) - label.alignmentRectInsets().left
    }

    fn control_right(self, list_width: f64) -> f64 {
        (list_width - self.scaled(TRAILING_INSET)).max(0.0)
    }

    fn text_width(self, list_width: f64) -> f64 {
        (self.control_right(list_width)
            - self.scaled(TRAILING_BUTTON_WIDTH)
            - self.scaled(TEXT_LEADING)
            - self.scaled(TRAILING_INSET))
        .max(0.0)
    }

    fn preferred_size(self, rows: usize, limit: usize, available_height: f64) -> NSSize {
        let chrome = self.footer + self.header + self.scaled(SECTION_GAP);
        let table = if rows == 0 {
            self.scaled(EMPTY_LIST_HEIGHT)
        } else {
            let fitting = ((available_height - chrome) / self.row_height)
                .floor()
                .max(0.0);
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
        let layout = PanelLayout::new(scale, 20.0, 24.0);
        for limit in VISIBLE_ROWS {
            let viewport = |rows, height| {
                layout.table_top(layout.preferred_size(rows, limit, height).height) - layout.footer
            };
            let row = (ROW_HEIGHT * scale).round();
            assert_eq!(viewport(0, 1400.0), (EMPTY_LIST_HEIGHT * scale).round());
            assert_eq!(viewport(1, 1400.0), row);
            assert_eq!(viewport(limit + 1, 1400.0), row * limit as f64);
            let short = layout.preferred_size(limit, limit, 1400.0).height - 1.0;
            assert_eq!(viewport(limit, short), row * (limit - 1) as f64);
            let too_short = layout.preferred_size(1, 1, 1400.0).height - 1.0;
            assert_eq!(viewport(1, too_short), 0.0);
        }
    }
}

fn as_any<T: objc2::Message>(value: &T) -> &AnyObject {
    unsafe { &*(value as *const T as *const AnyObject) }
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
    secondary: Retained<NSFont>,
    shortcut: Retained<NSFont>,
    summary_height: f64,
    secondary_height: f64,
}

fn line_height(font: &NSFont) -> f64 {
    font.ascender().ceil() - font.descender().floor() + font.leading().ceil()
}

impl PanelFonts {
    fn new(scale: f64) -> Self {
        let body = font::regular((NSFont::systemFontSize() + 1.0) * scale);
        let secondary = font::regular((NSFont::smallSystemFontSize() + 0.5) * scale);
        let shortcut = font::monospaced_digit((NSFont::systemFontSize() - 1.0) * scale);
        let summary_height = line_height(&body);
        let secondary_height = line_height(&secondary);
        Self {
            scale,
            body,
            secondary,
            shortcut,
            summary_height,
            secondary_height,
        }
    }
}

struct RowIvars {
    colors: Rc<Palette>,
    icon: Retained<NSImageView>,
    summary: Retained<NSTextField>,
    source: Retained<NSTextField>,
    meta: Retained<NSTextField>,
    digit: Retained<NSTextField>,
    check: Retained<NSButton>,
    controller: ObjcWeak<PanelDataSource>,
    entry_id: Cell<Option<i64>>,
    selected: Cell<bool>,
    divider: Cell<bool>,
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
            let Some(controller) = self.ivars().controller.load() else {
                return;
            };
            let metrics = controller.ivars().metrics.get();
            let width = controller.ivars().list_width.get().min(size.width);
            if self.ivars().selected.get() {
                let inset = metrics.scaled(2.0);
                let rect = frame(0.0, inset, width, size.height - 2.0 * inset);
                let radius = 10.0 * metrics.scale;
                let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, radius, radius);
                self.ivars().colors.selection.setFill();
                path.fill();
                if NSWorkspace::sharedWorkspace().accessibilityDisplayShouldIncreaseContrast() {
                    NSColor::labelColor().setStroke();
                    path.setLineWidth(1.5);
                    path.stroke();
                }
            } else if self.ivars().divider.get() {
                let start = metrics.scaled(TEXT_LEADING);
                let right = width - metrics.scaled(12.0);
                self.ivars().colors.rule.setFill();
                NSBezierPath::fillRect(frame(start, 0.0, right - start, 1.0));
            }
        }

        #[unsafe(method(layout))]
        fn layout_row(&self) {
            unsafe { let _: () = msg_send![super(self), layout]; }
            self.arrange();
        }

        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            unsafe { let _: () = msg_send![super(self), setFrameSize: size]; }
            self.setNeedsLayout(true);
        }

        #[unsafe(method(toggleRowCheck:))]
        fn toggle_row_check(&self, _sender: &NSButton) {
            let extend = NSApplication::sharedApplication(self.mtm())
                .currentEvent()
                .is_some_and(|event| event.modifierFlags().contains(NSEventModifierFlags::Shift));
            if let Some(controller) = self.ivars().controller.load() {
                if let Some(table) = controller.ivars().table.load() {
                    let row = table.rowForView(self);
                    controller.toggle_row(row, extend);
                }
            }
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
        let colors = controller.ivars().colors.clone();
        let icon = NSImageView::initWithFrame(NSImageView::alloc(mtm), NSRect::ZERO);
        icon.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        icon.setWantsLayer(true);
        icon.setAccessibilityElement(false);

        let single_line = || {
            let label = NSTextField::labelWithString(ns_string!(""), mtm);
            label.setTextColor(Some(&colors.text));
            label.setMaximumNumberOfLines(1);
            label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
            label
        };
        let summary = single_line();
        summary.setUsesSingleLineMode(true);
        summary.setSelectable(false);
        let source = single_line();
        let meta = single_line();

        let digit = single_line();
        digit.setAlignment(NSTextAlignment::Center);
        digit.setAccessibilityElement(false);

        let check = row_content::checkbox(mtm);

        let this = Self::alloc(mtm).set_ivars(RowIvars {
            colors,
            icon,
            summary,
            source,
            meta,
            digit,
            check,
            controller: ObjcWeak::new(controller),
            entry_id: Cell::new(None),
            selected: Cell::new(false),
            divider: Cell::new(false),
            text_heights: Cell::new((0.0, 0.0)),
        });
        let view: Retained<Self> = unsafe {
            msg_send![
                super(this),
                initWithFrame: NSRect::ZERO
            ]
        };
        set_identifier(&view, "ClipRow");
        let row: &NSView = &view;
        row.addSubview(&view.ivars().icon);
        row.addSubview(&view.ivars().summary);
        row.addSubview(&view.ivars().source);
        row.addSubview(&view.ivars().meta);
        row.addSubview(&view.ivars().digit);
        row.addSubview(&view.ivars().check);
        unsafe {
            view.ivars().check.setTarget(Some(as_any(&*view)));
            view.ivars().check.setAction(Some(sel!(toggleRowCheck:)));
        }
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
        if data.app.upgrade().is_none_or(|app| app.previews_hidden()) || data.preview.tracks(id) {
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
        let view: &NSView = self;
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
        ivars.summary.setFont(Some(&fonts.body));
        ivars.source.setFont(Some(&fonts.secondary));
        ivars.meta.setFont(Some(&fonts.secondary));
        ivars.digit.setFont(Some(&fonts.shortcut));
        ivars
            .text_heights
            .set((fonts.summary_height, fonts.secondary_height));
    }

    fn configure(&self, row: &RowModel, table_dim: Option<&str>, data: &PanelIvars, selected: bool) {
        let ivars = self.ivars();
        let strings = &data.strings;
        if ivars.entry_id.get() != Some(row.summary.id) {
            self.close_preview();
            ivars.entry_id.set(Some(row.summary.id));
        }
        let original = if row.summary.summary.trim().is_empty() {
            match row.summary.kind {
                clipmini::EntryKind::Image => strings.t("图片", "Image"),
                clipmini::EntryKind::RichText => strings.t("富文本", "Rich text"),
                clipmini::EntryKind::Text => strings.t("暂无文本预览", "No text preview"),
            }
        } else {
            row.summary.summary.as_str()
        };
        let body_hit = row.hit.as_ref().filter(|hit| !hit.source);
        let (preview, highlight) = row_content::title(original, body_hit);
        let width = data.metrics.get().text_width(data.list_width.get());
        row_content::set_label(&ivars.summary, &preview, highlight, width, &data.colors);
        let source_hit = row.hit.as_ref().is_some_and(|hit| hit.source);
        row_content::set_label(
            &ivars.source,
            &row.source_name,
            source_hit.then_some(0..row.source_name.len()),
            width,
            &data.colors,
        );
        let meta = row_content::metadata(row, table_dim, original);
        ivars.meta.setStringValue(&NSString::from_str(&meta));
        ivars.digit.setHidden(row.checked.is_some());
        ivars.check.setHidden(row.checked.is_none());
        if let Some(checked) = row.checked {
            let state = if checked {
                objc2_app_kit::NSControlStateValueOn
            } else {
                objc2_app_kit::NSControlStateValueOff
            };
            ivars.check.setState(state);
            unsafe {
                ivars
                    .check
                    .setAccessibilityValue(Some(as_any(&*NSNumber::numberWithBool(checked))))
            };
            let check_label = format!("{} · {preview}", strings.t("选择", "Select"));
            ivars
                .check
                .setAccessibilityLabel(Some(&NSString::from_str(&check_label)));
        }
        if let Some(digit) = row.digit.filter(|_| row.checked.is_none()) {
            ivars
                .digit
                .setStringValue(&NSString::from_str(&format!("⌘{digit}")));
        } else {
            ivars.digit.setStringValue(ns_string!(""));
        }

        if let Some(thumbnail) = &row.thumbnail {
            ivars.icon.setImage(Some(&thumbnail.image));
            ivars.icon.setHidden(false);
            ivars.icon.setContentTintColor(None);
        } else {
            let image = match (row.summary.kind, row.summary.mode) {
                (clipmini::EntryKind::Image, _) => &data.photo,
                (clipmini::EntryKind::RichText, _) => &data.rich_text,
                (_, clipmini::SaveMode::TableText) => &data.table_cells,
                _ => &data.plain_text,
            };
            ivars.icon.setImage(image.as_deref());
            ivars.icon.setHidden(image.is_none());
            ivars
                .icon
                .setContentTintColor(Some(&ivars.colors.secondary));
        }

        self.set_selected(selected);
        let label = match (row.checked, row.digit) {
            (Some(checked), _) => format!(
                "{preview} · {} {meta} · {}",
                row.source_name,
                if checked {
                    strings.t("已勾选", "Checked")
                } else {
                    strings.t("未勾选", "Unchecked")
                }
            ),
            (None, Some(digit)) => format!("{preview} · {} {meta} · ⌘{digit}", row.source_name),
            (None, None) => format!("{preview} · {} {meta}", row.source_name),
        };
        let view: &NSView = self;
        view.setAccessibilityLabel(Some(&NSString::from_str(&label)));
        self.setNeedsLayout(true);
    }

    fn set_selected(&self, selected: bool) {
        if self.ivars().selected.replace(selected) != selected {
            self.setNeedsDisplay(true);
        }
        let colors = &self.ivars().colors;
        let color = if selected {
            &colors.text
        } else {
            &colors.secondary
        };
        self.ivars().digit.setTextColor(Some(color));
    }

    fn arrange(&self) {
        let Some(controller) = self.ivars().controller.load() else {
            return;
        };
        let data = controller.ivars();
        let metrics = data.metrics.get();
        let bounds = self.bounds();
        let height = bounds.size.height;
        let ivars = self.ivars();

        let slot = metrics.scaled(ICON_SIZE);
        let (icon_size, radius) =
            if let Some(image) = ivars.icon.image().filter(|image| !image.isTemplate()) {
                let size = image.size();
                let scale = slot / size.width.max(size.height);
                (
                    NSSize::new(size.width * scale, size.height * scale),
                    metrics.scaled(3.0),
                )
            } else {
                let symbol = metrics.scaled(SYMBOL_SIZE);
                (NSSize::new(symbol, symbol), 0.0)
            };
        if let Some(layer) = ivars.icon.layer() {
            layer.setCornerRadius(radius);
            layer.setMasksToBounds(radius > 0.0);
        }
        ivars.icon.setFrame(centered(
            frame(metrics.scaled(ICON_LEADING), 0.0, slot, height),
            icon_size,
        ));

        let (summary_height, secondary_height) = ivars.text_heights.get();
        let trailing = metrics.scaled(TRAILING_BUTTON_WIDTH);
        let list_width = data.list_width.get().min(bounds.size.width);
        let right = metrics.control_right(list_width);
        let controls = frame(right - trailing, 0.0, trailing, height);
        ivars
            .digit
            .setFrame(centered(controls, NSSize::new(trailing, secondary_height)));
        ivars.check.setFrame(centered(
            controls,
            NSSize::new(trailing, metrics.scaled(row_content::CHECKBOX_HEIGHT)),
        ));

        let text_x = metrics.text_origin(&ivars.summary);
        let text_width = metrics.text_width(list_width);
        let gap = metrics.scaled(3.0);
        let text_y = ((height - secondary_height - gap - summary_height) / 2.0).floor();
        let meta_width = ivars
            .meta
            .intrinsicContentSize()
            .width
            .ceil()
            .min(text_width * 0.64);
        let source_width = ivars
            .source
            .cell()
            .map_or(0.0, |cell| cell.cellSize().width)
            .ceil()
            .min((text_width - meta_width).max(0.0));
        let meta_x = text_x + source_width;
        ivars
            .source
            .setFrame(frame(text_x, text_y, source_width, secondary_height));
        ivars.meta.setFrame(frame(
            meta_x,
            text_y,
            text_width - source_width,
            secondary_height,
        ));
        ivars.summary.setFrame(frame(
            text_x,
            text_y + secondary_height + gap,
            text_width,
            summary_height,
        ));
        self.setNeedsDisplay(true);
    }
}

pub struct PanelIvars {
    photo: Option<Retained<NSImage>>,
    rich_text: Option<Retained<NSImage>>,
    table_cells: Option<Retained<NSImage>>,
    plain_text: Option<Retained<NSImage>>,
    colors: Rc<Palette>,
    app: Weak<App>,
    rows: RefCell<Vec<RowModel>>,
    table_dims: RefCell<Vec<Option<Option<String>>>>,
    time: TimeFormatter,
    strings: Strings,
    table: ObjcWeak<NSTableView>,
    preview: Rc<HoverPreview>,
    fonts: RefCell<PanelFonts>,
    metrics: Cell<PanelLayout>,
    list_width: Cell<f64>,
    header: ObjcWeak<SearchHeader>,
}

define_class!(
    #[unsafe(super = NSTableView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = RefCell<ObjcWeak<PanelDataSource>>]
    struct ClipHistoryTable;

    impl ClipHistoryTable {
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let flags = event.modifierFlags();
            if !flags.contains(NSEventModifierFlags::Control) {
                if let Some(controller) = self.ivars().borrow().load() {
                    let point = self.convertPoint_fromView(event.locationInWindow(), None);
                    let index = self.rowAtPoint(point);
                    let toggle = controller.ivars().rows.borrow().get(index as usize)
                        .is_some_and(|row| row.checked.is_some() || flags.contains(NSEventModifierFlags::Command));
                    if toggle {
                        controller.toggle_row(index, flags.contains(NSEventModifierFlags::Shift));
                        return;
                    }
                }
            }
            unsafe { let _: () = msg_send![super(self), mouseDown: event]; }
        }
    }
);

impl ClipHistoryTable {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(RefCell::default());
        unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] }
    }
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

        #[unsafe(method(panelAccessibilityChanged:))]
        fn accessibility_changed(&self, _notification: &NSNotification) {
            if let Some(header) = self.ivars().header.load() {
                header.setNeedsDisplay(true);
                if let Some(surface) = unsafe { header.superview() } {
                    surface.setNeedsDisplay(true);
                }
            }
            if let Some(table) = self.ivars().table.load() {
                self.for_each_row(&table, |row, _| row.setNeedsDisplay(true));
            }
        }

        #[unsafe(method(panelShowFilters:))]
        fn show_filters(&self, sender: &NSButton) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.show_filters(sender);
            }
        }

        #[unsafe(method(panelClearFilters:))]
        fn clear_filters(&self, _sender: &NSButton) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.clear_filters();
            }
        }

        #[unsafe(method(panelShowActions:))]
        fn show_actions(&self, sender: &NSButton) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.show_actions(sender);
            }
        }

        #[unsafe(method(panelRowActions:))]
        fn show_row_actions(&self, _sender: &NSMenuItem) {
            let Some(table) = self.ivars().table.load() else { return };
            let Some((_, row)) = self.selected_row(&table) else { return };
            let id = row.summary.id;
            let app = self.ivars().app.clone();
            let show = RcBlock::new(move || {
                let Some(app) = app.upgrade() else { return };
                let Some(panel) = app.ui.panel.borrow().clone() else { return };
                if !panel.window.isVisible() || panel.selected().is_none_or(|row| row.summary.id != id) {
                    return;
                }
                let anchor = panel.table.viewAtColumn_row_makeIfNecessary(
                    0, panel.table.selectedRow(), false,
                );
                app.show_actions(anchor.as_deref().unwrap_or_else(|| panel.actions_anchor()));
            });
            unsafe { NSRunLoop::mainRunLoop().performBlock(&show) };
        }

        #[unsafe(method(panelPreview:))]
        fn show_preview(&self, _sender: &NSButton) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.panel().toggle_preview(false);
            }
        }

        #[unsafe(method(panelPaste:))]
        fn paste(&self, _sender: &NSButton) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.paste_selected(false);
            }
        }

        #[unsafe(method(panelMerge:))]
        fn merge(&self, _sender: &NSButton) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.merge_selected();
            }
        }

        #[unsafe(method(panelSequence:))]
        fn sequence(&self, _sender: &NSButton) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.start_sequence();
            }
        }

        #[unsafe(method(panelCancelMulti:))]
        fn cancel_multi(&self, _sender: &NSButton) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.cancel_multi();
            }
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

        #[unsafe(method(controlTextDidBeginEditing:))]
        fn editing_began(&self, _notification: &NSNotification) {
            if let Some(header) = self.ivars().header.load() {
                header.setNeedsDisplay(true);
            }
        }

        #[unsafe(method(controlTextDidEndEditing:))]
        fn editing_ended(&self, _notification: &NSNotification) {
            if let Some(header) = self.ivars().header.load() {
                header.setNeedsDisplay(true);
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
                let table_dim = self.ensure_row_labels(row as usize);
                let rows = self.ivars().rows.borrow();
                let model = rows.get(row as usize)?;
                let selected = table_view.selectedRow() == row;
                view.set_fonts(&self.ivars().fonts.borrow());
                view.configure(model, table_dim.as_deref(), self.ivars(), selected);
                Self::set_divider(&view, row, table_view.selectedRow(), rows.len());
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
            let pointer_selection = NSApplication::sharedApplication(self.mtm())
                .currentEvent()
                .is_some_and(|event| event.r#type() == NSEventType::LeftMouseDown);
            if pointer_selection {
                if let Some(app) = self.ivars().app.upgrade() {
                    app.panel_selection_changed();
                }
            }
        }
    }

    unsafe impl NSTextFieldDelegate for PanelDataSource {}

    unsafe impl NSSearchFieldDelegate for PanelDataSource {}
);

impl Drop for PanelDataSource {
    fn drop(&mut self) {
        // Both registrations use this instance as their selector receiver.
        unsafe {
            NSNotificationCenter::defaultCenter().removeObserver(self);
            NSWorkspace::sharedWorkspace()
                .notificationCenter()
                .removeObserver(self);
        }
    }
}

impl PanelDataSource {
    fn new(
        mtm: MainThreadMarker,
        app: Weak<App>,
        strings: Strings,
        table: &NSTableView,
        preview: Rc<HoverPreview>,
        header: &SearchHeader,
    ) -> Retained<Self> {
        let symbol = |name| NSImage::imageWithSystemSymbolName_accessibilityDescription(name, None);
        let this = Self::alloc(mtm).set_ivars(PanelIvars {
            photo: symbol(ns_string!("photo")),
            rich_text: symbol(ns_string!("doc.text")),
            table_cells: symbol(ns_string!("tablecells")),
            plain_text: symbol(ns_string!("text.alignleft")),
            colors: Palette::new(),
            app,
            rows: RefCell::new(Vec::new()),
            table_dims: RefCell::new(Vec::new()),
            time: TimeFormatter::new(),
            strings,
            table: ObjcWeak::new(table),
            preview,
            fonts: RefCell::new(PanelFonts::new(1.0)),
            metrics: Cell::new(PanelLayout::new(1.0, 0.0, 0.0)),
            list_width: Cell::new(0.0),
            header: ObjcWeak::new(header),
        });
        unsafe { msg_send![super(this), init] }
    }

    pub fn set_rows(&self, rows: Vec<crate::config::RowModel>) {
        let len = rows.len();
        *self.ivars().rows.borrow_mut() = rows;
        *self.ivars().table_dims.borrow_mut() = vec![None; len];
    }

    fn ensure_row_labels(&self, index: usize) -> Option<String> {
        let mut rows = self.ivars().rows.borrow_mut();
        let row = rows.get_mut(index)?;
        if row.time_label.is_empty() {
            row.time_label = self
                .ivars()
                .time
                .format(row.summary.created_at, &self.ivars().strings);
        }
        let mut dims = self.ivars().table_dims.borrow_mut();
        dims.get_mut(index).and_then(|slot| {
            slot.get_or_insert_with(|| {
                row_content::row_table_dimensions(row, &self.ivars().strings)
            })
            .clone()
        })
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

    pub fn with_rows<R>(&self, f: impl FnOnce(&[crate::config::RowModel]) -> R) -> R {
        let rows = self.ivars().rows.borrow();
        f(&rows)
    }

    /// Replaces one row's thumbnail without touching row order or metadata.
    fn set_thumbnail(&self, id: i64, thumbnail: Thumbnail) -> Option<usize> {
        let mut rows = self.ivars().rows.borrow_mut();
        let index = rows.iter().position(|row| row.summary.id == id)?;
        rows[index].thumbnail = Some(thumbnail);
        Some(index)
    }

    /// Drops one row's thumbnail while preserving its id, order and metadata.
    fn clear_thumbnail(&self, id: i64) -> Option<usize> {
        let mut rows = self.ivars().rows.borrow_mut();
        let index = rows.iter().position(|row| row.summary.id == id)?;
        rows[index].thumbnail.take()?;
        Some(index)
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
        let count = self.len();
        self.for_each_row(table, |row, index| {
            row.set_selected(index == selected);
            Self::set_divider(row, index, selected, count);
        });
    }

    fn set_divider(row: &ClipRowView, index: isize, selected: isize, count: usize) {
        let divider = index != selected && index + 1 != selected && (index + 1) < count as isize;
        if row.ivars().divider.replace(divider) != divider {
            row.setNeedsDisplay(true);
        }
    }

    fn for_each_row(&self, table: &NSTableView, visit: impl Fn(&ClipRowView, isize)) {
        let update = StackBlock::new(|view: NonNull<NSTableRowView>, index: isize| {
            // AppKit retains each available row during enumeration.
            let row = unsafe { view.as_ref() };
            if let Some(cell) = row
                .viewAtColumn(0)
                .and_then(|v| v.downcast::<ClipRowView>().ok())
            {
                visit(&cell, index);
            }
        });
        table.enumerateAvailableRowViewsUsingBlock(&update);
    }

    fn toggle_row(&self, index: isize, extend: bool) {
        let id = self
            .ivars()
            .rows
            .borrow()
            .get(index as usize)
            .map(|row| row.summary.id);
        if let (Some(id), Some(app)) = (id, self.ivars().app.upgrade()) {
            if let Some(table) = self.ivars().table.load() {
                table.selectRowIndexes_byExtendingSelection(
                    &objc2_foundation::NSIndexSet::indexSetWithIndex(index as usize),
                    false,
                );
            }
            app.toggle_multi(id, extend);
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct PanelMode {
    filter: bool,
    query: bool,
    multi: Option<(usize, usize)>,
}

pub struct Panel {
    visible_rows: Cell<usize>,
    mode: Cell<PanelMode>,
    status: RefCell<Option<String>>,
    pub window: Retained<ClipPanel>,
    content: Retained<PanelSurface>,
    pub search: Retained<NSSearchField>,
    pub table: Retained<NSTableView>,
    pub scroll: Retained<NSScrollView>,
    pub empty_label: Retained<NSTextField>,
    pub status_label: Retained<NSTextField>,
    search_cell: Retained<SearchCell>,
    header: Retained<SearchHeader>,
    filter: Retained<NSButton>,
    clear_filters: Retained<NSButton>,
    preview_button: Retained<NSButton>,
    paste_button: Retained<NSButton>,
    actions_button: Retained<NSButton>,
    undo_button: Retained<NSButton>,
    multi_label: Retained<NSTextField>,
    cancel_button: Retained<NSButton>,
    sequence_button: Retained<NSButton>,
    merge_button: Retained<NSButton>,
    controller: Retained<PanelDataSource>,
    pub context_menu: Retained<NSMenu>,
    context_paste: Retained<NSMenuItem>,
    context_plain_paste: Retained<NSMenuItem>,
    context_copy: Retained<NSMenuItem>,
    context_delete: Retained<NSMenuItem>,
    context_actions: Retained<NSMenuItem>,
    ocr_item: Retained<NSMenuItem>,
}

pub struct ClipPanelIvars {
    preview: Rc<HoverPreview>,
    header: ObjcWeak<SearchHeader>,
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

        #[unsafe(method(makeFirstResponder:))]
        fn make_first_responder(&self, responder: Option<&NSResponder>) -> bool {
            let accepted = unsafe { msg_send![super(self), makeFirstResponder: responder] };
            self.redraw_focus();
            accepted
        }

        #[unsafe(method(becomeKeyWindow))]
        fn become_key_window(&self) {
            unsafe { let _: () = msg_send![super(self), becomeKeyWindow]; }
            self.redraw_focus();
        }

        #[unsafe(method(resignKeyWindow))]
        fn resign_key_window(&self) {
            let preview = Rc::clone(&self.ivars().preview);
            let transferring = preview.is_transferring_find_focus();
            unsafe { let _: () = msg_send![super(self), resignKeyWindow]; }
            self.redraw_focus();
            if !transferring {
                preview.close();
            }
        }
    }
);

impl ClipPanel {
    fn new(
        mtm: MainThreadMarker,
        preview: Rc<HoverPreview>,
        header: &SearchHeader,
    ) -> Retained<Self> {
        let rect = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(crate::config::PANEL_WIDTH, 400.0),
        );
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let this = Self::alloc(mtm).set_ivars(ClipPanelIvars {
            preview,
            header: ObjcWeak::new(header),
        });
        let window: Retained<Self> = unsafe {
            msg_send![
                super(this),
                initWithContentRect: rect,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: true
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

    fn redraw_focus(&self) {
        if let Some(header) = self.ivars().header.load() {
            header.setNeedsDisplay(true);
        }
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
        preview.set_app(app.clone());
        let search = NSSearchField::initWithFrame(NSSearchField::alloc(mtm), NSRect::ZERO);
        let search_cell = SearchCell::new(mtm, &search);
        let header = SearchHeader::new(mtm, search.clone());
        let window = ClipPanel::new(mtm, preview.clone(), &header);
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

        search.setAccessibilityLabel(Some(&NSString::from_str(strings.search_accessibility())));
        search.setAccessibilityHelp(Some(&NSString::from_str(strings.search_help())));
        set_identifier(&search, "ClipSearch");

        let table = ClipHistoryTable::new(mtm);
        let column = NSTableColumn::initWithIdentifier(
            NSTableColumn::alloc(mtm),
            &NSString::from_str("entry"),
        );
        table.addTableColumn(&column);
        table.setHeaderView(None);
        table.setBackgroundColor(&NSColor::clearColor());
        table.setUsesAlternatingRowBackgroundColors(false);
        table.setGridStyleMask(NSTableViewGridLineStyle::empty());
        table.setIntercellSpacing(NSSize::new(0.0, 0.0));
        table.setRowHeight(ROW_HEIGHT);
        table.setStyle(NSTableViewStyle::Plain);
        table.setSelectionHighlightStyle(NSTableViewSelectionHighlightStyle::None);
        table.setAllowsMultipleSelection(false);
        table.setAllowsEmptySelection(false);
        table.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
        table.setColumnAutoresizingStyle(
            NSTableViewColumnAutoresizingStyle::UniformColumnAutoresizingStyle,
        );
        table.setAccessibilityLabel(Some(&NSString::from_str(
            strings.history_list_accessibility(),
        )));

        let controller = PanelDataSource::new(mtm, app, strings, &table, preview, &header);
        let colors = &controller.ivars().colors;
        let content = PanelSurface::new(mtm, content_rect, colors.clone());
        content.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        glass.setContentView(Some(&content));
        glass::set_rounded_window_content(mtm, &window, &glass);
        search.setTextColor(Some(&colors.text));
        *table.ivars().borrow_mut() = ObjcWeak::new(&controller);
        let table = table.into_super();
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

        let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), NSRect::ZERO);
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
            NSWorkspace::sharedWorkspace()
                .notificationCenter()
                .addObserver_selector_name_object(
                    as_any(&*controller),
                    sel!(panelAccessibilityChanged:),
                    Some(NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification),
                    None,
                );
        }

        let empty_label =
            NSTextField::labelWithString(&NSString::from_str(strings.empty_history()), mtm);
        empty_label.setTextColor(Some(&colors.secondary));
        empty_label.setMaximumNumberOfLines(2);
        empty_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);

        let status_label = NSTextField::labelWithString(ns_string!(""), mtm);
        status_label.setTextColor(Some(&colors.secondary));
        status_label.setMaximumNumberOfLines(1);
        status_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);

        let filter = button(mtm, &controller, "", sel!(panelShowFilters:));
        filter.setToolTip(Some(&NSString::from_str(
            strings.t("筛选历史", "Filter history"),
        )));
        filter.setAccessibilityLabel(filter.toolTip().as_deref());
        set_identifier(&filter, "ClipFilters");
        header.addSubview(&filter);
        let clear_filters = button(
            mtm,
            &controller,
            strings.t("清除筛选", "Clear Filters"),
            sel!(panelClearFilters:),
        );
        let preview_button = button(mtm, &controller, "", sel!(panelPreview:));
        let paste_button = button(
            mtm,
            &controller,
            strings.t("↩ 粘贴", "↩ Paste"),
            sel!(panelPaste:),
        );
        let actions_button = button(
            mtm,
            &controller,
            strings.t("⌘K 操作", "⌘K Actions"),
            sel!(panelShowActions:),
        );
        actions_button
            .setAccessibilityLabel(Some(&NSString::from_str(strings.t("操作", "Actions"))));
        actions_button.setAccessibilityHelp(Some(ns_string!("⌘K")));
        set_identifier(&actions_button, "ClipActions");
        let undo_button = button(
            mtm,
            &controller,
            strings.t("撤销删除", "Undo Delete"),
            sel!(undoDelete:),
        );
        unsafe { undo_button.setTarget(Some(actions)) };
        undo_button.setEnabled(false);
        undo_button.setHidden(true);
        set_identifier(&undo_button, "ClipUndoDelete");
        let cancel_button = button(mtm, &controller, strings.cancel(), sel!(panelCancelMulti:));
        let sequence_button = button(
            mtm,
            &controller,
            strings.t("逐项粘贴", "Sequential Paste"),
            sel!(panelSequence:),
        );
        let merge_button = button(
            mtm,
            &controller,
            strings.t("合并", "Merge"),
            sel!(panelMerge:),
        );
        let multi_label = NSTextField::labelWithString(ns_string!(""), mtm);
        multi_label.setMaximumNumberOfLines(1);
        multi_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        multi_label.setAllowsExpansionToolTips(true);

        content.addSubview(&header);
        content.addSubview(&scroll);
        content.addSubview(&empty_label);
        content.addSubview(&clear_filters);
        content.addSubview(&status_label);
        content.addSubview(&multi_label);
        for control in [
            &preview_button,
            &paste_button,
            &actions_button,
            &undo_button,
            &cancel_button,
            &sequence_button,
            &merge_button,
        ] {
            content.addSubview(control);
        }
        let key_views: [&NSView; 11] = [
            &search,
            &filter,
            &table,
            &clear_filters,
            &preview_button,
            &paste_button,
            &actions_button,
            &undo_button,
            &cancel_button,
            &sequence_button,
            &merge_button,
        ];
        for (view, next) in key_views.iter().zip(key_views.iter().cycle().skip(1)) {
            unsafe { view.setNextKeyView(Some(next)) };
        }
        window.setInitialFirstResponder(Some(&search));
        empty_label.setHidden(false);
        scroll.setHidden(true);

        let context_menu = NSMenu::new(mtm);
        context_menu.setAutoenablesItems(false);
        let context_item = |title, action, target| {
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(title),
                    Some(action),
                    ns_string!(""),
                )
            };
            unsafe {
                item.setTarget(Some(target));
            }
            context_menu.addItem(&item);
            item
        };
        let target = as_any(actions);
        let context_paste = context_item(strings.t("粘贴", "Paste"), sel!(pasteSelected:), target);
        let context_plain_paste = context_item(
            strings.t("纯文本粘贴", "Paste as Plain Text"),
            sel!(textOnlySelected:),
            target,
        );
        let context_copy = context_item(strings.t("复制", "Copy"), sel!(copySelected:), target);
        let ocr_item = context_item(strings.ocr_action(), sel!(ocrSelected:), target);
        ocr_item.setHidden(true);
        context_menu.addItem(&NSMenuItem::separatorItem(mtm));
        let context_delete =
            context_item(strings.t("删除", "Delete"), sel!(deleteSelected:), target);
        context_menu.addItem(&NSMenuItem::separatorItem(mtm));
        let context_actions = context_item(
            strings.t("操作…", "Actions…"),
            sel!(panelRowActions:),
            as_any(&*controller),
        );

        let panel = Self {
            visible_rows: Cell::new(crate::macos::defaults::visible_rows()),
            mode: Cell::new(PanelMode::default()),
            status: RefCell::new(None),
            window,
            content,
            search,
            table,
            scroll,
            empty_label,
            status_label,
            search_cell,
            header,
            filter,
            clear_filters,
            preview_button,
            paste_button,
            actions_button,
            undo_button,
            multi_label,
            cancel_button,
            sequence_button,
            merge_button,
            controller,
            context_menu,
            context_paste,
            context_plain_paste,
            context_copy,
            context_delete,
            context_actions,
            ocr_item,
        };
        panel.apply_fonts();
        panel.update_controls();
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

    pub fn expanded_id(&self) -> Option<i64> {
        self.controller.ivars().preview.expanded_id()
    }

    pub fn owns_window(&self, window: &NSWindow) -> bool {
        let panel_window: &NSWindow = &self.window;
        std::ptr::eq(window, panel_window)
            || self.controller.ivars().preview.owns_find_window(window)
    }

    pub fn preview_key(&self, event: &NSEvent) -> bool {
        self.controller.ivars().preview.handle_key(event)
    }

    pub fn toggle_preview(&self, prefer_hover: bool) {
        if self.expanded() {
            self.close_preview();
            return;
        }
        let data = self.controller.ivars();
        if prefer_hover {
            if let Some(id) = data.preview.hovered() {
                let index = data.rows.borrow().iter().position(|r| r.summary.id == id);
                if let Some(index) = index {
                    self.select_index(index);
                }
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
        self.metrics()
            .preferred_size(self.row_count(), self.visible_rows.get(), available_height)
    }

    pub fn set_visible_rows(&self, rows: usize) {
        self.visible_rows.set(rows);
    }

    pub fn set_scale(&self, percent: isize) -> bool {
        let scale = percent as f64 / 100.0;
        if self.metrics().scale == scale {
            return false;
        }
        self.replace_fonts(scale);
        true
    }

    /// Rebuilds the row and chrome fonts after the family preference changes.
    pub fn reload_fonts(&self) {
        self.replace_fonts(self.metrics().scale);
    }

    fn replace_fonts(&self, scale: f64) {
        self.close_preview();
        *self.controller.ivars().fonts.borrow_mut() = PanelFonts::new(scale);
        self.apply_fonts();
        // The next layout must remeasure highlights even on a width-constrained screen.
        self.controller.ivars().list_width.set(0.0);
    }

    fn metrics(&self) -> PanelLayout {
        self.controller.ivars().metrics.get()
    }

    fn apply_fonts(&self) {
        let data = self.controller.ivars();
        let fonts = data.fonts.borrow();
        self.search.setFont(Some(&fonts.body));
        self.search_cell.set_icon_scale(fonts.scale);
        self.search
            .setPlaceholderAttributedString(Some(&chrome::styled_text(
                &NSString::from_str(data.strings.search_placeholder()),
                &fonts.body,
                &data.colors.secondary,
            )));
        if let Some(editor) = self.search.currentEditor() {
            editor.setFont(Some(&fonts.body));
        }
        self.empty_label.setFont(Some(&fonts.body));
        self.status_label.setFont(Some(&fonts.secondary));
        self.multi_label.setFont(Some(&fonts.secondary));
        for button in self.panel_buttons() {
            button.setFont(Some(&fonts.secondary));
        }
        self.header.set_scale(fonts.scale);
        filter_symbol(
            &self.filter,
            fonts.scale,
            self.mode.get().filter,
            &data.colors,
        );
        data.preview.set_fonts(
            &font::regular(fonts.body.pointSize()),
            &font::regular(NSFont::smallSystemFontSize() * fonts.scale),
            fonts.scale,
        );
        let metrics = PanelLayout::new(
            fonts.scale,
            self.search.intrinsicContentSize().height,
            self.merge_button
                .fittingSize()
                .height
                .max(self.filter.fittingSize().height),
        );
        data.metrics.set(metrics);
        self.table.setRowHeight(metrics.row_height);
    }

    pub fn set_rows(&self, rows: Vec<RowModel>) {
        self.set_rows_selecting(rows, 0);
    }

    pub fn set_rows_selecting(&self, rows: Vec<RowModel>, index: usize) {
        self.close_preview();
        let is_empty = rows.is_empty();
        let had_selection = self.table.selectedRow() >= 0;
        self.controller.set_rows(rows);
        self.table.reloadData();
        if is_empty {
            self.empty_label.setHidden(false);
            self.scroll.setHidden(true);
            unsafe { self.table.deselectAll(None) };
            if !had_selection {
                self.controller.refresh_selection(&self.table);
            }
        } else {
            self.empty_label.setHidden(true);
            self.scroll.setHidden(false);
            let prev = self.table.selectedRow();
            self.select_index(index);
            if self.table.selectedRow() == prev {
                self.controller.refresh_selection(&self.table);
            }
        }
        self.update_controls();
    }

    pub fn update_rows(&self, rows: Vec<RowModel>) {
        let same_order = {
            let previous = self.controller.ivars().rows.borrow();
            previous.len() == rows.len()
                && previous
                    .iter()
                    .zip(&rows)
                    .all(|(old, new)| old.summary.id == new.summary.id)
        };
        if same_order {
            self.controller.set_rows(rows);
            self.refresh_rows();
        } else {
            self.set_rows(rows);
            self.layout();
        }
    }

    /// Updates multi-select checkbox and shortcut digit badges in place.
    pub fn update_checked_state(
        &self,
        selected: Option<&std::collections::HashMap<i64, clipmini::EntrySummary>>,
    ) {
        {
            let mut rows = self.controller.ivars().rows.borrow_mut();
            for (index, row) in rows.iter_mut().enumerate() {
                match selected {
                    Some(entries) => {
                        row.checked = Some(entries.contains_key(&row.summary.id));
                        row.digit = None;
                    }
                    None => {
                        row.checked = None;
                        row.digit = crate::app::PASTE_DIGITS.get(index).copied();
                    }
                }
            }
        }
        self.refresh_rows();
    }

    pub fn refresh_rows(&self) {
        let data = self.controller.ivars();
        let fonts = data.fonts.borrow();
        let selected = self.table.selectedRow();
        self.controller.for_each_row(&self.table, |view, index| {
            let table_dim = self.controller.ensure_row_labels(index as usize);
            let rows = data.rows.borrow();
            if let Some(row) = rows.get(index as usize) {
                view.set_fonts(&fonts);
                view.configure(row, table_dim.as_deref(), data, index == selected);
                PanelDataSource::set_divider(view, index, selected, rows.len());
            }
        });
    }

    /// Updates one visible row in place. Row ids, order and digit labels stay
    /// untouched; rows outside the visible viewport update their stored model
    /// only and are configured on reuse.
    pub fn set_row_thumbnail(&self, id: i64, thumbnail: Thumbnail) {
        let Some(index) = self.controller.set_thumbnail(id, thumbnail) else {
            return;
        };
        self.configure_row(index);
    }

    /// Drops one evicted thumbnail from its row model and any existing cell.
    pub fn clear_row_thumbnail(&self, id: i64) {
        let Some(index) = self.controller.clear_thumbnail(id) else {
            return;
        };
        self.configure_row(index);
    }

    /// Drops all row thumbnails without rebuilding rows or losing selection.
    pub fn clear_row_thumbnails(&self) {
        self.close_preview();
        for index in self.controller.clear_all_thumbnails() {
            let row = index as isize;
            let Some(view) = self.table.viewAtColumn_row_makeIfNecessary(0, row, false) else {
                continue;
            };
            self.configure_row_view(view, index);
        }
    }

    fn configure_row(&self, index: usize) {
        let row = index as isize;
        let Some(view) = self.table.viewAtColumn_row_makeIfNecessary(0, row, false) else {
            return;
        };
        self.configure_row_view(view, index);
    }

    fn configure_row_view(&self, view: Retained<NSView>, index: usize) {
        let Ok(row_view) = view.downcast::<ClipRowView>() else {
            return;
        };
        let table_dim = self.controller.ensure_row_labels(index);
        let rows = self.controller.ivars().rows.borrow();
        let Some(model) = rows.get(index) else {
            return;
        };
        row_view.configure(
            model,
            table_dim.as_deref(),
            self.controller.ivars(),
            self.table.selectedRow() == index as isize,
        );
    }

    pub fn reset_search(&self) {
        self.close_preview();
        self.search.setStringValue(ns_string!(""));
    }

    pub fn set_status(&self, text: Option<&str>) {
        *self.status.borrow_mut() = text.filter(|text| !text.is_empty()).map(str::to_owned);
        self.update_status();
        self.layout_footer();
    }

    pub fn set_mode(&self, filter: bool, query: bool, multi: Option<(usize, usize)>) {
        let mode = PanelMode {
            filter,
            query,
            multi,
        };
        let previous = self.mode.replace(mode);
        if previous == mode {
            return;
        }
        if filter != previous.filter {
            filter_symbol(
                &self.filter,
                self.metrics().scale,
                filter,
                &self.controller.ivars().colors,
            );
        }
        self.update_controls();
        self.layout_footer();
        self.layout_empty();
    }

    pub fn set_empty_message(&self, text: &str) {
        self.empty_label.setStringValue(&NSString::from_str(text));
        self.layout_empty();
    }

    pub fn filters_anchor(&self) -> &NSView {
        &self.filter
    }

    pub fn actions_anchor(&self) -> &NSView {
        if self.actions_button.isHidden() {
            &self.table
        } else {
            &self.actions_button
        }
    }

    pub fn search_has_focus(&self) -> bool {
        chrome::search_has_focus(&self.search)
    }

    pub fn button_has_focus(&self) -> bool {
        self.window
            .firstResponder()
            .and_then(|view| view.downcast::<NSButton>().ok())
            .is_some()
    }

    #[cfg(test)]
    pub fn click_undo(&self) {
        assert!(!self.undo_button.isHidden());
        assert!(self.undo_button.frame().size.width > 0.0);
        unsafe { self.undo_button.performClick(None) };
        assert!(self.undo_button.isHidden());
    }

    pub fn set_undo_available(&self, available: bool) {
        self.undo_button.setEnabled(available);
        self.layout_footer();
        self.ensure_control_focus();
    }

    fn panel_buttons(&self) -> [&NSButton; 9] {
        [
            &self.filter,
            &self.clear_filters,
            &self.preview_button,
            &self.paste_button,
            &self.actions_button,
            &self.undo_button,
            &self.cancel_button,
            &self.sequence_button,
            &self.merge_button,
        ]
    }

    fn update_status(&self) {
        let strings = &self.controller.ivars().strings;
        let default = if self.mode.get().filter {
            strings.t("已筛选", "Filtered")
        } else {
            ""
        };
        let status = self.status.borrow();
        let status = NSString::from_str(status.as_deref().unwrap_or(default));
        self.status_label.setStringValue(&status);
        self.status_label
            .setToolTip((status.length() != 0).then_some(&status));
    }

    fn update_controls(&self) {
        let mode = self.mode.get();
        let strings = &self.controller.ivars().strings;
        let filter_name = if mode.filter {
            strings.t("筛选已开启", "Filters active")
        } else {
            strings.t("筛选历史", "Filter history")
        };
        let filter_name = NSString::from_str(filter_name);
        self.filter.setAccessibilityLabel(Some(&filter_name));
        self.filter.setToolTip(Some(&filter_name));
        let preview_title = if mode.query {
            strings.t("⌘Y 预览", "⌘Y Preview")
        } else {
            strings.t("空格 预览", "Space Preview")
        };
        let help = if mode.query {
            "⌘Y"
        } else {
            strings.t("空格", "Space")
        };
        self.preview_button
            .setTitle(&NSString::from_str(preview_title));
        self.preview_button
            .setAccessibilityLabel(Some(&NSString::from_str(strings.t("预览", "Preview"))));
        self.preview_button
            .setAccessibilityHelp(Some(&NSString::from_str(help)));
        self.actions_button.setHidden(mode.multi.is_some());
        for button in [&self.preview_button, &self.paste_button] {
            button.setHidden(mode.multi.is_some());
            button.setEnabled(self.row_count() > 0);
        }
        for button in [
            &self.cancel_button,
            &self.sequence_button,
            &self.merge_button,
        ] {
            button.setHidden(mode.multi.is_none());
        }
        let enough = mode.multi.is_some_and(|(count, _)| count >= 2);
        self.merge_button.setEnabled(enough);
        self.sequence_button.setEnabled(enough);
        self.multi_label.setHidden(mode.multi.is_none());
        if mode.multi.is_some() {
            self.multi_label
                .setAccessibilityHelp(Some(&NSString::from_str(
                    strings.t("按选择顺序排列", "In selection order"),
                )));
        }
        self.update_status();
        self.ensure_control_focus();
    }

    fn ensure_control_focus(&self) {
        if let Some(button) = self
            .window
            .firstResponder()
            .and_then(|view| view.downcast::<NSButton>().ok())
        {
            if button.isHidden() || !button.isEnabled() {
                self.focus_search();
            }
        }
    }

    fn layout_footer(&self) {
        let label_width = |label: &NSTextField| {
            label
                .cell()
                .map_or(0.0, |cell| cell.cellSize().width.ceil() + 2.0)
        };
        let metrics = self.metrics();
        let inset = metrics.scaled(HORIZONTAL_INSET);
        let left = inset + metrics.scaled(TRAILING_INSET);
        let mut right = self.content.bounds().size.width - left;
        let mode = self.mode.get();
        let controls = if mode.multi.is_some() {
            [
                &self.merge_button,
                &self.sequence_button,
                &self.cancel_button,
            ]
        } else {
            [
                &self.actions_button,
                &self.paste_button,
                &self.preview_button,
            ]
        };
        let gap = metrics.scaled(SECTION_GAP);
        let data = self.controller.ivars();
        let mut font = data.fonts.borrow().shortcut.clone();
        let strings = &data.strings;
        let selected = mode.multi.map(|(count, hidden)| {
            if hidden > 0 {
                if strings.zh() {
                    format!("已选 {count} 条（{hidden} 条已隐藏）")
                } else {
                    format!("{count} selected ({hidden} hidden)")
                }
            } else if strings.zh() {
                format!("已选 {count} 条")
            } else {
                format!("{count} selected")
            }
        });
        let mut available = (right - left - gap * 2.0).max(0.0);
        if self.undo_button.isEnabled() && selected.is_none() {
            available -= self.undo_button.fittingSize().width.ceil() + gap;
        }
        if let Some(selected) = &selected {
            self.multi_label
                .setStringValue(&NSString::from_str(selected));
            available = (available - label_width(&self.multi_label) - gap).max(0.0);
        }
        let style_controls = |font: &NSFont| {
            for (index, control) in controls.iter().enumerate() {
                control.setFont(Some(font));
                if mode.multi.is_none() {
                    chrome::style_shortcut(control, font, &data.colors, index == 0);
                }
            }
        };
        for control in controls {
            control.setBordered(mode.multi.is_some());
        }
        style_controls(&font);
        let fitted_width = || {
            controls
                .iter()
                .map(|control| control.fittingSize().width.ceil())
                .sum::<f64>()
        };
        if mode.multi.is_some() && fitted_width() > available {
            for control in controls {
                control.setBordered(false);
            }
        }
        let padding = if mode.multi.is_some() {
            0.0
        } else {
            metrics.scaled(5.0)
        };
        let action_gap = if mode.multi.is_some() {
            0.0
        } else {
            metrics.scaled(10.0)
        };
        available -= controls.len() as f64 * 2.0 * padding + action_gap;
        let title_width = fitted_width();
        if title_width > available && title_width > 0.0 {
            font = font::regular((font.pointSize() * available / title_width).max(9.0));
            style_controls(&font);
        }
        let mut actions_start = None;
        for (index, control) in controls.iter().enumerate() {
            let size = control.fittingSize();
            let width = size.width.ceil() + 2.0 * padding;
            right -= width;
            let height = size.height.max(metrics.scaled(24.0));
            control.setFrame(frame(right, (metrics.footer - height) / 2.0, width, height));
            if index == 0 && mode.multi.is_none() {
                actions_start = Some(right - (action_gap + gap) / 2.0);
                right -= action_gap;
            }
            right -= gap;
        }
        self.content.layout_rules(metrics, actions_start);

        let label_height = self.status_label.intrinsicContentSize().height.ceil();
        let y = (metrics.footer - label_height) / 2.0;
        let status_width = label_width(&self.status_label);
        let show_undo = self.undo_button.isEnabled() && selected.is_none();
        self.undo_button.setHidden(!show_undo);
        let mut left = left;
        if show_undo {
            let size = self.undo_button.fittingSize();
            let width = size.width.ceil().min((right - left).max(0.0));
            self.undo_button.setFrame(frame(
                left,
                (metrics.footer - size.height) / 2.0,
                width,
                size.height,
            ));
            left += width + gap;
        }
        let space = (right - left).max(0.0);
        if let Some(selected) = selected {
            let order = strings.t("选择顺序", "Selection order");
            let with_order = NSString::from_str(&format!("{selected} · {order}"));
            self.multi_label.setStringValue(&with_order);
            if label_width(&self.multi_label) + status_width > space {
                self.multi_label
                    .setStringValue(&NSString::from_str(&selected));
            }
            let count_width = label_width(&self.multi_label).min(space);
            self.multi_label
                .setToolTip(Some(&NSString::from_str(order)));
            self.multi_label
                .setFrame(frame(left, y, count_width, label_height));
            let status_x = left + count_width + metrics.scaled(SECTION_GAP);
            self.status_label
                .setFrame(frame(status_x, y, right - status_x, label_height));
        } else {
            self.status_label
                .setFrame(frame(left, y, status_width.min(space), label_height));
        }
    }

    pub fn prepare_context_menu(&self, has_text: bool, is_image: bool) {
        self.close_preview();
        let multi = self.mode.get().multi;
        let strings = &self.controller.ivars().strings;
        self.context_paste.setEnabled(multi.is_none());
        self.context_plain_paste
            .setEnabled(multi.is_none() && has_text);
        self.ocr_item.setHidden(!is_image);
        self.ocr_item.setEnabled(is_image);
        let (copy, delete, actions) = if multi.is_some() {
            (
                strings.t("复制这条记录", "Copy This Entry"),
                strings.t("删除勾选的记录", "Delete Checked Entries"),
                strings.t("合并…", "Merge…"),
            )
        } else {
            (
                strings.t("复制", "Copy"),
                strings.t("删除", "Delete"),
                strings.t("操作…", "Actions…"),
            )
        };
        self.context_copy.setTitle(&NSString::from_str(copy));
        self.context_delete
            .setEnabled(multi.is_none_or(|(count, _)| count > 0));
        self.context_delete.setTitle(&NSString::from_str(delete));
        self.context_actions.setTitle(&NSString::from_str(actions));
        self.context_actions
            .setEnabled(multi.is_none_or(|(count, _)| count >= 2));
    }

    pub fn layout(&self) {
        let bounds = self.content.bounds();
        let width = bounds.size.width;
        let height = bounds.size.height;
        let metrics = self.metrics();
        let inset = metrics.scaled(HORIZONTAL_INSET);
        let width = (width - 2.0 * inset).max(0.0);
        let table_height = (metrics.table_top(height) - metrics.footer).max(0.0);
        self.scroll
            .setFrame(frame(inset, metrics.footer, width + inset, table_height));
        self.scroll.tile();

        let table_width = self.scroll.contentSize().width;
        let list_width = width.min(table_width);
        let old_width = self.controller.ivars().list_width.replace(list_width);
        let header_y = height - metrics.header;
        self.header
            .setFrame(frame(inset, header_y, width, metrics.header));
        let filter_width = metrics.scaled(TRAILING_BUTTON_WIDTH);
        let filter_x = (metrics.control_right(list_width) - filter_width).max(0.0);
        let filter_height = self.filter.fittingSize().height.max(metrics.scaled(28.0));
        self.filter.setFrame(frame(
            filter_x,
            (metrics.header - filter_height) / 2.0,
            filter_width,
            filter_height,
        ));
        self.search_cell.set_columns(SearchColumns {
            icon_center: metrics.scaled(ICON_LEADING) + metrics.scaled(ICON_SIZE) / 2.0,
            text_start: metrics.text_origin(&self.empty_label),
        });
        let search_height = self
            .search
            .intrinsicContentSize()
            .height
            .ceil()
            .max(metrics.scaled(30.0));
        self.search.setFrame(frame(
            0.0,
            (metrics.header - search_height) / 2.0,
            filter_x,
            search_height,
        ));
        self.header.setNeedsDisplay(true);

        let content_height = (self.row_count() as f64 * metrics.row_height).max(table_height);
        self.table
            .setFrame(frame(0.0, 0.0, table_width, content_height));
        self.table.sizeLastColumnToFit();
        if old_width != list_width {
            self.refresh_rows();
        } else {
            self.controller
                .for_each_row(&self.table, |row, _| row.arrange());
        }
        self.layout_footer();
        self.layout_empty();
    }

    fn layout_empty(&self) {
        let metrics = self.metrics();
        let strings = &self.controller.ivars().strings;
        let message = self.empty_label.stringValue();
        let has_clear = self.row_count() == 0
            && self.mode.get().filter
            && message.isEqualToString(&NSString::from_str(strings.no_search_matches()));
        self.clear_filters.setHidden(!has_clear);
        let bounds = self.content.bounds();
        let list_height = (metrics.table_top(bounds.size.height) - metrics.footer).max(0.0);
        let inset = metrics.scaled(HORIZONTAL_INSET);
        let x = inset + metrics.text_origin(&self.empty_label);
        let right = metrics.control_right(self.controller.ivars().list_width.get());
        let available = (inset + right - x).max(0.0);
        let label_height = self
            .empty_label
            .cell()
            .map_or(self.empty_label.intrinsicContentSize().height, |cell| {
                cell.cellSizeForBounds(frame(0.0, 0.0, available, list_height))
                    .height
            })
            .ceil();
        let clear_size = self.clear_filters.fittingSize();
        let clear_height = if has_clear {
            clear_size.height + metrics.scaled(SECTION_GAP)
        } else {
            0.0
        };
        let y = metrics.footer + ((list_height - label_height - clear_height) / 2.0).max(0.0);
        self.empty_label
            .setFrame(frame(x, y + clear_height, available, label_height));
        self.clear_filters.setFrame(frame(
            x,
            y,
            clear_size.width.min(available),
            clear_size.height,
        ));
        self.ensure_control_focus();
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

    pub fn with_rows<R>(&self, f: impl FnOnce(&[crate::config::RowModel]) -> R) -> R {
        self.controller.with_rows(f)
    }
}
