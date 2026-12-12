use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use block2::RcBlock;
use objc2::rc::{Retained, Weak};
use objc2::{define_class, msg_send, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSBezierPath, NSClipView, NSColor, NSEvent, NSFont, NSFontAttributeName,
    NSForegroundColorAttributeName, NSGraphicsContext, NSScrollView, NSStringDrawingOptions,
    NSStringNSExtendedStringDrawing, NSView,
};
use objc2_foundation::{
    MainThreadMarker, NSDictionary, NSPoint, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize,
    NSString, NSTimer,
};

use super::super::reading::find::{Direction, Pattern};
use super::super::strings::Strings;
use super::task::Task;
use crate::table::Table;

type Position = (usize, usize);

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Region {
    pub(super) rows: Range<usize>,
    pub(super) cols: Range<usize>,
}

impl Region {
    fn corners(first: Position, last: Position) -> Self {
        Self {
            rows: first.0.min(last.0)..first.0.max(last.0) + 1,
            cols: first.1.min(last.1)..first.1.max(last.1) + 1,
        }
    }

    fn contains(&self, (row, col): Position) -> bool {
        self.rows.contains(&row) && self.cols.contains(&col)
    }
}

#[derive(Clone, Copy)]
enum Anchor {
    Cell(Position),
    Column(usize),
    Row(usize),
    All,
}

impl Anchor {
    fn region(self, to: Position, rows: usize, cols: usize) -> Region {
        match self {
            Self::Cell(from) => Region::corners(from, to),
            Self::Column(col) => Region::corners((0, col), (rows - 1, to.1)),
            Self::Row(row) => Region::corners((row, 0), (to.0, cols - 1)),
            Self::All => Region::corners((0, 0), (rows - 1, cols - 1)),
        }
    }
}

pub(super) struct GridView {
    pub(super) view: Retained<NSScrollView>,
    document: Retained<ClipTableDocument>,
}

#[derive(Clone)]
pub(super) struct Source {
    pub(super) text: Arc<String>,
    pub(super) table: Arc<Table>,
}

impl Source {
    pub(super) fn find_cell(
        &self,
        query: &str,
        direction: Direction,
        current: Option<Position>,
        cancelled: &AtomicBool,
    ) -> Option<Position> {
        let pattern = Pattern::new(query, Direction::Next);
        let serialized = Pattern::new(&query.replace('"', "\"\""), Direction::Next);
        if !serialized.matches(&self.text, cancelled) {
            return None;
        }
        let cols = self.table.cols();
        let count = self.table.rows() * cols;
        let start = current.map(|(row, col)| row * cols + col);
        let order = match (direction, start) {
            (Direction::Next, None) => 0,
            (Direction::Previous, None) => count - 1,
            (Direction::Next, Some(index)) => (index + 1) % count,
            (Direction::Previous, Some(index)) => (index + count - 1) % count,
        };
        let mut row_candidate = None;
        for step in 0..count {
            if cancelled.load(Ordering::Relaxed) {
                return None;
            }
            let index = match direction {
                Direction::Next => (order + step) % count,
                Direction::Previous => (order + count - step) % count,
            };
            let position = (index / cols, index % cols);
            if row_candidate.is_none_or(|(row, _)| row != position.0) {
                let row = position.0;
                // The table index is sparse. Check one serialized row before
                // resolving individual values from that row's checkpoint.
                let may_match = self
                    .table
                    .export(&self.text, row..row + 1, 0..cols, false)
                    .is_none_or(|raw| serialized.matches(&raw, cancelled));
                row_candidate = Some((row, may_match));
            }
            if row_candidate.is_some_and(|(_, may_match)| !may_match) {
                continue;
            }
            let value = self.table.cell(&self.text, position.0, position.1);
            if pattern.matches(&value, cancelled) {
                return Some(position);
            }
        }
        None
    }
}

