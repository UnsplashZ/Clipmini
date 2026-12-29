//! A flipped document view with a sparse, progressively measured page index.
//! Main-thread layout advances in short batches and caches visible pages.
//! Even a single enormous paragraph or wide TSV row is split into pages.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ops::Range;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::{autoreleasepool, Retained, Weak};
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSBackgroundColorAttributeName, NSColor, NSEvent, NSEventModifierFlags, NSFontAttributeName,
    NSForegroundColorAttributeName, NSLayoutManager, NSMutableParagraphStyle,
    NSParagraphStyleAttributeName, NSScrollView, NSTextAlignment, NSTextContainer, NSTextStorage,
    NSView,
};
use objc2_foundation::{
    MainThreadMarker, NSAttributedString, NSAttributedStringKey, NSDictionary, NSPoint, NSRange,
    NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize, NSString, NSTimer,
};

use crate::ui::font;

pub(super) mod find;

pub(crate) fn decode_text(rep: clipmini::Representation) -> Arc<String> {
    Arc::new(clipmini::model::decode_plain_text(rep))
}

pub(super) struct ReadingView {
    pub(super) view: Retained<NSScrollView>,
    document: Retained<ClipReadingDocument>,
}

const PAGE_BYTES: usize = 2048;
const CACHE_PAGES: usize = 12;
const MEASURE_BUDGET: Duration = Duration::from_millis(6);
const UNCONSTRAINED: f64 = 1_000_000.0;
type Attributes = NSDictionary<NSAttributedStringKey, AnyObject>;

fn attributes(_mtm: MainThreadMarker, table: bool, scale: f64) -> Retained<Attributes> {
    let font = if table {
        font::monospaced(14.0 * scale)
    } else {
        font::regular(16.0 * scale)
    };
    let style = NSMutableParagraphStyle::new();
    style.setAlignment(NSTextAlignment::Left);
    style.setLineHeightMultiple(1.15);
    if table {
        // AppKit's finite default tab stops wrap even in a very wide text container.
        style.setTabStops(Some(&objc2_foundation::NSArray::new()));
        style.setDefaultTabInterval(8.0 * font.pointSize());
    }
    // SAFETY: AppKit's constant keys correspond to the three value classes below.
    unsafe {
        Attributes::from_slices(
            &[
                NSFontAttributeName,
                NSForegroundColorAttributeName,
                NSParagraphStyleAttributeName,
            ],
            &[&font, &NSColor::labelColor(), &style],
        )
    }
}

fn ns_string_utf16(text: &str) -> Retained<NSString> {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.is_empty() {
        return NSString::new();
    }
    unsafe {
        NSString::initWithCharacters_length(
            NSString::alloc(),
            NonNull::new_unchecked(units.as_ptr().cast_mut()),
            units.len(),
        )
    }
}

// Prefer complete lines. If a row has already started on a previous horizontal
// page, stop at its FIRST line break so the next row starts at the left edge.
fn page_prefix(text: &str, continuing_row: bool, table: bool) -> &str {
    let mut end = text.floor_char_boundary(PAGE_BYTES);
    if text[..end].ends_with('\r') && text[end..].starts_with('\n') {
        end -= 1;
    }
    let page = &text[..end];
    if continuing_row {
        if let Some(pos) = page.find(['\r', '\n']) {
            return &page[..pos
                + if page[pos..].starts_with("\r\n") {
                    2
                } else {
                    1
                }];
        }
    } else if end < text.len() {
        if let Some(pos) = page.rfind(['\r', '\n']) {
            return &page[..=pos];
        }
        if !table {
            if let Some(pos) = page.rfind([' ', '\t']).filter(|&i| i > PAGE_BYTES / 2) {
                return &page[..=pos];
            }
        }
    }
    if end < text.len() {
        let win_start = text.floor_char_boundary(end.saturating_sub(64));
        let win_end = text.ceil_char_boundary((end + 64).min(text.len()));
        let sample = &text[win_start..win_end];
        let string = ns_string_utf16(sample);
        let boundary = text[win_start..end].encode_utf16().count();
        let cluster = string.rangeOfComposedCharacterSequenceAtIndex(boundary);
        let start = win_start + byte_at_utf16(sample, cluster.location);
        if start != 0 && start < end {
            return &text[..start];
        }
    }
    page
}

