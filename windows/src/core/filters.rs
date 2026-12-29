//! Filter parsing and matching.
//!
//! A search box accepts `@source`, `#kind` and `#day` tokens next to free
//! text. Parsing is pure: it never touches storage, so the same parser runs
//! for panel input and for tests.

use clipmini::{EntryKind, EntrySummary, SaveMode};
use std::ops::Range;

use crate::platform::process::{app_name, app_names, known_app_names};
use crate::platform::time::start_of_day;

/// Entry kinds exposed as filters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Rich,
    Image,
    Table,
}

impl Kind {
    pub fn from_entry(entry: &EntrySummary) -> Self {
        match entry.kind {
            EntryKind::Image => Self::Image,
            EntryKind::RichText => Self::Rich,
            EntryKind::Text if entry.mode == SaveMode::TableText => Self::Table,
            EntryKind::Text => Self::Text,
        }
    }
}

/// Calendar filters resolved against the local day.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Day {
    Today,
    Yesterday,
}

impl Day {
    fn range(self, now_ms: i64) -> std::ops::Range<i64> {
        let today = start_of_day(now_ms);
        match self {
            Self::Today => today..i64::MAX,
            Self::Yesterday => start_of_day(today.saturating_sub(1))..today,
        }
    }
}

/// One parsed filter token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Filter {
    Kind(Kind),
    Day(Day),
    Source(String),
}

const KIND_ALIASES: &[(&str, Kind)] = &[
    ("text", Kind::Text),
    ("文本", Kind::Text),
    ("rich", Kind::Rich),
    ("richtext", Kind::Rich),
    ("rich-text", Kind::Rich),
    ("富文本", Kind::Rich),
    ("image", Kind::Image),
    ("images", Kind::Image),
    ("img", Kind::Image),
    ("图片", Kind::Image),
    ("table", Kind::Table),
    ("tables", Kind::Table),
    ("表格", Kind::Table),
];

const DAY_ALIASES: &[(&str, Day)] = &[
    ("today", Day::Today),
    ("今天", Day::Today),
    ("yesterday", Day::Yesterday),
    ("昨天", Day::Yesterday),
];

/// Resolves a `#name` token. Unknown names are not filters and stay in the
/// free-text query.
pub fn named_filter(name: &str) -> Option<Filter> {
    if let Some((_, kind)) = KIND_ALIASES
        .iter()
        .find(|(alias, _)| alias.eq_ignore_ascii_case(name))
    {
        return Some(Filter::Kind(*kind));
    }
    DAY_ALIASES
        .iter()
        .find(|(alias, _)| alias.eq_ignore_ascii_case(name))
        .map(|(_, day)| Filter::Day(*day))
}

/// Active filters. Each slot holds at most one value; a later token for the
/// same slot replaces the earlier one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filters {
    pub kind: Option<Kind>,
    pub day: Option<Day>,
    pub source: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterSpans {
    pub kind: Vec<Range<usize>>,
    pub day: Vec<Range<usize>>,
    pub source: Vec<Range<usize>>,
}

/// Known executable names whose localized aliases live in `platform::process::APP_NAMES`.
const KNOWN_ALIAS_EXES: &[&str] = &[
    "excel.exe",
    "winword.exe",
    "et.exe",
    "wps.exe",
    "notepad.exe",
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "code.exe",
    "windowsterminal.exe",
    "wt.exe",
    "explorer.exe",
    "1password.exe",
    "bitwarden.exe",
];

impl Filters {
    #[cfg(test)]
    pub fn parse_query(query: &str) -> (String, Self) {
        Self::parse_query_with_sources(query, &[])
    }

    pub fn parse_query_with_sources(query: &str, sources: &[String]) -> (String, Self) {
        let (text, filters, _) = Self::parse_with_spans(query, sources);
        (text, filters)
    }

