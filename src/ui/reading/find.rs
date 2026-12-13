use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::ui) enum Direction {
    Next,
    Previous,
}

pub(in crate::ui) struct Pattern {
    needle: Vec<char>,
    failure: Vec<usize>,
    direction: Direction,
}

impl Pattern {
    pub(in crate::ui) fn new(query: &str, direction: Direction) -> Self {
        let mut needle: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
        if direction == Direction::Previous {
            needle.reverse();
        }
        let mut failure = vec![0; needle.len()];
        let mut matched = 0;
        for index in 1..needle.len() {
            while matched > 0 && needle[index] != needle[matched] {
                matched = failure[matched - 1];
            }
            if needle[index] == needle[matched] {
                matched += 1;
            }
            failure[index] = matched;
        }
        Self {
            needle,
            failure,
            direction,
        }
    }

    pub(in crate::ui) fn find(
        &self,
        text: &str,
        current: Option<&Range<usize>>,
        cancelled: &AtomicBool,
    ) -> Option<Range<usize>> {
        if self.needle.is_empty() || cancelled.load(Ordering::Relaxed) {
            return None;
        }
        let found = match (self.direction, current) {
            (Direction::Next, Some(current)) => {
                let offset = current.start + text[current.start..].chars().next()?.len_utf8();
                self.scan(text[offset..].char_indices(), None, cancelled)
                    .map(|range| range.start + offset..range.end + offset)
            }
            (Direction::Previous, Some(current)) => {
                // Include possible overlapping predecessors, even when their
                // last scalar lies after the current match's first scalar.
                let limit = text[current.start..]
                    .char_indices()
                    .nth(self.needle.len().saturating_sub(1))
                    .map_or(text.len(), |(offset, _)| current.start + offset);
                // A Unicode lowercase expansion can put two folded characters
                // at the same original byte. Exclude the current start.
                self.scan(
                    text[..limit].char_indices().rev(),
                    Some(current.start),
                    cancelled,
                )
            }
            _ => None,
        };
        found.or_else(|| match self.direction {
            Direction::Next => self.scan(text.char_indices(), None, cancelled),
            Direction::Previous => self.scan(text.char_indices().rev(), None, cancelled),
        })
    }

    pub(in crate::ui) fn matches(&self, text: &str, cancelled: &AtomicBool) -> bool {
        self.count_up_to(text, cancelled, 1) > 0
    }

    pub(in crate::ui) fn count(&self, text: &str, cancelled: &AtomicBool) -> usize {
        self.count_up_to(text, cancelled, usize::MAX)
    }

    fn count_up_to(&self, text: &str, cancelled: &AtomicBool, limit: usize) -> usize {
        if self.needle.is_empty() {
            return 0;
        }
        let mut count = 0;
        let mut matched = 0;
        for (index, ch) in text.chars().enumerate() {
            if index.is_multiple_of(4096) && cancelled.load(Ordering::Relaxed) {
                return 0;
            }
            for scalar in ch.to_lowercase() {
                matched = self.advance(matched, scalar);
                if matched == self.needle.len() {
                    count += 1;
                    if count == limit {
                        return count;
                    }
                    matched = self.failure[matched - 1];
                }
            }
        }
        count
    }

    fn advance(&self, mut matched: usize, scalar: char) -> usize {
        while matched > 0 && self.needle[matched] != scalar {
            matched = self.failure[matched - 1];
        }
        matched + usize::from(self.needle[matched] == scalar)
    }

    fn scan(
        &self,
        chars: impl Iterator<Item = (usize, char)>,
        before: Option<usize>,
        cancelled: &AtomicBool,
    ) -> Option<Range<usize>> {
        let mut offsets = VecDeque::with_capacity(self.needle.len());
        let mut matched = 0;
        for (index, (offset, ch)) in chars.enumerate() {
            if index % 4096 == 0 && cancelled.load(Ordering::Relaxed) {
                return None;
            }
            let mut lower = ch.to_lowercase();
            while let Some(scalar) = match self.direction {
                Direction::Next => lower.next(),
                Direction::Previous => lower.next_back(),
            } {
                matched = self.advance(matched, scalar);
                if offsets.len() == self.needle.len() {
                    offsets.pop_front();
                }
                offsets.push_back(offset..offset + ch.len_utf8());
                if matched == self.needle.len() {
                    let first = offsets.front()?;
                    let last = offsets.back()?;
                    let start = first.start.min(last.start);
                    if before.is_none_or(|limit| start < limit) {
                        return Some(start..first.end.max(last.end));
                    }
                    matched = self.failure[matched - 1];
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_original_byte_ranges_across_lines_and_lowercase_expansions() {
        let text = "😀\r\nİx e\u{301}\n😀\r\ni\u{307}X";
        let query = "😀\r\ni\u{307}x";
        let cancelled = AtomicBool::new(false);
        let next = Pattern::new(query, Direction::Next);
        let previous = Pattern::new(query, Direction::Previous);
        let first = next.find(text, None, &cancelled).unwrap();
        let second = next.find(text, Some(&first), &cancelled).unwrap();
        assert_eq!(next.count(text, &cancelled), 2);
        assert_eq!(&text[first.clone()], "😀\r\nİx");
        assert_eq!(&text[second.clone()], "😀\r\ni\u{307}X");
        assert_eq!(
            next.find(text, Some(&second), &cancelled),
            Some(first.clone())
        );
        assert_eq!(
            previous.find(text, Some(&second), &cancelled),
            Some(first.clone())
        );
        assert_eq!(previous.find(text, Some(&first), &cancelled), Some(second));
    }

    #[test]
    fn navigates_overlapping_matches_and_honors_cancellation() {
        let next = Pattern::new("aa", Direction::Next);
        let previous = Pattern::new("aa", Direction::Previous);
        let cancelled = AtomicBool::new(false);
        assert_eq!(next.count("aaa a", &cancelled), 2);
        assert_eq!(next.find("aaa a", Some(&(0..2)), &cancelled), Some(1..3));
        assert_eq!(
            previous.find("aaa a", Some(&(1..3)), &cancelled),
            Some(0..2)
        );
        assert_eq!(
            previous.find("aaa a", Some(&(0..2)), &cancelled),
            Some(1..3)
        );
        cancelled.store(true, Ordering::Relaxed);
        assert_eq!(next.find("aaa a", None, &cancelled), None);
    }
}
