//! On-demand index into the original CSV or TSV text.

use std::borrow::Cow;
use std::ops::Range;

pub const MAX_OUTPUT_BYTES: usize = crate::constants::MAX_TEXT_OUTPUT_BYTES as usize;
const ROWS_PER_CHECKPOINT: usize = 64;
const CANCEL_CHECK_BYTES: usize = 16 * 1024;

pub struct Table {
    delimiter: u8,
    bytes: usize,
    rows: usize,
    cols: usize,
    checkpoints: Vec<usize>,
}

struct Fields<'a> {
    text: &'a [u8],
    delimiter: u8,
    next: usize,
}

struct Field {
    raw: Range<usize>,
    last_in_row: bool,
    quoted: bool,
    escaped: bool,
}

impl Fields<'_> {
    fn read(&mut self) -> Option<Field> {
        let start = self.next;
        let mut end = start;
        let quoted = self.text.get(start) == Some(&b'"');
        let mut escaped = false;
        if quoted {
            end += 1;
            loop {
                let quote = self
                    .text
                    .get(end..)?
                    .iter()
                    .position(|&byte| byte == b'"')?;
                end += quote + 1;
                if self.text.get(end) != Some(&b'"') {
                    break;
                }
                escaped = true;
                end += 1;
            }
        } else {
            while let Some(&byte) = self.text.get(end) {
                if byte == self.delimiter || matches!(byte, b'\r' | b'\n') {
                    break;
                }
                if byte == b'"' && self.delimiter != b'\t' {
                    return None;
                }
                end += 1;
            }
        }
        let last_in_row = self.text.get(end) != Some(&self.delimiter);
        self.next = match self.text.get(end) {
            Some(&byte) if byte == self.delimiter || byte == b'\n' => end + 1,
            Some(b'\r') => end + 1 + usize::from(self.text.get(end + 1) == Some(&b'\n')),
            None => end,
            _ => return None,
        };
        Some(Field {
            raw: start..end,
            last_in_row,
            quoted,
            escaped,
        })
    }
}

impl Table {
    pub fn parse(text: &str) -> Option<Self> {
        let start = if text.starts_with('\u{feff}') { 3 } else { 0 };
        Self::parse_at(text, start, &mut || false)
    }

    /// Native Windows text has already been decoded. U+FEFF is cell data.
    pub fn parse_preserving_bom(text: &str) -> Option<Self> {
        Self::parse_at(text, 0, &mut || false)
    }

    /// Parses CSV or TSV while periodically polling `is_cancelled`.
    /// Returns `None` if cancelled or if the input is not a valid rectangular table.
    pub fn parse_cancellable(
        text: &str,
        preserve_bom: bool,
        mut is_cancelled: impl FnMut() -> bool,
    ) -> Option<Self> {
        if is_cancelled() {
            return None;
        }
        let start = if !preserve_bom && text.starts_with('\u{feff}') {
            3
        } else {
            0
        };
        Self::parse_at(text, start, &mut is_cancelled)
    }

    fn parse_at(text: &str, start: usize, is_cancelled: &mut impl FnMut() -> bool) -> Option<Self> {
        Self::parse_delimited(text, b'\t', start, is_cancelled).or_else(|| {
            if is_cancelled() {
                return None;
            }
            Self::parse_delimited(text, b',', start, is_cancelled)
        })
    }