    pub fn parse_with_spans(query: &str, sources: &[String]) -> (String, Self, FilterSpans) {
        let mut filters = Self::default();
        let mut spans = FilterSpans::default();
        let mut text = String::with_capacity(query.len());
        let mut pos = 0;
        while pos < query.len() {
            let rest = &query[pos..];
            let ch = rest.chars().next().unwrap();
            if ch.is_whitespace() {
                text.push(ch);
                pos += ch.len_utf8();
                continue;
            }
            let word_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let token = if let Some(input) = rest.strip_prefix('@') {
                source_prefix(input, sources)
                    .map(|(name, tail)| (Filter::Source(name), rest.len() - tail.len()))
            } else {
                rest[..word_len]
                    .strip_prefix('#')
                    .and_then(named_filter)
                    .map(|f| (f, word_len))
            };
            if let Some((filter, len)) = token {
                let range = pos..pos + len;
                match filter {
                    Filter::Kind(kind) => {
                        filters.kind = Some(kind);
                        spans.kind.push(range);
                    }
                    Filter::Day(day) => {
                        filters.day = Some(day);
                        spans.day.push(range);
                    }
                    Filter::Source(name) => {
                        filters.source = Some(name);
                        spans.source.push(range);
                    }
                }
                pos += len;
                // Consume just the token separator, leaving intentional spaces intact.
                if let Some(separator) = query[pos..].chars().next() {
                    pos += separator.len_utf8();
                } else if text.ends_with(char::is_whitespace) {
                    text.pop();
                }
            } else if let Some((literal, tail)) = quoted(rest) {
                text.push_str(&literal);
                pos = query.len() - tail.len();
            } else {
                unescape(&rest[..word_len], &mut text);
                pos += word_len;
            }
        }
        (text, filters, spans)
    }

    pub fn is_empty(&self) -> bool {
        self.kind.is_none() && self.day.is_none() && self.source.is_none()
    }

    pub fn contains(&self, filter: &Filter) -> bool {
        match filter {
            Filter::Kind(kind) => self.kind == Some(*kind),
            Filter::Day(day) => self.day == Some(*day),
            Filter::Source(source) => self
                .source
                .as_deref()
                .is_some_and(|s| source_eq_folded(s, source)),
        }
    }

    /// Precomputes calendar bounds, case-folded source substring, and matched
    /// static app-name aliases once per search so matching every row avoids
    /// Win32 timezone calls and per-row allocations.
    pub fn compile(&self, now_ms: i64) -> CompiledFilters {
        let folded_source = self
            .source
            .as_deref()
            .map(|s| folded(s.trim()).collect::<String>());
        let matched_alias_exes = match folded_source.as_deref() {
            Some(needle) if !needle.is_empty() => KNOWN_ALIAS_EXES
                .iter()
                .enumerate()
                .fold(0u32, |mask, (idx, exe)| {
                    if app_names(exe)
                        .iter()
                        .any(|name| contains_folded(name, needle))
                    {
                        mask | (1u32 << idx)
                    } else {
                        mask
                    }
                }),
            _ => 0,
        };
        CompiledFilters {
            kind: self.kind,
            day_range: self.day.map(|day| day.range(now_ms)),
            folded_source,
            matched_alias_exes,
        }
    }

    /// Intersects kind, source and calendar filters. `now_ms` anchors "today"
    /// so callers keep one clock reading for a whole result set.
    #[cfg(test)]
    pub fn matches(&self, entry: &EntrySummary, now_ms: i64) -> bool {
        self.compile(now_ms).matches(entry)
    }
}

/// Precompiled [`Filters`] ready for matching across a full result set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledFilters {
    pub kind: Option<Kind>,
    pub day_range: Option<Range<i64>>,
    pub folded_source: Option<String>,
    matched_alias_exes: u32,
}

impl CompiledFilters {
    pub fn matches(&self, entry: &EntrySummary) -> bool {
        self.kind.is_none_or(|kind| kind == Kind::from_entry(entry))
            && self
                .folded_source
                .as_deref()
                .is_none_or(|needle| self.matches_source(entry.source_app.as_deref(), needle))
            && self
                .day_range
                .as_ref()
                .is_none_or(|range| range.contains(&entry.created_at))
    }

    fn matches_source(&self, stored: Option<&str>, needle: &str) -> bool {
        let Some(stored) = stored else {
            return false;
        };
        if needle.is_empty() {
            return false;
        }
        if contains_folded(stored, needle) {
            return true;
        }
        if self.matched_alias_exes == 0 {
            return false;
        }
        let file = stored.rsplit(['\\', '/']).next().unwrap_or(stored);
        KNOWN_ALIAS_EXES.iter().enumerate().any(|(idx, exe)| {
            (self.matched_alias_exes & (1u32 << idx)) != 0 && exe.eq_ignore_ascii_case(file)
        })
    }
}

