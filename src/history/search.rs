use std::collections::VecDeque;
use std::fmt;
use std::ops::Range;

use rusqlite::{params, Statement};

use super::{readable, search_entry_from_row, History, REPRESENTATION_AAD};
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
                    summary_header, summary, size_bytes, has_text, summary_complete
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
            let Some((summary, summary_complete)) =
                readable(search_entry_from_row(row, &self.cipher))?
            else {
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
                    summary_complete,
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
        summary_complete: bool,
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

        if summary.has_text && !(summary_complete || complete_summary(summary)) {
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
                let uti = super::row_str(row, 0)?;
                let header = super::row_blob(row, 1)?;
                let data: Vec<u8> = row.get(2)?;
                let plaintext = self.cipher.open(REPRESENTATION_AAD, header, data);
                if !is_current() {
                    return Ok(None);
                }
                let Some(plaintext) = readable(plaintext)? else {
                    continue;
                };
                let hit = matcher.find_in_representation(&plaintext, uti, is_current);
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

const UTF8_CHUNK_BYTES: usize = 256 * 1024;

fn is_uncased_cjk(ch: char) -> bool {
    matches!(
        ch,
        '\u{3040}'..='\u{30FF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7A3}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{2FFFF}'
    )
}

fn char_lowercase_len(ch: char) -> usize {
    if ch.is_ascii() || is_uncased_cjk(ch) {
        1
    } else {
        ch.to_lowercase().count()
    }
}

fn extend_utf8_chars(out: &mut String, data: &[u8], mut remaining: usize) {
    for chunk in data.utf8_chunks() {
        if remaining == 0 {
            return;
        }
        for ch in chunk.valid().chars() {
            out.push(ch);
            remaining -= 1;
            if remaining == 0 {
                return;
            }
        }
        if !chunk.invalid().is_empty() {
            out.push(char::REPLACEMENT_CHARACTER);
            remaining -= 1;
        }
    }
}

fn utf8_snippet_from_body(
    body: &[u8],
    end: usize,
    lc_in_last: usize,
    needle_len: usize,
    source: bool,
) -> SearchHit {
    let prefix = std::str::from_utf8(&body[..end]).expect("valid UTF-8 prefix");
    let mut before = prefix.char_indices().rev();
    let Some((last_start, _)) = before.next() else {
        return SearchHit {
            snippet: String::new(),
            range: 0..0,
            source,
        };
    };
    let mut match_start = last_start;
    let mut remaining = needle_len.saturating_sub(lc_in_last);
    for (pos, ch) in before {
        if remaining == 0 {
            break;
        }
        remaining = remaining.saturating_sub(char_lowercase_len(ch));
        match_start = pos;
    }
    let context_start = prefix[..match_start]
        .char_indices()
        .rev()
        .nth(SNIPPET_CONTEXT_CHARS - 1)
        .map_or(0, |(pos, _)| pos);
    let mut snippet = prefix[context_start..].to_owned();
    let range = (match_start - context_start)..snippet.len();
    extend_utf8_chars(&mut snippet, &body[end..], SNIPPET_CONTEXT_CHARS);
    SearchHit {
        snippet,
        range,
        source,
    }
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
            return self.find(
                model::utf16_chars(data, default_big_endian),
                false,
                is_current,
            );
        }
        let body = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
        let mut offset = 0usize;
        let mut matched = 0usize;
        let mut checked_chars = 0usize;
        for chunk in body.utf8_chunks() {
            let valid = chunk.valid();
            let mut local = 0usize;
            while local < valid.len() {
                if !is_current() {
                    return None;
                }
                let local_end = if valid.len() - local <= UTF8_CHUNK_BYTES {
                    valid.len()
                } else {
                    let mut candidate = valid.floor_char_boundary(local + UTF8_CHUNK_BYTES);
                    if candidate == local {
                        candidate = valid.ceil_char_boundary(local + 1);
                    }
                    candidate
                };
                let sub = &valid[local..local_end];
                if sub.is_ascii() {
                    let hit = self.find_ascii_chunk(
                        body,
                        offset + local,
                        offset + local_end,
                        &mut matched,
                        is_current,
                    )?;
                    if hit.is_some() {
                        return Some(hit);
                    }
                } else {
                    for (pos, original) in sub.char_indices() {
                        if checked_chars.is_multiple_of(SEARCH_CANCEL_CHECK_CHARS) && !is_current()
                        {
                            return None;
                        }
                        checked_chars += 1;
                        if original.is_ascii() {
                            if self.advance(&mut matched, original.to_ascii_lowercase()) {
                                let end = offset + local + pos + 1;
                                return Some(Some(utf8_snippet_from_body(
                                    body,
                                    end,
                                    1,
                                    self.needle.len(),
                                    false,
                                )));
                            }
                        } else if is_uncased_cjk(original) {
                            if self.advance(&mut matched, original) {
                                let end = offset + local + pos + original.len_utf8();
                                return Some(Some(utf8_snippet_from_body(
                                    body,
                                    end,
                                    1,
                                    self.needle.len(),
                                    false,
                                )));
                            }
                        } else {
                            for (lc_idx, lowercase) in original.to_lowercase().enumerate() {
                                if self.advance(&mut matched, lowercase) {
                                    let end = offset + local + pos + original.len_utf8();
                                    return Some(Some(utf8_snippet_from_body(
                                        body,
                                        end,
                                        lc_idx + 1,
                                        self.needle.len(),
                                        false,
                                    )));
                                }
                            }
                        }
                    }
                }
                local = local_end;
            }
            if !chunk.invalid().is_empty() {
                // Rare malformed UTF-8 payload: reuse the exact lossy char iterator.
                return self.find(model::utf8_chars(data, false), false, is_current);
            }
            offset += valid.len();
        }
        Some(None)
    }

    // In ASCII the folded offsets are the original byte offsets. Copy context
    // only when we have a match, even for very long lines without delimiters.
    fn find_ascii_chunk(
        &self,
        body: &[u8],
        chunk_start: usize,
        chunk_end: usize,
        matched: &mut usize,
        is_current: &mut impl FnMut() -> bool,
    ) -> Option<Option<SearchHit>> {
        let first = self.needle[0];
        let chunk = &body[chunk_start..chunk_end];
        if !first.is_ascii() {
            // A match that began in a preceding non-ASCII chunk may finish here;
            // once `matched` drops to 0, no match can start inside pure ASCII.
            if *matched == 0 {
                return Some(None);
            }
            for (index, byte) in chunk.iter().enumerate() {
                if index.is_multiple_of(SEARCH_CANCEL_CHECK_CHARS) && !is_current() {
                    return None;
                }
                if self.advance(matched, byte.to_ascii_lowercase() as char) {
                    let end = chunk_start + index + 1;
                    return Some(Some(utf8_snippet_from_body(
                        body,
                        end,
                        1,
                        self.needle.len(),
                        false,
                    )));
                }
                if *matched == 0 {
                    return Some(None);
                }
            }
            return Some(None);
        }
        let first_lower = first as u8;
        let first_upper = first
            .is_ascii_alphabetic()
            .then(|| first_lower.to_ascii_uppercase());
        for (block, bytes) in chunk.chunks(SEARCH_CANCEL_CHECK_CHARS).enumerate() {
            if !is_current() {
                return None;
            }
            if *matched == 0
                && !bytes.contains(&first_lower)
                && !first_upper.is_some_and(|upper| bytes.contains(&upper))
            {
                continue;
            }
            for (index, byte) in bytes.iter().enumerate() {
                if self.advance(matched, byte.to_ascii_lowercase() as char) {
                    let end = chunk_start + block * SEARCH_CANCEL_CHECK_CHARS + index + 1;
                    return Some(Some(utf8_snippet_from_body(
                        body,
                        end,
                        1,
                        self.needle.len(),
                        false,
                    )));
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

    #[test]
    fn ascii_search_handles_digits_punctuation_and_late_non_ascii_without_losing_matches() {
        let digit_text = format!(
            "{}42-99{}",
            "x".repeat(SEARCH_CANCEL_CHECK_CHARS + 10),
            "y".repeat(40)
        );
        let hit = SearchMatcher::new("42-99")
            .find_in_representation(digit_text.as_bytes(), UTI_UTF8_PLAIN_TEXT, &mut || true)
            .unwrap()
            .unwrap();
        assert_eq!(&hit.snippet[hit.range], "42-99");

        // >256 KiB ASCII prefix followed by a non-ASCII tail.
        let mut mixed = "a".repeat(256 * 1024);
        mixed.push_str("NEEDLE中文");
        let bytes = mixed.as_bytes();

        // Match right at the chunk boundary with right context in the non-ASCII chunk.
        let mut matcher = SearchMatcher::new("aaaaneedle");
        let hit = matcher
            .find_in_representation(bytes, UTI_UTF8_PLAIN_TEXT, &mut || true)
            .unwrap()
            .unwrap();
        assert_eq!(&hit.snippet[hit.range], "aaaaNEEDLE");
        assert!(hit.snippet.ends_with("中文"));

        // Match crossing from the ASCII chunk into a non-ASCII character.
        let mut cross_matcher = SearchMatcher::new("needle中");
        let cross_hit = cross_matcher
            .find_in_representation(bytes, UTI_UTF8_PLAIN_TEXT, &mut || true)
            .unwrap()
            .unwrap();
        assert_eq!(&cross_hit.snippet[cross_hit.range], "NEEDLE中");
        assert!(cross_hit.snippet.starts_with(&"a".repeat(SNIPPET_CONTEXT_CHARS)));

        // Non-ASCII query misses cleanly.
        assert_eq!(
            SearchMatcher::new("不存在")
                .find_in_representation(bytes, UTI_UTF8_PLAIN_TEXT, &mut || true),
            Some(None)
        );

        // Early ASCII match with non-ASCII right context at the 256 KiB boundary.
        let mut boundary_right = "a".repeat(256 * 1024 - 10);
        boundary_right.push_str("HIT");
        boundary_right.push_str(&"a".repeat(7));
        boundary_right.push_str("中文尾");
        let right_hit = SearchMatcher::new("hit")
            .find_in_representation(boundary_right.as_bytes(), UTI_UTF8_PLAIN_TEXT, &mut || true)
            .unwrap()
            .unwrap();
        assert_eq!(&right_hit.snippet[right_hit.range], "HIT");
        assert!(right_hit.snippet.contains("中文尾"));
    }

    #[test]
    fn utf8_search_reenters_ascii_fast_path_handles_cjk_and_expanding_case() {
        // Non-ASCII prefix followed by >256 KiB ASCII chunk, then non-ASCII match.
        let mut text = "前导中文".to_owned();
        text.push_str(&"x".repeat(300 * 1024));
        text.push_str("NEEDLE目标");
        let bytes = text.as_bytes();

        let hit = SearchMatcher::new("needle目")
            .find_in_representation(bytes, UTI_UTF8_PLAIN_TEXT, &mut || true)
            .unwrap()
            .unwrap();
        assert_eq!(&hit.snippet[hit.range], "NEEDLE目");
        assert!(hit.snippet.ends_with("标"));

        // Non-ASCII query starting right before an ASCII chunk matches cleanly.
        let cross = format!("前导中文ab{}", "z".repeat(256 * 1024));
        let cross_hit = SearchMatcher::new("文AB")
            .find_in_representation(cross.as_bytes(), UTI_UTF8_PLAIN_TEXT, &mut || true)
            .unwrap()
            .unwrap();
        assert_eq!(&cross_hit.snippet[cross_hit.range], "文ab");

        // Multi-char lowercase expansion ('İ' -> "i\u{307}") across snippet boundary.
        let expanding = format!("{}İTail{}", "中".repeat(40), "尾".repeat(40));
        let exp_hit = SearchMatcher::new("i\u{307}tail")
            .find_in_representation(expanding.as_bytes(), UTI_UTF8_PLAIN_TEXT, &mut || true)
            .unwrap()
            .unwrap();
        assert_eq!(&exp_hit.snippet[exp_hit.range], "İTail");
        assert_eq!(exp_hit.snippet.chars().take(32).filter(|&c| c == '中').count(), 32);
        assert_eq!(exp_hit.snippet.chars().rev().take(32).filter(|&c| c == '尾').count(), 32);

        // Literal U+FEFF inside the right context is preserved (not stripped as a BOM).
        let literal_bom = "prefixHIT\u{feff}after";
        let bom_hit = SearchMatcher::new("hit")
            .find_in_representation(literal_bom.as_bytes(), UTI_UTF8_PLAIN_TEXT, &mut || true)
            .unwrap()
            .unwrap();
        assert_eq!(bom_hit.snippet, literal_bom);
        assert_eq!(&bom_hit.snippet[bom_hit.range], "HIT");
    }

    #[test]
    fn uncased_cjk_ranges_have_no_lowercase_mappings() {
        for range in [
            '\u{3040}'..='\u{30FF}',
            '\u{3400}'..='\u{4DBF}',
            '\u{4E00}'..='\u{9FFF}',
            '\u{AC00}'..='\u{D7A3}',
            '\u{F900}'..='\u{FAFF}',
        ] {
            for ch in range {
                assert!(ch.to_lowercase().eq(std::iter::once(ch)), "unexpected mapping for {ch:?}");
            }
        }
    }
}
