//! Bounded relative/absolute timestamp labels for the history list.

use objc2::AllocAnyThread;
use objc2_foundation::{NSDate, NSDateFormatter, NSDateFormatterStyle, NSLocale, NSString};

use super::strings::Strings;

pub struct TimeFormatter {
    absolute: objc2::rc::Retained<NSDateFormatter>,
}

impl TimeFormatter {
    pub fn new() -> Self {
        let formatter = NSDateFormatter::init(NSDateFormatter::alloc());
        formatter.setDateStyle(NSDateFormatterStyle::ShortStyle);
        formatter.setTimeStyle(NSDateFormatterStyle::ShortStyle);
        formatter.setLocale(Some(&NSLocale::autoupdatingCurrentLocale()));
        Self {
            absolute: formatter,
        }
    }

    pub fn format(&self, created_at_millis: i64, strings: &Strings) -> String {
        let now = clipmini::now_millis();
        let delta = now.saturating_sub(created_at_millis).max(0);
        if delta < 60_000 {
            return strings.now().to_owned();
        }
        if delta < 3_600_000 {
            return strings.minutes_ago((delta / 60_000) as u64);
        }
        if delta < 86_400_000 {
            return strings.hours_ago((delta / 3_600_000) as u64);
        }
        let seconds = created_at_millis as f64 / 1000.0;
        let date = NSDate::dateWithTimeIntervalSince1970(seconds);
        let value: objc2::rc::Retained<NSString> = self.absolute.stringFromDate(&date);
        value.to_string()
    }
}
