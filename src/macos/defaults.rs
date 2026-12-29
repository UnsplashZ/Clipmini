//! NSUserDefaults-backed native settings (not a second JSON store).

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{
    ns_string, NSArray, NSLocale, NSNotificationCenter, NSString, NSUserDefaults,
};

use clipmini::Retention;
use global_hotkey::hotkey::HotKey;

use crate::config::{
    format_excluded_file_types, parse_excluded_file_types, Settings, Shortcut, TableMode,
    DEFAULT_MAX_ENTRY_MIB,
};

fn as_object<T: objc2::Message>(value: Retained<T>) -> Retained<AnyObject> {
    unsafe { Retained::cast_unchecked(value) }
}

fn read_integer(defaults: &NSUserDefaults, key: &NSString) -> Option<isize> {
    use objc2_core_foundation::{CFBoolean, CFGetTypeID, CFType, ConcreteType};
    use objc2_foundation::NSNumber;

    let object = defaults.objectForKey(key)?;
    if let Some(number) = object.downcast_ref::<NSNumber>() {
        // CFBoolean is toll-free bridged as NSNumber; exclude booleans so
        // malformed plist bools never parse as 0 (Unlimited) or 1.
        let cf_obj: &CFType = unsafe { &*(number as *const NSNumber as *const CFType) };
        if CFGetTypeID(Some(cf_obj)) == CFBoolean::type_id() {
            return None;
        }
        return Some(number.integerValue());
    }
    if let Some(string) = object.downcast_ref::<NSString>() {
        return string.to_string().trim().parse::<isize>().ok();
    }
    None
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

    let entries_key = ns_string!("retentionMaxEntries");
    let raw_entries = read_integer(&defaults, entries_key);
    let days_key = ns_string!("retentionMaxDays");
    let raw_days = read_integer(&defaults, days_key);
    let size_key = ns_string!("maxEntryMib");
    let max_entry_mib = entry_limit(read_integer(&defaults, size_key));
    let excluded_file_types = defaults
        .stringForKey(ns_string!("excludedFileTypes"))
        .map(|value| parse_excluded_file_types(&value.to_string()))
        .unwrap_or_default();

    let table_mode = defaults
        .stringForKey(ns_string!("tableMode"))
        .map(|value| TableMode::from_setting(Some(value.to_string().as_str())))
        .unwrap_or(TableMode::TextFirst);
    let shortcuts = Shortcut::ALL.map(|action| {
        let value = defaults
            .stringForKey(shortcut_key(action))
            .map(|value| value.to_string());
        parse_shortcut(action, value.as_deref())
    });

    Settings {
        excluded_apps,
        excluded_file_types,
        max_entry_mib,
        retention: Retention {
            max_bytes: crate::config::history_byte_limit(
                defaults.integerForKey(ns_string!("retentionMaxMib")),
            ),
            ..retention_limits(raw_entries, raw_days)
        },
        table_mode,
        has_seen_onboarding: defaults.boolForKey(ns_string!("hasSeenOnboarding")),
        shortcuts,
    }
}

fn entry_limit(raw: Option<isize>) -> u32 {
    let Some(value) = raw else {
        return DEFAULT_MAX_ENTRY_MIB;
    };
    if value < 0 {
        return DEFAULT_MAX_ENTRY_MIB;
    }
    u32::try_from(value).unwrap_or(u32::MAX)
}

pub fn save_max_entry_mib(value: u32) {
    NSUserDefaults::standardUserDefaults().setInteger_forKey(
        isize::try_from(value).unwrap_or(isize::MAX),
        ns_string!("maxEntryMib"),
    );
}

pub fn save_excluded_file_types(types: &[String]) {
    let value = NSString::from_str(&format_excluded_file_types(types));
    unsafe {
        NSUserDefaults::standardUserDefaults()
            .setObject_forKey(Some(&value), ns_string!("excludedFileTypes"));
    }
}

