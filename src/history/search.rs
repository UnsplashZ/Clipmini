use std::collections::VecDeque;
use std::fmt;
use std::ops::Range;

use rusqlite::{params, Statement};

use super::{entry_summary_from_row, readable, History, REPRESENTATION_AAD};
use crate::model::{
    self, EntrySummary, UTI_NS_STRING_PBOARD_TYPE, UTI_PLAIN_TEXT, UTI_UTF16_EXTERNAL_PLAIN_TEXT,
    UTI_UTF16_PLAIN_TEXT, UTI_UTF8_PLAIN_TEXT,
};
use crate::Result;

const SEARCH_CANCEL_CHECK_CHARS: usize = 4_096;
const SNIPPET_CONTEXT_CHARS: usize = 32;
const TEXT_SQL: &str = "SELECT uti, header, data FROM representations
                        WHERE entry_id = ?1 AND uti IN (?2, ?3, ?4, ?5, ?6)
                        ORDER BY ord";

pub type SourceNameResolver<'a> = dyn FnMut(&str) -> Option<String> + 'a;

#[derive(Clone, Eq, PartialEq)]
pub struct SearchHit {
    pub snippet: String,
    /// UTF-8 byte range of the first match within `snippet`.
    pub range: Range<usize>,
    /// True when the snippet came from the application name or identifier.
    pub source: bool,
}

impl fmt::Debug for SearchHit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SearchHit")
            .field("snippet_len", &self.snippet.len())
            .field("range", &self.range)
            .field("source", &self.source)
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchResult {
    pub summary: EntrySummary,
    pub hit: Option<SearchHit>,
}

impl History {
    /// Searches metadata and full plain-text representations newest first.
    /// A canceled search returns `None`.
    pub fn search(
        &self,
        query: &str,
        limit: usize,
        is_current: impl FnMut() -> bool,
    ) -> Result<Option<Vec<EntrySummary>>> {
        Ok(self
            .search_hits(query, limit, |_| true, is_current)?
            .map(|results| results.into_iter().map(|result| result.summary).collect()))
    }

    /// Filters summaries before matching and limiting the newest-first results.
    /// An empty query returns included summaries with `hit: None`.
    /// A canceled search discards all results.
    pub fn search_hits(
        &self,
        query: &str,
        limit: usize,
        include: impl Fn(&EntrySummary) -> bool,
        is_current: impl FnMut() -> bool,
    ) -> Result<Option<Vec<SearchResult>>> {
        self.search_impl(query, limit, |_| true, include, None, is_current)
    }

    /// Filters summaries before matching and limiting, resolving stored source
    /// identifiers through `resolve_source` when provided.
    pub fn search_hits_matching(
        &self,
        query: &str,
        limit: usize,
        include: impl Fn(&EntrySummary) -> bool,
        resolve_source: Option<&mut SourceNameResolver<'_>>,
        is_current: impl FnMut() -> bool,
    ) -> Result<Option<Vec<SearchResult>>> {
        self.search_impl(query, limit, |_| true, include, resolve_source, is_current)
    }

    /// Checks candidate IDs before decrypting summaries. Without a resolver
    /// the stored identifier is searchable. With one, only its returned name
    /// is searchable; returning `None` suppresses source matching for that ID.
    pub fn search_hits_filtered(
        &self,
        query: &str,
        limit: usize,
        include_id: impl FnMut(i64) -> bool,
        resolve_source: Option<&mut SourceNameResolver<'_>>,
        is_current: impl FnMut() -> bool,
    ) -> Result<Option<Vec<SearchResult>>> {
        self.search_impl(
            query,
            limit,
            include_id,
            |_| true,
            resolve_source,
            is_current,
        )
    }