#[derive(Clone)]
struct Page {
    bytes: Range<usize>,
    next: usize,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[derive(Default)]
struct Index {
    pages: Vec<Page>,
    next_x: f64,
    width: f64,
    height: f64,
}

impl Index {
    // Pages are ordered by y, then x within a continued table row. Skip
    // offscreen columns by binary search even when one row spans the file.
    fn visible(&self, rect: NSRect) -> Vec<Page> {
        let top = rect.origin.y;
        let left = rect.origin.x;
        let start = self.pages.partition_point(|p| p.y <= top).saturating_sub(1);
        let mut visible = Vec::new();
        if let Some(first) = self.pages.get(start) {
            let mut rest = &self.pages[self.pages.partition_point(|p| p.y < first.y)..];
            while let Some(row) = rest.first() {
                if row.y >= top + rect.size.height {
                    break;
                }
                let count = rest.partition_point(|p| p.y == row.y);
                let group = &rest[..count];
                let from = group.partition_point(|p| p.x + p.width <= left);
                let to = group.partition_point(|p| p.x < left + rect.size.width);
                visible.extend_from_slice(&group[from..to]);
                rest = &rest[count..];
            }
        }
        visible
    }

    fn at_point(&self, point: NSPoint) -> Option<&Page> {
        let row = self
            .pages
            .partition_point(|page| page.y <= point.y)
            .saturating_sub(1);
        let y = self.pages.get(row)?.y;
        let first = self.pages.partition_point(|page| page.y < y);
        let row = &self.pages[first..=row];
        let column = row
            .partition_point(|page| page.x <= point.x)
            .saturating_sub(1);
        row.get(column)
    }

    fn at_byte(&self, offset: usize) -> Option<&Page> {
        self.pages
            .get(self.pages.partition_point(|page| page.next <= offset))
    }
}

struct PageLayout {
    storage: Retained<NSTextStorage>,
    manager: Retained<NSLayoutManager>,
    container: Retained<NSTextContainer>,
    highlights: Cell<[Option<NSRange>; 2]>,
}

impl PageLayout {
    fn new(_mtm: MainThreadMarker, width: f64) -> Self {
        let storage = NSTextStorage::new();
        let manager = NSLayoutManager::new();
        manager.setBackgroundLayoutEnabled(false);
        let container = NSTextContainer::initWithSize(
            NSTextContainer::alloc(),
            NSSize::new(width, UNCONSTRAINED),
        );
        container.setLineFragmentPadding(0.0);
        manager.addTextContainer(&container);
        storage.addLayoutManager(&manager);
        Self {
            storage,
            manager,
            container,
            highlights: Cell::new([None; 2]),
        }
    }

    fn set_text(&self, text: &str, attrs: &Attributes) {
        let string = ns_string_utf16(if text.is_empty() { " " } else { text });
        let attributed = unsafe {
            NSAttributedString::initWithString_attributes(
                NSAttributedString::alloc(),
                &string,
                Some(attrs),
            )
        };
        self.storage.setAttributedString(&attributed);
        self.manager.ensureLayoutForTextContainer(&self.container);
    }

    fn update_highlights(
        &self,
        text: &str,
        page: &Page,
        found: Option<&Range<usize>>,
        selected: &Range<usize>,
    ) {
        let local_range = |range: &Range<usize>| {
            let start = range.start.max(page.bytes.start);
            let end = range.end.min(page.bytes.end);
            (start < end)
                .then(|| utf16_range(text, start - page.bytes.start..end - page.bytes.start))
        };
        let ranges = [found.and_then(local_range), local_range(selected)];
        let previous = self.highlights.replace(ranges);
        if previous == ranges {
            return;
        }
        // Temporary colors can be changed without invalidating the page's glyph layout.
        for range in previous.into_iter().flatten() {
            unsafe {
                self.manager.removeTemporaryAttribute_forCharacterRange(
                    NSBackgroundColorAttributeName,
                    range,
                );
                self.manager.removeTemporaryAttribute_forCharacterRange(
                    NSForegroundColorAttributeName,
                    range,
                );
            }
        }
        if let Some(range) = ranges[0] {
            self.highlight(
                range,
                &NSColor::findHighlightColor(),
                &NSColor::blackColor(),
            );
        }
        if let Some(range) = ranges[1] {
            self.highlight(
                range,
                &NSColor::selectedTextBackgroundColor(),
                &NSColor::selectedTextColor(),
            );
        }
    }

