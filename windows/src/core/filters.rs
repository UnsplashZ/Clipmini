//! Filter parsing and matching.
//!
//! A search box accepts `@source`, `#kind` and `#day` tokens next to free
//! text. Parsing is pure: it never touches storage, so the same parser runs
//! for panel input and for tests.

use std::path::Path;

use clipmini::{EntryKind, EntrySummary, SaveMode};

use crate::platform::process::app_name;
use crate::platform::time::start_of_day;
use crate::ui::strings::Strings;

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

    pub fn label(self, strings: Strings) -> &'static str {
        match self {
            Self::Text => strings.t("文本", "Text"),
            Self::Rich => strings.t("富文本", "Rich Text"),
            Self::Image => strings.t("图片", "Images"),
            Self::Table => strings.t("表格", "Tables"),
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
    pub fn label(self, strings: Strings) -> &'static str {
        match self {
            Self::Today => strings.t("今天", "Today"),
            Self::Yesterday => strings.t("昨天", "Yesterday"),
        }
    }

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

impl Filters {
    /// Splits `@source` / `#kind` / `#day` tokens from the free-text query.
    ///
    /// Empty tokens (`@`, `#`) and unrecognised `#name` tokens are left in the
    /// text so the user can still see what they typed.
    pub fn parse_query(query: &str) -> (String, Self) {
        let mut filters = Self::default();
        let mut text = Vec::new();
        for token in query.split_whitespace() {
            if let Some(name) = token.strip_prefix('#') {
                match named_filter(name) {
                    Some(Filter::Kind(kind)) => filters.kind = Some(kind),
                    Some(Filter::Day(day)) => filters.day = Some(day),
                    Some(Filter::Source(source)) => filters.source = Some(source),
                    None => text.push(token),
                }
            } else if let Some(name) = token.strip_prefix('@') {
                if name.is_empty() {
                    text.push(token);
                } else {
                    filters.source = Some(name.to_owned());
                }
            } else {
                text.push(token);
            }
        }
        (text.join(" "), filters)
    }

    pub fn is_empty(&self) -> bool {
        self.kind.is_none() && self.day.is_none() && self.source.is_none()
    }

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

/// Matches a source token against the stored application identifier.
///
/// Comparison is exact and case-insensitive on the executable name, the
/// executable stem, the full stored path and the friendly application name.
/// Substring matching is deliberately not used: `@code` must not grab both
/// `code.exe` and `xcode.exe`.
pub fn source_matches(stored: Option<&str>, needle: &str) -> bool {
    let Some(stored) = stored else {
        return false;
    };
    let needle = needle.trim();
    if needle.is_empty() {
        return false;
    }
    if stored.eq_ignore_ascii_case(needle) {
        return true;
    }
    let path = Path::new(stored);
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(needle))
    {
        return true;
    }
    if path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case(needle))
    {
        return true;
    }
    app_name(path).is_some_and(|name| name.eq_ignore_ascii_case(needle))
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
    fn source_matching_rejects_ambiguous_substrings() {
        assert!(source_matches(Some(r"C:\Apps\chrome.exe"), "chrome"));
        assert!(source_matches(Some(r"C:\Apps\chrome.exe"), "CHROME.EXE"));
        assert!(source_matches(Some(r"C:\Apps\chrome.exe"), "Google Chrome"));
        assert!(!source_matches(Some(r"C:\Apps\xcode.exe"), "code"));
        assert!(!source_matches(Some("WPS 表格"), "表格"));
        assert!(!source_matches(None, "chrome"));
        assert!(!source_matches(Some(r"C:\Apps\chrome.exe"), ""));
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
        let mut filters = Filters::default();
        filters.day = Some(Day::Today);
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
        let mut filters = Filters::default();
        filters.kind = Some(Kind::Text);
        assert!(filters.contains(&Filter::Kind(Kind::Text)));
        assert!(!filters.contains(&Filter::Kind(Kind::Rich)));
        filters.source = Some("chrome".into());
        assert!(filters.contains(&Filter::Source("chrome".into())));
        assert!(!filters.is_empty());
        assert!(Filters::default().is_empty());
    }
}