    fn search_impl(
        &self,
        query: &str,
        limit: usize,
        mut include_id: impl FnMut(i64) -> bool,
        include: impl Fn(&EntrySummary) -> bool,
        mut resolve_source: Option<&mut SourceNameResolver<'_>>,
        mut is_current: impl FnMut() -> bool,
    ) -> Result<Option<Vec<SearchResult>>> {
        if !is_current() {
            return Ok(None);
        }
        if limit == 0 {
            return Ok(Some(Vec::new()));
        }

        let conn = self.reader()?;
        let mut entries_stmt = conn.prepare(
            "SELECT id, created_at, source_app, kind, mode,
                    summary_header, summary, size_bytes, has_text
             FROM entries WHERE created_at >= ?1 ORDER BY id DESC",
        )?;
        let mut text_search = if query.is_empty() {
            None
        } else {
            Some((SearchMatcher::new(query), conn.prepare(TEXT_SQL)?))
        };
        let mut entries = entries_stmt.query([self.cutoff()])?;
        let mut results = Vec::new();

        while let Some(row) = entries.next()? {
            if !is_current() {
                return Ok(None);
            }
            if !include_id(row.get::<_, i64>(0)?) {
                continue;
            }
            let Some(summary) = readable(entry_summary_from_row(row, &self.cipher))? else {
                continue;
            };
            if !include(&summary) {
                continue;
            }
            if !is_current() {
                return Ok(None);
            }

            let hit = if let Some((matcher, representations)) = &mut text_search {
                match self.entry_hit(
                    &summary,
                    representations,
                    matcher,
                    &mut resolve_source,
                    &mut is_current,
                )? {
                    Some(Some(hit)) => Some(hit),
                    Some(None) => continue,
                    None => return Ok(None),
                }
            } else {
                None
            };
            results.push(SearchResult { summary, hit });
            if results.len() == limit {
                break;
            }
        }

        Ok(is_current().then_some(results))
    }

    fn entry_hit(
        &self,
        summary: &EntrySummary,
        representations: &mut Statement<'_>,
        matcher: &mut SearchMatcher,
        resolve_source: &mut Option<&mut SourceNameResolver<'_>>,
        is_current: &mut impl FnMut() -> bool,
    ) -> Result<Option<Option<SearchHit>>> {
        let Some(summary_hit) = matcher.find(summary.summary.chars(), false, is_current) else {
            return Ok(None);
        };
        if let Some(hit) = &summary_hit {
            let may_be_truncated = hit.snippet[hit.range.end..].chars().count()
                < SNIPPET_CONTEXT_CHARS
                && summary.summary.chars().count() == model::constants::SUMMARY_MAX_CHARS;
            if !may_be_truncated {
                return Ok(Some(summary_hit));
            }
        }

        if summary.has_text && !complete_summary(summary) {
            let mut rows = representations.query(params![
                summary.id,
                UTI_UTF8_PLAIN_TEXT,
                UTI_UTF16_PLAIN_TEXT,
                UTI_UTF16_EXTERNAL_PLAIN_TEXT,
                UTI_PLAIN_TEXT,
                UTI_NS_STRING_PBOARD_TYPE,
            ])?;
            while let Some(row) = rows.next()? {
                if !is_current() {
                    return Ok(None);
                }
                let uti: String = row.get(0)?;
                let header: Vec<u8> = row.get(1)?;
                let data: Vec<u8> = row.get(2)?;
                let plaintext = self.cipher.open(REPRESENTATION_AAD, &header, data);
                if !is_current() {
                    return Ok(None);
                }
                let Some(plaintext) = readable(plaintext)? else {
                    continue;
                };
                let hit = matcher.find_in_representation(&plaintext, &uti, is_current);
                if !matches!(hit, Some(None)) {
                    return Ok(hit);
                }
            }
        }

        if summary_hit.is_some() {
            return Ok(Some(summary_hit));
        }

        let Some(source) = summary.source_app.as_deref() else {
            return Ok(Some(None));
        };
        if let Some(resolve) = resolve_source {
            return Ok(resolve(source).map_or(Some(None), |name| {
                matcher.find(name.chars(), true, is_current)
            }));
        }
        Ok(matcher.find(source.chars(), true, is_current))
    }
}