    fn highlight(&self, range: NSRange, background: &NSColor, foreground: &NSColor) {
        unsafe {
            self.manager.addTemporaryAttribute_value_forCharacterRange(
                NSBackgroundColorAttributeName,
                background,
                range,
            );
            self.manager.addTemporaryAttribute_value_forCharacterRange(
                NSForegroundColorAttributeName,
                foreground,
                range,
            );
        }
    }
}

fn utf16_range(text: &str, bytes: Range<usize>) -> NSRange {
    NSRange::new(
        text[..bytes.start].encode_utf16().count(),
        text[bytes].encode_utf16().count(),
    )
}

fn byte_at_utf16(text: &str, index: usize) -> usize {
    let mut units = 0;
    for (offset, ch) in text.char_indices() {
        units += ch.len_utf16();
        if units > index {
            return offset;
        }
    }
    text.len()
}

impl Index {
    fn measure_batch(
        &mut self,
        text: &str,
        table: bool,
        layout: &PageLayout,
        attrs: &Attributes,
    ) -> bool {
        let deadline = Instant::now() + MEASURE_BUDGET;
        let mut start = self.pages.last().map_or(0, |page| page.next);
        while start < text.len() {
            let x = self.next_x;
            let y = if x > 0.0 {
                self.pages.last().unwrap().y
            } else {
                self.height
            };
            let (chunk, body_len, size) = autoreleasepool(|_| {
                let chunk = page_prefix(&text[start..], x > 0.0, table);
                // The next page already starts on a new line. AppKit would count
                // the separator as an additional empty line on this page as well.
                let body = if start + chunk.len() < text.len() {
                    chunk
                        .strip_suffix("\r\n")
                        .or_else(|| chunk.strip_suffix(['\r', '\n']))
                        .unwrap_or(chunk)
                } else {
                    chunk
                };
                layout.set_text(body, attrs);
                let size = layout
                    .manager
                    .usedRectForTextContainer(&layout.container)
                    .size;
                let size = NSSize::new(
                    size.width,
                    size.height
                        .max(layout.manager.extraLineFragmentRect().max().y),
                );
                (chunk, body.len(), size)
            });
            let end = start + chunk.len();
            let page = Page {
                bytes: start..start + body_len,
                next: end,
                x,
                y,
                width: size.width.ceil().max(1.0),
                height: size.height.ceil().max(1.0),
            };
            self.height = self.height.max(y + page.height);
            self.width = self.width.max(x + page.width);
            self.next_x = if table && !chunk.ends_with(['\r', '\n']) {
                x + page.width
            } else {
                0.0
            };
            self.pages.push(page);
            start = end;
            if Instant::now() >= deadline {
                break;
            }
        }
        start == text.len()
    }
}

struct DocumentIvars {
    text: Arc<String>,
    index: RefCell<Index>,
    attrs: Retained<Attributes>,
    width: f64,
    layouts: RefCell<VecDeque<(usize, Rc<PageLayout>)>>,
    inset: f64,
    anchor: Cell<Option<usize>>,
    selection: RefCell<Range<usize>>,
    found: RefCell<Option<Range<usize>>>,
    reveal: Cell<Option<usize>>,
}

define_class!(
    // SAFETY: NSView's drawing callbacks run on the main thread.
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = DocumentIvars]
    struct ClipReadingDocument;

    impl ClipReadingDocument {
        #[unsafe(method(isFlipped))]
        fn flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            super::quicklook::end_find_on_click(self);
            let Some(position) = self.byte_at_point(event) else {
                return;
            };
            let doc = self.ivars();
            if !event.modifierFlags().contains(NSEventModifierFlags::Shift) || doc.anchor.get().is_none() {
                doc.anchor.set(Some(position));
            }
            self.select_to(position);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.autoscroll(event);
            if let Some(position) = self.byte_at_point(event) {
                self.select_to(position);
            }
        }