fn unescape(input: &str, text: &mut String) {
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && matches!(chars.peek(), Some('@' | '#' | '"' | '\\')) {
            text.push(chars.next().unwrap());
        } else {
            text.push(ch);
        }
    }
}

fn quoted(input: &str) -> Option<(String, &str)> {
    let body = input.strip_prefix('"')?;
    let mut chars = body.char_indices();
    while let Some((pos, ch)) = chars.next() {
        if ch == '\\' {
            chars.next();
        } else if ch == '"' {
            let tail = &body[pos + 1..];
            if !tail.is_empty() && !tail.starts_with(char::is_whitespace) {
                return None;
            }
            let mut literal = String::new();
            unescape(&body[..pos], &mut literal);
            return Some((literal, tail));
        }
    }
    None
}

fn folded(input: &str) -> impl Iterator<Item = char> + '_ {
    input.chars().flat_map(char::to_lowercase).flat_map(|c| {
        let first = match c {
            'ß' => 's',
            'ς' => 'σ',
            other => other,
        };
        std::iter::once(first).chain((c == 'ß').then_some('s'))
    })
}

/// Convert raw snapshot paths into display names, keeping the newest spelling.
pub fn normalize_source_candidates(sources: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    sources
        .iter()
        .filter_map(|source| {
            let name = app_name(std::path::Path::new(source)).unwrap_or_else(|| source.clone());
            let name = name.trim();
            (!name.is_empty() && seen.insert(folded(name).collect::<String>()))
                .then(|| name.to_owned())
        })
        .collect()
}

pub fn source_eq_folded(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        folded(a).eq(folded(b))
    }
}

/// Match complete words and return a byte offset in the original input,
/// independent of the number of bytes produced by case folding.
pub fn source_prefix<'a>(input: &'a str, sources: &[String]) -> Option<(String, &'a str)> {
    if input.starts_with('"') {
        return quoted(input).filter(|(name, _)| !name.trim().is_empty());
    }
    let first = input.find(char::is_whitespace).unwrap_or(input.len());
    if first == 0 {
        return None;
    }
    let matching_length = |name: &str| {
        if !name.contains(char::is_whitespace) {
            return None;
        }
        let mut expected = folded(name).peekable();
        for (index, ch) in input.char_indices() {
            if expected.peek().is_none() {
                return ch.is_whitespace().then_some(index);
            }
            if !folded(&input[index..index + ch.len_utf8()]).all(|c| expected.next() == Some(c)) {
                return None;
            }
        }
        expected.next().is_none().then_some(input.len())
    };
    let end = if first == input.len() {
        first
    } else {
        known_app_names()
            .filter_map(matching_length)
            .chain(sources.iter().filter_map(|name| matching_length(name)))
            .max()
            .unwrap_or(first)
    };
    let mut name = String::new();
    unescape(&input[..end], &mut name);
    Some((name, &input[end..]))
}

fn quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', r"\\").replace('"', "\\\""))
}

pub fn source_token(name: &str) -> String {
    if name.contains(char::is_whitespace) || name.contains(['\\', '"']) {
        format!("@{}", quote(name))
    } else {
        format!("@{name}")
    }
}

pub fn has_active_query_or_filters(query: &str, filters: &Filters) -> bool {
    !query.is_empty() || !filters.is_empty()
}

pub fn syntax_to_literal(query: &str, sources: &[String]) -> (String, Filters) {
    Filters::parse_query_with_sources(query, sources)
}

pub fn literal_to_syntax(text: &str, filters: &Filters) -> String {
    let mut tokens = Vec::new();
    if let Some(kind) = filters.kind {
        tokens.push(
            match kind {
                Kind::Text => "#text",
                Kind::Rich => "#rich",
                Kind::Table => "#table",
                Kind::Image => "#image",
            }
            .to_owned(),
        );
    }
    if let Some(day) = filters.day {
        tokens.push(
            match day {
                Day::Today => "#today",
                Day::Yesterday => "#yesterday",
            }
            .to_owned(),
        );
    }
    if let Some(source) = &filters.source {
        tokens.push(format!("@{}", quote(source)));
    }
    if !text.is_empty() {
        tokens.push(quote(text));
    }
    tokens.join(" ")
}