fn complete_summary(entry: &EntrySummary) -> bool {
    // All modes allow multiple representations. The charge includes the UTF-8
    // summary plus every payload. If the payload equals the minimum encoding
    // cost, there is no room for a BOM, a legacy truncated suffix, or another
    // nonempty representation. A replacement character can cost just one byte.
    let text = &entry.summary;
    if entry.kind != model::EntryKind::Text
        || entry.size_bytes > model::constants::SUMMARY_PREFIX_BYTES as u64
        || text.chars().count() >= model::constants::SUMMARY_MAX_CHARS
    {
        return false;
    }
    if text.is_ascii() {
        return entry.size_bytes == (text.len() * 2) as u64;
    }
    if text.contains(char::REPLACEMENT_CHARACTER) {
        return false;
    }
    let min_bytes = text.len().min(text.encode_utf16().count() * 2);
    entry.size_bytes == (text.len() + min_bytes) as u64
}

struct SearchMatcher {
    needle: Vec<char>,
    failure: Vec<usize>,
    recent: VecDeque<char>,
}

impl SearchMatcher {
    fn new(query: &str) -> Self {
        let needle: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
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
        let recent = VecDeque::with_capacity(needle.len() + SNIPPET_CONTEXT_CHARS);
        Self {
            needle,
            failure,
            recent,
        }
    }

    fn find_in_representation(
        &mut self,
        data: &[u8],
        uti: &str,
        is_current: &mut impl FnMut() -> bool,
    ) -> Option<Option<SearchHit>> {
        if let Some(default_big_endian) = model::utf16_default_big_endian(uti) {
            self.find(
                model::utf16_chars(data, default_big_endian),
                false,
                is_current,
            )
        } else {
            let body = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
            if body.len() >= SEARCH_CANCEL_CHECK_CHARS {
                for chunk in body.chunks(256 * 1024) {
                    if !is_current() {
                        return None;
                    }
                    if !chunk.is_ascii() {
                        return self.find(model::utf8_chars(data, false), false, is_current);
                    }
                }
                return self.find_ascii(body, is_current);
            }
            self.find(model::utf8_chars(data, false), false, is_current)
        }
    }

    // In ASCII the folded offsets are the original byte offsets. Copy context
    // only when we have a match, even for very long lines without delimiters.
    fn find_ascii(
        &self,
        body: &[u8],
        is_current: &mut impl FnMut() -> bool,
    ) -> Option<Option<SearchHit>> {
        let first = self.needle[0];
        if !first.is_ascii() {
            return Some(None);
        }
        let mut matched = 0;
        for (block, bytes) in body.chunks(SEARCH_CANCEL_CHECK_CHARS).enumerate() {
            if !is_current() {
                return None;
            }
            if matched == 0
                && !bytes.contains(&(first as u8))
                && !bytes.contains(&(first.to_ascii_uppercase() as u8))
            {
                continue;
            }
            for (index, byte) in bytes.iter().enumerate() {
                if self.advance(&mut matched, byte.to_ascii_lowercase() as char) {
                    let end = block * SEARCH_CANCEL_CHECK_CHARS + index + 1;
                    let start = end - self.needle.len();
                    let left = start.saturating_sub(SNIPPET_CONTEXT_CHARS);
                    let right = body.len().min(end + SNIPPET_CONTEXT_CHARS);
                    return Some(Some(SearchHit {
                        snippet: String::from_utf8(body[left..right].to_vec()).expect("ASCII"),
                        range: start - left..end - left,
                        source: false,
                    }));
                }
            }
        }
        Some(None)
    }

    fn advance(&self, matched: &mut usize, lowercase: char) -> bool {
        while *matched > 0 && self.needle[*matched] != lowercase {
            *matched = self.failure[*matched - 1];
        }
        if self.needle[*matched] == lowercase {
            *matched += 1;
        }
        *matched == self.needle.len()
    }