        #[unsafe(method(drawRect:))]
        fn draw_pages(&self, _dirty: NSRect) {
            let doc = self.ivars();
            let mut rect = self.visibleRect();
            rect.origin.x -= doc.inset;
            rect.origin.y -= doc.inset;
            let pages = doc.index.borrow().visible(rect);
            let found = doc.found.borrow();
            let selected = doc.selection.borrow();
            for page in pages {
                let origin = NSPoint::new(page.x + doc.inset, page.y + doc.inset);
                let text = &doc.text[page.bytes.clone()];
                if text.is_empty() {
                    continue;
                }
                let layout = self.layout_for(&page);
                layout.update_highlights(text, &page, found.as_ref(), &selected);
                let glyphs = layout.manager.glyphRangeForTextContainer(&layout.container);
                layout.manager.drawBackgroundForGlyphRange_atPoint(glyphs, origin);
                layout.manager.drawGlyphsForGlyphRange_atPoint(glyphs, origin);
            }
        }
    }
);

impl ClipReadingDocument {
    fn layout_for(&self, page: &Page) -> Rc<PageLayout> {
        let doc = self.ivars();
        // Text, font and container width are immutable for the document's lifetime.
        let key = page.bytes.start;
        let mut cache = doc.layouts.borrow_mut();
        let layout = if let Some(index) = cache.iter().position(|(start, _)| *start == key) {
            cache.remove(index).unwrap().1
        } else {
            let layout = Rc::new(PageLayout::new(self.mtm(), doc.width));
            layout.set_text(&doc.text[page.bytes.clone()], &doc.attrs);
            if cache.len() == CACHE_PAGES {
                cache.pop_back();
            }
            layout
        };
        cache.push_front((key, Rc::clone(&layout)));
        layout
    }

    fn byte_at_point(&self, event: &NSEvent) -> Option<usize> {
        let doc = self.ivars();
        let point = self.convertPoint_fromView(event.locationInWindow(), None);
        let point = NSPoint::new(point.x - doc.inset, point.y - doc.inset);
        let page = doc.index.borrow().at_point(point)?.clone();
        if point.y < 0.0 {
            return Some(0);
        }
        if point.y >= page.y + page.height {
            return Some(page.next);
        }
        let text = &doc.text[page.bytes.clone()];
        let layout = self.layout_for(&page);
        let local = NSPoint::new(point.x - page.x, point.y - page.y);
        let mut fraction = 0.0;
        let index = unsafe {
            layout
                .manager
                .characterIndexForPoint_inTextContainer_fractionOfDistanceBetweenInsertionPoints(
                    local,
                    &layout.container,
                    &mut fraction,
                )
        };
        let mut offset = byte_at_utf16(text, index);
        if fraction >= 0.5 && offset < text.len() && !text[offset..].starts_with(['\r', '\n']) {
            let string = layout.storage.string();
            let cluster = string.rangeOfComposedCharacterSequenceAtIndex(index);
            offset = byte_at_utf16(text, cluster.location + cluster.length);
        }
        Some(page.bytes.start + offset)
    }

    fn select_to(&self, position: usize) {
        if let Some(anchor) = self.ivars().anchor.get() {
            self.ivars()
                .selection
                .replace(anchor.min(position)..anchor.max(position));
            self.setNeedsDisplayInRect(self.visibleRect());
        }
    }

