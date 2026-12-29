//! Background-built indexes shared by quick look and its workers. All offsets
//! are absolute UTF-8 bytes. All coordinates are f64 DIPs until made local.

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::{Arc, Mutex};

pub const LINES_PER_BLOCK: usize = 64;
pub const MAX_INDEXED_MATCHES: usize = 50_000;
pub const VIRTUAL_MODE_THRESHOLD_DIP: f64 = 1_000_000.0;
pub const TEXT_LINE_HEIGHT: f64 = 20.0;
pub const TEXT_PADDING: f64 = 12.0;
pub const TEXT_FONT_SIZE: f64 = 13.0;
pub const TEXT_CELL_WIDTH: f64 = TEXT_FONT_SIZE * 1126.0 / 2048.0;
pub const TAB_SPACES: &str = "    ";
pub const GRID_CELL_WIDTH: f64 = 132.0;
pub const GRID_CELL_HEIGHT: f64 = 26.0;
pub const GRID_GUTTER: f64 = 66.0;
const LONG_LINE_BYTES: usize = 512;
const CHECKPOINT_CHARS: usize = 256;
const CANCEL_INTERVAL: usize = 16 * 1024;
const SLICE_BYTES: usize = 16 * 1024;
const GRID_LABEL_MAX_BYTES: usize = 1024;
const LABEL_CACHE_SIZE: usize = 512;
const CELLS_PER_BLOCK: usize = 64;

// Keep the width estimate in sync with quicklook's Consolas and fallback runs.
fn advance(ch: char) -> f64 {
    match ch {
        '\t' => TEXT_CELL_WIDTH * TAB_SPACES.len() as f64,
        '\u{2e80}'..='\u{a4cf}'
        | '\u{ac00}'..='\u{d7a3}'
        | '\u{f900}'..='\u{faff}'
        | '\u{fe10}'..='\u{fe19}'
        | '\u{fe30}'..='\u{fe6f}'
        | '\u{ff01}'..='\u{ff60}'
        | '\u{ffe0}'..='\u{ffe6}'
        | '\u{1f300}'..='\u{1faff}'
        | '\u{20000}'..='\u{3fffd}' => TEXT_FONT_SIZE,
        '\u{0300}'..='\u{036f}' | '\u{200d}' | '\u{fe00}'..='\u{fe0f}' => 0.0,
        _ => TEXT_CELL_WIDTH,
    }
}

enum Offsets {
    Small(Vec<u32>),
    Wide(Vec<u64>),
}

impl Offsets {
    fn new(bytes: usize) -> Self {
        if u32::try_from(bytes).is_ok() {
            Self::Small(Vec::new())
        } else {
            Self::Wide(Vec::new())
        }
    }

    fn push(&mut self, offset: usize) {
        match self {
            Self::Small(v) => v.push(u32::try_from(offset).unwrap()),
            Self::Wide(v) => v.push(offset as u64),
        }
    }

    fn get(&self, i: usize) -> usize {
        match self {
            Self::Small(v) => v[i] as usize,
            Self::Wide(v) => v[i] as usize,
        }
    }

    fn through(&self, byte: usize) -> usize {
        match self {
            Self::Small(v) => v.partition_point(|&pos| pos as usize <= byte),
            Self::Wide(v) => v.partition_point(|&pos| pos as usize <= byte),
        }
    }

    fn compact(&mut self) {
        match self {
            Self::Small(v) => v.shrink_to_fit(),
            Self::Wide(v) => v.shrink_to_fit(),
        }
    }
}

struct LongLine {
    line: usize,
    span: Range<usize>,
    ascii: bool,
    // Parallel arrays avoid four padding bytes per (u32, f64) pair.
    bytes: Offsets,
    visual_x: Vec<f64>,
}

pub struct TextDocument {
    text: String,
    ascii: bool,
    pub title: String,
    pub total_lines: usize,
    pub max_visual_width: f64,
    block_starts: Offsets,
    long_lines: Vec<LongLine>,
}

fn next_line_break(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let rel = bytes[start..]
        .iter()
        .position(|&b| b == b'\n' || b == b'\r')?;
    let end = start + rel;
    let next = if bytes[end] == b'\r' && bytes.get(end + 1) == Some(&b'\n') {
        end + 2
    } else {
        end + 1
    };
    Some((end, next))
}

fn count_line_breaks(bytes: &[u8], start: usize, byte: usize) -> usize {
    let mut count = 0;
    for i in start..byte {
        if bytes[i] == b'\n' || (bytes[i] == b'\r' && bytes.get(i + 1) != Some(&b'\n')) {
            count += 1;
        }
    }
    count
}