struct CellFrame {
    area: Region,
    labels: Vec<String>,
}

impl CellFrame {
    fn new(source: &Source, area: Region, cancelled: &AtomicBool) -> Self {
        let mut labels = Vec::with_capacity(area.rows.len() * area.cols.len());
        for row in area.rows.clone() {
            for col in area.cols.clone() {
                if cancelled.load(Ordering::Relaxed) {
                    return Self { area, labels };
                }
                let value = source.table.cell(&source.text, row, col);
                // A single cell may contain most of the source document.
                let end = value.floor_char_boundary(1024);
                let text = &value[..end];
                let first_line = text.split(['\r', '\n']).next().unwrap_or_default();
                let mut label = first_line.to_string();
                if first_line.len() < value.len() {
                    label.push('…');
                }
                labels.push(label);
            }
        }
        Self { area, labels }
    }

    fn label(&self, (row, col): Position) -> Option<&str> {
        if !self.area.contains((row, col)) {
            return None;
        }
        let offset =
            (row - self.area.rows.start) * self.area.cols.len() + col - self.area.cols.start;
        self.labels.get(offset).map(String::as_str)
    }
}

struct GridIvars {
    source: Source,
    cell: NSSize,
    gutter: f64,
    font: Retained<NSFont>,
    selection: RefCell<Option<Region>>,
    found: Cell<Option<Position>>,
    anchor: Cell<Option<Anchor>>,
    cached: RefCell<Option<CellFrame>>,
    pending: RefCell<Option<Task<CellFrame>>>,
    polling: Cell<bool>,
}

define_class!(
    #[unsafe(super = NSScrollView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    struct ClipGridScrollView;

    impl ClipGridScrollView {
        #[unsafe(method(reflectScrolledClipView:))]
        fn reflect_scroll(&self, clip: &NSClipView) {
            let _: () = unsafe { msg_send![super(self), reflectScrolledClipView: clip] };
            if let Some(document) = self.documentView() {
                document.setNeedsDisplayInRect(document.visibleRect());
            }
        }
    }
);

