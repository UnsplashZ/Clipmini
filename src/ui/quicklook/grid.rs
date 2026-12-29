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
use super::task::{Lane, Task};
use crate::ui::font;
use clipmini::table::Table;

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

    fn covers(&self, area: &Region) -> bool {
        self.rows.start <= area.rows.start
            && self.rows.end >= area.rows.end
            && self.cols.start <= area.cols.start
            && self.cols.end >= area.cols.end
    }

    fn with_column_margin(&self, margin: usize, cols: usize) -> Self {
        Self {
            rows: self.rows.clone(),
            cols: self.cols.start.saturating_sub(margin)..(self.cols.end + margin).min(cols),
        }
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
        let rows = self.table.rows();
        let cols = self.table.cols();
        let end = rows * cols;
        let offset = current.map(|(row, col)| row * cols + col);
        let sections = match direction {
            Direction::Next => {
                let start = offset.map_or(0, |index| index + 1);
                [start..end, 0..start]
            }
            Direction::Previous => {
                let start = offset.unwrap_or(end);
                [0..start, start..end]
            }
        };
        for section in sections.into_iter().filter(|range| !range.is_empty()) {
            let mut found = None;
            let mut scan = |cells| {
                self.visit_matches(cells, &pattern, cancelled, |position| {
                    found = Some(position);
                    (direction == Direction::Previous).then_some(())
                });
                found.is_some() || cancelled.load(Ordering::Relaxed)
            };
            match direction {
                Direction::Next => {
                    scan(section);
                }
                Direction::Previous => {
                    // Align reverse blocks to row checkpoints. The parser streams
                    // forwards, so keep the last match in each block.
                    const BLOCK_ROWS: usize = 64;
                    let block_size = BLOCK_ROWS * cols;
                    let mut end = section.end;
                    while end > section.start {
                        let start = ((end - 1) / block_size * block_size).max(section.start);
                        if scan(start..end) {
                            break;
                        }
                        end = start;
                    }
                }
            }
            if cancelled.load(Ordering::Relaxed) {
                return None;
            }
            if found.is_some() {
                return found;
            }
        }
        None
    }

    pub(super) fn first_match(
        &self,
        query: &str,
        direction: Direction,
        cancelled: &AtomicBool,
    ) -> Option<(Position, usize)> {
        let pattern = Pattern::new(query, Direction::Next);
        let mut found = None;
        let mut total = 0;
        let cells = 0..self.table.rows() * self.table.cols();
        self.visit_matches(cells, &pattern, cancelled, |position| {
            if found.is_none() || direction == Direction::Previous {
                found = Some(position);
            }
            total += 1;
            Some(())
        });
        if cancelled.load(Ordering::Relaxed) {
            None
        } else {
            found.map(|pos| (pos, total))
        }
    }

    fn visit_matches(
        &self,
        cells: Range<usize>,
        pattern: &Pattern,
        cancelled: &AtomicBool,
        mut visit: impl FnMut(Position) -> Option<()>,
    ) {
        let cols = self.table.cols();
        let rows = cells.start / cols..cells.end.div_ceil(cols);
        self.table
            .visit_range(&self.text, rows, 0..cols, |row, col, value| {
                let index = row * cols + col;
                if cancelled.load(Ordering::Relaxed) || index >= cells.end {
                    return None;
                }
                if index >= cells.start && pattern.matches(&value, cancelled) {
                    visit((row, col))?;
                }
                Some(())
            });
    }
}

struct RawCellFrame {
    area: Region,
    labels: Vec<String>,
}

impl RawCellFrame {
    fn new(source: &Source, area: Region, cancelled: &AtomicBool) -> Self {
        let mut labels = Vec::with_capacity(area.rows.len() * area.cols.len());
        // A single cell may contain most of the source document.
        source.table.visit_range_prefix(
            &source.text,
            area.rows.clone(),
            area.cols.clone(),
            1024,
            |_, _, prefix, truncated| {
                if cancelled.load(Ordering::Relaxed) {
                    return None;
                }
                let mut label =
                    String::with_capacity(prefix.len() + usize::from(truncated) * '…'.len_utf8());
                label.push_str(prefix);
                if truncated {
                    label.push('…');
                }
                labels.push(label);
                Some(())
            },
        );
        Self { area, labels }
    }
}

struct CellFrame {
    area: Region,
    labels: Vec<Retained<NSString>>,
}

impl CellFrame {
    fn from_raw(raw: RawCellFrame) -> Self {
        Self {
            area: raw.area,
            labels: raw
                .labels
                .iter()
                .map(|label| NSString::from_str(label))
                .collect(),
        }
    }

    #[cfg(test)]
    fn new(source: &Source, area: Region, cancelled: &AtomicBool) -> Self {
        Self::from_raw(RawCellFrame::new(source, area, cancelled))
    }

    fn label(&self, (row, col): Position) -> Option<&NSString> {
        if !self.area.contains((row, col)) {
            return None;
        }
        let offset =
            (row - self.area.rows.start) * self.area.cols.len() + col - self.area.cols.start;
        self.labels.get(offset).map(|s| &**s)
    }
}

