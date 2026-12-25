//! Filter parsing and matching.
//!
//! A search box accepts `@source`, `#kind` and `#day` tokens next to free
//! text. Parsing is pure: it never touches storage, so the same parser runs
//! for panel input and for tests.

use clipmini::{EntryKind, EntrySummary, SaveMode};

use crate::platform::process::{app_names, known_app_names};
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
    #[cfg(test)]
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

impl Filters {
    /// Splits `@source` / `#kind` / `#day` tokens from the free-text query.
    ///
    /// Empty tokens (`@`, `#`) and unrecognised `#name` tokens are left in the
    /// text so the user can still see what they typed.
    pub fn parse_query(query: &str) -> (String, Self) {
        Self::parse_query_with_sources(query, &[])
    }

    pub fn parse_query_with_sources(query: &str, sources: &[String]) -> (String, Self) {
        let mut filters = Self::default();
        let mut text = Vec::new();
        let mut rest = query.trim_start();
        while !rest.is_empty() {
            if let Some(input) = rest.strip_prefix('@')
                && let Some((name, tail)) = source_prefix(input, sources)
            {
                filters.source = Some(name.to_owned());
                rest = tail.trim_start();
                continue;
            }
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let token = &rest[..end];
            rest = rest[end..].trim_start();
            if let Some(name) = token.strip_prefix('#') {
                match named_filter(name) {
                    Some(Filter::Kind(kind)) => filters.kind = Some(kind),
                    Some(Filter::Day(day)) => filters.day = Some(day),
                    #[cfg(test)]
                    Some(Filter::Source(source)) => filters.source = Some(source),
                    None => text.push(token),
                }
            } else {
                text.push(token);
            }
        }
        (text.join(" "), filters)
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.kind.is_none() && self.day.is_none() && self.source.is_none()
    }

    #[cfg(test)]
    pub fn contains(&self, filter: &Filter) -> bool {
        match filter {
            Filter::Kind(kind) => self.kind == Some(*kind),
            Filter::Day(day) => self.day == Some(*day),
            Filter::Source(source) => self.source.as_ref() == Some(source),
        }
    }

    /// Intersects kind, source and calendar filters. `now_ms` anchors "today"
    /// so callers keep one clock reading for a whole result set.
    pub fn matches(&self, entry: &EntrySummary, now_ms: i64) -> bool {
        self.kind.is_none_or(|kind| kind == Kind::from_entry(entry))
            && self
                .source
                .as_deref()
                .is_none_or(|source| source_matches(entry.source_app.as_deref(), source))
            && self
                .day
                .is_none_or(|day| day.range(now_ms).contains(&entry.created_at))
    }
}

/// Quotes delimit arbitrary display names and paths. Without quotes, consume
/// only a complete known multi-word name so trailing keywords remain searchable.
fn source_prefix<'a>(input: &'a str, sources: &[String]) -> Option<(&'a str, &'a str)> {
    if let Some(quoted) = input.strip_prefix('"') {
        let (name, tail) = quoted.split_once('"')?;
        return (!name.trim().is_empty()
            && (tail.is_empty() || tail.starts_with(char::is_whitespace)))
        .then_some((name, tail));
    }
    let first = input.find(char::is_whitespace).unwrap_or(input.len());
    if first == 0 {
        return None;
    }
    let matching_length = |name: &str| {
        let (prefix, tail) = input.split_at_checked(name.len())?;
        (name.len() > first
            && prefix.eq_ignore_ascii_case(name)
            && (tail.is_empty() || tail.starts_with(char::is_whitespace)))
        .then_some(name.len())
    };
    let end = known_app_names()
        .filter_map(matching_length)
        .chain(sources.iter().filter_map(|name| matching_length(name)))
        .max()
        .unwrap_or(first);
    Some(input.split_at(end))
}

pub fn source_token(name: &str) -> String {
    if name.contains(char::is_whitespace) {
        format!(r#"@"{name}""#)
    } else {
        format!("@{name}")
    }
}

pub fn source_matches(stored: Option<&str>, needle: &str) -> bool {
    let Some(stored) = stored else {
        return false;
    };
    let needle = needle.trim().to_lowercase();
    if needle.is_empty() {
        return false;
    }
    // The full path already includes both the executable name and its stem.
    let file = stored.rsplit(['\\', '/']).next().unwrap_or(stored);
    stored.to_lowercase().contains(&needle)
        || app_names(file)
            .iter()
            .any(|name| name.to_lowercase().contains(&needle))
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
        assert_eq!(text, "hello world #nope @ #");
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
}