define_class!(
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = GridIvars]
    struct ClipTableDocument;

    impl ClipTableDocument {
        #[unsafe(method(isFlipped))]
        fn flipped(&self) -> bool { true }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool { true }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            super::end_find_on_click(self);
            let grid = self.ivars();
            let point = self.convertPoint_fromView(event.locationInWindow(), None);
            let visible = self.visibleRect();
            let position = self.position(point);
            let anchor = match (point.y < visible.origin.y + grid.cell.height, point.x < visible.origin.x + grid.gutter) {
                (true, true) => Anchor::All,
                (true, false) => Anchor::Column(position.1),
                (false, true) => Anchor::Row(position.0),
                (false, false) => Anchor::Cell(position),
            };
            grid.anchor.set(Some(anchor));
            self.select_to(position);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.autoscroll(event);
            let point = self.convertPoint_fromView(event.locationInWindow(), None);
            self.select_to(self.position(point));
        }

        #[unsafe(method(drawRect:))]
        fn draw_grid(&self, _dirty: NSRect) {
            let grid = self.ivars();
            let visible = self.visibleRect();
            let start = self.position(NSPoint::new(
                visible.origin.x + grid.gutter,
                visible.origin.y + grid.cell.height,
            ));
            let end = self.position(visible.max());
            let area = Region::corners(start, end);
            self.request_labels(&area);

            let selected = grid.selection.borrow();
            let cached = grid.cached.borrow();
            let foreground = NSColor::labelColor();
            let background = NSColor::textBackgroundColor();
            let header = NSColor::controlBackgroundColor();
            let divider = NSColor::separatorColor();
            let finding = NSColor::findHighlightColor();
            let selection = NSColor::selectedTextBackgroundColor();
            let attributes = |color: &NSColor| unsafe {
                Attributes::from_slices(
                    &[NSFontAttributeName, NSForegroundColorAttributeName],
                    &[&grid.font, color],
                )
            };
            let attrs = attributes(&foreground);
            let match_attrs = attributes(&NSColor::blackColor());
            let selection_attrs = attributes(&NSColor::selectedTextColor());
            let body = NSRect::new(
                NSPoint::new(visible.origin.x + grid.gutter, visible.origin.y + grid.cell.height),
                NSSize::new(visible.size.width - grid.gutter, visible.size.height - grid.cell.height),
            );

            NSGraphicsContext::saveGraphicsState_class();
            NSBezierPath::clipRect(body);
            for row in area.rows.clone() {
                for col in area.cols.clone() {
                    let position = (row, col);
                    let rect = self.cell_rect(position);
                    let (color, label_attrs) = if grid.found.get() == Some(position) {
                        (&finding,&match_attrs)
                    } else if selected.as_ref().is_some_and(|region| region.contains(position)) {
                        (&selection,&selection_attrs)
                    } else {
                        (&background,&attrs)
                    };
                    color.setFill();
                    NSBezierPath::fillRect(rect);
                    let label = cached.as_ref().and_then(|frame| frame.label(position));
                    if let Some(label) = label {
                        draw_label(label, rect, label_attrs);
                    }
                    draw_dividers(rect, &divider);
                }
            }
            NSGraphicsContext::restoreGraphicsState_class();

            for row in area.rows {
                let rect = NSRect::new(
                    NSPoint::new(visible.origin.x, self.cell_rect((row, 0)).origin.y),
                    NSSize::new(grid.gutter, grid.cell.height),
                );
                let color = if selected.as_ref().is_some_and(|region| region.rows.contains(&row)) {
                    &selection
                } else {
                    &header
                };
                color.setFill();
                NSBezierPath::fillRect(rect);
                draw_label(&(row + 1).to_string(), rect, &attrs);
                draw_dividers(rect, &divider);
            }
            for col in area.cols {
                let rect = NSRect::new(
                    NSPoint::new(self.cell_rect((0, col)).origin.x, visible.origin.y),
                    grid.cell,
                );
                let color = if selected.as_ref().is_some_and(|region| region.cols.contains(&col)) {
                    &selection
                } else {
                    &header
                };
                color.setFill();
                NSBezierPath::fillRect(rect);
                draw_label(&column_name(col), rect, &attrs);
                draw_dividers(rect, &divider);
            }
            let corner = NSRect::new(visible.origin, NSSize::new(grid.gutter, grid.cell.height));
            header.setFill();
            NSBezierPath::fillRect(corner);
            draw_dividers(corner, &divider);
        }
    }
);

impl ClipTableDocument {
    fn position(&self, point: NSPoint) -> Position {
        let grid = self.ivars();
        (
            (((point.y - grid.cell.height) / grid.cell.height) as usize)
                .min(grid.source.table.rows() - 1),
            (((point.x - grid.gutter) / grid.cell.width) as usize)
                .min(grid.source.table.cols() - 1),
        )
    }

    fn cell_rect(&self, (row, col): Position) -> NSRect {
        let grid = self.ivars();
        NSRect::new(
            NSPoint::new(
                grid.gutter + col as f64 * grid.cell.width,
                (row + 1) as f64 * grid.cell.height,
            ),
            grid.cell,
        )
    }

    fn select_to(&self, to: Position) {
        let grid = self.ivars();
        if let Some(anchor) = grid.anchor.get() {
            grid.selection.replace(Some(anchor.region(
                to,
                grid.source.table.rows(),
                grid.source.table.cols(),
            )));
            self.setNeedsDisplayInRect(self.visibleRect());
        }
    }

