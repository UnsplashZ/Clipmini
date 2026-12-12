//! On-demand index into the original CSV or TSV text.

use std::borrow::Cow;
use std::ops::Range;

pub(crate) const MAX_OUTPUT_BYTES: usize = clipmini::constants::MAX_TEXT_CAPTURE_BYTES as usize;
const ROWS_PER_CHECKPOINT: usize = 64;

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
                if byte == b'"' {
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
        Self::parse_delimited(text, b'\t').or_else(|| Self::parse_delimited(text, b','))
    }

    fn parse_delimited(text: &str, delimiter: u8) -> Option<Self> {
        let mut fields = Fields {
            text: text.as_bytes(),
            delimiter,
            next: if text.starts_with('\u{feff}') { 3 } else { 0 },
        };
        let mut table = Self {
            delimiter,
            bytes: text.len(),
            rows: 0,
            cols: 0,
            checkpoints: Vec::new(),
        };
        while fields.next < text.len() {
            if table.rows.is_multiple_of(ROWS_PER_CHECKPOINT) {
                table.checkpoints.push(fields.next);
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
        (table.rows != 0).then_some(table)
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

    fn get_cell<'a>(&self, text: &'a str, row: usize, col: usize) -> Option<Cow<'a, str>> {
        let mut fields = self.start_row(text, row)?;
        for _ in 0..col {
            if fields.read()?.last_in_row {
                return None;
            }
        }
        let field = fields.read()?;
        let raw = text.get(field.raw)?;
        let value = if field.quoted {
            &raw[1..raw.len() - 1]
        } else {
            raw
        };
        if field.escaped {
            Some(Cow::Owned(value.replace("\"\"", "\"")))
        } else {
            Some(Cow::Borrowed(value))
        }
    }

    /// `text` must be the original input. An out-of-range cell reads as empty.
    pub fn cell<'a>(&self, text: &'a str, row: usize, col: usize) -> Cow<'a, str> {
        if col >= self.cols {
            return Cow::Borrowed("");
        }
        self.get_cell(text, row, col).unwrap_or(Cow::Borrowed(""))
    }

    /// Exports a nonempty rectangle in the input dialect, with LF between records.
    pub fn export(
        &self,
        text: &str,
        rows: Range<usize>,
        cols: Range<usize>,
        transpose: bool,
    ) -> Option<String> {
        if rows.is_empty() || rows.end > self.rows || cols.is_empty() || cols.end > self.cols {
            return None;
        }
        if transpose && rows.len() >= cols.len() {
            return self.transpose_tall(text, rows, cols);
        }
        let mut output = String::new();
        if transpose {
            let mut fields = self.row_cursors(text, &rows, cols.start)?;
            for col in cols.clone() {
                for (index, cursor) in fields.iter_mut().enumerate() {
                    let separator = self.separator(index == 0, col == cols.start);
                    let raw = export_field(text, cursor.read()?, rows.len() == 1)?;
                    append(&mut output, separator, raw)?;
                }
            }
        } else {
            self.visit_cells(text, &rows, &cols, |row, col, field| {
                let separator = self.separator(col == cols.start, row == rows.start);
                append(
                    &mut output,
                    separator,
                    export_field(text, field, cols.len() == 1)?,
                )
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
            for col in 0..self.cols {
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

    fn transpose_tall(&self, text: &str, rows: Range<usize>, cols: Range<usize>) -> Option<String> {
        // Index the shorter axis. Each column's byte count becomes its write
        // cursor, so the second source pass fills the output in place.
        let mut offsets = vec![rows.len() - 1; cols.len()];
        self.visit_cells(text, &rows, &cols, |_, col, field| {
            offsets[col - cols.start] += export_field(text, field, rows.len() == 1)?.len();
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
        if size > MAX_OUTPUT_BYTES {
            return None;
        }
        let mut output = vec![b'\n'; size];
        self.visit_cells(text, &rows, &cols, |row, col, field| {
            let offset = &mut offsets[col - cols.start];
            if row != rows.start {
                *output.get_mut(*offset)? = self.delimiter;
                *offset += 1;
            }
            let raw = export_field(text, field, rows.len() == 1)?.as_bytes();
            let end = *offset + raw.len();
            output.get_mut(*offset..end)?.copy_from_slice(raw);
            *offset = end;
            Some(())
        })?;
        String::from_utf8(output).ok()
    }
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
}