fn retention_limits(raw_entries: Option<isize>, raw_days: Option<isize>) -> Retention {
    let mut limits = Retention::default();
    if let Some(raw_entries) = raw_entries {
        if raw_entries >= 0 {
            limits.max_entries = usize::try_from(raw_entries).unwrap_or(isize::MAX as usize);
        }
    }
    if let Some(raw_days) = raw_days {
        if raw_days >= 0 {
            limits.max_age_days = u32::try_from(raw_days).unwrap_or(u32::MAX);
        }
    }
    limits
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
    let max_mib = retention.max_bytes.unwrap_or(0) / clipmini::constants::MIB;
    defaults.setInteger_forKey(
        isize::try_from(max_mib).unwrap_or(isize::MAX),
        ns_string!("retentionMaxMib"),
    );
    defaults.setInteger_forKey(
        isize::try_from(retention.max_entries).unwrap_or(isize::MAX),
        ns_string!("retentionMaxEntries"),
    );
    defaults.setInteger_forKey(
        isize::try_from(retention.max_age_days).unwrap_or(isize::MAX),
        ns_string!("retentionMaxDays"),
    );
}

pub fn hide_previews() -> bool {
    NSUserDefaults::standardUserDefaults().boolForKey(ns_string!("hidePreviews"))
}

pub fn save_hide_previews(hidden: bool) {
    NSUserDefaults::standardUserDefaults().setBool_forKey(hidden, ns_string!("hidePreviews"));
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
        Shortcut::PlainPaste => ns_string!("plainPasteShortcut"),
    }
}

fn parse_shortcut(action: Shortcut, value: Option<&str>) -> Option<HotKey> {
    if value == Some("") {
        return None;
    }
    value
        .and_then(|text| text.parse().ok())
        .or_else(|| crate::macos::hotkey::default_hotkey(action))
}

