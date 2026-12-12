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
            Self::Rich => strings.t("富文本", "Rich text"),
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

impl Filter {
    fn name(&self, strings: Strings) -> String {
        match self {
            Self::Kind(kind) => kind.label(strings).into(),
            Self::Day(day) => day.label(strings).into(),
            Self::Source(bundle) => {
                system::app_name_for_bundle(bundle).unwrap_or_else(|| bundle.clone())
            }
        }
    }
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

    fn toggle(&mut self, filter: Filter, strings: Strings) {
        match filter {
            Filter::Kind(kind) => toggle(&mut self.kind, kind),
            Filter::Day(day) => toggle(&mut self.day, day),
            Filter::Source(source) => toggle(&mut self.source, source),
        }
        let labels = [
            self.kind.map(Filter::Kind),
            self.day.map(Filter::Day),
            self.source.clone().map(Filter::Source),
        ]
        .into_iter()
        .flatten()
        .map(|item| item.name(strings))
        .collect::<Vec<_>>();
        self.label = (!labels.is_empty()).then(|| labels.join(" · "));
    }

    fn matches(&self, row: &EntrySummary, dates: &std::ops::Range<i64>) -> bool {
        self.kind.is_none_or(|kind| kind == Kind::from_entry(row))
            && self
                .source
                .as_ref()
                .is_none_or(|source| Some(source) == row.source_app.as_ref())
            && dates.contains(&row.created_at)
    }
}

const KINDS: [Kind; 4] = [Kind::Text, Kind::Rich, Kind::Image, Kind::Table];
const DAYS: [Day; 2] = [Day::Today, Day::Yesterday];

impl App {
    pub(super) fn matching_ids(&self) -> HashSet<i64> {
        let filters = self.filters.borrow();
        if filters.is_empty() {
            return self.search_candidates.borrow().clone();
        }
        let today = start_of_day(clipmini::now_millis());
        let dates = match filters.day {
            Some(Day::Today) => today..i64::MAX,
            Some(Day::Yesterday) => start_of_day(today - 1)..today,
            None => i64::MIN..i64::MAX,
        };
        self.fixed_history
            .borrow()
            .iter()
            .filter(|row| filters.matches(row, &dates))
            .map(|row| row.id)
            .collect()
    }

    fn sources(&self) -> Vec<(String, Filter)> {
        let mut seen = HashSet::new();
        let mut sources = Vec::new();
        for bundle in self
            .fixed_history
            .borrow()
            .iter()
            .filter_map(|entry| entry.source_app.as_ref())
        {
            if seen.insert(bundle) {
                let filter = Filter::Source(bundle.clone());
                sources.push((filter.name(self.ui.strings), filter));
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
            strings.t("全部记录", "All history"),
            Command::ClearFilters,
            true,
            filters.is_empty(),
        );
        for group in [
            KINDS.map(Filter::Kind).to_vec(),
            DAYS.map(Filter::Day).to_vec(),
        ] {
            menu.separator();
            for filter in group {
                let checked = filters.contains(&filter);
                menu.add(
                    &filter.name(strings),
                    Command::Filter(filter),
                    true,
                    checked,
                );
            }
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
                    .t("Tab 应用筛选", "Tab to apply filter")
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
        self.filters.borrow_mut().toggle(filter, self.ui.strings);
        self.filters_changed();
    }

    fn filters_changed(&self) {
        self.cancel_search_requests();
        self.search_failed.set(false);
        self.search_typed();
        self.ui.panel.focus_search();
    }

    fn shortcut_filter(&self, token: &str) -> Option<Filter> {
        if let Some(name) = token.strip_prefix('#') {
            return KINDS
                .into_iter()
                .map(Filter::Kind)
                .chain(DAYS.into_iter().map(Filter::Day))
                .find(|filter| {
                    [Strings::new(true), Strings::new(false)]
                        .iter()
                        .any(|&language| filter.name(language).eq_ignore_ascii_case(name))
                });
        }
        let name = token.strip_prefix('@')?.to_lowercase();
        if name.is_empty() {
            return None;
        }
        let sources = self.sources();
        let mut matches = sources
            .iter()
            .filter(|(display, _)| display.to_lowercase().contains(&name));
        let (_, filter) = matches.next()?;
        matches.next().is_none().then(|| filter.clone())
    }

    pub(super) fn accept_filter(&self) -> bool {
        let Some(filter) = self.filters.borrow_mut().suggestion.take() else {
            return false;
        };
        let query = self.ui.panel.search.stringValue().to_string();
        let keyword = query
            .trim_start()
            .split_once(char::is_whitespace)
            .map_or("", |(_, rest)| rest.trim_start());
        self.ui
            .panel
            .search
            .setStringValue(&NSString::from_str(keyword));
        if !self.filters.borrow().contains(&filter) {
            self.filters.borrow_mut().toggle(filter, self.ui.strings);
        }
        self.filters_changed();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        filters.toggle(Filter::Kind(Kind::Table), strings);
        filters.source = row.source_app.clone();
        assert!(filters.matches(&row, &(42..43)));
        assert!(!filters.matches(&row, &(41..42)));
        row.kind = EntryKind::RichText;
        assert!(!filters.matches(&row, &(42..43)));
        filters.toggle(Filter::Kind(Kind::Table), strings);
        row.source_app = None;
        assert!(!filters.matches(&row, &(42..43)));
    }
}