/// Toggle a menu token, preserving the spelling and escapes of unrelated input.
pub fn apply_filter(query: &str, token: &str, sources: &[String]) -> String {
    let (_, active, spans) = Filters::parse_with_spans(query, sources);
    let (_, selected) = Filters::parse_query_with_sources(token, sources);
    let clear = token.is_empty();
    let mut ranges = Vec::new();
    let mut add = false;
    if clear || selected.kind.is_some() {
        ranges.extend(spans.kind);
        add |= selected.kind != active.kind;
    }
    if clear || selected.day.is_some() {
        ranges.extend(spans.day);
        add |= selected.day != active.day;
    }
    ranges.extend(spans.source);
    if clear || selected.source.is_some() {
        add |= selected
            .source
            .is_some_and(|name| !active.contains(&Filter::Source(name)));
    }
    let mut result = query.to_owned();
    ranges.sort_unstable_by_key(|r| r.start);
    for mut range in ranges.into_iter().rev() {
        if !clear && query[range.clone()].starts_with('@') && !token.starts_with('@') {
            let name = &query[range.start + 1..range.end];
            if !name.starts_with('"')
                && source_prefix(&result[range.start + 1..], sources)
                    .is_some_and(|(_, tail)| result.len() - tail.len() > range.end)
            {
                let mut decoded = String::new();
                unescape(name, &mut decoded);
                result.replace_range(range, &format!("@{}", quote(&decoded)));
            }
            continue;
        }
        if let Some(ch) = result[range.end..]
            .chars()
            .next()
            .filter(|c| c.is_whitespace())
        {
            range.end += ch.len_utf8();
        } else if let Some(ch) = result[..range.start]
            .chars()
            .next_back()
            .filter(|c| c.is_whitespace())
        {
            range.start -= ch.len_utf8();
        }
        result.replace_range(range, "");
    }
    if add && !clear {
        if !result.is_empty() {
            result.push(' ');
        }
        result.push_str(token);
    }
    result
}

fn contains_folded(haystack: &str, needle: &str) -> bool {
    if haystack.is_ascii() {
        if !needle.is_ascii() {
            return false;
        }
        return haystack
            .as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle.as_bytes()));
    }
    folded(haystack).collect::<String>().contains(needle)
}

#[cfg(test)]
pub fn source_matches(stored: Option<&str>, needle: &str) -> bool {
    let needle: String = folded(needle.trim()).collect();
    source_matches_folded(stored, &needle)
}

