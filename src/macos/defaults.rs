//! NSUserDefaults-backed native settings (not a second JSON store).

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{ns_string, NSArray, NSLocale, NSString, NSUserDefaults};

use clipmini::Retention;
use global_hotkey::hotkey::HotKey;

use crate::config::{
    Settings, TableMode, RETENTION_MAX_DAYS, RETENTION_MAX_ENTRIES, RETENTION_MIN_DAYS,
    RETENTION_MIN_ENTRIES,
};

fn as_object<T: objc2::Message>(value: Retained<T>) -> Retained<AnyObject> {
    unsafe { Retained::cast_unchecked(value) }
}

pub fn load_settings() -> Settings {
    let defaults = NSUserDefaults::standardUserDefaults();
    let excluded_apps = defaults
        .arrayForKey(ns_string!("excludedApps"))
        .map(|array| {
            let mut values = Vec::new();
            for index in 0..array.count() {
                let item = array.objectAtIndex(index);
                if let Ok(string) = item.downcast::<NSString>() {
                    let value = string.to_string();
                    if !value.is_empty() {
                        values.push(value);
                    }
                }
            }
            values
        })
        .unwrap_or_default();

    let raw_entries = defaults.integerForKey(ns_string!("retentionMaxEntries"));
    let max_entries = if raw_entries <= 0 {
        Retention::default().max_entries
    } else {
        (raw_entries as usize).clamp(RETENTION_MIN_ENTRIES, RETENTION_MAX_ENTRIES)
    };
    let raw_days = defaults.integerForKey(ns_string!("retentionMaxDays"));
    let max_age_days = if raw_days <= 0 {
        Retention::default().max_age_days
    } else {
        (raw_days as u32).clamp(RETENTION_MIN_DAYS, RETENTION_MAX_DAYS)
    };
    let max_bytes = Retention::default().max_bytes;

    let table_mode = defaults
        .stringForKey(ns_string!("tableMode"))
        .map(|value| TableMode::from_setting(Some(value.to_string().as_str())))
        .unwrap_or(TableMode::TextFirst);
    let hotkey = defaults
        .stringForKey(ns_string!("toggleShortcut"))
        .and_then(|value| value.to_string().parse::<HotKey>().ok())
        .unwrap_or_else(crate::macos::hotkey::default_hotkey);

    Settings {
        excluded_apps,
        retention: Retention {
            max_entries,
            max_age_days,
            max_bytes,
        },
        table_mode,
        has_seen_onboarding: defaults.boolForKey(ns_string!("hasSeenOnboarding")),
        hotkey,
    }
}

pub fn save_exclusions(bundle_ids: &[String]) {
    let defaults = NSUserDefaults::standardUserDefaults();
    let values: Vec<Retained<NSString>> = bundle_ids
        .iter()
        .map(|value| NSString::from_str(value))
        .collect();
    let array = NSArray::from_retained_slice(&values);
    let object = as_object(array);
    unsafe {
        defaults.setObject_forKey(Some(&object), ns_string!("excludedApps"));
    }
}

pub fn save_retention(retention: Retention) {
    let defaults = NSUserDefaults::standardUserDefaults();
    defaults.setInteger_forKey(
        retention.max_entries as isize,
        ns_string!("retentionMaxEntries"),
    );
    defaults.setInteger_forKey(
        retention.max_age_days as isize,
        ns_string!("retentionMaxDays"),
    );
}

pub fn save_table_mode(mode: TableMode) {
    let defaults = NSUserDefaults::standardUserDefaults();
    let value = as_object(NSString::from_str(mode.setting_value()));
    unsafe {
        defaults.setObject_forKey(Some(&value), ns_string!("tableMode"));
    }
}

pub fn save_hotkey(hotkey: HotKey) {
    let defaults = NSUserDefaults::standardUserDefaults();
    let value = as_object(NSString::from_str(&hotkey.to_string()));
    unsafe {
        defaults.setObject_forKey(Some(&value), ns_string!("toggleShortcut"));
    }
}

pub fn save_seen_onboarding(seen: bool) {
    let defaults = NSUserDefaults::standardUserDefaults();
    defaults.setBool_forKey(seen, ns_string!("hasSeenOnboarding"));
}

pub fn preferred_language_is_chinese() -> bool {
    let languages = NSLocale::preferredLanguages();
    if languages.count() == 0 {
        return false;
    }
    let first = languages.objectAtIndex(0);
    first.to_string().to_ascii_lowercase().starts_with("zh")
}