    fn find(
        &mut self,
        mut chars: impl Iterator<Item = char>,
        source: bool,
        is_current: &mut impl FnMut() -> bool,
    ) -> Option<Option<SearchHit>> {
        self.recent.clear();
        let mut matched = 0;
        for (index, original) in chars.by_ref().enumerate() {
            if index.is_multiple_of(SEARCH_CANCEL_CHECK_CHARS) && !is_current() {
                return None;
            }
            if self.recent.len() == self.needle.len() + SNIPPET_CONTEXT_CHARS {
                self.recent.pop_front();
            }
            self.recent.push_back(original);
            if original.is_ascii() {
                if self.advance(&mut matched, original.to_ascii_lowercase()) {
                    return Some(Some(self.snippet(1, chars, source)));
                }
                continue;
            }
            for (index, lowercase) in original.to_lowercase().enumerate() {
                if self.advance(&mut matched, lowercase) {
                    return Some(Some(self.snippet(index + 1, chars, source)));
                }
            }
        }
        Some(None)
    }

    fn snippet(
        &self,
        lowercase_chars_in_last: usize,
        after: impl Iterator<Item = char>,
        source: bool,
    ) -> SearchHit {
        let mut before_last = self.needle.len().saturating_sub(lowercase_chars_in_last);
        let mut match_start = self.recent.len() - 1;
        for &original in self.recent.iter().rev().skip(1) {
            if before_last == 0 {
                break;
            }
            before_last = before_last.saturating_sub(original.to_lowercase().count());
            match_start -= 1;
        }

        let context_start = match_start.saturating_sub(SNIPPET_CONTEXT_CHARS);
        let mut recent = self.recent.iter().skip(context_start);
        let mut snippet: String = recent.by_ref().take(match_start - context_start).collect();
        let start = snippet.len();
        snippet.extend(recent);
        let end = snippet.len();
        snippet.extend(after.take(SNIPPET_CONTEXT_CHARS));
        SearchHit {
            snippet,
            range: start..end,
            source,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{decode_plain_text, Representation};

    #[test]
    fn malformed_payloads_have_the_same_text_as_preview() {
        let representations = [
            (UTI_UTF8_PLAIN_TEXT, b"\xef\xbb\xbfA\xe2\x82Z\xff".to_vec()),
            (
                UTI_UTF16_EXTERNAL_PLAIN_TEXT,
                vec![0xff, 0xfe, b'A', 0, 0, 0xd8, b'Z', 0, 0xff],
            ),
        ];
        for (uti, data) in representations {
            let text = decode_plain_text(Representation {
                uti: uti.to_owned(),
                data: data.clone(),
            });
            let query = "\u{fffd}z\u{fffd}";
            let hit = SearchMatcher::new(query)
                .find_in_representation(&data, uti, &mut || true)
                .unwrap()
                .unwrap();
            assert_eq!(hit.snippet, text);
            assert_eq!(
                hit.snippet.get(hit.range.clone()),
                Some("\u{fffd}Z\u{fffd}")
            );
            assert!(!format!("{hit:?}").contains(&text));
        }
    }

    #[test]
    fn ascii_search_preserves_context_and_case_across_blocks() {
        let text = format!(
            "{}aAaAb{}",
            "x".repeat(SEARCH_CANCEL_CHECK_CHARS - 2),
            "y".repeat(50)
        );
        let mut matcher = SearchMatcher::new("AAAb");
        let expected = matcher.find(text.chars(), false, &mut || true);
        let bytes = [b"\xef\xbb\xbf".as_slice(), text.as_bytes()].concat();
        assert_eq!(
            matcher.find_in_representation(&bytes, UTI_UTF8_PLAIN_TEXT, &mut || true),
            expected
        );
        let mut checks = 0;
        assert_eq!(
            matcher.find_in_representation(&bytes, UTI_UTF8_PLAIN_TEXT, &mut || {
                checks += 1;
                checks < 3
            }),
            None
        );
    }
}