pub fn save_shortcut(action: Shortcut, hotkey: Option<HotKey>) {
    let defaults = NSUserDefaults::standardUserDefaults();
    let text = hotkey.map(|key| key.to_string()).unwrap_or_default();
    let value = as_object(NSString::from_str(&text));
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

pub fn font_family() -> Option<String> {
    let value = NSUserDefaults::standardUserDefaults().stringForKey(ns_string!("fontFamily"))?;
    let family = value.to_string();
    let family = family.trim();
    (!family.is_empty()).then(|| family.to_owned())
}

pub fn save_font_family(family: Option<&str>) {
    let defaults = NSUserDefaults::standardUserDefaults();
    let key = ns_string!("fontFamily");
    match family.map(str::trim).filter(|family| !family.is_empty()) {
        Some(family) => {
            let value = as_object(NSString::from_str(family));
            unsafe {
                defaults.setObject_forKey(Some(&value), key);
            }
        }
        None => defaults.removeObjectForKey(key),
    }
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

pub(super) fn pause_changed() -> &'static NSString {
    ns_string!("ClipminiRecordingPauseChanged")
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
    // App updates the live gate and clipboard baseline before persisting the pause.
    unsafe {
        NSNotificationCenter::defaultCenter().postNotificationName_object(pause_changed(), None)
    };
}

pub fn save_seen_onboarding(seen: bool) {
    let defaults = NSUserDefaults::standardUserDefaults();
    defaults.setBool_forKey(seen, ns_string!("hasSeenOnboarding"));
}

pub fn auto_check_updates() -> bool {
    let defaults = NSUserDefaults::standardUserDefaults();
    let key = ns_string!("autoCheckUpdates");
    defaults.objectForKey(key).is_none() || defaults.boolForKey(key)
}

#[allow(dead_code, reason = "Called by the update preference action")]
pub fn save_auto_check_updates(enabled: bool) {
    NSUserDefaults::standardUserDefaults().setBool_forKey(enabled, ns_string!("autoCheckUpdates"));
}

#[allow(dead_code, reason = "Called by the app's automatic update scheduler")]
pub fn last_update_check_ms() -> Option<i64> {
    let defaults = NSUserDefaults::standardUserDefaults();
    let key = ns_string!("lastUpdateCheckMs");
    defaults
        .objectForKey(key)
        .map(|_| defaults.integerForKey(key) as i64)
}

pub fn save_last_update_check_ms(timestamp_ms: i64) {
    NSUserDefaults::standardUserDefaults()
        .setInteger_forKey(timestamp_ms as isize, ns_string!("lastUpdateCheckMs"));
}

#[allow(dead_code, reason = "Called by the app's automatic update scheduler")]
pub fn next_update_check_ms() -> Option<i64> {
    let defaults = NSUserDefaults::standardUserDefaults();
    let key = ns_string!("nextUpdateCheckMs");
    defaults
        .objectForKey(key)
        .map(|_| defaults.integerForKey(key) as i64)
}

pub fn save_next_update_check_ms(timestamp_ms: i64) {
    NSUserDefaults::standardUserDefaults()
        .setInteger_forKey(timestamp_ms as isize, ns_string!("nextUpdateCheckMs"));
}

pub fn preferred_language_is_chinese() -> bool {
    let languages = NSLocale::preferredLanguages();
    prefers_chinese((0..languages.count()).map(|index| languages.objectAtIndex(index).to_string()))
}

fn prefers_chinese(languages: impl IntoIterator<Item = impl AsRef<str>>) -> bool {
    for language in languages {
        let Some(prefix) = language.as_ref().get(..2) else {
            continue;
        };
        if prefix.eq_ignore_ascii_case("zh") {
            return true;
        }
        if prefix.eq_ignore_ascii_case("en") {
            return false;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_entry_limit_defaults_and_large_values_are_preserved() {
        assert_eq!(entry_limit(None), 64);
        for raw in [isize::MIN, -1] {
            assert_eq!(entry_limit(Some(raw)), 64);
        }
        assert_eq!(entry_limit(Some(0)), 0);
        assert_eq!(entry_limit(Some(1)), 1);
        assert_eq!(entry_limit(Some(128)), 128);
        assert_eq!(entry_limit(Some(1024)), 1024);
        assert_eq!(entry_limit(Some(u32::MAX as isize + 2)), u32::MAX);
    }

    #[test]
    fn missing_and_corrupt_shortcuts_use_defaults_but_empty_clears() {
        let custom = "Control+KeyB".parse::<HotKey>().unwrap();
        for action in Shortcut::ALL {
            let default = crate::macos::hotkey::default_hotkey(action);
            assert_eq!(Settings::default().shortcut(action), default);
            assert_eq!(parse_shortcut(action, None), default);
            assert_eq!(parse_shortcut(action, Some("")), None);
            assert_eq!(parse_shortcut(action, Some("invalid chord")), default);
            assert_eq!(
                parse_shortcut(action, Some(&custom.to_string())),
                Some(custom)
            );
        }
    }

    #[test]
    fn large_retention_values_are_preserved_without_wrapping() {
        assert_eq!(retention_limits(None, None), Retention::default());
        assert_eq!(retention_limits(Some(-1), Some(-1)), Retention::default());
        let unlimited = retention_limits(Some(0), Some(0));
        assert_eq!(unlimited.max_entries, 0);
        assert_eq!(unlimited.max_age_days, 0);
        let large = retention_limits(Some(10_000), Some(1_000));
        assert_eq!(large.max_entries, 10_000);
        assert_eq!(large.max_age_days, 1_000);
        assert_eq!(large.max_bytes, None);
        let saturated = retention_limits(Some(isize::MAX), Some(u32::MAX as isize + 2));
        assert_eq!(saturated.max_entries, isize::MAX as usize);
        assert_eq!(saturated.max_age_days, u32::MAX);
    }

    #[test]
    fn first_supported_language_wins() {
        assert!(prefers_chinese(["fr", "ZH-Hant", "en-US"]));
        assert!(!prefers_chinese(["ja", "en-GB", "zh-Hans"]));
        assert!(!prefers_chinese(["de", "fr"]));
        assert!(!prefers_chinese(std::iter::empty::<&str>()));
    }

    #[test]
    fn read_integer_rejects_booleans_and_parses_numbers_and_strings() {
        use objc2::AnyThread;

        let suite = NSString::from_str(&format!(
            "com.clipmini.tests.defaults.{}",
            std::process::id()
        ));
        let defaults = NSUserDefaults::initWithSuiteName(NSUserDefaults::alloc(), Some(&suite))
            .expect("isolated test suite");
        let key = ns_string!("testInteger");

        defaults.setBool_forKey(false, key);
        assert_eq!(read_integer(&defaults, key), None);
        defaults.setBool_forKey(true, key);
        assert_eq!(read_integer(&defaults, key), None);

        defaults.setInteger_forKey(0, key);
        assert_eq!(read_integer(&defaults, key), Some(0));
        defaults.setInteger_forKey(256, key);
        assert_eq!(read_integer(&defaults, key), Some(256));

        unsafe {
            defaults.setObject_forKey(Some(&as_object(NSString::from_str(" 42 "))), key);
        }
        assert_eq!(read_integer(&defaults, key), Some(42));
        unsafe {
            defaults.setObject_forKey(Some(&as_object(NSString::from_str("invalid"))), key);
        }
        assert_eq!(read_integer(&defaults, key), None);

        defaults.removePersistentDomainForName(&suite);
    }
}
