use super::commands::{Command, Menu};
use super::*;
use clipmini::SaveMode;
use objc2_app_kit::NSView;
use objc2_foundation::{NSCalendar, NSDate};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Text,
    Rich,
    Image,
    Table,
}

impl Kind {
    fn from_entry(entry: &EntrySummary) -> Self {
        match entry.kind {
            EntryKind::Image => Self::Image,
            EntryKind::RichText => Self::Rich,
            EntryKind::Text if entry.mode == SaveMode::TableText => Self::Table,
            EntryKind::Text => Self::Text,
        }
    }

    fn label(self, strings: Strings) -> &'static str {
        match self {
            Self::Text => strings.t("文本", "Text"),
            Self::Rich => strings.t("富文本", "Rich Text"),
            Self::Image => strings.t("图片", "Images"),
            Self::Table => strings.t("表格", "Tables"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Day {
    Today,
    Yesterday,
}

impl Day {
    fn label(self, strings: Strings) -> &'static str {
        match self {
            Self::Today => strings.t("今天", "Today"),
            Self::Yesterday => strings.t("昨天", "Yesterday"),
        }
    }
}

pub(super) fn start_of_day(millis: i64) -> i64 {
    let date = NSDate::dateWithTimeIntervalSince1970(millis as f64 / 1000.);
    (NSCalendar::currentCalendar()
        .startOfDayForDate(&date)
        .timeIntervalSince1970()
        * 1000.)
        .round() as i64
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Filter {
    Kind(Kind),
    Day(Day),
    Source(String),
}

fn named_filter(name: &str) -> Option<Filter> {
    if ["rich", "richtext", "rich-text"]
        .iter()
        .any(|alias| name.eq_ignore_ascii_case(alias))
    {
        return Some(Filter::Kind(Kind::Rich));
    }
    for language in [Strings::new(true), Strings::new(false)] {
        if let Some(kind) = KINDS
            .into_iter()
            .find(|kind| kind.label(language).eq_ignore_ascii_case(name))
        {
            return Some(Filter::Kind(kind));
        }
        if let Some(day) = DAYS
            .into_iter()
            .find(|day| day.label(language).eq_ignore_ascii_case(name))
        {
            return Some(Filter::Day(day));
        }
    }
    None
}

fn source_filter(name: &str, sources: Vec<(String, Filter)>) -> Option<Filter> {
    let name = name.to_lowercase();
    let mut exact = None;
    let mut partial = None;
    let mut ambiguous = false;
    for (display, filter) in sources {
        let display = display.to_lowercase();
        if display == name {
            if exact.replace(filter).is_some() {
                return None;
            }
        } else if display.contains(&name) && partial.replace(filter).is_some() {
            ambiguous = true;
        }
    }
    exact.or(if ambiguous { None } else { partial })
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct Filters {
    kind: Option<Kind>,
    day: Option<Day>,
    source: Option<String>,
    label: Option<String>,
    suggestion: Option<Filter>,
}

fn toggle<Value: Eq>(slot: &mut Option<Value>, value: Value) {
    *slot = (slot.as_ref() != Some(&value)).then_some(value);
}

impl Filters {
    pub(super) fn is_empty(&self) -> bool {
        self.kind.is_none() && self.day.is_none() && self.source.is_none()
    }

    fn contains(&self, filter: &Filter) -> bool {
        match filter {
            Filter::Kind(kind) => self.kind == Some(*kind),
            Filter::Day(day) => self.day == Some(*day),
            Filter::Source(source) => self.source.as_ref() == Some(source),
        }
    }

    fn toggle(&mut self, filter: Filter, strings: Strings, app_name: impl Fn(&str) -> String) {
        match filter {
            Filter::Kind(kind) => toggle(&mut self.kind, kind),
            Filter::Day(day) => toggle(&mut self.day, day),
            Filter::Source(source) => toggle(&mut self.source, source),
        }
        let labels = [
            self.kind.map(|kind| kind.label(strings).to_owned()),
            self.day.map(|day| day.label(strings).to_owned()),
            self.source.as_deref().map(app_name),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        self.label = (!labels.is_empty()).then(|| labels.join(" · "));
    }

    #[cfg(test)]
    fn matches(&self, row: &EntrySummary, dates: &std::ops::Range<i64>) -> bool {
        self.kind.is_none_or(|kind| kind == Kind::from_entry(row))
            && self
                .source
                .as_ref()
                .is_none_or(|source| Some(source) == row.source_app.as_ref())
            && dates.contains(&row.created_at)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct FilterSnapshot {
    kind: Option<Kind>,
    dates: std::ops::Range<i64>,
    source: Option<String>,
}

impl Default for FilterSnapshot {
    fn default() -> Self {
        Self {
            kind: None,
            dates: i64::MIN..i64::MAX,
            source: None,
        }
    }
}

impl FilterSnapshot {
    pub(super) fn matches(&self, row: &EntrySummary) -> bool {
        self.kind.is_none_or(|kind| kind == Kind::from_entry(row))
            && self
                .source
                .as_ref()
                .is_none_or(|source| Some(source) == row.source_app.as_ref())
            && self.dates.contains(&row.created_at)
    }
}

const KINDS: [Kind; 4] = [Kind::Text, Kind::Rich, Kind::Image, Kind::Table];
const DAYS: [Day; 2] = [Day::Today, Day::Yesterday];

impl App {
    pub(super) fn active_filter_snapshot(&self) -> FilterSnapshot {
        let filters = self.filters.borrow();
        let today = || start_of_day(clipmini::now_millis());
        let dates = match filters.day {
            Some(Day::Today) => today()..i64::MAX,
            Some(Day::Yesterday) => {
                let today = today();
                start_of_day(today - 1)..today
            }
            None => i64::MIN..i64::MAX,
        };
        FilterSnapshot {
            kind: filters.kind,
            dates,
            source: filters.source.clone(),
        }
    }

    fn sources(&self) -> Vec<(String, Filter)> {
        let mut seen = HashSet::new();
        let mut sources = Vec::new();
        let fixed_sources = self.fixed_sources.borrow();
        if !fixed_sources.is_empty() {
            for bundle in fixed_sources.iter() {
                if seen.insert(bundle.clone()) {
                    let filter = Filter::Source(bundle.clone());
                    sources.push((self.app_name(bundle), filter));
                }
            }
        } else {
            for bundle in self
                .fixed_history
                .borrow()
                .iter()
                .filter_map(|entry| entry.source_app.as_ref())
            {
                if seen.insert(bundle.clone()) {
                    let filter = Filter::Source(bundle.clone());
                    sources.push((self.app_name(bundle), filter));
                }
            }
        }
        sources.sort_by(|left, right| left.0.cmp(&right.0));
        sources
    }

    pub fn show_filters(&self, anchor: &NSView) {
        let strings = self.ui.strings;
        let mut menu = Menu::new(self);
        let filters = self.filters.borrow();
        menu.add(
            strings.t("全部记录", "All Entries"),
            Command::ClearFilters,
            true,
            filters.is_empty(),
        );
        menu.separator();
        for kind in KINDS {
            let filter = Filter::Kind(kind);
            let checked = filters.contains(&filter);
            menu.add(kind.label(strings), Command::Filter(filter), true, checked);
        }
        menu.separator();
        for day in DAYS {
            let filter = Filter::Day(day);
            let checked = filters.contains(&filter);
            menu.add(day.label(strings), Command::Filter(filter), true, checked);
        }
        let sources = self.sources();
        if !sources.is_empty() {
            menu.separator();
            for (name, filter) in sources {
                let checked = filters.contains(&filter);
                menu.add(&name, Command::Filter(filter), true, checked);
            }
        }
        drop(filters);
        menu.present(anchor);
    }

    pub(super) fn filter_label(&self) -> Option<String> {
        let filters = self.filters.borrow();
        if filters.suggestion.is_some() {
            return Some(
                self.ui
                    .strings
                    .t("按 Tab 应用筛选", "Press Tab to apply filter")
                    .into(),
            );
        }
        filters.label.clone()
    }

    pub(super) fn suggest_filter(&self, query: &str) {
        let suggestion = query
            .split_whitespace()
            .next()
            .and_then(|token| self.shortcut_filter(token));
        self.filters.borrow_mut().suggestion = suggestion;
    }

    pub fn clear_filters(&self) {
        self.filters.replace(Filters::default());
        self.filters_changed();
    }

    pub(super) fn toggle_filter(&self, filter: Filter) {
        self.filters
            .borrow_mut()
            .toggle(filter, self.ui.strings, |bundle| self.app_name(bundle));
        self.filters_changed();
    }

    fn filters_changed(&self) {
        self.cancel_search_requests();
        let query = if text_input::responder_has_marked_text(
            self.panel().window.firstResponder().as_deref(),
        ) {
            self.search_query.borrow().clone()
        } else {
            self.panel().search.stringValue().to_string()
        };
        self.update_search(query);
        self.panel().focus_search();
    }

    fn shortcut_filter(&self, token: &str) -> Option<Filter> {
        if let Some(name) = token.strip_prefix('#') {
            return named_filter(name);
        }
        let name = token.strip_prefix('@').filter(|name| !name.is_empty())?;
        source_filter(name, self.sources())
    }

    pub(super) fn accept_filter(&self) -> bool {
        let Some(filter) = self.filters.borrow_mut().suggestion.take() else {
            return false;
        };
        let query = self.panel().search.stringValue().to_string();
        let keyword = query
            .trim_start()
            .split_once(char::is_whitespace)
            .map_or("", |(_, rest)| rest.trim_start());
        self.panel()
            .search
            .setStringValue(&NSString::from_str(keyword));
        if self.filters.borrow().contains(&filter) {
            self.filters_changed();
        } else {
            self.toggle_filter(filter);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rich_shortcuts_accept_single_word_aliases() {
        for name in ["rich", "RichText", "rich-text", "富文本"] {
            assert!(named_filter(name) == Some(Filter::Kind(Kind::Rich)));
        }
    }

    #[test]
    fn exact_source_beats_partial_but_duplicates_are_ambiguous() {
        let sources = || {
            vec![
                ("Xcode".into(), Filter::Source("x".into())),
                ("Code".into(), Filter::Source("c".into())),
            ]
        };
        assert!(source_filter("CODE", sources()) == Some(Filter::Source("c".into())));
        assert!(source_filter("xc", sources()) == Some(Filter::Source("x".into())));
        assert!(source_filter("ode", sources()).is_none());
        let mut duplicate = sources();
        duplicate.push(("code".into(), Filter::Source("another".into())));
        assert!(source_filter("code", duplicate).is_none());
    }

    #[test]
    fn type_source_and_calendar_intersect() {
        let mut filters = Filters::default();
        let strings = Strings::new(true);
        let mut row = EntrySummary {
            id: 3,
            created_at: 42,
            source_app: Some("app.source".into()),
            kind: EntryKind::Text,
            mode: SaveMode::TableText,
            summary: String::new(),
            size_bytes: 1,
            has_text: true,
        };
        filters.toggle(Filter::Kind(Kind::Table), strings, str::to_owned);
        filters.source = row.source_app.clone();
        assert!(filters.matches(&row, &(42..43)));
        assert!(!filters.matches(&row, &(41..42)));
        row.kind = EntryKind::RichText;
        assert!(!filters.matches(&row, &(42..43)));
        filters.toggle(Filter::Kind(Kind::Table), strings, str::to_owned);
        row.source_app = None;
        assert!(!filters.matches(&row, &(42..43)));
    }
}