impl TextDocument {
    /// Takes ownership of the original allocation. None means superseded.
    pub fn build(text: String, cancel: impl Fn() -> bool) -> Option<Self> {
        let title: String = text
            .chars()
            .take(256)
            .take_while(|ch| !matches!(ch, '\r' | '\n' | '\u{2028}' | '\u{2029}'))
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        let title = if title.trim().is_empty() {
            "Clipmini".into()
        } else {
            title
        };
        let raw = text.as_bytes();
        let mut block_starts = Offsets::new(text.len());
        block_starts.push(0);
        let mut long_lines = Vec::new();
        let mut max_visual_width = 0.0_f64;
        let mut ascii = true;
        let (mut start, mut line, mut chars) = (0, 0, 0usize);
        let mut bytes = Offsets::new(text.len());
        let mut visual_x = Vec::new();
        let mut x = 0.0;
        let mut check_at = 0;
        let mut skip_lf = false;
        for (pos, ch) in text.char_indices().chain([(text.len(), '\n')]) {
            if pos >= check_at {
                if cancel() {
                    return None;
                }
                check_at = pos.saturating_add(CANCEL_INTERVAL);
            }
            if skip_lf {
                skip_lf = false;
                if pos < text.len() && ch == '\n' {
                    continue;
                }
            }
            if ch != '\n' && ch != '\r' {
                if chars != 0 && chars.is_multiple_of(CHECKPOINT_CHARS) {
                    bytes.push(pos);
                    visual_x.push(x);
                }
                chars += 1;
                x += advance(ch);
                continue;
            }
            let end = pos;
            max_visual_width = max_visual_width.max(x);
            let line_ascii = chars == end - start;
            ascii &= line_ascii;
            if end - start > LONG_LINE_BYTES {
                long_lines.push(LongLine {
                    line,
                    span: start..end,
                    ascii: line_ascii,
                    bytes,
                    visual_x,
                });
                bytes = Offsets::new(text.len());
                visual_x = Vec::new();
            } else if chars > CHECKPOINT_CHARS {
                // Short lines can have up to two speculative checkpoints.
                match &mut bytes {
                    Offsets::Small(v) => v.clear(),
                    Offsets::Wide(v) => v.clear(),
                }
                visual_x.clear();
            }
            line += 1;
            let crlf = ch == '\r' && raw.get(pos + 1) == Some(&b'\n');
            start = pos + 1 + usize::from(crlf);
            skip_lf = crlf;
            if pos < text.len() && line.is_multiple_of(LINES_PER_BLOCK) {
                block_starts.push(start);
            }
            chars = 0;
            x = 0.0;
        }
        block_starts.compact();
        (!cancel()).then_some(Self {
            text,
            ascii,
            title,
            total_lines: line,
            max_visual_width,
            block_starts,
            long_lines,
        })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn selection(&self, range: Range<usize>) -> Option<&str> {
        self.text.get(range).filter(|s| !s.is_empty())
    }

    pub fn extent(&self) -> (f64, f64) {
        (
            self.max_visual_width + 2.0 * TEXT_PADDING + 4.0,
            self.total_lines as f64 * TEXT_LINE_HEIGHT + 2.0 * TEXT_PADDING,
        )
    }

    // The final line has a synthetic newline one byte beyond the buffer.
    fn after_line(&self, line: &LongLine) -> usize {
        let end = line.span.end;
        let bytes = self.text.as_bytes();
        if bytes.get(end) == Some(&b'\r') && bytes.get(end + 1) == Some(&b'\n') {
            end + 2
        } else {
            end + 1
        }
    }

    // Start at the later of a block boundary and the end of the last
    // long line. Seeking never walks through a multi-megabyte prefix.
    fn seek(&self, block: usize, previous: Option<&LongLine>) -> (usize, usize) {
        let first = block * LINES_PER_BLOCK;
        if let Some(prev) = previous.filter(|p| p.line >= first) {
            (prev.line + 1, self.after_line(prev))
        } else {
            (first, self.block_starts.get(block))
        }
    }

    fn line_info(&self, line: usize) -> Option<(Range<usize>, Option<&LongLine>)> {
        if line >= self.total_lines {
            return None;
        }
        let count = self.long_lines.partition_point(|p| p.line <= line);
        let previous = self.long_lines[..count].last();
        if let Some(p) = previous.filter(|p| p.line == line) {
            return Some((p.span.clone(), Some(p)));
        }
        let (first, mut start) = self.seek(line / LINES_PER_BLOCK, previous);
        let bytes = self.text.as_bytes();
        for _ in first..line {
            start = next_line_break(bytes, start)?.1;
        }
        let end = next_line_break(bytes, start).map_or(self.text.len(), |(end, _)| end);
        Some((start..end, None))
    }

    #[cfg(test)]
    pub fn line_range(&self, line: usize) -> Option<Range<usize>> {
        Some(self.line_info(line)?.0)
    }

    pub fn line_of(&self, byte: usize) -> Option<usize> {
        if !self.text.is_char_boundary(byte) {
            return None;
        }
        let count = self.long_lines.partition_point(|p| p.span.start <= byte);
        let previous = self.long_lines[..count].last();
        let (first, start) = self.seek(self.block_starts.through(byte) - 1, previous);
        if byte < start {
            // The seek skipped the long line containing this byte.
            return Some(first - 1);
        }
        Some(first + count_line_breaks(self.text.as_bytes(), start, byte))
    }

    /// Horizontal DIP relative to the text inset. CR and LF map to line end.
    #[cfg(test)]
    pub fn visual_x(&self, byte: usize) -> Option<f64> {
        let (span, long) = self.line_info(self.line_of(byte)?)?;
        Some(self.x_in(&span, long, byte))
    }

    fn x_in(&self, span: &Range<usize>, long: Option<&LongLine>, byte: usize) -> f64 {
        let byte = byte.min(span.end);
        let (mut start, mut x) = (span.start, 0.0);
        if let Some(p) = long
            && let Some(i) = p.bytes.through(byte).checked_sub(1)
        {
            start = p.bytes.get(i);
            x = p.visual_x[i];
        }
        x + self.text[start..byte].chars().map(advance).sum::<f64>()
    }

    /// Equal x values are ordered by source byte. Choose the last checkpoint
    /// at x, then skip any remaining combining marks to the glyph under x.
    pub fn byte_at(&self, line: usize, x: f64) -> Option<usize> {
        let (span, long) = self.line_info(line)?;
        Some(self.byte_in(&span, long, x))
    }

    fn byte_in(&self, span: &Range<usize>, long: Option<&LongLine>, x: f64) -> usize {
        if x < 0.0 {
            return span.start;
        }
        let (mut start, mut width) = (span.start, 0.0);
        if let Some(p) = long
            && let Some(i) = p.visual_x.partition_point(|&v| v <= x).checked_sub(1)
        {
            start = p.bytes.get(i);
            width = p.visual_x[i];
        }
        for (delta, ch) in self.text[start..span.end].char_indices() {
            width += advance(ch);
            if width > x {
                return start + delta;
            }
        }
        span.end
    }

    pub fn visible_lines(&self, view: Viewport) -> Range<usize> {
        visible(
            view.y,
            view.height,
            TEXT_PADDING,
            TEXT_LINE_HEIGHT,
            self.total_lines,
            8,
        )
    }

    pub fn hit_test(&self, view: Viewport, x: f64, y: f64) -> Option<usize> {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let line = ((view.y + y - TEXT_PADDING) / TEXT_LINE_HEIGHT).floor() as usize;
        self.byte_at(line.min(self.total_lines - 1), view.x + x - TEXT_PADDING)
    }

    /// Include a visible match even if a run of zero-width characters would
    /// exhaust the byte budget. Oversized matches show their leading portion.
    pub fn line_slice(
        &self,
        line: usize,
        view: Viewport,
        anchor: Option<(usize, usize)>,
    ) -> Option<LineSlice> {
        let (span, long) = self.line_info(line)?;
        let left = view.x - TEXT_PADDING;
        let right = left + view.width;
        let overscan = 4.0 * TEXT_CELL_WIDTH;
        let mut start = self.byte_in(&span, long, (left - overscan).max(0.0));
        let mut end = self.byte_in(&span, long, right + overscan);
        if let Some((a, b)) = anchor {
            let (a, b) = (a.max(span.start), b.min(span.end));
            if a < b
                && self.text.get(a..b).is_some()
                && (left..=right).contains(&self.x_in(&span, long, a))
            {
                start = start.min(a);
                // Keep the horizontal crop for a match wider than the view.
                let b = b.min(end);
                if b - start > SLICE_BYTES {
                    start = self
                        .text
                        .ceil_char_boundary(
                            (b - SLICE_BYTES).max(a.saturating_sub(CHECKPOINT_CHARS)),
                        )
                        .min(a);
                }
            }
        }
        end = self
            .text
            .floor_char_boundary(end.min(start.saturating_add(SLICE_BYTES)));
        Some(LineSlice {
            range: start..end,
            local_x: TEXT_PADDING + self.x_in(&span, long, start) - view.x,
            local_y: TEXT_PADDING + line as f64 * TEXT_LINE_HEIGHT - view.y,
            #[cfg(test)]
            clipped_left: start > span.start,
            #[cfg(test)]
            clipped_right: end < span.end,
        })
    }

    pub fn find_target(&self, view: Viewport, (start, end): (usize, usize)) -> Option<(f64, f64)> {
        self.selection(start..end)?;
        let line = self.line_of(start)?;
        let (span, long) = self.line_info(line)?;
        let x = TEXT_PADDING + self.x_in(&span, long, start);
        let right = TEXT_PADDING + self.x_in(&span, long, end);
        let y = TEXT_PADDING + line as f64 * TEXT_LINE_HEIGHT;
        view.reveal(
            self.extent(),
            x..right.max(x + 1.0),
            y..y + TEXT_LINE_HEIGHT,
        )
    }
}

pub struct LineSlice {
    pub range: Range<usize>,
    pub local_x: f64,
    pub local_y: f64,
    #[cfg(test)]
    pub clipped_left: bool,
    #[cfg(test)]
    pub clipped_right: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewportMode {
    Standard,
    Virtual,
}

impl ViewportMode {
    /// Evaluate separately for the source, transposed document and grid.
    pub fn for_extent((w, h): (f64, f64)) -> Self {
        if w > VIRTUAL_MODE_THRESHOLD_DIP || h > VIRTUAL_MODE_THRESHOLD_DIP {
            Self::Virtual
        } else {
            Self::Standard
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Viewport {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Viewport {
    pub fn scroll_by(&mut self, dx: f64, dy: f64, (w, h): (f64, f64)) {
        self.x = (self.x + dx).clamp(0.0, (w - self.width).max(0.0));
        self.y = (self.y + dy).clamp(0.0, (h - self.height).max(0.0));
    }

    fn reveal(self, extent: (f64, f64), x: Range<f64>, y: Range<f64>) -> Option<(f64, f64)> {
        if self.width <= 0.0 || self.height <= 0.0 {
            return None;
        }
        let target = |offset: f64, size: f64, item: Range<f64>| {
            let margin = TEXT_PADDING.min(size / 4.0);
            if item.start < offset + margin || item.end - item.start > size - 2.0 * margin {
                item.start - margin
            } else if item.end > offset + size - margin {
                item.end + margin - size
            } else {
                offset
            }
        };
        let mut view = self;
        view.x = target(self.x, self.width, x);
        view.y = target(self.y, self.height, y);
        view.scroll_by(0.0, 0.0, extent);
        Some((view.x, view.y))
    }
}

fn visible(
    offset: f64,
    size: f64,
    inset: f64,
    step: f64,
    count: usize,
    buffer: usize,
) -> Range<usize> {
    let first = ((offset - inset) / step).floor() as usize;
    let last = ((offset + size - inset) / step).ceil() as usize;
    first.saturating_sub(buffer).min(count)..last.saturating_add(buffer).min(count)
}

#[derive(Default, Debug)]
pub struct FindResult {
    pub total_matches: usize,
    /// Text uses (start, end) bytes. Grid searches use (row, column).
    pub indexed_matches: Vec<(usize, usize)>,
    pub truncated: bool,
}

impl FindResult {
    fn push(&mut self, hit: (usize, usize)) {
        self.total_matches += 1;
        if self.indexed_matches.len() < MAX_INDEXED_MATCHES {
            self.indexed_matches.push(hit);
        } else {
            self.truncated = true;
        }
    }

    pub fn step(&self, current: usize, forward: bool) -> Option<usize> {
        let n = self.indexed_matches.len();
        let i = current.checked_rem(n)?;
        Some(if forward {
            (i + 1) % n
        } else if i == 0 {
            n - 1
        } else {
            i - 1
        })
    }
}

// KMP over lowercased scalars. Keep the prefix state across line boundaries
// so a query containing CR/LF retains the old whole-document semantics.
struct Pattern {
    folded: Vec<char>,
    fallback: Vec<usize>,
    matched: usize,
}

impl Pattern {
    fn new(query: &str, cancel: &impl Fn() -> bool) -> Option<Self> {
        let mut folded = Vec::new();
        let mut fallback = Vec::new();
        let mut prefix = 0;
        for (i, ch) in query.chars().flat_map(char::to_lowercase).enumerate() {
            if i.is_multiple_of(CANCEL_INTERVAL) && cancel() {
                return None;
            }
            while prefix > 0 && folded[prefix] != ch {
                prefix = fallback[prefix - 1];
            }
            if i > 0 && folded[prefix] == ch {
                prefix += 1;
            }
            folded.push(ch);
            fallback.push(prefix);
        }
        Some(Self {
            folded,
            fallback,
            matched: 0,
        })
    }

    fn feed(&mut self, ch: char) -> bool {
        while self.matched > 0 && self.folded[self.matched] != ch {
            self.matched = self.fallback[self.matched - 1];
        }
        if self.folded[self.matched] == ch {
            self.matched += 1;
        }
        if self.matched == self.folded.len() {
            self.matched = 0; // Non-overlapping, like str::match_indices.
            true
        } else {
            false
        }
    }
}

impl TextDocument {
    // Long lines already have a known end and ASCII flag. Avoid a potentially
    // uninterruptible split/is_ascii pass before the first cancellation poll.
    fn search_lines(&self) -> impl Iterator<Item = (usize, &str, bool)> {
        let mut long = self.long_lines.iter().peekable();
        let mut start = 0;
        std::iter::from_fn(move || {
            if start == self.text.len() {
                return None;
            }
            let base = start;
            let ascii = if let Some(line) = long.next_if(|line| line.span.start == base) {
                start = self.after_line(line).min(self.text.len());
                line.ascii
            } else {
                start = next_line_break(self.text.as_bytes(), base)
                    .map_or(self.text.len(), |(_, next)| next);
                self.text[base..start].is_ascii()
            };
            Some((base, &self.text[base..start], ascii))
        })
    }

    pub fn find(&self, query: &str, cancel: impl Fn() -> bool) -> Option<FindResult> {
        let mut result = FindResult::default();
        if cancel() {
            return None;
        }
        if query.is_empty() {
            return Some(result);
        }
        let mut pattern = Pattern::new(query, &cancel)?;
        let ascii = query.is_ascii();
        if ascii && self.ascii {
            // Every scalar occupies exactly one byte, including newlines.
            let mut end = 0;
            for chunk in self.text.as_bytes().chunks(CANCEL_INTERVAL) {
                if cancel() {
                    return None;
                }
                for byte in chunk {
                    end += 1;
                    if pattern.feed(byte.to_ascii_lowercase() as char) {
                        result.push((end - query.len(), end));
                    }
                }
            }
            return (!cancel()).then_some(result);
        }
        let mut starts = vec![0; pattern.folded.len()];
        let mut cursor = 0;
        let mut last = None;
        let mut feed = |ch, start, end| {
            starts[cursor] = start;
            cursor += 1;
            if cursor == starts.len() {
                cursor = 0;
            }
            if pattern.feed(ch) {
                let hit = (starts[cursor], end);
                if last != Some(hit) {
                    result.push(hit);
                    last = Some(hit);
                }
            }
        };
        let mut check_at = 0;
        for (base, line, line_ascii) in self.search_lines() {
            if ascii && line_ascii {
                for (i, &byte) in line.as_bytes().iter().enumerate() {
                    let pos = base + i;
                    if pos >= check_at {
                        if cancel() {
                            return None;
                        }
                        check_at += CANCEL_INTERVAL;
                    }
                    feed(byte.to_ascii_lowercase() as char, pos, pos + 1);
                }
            } else {
                for (i, ch) in line.char_indices() {
                    let pos = base + i;
                    if pos >= check_at {
                        if cancel() {
                            return None;
                        }
                        check_at += CANCEL_INTERVAL;
                    }
                    for folded in ch.to_lowercase() {
                        feed(folded, pos, pos + ch.len_utf8());
                    }
                }
            }
        }
        (!cancel()).then_some(result)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum GridHit {
    All,
    Row(usize),
    Column(usize),
    Cell(usize, usize),
    Outside,
}

#[derive(Default)]
struct LabelCache {
    order: VecDeque<usize>,
    labels: HashMap<usize, Arc<str>>,
}

/// Flattening the rectangular grid lets one sparse index cover both axes,
/// including millions of short rows or a single row with millions of cells.
pub struct GridIndex {
    doc: Arc<TextDocument>,
    delimiter: u8,
    starts: Offsets,
    long_fields: Vec<(usize, Field)>,
    pub rows: usize,
    pub cols: usize,
    cache: Mutex<LabelCache>,
}

#[derive(Clone, Copy)]
struct Field {
    start: usize,
    end: usize,
    next: usize,
    last: bool,
}

impl Field {
    // Mirrors Table::parse_preserving_bom. Table::visit_range decodes entire
    // values and seeks from column zero, so it cannot serve a bounded label.
    fn read(data: &[u8], start: usize, delimiter: u8, cancel: &impl Fn() -> bool) -> Option<Self> {
        let mut end = start;
        let mut check_at = start.saturating_add(CANCEL_INTERVAL);
        if data.get(start) == Some(&b'"') {
            end += 1;
            loop {
                if end >= check_at {
                    if cancel() {
                        return None;
                    }
                    check_at += CANCEL_INTERVAL;
                }
                let b = *data.get(end)?;
                end += 1;
                if b == b'"' {
                    if data.get(end) != Some(&b'"') {
                        break;
                    }
                    end += 1;
                }
            }
        } else {
            while let Some(&byte) = data.get(end) {
                if byte == delimiter || matches!(byte, b'\r' | b'\n') {
                    break;
                }
                if byte == b'"' && delimiter != b'\t' {
                    return None;
                }
                if end >= check_at {
                    if cancel() {
                        return None;
                    }
                    check_at += CANCEL_INTERVAL;
                }
                end += 1;
            }
        }
        let next = match data.get(end) {
            Some(&b) if b == delimiter || b == b'\n' => end + 1,
            Some(b'\r') => end + 1 + usize::from(data.get(end + 1) == Some(&b'\n')),
            None => end,
            _ => return None,
        };
        Some(Self {
            start,
            end,
            next,
            last: data.get(end) != Some(&delimiter),
        })
    }

    fn decoded(self, text: &str) -> impl Iterator<Item = char> {
        let raw = &text[self.start..self.end];
        let quoted = raw.starts_with('"');
        let mut chars = if quoted { &raw[1..raw.len() - 1] } else { raw }.chars();
        std::iter::from_fn(move || {
            let ch = chars.next()?;
            if quoted && ch == '"' {
                chars.next();
            }
            Some(ch)
        })
    }
}

impl GridIndex {
    /// None for non-rectangular data or cancellation. Export can use the
    /// existing Table::parse_preserving_bom on the worker with the same text.
    pub fn build(doc: Arc<TextDocument>, cancel: impl Fn() -> bool) -> Option<Self> {
        for delimiter in [b'\t', b','] {
            if cancel() {
                return None;
            }
            if let Some(grid) = Self::parse(doc.clone(), delimiter, &cancel) {
                return (!cancel()).then_some(grid);
            }
        }
        None
    }

    fn parse(doc: Arc<TextDocument>, delimiter: u8, cancel: &impl Fn() -> bool) -> Option<Self> {
        let data = doc.text.as_bytes();
        let mut starts = Offsets::new(data.len());
        let mut long_fields = Vec::new();
        let (mut pos, mut cells, mut rows, mut cols) = (0, 0usize, 0, 0);
        let mut check_at = 0;
        while pos < data.len() {
            let first = cells;
            loop {
                if pos >= check_at {
                    if cancel() {
                        return None;
                    }
                    check_at = pos + CANCEL_INTERVAL;
                }
                if cells.is_multiple_of(CELLS_PER_BLOCK) {
                    starts.push(pos);
                }
                let field = Field::read(data, pos, delimiter, cancel)?;
                if field.end - pos > GRID_LABEL_MAX_BYTES {
                    long_fields.push((cells, field));
                }
                cells += 1;
                pos = field.next;
                if field.last {
                    break;
                }
            }
            if rows != 0 && cols != cells - first {
                return None;
            }
            cols = cells - first;
            if cols < 2 {
                return None;
            }
            rows += 1;
        }
        if rows == 0 || (delimiter == b',' && rows < 2) {
            return None;
        }
        starts.compact();
        Some(Self {
            doc,
            delimiter,
            starts,
            long_fields,
            rows,
            cols,
            cache: Mutex::default(),
        })
    }

    fn field(&self, index: usize) -> Option<Field> {
        let block = index / CELLS_PER_BLOCK;
        let mut first = block * CELLS_PER_BLOCK;
        let mut pos = self.starts.get(block);
        let n = self.long_fields.partition_point(|&(i, _)| i <= index);
        if let Some(&(i, field)) = self.long_fields[..n].last() {
            if i == index {
                return Some(field);
            }
            if i >= first {
                first = i + 1;
                pos = field.next;
            }
        }
        let data = self.doc.text.as_bytes();
        for _ in first..index {
            pos = Field::read(data, pos, self.delimiter, &|| false)?.next;
        }
        Field::read(data, pos, self.delimiter, &|| false)
    }

    fn index(&self, row: usize, col: usize) -> Option<usize> {
        (row < self.rows && col < self.cols).then(|| row * self.cols + col)
    }

    /// Raw source bytes including CSV quotes. An empty field has an empty range.
    #[cfg(test)]
    pub fn cell_range(&self, row: usize, col: usize) -> Option<Range<usize>> {
        let field = self.field(self.index(row, col)?)?;
        Some(field.start..field.end)
    }

    pub fn label(&self, row: usize, col: usize) -> Option<Arc<str>> {
        let index = self.index(row, col)?;
        let mut cache = self.cache.lock().ok()?;
        if let Some(label) = cache.labels.get(&index) {
            return Some(label.clone());
        }
        let field = self.field(index)?;
        let mut label = String::new();
        for ch in field.decoded(self.doc.text()) {
            if matches!(ch, '\r' | '\n') || label.len() + ch.len_utf8() > GRID_LABEL_MAX_BYTES {
                label.push('…');
                break;
            }
            label.push(ch);
        }
        if cache.order.len() == LABEL_CACHE_SIZE {
            let oldest = cache.order.pop_front()?;
            cache.labels.remove(&oldest);
        }
        let label: Arc<str> = label.into();
        cache.order.push_back(index);
        cache.labels.insert(index, label.clone());
        Some(label)
    }

    /// Count matching cells in row-major order, including text past a clipped label.
    pub fn find(&self, query: &str, cancel: impl Fn() -> bool) -> Option<FindResult> {
        let mut result = FindResult::default();
        if cancel() {
            return None;
        }
        if query.is_empty() {
            return Some(result);
        }
        let mut pattern = Pattern::new(query, &cancel)?;
        let mut pos = 0;
        let mut check_at = 0;
        for i in 0..self.rows * self.cols {
            if pos >= check_at {
                if cancel() {
                    return None;
                }
                check_at = pos + CANCEL_INTERVAL;
            }
            let field = Field::read(self.doc.text.as_bytes(), pos, self.delimiter, &cancel)?;
            pos = field.next;
            pattern.matched = 0;
            for (j, ch) in field
                .decoded(self.doc.text())
                .flat_map(char::to_lowercase)
                .enumerate()
            {
                if j != 0 && j.is_multiple_of(CANCEL_INTERVAL) && cancel() {
                    return None;
                }
                if pattern.feed(ch) {
                    result.push((i / self.cols, i % self.cols));
                    break;
                }
            }
        }
        (!cancel()).then_some(result)
    }

    #[cfg(test)]
    pub fn doc(&self) -> &Arc<TextDocument> {
        &self.doc
    }

    /// Exports a nonempty non-transposed rectangle directly via the sparse
    /// grid index in O(selected cells) without re-parsing the full table.
    pub fn export_range(&self, rows: Range<usize>, cols: Range<usize>) -> Option<String> {
        if rows.is_empty() || rows.end > self.rows || cols.is_empty() || cols.end > self.cols {
            return None;
        }
        let max_bytes = clipmini::table::MAX_OUTPUT_BYTES;
        let data = self.doc.text.as_bytes();
        let delim = char::from(self.delimiter);
        let single_column = cols.len() == 1;
        let mut output = String::new();
        for row in rows.clone() {
            let mut field = self.field(self.index(row, cols.start)?)?;
            for col in cols.clone() {
                let sep = if col == cols.start {
                    (row != rows.start).then_some('\n')
                } else {
                    Some(delim)
                };
                let raw = self.doc.text.get(field.start..field.end)?;
                let piece = if single_column && raw.is_empty() {
                    "\"\""
                } else {
                    raw
                };
                let added = piece.len() + usize::from(sep.is_some());
                if added > max_bytes - output.len() {
                    return None;
                }
                let needed = output.len() + added;
                if needed > output.capacity() {
                    let capacity = (2 * output.capacity()).clamp(needed, max_bytes);
                    output.reserve_exact(capacity - output.len());
                }
                if let Some(ch) = sep {
                    output.push(ch);
                }
                output.push_str(piece);
                if col + 1 < cols.end {
                    field = Field::read(data, field.next, self.delimiter, &|| false)?;
                }
            }
        }
        Some(output)
    }

    pub fn extent(&self) -> (f64, f64) {
        (
            GRID_GUTTER + self.cols as f64 * GRID_CELL_WIDTH,
            (self.rows as f64 + 1.0) * GRID_CELL_HEIGHT,
        )
    }

    pub fn visible_cells(&self, view: Viewport) -> (Range<usize>, Range<usize>) {
        (
            visible(
                view.y,
                view.height,
                GRID_CELL_HEIGHT,
                GRID_CELL_HEIGHT,
                self.rows,
                2,
            ),
            visible(
                view.x,
                view.width,
                GRID_GUTTER,
                GRID_CELL_WIDTH,
                self.cols,
                1,
            ),
        )
    }

    pub fn cell_origin(&self, view: Viewport, row: usize, col: usize) -> Option<(f64, f64)> {
        self.index(row, col)?;
        Some((
            GRID_GUTTER + col as f64 * GRID_CELL_WIDTH - view.x,
            (row as f64 + 1.0) * GRID_CELL_HEIGHT - view.y,
        ))
    }

    pub fn hit_test(&self, view: Viewport, x: f64, y: f64) -> GridHit {
        let (x, y) = (view.x + x, view.y + y);
        let (w, h) = self.extent();
        if !(0.0..w).contains(&x) || !(0.0..h).contains(&y) {
            return GridHit::Outside;
        }
        let row = ((y - GRID_CELL_HEIGHT) / GRID_CELL_HEIGHT).floor() as usize;
        let col = ((x - GRID_GUTTER) / GRID_CELL_WIDTH).floor() as usize;
        match (x < GRID_GUTTER, y < GRID_CELL_HEIGHT) {
            (true, true) => GridHit::All,
            (true, false) => GridHit::Row(row),
            (false, true) => GridHit::Column(col),
            (false, false) => GridHit::Cell(row, col),
        }
    }

    pub fn find_target(&self, view: Viewport, (row, col): (usize, usize)) -> Option<(f64, f64)> {
        let (x, y) = self.cell_origin(Viewport::default(), row, col)?;
        view.reveal(
            self.extent(),
            x..x + GRID_CELL_WIDTH,
            y..y + GRID_CELL_HEIGHT,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const LARGE: usize = 16 * 1024 * 1024;

    fn doc(text: impl Into<String>) -> TextDocument {
        TextDocument::build(text.into(), || false).unwrap()
    }

    fn view() -> Viewport {
        Viewport {
            width: 640.0,
            height: 240.0,
            ..Viewport::default()
        }
    }

    #[test]
    fn compact_newline_index_and_adjacent_final_lines() {
        let doc = doc("\n".repeat(LARGE));
        assert_eq!(doc.total_lines, LARGE + 1);
        let Offsets::Small(blocks) = &doc.block_starts else {
            panic!()
        };
        assert_eq!(blocks.len(), LARGE / LINES_PER_BLOCK + 1);
        assert!(blocks.capacity() * size_of::<u32>() < 2 * 1024 * 1024);
        assert_eq!(doc.long_lines.capacity(), 0);
        assert_eq!(
            ViewportMode::for_extent(doc.extent()),
            ViewportMode::Virtual
        );
        let mut v = view();
        v.scroll_by(0.0, f64::MAX, doc.extent());
        let visible = doc.visible_lines(v);
        assert_eq!(visible.end, LARGE + 1);
        assert!(visible.len() <= 21);
        for line in [LARGE - 1, LARGE] {
            let slice = doc.line_slice(line, v, None).unwrap();
            assert_eq!(slice.range, line..line);
            assert_eq!(doc.line_of(line), Some(line));
            assert_eq!(doc.hit_test(v, 20.0, slice.local_y + 0.5), Some(line));
        }
    }

    #[test]
    fn large_json_tail_hits_slice_and_find_share_coordinates() {
        let mut text = String::from("{\"key\":\"");
        text.push_str(&"a".repeat(LARGE - text.len() - 4));
        text.push_str("xy\"}");
        assert_eq!(text.len(), LARGE);
        let doc = doc(text);
        assert_eq!(doc.title.chars().count(), 256);
        assert_eq!(doc.long_lines.len(), 1);
        assert_eq!(
            doc.long_lines[0].visual_x.len(),
            LARGE / CHECKPOINT_CHARS - 1
        );
        assert_eq!(
            ViewportMode::for_extent(doc.extent()),
            ViewportMode::Virtual
        );
        let result = doc.find("XY", || false).unwrap();
        let hit = result.indexed_matches[0];
        assert_eq!(hit, (LARGE - 4, LARGE - 2));
        let mut v = view();
        (v.x, v.y) = doc.find_target(v, hit).unwrap();
        let slice = doc.line_slice(0, v, Some(hit)).unwrap();
        assert!(slice.clipped_left && !slice.clipped_right);
        assert!(slice.range.len() < 128);
        for i in [hit.0, hit.0 + 1] {
            assert!(slice.range.contains(&i));
            let x = slice.local_x + (i - slice.range.start) as f64 * TEXT_CELL_WIDTH;
            assert!(x >= 0.0 && x < v.width);
            assert_eq!(doc.hit_test(v, x + 0.5, slice.local_y), Some(i));
        }
        let full = doc.find("a", || false).unwrap();
        assert_eq!(full.total_matches, LARGE - 12);
        assert!(full.truncated);
        assert!(full.indexed_matches.capacity() * size_of::<(usize, usize)>() < 2 * 1024 * 1024);
    }

    #[test]
    fn combining_mark_plateau_respects_original_match_bytes() {
        let prefix = "\u{301}".repeat(100_000);
        let doc = doc(format!("a{prefix}中hit{}", "x".repeat(8000)));
        let hit = doc.find("中HIT", || false).unwrap().indexed_matches[0];
        assert_eq!(hit.0, 1 + prefix.len());
        assert_eq!(doc.visual_x(hit.0), Some(TEXT_CELL_WIDTH));
        assert_eq!(doc.byte_at(0, TEXT_CELL_WIDTH), Some(hit.0));
        let slice = doc.line_slice(0, view(), Some(hit)).unwrap();
        assert!(slice.clipped_left && slice.clipped_right);
        assert!(slice.range.len() <= SLICE_BYTES);
        assert!(slice.range.start <= hit.0 && slice.range.end >= hit.1);
        assert!(doc.text().get(slice.range).is_some());
        let middle = (100_001, 100_003);
        let slice = doc.line_slice(0, view(), Some(middle)).unwrap();
        assert!(slice.range.contains(&middle.0));
        let leading = doc
            .line_slice(0, view(), Some((1, 1 + prefix.len())))
            .unwrap();
        assert_eq!(leading.range.start, 1);
        assert!(leading.range.len() <= SLICE_BYTES);
    }

    #[test]
    fn grid_seeks_and_hits_adjacent_columns_beyond_sixteen_million() {
        let doc = Arc::new(doc("\t".repeat(LARGE)));
        let grid = GridIndex::build(doc, || false).unwrap();
        assert_eq!((grid.rows, grid.cols), (1, LARGE + 1));
        assert_eq!(
            ViewportMode::for_extent(grid.extent()),
            ViewportMode::Virtual
        );
        let first = 16_300_001;
        let mut v = view();
        (v.x, v.y) = grid.find_target(v, (0, first + 1)).unwrap();
        v.scroll_by(0.25, 0.0, grid.extent());
        let (rows, cols) = grid.visible_cells(v);
        assert_eq!(rows, 0..1);
        for col in [first, first + 1] {
            assert!(cols.contains(&col));
            let (x, y) = grid.cell_origin(v, 0, col).unwrap();
            assert!((0.0..v.width).contains(&x));
            assert_eq!(grid.hit_test(v, x + 0.25, y), GridHit::Cell(0, col));
            assert_eq!(grid.hit_test(v, x - 0.25, y), GridHit::Cell(0, col - 1));
            assert_eq!(grid.cell_range(0, col), Some(col..col));
            assert_eq!(&*grid.label(0, col).unwrap(), "");
        }
        assert_eq!(grid.cell_range(0, LARGE), Some(LARGE..LARGE));
        assert_eq!(grid.cell_range(0, LARGE + 1), None);
        for i in 0..LABEL_CACHE_SIZE + 10 {
            grid.label(0, i).unwrap();
        }
        assert_eq!(grid.cache.lock().unwrap().labels.len(), LABEL_CACHE_SIZE);
    }

    #[test]
    fn quoted_grid_labels_are_bounded_and_search_visits_full_decoded_cells() {
        let text = format!(
            "\"{}K\"\"X\",end\r\n\"line\nnext\",tail",
            "\"\"".repeat(1024 * 1024)
        );
        let grid = GridIndex::build(Arc::new(doc(text)), || false).unwrap();
        let label = grid.label(0, 0).unwrap();
        assert_eq!(&*label, format!("{}…", "\"".repeat(GRID_LABEL_MAX_BYTES)));
        assert!(Arc::ptr_eq(&label, &grid.label(0, 0).unwrap()));
        assert_eq!(&*grid.label(0, 1).unwrap(), "end");
        assert_eq!(&*grid.label(1, 0).unwrap(), "line…");
        assert_eq!(&*grid.label(1, 1).unwrap(), "tail");
        assert_eq!(
            grid.find("k\"x", || false).unwrap().indexed_matches,
            [(0, 0)]
        );
        assert_eq!(
            grid.find("n", || false).unwrap().indexed_matches,
            [(0, 1), (1, 0)]
        );
        assert_eq!(grid.hit_test(view(), 0.0, 0.0), GridHit::All);
        assert_eq!(grid.hit_test(view(), 0.0, 26.0), GridHit::Row(0));
        assert_eq!(grid.hit_test(view(), 66.0, 0.0), GridHit::Column(0));
        assert_eq!(grid.hit_test(view(), -0.1, 0.0), GridHit::Outside);
    }

    #[test]
    fn grid_matches_native_table_dialect_and_preserves_bom() {
        use clipmini::table::Table;
        for text in [
            "\u{feff}A\tB",
            "a,\"b,b\"\r\nx,\"\"\"y\"\"\"\n",
            "a\tb\r\n\t\r\n",
            "a,b",
            "a,b\nc",
            "a\t\"unterminated",
            "a\"b\tc",
            "\t",
            "\n",
            "",
            "a,b\rc,d\r",
            "\"x\"q\tv",
        ] {
            let expected = Table::parse_preserving_bom(text);
            let grid = GridIndex::build(Arc::new(doc(text)), || false);
            assert_eq!(grid.is_some(), expected.is_some(), "{text:?}");
            if let (Some(grid), Some(table)) = (grid, expected) {
                assert_eq!((grid.rows, grid.cols), (table.rows(), table.cols()));
                for r in 0..grid.rows {
                    for c in 0..grid.cols {
                        assert_eq!(&*grid.label(r, c).unwrap(), table.cell(text, r, c));
                    }
                }
            }
        }
    }

    #[test]
    fn unicode_lowercase_and_kmp_fallback_report_original_ranges() {
        let doc = doc("İi\u{307}\nßẞ KK\nAscii\nababaabc aaAA");
        let hits = |query| {
            doc.find(query, || false)
                .unwrap()
                .indexed_matches
                .into_iter()
                .map(|(a, b)| doc.selection(a..b).unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(hits("İ"), ["İ", "i\u{307}"]);
        assert_eq!(hits("i"), ["İ", "i", "i", "i"]);
        assert_eq!(hits("\u{307}"), ["İ", "\u{307}"]);
        assert_eq!(hits("ß"), ["ß", "ẞ"]);
        assert_eq!(hits("ẞ"), ["ß", "ẞ"]);
        assert!(hits("ss").is_empty());
        assert_eq!(hits("k"), ["K", "K"]);
        assert_eq!(hits("K"), ["K", "K"]);
        assert_eq!(hits("k\nas"), ["K\nAs"]);
        assert_eq!(hits("abaabc"), ["abaabc"]);
        assert_eq!(hits("aa"), ["aa", "aa", "AA"]);
        assert!(hits("").is_empty());
    }

    #[test]
    fn mixed_line_search_carries_state_over_crlf_and_checkpoint_boundaries() {
        let text = format!(
            "{}K\r\n{}\n{}İ",
            "界".repeat(300),
            "a".repeat(CANCEL_INTERVAL + 1),
            "尾".repeat(600)
        );
        let doc = doc(text);
        assert_eq!(doc.title, "界".repeat(256));
        for (needle, original) in [("k\r\na", "K\r\na"), ("aa\n尾", "aa\n尾"), ("尾i", "尾İ")]
        {
            let start = doc.text().find(original).unwrap();
            assert_eq!(
                doc.find(needle, || false).unwrap().indexed_matches,
                [(start, start + original.len())]
            );
        }
        let huge = doc.find(&"a".repeat(CANCEL_INTERVAL), || false).unwrap();
        assert_eq!(huge.total_matches, 1);
        let hit = huge.indexed_matches[0];
        let slice = doc.line_slice(1, view(), Some(hit)).unwrap();
        assert_eq!(slice.range.start, hit.0);
        assert!(slice.range.len() < 128 && slice.clipped_right);
    }

    #[test]
    fn bounded_find_wraps_only_over_stored_matches() {
        assert_eq!(FindResult::default().step(0, false), None);
        for n in [50_000, 50_001, 100_000] {
            let result = doc("a".repeat(n)).find("A", || false).unwrap();
            assert_eq!(result.total_matches, n);
            assert_eq!(result.truncated, n > MAX_INDEXED_MATCHES);
            assert_eq!(result.indexed_matches.len(), MAX_INDEXED_MATCHES);
            assert_eq!(result.step(0, false), Some(MAX_INDEXED_MATCHES - 1));
            assert_eq!(result.step(MAX_INDEXED_MATCHES - 1, true), Some(0));
            for i in [0, 1, n - 1, n, usize::MAX] {
                for forward in [true, false] {
                    let next = result.step(i, forward).unwrap();
                    assert!(result.indexed_matches.get(next).is_some());
                    assert_eq!(result.step(next, !forward), Some(i % MAX_INDEXED_MATCHES));
                }
            }
        }
    }

    #[test]
    fn title_width_crlf_sparse_seeks_and_borrowed_selection() {
        let text = format!(
            "\u{feff}A\tB\0\r\n{}\r\nαβ\n{}\n{}\n尾\r",
            "a".repeat(513),
            "中".repeat(600),
            "a\n".repeat(128)
        );
        let doc = Arc::new(doc(text));
        assert_eq!(doc.title, "\u{feff}A B ");
        assert_eq!(doc.max_visual_width, 600.0 * TEXT_FONT_SIZE);
        assert_eq!(doc.visual_x(5), Some(6.0 * TEXT_CELL_WIDTH));
        assert_eq!(doc.byte_at(0, 5.9 * TEXT_CELL_WIDTH), Some(4));
        let mut pos = 0;
        let mut line = 0usize;
        let bytes = doc.text().as_bytes();
        loop {
            let (end, next) = match next_line_break(bytes, pos) {
                Some(pair) => pair,
                None => (bytes.len(), bytes.len()),
            };
            assert_eq!(doc.line_range(line), Some(pos..end));
            let slice_end = if next > end { next } else { end };
            for (i, _) in doc.text()[pos..slice_end].char_indices() {
                assert_eq!(doc.line_of(pos + i), Some(line));
            }
            if next == end {
                assert_eq!(doc.line_of(end), Some(line));
                line += 1;
                break;
            }
            pos = next;
            line += 1;
        }
        assert_eq!(doc.total_lines, line);
        assert_eq!(doc.line_range(doc.total_lines), None);
        assert!(doc.line_of(1).is_none());
        assert!(doc.selection(1..3).is_none());
        assert!(doc.selection(3..3).is_none());
        assert!(doc.selection(3..usize::MAX).is_none());
        let shared = doc.clone();
        std::thread::spawn(move || {
            let selection = shared.selection(0..6).unwrap();
            assert_eq!(selection.as_ptr(), shared.text().as_ptr());
            assert_eq!(selection, "\u{feff}A\tB");
        })
        .join()
        .unwrap();
    }

    #[test]
    fn standalone_cr_splits_lines_consistently_with_grid() {
        let text = "a\rb\r\nc\nd\r";
        let text_doc = doc(text);
        assert_eq!(text_doc.total_lines, 5);
        assert_eq!(
            (0..5)
                .map(|i| text_doc.line_range(i).unwrap())
                .collect::<Vec<_>>(),
            [0..1, 2..3, 5..6, 7..8, 9..9]
        );
        assert_eq!(
            (0..=text.len())
                .map(|b| text_doc.line_of(b).unwrap())
                .collect::<Vec<_>>(),
            [0, 0, 1, 1, 1, 2, 2, 3, 3, 4]
        );
        let grid = GridIndex::build(Arc::new(text_doc), || false);
        assert!(grid.is_none());

        let tsv = Arc::new(doc("a\tb\rc\td\r\ne\t"));
        let grid = GridIndex::build(tsv.clone(), || false).unwrap();
        assert_eq!((grid.rows, grid.cols), (3, 2));
        assert_eq!(grid.export_range(0..2, 0..2).as_deref(), Some("a\tb\nc\td"));
        assert_eq!(grid.export_range(1..3, 1..2).as_deref(), Some("d\n\"\""));
        assert!(grid.export_range(0..0, 0..1).is_none());
        assert!(grid.export_range(0..4, 0..1).is_none());
    }

    #[test]
    fn independent_modes_and_scroll_margins_for_wide_matches() {
        let limit = VIRTUAL_MODE_THRESHOLD_DIP;
        assert_eq!(
            ViewportMode::for_extent((limit, limit)),
            ViewportMode::Standard
        );
        assert_eq!(
            ViewportMode::for_extent((limit + 0.1, 0.0)),
            ViewportMode::Virtual
        );
        assert_eq!(
            ViewportMode::for_extent((0.0, limit + 0.1)),
            ViewportMode::Virtual
        );
        let source = doc(format!(
            "{}{}{}",
            "\n".repeat(100),
            "a".repeat(300),
            "\n".repeat(100)
        ));
        let mut v = view();
        assert_eq!(source.find_target(Viewport::default(), (250, 400)), None);
        (v.x, v.y) = source.find_target(v, (250, 400)).unwrap();
        assert_eq!(v.x, 150.0 * TEXT_CELL_WIDTH);
        let slice = source.line_slice(100, v, Some((250, 400))).unwrap();
        assert!(slice.range.contains(&250));
        assert!(
            slice.local_y >= TEXT_PADDING
                && slice.local_y + TEXT_LINE_HEIGHT <= v.height - TEXT_PADDING
        );
        assert_eq!(source.find_target(v, (250, 251)), Some((v.x, v.y)));
        v.y = TEXT_PADDING + TEXT_LINE_HEIGHT * 90.0;
        assert_eq!(source.visible_lines(v), 82..110);
        let transposed = doc("\n".repeat(51_000));
        assert_eq!(
            ViewportMode::for_extent(source.extent()),
            ViewportMode::Standard
        );
        assert_eq!(
            ViewportMode::for_extent(transposed.extent()),
            ViewportMode::Virtual
        );
    }

    #[test]
    fn cancellation_interrupts_index_and_find_inside_long_fields() {
        fn after_checks() -> impl Fn() -> bool {
            let polls = Cell::new(0);
            move || {
                polls.set(polls.get() + 1);
                polls.get() >= 5
            }
        }
        let text = format!("\"{}\"\tend", "İ".repeat(512 * 1024));
        assert!(TextDocument::build(text.clone(), after_checks()).is_none());
        let source = Arc::new(doc(text));
        assert!(source.find("i", after_checks()).is_none());
        assert!(
            doc("a".repeat(512 * 1024))
                .find("b", after_checks())
                .is_none()
        );
        assert!(GridIndex::build(source.clone(), after_checks()).is_none());
        let grid = GridIndex::build(source, || false).unwrap();
        assert!(grid.find("z", after_checks()).is_none());
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn large_offsets_use_wide_storage() {
        let big = u32::MAX as usize + 1;
        let mut offsets = Offsets::new(big);
        offsets.push(0);
        offsets.push(big);
        assert_eq!(offsets.get(1), big);
        assert_eq!(offsets.through(big - 1), 1);
    }
}