    fn parse_delimited(
        text: &str,
        delimiter: u8,
        start: usize,
        is_cancelled: &mut impl FnMut() -> bool,
    ) -> Option<Self> {
        let mut fields = Fields {
            text: text.as_bytes(),
            delimiter,
            next: start,
        };
        let mut table = Self {
            delimiter,
            bytes: text.len(),
            rows: 0,
            cols: 0,
            checkpoints: Vec::new(),
        };
        let mut last_check_offset = start;
        while fields.next < text.len() {
            if table.rows.is_multiple_of(ROWS_PER_CHECKPOINT) {
                if is_cancelled() {
                    return None;
                }
                last_check_offset = fields.next;
                table.checkpoints.push(fields.next);
            } else if fields.next.saturating_sub(last_check_offset) >= CANCEL_CHECK_BYTES {
                if is_cancelled() {
                    return None;
                }
                last_check_offset = fields.next;
            }
            let mut cols = 0;
            loop {
                let field = fields.read()?;
                cols += 1;
                if field.last_in_row {
                    break;
                }
            }
            if cols < 2 || (table.rows != 0 && table.cols != cols) {
                return None;
            }
            table.rows += 1;
            table.cols = cols;
        }
        let minimum_rows = if delimiter == b',' { 2 } else { 1 };
        (table.rows >= minimum_rows).then_some(table)
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    fn start_row<'a>(&self, text: &'a str, row: usize) -> Option<Fields<'a>> {
        if row >= self.rows || text.len() != self.bytes {
            return None;
        }
        let mut fields = Fields {
            text: text.as_bytes(),
            delimiter: self.delimiter,
            next: self.checkpoints[row / ROWS_PER_CHECKPOINT],
        };
        for _ in 0..row % ROWS_PER_CHECKPOINT {
            while !fields.read()?.last_in_row {}
        }
        Some(fields)
    }

    /// `text` must be the original input. An out-of-range cell reads as empty.
    pub fn cell<'a>(&self, text: &'a str, row: usize, col: usize) -> Cow<'a, str> {
        let mut value = Cow::Borrowed("");
        self.visit_range(
            text,
            row..row.saturating_add(1),
            col..col.saturating_add(1),
            |_, _, cell| {
                value = cell;
                Some(())
            },
        );
        value
    }

    /// Visits decoded cells in row-major order, seeking only once. Coordinates
    /// are absolute. Return `None` to stop early. Invalid ranges also return `None`.
    pub fn visit_range<'a>(
        &self,
        text: &'a str,
        rows: Range<usize>,
        cols: Range<usize>,
        mut visit: impl FnMut(usize, usize, Cow<'a, str>) -> Option<()>,
    ) -> Option<()> {
        if rows.is_empty() || rows.end > self.rows || cols.is_empty() || cols.end > self.cols {
            return None;
        }
        self.visit_cells(text, &rows, &cols, |row, col, field| {
            let raw = text.get(field.raw)?;
            let value = if field.quoted {
                &raw[1..raw.len() - 1]
            } else {
                raw
            };
            let decoded = if field.escaped {
                Cow::Owned(value.replace("\"\"", "\""))
            } else {
                Cow::Borrowed(value)
            };
            visit(row, col, decoded)
        })
    }

    /// Visits at most `max_bytes` UTF-8 bytes of each cell's first line
    /// (stopping at `\r`, `\n`, or the UTF-8 char boundary within `max_bytes`),
    /// unescaping doubled quotes directly from the raw slice without decoding
    /// the entire cell. `truncated` is true when decoded content continues past
    /// the returned prefix. Return `None` to stop early. Invalid ranges return
    /// `None`.
    pub fn visit_range_prefix(
        &self,
        text: &str,
        rows: Range<usize>,
        cols: Range<usize>,
        max_bytes: usize,
        mut visit: impl FnMut(usize, usize, &str, bool) -> Option<()>,
    ) -> Option<()> {
        if rows.is_empty() || rows.end > self.rows || cols.is_empty() || cols.end > self.cols {
            return None;
        }
        let mut scratch = String::new();
        self.visit_cells(text, &rows, &cols, |row, col, field| {
            let raw = text.get(field.raw)?;
            let value = if field.quoted {
                &raw[1..raw.len() - 1]
            } else {
                raw
            };
            let (prefix, truncated) = unescape_prefix(value, field.escaped, max_bytes, &mut scratch);
            visit(row, col, prefix, truncated)
        })
    }

    /// Exports a nonempty rectangle in the input dialect, with LF between records.
    pub fn export(
        &self,
        text: &str,
        rows: Range<usize>,
        cols: Range<usize>,
        transpose: bool,
    ) -> Option<String> {
        self.export_cancellable(text, rows, cols, transpose, || false)
    }

    /// Exports a nonempty rectangle while periodically polling `is_cancelled`
    /// (every 64 rows or 16 KiB). Returns `None` on cancellation, invalid range,
    /// or when output exceeds `MAX_OUTPUT_BYTES`.
    pub fn export_cancellable(
        &self,
        text: &str,
        rows: Range<usize>,
        cols: Range<usize>,
        transpose: bool,
        mut is_cancelled: impl FnMut() -> bool,
    ) -> Option<String> {
        if rows.is_empty() || rows.end > self.rows || cols.is_empty() || cols.end > self.cols {
            return None;
        }
        if is_cancelled() {
            return None;
        }
        if transpose && rows.len() >= cols.len() {
            return self.transpose_tall(text, rows, cols, &mut is_cancelled);
        }
        let mut output = String::new();
        let mut last_check_bytes = 0usize;
        if transpose {
            let mut fields = self.row_cursors(text, &rows, cols.start)?;
            for (col_idx, col) in cols.clone().enumerate() {
                if (col_idx.is_multiple_of(ROWS_PER_CHECKPOINT)
                    || output.len().saturating_sub(last_check_bytes) >= CANCEL_CHECK_BYTES)
                    && is_cancelled()
                {
                    return None;
                }
                if output.len().saturating_sub(last_check_bytes) >= CANCEL_CHECK_BYTES {
                    last_check_bytes = output.len();
                }
                for (index, cursor) in fields.iter_mut().enumerate() {
                    let separator = self.separator(index == 0, col == cols.start);
                    let raw = export_field(text, cursor.read()?, rows.len() == 1)?;
                    append(&mut output, separator, raw)?;
                    if output.len().saturating_sub(last_check_bytes) >= CANCEL_CHECK_BYTES {
                        if is_cancelled() {
                            return None;
                        }
                        last_check_bytes = output.len();
                    }
                }
            }
        } else {
            let mut last_row = rows.start;
            self.visit_cells(text, &rows, &cols, |row, col, field| {
                if row != last_row {
                    last_row = row;
                    if (row - rows.start).is_multiple_of(ROWS_PER_CHECKPOINT) && is_cancelled() {
                        return None;
                    }
                }
                let separator = self.separator(col == cols.start, row == rows.start);
                append(
                    &mut output,
                    separator,
                    export_field(text, field, cols.len() == 1)?,
                )?;
                if output.len().saturating_sub(last_check_bytes) >= CANCEL_CHECK_BYTES {
                    if is_cancelled() {
                        return None;
                    }
                    last_check_bytes = output.len();
                }
                Some(())
            })?;
        }
        Some(output)
    }

    fn separator(&self, starts_row: bool, first_row: bool) -> Option<char> {
        if starts_row {
            (!first_row).then_some('\n')
        } else {
            Some(char::from(self.delimiter))
        }
    }

    fn visit_cells(
        &self,
        text: &str,
        rows: &Range<usize>,
        cols: &Range<usize>,
        mut visit: impl FnMut(usize, usize, Field) -> Option<()>,
    ) -> Option<()> {
        let mut fields = self.start_row(text, rows.start)?;
        for row in rows.clone() {
            let end = if row + 1 == rows.end {
                cols.end
            } else {
                self.cols
            };
            for col in 0..end {
                let field = fields.read()?;
                if (col == self.cols - 1) != field.last_in_row {
                    return None;
                }
                if cols.contains(&col) {
                    visit(row, col, field)?;
                }
            }
        }
        Some(())
    }

    fn row_cursors<'a>(
        &self,
        text: &'a str,
        rows: &Range<usize>,
        first_col: usize,
    ) -> Option<Vec<Fields<'a>>> {
        let mut fields = self.start_row(text, rows.start)?;
        let mut cursors = Vec::with_capacity(rows.len());
        for _ in rows.clone() {
            for col in 0..self.cols {
                if col == first_col {
                    cursors.push(Fields { ..fields });
                }
                if (col == self.cols - 1) != fields.read()?.last_in_row {
                    return None;
                }
            }
        }
        Some(cursors)
    }

    fn transpose_tall(
        &self,
        text: &str,
        rows: Range<usize>,
        cols: Range<usize>,
        is_cancelled: &mut impl FnMut() -> bool,
    ) -> Option<String> {
        // Index the shorter axis. Each column's byte count becomes its write
        // cursor, so the second source pass fills the output in place.
        let mut offsets = vec![rows.len() - 1; cols.len()];
        let mut total_bytes = cols
            .len()
            .checked_sub(1)?
            .checked_add(cols.len().checked_mul(rows.len() - 1)?)?;
        if total_bytes > MAX_OUTPUT_BYTES {
            return None;
        }
        let mut last_row = rows.start;
        let mut last_check_bytes = 0usize;
        self.visit_cells(text, &rows, &cols, |row, col, field| {
            if row != last_row {
                last_row = row;
                if (row - rows.start).is_multiple_of(ROWS_PER_CHECKPOINT) && is_cancelled() {
                    return None;
                }
            }
            let len = export_field(text, field, rows.len() == 1)?.len();
            let slot = &mut offsets[col - cols.start];
            *slot = slot.checked_add(len)?;
            total_bytes = total_bytes.checked_add(len)?;
            if total_bytes > MAX_OUTPUT_BYTES {
                return None;
            }
            if total_bytes.saturating_sub(last_check_bytes) >= CANCEL_CHECK_BYTES {
                if is_cancelled() {
                    return None;
                }
                last_check_bytes = total_bytes;
            }
            Some(())
        })?;
        let mut size = 0;
        for (index, offset) in offsets.iter_mut().enumerate() {
            if index != 0 {
                size += 1;
            }
            let end = size + *offset;
            *offset = size;
            size = end;
        }
        debug_assert_eq!(size, total_bytes);
        if size > MAX_OUTPUT_BYTES {
            return None;
        }
        let mut output = vec![b'\n'; size];
        let mut written = 0usize;
        last_row = rows.start;
        last_check_bytes = 0usize;
        self.visit_cells(text, &rows, &cols, |row, col, field| {
            if row != last_row {
                last_row = row;
                if (row - rows.start).is_multiple_of(ROWS_PER_CHECKPOINT) && is_cancelled() {
                    return None;
                }
            }
            let offset = &mut offsets[col - cols.start];
            if row != rows.start {
                *output.get_mut(*offset)? = self.delimiter;
                *offset += 1;
                written += 1;
            }
            let raw = export_field(text, field, rows.len() == 1)?.as_bytes();
            let end = *offset + raw.len();
            output.get_mut(*offset..end)?.copy_from_slice(raw);
            *offset = end;
            written += raw.len();
            if written.saturating_sub(last_check_bytes) >= CANCEL_CHECK_BYTES {
                if is_cancelled() {
                    return None;
                }
                last_check_bytes = written;
            }
            Some(())
        })?;
        String::from_utf8(output).ok()
    }
}

