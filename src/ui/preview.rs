//! Native hover popovers for bounded text excerpts and display-sized images.

use std::cell::{Cell, RefCell};

use clipmini::{constants::SUMMARY_MAX_CHARS, EntryKind};
use objc2::rc::{Retained, Weak};
use objc2::{AnyThread, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSColor, NSFont, NSImage, NSImageScaling, NSImageView, NSLineBreakMode,
    NSPopover, NSTextField, NSView, NSViewController,
};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::CGImage;
use objc2_foundation::{
    ns_string, MainThreadMarker, NSPoint, NSRect, NSRectEdge, NSSize, NSString,
};

use crate::config::{
    RowModel, PANEL_SIDE_MARGIN, PREVIEW_PADDING, PREVIEW_TEXT_MAX_HEIGHT, PREVIEW_TEXT_WIDTH,
};
use crate::ui::strings::Strings;

const PREVIEW_IMAGE_MAX_EDGE: f64 = 520.0;

struct PopoverPlacement {
    anchor: Retained<NSView>,
    rect: NSRect,
    edge: NSRectEdge,
    room: NSSize,
    backing_scale: f64,
    scale: f64,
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
        // Keep a margin at both the arrow and screen edges so AppKit won't flip over the list.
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
        let room = NSSize::new(width - reserved, height - reserved);
        (room.width > 0.0 && room.height > 0.0).then_some(Self {
            anchor,
            rect,
            edge,
            room,
            backing_scale: screen.backingScaleFactor(),
            scale,
            padding,
        })
    }

    fn image_room(&self) -> NSSize {
        NSSize::new(
            self.room.width.min(PREVIEW_IMAGE_MAX_EDGE * self.scale),
            self.room.height.min(PREVIEW_IMAGE_MAX_EDGE * self.scale),
        )
    }
}

struct PendingImage {
    request: u64,
    row: Weak<NSView>,
}

pub(super) struct HoverPreview {
    popover: Retained<NSPopover>,
    content: Retained<NSView>,
    text: Retained<NSTextField>,
    excerpt: Retained<NSTextField>,
    image: Retained<NSImageView>,
    scale: Cell<f64>,
    entry_id: Cell<Option<i64>>,
    next_request: Cell<u64>,
    pending_image: RefCell<Option<PendingImage>>,
    strings: Strings,
}

impl HoverPreview {
    pub(super) fn new(mtm: MainThreadMarker, strings: Strings) -> Self {
        let text = NSTextField::wrappingLabelWithString(ns_string!(""), mtm);
        text.setTextColor(Some(&NSColor::labelColor()));
        text.setSelectable(false);
        text.setLineBreakMode(NSLineBreakMode::ByWordWrapping);
        if let Some(cell) = text.cell() {
            cell.setTruncatesLastVisibleLine(true);
        }

        let excerpt = NSTextField::labelWithString(
            &NSString::from_str(strings.t("文本摘录", "Text excerpt")),
            mtm,
        );
        excerpt.setTextColor(Some(&NSColor::secondaryLabelColor()));
        excerpt.setSelectable(false);

        let image = NSImageView::initWithFrame(NSImageView::alloc(mtm), NSRect::ZERO);
        image.setImageScaling(NSImageScaling::ScaleProportionallyDown);
        image.setAccessibilityLabel(Some(&NSString::from_str(
            strings.t("图片预览", "Image preview"),
        )));

        let content = NSView::initWithFrame(NSView::alloc(mtm), NSRect::ZERO);
        content.addSubview(&text);
        content.addSubview(&excerpt);
        content.addSubview(&image);
        let controller = NSViewController::new(mtm);
        controller.setView(&content);
        let popover = NSPopover::new(mtm);
        popover.setContentViewController(Some(&controller));
        // Hover follows the pointer immediately, including with Reduce Motion enabled.
        popover.setAnimates(false);
        Self {
            popover,
            content,
            text,
            excerpt,
            image,
            scale: Cell::new(1.0),
            entry_id: Cell::new(None),
            next_request: Cell::new(0),
            pending_image: RefCell::new(None),
            strings,
        }
    }

    pub(super) fn set_fonts(&self, body: &NSFont, secondary: &NSFont, scale: f64) {
        self.scale.set(scale);
        self.text.setFont(Some(body));
        self.excerpt.setFont(Some(secondary));
    }

    pub(super) fn tracks(&self, id: i64) -> bool {
        self.entry_id.get() == Some(id)
            && (self.pending_image.borrow().is_some() || self.popover.isShown())
    }

    pub(super) fn show(
        &self,
        row: &RowModel,
        anchor: &NSView,
        visible: NSRect,
    ) -> Option<(u64, u32)> {
        let placement = PopoverPlacement::for_row(anchor, visible, self.scale.get())?;
        self.close();
        self.entry_id.set(Some(row.summary.id));
        if row.summary.kind == EntryKind::Image {
            let request = self.next_request.get().wrapping_add(1);
            self.next_request.set(request);
            *self.pending_image.borrow_mut() = Some(PendingImage {
                request,
                row: Weak::new(anchor),
            });
            let room = placement.image_room();
            let max_edge_px = (room.width.max(room.height) * placement.backing_scale).ceil() as u32;
            return Some((request, max_edge_px));
        }

        self.render_row_text(row, &placement);
        None
    }

