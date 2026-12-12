//! A flipped document view with a sparse, progressively measured page index.
//! Only visible pages become native strings on the main thread. In particular,
//! neither a single enormous paragraph nor a wide TSV row is a layout unit.

use std::ops::Range;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use block2::RcBlock;
use objc2::rc::{autoreleasepool, Retained, Weak};
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSColor, NSFont, NSFontAttributeName, NSForegroundColorAttributeName, NSMutableParagraphStyle,
    NSParagraphStyleAttributeName, NSScrollView, NSStringDrawingOptions,
    NSStringNSExtendedStringDrawing, NSTextAlignment, NSView,
};
use objc2_foundation::{
    MainThreadMarker, NSAttributedStringKey, NSDictionary, NSPoint, NSRect, NSRunLoop,
    NSRunLoopCommonModes, NSSize, NSString, NSTimer,
};

pub(crate) fn decode_text(rep: clipmini::Representation) -> Arc<String> {
    Arc::new(clipmini::model::decode_plain_text(rep))
}

pub(super) struct ReadingView {
    pub(super) view: Retained<NSScrollView>,
}

const PAGE_BYTES: usize = 2048;
const UNCONSTRAINED: f64 = 1_000_000.0;
const OPTIONS: NSStringDrawingOptions = NSStringDrawingOptions::UsesLineFragmentOrigin;
type Attributes = NSDictionary<NSAttributedStringKey, AnyObject>;

fn attributes(table: bool, scale: f64) -> Retained<Attributes> {
    let font = if table {
        NSFont::monospacedSystemFontOfSize_weight(14.0 * scale, 0.0)
    } else {
        NSFont::systemFontOfSize(16.0 * scale)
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
    page
}

#[derive(Clone)]
struct Page {
    bytes: Range<usize>,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[derive(Default)]
struct Index {
    pages: Vec<Page>,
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
}

fn measure(text: &str, index: &Arc<Mutex<Index>>, table: bool, scale: f64, width: f64) {
    let attrs = attributes(table, scale);
    let mut start = 0;
    let mut x = 0.0;
    let mut y = 0.0;
    while start < text.len() && Arc::strong_count(index) > 1 {
        let chunk = page_prefix(&text[start..], x > 0.0, table);
        let end = start + chunk.len();
        // The next page already starts on a new line. AppKit would count the
        // final separator as an additional empty line on this page as well.
        let body = chunk
            .strip_suffix("\r\n")
            .or_else(|| chunk.strip_suffix(['\r', '\n']))
            .unwrap_or(chunk);
        // Keep the native typesetter and temporary strings local to one page.
        // SAFETY: attributes() supplies only supported text drawing attributes.
        let size = autoreleasepool(|_| unsafe {
            NSString::from_str(if body.is_empty() { " " } else { body })
                .boundingRectWithSize_options_attributes_context(
                    NSSize::new(width, UNCONSTRAINED),
                    OPTIONS,
                    Some(&attrs),
                    None,
                )
                .size
        });
        let page = Page {
            bytes: start..start + body.len(),
            x,
            y,
            width: size.width.ceil().max(1.0),
            height: size.height.ceil().max(1.0),
        };
        let mut idx = index.lock().unwrap();
        idx.height = idx.height.max(y + page.height);
        idx.width = idx.width.max(x + page.width);
        if table && !chunk.ends_with(['\r', '\n']) {
            x += page.width;
        } else {
            x = 0.0;
            y = idx.height;
        }
        idx.pages.push(page);
        start = end;
    }
}

struct DocumentIvars {
    text: Arc<String>,
    index: Arc<Mutex<Index>>,
    attrs: Retained<Attributes>,
    width: f64,
    inset: f64,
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

        #[unsafe(method(drawRect:))]
        fn draw_pages(&self, _dirty: NSRect) {
            let doc = self.ivars();
            let mut rect = self.visibleRect();
            rect.origin.x -= doc.inset;
            rect.origin.y -= doc.inset;
            let pages = doc.index.lock().unwrap().visible(rect);
            for page in pages {
                let origin = NSPoint::new(page.x + doc.inset, page.y + doc.inset);
                let size = NSSize::new(doc.width, page.height);
                // SAFETY: same attributes, width and options used in measure().
                unsafe {
                    NSString::from_str(&doc.text[page.bytes]).drawWithRect_options_attributes_context(
                        NSRect::new(origin, size), OPTIONS, Some(&doc.attrs), None,
                    );
                }
            }
        }
    }
);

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
        let index = Arc::new(Mutex::new(Index::default()));
        let this = ClipReadingDocument::alloc(mtm).set_ivars(DocumentIvars {
            text: text.clone(),
            index: index.clone(),
            attrs: attributes(table, scale),
            width,
            inset,
        });
        let frame = NSRect::new(NSPoint::ZERO, viewport);
        // SAFETY: initialized ivars, designated NSView initializer.
        let document: Retained<ClipReadingDocument> =
            unsafe { msg_send![super(this), initWithFrame: frame] };
        view.setDocumentView(Some(&document));

        // Just two index owners. Closing the view cancels measurement at the
        // next page; worker exit stops the timer after one final size update.
        std::thread::spawn(move || {
            autoreleasepool(|_| measure(&text, &index, table, scale, width));
        });
        let weak = Weak::new(&*document);
        let update = RcBlock::new(move |timer: NonNull<NSTimer>| {
            // SAFETY: the main run loop passes its live timer to this block.
            let timer = unsafe { timer.as_ref() };
            let Some(document) = weak.load() else {
                timer.invalidate();
                return;
            };
            let index = &document.ivars().index;
            if Arc::strong_count(index) == 1 {
                timer.invalidate();
            }
            let idx = index.lock().unwrap();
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
            // Do not re-typeset the first screen on every timer tick while
            // the background thread measures the rest of a large document.
            let visible = document.visibleRect();
            if visible.origin.y + visible.size.height >= old.height - inset
                || (table && visible.origin.x + visible.size.width >= old.width - inset)
            {
                document.setNeedsDisplayInRect(visible);
            }
        });
        // SAFETY: only the main run loop invokes this block, which has a
        // zeroing weak reference and never retains the document or its text.
        unsafe {
            let timer = NSTimer::timerWithTimeInterval_repeats_block(1.0 / 30.0, true, &update);
            NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
        }
        Self { view }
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
}