fn unescape_prefix<'a>(
    raw: &'a str,
    escaped: bool,
    max_bytes: usize,
    scratch: &'a mut String,
) -> (&'a str, bool) {
    if !escaped {
        let line_end = raw.find(['\r', '\n']).unwrap_or(raw.len());
        let end = line_end.min(raw.floor_char_boundary(max_bytes));
        return (&raw[..end], end < raw.len());
    }
    scratch.clear();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let Some(ch) = raw[i..].chars().next() else {
            break;
        };
        if matches!(ch, '\r' | '\n') {
            return (scratch.as_str(), true);
        }
        if ch.len_utf8() > max_bytes.saturating_sub(scratch.len()) {
            return (scratch.as_str(), true);
        }
        scratch.push(ch);
        i += ch.len_utf8();
        if ch == '"' && bytes.get(i) == Some(&b'"') {
            i += 1;
        }
    }
    (scratch.as_str(), false)
}

fn append(output: &mut String, separator: Option<char>, raw: &str) -> Option<()> {
    let added = raw.len() + usize::from(separator.is_some());
    if added > MAX_OUTPUT_BYTES - output.len() {
        return None;
    }
    let needed = output.len() + added;
    if needed > output.capacity() {
        let capacity = (2 * output.capacity()).clamp(needed, MAX_OUTPUT_BYTES);
        output.reserve_exact(capacity - output.len());
    }
    if let Some(separator) = separator {
        output.push(separator);
    }
    output.push_str(raw);
    Some(())
}

