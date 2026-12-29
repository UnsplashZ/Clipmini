//! Passive row previews and explicit Quick Look share one latest request slot.

use std::cell::{Cell, RefCell};
use std::rc::Weak as AppWeak;
use std::time::{Duration, Instant};

use clipmini::{constants::SUMMARY_MAX_CHARS, EntryKind, SaveMode};
use objc2::rc::{Retained, Weak};
use objc2::{AnyThread, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSColor, NSEvent, NSFont, NSImage, NSImageScaling, NSImageView,
    NSLineBreakMode, NSPopover, NSScrollView, NSTextField, NSView, NSViewController, NSWindow,
};
use objc2_core_graphics::CGImage;
use objc2_foundation::{
    ns_string, MainThreadMarker, NSMouseInRect, NSPoint, NSRect, NSRectEdge, NSSize, NSString,
};

use super::quicklook::QuickPanel;
use super::strings::Strings;
use crate::app::App;
use crate::config::{
    PreviewBody, PreviewKind, RowModel, PANEL_SIDE_MARGIN, PANEL_WIDTH, PREVIEW_PADDING,
};

struct PopoverPlacement {
    anchor: Retained<NSView>,
    rect: NSRect,
    edge: NSRectEdge,
    room: NSSize,
    backing_scale: f64,
    padding: f64,
}

impl PopoverPlacement {
    fn for_row(row: &NSView, visible_row: NSRect, scale: f64) -> Option<Self> {
        let window = row.window()?;
        if !window.isVisible() || !window.isKeyWindow() || visible_row.size.height <= 0.0 {
            return None;
        }
        let screen = window.screen()?;
        let visible = screen.visibleFrame();
        let panel = window.frame();
        let anchor = window.contentView()?;
        let bounds = anchor.bounds();
        let left = panel.origin.x - visible.origin.x;
        let right = visible.origin.x + visible.size.width - panel.origin.x - panel.size.width;
        let padding = (PREVIEW_PADDING * scale).round();
        let reserved = 2.0 * (PANEL_SIDE_MARGIN + padding);
        let (rect, edge, width, height) = if left.max(right) > reserved + padding {
            let mut rect = anchor.convertRect_fromView(visible_row, Some(row));
            rect.origin.x = bounds.origin.x;
            rect.size.width = bounds.size.width;
            let edge = if right >= left {
                NSRectEdge::MaxX
            } else {
                NSRectEdge::MinX
            };
            (rect, edge, left.max(right), visible.size.height)
        } else {
            let below = panel.origin.y - visible.origin.y;
            let above = visible.origin.y + visible.size.height - panel.origin.y - panel.size.height;
            let edge = if below > above {
                NSRectEdge::MinY
            } else {
                NSRectEdge::MaxY
            };
            (bounds, edge, visible.size.width, above.max(below))
        };
        let room = NSSize::new(
            width - reserved,
            (height - reserved).min(visible.size.height * 0.7),
        );
        (room.width > 0.0 && room.height > 0.0).then_some(Self {
            anchor,
            rect,
            edge,
            room,
            backing_scale: screen.backingScaleFactor(),
            padding,
        })
    }
}

pub(super) struct HoverPreview {
    popover: Retained<NSPopover>,
    scroll: Retained<NSScrollView>,
    text: Retained<NSTextField>,
    excerpt: Retained<NSTextField>,
    image: Retained<NSImageView>,
    scale: Cell<f64>,
    entry_id: Cell<Option<i64>>,
    request: Cell<u64>,
    pending_row: RefCell<Option<Weak<NSView>>>,
    exited: Cell<Option<Instant>>,
    expanded: RefCell<Option<Retained<QuickPanel>>>,
    expanded_id: Cell<Option<i64>>,
    app: RefCell<AppWeak<App>>,
    table: Cell<bool>,
    strings: Strings,
}