struct PendingFrame {
    area: Region,
    task: Task<RawCellFrame>,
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
    pending: RefCell<Option<PendingFrame>>,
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
            let last = self.cell_rect((grid.source.table.rows() - 1, grid.source.table.cols() - 1)).max();
            if point.x >= last.x || point.y >= last.y || point.x < 0.0 || point.y < 0.0 {
                self.clear_selection();
                return;
            }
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
            let area = self.visible_area(visible);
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
                        draw_ns_label(label, rect, label_attrs);
                    }
                }
            }
            divider.setFill();
            for row in area.rows.clone() {
                let y = self.cell_rect((row, 0)).max().y - 1.0;
                NSBezierPath::fillRect(NSRect::new(
                    NSPoint::new(body.origin.x, y),
                    NSSize::new(body.size.width, 1.0),
                ));
            }
            for col in area.cols.clone() {
                let x = self.cell_rect((0, col)).max().x - 1.0;
                NSBezierPath::fillRect(NSRect::new(
                    NSPoint::new(x, body.origin.y),
                    NSSize::new(1.0, body.size.height),
                ));
            }
            NSGraphicsContext::restoreGraphicsState_class();

            for row in area.rows {
                let rect = NSRect::new(
                    NSPoint::new(visible.origin.x, self.cell_rect((row, 0)).origin.y),
                    NSSize::new(grid.gutter, grid.cell.height),
                );
                let (color, label_attrs) = if selected.as_ref().is_some_and(|region| region.rows.contains(&row)) {
                    (&selection, &selection_attrs)
                } else {
                    (&header, &attrs)
                };
                color.setFill();
                NSBezierPath::fillRect(rect);
                draw_label(&(row + 1).to_string(), rect, label_attrs);
                draw_dividers(rect, &divider);
            }
            for col in area.cols {
                let rect = NSRect::new(
                    NSPoint::new(self.cell_rect((0, col)).origin.x, visible.origin.y),
                    grid.cell,
                );
                let (color, label_attrs) = if selected.as_ref().is_some_and(|region| region.cols.contains(&col)) {
                    (&selection, &selection_attrs)
                } else {
                    (&header, &attrs)
                };
                color.setFill();
                NSBezierPath::fillRect(rect);
                draw_label(&column_name(col), rect, label_attrs);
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
    fn visible_area(&self, visible: NSRect) -> Region {
        let grid = self.ivars();
        let start = self.position(NSPoint::new(
            visible.origin.x + grid.gutter,
            visible.origin.y + grid.cell.height,
        ));
        let end = self.position(visible.max());
        Region::corners(start, end)
    }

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

    fn clear_selection(&self) -> bool {
        let grid = self.ivars();
        if grid.selection.take().is_none() {
            return false;
        }
        grid.anchor.set(None);
        self.setNeedsDisplayInRect(self.visibleRect());
        true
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
        let cols = grid.source.table.cols();
        // Allow one step within the two-column buffer before scheduling a refill.
        let needed = area.with_column_margin(1, cols);
        if grid
            .cached
            .borrow()
            .as_ref()
            .is_some_and(|frame| frame.area.covers(&needed))
        {
            grid.pending.take();
            return;
        }
        if grid
            .pending
            .borrow()
            .as_ref()
            .is_some_and(|request| request.area.covers(area))
        {
            return;
        }
        // Dropping the task cancels it and discards any queued result.
        grid.pending.take();
        let mut buffered = area.with_column_margin(2, cols);
        buffered.rows = area.rows.start.saturating_sub(area.rows.len())
            ..(area.rows.end + area.rows.len()).min(grid.source.table.rows());
        let source = grid.source.clone();
        grid.pending.replace(Some(PendingFrame {
            area: buffered.clone(),
            task: Task::start(Lane::Labels, move |cancelled| {
                RawCellFrame::new(&source, buffered, cancelled)
            }),
        }));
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
            if let Some(request) = grid.pending.take() {
                let Some(result) = request.task.poll() else {
                    grid.pending.replace(Some(request));
                    return;
                };
                grid.polling.set(false);
                timer.invalidate();
                match result {
                    Ok(frame) => {
                        grid.cached.replace(Some(CellFrame::from_raw(frame)));
                        document.setNeedsDisplayInRect(document.visibleRect());
                    }
                    Err(_) => {
                        let visible = document.visibleRect();
                        let area = document.visible_area(visible);
                        let covered = grid
                            .cached
                            .borrow()
                            .as_ref()
                            .is_some_and(|frame| frame.area.covers(&area));
                        if !covered {
                            document.setNeedsDisplayInRect(visible);
                        }
                    }
                }
                return;
            }
            grid.polling.set(false);
            timer.invalidate();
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
            font: font::regular(13.0 * scale),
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
        self.document.clear_selection()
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

fn draw_ns_label(text: &NSString, rect: NSRect, attrs: &Attributes) {
    let rect = NSRect::new(
        NSPoint::new(rect.origin.x + 6.0, rect.origin.y + 4.0),
        NSSize::new(
            (rect.size.width - 12.0).max(0.0),
            (rect.size.height - 4.0).max(0.0),
        ),
    );
    unsafe {
        text.drawWithRect_options_attributes_context(
            rect,
            NSStringDrawingOptions::UsesLineFragmentOrigin
                | NSStringDrawingOptions::TruncatesLastVisibleLine,
            Some(attrs),
            None,
        );
    }
}

fn draw_label(text: &str, rect: NSRect, attrs: &Attributes) {
    draw_ns_label(&NSString::from_str(text), rect, attrs);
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

    fn wide_source() -> Source {
        let mut rows = Vec::new();
        for row in 0..66 {
            let mut fields: Vec<_> = (0..128).map(|col| format!("{row}-{col}")).collect();
            if row == 63 {
                fields[125] = "\"a\"\"b\r\nsecond line\"".into();
                fields[126] = String::new();
                fields[127] = "\"A\"\"B\"".into();
            } else if row == 64 {
                fields[124] = "\"a\"\"b\"".into();
                fields[126] = format!("{}😀", "x".repeat(1023));
            }
            rows.push(fields.join("\t"));
        }
        let text = Arc::new(rows.join("\r\n"));
        let table = Arc::new(Table::parse(&text).unwrap());
        Source { text, table }
    }

    #[test]
    fn frame_preserves_offsets_and_decodes_labels_across_checkpoints() {
        let source = wide_source();
        let area = Region::corners((63, 125), (65, 127));
        let frame = CellFrame::new(&source, area, &AtomicBool::new(false));
        assert_eq!(frame.labels.len(), 9);
        assert_eq!(
            frame.label((63, 125)).map(NSString::to_string).as_deref(),
            Some("a\"b…")
        );
        assert_eq!(
            frame.label((63, 126)).map(NSString::to_string).as_deref(),
            Some("")
        );
        assert_eq!(
            frame.label((63, 127)).map(NSString::to_string).as_deref(),
            Some("A\"B")
        );
        assert!(frame.label((64, 124)).is_none());
        assert_eq!(
            frame.label((64, 125)).map(NSString::to_string).as_deref(),
            Some("64-125")
        );
        let truncated = format!("{}…", "x".repeat(1023));
        assert_eq!(
            frame.label((64, 126)).map(NSString::to_string).as_deref(),
            Some(truncated.as_str())
        );
        assert_eq!(
            frame.label((65, 127)).map(NSString::to_string).as_deref(),
            Some("65-127")
        );
    }

    #[test]
    fn wide_search_wraps_within_rows_and_across_checkpoints() {
        let source = wide_source();
        let cancelled = AtomicBool::new(false);
        let first = (63, 125);
        let second = (63, 127);
        let last = (64, 124);
        for (current, previous, next) in [
            (first, last, second),
            (second, first, last),
            (last, second, first),
        ] {
            assert_eq!(
                source.find_cell("a\"b", Direction::Previous, Some(current), &cancelled),
                Some(previous)
            );
            assert_eq!(
                source.find_cell("a\"b", Direction::Next, Some(current), &cancelled),
                Some(next)
            );
        }
        cancelled.store(true, Ordering::Relaxed);
        assert_eq!(
            source.find_cell("a\"b", Direction::Next, None, &cancelled),
            None
        );
    }

    #[test]
    fn buffered_columns_cover_adjacent_views_and_stop_at_table_edges() {
        let area = Region::corners((1, 4), (3, 7));
        let buffered = area.with_column_margin(2, 12);
        assert_eq!(buffered.cols, 2..10);
        let left = Region::corners((1, 3), (3, 6));
        let right = Region::corners((1, 5), (3, 8));
        assert!(buffered.covers(&left.with_column_margin(1, 12)));
        assert!(buffered.covers(&right.with_column_margin(1, 12)));
        assert!(!buffered.covers(&Region::corners((1, 7), (3, 10))));
        assert!(!buffered.covers(&Region::corners((2, 4), (4, 7))));
        let edges = Region::corners((0, 1), (1, 10));
        assert_eq!(edges.with_column_margin(2, 12).cols, 0..12);
    }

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
            source.first_match("one\n😀", Direction::Previous, &cancelled),
            Some(((1, 0), 2))
        );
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
    fn navigates_matching_cells_across_blocks_and_wraps_without_recounting() {
        let text = Arc::new("a\tb\na\tc\n".repeat(75));
        let table = Arc::new(Table::parse(&text).unwrap());
        let source = Source { text, table };
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            source.first_match("b", Direction::Next, &cancelled),
            Some(((0, 1), 75))
        );
        for (current, previous, next) in [(0, 148, 2), (64, 62, 66), (148, 146, 0)] {
            let current = Some((current, 1));
            assert_eq!(
                source.find_cell("b", Direction::Previous, current, &cancelled),
                Some((previous, 1))
            );
            assert_eq!(
                source.find_cell("b", Direction::Next, current, &cancelled),
                Some((next, 1))
            );
        }
        cancelled.store(true, Ordering::Relaxed);
        assert_eq!(
            source.first_match("b", Direction::Previous, &cancelled),
            None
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