fn export_field(text: &str, field: Field, single_column: bool) -> Option<&str> {
    let raw = text.get(field.raw)?;
    if single_column && raw.is_empty() {
        Some("\"\"")
    } else {
        Some(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoded_text_preserves_leading_bom_through_transpose() {
        let text = "\u{feff}A\tB";
        assert_eq!(Table::parse(text).unwrap().cell(text, 0, 0), "A");
        let table = Table::parse_preserving_bom(text).unwrap();
        assert_eq!(table.cell(text, 0, 0), "\u{feff}A");
        assert_eq!(
            table.export(text, 0..1, 0..2, true).unwrap(),
            "\u{feff}A\nB"
        );
    }

    #[test]
    fn only_tabs_identify_a_single_row_and_allow_unquoted_inches() {
        for text in [
            "Hello, world",
            "a,b,\r\n",
            "\"a\nb\",c",
            "a,b\nMonitor,27\" 4K",
        ] {
            assert!(Table::parse(text).is_none(), "{text:?}");
        }
        let text = "Monitor\t27\" 4K\r\n";
        let table = Table::parse(text).unwrap();
        assert_eq!(table.cell(text, 0, 1), "27\" 4K");
        assert_eq!(
            table.export(text, 0..1, 0..2, true).unwrap(),
            "Monitor\n27\" 4K"
        );
        assert!(Table::parse("a,b\nc,d").is_some());
        assert!(Table::parse("a\t\"unterminated").is_none());
    }

    #[test]
    fn streams_a_decoded_rectangle_across_checkpoints_and_can_stop_early() {
        let mut text = "x,y,z\n".repeat(ROWS_PER_CHECKPOINT - 1);
        text.push_str("a,\"b\nc\",\"d\"\"e\"\nf,,g");
        let table = Table::parse(&text).unwrap();
        let mut cells = Vec::new();
        table
            .visit_range(&text, 63..65, 1..3, |r, c, value| {
                cells.push((r, c, value));
                Some(())
            })
            .unwrap();
        assert_eq!(
            cells,
            [
                (63, 1, Cow::Borrowed("b\nc")),
                (63, 2, Cow::Owned("d\"e".to_owned())),
                (64, 1, Cow::Borrowed("")),
                (64, 2, Cow::Borrowed("g")),
            ]
        );
        assert!(table
            .visit_range(&text, 63..65, 0..3, |r, c, _| {
                assert_eq!((r, c), (63, 0));
                None
            })
            .is_none());
        for (rows, cols) in [(64..66, 0..1), (0..1, 2..4), (1..1, 0..1)] {
            assert!(table
                .visit_range(&text, rows, cols, |_, _, _| panic!())
                .is_none());
        }
        assert_eq!(table.cell(&text, usize::MAX, usize::MAX), "");
    }

    #[test]
    fn parses_csv_quoted_cells_and_retains_dialect_in_exports() {
        let text = "\u{feff}001,\"a,\r\nb\",\"c\"\"😺\",\r\n002,,中文,\r\n";
        let table = Table::parse(text).unwrap();
        assert_eq!((table.rows(), table.cols()), (2, 4));
        assert!(matches!(table.cell(text, 0, 0), Cow::Borrowed("001")));
        assert!(matches!(table.cell(text, 0, 1), Cow::Borrowed("a,\r\nb")));
        assert!(matches!(table.cell(text, 0, 2), Cow::Owned(value) if value == "c\"😺"));
        assert_eq!(table.cell(text, 1, 3), "");
        assert_eq!(
            table.export(text, 0..2, 1..4, false).unwrap(),
            "\"a,\r\nb\",\"c\"\"😺\",\n,中文,"
        );
        assert_eq!(
            table.export(text, 0..2, 1..4, true).unwrap(),
            "\"a,\r\nb\",\n\"c\"\"😺\",中文\n,"
        );
        assert_eq!(table.export(text, 0..2, 3..4, false).unwrap(), "\"\"\n\"\"");
        assert!(table.export(text, 0..3, 0..4, false).is_none());
        assert!(table.export(text, 0..2, 2..2, true).is_none());
        assert_eq!(table.cell(text, 2, 0), "");
    }

    #[test]
    fn parses_tsv_with_logical_rows_crossing_checkpoints_and_transposes_tall_ranges() {
        let mut text = "prefix\tlast\r".repeat(ROWS_PER_CHECKPOINT - 1);
        text.push_str("\"two\tparts\nin one cell\"\tfirst\r\n\tlast\r\nmiddle\t");
        let table = Table::parse(&text).unwrap();
        assert_eq!(table.checkpoints.len(), 2);
        assert_eq!(table.rows(), ROWS_PER_CHECKPOINT + 2);
        assert_eq!(
            table.cell(&text, ROWS_PER_CHECKPOINT - 1, 0),
            "two\tparts\nin one cell"
        );
        assert_eq!(table.cell(&text, ROWS_PER_CHECKPOINT, 1), "last");
        assert_eq!(
            table
                .export(&text, ROWS_PER_CHECKPOINT - 1..table.rows(), 0..2, true)
                .unwrap(),
            "\"two\tparts\nin one cell\"\t\tmiddle\nfirst\tlast\t",
        );
    }

    #[test]
    fn rejects_ragged_and_malformed_input() {
        for text in ["", "only\nlines", "a,b\nc", "a,\"b\" x", "\"a,b"] {
            assert!(Table::parse(text).is_none(), "{text:?}");
        }
        let table = Table::parse("a\tb\nc\t").unwrap();
        assert_eq!((table.rows(), table.cols()), (2, 2));
        assert_eq!(Table::parse("\t").unwrap().cols(), 2);
    }

    #[test]
    fn indexes_large_tables_without_an_entry_per_row_or_cell() {
        let text = "\t".repeat(58) + "0007\t\n";
        let text = text.repeat(50_000);
        let table = Table::parse(&text).unwrap();
        assert_eq!((table.rows(), table.cols()), (50_000, 60));
        assert_eq!(
            table.checkpoints.len(),
            50_000_usize.div_ceil(ROWS_PER_CHECKPOINT)
        );
        for row in [0, 24_999, 49_999] {
            assert_eq!(table.cell(&text, row, 58), "0007");
            assert_eq!(table.cell(&text, row, 59), "");
        }
        assert_eq!(
            table.export(&text, 49_997..50_000, 58..60, true).unwrap(),
            "0007\t0007\t0007\n\t\t",
        );
    }

    #[test]
    fn visit_range_prefix_truncates_and_unescapes_without_full_decode() {
        let huge = format!("pre\"\"{}\r\ntail", "a".repeat(256 * 1024));
        let text = format!("h1,h2\n\"{huge}\",\"中\"\"文\"");
        let table = Table::parse(&text).unwrap();
        let mut seen = Vec::new();
        table
            .visit_range_prefix(&text, 1..2, 0..2, 8, |r, c, prefix, truncated| {
                seen.push((r, c, prefix.to_owned(), truncated));
                Some(())
            })
            .unwrap();
        assert_eq!(
            seen,
            [
                (1, 0, "pre\"aaaa".to_owned(), true),
                (1, 1, "中\"文".to_owned(), false),
            ]
        );
        // UTF-8 char boundary respected for multi-byte chars.
        let mut boundary = Vec::new();
        table
            .visit_range_prefix(&text, 1..2, 1..2, 5, |_, _, prefix, truncated| {
                boundary.push((prefix.to_owned(), truncated));
                Some(())
            })
            .unwrap();
        assert_eq!(boundary, [("中\"".to_owned(), true)]);
        // Unescaped newline truncates and sets truncated=true.
        let raw_nl = "a,b\n\"line1\nline2\",plain";
        let nl_table = Table::parse(raw_nl).unwrap();
        let mut nl_seen = Vec::new();
        nl_table
            .visit_range_prefix(raw_nl, 1..2, 0..2, 64, |_, c, prefix, truncated| {
                nl_seen.push((c, prefix.to_owned(), truncated));
                Some(())
            })
            .unwrap();
        assert_eq!(
            nl_seen,
            [
                (0, "line1".to_owned(), true),
                (1, "plain".to_owned(), false),
            ]
        );
    }

    #[test]
    fn parse_and_export_cancellable_stop_early() {
        let row = "alpha\tbeta\tgamma\n";
        let text = row.repeat(500);
        let mut checks = 0usize;
        assert!(Table::parse_cancellable(&text, false, || {
            checks += 1;
            checks >= 3
        })
        .is_none());
        let table = Table::parse_cancellable(&text, false, || false).unwrap();
        let mut export_checks = 0usize;
        assert!(table
            .export_cancellable(&text, 0..500, 0..3, true, || {
                export_checks += 1;
                export_checks >= 3
            })
            .is_none());
        assert_eq!(
            table
                .export_cancellable(&text, 0..2, 0..2, false, || false)
                .unwrap(),
            "alpha\tbeta\nalpha\tbeta"
        );
    }
}