impl HoverPreview {
    pub(super) fn new(mtm: MainThreadMarker, strings: Strings) -> Self {
        let text = NSTextField::wrappingLabelWithString(ns_string!(""), mtm);
        text.setTextColor(Some(&NSColor::labelColor()));
        text.setSelectable(false);
        text.setLineBreakMode(NSLineBreakMode::ByWordWrapping);
        let excerpt = NSTextField::labelWithString(
            &NSString::from_str(strings.t("文本摘录", "Text excerpt")),
            mtm,
        );
        excerpt.setTextColor(Some(&NSColor::secondaryLabelColor()));
        let image = NSImageView::initWithFrame(NSImageView::alloc(mtm), NSRect::ZERO);
        image.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        image.setAccessibilityLabel(Some(&NSString::from_str(
            strings.t("图片预览", "Image preview"),
        )));
        let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), NSRect::ZERO);
        scroll.setDrawsBackground(false);
        scroll.setHasVerticalScroller(true);
        scroll.setAutohidesScrollers(true);
        let content = NSView::initWithFrame(NSView::alloc(mtm), NSRect::ZERO);
        content.addSubview(&scroll);
        content.addSubview(&excerpt);
        let controller = NSViewController::new(mtm);
        controller.setView(&content);
        let popover = NSPopover::new(mtm);
        popover.setContentViewController(Some(&controller));
        popover.setAnimates(false);
        Self {
            popover,
            scroll,
            text,
            excerpt,
            image,
            scale: Cell::new(1.0),
            entry_id: Cell::new(None),
            request: Cell::new(0),
            pending_row: RefCell::new(None),
            exited: Cell::new(None),
            expanded: RefCell::new(None),
            expanded_id: Cell::new(None),
            app: RefCell::new(AppWeak::new()),
            table: Cell::new(false),
            strings,
        }
    }

    pub(super) fn set_app(&self, app: AppWeak<App>) {
        self.app.replace(app.clone());
        if let Some(panel) = self.expanded.borrow().as_ref() {
            panel.set_app(app);
        }
    }

    pub(super) fn handle_key(&self, event: &NSEvent) -> bool {
        let panel = self.expanded.borrow().clone();
        panel.is_some_and(|panel| panel.isVisible() && panel.handle_key(event))
    }

    pub(super) fn is_transferring_find_focus(&self) -> bool {
        self.expanded
            .borrow()
            .as_ref()
            .is_some_and(|panel| panel.is_transferring_find_focus())
    }

    pub(super) fn owns_find_window(&self, window: &NSWindow) -> bool {
        self.expanded.borrow().as_ref().is_some_and(|panel| {
            let preview_window: &NSWindow = panel;
            panel.isVisible() && std::ptr::eq(preview_window, window)
        })
    }

    pub(super) fn expanded_id(&self) -> Option<i64> {
        self.expanded_id.get().filter(|_| self.is_expanded())
    }

    pub(super) fn set_fonts(&self, body: &NSFont, secondary: &NSFont, scale: f64) {
        self.scale.set(scale);
        self.text.setFont(Some(body));
        self.excerpt.setFont(Some(secondary));
    }

    pub(super) fn is_expanded(&self) -> bool {
        self.expanded
            .borrow()
            .as_ref()
            .is_some_and(|panel| panel.isVisible())
    }

    pub(super) fn hovered(&self) -> Option<i64> {
        self.entry_id
            .get()
            .filter(|_| self.exited.get().is_none() || self.pointer_inside())
    }

    fn next_request(&self) -> u64 {
        let request = self.request.get().wrapping_add(1);
        self.request.set(request);
        request
    }

    pub(super) fn expand(&self, parent: &NSWindow, row: &RowModel) -> Option<(u64, PreviewKind)> {
        self.close_hover();
        let panel = {
            let mut expanded = self.expanded.borrow_mut();
            if expanded.as_ref().is_none_or(|panel| !panel.isVisible()) {
                *expanded = QuickPanel::new(parent, self.scale.get(), self.strings);
            }
            expanded.clone()?
        };
        panel.set_app(self.app.borrow().clone());
        panel.present(parent, row);
        self.expanded_id.set(Some(row.summary.id));
        self.table.set(row.summary.mode == SaveMode::TableText);
        let kind = if row.summary.kind == EntryKind::Image {
            PreviewKind::Image
        } else {
            PreviewKind::Text
        };
        Some((self.next_request(), kind))
    }

    pub(super) fn tracks(&self, id: i64) -> bool {
        if self.is_expanded() {
            return true;
        }
        if self.entry_id.get() == Some(id)
            && (self.pending_row.borrow().is_some() || self.popover.isShown())
        {
            self.exited.set(None);
            return true;
        }
        false
    }

    pub(super) fn show(
        &self,
        row: &RowModel,
        anchor: &NSView,
        visible: NSRect,
    ) -> Option<(u64, PreviewKind)> {
        let placement = PopoverPlacement::for_row(anchor, visible, self.scale.get())?;
        self.close_hover();
        self.entry_id.set(Some(row.summary.id));
        if row.summary.kind == EntryKind::Image {
            self.pending_row.replace(Some(Weak::new(anchor)));
            let pixels = |side: f64| (side * placement.backing_scale).ceil() as u32;
            return Some((
                self.next_request(),
                PreviewKind::Hover {
                    width_px: pixels(placement.room.width),
                    height_px: pixels(placement.room.height),
                },
            ));
        }
        let summary = &row.summary.summary;
        self.next_request();
        if summary.trim().is_empty() {
            self.render_text(
                self.strings.t("暂无文本预览", "No text preview"),
                false,
                &placement,
            );
        } else {
            self.render_text(
                summary,
                summary.chars().count() >= SUMMARY_MAX_CHARS,
                &placement,
            );
        }
        None
    }

    pub(super) fn set_preview(&self, id: i64, request: u64, body: Option<PreviewBody>) {
        if self.request.get() != request {
            return;
        }
        if self.expanded_id() == Some(id) {
            let panel = self.expanded.borrow().clone();
            if let Some(panel) = panel {
                panel.render(body, self.table.get());
            }
            return;
        }
        if self.entry_id.get() != Some(id) {
            return;
        }
        let pending = self.pending_row.take();
        let Some(pending) = pending else {
            return;
        };
        if self.exited.get().is_some() {
            self.close_hover();
            return;
        }
        let Some(placement) = pending
            .load()
            .and_then(|row| PopoverPlacement::for_row(&row, row.visibleRect(), self.scale.get()))
        else {
            self.close_hover();
            return;
        };
        if let Some(PreviewBody::Image(image)) = body {
            self.render_image(&image, &placement);
        } else {
            self.render_text(
                self.strings.t("暂无图片预览", "No image preview"),
                false,
                &placement,
            );
        }
    }

    pub(super) fn leave_row(&self, id: i64) {
        if self.entry_id.get() == Some(id) {
            self.exited.set(Some(Instant::now()));
        }
    }

    fn pointer_inside(&self) -> bool {
        self.popover.isShown()
            && self.scroll.window().is_some_and(|window| {
                NSMouseInRect(NSEvent::mouseLocation(), window.frame(), false)
            })
    }

    pub(super) fn expire_hover(&self) {
        // Allow the pointer to cross the inset and popover arrow in either direction.
        if let Some(left) = self.exited.get() {
            if self.pointer_inside() {
                self.exited.set(Some(Instant::now()));
            } else if left.elapsed() >= Duration::from_millis(220) {
                self.close_hover();
            }
        }
    }

    pub(super) fn close_for(&self, id: i64) {
        if self.entry_id.get() == Some(id) {
            self.close_hover();
        }
    }

    pub(super) fn close_hover(&self) {
        self.next_request();
        if self.entry_id.take().is_some() {
            self.exited.set(None);
            self.pending_row.take();
            self.popover.close();
            self.scroll.setDocumentView(None);
            self.image.setImage(None);
            self.text.setStringValue(ns_string!(""));
        }
    }

    pub(super) fn close(&self) {
        self.close_hover();
        self.next_request();
        self.expanded_id.set(None);
        let panel = self.expanded.take();
        if let Some(panel) = panel {
            panel.dismiss();
        }
    }

    fn render_image(&self, image: &CGImage, placement: &PopoverPlacement) {
        let pixels = NSSize::new(
            CGImage::width(Some(image)) as f64,
            CGImage::height(Some(image)) as f64,
        );
        let size = image_size(pixels, placement.backing_scale, placement.room);
        let preview = NSImage::initWithCGImage_size(NSImage::alloc(), image, size);
        self.image.setImage(Some(&preview));
        self.present(&self.image, size, false, false, placement);
    }

    fn render_text(&self, text: &str, excerpt: bool, placement: &PopoverPlacement) {
        let max_width = (PANEL_WIDTH * self.scale.get()).min(placement.room.width);
        self.text.setStringValue(&NSString::from_str(text));
        let measured = fitting_label(&self.text, max_width);
        let min_width = if excerpt {
            fitting_label(&self.excerpt, max_width).width
        } else {
            1.0
        };
        let width = measured.width.max(min_width).min(max_width);
        let size = NSSize::new(width, fitting_label(&self.text, width).height);
        self.present(&self.text, size, excerpt, true, placement);
    }

    fn present(
        &self,
        document: &NSView,
        mut size: NSSize,
        excerpt: bool,
        text: bool,
        placement: &PopoverPlacement,
    ) {
        let padding = placement.padding;
        let note = fitting_label(&self.excerpt, f64::MAX);
        let show_note =
            excerpt && note.width <= size.width && note.height + padding < placement.room.height;
        self.excerpt.setHidden(!show_note);
        let footer = if show_note {
            self.excerpt
                .setFrame(NSRect::new(NSPoint::new(padding, padding), note));
            note.height.ceil() + padding / 2.0
        } else {
            0.0
        };
        let mut max_height = placement.room.height;
        if let Some(screen) = placement.anchor.window().and_then(|w| w.screen()) {
            max_height = max_height.min(screen.visibleFrame().size.height * 0.7);
        }
        let viewport = NSSize::new(size.width, size.height.min((max_height - footer).max(1.0)));
        let scrolling = size.height > viewport.height;
        self.scroll.setHasVerticalScroller(scrolling);
        self.scroll.setAutohidesScrollers(!scrolling);
        self.scroll.setFrame(NSRect::new(
            NSPoint::new(padding, padding + footer),
            viewport,
        ));
        let width = self.scroll.contentSize().width.max(1.0);
        if width < size.width {
            size.height = if text {
                fitting_label(&self.text, width).height
            } else {
                (size.height * width / size.width).ceil()
            };
            size.width = width;
        }
        document.setFrame(NSRect::new(NSPoint::ZERO, size));
        self.scroll.setDocumentView(Some(document));
        self.popover.setContentSize(NSSize::new(
            viewport.width + 2.0 * padding,
            viewport.height + footer + 2.0 * padding,
        ));
        self.popover.showRelativeToRect_ofView_preferredEdge(
            placement.rect,
            &placement.anchor,
            placement.edge,
        );
        let top = if document.isFlipped() {
            0.0
        } else {
            size.height - self.scroll.contentSize().height
        };
        document.scrollPoint(NSPoint::new(0.0, top.max(0.0)));
    }
}