    fn request_labels(&self, area: &Region) {
        let grid = self.ivars();
        let covers = |candidate: &Region| {
            candidate.contains((area.rows.start, area.cols.start))
                && candidate.contains((area.rows.end - 1, area.cols.end - 1))
        };
        if grid
            .cached
            .borrow()
            .as_ref()
            .is_some_and(|frame| covers(&frame.area))
            || grid.pending.borrow().as_ref().is_some()
        {
            return;
        }
        let area = Region {
            rows: area.rows.start.saturating_sub(area.rows.len())
                ..(area.rows.end + area.rows.len()).min(grid.source.table.rows()),
            cols: area.cols.clone(),
        };
        let source = grid.source.clone();
        grid.pending.replace(Some(Task::start(move |cancelled| {
            CellFrame::new(&source, area, cancelled)
        })));
        if grid.polling.replace(true) {
            return;
        }
        let weak = Weak::new(self);
        let update = RcBlock::new(move |timer: NonNull<NSTimer>| {
            let timer = unsafe { timer.as_ref() };
            let Some(document) = weak.load() else {
                timer.invalidate();
                return;
            };
            let grid = document.ivars();
            let frame = grid.pending.borrow().as_ref().and_then(Task::poll);
            if let Some(frame) = frame {
                grid.pending.take();
                grid.cached.replace(Some(frame));
                grid.polling.set(false);
                document.setNeedsDisplayInRect(document.visibleRect());
                timer.invalidate();
            }
        });
        unsafe {
            let timer = NSTimer::timerWithTimeInterval_repeats_block(1.0 / 30.0, true, &update);
            NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
        }
    }
}

impl GridView {
    pub(super) fn new(
        mtm: MainThreadMarker,
        frame: NSRect,
        source: Source,
        scale: f64,
        strings: Strings,
    ) -> Self {
        let this = ClipGridScrollView::alloc(mtm).set_ivars(());
        let view: Retained<ClipGridScrollView> =
            unsafe { msg_send![super(this), initWithFrame: frame] };
        view.setHasVerticalScroller(true);
        view.setHasHorizontalScroller(true);
        view.setBackgroundColor(&NSColor::textBackgroundColor());
        #[allow(deprecated)]
        view.contentView().setCopiesOnScroll(false);
        let cell = NSSize::new((132.0 * scale).round(), (26.0 * scale).round());
        let gutter = (66.0 * scale).round();
        let room = view.contentSize();
        let size = NSSize::new(
            (gutter + source.table.cols() as f64 * cell.width).max(room.width),
            ((source.table.rows() + 1) as f64 * cell.height).max(room.height),
        );
        let this = ClipTableDocument::alloc(mtm).set_ivars(GridIvars {
            source,
            cell,
            gutter,
            font: NSFont::systemFontOfSize(13.0 * scale),
            selection: RefCell::new(None),
            found: Cell::new(None),
            anchor: Cell::new(None),
            cached: RefCell::new(None),
            pending: RefCell::new(None),
            polling: Cell::new(false),
        });
        let frame = NSRect::new(NSPoint::ZERO, size);
        let document: Retained<ClipTableDocument> =
            unsafe { msg_send![super(this), initWithFrame: frame] };
        document.setAccessibilityLabel(Some(&NSString::from_str(
            strings.t("结构化表格预览", "Structured table preview"),
        )));
        document.setAccessibilityHelp(Some(&NSString::from_str(strings.t(
            "拖动选取单元格，点击列标选取整列。",
            "Drag to select cells. Click a column header to select the whole column.",
        ))));
        view.setDocumentView(Some(&document));
        Self {
            view: view.into_super(),
            document,
        }
    }

    pub(super) fn region(&self) -> Option<Region> {
        self.document.ivars().selection.borrow().clone()
    }

    pub(super) fn select_all(&self) {
        self.document.ivars().anchor.set(Some(Anchor::All));
        self.document.select_to((0, 0));
    }

    pub(super) fn cancel_selection(&self) -> bool {
        let grid = self.document.ivars();
        if grid.selection.take().is_none() {
            return false;
        }
        grid.anchor.set(None);
        self.document
            .setNeedsDisplayInRect(self.document.visibleRect());
        true
    }

