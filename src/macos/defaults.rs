//! NSUserDefaults-backed native settings (not a second JSON store).

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{ns_string, NSArray, NSLocale, NSString, NSUserDefaults};

use clipmini::Retention;
use global_hotkey::hotkey::HotKey;

use crate::config::{
    Settings, Shortcut, TableMode, RETENTION_MAX_DAYS, RETENTION_MAX_ENTRIES, RETENTION_MIN_DAYS,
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
    let shortcuts = Shortcut::ALL.map(|action| {
        defaults
            .stringForKey(shortcut_key(action))
            .and_then(|value| value.to_string().parse::<HotKey>().ok())
            .unwrap_or_else(|| crate::macos::hotkey::default_hotkey(action))
    });

    Settings {
        excluded_apps,
        retention: Retention {
            max_entries,
            max_age_days,
            max_bytes,
        },
        table_mode,
        has_seen_onboarding: defaults.boolForKey(ns_string!("hasSeenOnboarding")),
        shortcuts,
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

fn shortcut_key(action: Shortcut) -> &'static NSString {
    match action {
        Shortcut::Panel => ns_string!("toggleShortcut"),
        Shortcut::Pause => ns_string!("pauseShortcut"),
    }
}

pub fn save_hotkey(action: Shortcut, hotkey: HotKey) {
    let defaults = NSUserDefaults::standardUserDefaults();
    let value = as_object(NSString::from_str(&hotkey.to_string()));
    unsafe {
        defaults.setObject_forKey(Some(&value), shortcut_key(action));
    }
}

pub fn visible_rows() -> usize {
    use crate::config::{DEFAULT_VISIBLE_ROWS, VISIBLE_ROWS};
    let rows = NSUserDefaults::standardUserDefaults().integerForKey(ns_string!("panelVisibleRows"))
        as usize;
    if VISIBLE_ROWS.contains(&rows) {
        rows
    } else {
        DEFAULT_VISIBLE_ROWS
    }
}

pub fn save_visible_rows(rows: usize) {
    NSUserDefaults::standardUserDefaults()
        .setInteger_forKey(rows as isize, ns_string!("panelVisibleRows"));
}

pub fn panel_scale() -> isize {
    use crate::config::{SCALE_MAX, SCALE_MIN, SCALE_STEP};
    let defaults = NSUserDefaults::standardUserDefaults();
    let percent = defaults.integerForKey(ns_string!("panelScalePercent"));
    if (SCALE_MIN..=SCALE_MAX).contains(&percent) && (percent - SCALE_MIN) % SCALE_STEP == 0 {
        return percent;
    }
    // Preserve the previous smaller/larger choices relative to the 13 pt system font.
    match defaults.integerForKey(ns_string!("panelFontOffset")) {
        -2 => 85,
        2 => 115,
        _ => 100,
    }
}

pub fn save_panel_scale(percent: isize) {
    NSUserDefaults::standardUserDefaults()
        .setInteger_forKey(percent, ns_string!("panelScalePercent"));
}

pub fn recording_pause() -> (bool, Option<i64>) {
    let defaults = NSUserDefaults::standardUserDefaults();
    let until = defaults.integerForKey(ns_string!("recordingPauseUntil")) as i64;
    let deadline = (until > clipmini::now_millis()).then_some(until);
    (
        deadline.is_some() || defaults.boolForKey(ns_string!("manualPause")),
        deadline,
    )
}

pub fn save_recording_pause(paused: bool, until: Option<i64>) {
    let defaults = NSUserDefaults::standardUserDefaults();
    defaults.setBool_forKey(paused && until.is_none(), ns_string!("manualPause"));
    let key = ns_string!("recordingPauseUntil");
    if let Some(deadline) = until {
        defaults.setInteger_forKey(deadline as isize, key);
    } else {
        defaults.removeObjectForKey(key);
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
