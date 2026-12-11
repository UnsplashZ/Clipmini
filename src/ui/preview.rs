//! Read-only hover previews of the data already available in the history list.

use std::cell::Cell;

use clipmini::{constants::SUMMARY_MAX_CHARS, EntryKind};
use objc2::rc::Retained;
use objc2::MainThreadOnly;
use objc2_app_kit::{
    NSAccessibility, NSColor, NSFont, NSImageScaling, NSImageView, NSLineBreakMode, NSPopover,
    NSTextField, NSView, NSViewController,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSPoint, NSRect, NSRectEdge, NSSize, NSString,
};

use crate::config::{RowModel, PREVIEW_PADDING, PREVIEW_TEXT_MAX_HEIGHT, PREVIEW_TEXT_WIDTH};
use crate::ui::strings::Strings;

pub(super) struct HoverPreview {
    popover: Retained<NSPopover>,
    content: Retained<NSView>,
    text: Retained<NSTextField>,
    excerpt: Retained<NSTextField>,
    image: Retained<NSImageView>,
    entry_id: Cell<Option<i64>>,
    strings: Strings,
}

impl HoverPreview {
    pub(super) fn new(mtm: MainThreadMarker, strings: Strings) -> Self {
        let text = NSTextField::wrappingLabelWithString(ns_string!(""), mtm);
        text.setFont(Some(&NSFont::systemFontOfSize(13.0)));
        text.setTextColor(Some(&NSColor::labelColor()));
        text.setSelectable(false);
        text.setLineBreakMode(NSLineBreakMode::ByWordWrapping);
        if let Some(cell) = text.cell() {
            cell.setTruncatesLastVisibleLine(true);
        }
        text.setPreferredMaxLayoutWidth(PREVIEW_TEXT_WIDTH);

        let excerpt = NSTextField::labelWithString(
            &NSString::from_str(strings.t("文本摘录", "Text excerpt")),
            mtm,
        );
        excerpt.setFont(Some(&NSFont::systemFontOfSize(11.0)));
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
            entry_id: Cell::new(None),
            strings,
        }
    }

    pub(super) fn shows(&self, id: i64) -> bool {
        self.entry_id.get() == Some(id) && self.popover.isShown()
    }

    pub(super) fn show(&self, row: &RowModel, anchor: &NSView, visible: NSRect) {
        if !anchor
            .window()
            .is_some_and(|window| window.isVisible() && window.isKeyWindow())
        {
            return;
        }
        self.entry_id.set(Some(row.summary.id));
        self.render(row);
        self.popover
            .showRelativeToRect_ofView_preferredEdge(visible, anchor, NSRectEdge::MaxX);
        // If AppKit places the preview over the list at a screen edge, the
        // underlying rows must still receive pointer events.
        if let Some(window) = self.content.window() {
            window.setIgnoresMouseEvents(true);
        }
    }

    pub(super) fn update(&self, row: &RowModel) {
        if self.shows(row.summary.id) {
            self.render(row);
        }
    }

    pub(super) fn close_for(&self, id: i64) {
        if self.entry_id.get() == Some(id) {
            self.close();
        }
    }

    pub(super) fn close(&self) {
        if self.entry_id.take().is_some() {
            self.popover.close();
            self.image.setImage(None);
            self.text.setStringValue(ns_string!(""));
        }
    }

    fn render(&self, row: &RowModel) {
        let padding = PREVIEW_PADDING;
        if let Some(image) = &row.thumbnail {
            let size = image.size();
            self.text.setHidden(true);
            self.text.setStringValue(ns_string!(""));
            self.excerpt.setHidden(true);
            self.image.setImage(Some(image));
            self.image
                .setFrame(NSRect::new(NSPoint::new(padding, padding), size));
            self.image.setHidden(false);
            self.popover.setContentSize(NSSize::new(
                size.width + 2.0 * padding,
                size.height + 2.0 * padding,
            ));
            return;
        }
        self.image.setHidden(true);
        self.image.setImage(None);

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
        } else if row.summary.kind == EntryKind::Image {
            self.strings.t("没有可显示的图片预览", "No image preview")
        } else {
            self.strings.t("没有可显示的文本预览", "No text preview")
        };
        self.text.setStringValue(&NSString::from_str(text));
        self.text.setHidden(false);
        let full_height = self.text.intrinsicContentSize().height.ceil();
        let height = full_height.min(PREVIEW_TEXT_MAX_HEIGHT);
        let show_excerpt = has_summary
            && (at_limit || full_height > height || row.summary.kind != EntryKind::Text);
        self.excerpt.setHidden(!show_excerpt);
        let note_height = if show_excerpt {
            let size = self.excerpt.intrinsicContentSize();
            self.excerpt
                .setFrame(NSRect::new(NSPoint::new(padding, padding), size));
            size.height.ceil() + padding / 2.0
        } else {
            0.0
        };
        self.text.setFrame(NSRect::new(
            NSPoint::new(padding, padding + note_height),
            NSSize::new(PREVIEW_TEXT_WIDTH, height),
        ));
        self.popover.setContentSize(NSSize::new(
            PREVIEW_TEXT_WIDTH + 2.0 * padding,
            height + note_height + 2.0 * padding,
        ));
    }
}