#[cfg(test)]
pub fn source_matches_folded(stored: Option<&str>, needle: &str) -> bool {
    let Some(stored) = stored else {
        return false;
    };
    if needle.is_empty() {
        return false;
    }
    if contains_folded(stored, needle) {
        return true;
    }
    // The full path already includes both the executable name and its stem.
    let file = stored.rsplit(['\\', '/']).next().unwrap_or(stored);
    app_names(file)
        .iter()
        .any(|name| contains_folded(name, needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(
        created_at: i64,
        kind: EntryKind,
        mode: SaveMode,
        source: Option<&str>,
    ) -> EntrySummary {
        EntrySummary {
            id: 1,
            created_at,
            source_app: source.map(str::to_owned),
            kind,
            mode,
            summary: String::new(),
            size_bytes: 0,
            has_text: false,
        }
    }

    #[test]
    fn escaped_syntax_spaces_and_literal_mode_round_trip() {
        let (text, filters) =
            Filters::parse_query(r##"  \@name  \#text \" \\ "#today @app" #rich"##);
        assert_eq!(text, r#"  @name  #text " \ #today @app"#);
        assert_eq!(filters.kind, Some(Kind::Rich));
        for literal in [
            "",
            "   ",
            " a  b  ",
            r#""@test" \#text \\ #today"#,
            "\t@Google Chrome\n",
        ] {
            let filters = Filters {
                kind: Some(Kind::Text),
                day: Some(Day::Today),
                source: Some(r#"a "b" \c"#.into()),
            };
            assert_eq!(
                syntax_to_literal(&literal_to_syntax(literal, &filters), &[]),
                (literal.into(), filters.clone())
            );
            assert!(has_active_query_or_filters(literal, &filters));
        }
        assert!(!has_active_query_or_filters("", &Filters::default()));
    }

    #[test]
    fn unicode_source_boundaries_and_duplicate_menu_edits() {
        let names = normalize_source_candidates(&[
            r"C:\Apps\Éditeur Pro.exe".into(),
            "éditeur pro".into(),
            "Second".into(),
        ]);
        assert_eq!(names, ["Éditeur Pro", "Second"]);
        for (name, typed) in [
            ("Éditeur Pro", "éditeur pro"),
            ("İ Pro", "i\u{307} Pro"),
            ("Straße Tools", "STRASSE tools"),
            ("K Tools", "k tools"),
        ] {
            let sources = [name.to_owned()];
            let query = format!("@{typed} next");
            let (text, filters) = Filters::parse_query_with_sources(&query, &sources);
            assert_eq!(text, "next");
            assert!(filters.contains(&Filter::Source(name.into())));
            assert_eq!(apply_filter(&query, &source_token(name), &sources), "next");
            assert_eq!(
                Filters::parse_query_with_sources(&format!("@{typed}x"), &sources)
                    .1
                    .source
                    .unwrap(),
                typed.split_once(' ').unwrap().0
            );
        }
        assert_eq!(
            apply_filter("@Google #text Chrome", "#text", &[]),
            r#"@"Google" Chrome"#
        );
        assert_eq!(
            apply_filter("#image a  b #text #text", "#text", &[]),
            "a  b"
        );
        assert_eq!(
            apply_filter("#image a  b #text #text", "#table", &[]),
            "a  b #table"
        );
        assert_eq!(apply_filter("@a #text @b #today hi", "", &[]), "hi");
    }

    #[test]
    fn aliases_cover_kinds_and_days() {
        for (name, kind) in [
            ("text", Kind::Text),
            ("文本", Kind::Text),
            ("rich", Kind::Rich),
            ("RichText", Kind::Rich),
            ("rich-text", Kind::Rich),
            ("富文本", Kind::Rich),
            ("image", Kind::Image),
            ("IMAGES", Kind::Image),
            ("图片", Kind::Image),
            ("table", Kind::Table),
            ("表格", Kind::Table),
        ] {
            assert_eq!(named_filter(name), Some(Filter::Kind(kind)), "{name}");
        }
        for (name, day) in [
            ("today", Day::Today),
            ("Today", Day::Today),
            ("今天", Day::Today),
            ("yesterday", Day::Yesterday),
            ("昨天", Day::Yesterday),
        ] {
            assert_eq!(named_filter(name), Some(Filter::Day(day)), "{name}");
        }
        assert_eq!(named_filter("tomorrow"), None);
        assert_eq!(named_filter("rich text"), None);
    }

    #[test]
    fn parse_query_strips_known_tokens_and_keeps_unknown_ones() {
        let (text, filters) = Filters::parse_query("  hello #图片 @chrome world #nope @ # ");
        assert_eq!(text, "  hello world #nope @ # ");
        assert_eq!(filters.kind, Some(Kind::Image));
        assert_eq!(filters.source.as_deref(), Some("chrome"));
        assert_eq!(filters.day, None);

        let (text, filters) = Filters::parse_query("#今天 #yesterday 报告");
        assert_eq!(text, "报告");
        // Later tokens replace earlier values, never accumulate.
        assert_eq!(filters.day, Some(Day::Yesterday));
    }

    #[test]
    fn source_matches_paths_stems_and_localized_names_by_substring() {
        for query in ["wps", "WPS 表格", "表格", "SpReAdShEeTs", "et.exe"] {
            assert!(source_matches(Some(r"C:\Apps\ET.EXE"), query), "{query}");
        }
        assert!(source_matches(Some("wps.exe"), "wps"));
        for query in [
            "chrome",
            "CHROME.EXE",
            "Google Chrome",
            "oogle",
            r"apps\chr",
        ] {
            assert!(
                source_matches(Some(r"C:\Apps\chrome.exe"), query),
                "{query}"
            );
        }
        assert!(source_matches(Some("notepad.exe"), "记事本"));
        assert!(source_matches(Some("WPS 表格"), "表格"));
        assert!(source_matches(Some("xcode.exe"), "code"));
        assert!(!source_matches(Some("chrome.exe"), "wps"));
        assert!(!source_matches(None, "chrome"));
        assert!(!source_matches(Some("chrome.exe"), " "));
    }

    #[test]
    fn quoted_and_known_sources_preserve_keywords_and_filters() {
        for (token, name, file) in [
            (r#"@"Google Chrome""#, "Google Chrome", "chrome.exe"),
            ("@Google Chrome", "Google Chrome", "chrome.exe"),
            ("@chrome", "chrome", "chrome.exe"),
            (r#"@"WPS 表格""#, "WPS 表格", "et.exe"),
            ("@wps spreadsheets", "wps spreadsheets", "et.exe"),
            ("@wps", "wps", "et.exe"),
            ("@Visual Studio Code", "Visual Studio Code", "code.exe"),
        ] {
            let (text, filters) = Filters::parse_query(&format!("one #text {token} two #today"));
            assert_eq!(text, "one two", "{token}");
            assert_eq!(filters.source.as_deref(), Some(name));
            assert_eq!(filters.kind, Some(Kind::Text));
            assert_eq!(filters.day, Some(Day::Today));
            assert!(source_matches(
                Some(file),
                filters.source.as_deref().unwrap()
            ));
        }
    }

    #[test]
    fn source_menu_tokens_round_trip_and_last_source_wins() {
        for name in [
            "WPS 表格",
            "Google Chrome",
            "Editor",
            "My  Editor",
            r"C:\My Apps\Tool.exe",
        ] {
            let token = source_token(name);
            let (text, filters) = Filters::parse_query(&format!("@old report {token} #图片"));
            assert_eq!(text, "report");
            assert_eq!(filters.source.as_deref(), Some(name));
            assert_eq!(filters.kind, Some(Kind::Image));
        }
        let sources = ["My Editor".into(), "My Editor Pro".into()];
        let (text, filters) = Filters::parse_query_with_sources("@my Editor Pro notes", &sources);
        assert_eq!(text, "notes");
        assert_eq!(filters.source.as_deref(), Some("my Editor Pro"));
        let (text, filters) = Filters::parse_query("@Google Chromebooks");
        assert_eq!(text, "Chromebooks");
        assert_eq!(filters.source.as_deref(), Some("Google"));
        for query in ["@", r#"@"""#, r#"@"unfinished name"#] {
            assert_eq!(
                Filters::parse_query(query),
                (query.to_owned(), Filters::default())
            );
        }
    }

    #[test]
    fn kind_source_and_calendar_filters_intersect() {
        let now = start_of_day(clipmini::now_millis()) + 12 * 3_600_000;
        let today = now;
        let yesterday = start_of_day(now) - 1;

        let mut filters = Filters::default();
        assert!(filters.matches(
            &entry(today, EntryKind::Text, SaveMode::TableText, None),
            now
        ));

        filters.kind = Some(Kind::Table);
        assert!(filters.matches(
            &entry(today, EntryKind::Text, SaveMode::TableText, None),
            now
        ));
        assert!(!filters.matches(
            &entry(today, EntryKind::Text, SaveMode::Standard, None),
            now
        ));
        assert!(!filters.matches(
            &entry(today, EntryKind::RichText, SaveMode::Standard, None),
            now
        ));

        filters.source = Some("chrome".into());
        assert!(filters.matches(
            &entry(
                today,
                EntryKind::Text,
                SaveMode::TableText,
                Some(r"C:\Apps\chrome.exe")
            ),
            now
        ));
        assert!(!filters.matches(
            &entry(today, EntryKind::Text, SaveMode::TableText, None),
            now
        ));

        filters.source = None;
        filters.kind = None;
        filters.day = Some(Day::Today);
        assert!(filters.matches(
            &entry(today, EntryKind::Text, SaveMode::Standard, None),
            now
        ));
        assert!(!filters.matches(
            &entry(yesterday, EntryKind::Text, SaveMode::Standard, None),
            now
        ));

        filters.day = Some(Day::Yesterday);
        assert!(filters.matches(
            &entry(yesterday, EntryKind::Text, SaveMode::Standard, None),
            now
        ));
        assert!(!filters.matches(
            &entry(today, EntryKind::Text, SaveMode::Standard, None),
            now
        ));
    }

    #[test]
    fn day_boundary_uses_local_midnight() {
        let now = start_of_day(clipmini::now_millis()) + 8 * 3_600_000;
        let midnight = start_of_day(now);
        // A local day may be 23 or 25 hours long around DST changes.
        assert!(start_of_day(midnight - 1) < midnight);
        let mut filters = Filters {
            day: Some(Day::Today),
            ..Default::default()
        };
        assert!(filters.matches(
            &entry(midnight, EntryKind::Text, SaveMode::Standard, None),
            now
        ));
        assert!(!filters.matches(
            &entry(midnight - 1, EntryKind::Text, SaveMode::Standard, None),
            now
        ));
        filters.day = Some(Day::Yesterday);
        assert!(filters.matches(
            &entry(midnight - 1, EntryKind::Text, SaveMode::Standard, None),
            now
        ));
        assert!(!filters.matches(
            &entry(midnight, EntryKind::Text, SaveMode::Standard, None),
            now
        ));
    }

    #[test]
    fn toggled_filters_report_membership() {
        let mut filters = Filters {
            kind: Some(Kind::Text),
            ..Default::default()
        };
        assert!(filters.contains(&Filter::Kind(Kind::Text)));
        assert!(!filters.contains(&Filter::Kind(Kind::Rich)));
        filters.source = Some("chrome".into());
        assert!(filters.contains(&Filter::Source("chrome".into())));
        assert!(!filters.is_empty());
        assert!(Filters::default().is_empty());
    }

    #[test]
    fn compiled_filters_precompute_day_range_and_folded_source() {
        let now = start_of_day(clipmini::now_millis()) + 12 * 3_600_000;
        let midnight = start_of_day(now);
        let filters = Filters {
            kind: Some(Kind::Text),
            day: Some(Day::Today),
            source: Some("Straße".into()),
        };
        let compiled = filters.compile(now);
        assert_eq!(compiled.day_range, Some(midnight..i64::MAX));
        assert_eq!(compiled.folded_source.as_deref(), Some("strasse"));

        let matching = entry(midnight, EntryKind::Text, SaveMode::Standard, Some("STRASSE.exe"));
        let wrong_day = entry(midnight - 1, EntryKind::Text, SaveMode::Standard, Some("STRASSE.exe"));
        let wrong_source = entry(midnight, EntryKind::Text, SaveMode::Standard, Some("other.exe"));
        assert!(compiled.matches(&matching));
        assert!(!compiled.matches(&wrong_day));
        assert!(!compiled.matches(&wrong_source));
        assert_eq!(compiled.matches(&matching), filters.matches(&matching, now));
        assert_eq!(compiled.matches(&wrong_day), filters.matches(&wrong_day, now));
        assert_eq!(compiled.matches(&wrong_source), filters.matches(&wrong_source, now));
    }

    #[test]
    fn compiled_filters_match_ascii_unicode_and_all_known_aliases_equivalently() {
        let covered: std::collections::HashSet<&str> = KNOWN_ALIAS_EXES
            .iter()
            .flat_map(|exe| app_names(exe).iter().copied())
            .collect();
        for name in known_app_names() {
            assert!(
                covered.contains(name),
                "KNOWN_ALIAS_EXES missing alias {name}"
            );
        }

        let now = start_of_day(clipmini::now_millis()) + 12 * 3_600_000;
        let sources = [
            None,
            Some(r"C:\Apps\ET.EXE"),
            Some(r"C:\Windows\System32\notepad.exe"),
            Some(r"C:\Apps\chrome.exe"),
            Some(r"C:\Apps\Éditeur.exe"),
            Some("custom-app.exe"),
            Some("WPS 表格"),
        ];
        for needle in [
            "",
            "   ",
            "chrome",
            "oogle",
            "表格",
            "记事本",
            "SpReAdShEeTs",
            "éditeur",
            "custom",
            "wps",
            "missing",
        ] {
            let filters = Filters {
                source: Some(needle.into()),
                ..Default::default()
            };
            let compiled = filters.compile(now);
            let folded_needle = folded(needle.trim()).collect::<String>();
            for source in sources {
                let item = entry(now, EntryKind::Text, SaveMode::Standard, source);
                assert_eq!(
                    compiled.matches(&item),
                    source_matches_folded(source, &folded_needle),
                    "needle={needle:?} source={source:?}"
                );
            }
        }
    }
}
