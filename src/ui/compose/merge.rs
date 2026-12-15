use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::Arc;

use clipmini::transform::{output_len, OUTPUT_TOO_LARGE};

pub(super) const PREVIEW_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy)]
pub(super) enum Order {
    Selection,
    OldestFirst,
    NewestFirst,
}

#[derive(Clone)]
pub(super) struct Merge {
    entries: Arc<Vec<(i64, String)>>,
    entry_bytes: usize,
    times: Option<Vec<i64>>,
    order: Vec<usize>,
}

impl Merge {
    pub(super) fn new(entries: Vec<(i64, String)>) -> Result<Self, &'static str> {
        let entry_bytes = output_len(entries.iter().map(|(_, text)| text.len()))?;
        Ok(Self {
            order: (0..entries.len()).collect(),
            entries: Arc::new(entries),
            entry_bytes,
            times: None,
        })
    }

    pub(super) fn set_copy_times(&mut self, times: &[(i64, i64)]) -> bool {
        let times: HashMap<_, _> = times.iter().copied().collect();
        self.times = self
            .entries
            .iter()
            .map(|(id, _)| times.get(id).copied())
            .collect();
        self.times.is_some()
    }

    pub(super) fn set_order(&mut self, order: Order) {
        match (order, &self.times) {
            (Order::OldestFirst, Some(times)) => {
                self.order
                    .sort_unstable_by_key(|&index| (times[index], index));
            }
            (Order::NewestFirst, Some(times)) => {
                self.order
                    .sort_unstable_by_key(|&index| (Reverse(times[index]), index));
            }
            _ => self.order.sort_unstable(),
        }
    }

    pub(super) fn entries(&self) -> impl Iterator<Item = (i64, &str)> {
        self.order.iter().map(|&index| {
            let (id, text) = &self.entries[index];
            (*id, text.as_str())
        })
    }

    fn pieces<'a>(&'a self, separator: &'a str) -> impl Iterator<Item = &'a str> {
        self.entries()
            .enumerate()
            .flat_map(move |(index, (_, text))| [if index == 0 { "" } else { separator }, text])
    }

    pub(super) fn preview(&self, separator: &str) -> (String, Result<usize, &'static str>) {
        (
            prefix(self.pieces(separator)),
            self.output_bytes(separator.len()),
        )
    }

    pub(super) fn output_bytes(&self, separator_bytes: usize) -> Result<usize, &'static str> {
        let separators = separator_bytes
            .checked_mul(self.entries.len().saturating_sub(1))
            .ok_or(OUTPUT_TOO_LARGE)?;
        output_len([self.entry_bytes, separators])
    }

    pub(super) fn output(&self, separator: &str) -> Result<String, &'static str> {
        let bytes = self.output_bytes(separator.len())?;
        let mut output = String::with_capacity(bytes);
        output.extend(self.pieces(separator));
        Ok(output)
    }
}

pub(super) fn prefix<'a>(pieces: impl IntoIterator<Item = &'a str>) -> String {
    let mut preview = String::new();
    for piece in pieces {
        let left = PREVIEW_BYTES - preview.len();
        if left < piece.len() {
            preview.push_str(&piece[..piece.floor_char_boundary(left)]);
            break;
        }
        preview.push_str(piece);
    }
    preview
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipmini::table::MAX_OUTPUT_BYTES;

    #[test]
    fn keeps_selection_order_and_sorts_by_copy_time_with_stable_ties() {
        let mut merge = Merge::new(vec![
            (20, "002\n".into()),
            (40, " 001".into()),
            (10, "002".into()),
        ])
        .unwrap();
        assert_eq!(merge.output("\n").unwrap(), "002\n\n 001\n002");
        assert!(!merge.set_copy_times(&[(20, 3), (10, 1)]));
        assert!(merge.set_copy_times(&[(20, 3), (40, 3), (10, 1)]));
        merge.set_order(Order::OldestFirst);
        assert_eq!(merge.output("\t").unwrap(), "002\t002\n\t 001");
        merge.set_order(Order::NewestFirst);
        assert_eq!(merge.output(",").unwrap(), "002\n, 001,002");
        merge.set_order(Order::Selection);
        assert_eq!(merge.output("😺\r\n").unwrap(), "002\n😺\r\n 001😺\r\n002");
        assert_eq!(merge.output("").unwrap(), "002\n 001002");
    }

    #[test]
    fn preview_stops_at_utf8_boundary_without_truncating_the_output() {
        let text = "x".repeat(PREVIEW_BYTES - 1);
        let merge = Merge::new(vec![(1, text.clone()), (2, "001".into())]).unwrap();
        let (preview, bytes) = merge.preview("😺");
        assert_eq!(preview, text);
        assert_eq!(bytes, Ok(PREVIEW_BYTES - 1 + 4 + 3));
        assert_eq!(merge.output("😺").unwrap(), format!("{text}😺001"));
    }

    #[test]
    fn counts_every_separator_toward_the_output_limit() {
        let merge = Merge::new(vec![
            (1, "a".repeat(MAX_OUTPUT_BYTES - 6)),
            (2, "b".into()),
            (3, "c".into()),
        ])
        .unwrap();
        assert_eq!(merge.preview("é").1, Ok(MAX_OUTPUT_BYTES));
        assert_eq!(merge.preview("😺").1, Err(OUTPUT_TOO_LARGE));
        assert_eq!(merge.output("😺"), Err(OUTPUT_TOO_LARGE));
    }
}