    pub(super) fn set_image_preview(
        &self,
        id: i64,
        request: u64,
        image: Option<CFRetained<CGImage>>,
    ) {
        if self.entry_id.get() != Some(id) {
            return;
        }
        let pending = {
            let mut pending = self.pending_image.borrow_mut();
            if pending
                .as_ref()
                .is_none_or(|image| image.request != request)
            {
                return;
            }
            pending.take()
        };
        let Some(placement) = pending
            .and_then(|pending| pending.row.load())
            .and_then(|row| PopoverPlacement::for_row(&row, row.visibleRect(), self.scale.get()))
        else {
            self.close();
            return;
        };
        if let Some(image) = image {
            self.render_image(&image, &placement);
        } else {
            self.render_text(
                self.strings.t("没有可显示的图片预览", "No image preview"),
                None,
                &placement,
            );
        }
    }

    pub(super) fn close_for(&self, id: i64) {
        if self.entry_id.get() == Some(id) {
            self.close();
        }
    }

    pub(super) fn close(&self) {
        if self.entry_id.take().is_some() {
            self.pending_image.borrow_mut().take();
            self.popover.close();
            self.image.setImage(None);
            self.text.setStringValue(ns_string!(""));
        }
    }

    fn render_image(&self, image: &CGImage, placement: &PopoverPlacement) {
        let room = placement.image_room();
        let width = CGImage::width(Some(image)) as f64;
        let height = CGImage::height(Some(image)) as f64;
        let scale = (room.width / width)
            .min(room.height / height)
            .min(placement.backing_scale.recip());
        let size = NSSize::new(width * scale, height * scale);
        let preview = NSImage::initWithCGImage_size(NSImage::alloc(), image, size);
        self.text.setHidden(true);
        self.excerpt.setHidden(true);
        self.image.setImage(Some(&preview));
        self.image.setFrame(NSRect::new(
            NSPoint::new(placement.padding, placement.padding),
            size,
        ));
        self.image.setHidden(false);
        self.present(size, placement);
    }

    fn render_row_text(&self, row: &RowModel, placement: &PopoverPlacement) {
        let summary = &row.summary.summary;
        let limit = summary.char_indices().nth(SUMMARY_MAX_CHARS - 1);
        let at_limit = limit.is_some();
        let summary = match limit {
            Some((offset, last)) => &summary[..offset + last.len_utf8()],
            None => summary.as_str(),
        };
        let has_summary = !summary.trim().is_empty();
        let text = if has_summary {
            summary
        } else {
            self.strings.t("没有可显示的文本预览", "No text preview")
        };
        self.render_text(
            text,
            has_summary.then_some(at_limit || row.summary.kind != EntryKind::Text),
            placement,
        );
    }

    fn render_text(&self, text: &str, is_excerpt: Option<bool>, placement: &PopoverPlacement) {
        let padding = placement.padding;
        let width = (PREVIEW_TEXT_WIDTH * placement.scale).min(placement.room.width);
        self.image.setHidden(true);
        self.text.setPreferredMaxLayoutWidth(width);
        self.text.setStringValue(&NSString::from_str(text));
        self.text.setHidden(false);
        let full_height = self.text.intrinsicContentSize().height.ceil();
        let max_height = (PREVIEW_TEXT_MAX_HEIGHT * placement.scale).min(placement.room.height);
        let note_size = self.excerpt.intrinsicContentSize();
        let note_margin = note_size.height.ceil() + padding / 2.0;
        let show_excerpt = is_excerpt.is_some_and(|excerpt| excerpt || full_height > max_height)
            && note_size.width <= width
            && note_margin <= placement.room.height / 2.0;
        self.excerpt.setHidden(!show_excerpt);
        let note_height = if show_excerpt {
            self.excerpt
                .setFrame(NSRect::new(NSPoint::new(padding, padding), note_size));
            note_margin
        } else {
            0.0
        };
        let height = full_height
            .min(max_height)
            .min(placement.room.height - note_height);
        self.text.setFrame(NSRect::new(
            NSPoint::new(padding, padding + note_height),
            NSSize::new(width, height),
        ));
        self.present(NSSize::new(width, height + note_height), placement);
    }

    fn present(&self, size: NSSize, placement: &PopoverPlacement) {
        self.popover.setContentSize(NSSize::new(
            size.width + 2.0 * placement.padding,
            size.height + 2.0 * placement.padding,
        ));
        self.popover.showRelativeToRect_ofView_preferredEdge(
            placement.rect,
            &placement.anchor,
            placement.edge,
        );
        if let Some(window) = self.content.window() {
            window.setIgnoresMouseEvents(true);
        }
    }
}