    fn reveal_match(&self) {
        let doc = self.ivars();
        let Some(offset) = doc.reveal.get() else {
            return;
        };
        let Some(page) = doc.index.borrow().at_byte(offset).cloned() else {
            return;
        };
        let text = &doc.text[page.bytes.clone()];
        let mut rect = NSRect::new(
            NSPoint::new(page.x + doc.inset, page.y + doc.inset),
            NSSize::new(1.0, page.height),
        );
        let target = doc
            .text
            .get(offset..page.bytes.end)
            .and_then(|tail| tail.chars().next().map(|ch| (offset, ch)))
            .or_else(|| {
                text.char_indices()
                    .next_back()
                    .map(|(offset, ch)| (page.bytes.start + offset, ch))
            });
        if let Some((offset, ch)) = target {
            let layout = self.layout_for(&page);
            let bytes = offset - page.bytes.start;
            let chars = utf16_range(text, bytes..bytes + ch.len_utf8());
            let glyphs = unsafe {
                layout
                    .manager
                    .glyphRangeForCharacterRange_actualCharacterRange(chars, std::ptr::null_mut())
            };
            let glyph = layout
                .manager
                .boundingRectForGlyphRange_inTextContainer(glyphs, &layout.container);
            rect.origin.x += glyph.origin.x;
            rect.origin.y += glyph.origin.y;
            rect.size = NSSize::new(glyph.size.width.max(1.0), glyph.size.height.max(1.0));
        }
        let frame = self.frame();
        if rect.origin.y < frame.size.height && rect.origin.x < frame.size.width {
            self.scrollRectToVisible(rect);
            doc.reveal.set(None);
        }
    }
}