fn fitting_label(label: &NSTextField, width: f64) -> NSSize {
    label.setPreferredMaxLayoutWidth(width);
    let fit = label.sizeThatFits(NSSize::new(width, f64::MAX));
    NSSize::new(fit.width.ceil().min(width), fit.height.ceil())
}

fn image_size(pixels: NSSize, backing_scale: f64, room: NSSize) -> NSSize {
    let backing_scale = backing_scale.max(1.0);
    let width = pixels.width / backing_scale;
    let height = pixels.height / backing_scale;
    let fit_width = (room.width / width).min(1.0);
    // Keep portrait screenshots readable by scrolling vertically.
    let scale = if height > width {
        fit_width
    } else {
        fit_width.min(room.height / height)
    };
    NSSize::new((width * scale).ceil(), (height * scale).ceil())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_fits_logical_points_without_upscaling_or_squashing_tall_images() {
        let room = NSSize::new(600.0, 400.0);
        let pixels = NSSize::new(400.0, 200.0);
        assert_eq!(image_size(pixels, 2.0, room), NSSize::new(200.0, 100.0));
        assert_eq!(image_size(pixels, 0.0, room), pixels);
        assert_eq!(
            image_size(NSSize::new(1600.0, 1200.0), 2.0, room),
            NSSize::new(534.0, 400.0)
        );
        assert_eq!(
            image_size(NSSize::new(800.0, 2200.0), 2.0, room),
            NSSize::new(400.0, 1100.0)
        );
    }
}