    pub(super) fn show_match(&self, position: Option<Position>) {
        let grid = self.document.ivars();
        grid.found.set(position);
        if let Some(position) = position {
            let mut rect = self.document.cell_rect(position);
            rect.origin.x -= grid.gutter;
            rect.origin.y -= grid.cell.height;
            rect.size.width += grid.gutter;
            rect.size.height += grid.cell.height;
            self.document.scrollRectToVisible(rect);
        }
        self.document
            .setNeedsDisplayInRect(self.document.visibleRect());
    }
}

type Attributes = NSDictionary<objc2_foundation::NSAttributedStringKey, objc2::runtime::AnyObject>;

fn draw_label(text: &str, rect: NSRect, attrs: &Attributes) {
    let rect = NSRect::new(
        NSPoint::new(rect.origin.x + 6.0, rect.origin.y + 4.0),
        NSSize::new(
            (rect.size.width - 12.0).max(0.0),
            (rect.size.height - 4.0).max(0.0),
        ),
    );
    unsafe {
        NSString::from_str(text).drawWithRect_options_attributes_context(
            rect,
            NSStringDrawingOptions::UsesLineFragmentOrigin
                | NSStringDrawingOptions::TruncatesLastVisibleLine,
            Some(attrs),
            None,
        );
    }
}

fn draw_dividers(rect: NSRect, color: &NSColor) {
    color.setFill();
    NSBezierPath::fillRect(NSRect::new(
        NSPoint::new(rect.max().x - 1.0, rect.origin.y),
        NSSize::new(1.0, rect.size.height),
    ));
    NSBezierPath::fillRect(NSRect::new(
        NSPoint::new(rect.origin.x, rect.max().y - 1.0),
        NSSize::new(rect.size.width, 1.0),
    ));
}

pub(super) fn column_name(mut column: usize) -> String {
    let mut reversed = Vec::new();
    loop {
        reversed.push(char::from(b'A' + (column % 26) as u8));
        if column < 26 {
            return reversed.into_iter().rev().collect();
        }
        column = column / 26 - 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_drag_and_entire_column_produce_normalized_ranges() {
        let region = Anchor::Cell((5, 7)).region((2, 3), 12, 30);
        assert_eq!(region.rows, 2..6);
        assert_eq!(region.cols, 3..8);
        let column = Anchor::Column(26).region((3, 26), 12, 30);
        assert_eq!(column.rows, 0..12);
        assert_eq!(column.cols, 26..27);
        assert_eq!(column_name(25), "Z");
        assert_eq!(column_name(26), "AA");
    }

    #[test]
    fn finds_multiline_quoted_cells_and_wraps_in_cell_order() {
        let text = Arc::new(String::from("head\t\"ONE\n😀\"\r\n\"one\n😀\"\tlast"));
        let table = Arc::new(Table::parse(&text).unwrap());
        let source = Source { text, table };
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            source.find_cell("one\n😀", Direction::Next, None, &cancelled),
            Some((0, 1))
        );
        assert_eq!(
            source.find_cell("one\n😀", Direction::Next, Some((0, 1)), &cancelled),
            Some((1, 0))
        );
        assert_eq!(
            source.find_cell("one\n😀", Direction::Previous, Some((0, 1)), &cancelled),
            Some((1, 0))
        );
    }

    #[test]
    fn finds_escaped_quote_without_matching_across_cells() {
        let text = Arc::new(String::from("before\t\"x\"\"y\"\r\none\ttwo"));
        let table = Arc::new(Table::parse(&text).unwrap());
        let source = Source { text, table };
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            source.find_cell("x\"y", Direction::Next, None, &cancelled),
            Some((0, 1))
        );
        assert_eq!(
            source.find_cell("one\ttwo", Direction::Next, None, &cancelled),
            None
        );
    }
}