impl ReadingView {
    pub(super) fn new(
        mtm: MainThreadMarker,
        frame: NSRect,
        text: Arc<String>,
        table: bool,
        scale: f64,
    ) -> Self {
        let view = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), frame);
        view.setBackgroundColor(&NSColor::textBackgroundColor());
        view.setDrawsBackground(true);
        view.setHasVerticalScroller(true);
        view.setHasHorizontalScroller(table);
        let viewport = view.contentSize();
        let inset = (12.0 * scale).round();
        let width = if table {
            UNCONSTRAINED
        } else {
            (viewport.width - 2.0 * inset).max(1.0)
        };
        let this = ClipReadingDocument::alloc(mtm).set_ivars(DocumentIvars {
            text,
            index: RefCell::new(Index::default()),
            attrs: attributes(mtm, table, scale),
            width,
            layouts: RefCell::new(VecDeque::new()),
            inset,
            anchor: Cell::new(None),
            selection: RefCell::new(0..0),
            found: RefCell::new(None),
            reveal: Cell::new(None),
        });
        let frame = NSRect::new(NSPoint::ZERO, viewport);
        // SAFETY: initialized ivars, designated NSView initializer.
        let document: Retained<ClipReadingDocument> =
            unsafe { msg_send![super(this), initWithFrame: frame] };
        view.setDocumentView(Some(&document));

        let measurement = PageLayout::new(mtm, width);
        let weak = Weak::new(&*document);
        let update = RcBlock::new(move |timer: NonNull<NSTimer>| {
            // SAFETY: the main run loop passes its live timer to this block.
            let timer = unsafe { timer.as_ref() };
            let Some(document) = weak.load() else {
                timer.invalidate();
                return;
            };
            let doc = document.ivars();
            let mut idx = doc.index.borrow_mut();
            let first_new = idx.pages.len();
            if idx.measure_batch(&doc.text, table, &measurement, &doc.attrs) {
                timer.invalidate();
            }
            let mut visible = document.visibleRect();
            visible.origin.x -= inset;
            visible.origin.y -= inset;
            let needs_display = idx.pages[first_new..].iter().any(|page| {
                page.y < visible.max().y
                    && page.x < visible.max().x
                    && page.x + page.width > visible.origin.x
            });
            let mut size = viewport;
            if table {
                size.width = size.width.max(idx.width + 2.0 * inset);
            }
            size.height = size.height.max(idx.height + 2.0 * inset);
            drop(idx);
            let old = document.frame().size;
            if old != size {
                document.setFrameSize(size);
            }
            document.reveal_match();
            if needs_display {
                document.setNeedsDisplayInRect(document.visibleRect());
            }
        });
        // SAFETY: only the main run loop invokes this block, which has a
        // zeroing weak reference and never retains the document or its text.
        unsafe {
            let timer = NSTimer::timerWithTimeInterval_repeats_block(1.0 / 60.0, true, &update);
            NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
            timer.fire();
        }
        Self { view, document }
    }

    pub(super) fn show_match(&self, range: Option<Range<usize>>) {
        self.document
            .ivars()
            .reveal
            .set(range.as_ref().map(|range| range.start));
        self.document.ivars().found.replace(range);
        self.document.reveal_match();
        self.document
            .setNeedsDisplayInRect(self.document.visibleRect());
    }

    pub(super) fn select_all(&self) {
        self.document.ivars().anchor.set(Some(0));
        self.document.select_to(self.document.ivars().text.len());
    }

    pub(super) fn selected_text(&self) -> Option<String> {
        let doc = self.document.ivars();
        let range = doc.selection.borrow().clone();
        (!range.is_empty()).then(|| doc.text[range].to_owned())
    }

    pub(super) fn cancel_selection(&self) -> bool {
        let doc = self.document.ivars();
        if doc.selection.borrow().is_empty() {
            return false;
        }
        doc.selection.replace(0..0);
        doc.anchor.set(None);
        self.document
            .setNeedsDisplayInRect(self.document.visibleRect());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distant_columns_and_following_rows_are_reachable() {
        let mut index = Index::default();
        for i in 0..=1_000 {
            index.pages.push(Page {
                bytes: i..i + 1,
                next: i + 1,
                x: (i % 1_000) as f64 * 500.0,
                y: (i / 1_000) as f64 * 20.0,
                width: 500.0,
                height: 20.0,
            });
        }
        let viewport = NSSize::new(400.0, 20.0);
        let last = index.visible(NSRect::new(NSPoint::new(499_600.0, 0.0), viewport));
        assert_eq!(last[0].bytes, 999..1_000);
        let next = index.visible(NSRect::new(NSPoint::new(0.0, 20.0), viewport));
        assert_eq!(next[0].bytes, 1_000..1_001);
    }

    #[test]
    fn wide_row_continues_without_splitting_unicode_or_crlf() {
        let row = format!(
            "{}中\t{}\r\nnext",
            "x".repeat(PAGE_BYTES - 1),
            "a".repeat(PAGE_BYTES - 5)
        );
        let first = page_prefix(&row, false, true);
        assert_eq!(first.len(), PAGE_BYTES - 1);
        let tail = &row[first.len()..];
        let second = page_prefix(tail, true, true);
        assert!(second.starts_with("中\t"));
        assert_eq!(&tail[second.len()..], "\r\nnext");
        assert_eq!(page_prefix(&tail[second.len()..], true, true), "\r\n");
    }

    #[test]
    fn byte_and_utf16_positions_preserve_original_selection() {
        let text = "a😀e\u{301}\r\n中";
        let end = text.find('\r').unwrap();
        assert_eq!(utf16_range(text, 1..end), NSRange::new(1, 4));
        assert_eq!(byte_at_utf16(text, 2), 1);
        assert_eq!(byte_at_utf16(text, 5), end);
        assert_eq!(byte_at_utf16(text, 7), end + 2);
    }

    #[test]
    fn hard_page_break_keeps_an_emoji_cluster_together() {
        let text = format!("{}👩🏽‍💻end", "x".repeat(PAGE_BYTES - 4));
        let first = page_prefix(&text, false, false);
        assert_eq!(first.len(), PAGE_BYTES - 4);
        assert_eq!(&text[first.len()..], "👩🏽‍💻end");
    }

    #[test]
    fn searches_across_the_page_break_with_original_offsets() {
        use std::sync::atomic::AtomicBool;

        let text = format!("{}AB😀\r\nCD", "x".repeat(PAGE_BYTES - 3));
        let broken_at = page_prefix(&text, false, false).len();
        let query = find::Pattern::new("ab😀\r\ncd", find::Direction::Next);
        let found = query.find(&text, None, &AtomicBool::new(false)).unwrap();
        assert!(found.contains(&broken_at));
        assert_eq!(&text[found], "AB😀\r\nCD");
    }

    #[test]
    fn leading_bom_page_break_preserves_utf16_indices() {
        let text = format!("\u{FEFF}{}", "x".repeat(PAGE_BYTES + 16));
        let first = page_prefix(&text, false, false);
        assert!(first.starts_with('\u{FEFF}'));
        assert!(first.len() <= PAGE_BYTES);
    }
}
