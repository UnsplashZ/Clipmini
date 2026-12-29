//! Windows application settings, constants and small shared state types.

use std::collections::HashSet;
use std::str::FromStr;
use std::time::Duration;

use clipmini::constants::MIB;
use clipmini::{EntryKind, EntrySummary, Retention, SaveMode};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use serde::{Deserialize, Serialize};

pub use clipmini::constants::{
    CLIPBOARD_POLL_INTERVAL_MS, MODIFIER_RELEASE_TIMEOUT_MS, SLOW_READ_THRESHOLD_MS,
};

pub const POLL_INTERVAL: Duration = Duration::from_millis(CLIPBOARD_POLL_INTERVAL_MS);
pub const UI_TICK_INTERVAL: Duration = Duration::from_millis(50);
pub const SLOW_READ_THRESHOLD: Duration = Duration::from_millis(SLOW_READ_THRESHOLD_MS);
pub const MODIFIER_RELEASE_TIMEOUT: Duration = Duration::from_millis(MODIFIER_RELEASE_TIMEOUT_MS);
pub const MODIFIER_POLL_INTERVAL: Duration = Duration::from_millis(20);
pub const HISTORY_DB_FILE: &str = "history.db";
pub const SETTINGS_FILE: &str = "settings.json";

pub const DEFAULT_MAX_ENTRY_MIB: u32 = 64;
pub const SNAPSHOT_LIMIT: usize = 2_000;

pub const PANEL_WIDTH: f64 = 480.0;
pub const PANEL_TOP_MARGIN: f64 = 64.0;
pub const PANEL_SIDE_MARGIN: f64 = 24.0;
pub const PANEL_BORDER: f64 = 1.0;
pub const PANEL_HORIZONTAL_INSET: f64 = 12.0;
pub const DRAG_HANDLE_HEIGHT: f64 = 14.0;
pub const SEARCH_BOX_HEIGHT: f64 = 36.0;
pub const SEARCH_HEIGHT: f64 = DRAG_HANDLE_HEIGHT + SEARCH_BOX_HEIGHT;
pub const FILTER_HEIGHT: f64 = 40.0;
pub const LIST_VERTICAL_INSET: f64 = 10.0;
pub const ROW_HEIGHT: f64 = 60.0;
pub const DEFAULT_VISIBLE_ROWS: usize = 7;
pub const VISIBLE_ROWS: std::ops::RangeInclusive<usize> = 4..=10;
pub const EMPTY_LIST_HEIGHT: f64 = 132.0;
pub const FOOTER_HEIGHT: f64 = 50.0;
pub const FOOTER_BUTTON_HEIGHT: f64 = 32.0;
pub const MULTI_FOOTER_EXTRA_HEIGHT: f64 = 20.0;
pub const FEEDBACK_FOOTER_EXTRA_HEIGHT: f64 = 22.0;
pub const PANEL_CORNER_RADIUS: f64 = 8.0;

pub const fn panel_fixed_height(filter_height: f64) -> f64 {
    SEARCH_HEIGHT + filter_height + 2.0 * LIST_VERTICAL_INSET + FOOTER_HEIGHT + 2.0 * PANEL_BORDER
}

pub const STATUS_TRANSIENT_DURATION: Duration = Duration::from_millis(1500);
pub const PASTE_ERROR_DURATION: Duration = Duration::from_secs(4);
pub const ONBOARDING_WIDTH: f64 = 520.0;
pub const ONBOARDING_HEIGHT: f64 = 420.0;
pub const SETTINGS_WIDTH: f64 = 640.0;
pub const SETTINGS_HEIGHT: f64 = 720.0;
pub const QUICKLOOK_WIDTH: f64 = 720.0;
pub const QUICKLOOK_HEIGHT: f64 = 560.0;
pub const HOVER_WIDTH: f64 = 380.0;
pub const HOVER_MIN_WIDTH: f64 = 210.0;
pub const HOVER_TEXT_HEIGHT: f64 = 280.0;
pub const HOVER_IMAGE_WIDTH: f64 = 600.0;
pub const HOVER_IMAGE_HEIGHT: f64 = 440.0;
pub const HOVER_SWITCH_DELAY_MS: i64 = 60;
pub const HOVER_PADDING: f64 = 14.0;
pub const HOVER_HEADER_HEIGHT: f64 = 24.0;
pub const HOVER_HEADER_GAP: f64 = 10.0;
pub const HOVER_SHOW_DELAY_MS: i64 = 280;
pub const HOVER_LEAVE_DELAY_MS: i64 = 220;
pub const OCR_WIDTH: f64 = 480.0;
pub const OCR_HEIGHT: f64 = 380.0;
pub const COMPOSE_WIDTH: f64 = 560.0;
pub const COMPOSE_HEIGHT: f64 = 520.0;
pub const SCALE_MIN: isize = 85;
pub const SCALE_MAX: isize = 135;
pub const SCALE_STEP: isize = 5;

pub const TABLE_APP_EXECUTABLES: &[&str] = &["excel.exe", "et.exe"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TableMode {
    #[serde(rename = "textFirst")]
    TextFirst,
    #[serde(rename = "richText")]
    RichText,
}

/// Application appearance. Follows the Windows setting by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppTheme {
    #[default]
    System,
    Light,
    Dark,
}

impl<'de> Deserialize<'de> for AppTheme {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Option::<String>::deserialize(deserializer)?;
        Ok(match value.as_deref() {
            Some("light") => Self::Light,
            Some("dark") => Self::Dark,
            _ => Self::System,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Shortcut {
    Panel = 0,
    Pause = 1,
    PastePlain = 2,
}

impl Shortcut {
    pub const ALL: [Self; 3] = [Self::Panel, Self::Pause, Self::PastePlain];
}

pub fn reserved_paste_shortcut(hotkey: &HotKey) -> bool {
    hotkey.key == Code::KeyV && hotkey.mods == Modifiers::CONTROL
}

pub fn storage_hotkey(hotkey: HotKey) -> String {
    hotkey.to_string()
}

pub fn parse_hotkey(text: &str) -> Option<HotKey> {
    let normalized = text
        .split('+')
        .map(|part| {
            if part.trim().eq_ignore_ascii_case("win") {
                "Meta"
            } else {
                part
            }
        })
        .collect::<Vec<_>>()
        .join("+");
    HotKey::from_str(&normalized).ok()
}

pub fn display_hotkey(hotkey: HotKey) -> String {
    let mut parts: Vec<String> = Vec::new();
    if hotkey.mods.contains(Modifiers::META) {
        parts.push("Win".into());
    }
    if hotkey.mods.contains(Modifiers::CONTROL) {
        parts.push("Ctrl".into());
    }
    if hotkey.mods.contains(Modifiers::ALT) {
        parts.push("Alt".into());
    }
    if hotkey.mods.contains(Modifiers::SHIFT) {
        parts.push("Shift".into());
    }
    parts.push(key_label(hotkey.key));
    parts.join("+")
}

fn key_label(code: Code) -> String {
    let text = code.to_string();
    match text.as_str() {
        "Space" => "Space".into(),
        "Backquote" => "`".into(),
        "Minus" => "-".into(),
        "Equal" => "=".into(),
        "BracketLeft" => "[".into(),
        "BracketRight" => "]".into(),
        "Backslash" => "\\".into(),
        "Semicolon" => ";".into(),
        "Quote" => "'".into(),
        "Comma" => ",".into(),
        "Period" => ".".into(),
        "Slash" => "/".into(),
        _ => text
            .strip_prefix("Key")
            .or_else(|| text.strip_prefix("Digit"))
            .unwrap_or(&text)
            .to_owned(),
    }
}

fn file_extension(value: &str) -> &str {
    value.trim().trim_start_matches('.').trim_start()
}

pub fn parse_excluded_file_types(raw: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    raw.split([',', '，', ';', '；', '\n', '\r'])
        .map(file_extension)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase)
        .filter(|value| seen.insert(value.clone()))
        .collect()
}

pub fn format_excluded_file_types(types: &[String]) -> String {
    types.join(", ")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionSettings {
    #[serde(default = "default_max_entries")]
    pub max_entries: usize,
    #[serde(default = "default_max_age_days")]
    pub max_age_days: u32,
    #[serde(default)]
    pub max_bytes: Option<u64>,
}

fn default_max_entries() -> usize {
    clipmini::constants::DEFAULT_MAX_ENTRIES
}

fn default_max_age_days() -> u32 {
    clipmini::constants::DEFAULT_MAX_AGE_DAYS
}

impl Default for RetentionSettings {
    fn default() -> Self {
        Self {
            max_entries: default_max_entries(),
            max_age_days: default_max_age_days(),
            max_bytes: None,
        }
    }
}

impl RetentionSettings {
    pub fn retention(&self) -> Retention {
        Retention {
            max_entries: self.max_entries,
            max_age_days: self.max_age_days,
            max_bytes: self.max_bytes,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortcutSettings {
    #[serde(default = "default_panel_shortcut")]
    pub panel: Option<String>,
    #[serde(default = "default_pause_shortcut")]
    pub pause: Option<String>,
    #[serde(default)]
    pub paste_plain: Option<String>,
}

fn default_panel_shortcut() -> Option<String> {
    Some(storage_hotkey(HotKey::new(
        Some(Modifiers::META | Modifiers::ALT),
        Code::KeyV,
    )))
}

fn default_pause_shortcut() -> Option<String> {
    Some(storage_hotkey(HotKey::new(
        Some(Modifiers::META | Modifiers::ALT | Modifiers::SHIFT),
        Code::KeyV,
    )))
}

impl ShortcutSettings {
    pub fn get(&self, action: Shortcut) -> Option<HotKey> {
        let value = match action {
            Shortcut::Panel => &self.panel,
            Shortcut::Pause => &self.pause,
            Shortcut::PastePlain => &self.paste_plain,
        };
        value.as_deref().and_then(parse_hotkey)
    }

    pub fn set(&mut self, action: Shortcut, hotkey: Option<HotKey>) {
        let value = hotkey.map(storage_hotkey);
        match action {
            Shortcut::Panel => self.panel = value,
            Shortcut::Pause => self.pause = value,
            Shortcut::PastePlain => self.paste_plain = value,
        }
    }
}

impl Default for ShortcutSettings {
    fn default() -> Self {
        Self {
            panel: default_panel_shortcut(),
            pause: default_pause_shortcut(),
            paste_plain: None,
        }
    }
}

/// Last physical screen position of the clipboard panel, in virtual-screen
/// pixels, saved after the user drags it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelPosition {
    pub x: i32,
    pub y: i32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub capture_enabled: bool,
    pub excluded_apps: Vec<String>,
    pub excluded_file_types: Vec<String>,
    pub max_entry_mib: u32,
    pub retention: RetentionSettings,
    pub table_mode: TableMode,
    pub has_seen_onboarding: bool,
    pub shortcuts: ShortcutSettings,
    pub hide_previews: bool,
    pub visible_rows: usize,
    pub panel_scale: isize,
    pub panel_position: Option<PanelPosition>,
    pub auto_check_updates: bool,
    pub last_update_check_ms: Option<i64>,
    pub paused: bool,
    pub pause_until_ms: Option<i64>,
    /// Installed UI font family; `None` keeps the system font.
    pub font_family: Option<String>,
    pub theme: AppTheme,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            capture_enabled: true,
            excluded_apps: Vec::new(),
            excluded_file_types: Vec::new(),
            max_entry_mib: DEFAULT_MAX_ENTRY_MIB,
            retention: RetentionSettings::default(),
            table_mode: TableMode::TextFirst,
            has_seen_onboarding: false,
            shortcuts: ShortcutSettings::default(),
            hide_previews: false,
            visible_rows: DEFAULT_VISIBLE_ROWS,
            panel_scale: 100,
            panel_position: None,
            auto_check_updates: true,
            last_update_check_ms: None,
            paused: false,
            pause_until_ms: None,
            font_family: None,
            theme: AppTheme::System,
        }
    }
}

impl Settings {
    pub fn max_entry_bytes(&self) -> u64 {
        if self.max_entry_mib == 0 {
            u64::MAX
        } else {
            u64::from(self.max_entry_mib) * MIB
        }
    }

    pub fn shortcut(&self, action: Shortcut) -> Option<HotKey> {
        self.shortcuts.get(action)
    }

    pub fn set_shortcut(&mut self, action: Shortcut, hotkey: Option<HotKey>) {
        self.shortcuts.set(action, hotkey);
    }

    /// Clears any saved binding that uses the reserved plain Ctrl+V paste combination.
    /// Returns `true` when at least one shortcut was cleared.
    pub fn sanitize_reserved_shortcuts(&mut self) -> bool {
        let mut cleared = false;
        for action in Shortcut::ALL {
            if self
                .shortcut(action)
                .is_some_and(|hotkey| reserved_paste_shortcut(&hotkey))
            {
                self.set_shortcut(action, None);
                cleared = true;
            }
        }
        cleared
    }

    pub fn excludes_file_extension(&self, ext: &str) -> bool {
        let ext = file_extension(ext);
        if ext.is_empty() {
            return false;
        }
        self.excluded_file_types.iter().any(|excluded| {
            let rule = file_extension(excluded);
            rule.eq_ignore_ascii_case(ext)
                || (!ext.is_ascii() && rule.to_lowercase() == ext.to_lowercase())
        })
    }

    pub fn excludes_format(&self, format: &str) -> bool {
        fn canonical(value: &str) -> &str {
            match value {
                "public.png" => "png",
                "public.tiff" | "cf_tiff" | "tif" => "tiff",
                "public.rtf" | "rich text format" | "rich_text" => "rtf",
                "public.html" | "windows.cf-html" | "html format" | "htm" => "html",
                "cf_bitmap" | "cf_dib" | "cf_dibv5" | "bmp" | "dibv5" => "dib",
                "txt"
                | "public.text"
                | "public.plain-text"
                | "public.utf8-plain-text"
                | "public.utf16-plain-text"
                | "public.utf16-external-plain-text"
                | "cf_unicodetext"
                | "cf_text" => "text",
                _ => value,
            }
        }

        if self.excluded_file_types.is_empty() {
            return false;
        }
        let value = file_extension(format).to_ascii_lowercase();
        let suffix = value.rsplit_once('.').map(|(_, suffix)| suffix);
        let format = canonical(&value);
        self.excluded_file_types.iter().any(|excluded| {
            let excluded = file_extension(excluded).to_ascii_lowercase();
            format == canonical(&excluded) || suffix == Some(excluded.as_str())
        })
    }

    pub fn excludes_app(&self, identity: Option<&str>) -> bool {
        let Some(identity) = identity else {
            return false;
        };
        self.excluded_apps
            .iter()
            .any(|rule| crate::platform::process::matches_app(rule, identity))
    }

    pub fn is_table_source(exe: Option<&str>) -> bool {
        exe.map(|exe| {
            TABLE_APP_EXECUTABLES
                .iter()
                .any(|value| value.eq_ignore_ascii_case(exe))
        })
        .unwrap_or(false)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Text,
    Rich,
    Image,
    Table,
}

impl RowKind {
    pub fn from_entry(entry: &EntrySummary) -> Self {
        match entry.kind {
            EntryKind::Image => Self::Image,
            EntryKind::RichText => Self::Rich,
            EntryKind::Text if entry.mode == SaveMode::TableText => Self::Table,
            EntryKind::Text => Self::Text,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Thumbnail {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, PartialEq)]
pub struct RowModel {
    pub summary: EntrySummary,
    pub display_title: String,
    pub hit: Option<clipmini::history::SearchHit>,
    pub source_label: String,
    pub time_label: String,
    pub kind: RowKind,
}

/// Normalizes the first line of an entry summary into a single whitespace-collapsed
/// string once when building a `RowModel`.
pub fn normalize_single_line(raw: &str) -> String {
    let raw = raw.trim();
    let line = raw.split_once(['\r', '\n']).map_or(raw, |(line, _)| line);
    let mut out = String::with_capacity(line.len());
    let mut need_space = false;
    for word in line.split_whitespace() {
        if need_space {
            out.push(' ');
        }
        out.push_str(word);
        need_space = true;
    }
    out
}

impl RowModel {
    pub fn has_text(&self) -> bool {
        self.summary.has_text
    }

    pub fn mode_label(&self, strings: crate::ui::strings::Strings) -> String {
        strings.mode_label(self.summary.mode, self.summary.kind)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureProblem {
    TooLarge,
    ReadFailed,
    SaveFailed,
    StorageUnavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteOutcome {
    Pasted,
    Copied,
    CopiedElevation,
    NoClipboardText,
    TargetExcluded,
    ClipboardProtected,
    UnsupportedNullText,
    Failed,
    CancelStale,
    CancelClipboardChanged,
    CancelTargetChanged,
    CancelTargetExited,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OcrOutcome {
    Text(String),
    NoText,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrontmostApp {
    pub pid: u32,
    pub identity: Option<String>,
    pub exe: Option<String>,
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetSnapshot {
    pub pid: u32,
    pub hwnd: isize,
    pub focus_hwnd: isize,
    pub exe: Option<String>,
    pub name: Option<String>,
    pub window_rect: Option<[i32; 4]>,
    pub identity: Option<String>,
}

#[cfg(test)]
mod tests {
    #[test]
    fn extension_rules_are_symmetric() {
        let settings = Settings {
            excluded_file_types: vec![".pdf".into(), " .DOCX ".into()],
            ..Default::default()
        };
        assert!(settings.excludes_file_extension(" PDF "));
        assert!(settings.excludes_file_extension(".docx"));
        assert!(!settings.excludes_file_extension("doc"));
    }

    use super::*;

    #[test]
    fn format_aliases_match_saved_names_and_settings_input_in_both_directions() {
        for (name, short) in [
            ("HTML Format", "htm"),
            ("windows.cf-html", "html"),
            ("Rich Text Format", "rtf"),
            ("CF_UNICODETEXT", "txt"),
            ("CF_TEXT", "text"),
            ("public.utf16-plain-text", "text"),
            ("public.png", "png"),
            ("CF_DIBV5", "bmp"),
            ("CF_TIFF", "tif"),
        ] {
            let mut settings = Settings {
                excluded_file_types: vec![name.to_ascii_uppercase()],
                ..Settings::default()
            };
            assert!(settings.excludes_format(short), "{name}");
            settings.excluded_file_types = parse_excluded_file_types(name);
            assert!(settings.excludes_format(short), "{name}");
            settings.excluded_file_types = parse_excluded_file_types(short);
            assert!(settings.excludes_format(name), "{name}");
        }
    }

    #[test]
    fn text_format_filter_accepts_txt() {
        let mut settings = Settings::default();
        settings.excluded_file_types.push("txt".into());
        assert!(settings.excludes_format("text"));
        assert!(settings.excludes_format("public.utf8-plain-text"));
        assert!(!settings.excludes_format("html"));

        settings.excluded_file_types = vec!["htm".into(), "tif".into(), "dib".into()];
        assert!(settings.excludes_format("html"));
        assert!(settings.excludes_format("tiff"));
        assert!(settings.excludes_format("bmp"));
        assert!(settings.excludes_format("dib"));
    }

    #[test]
    fn app_filter_matches_executable_names_and_stems() {
        let mut settings = Settings::default();
        settings.excluded_apps.push("chrome.exe".into());
        assert!(settings.excludes_app(Some(r"C:\Program Files\Google\Chrome\chrome.exe")));
        assert!(!settings.excludes_app(Some(r"C:\Program Files\Mozilla\firefox.exe")));
        settings.excluded_apps = vec!["notepad".into()];
        assert!(settings.excludes_app(Some(r"C:\Windows\notepad.exe")));
    }

    #[test]
    fn legacy_settings_preserve_recording_and_cleared_shortcuts() {
        let mut settings: Settings = serde_json::from_str(
            r#"{"capture_enabled":false,"paused":true,"shortcuts":{"panel":null},"retention":{"max_entries":400}}"#,
        )
        .unwrap();
        assert!(!settings.capture_enabled && settings.paused);
        assert!(!settings.hide_previews);
        assert_eq!(settings.retention.retention().max_bytes, None);
        assert_eq!(settings.shortcut(Shortcut::Panel), None);
        assert_eq!(settings.shortcut(Shortcut::PastePlain), None);
        let pause = settings.shortcut(Shortcut::Pause).unwrap();
        settings.retention.max_bytes = Some(256 * MIB);
        settings.hide_previews = true;
        let key = HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyT);
        settings.set_shortcut(Shortcut::PastePlain, Some(key));
        let mut restored: Settings =
            serde_json::from_value(serde_json::to_value(&settings).unwrap()).unwrap();
        assert_eq!(restored.retention.retention().max_bytes, Some(256 * MIB));
        assert!(restored.hide_previews);
        assert_eq!(restored.shortcut(Shortcut::PastePlain), Some(key));
        restored.set_shortcut(Shortcut::PastePlain, None);
        let cleared: Settings =
            serde_json::from_value(serde_json::to_value(restored).unwrap()).unwrap();
        assert_eq!(cleared.shortcut(Shortcut::PastePlain), None);
        assert_eq!(cleared.shortcut(Shortcut::Pause), Some(pause));
    }

    #[test]
    fn font_family_defaults_to_system_and_survives_json() {
        let settings = Settings::default();
        assert!(settings.font_family.is_none());

        let settings = Settings {
            font_family: Some("SimSun".into()),
            ..Settings::default()
        };
        let json = serde_json::to_string(&settings).expect("settings serialize");
        let parsed: Settings = serde_json::from_str(&json).expect("settings parse");
        assert_eq!(parsed.font_family.as_deref(), Some("SimSun"));
    }

    #[test]
    fn panel_position_roundtrips_and_defaults_to_unset() {
        assert!(Settings::default().panel_position.is_none());
        let settings = Settings {
            panel_position: Some(PanelPosition { x: -1280, y: 140 }),
            ..Settings::default()
        };
        let json = serde_json::to_string(&settings).expect("settings serialize");
        let parsed: Settings = serde_json::from_str(&json).expect("settings parse");
        assert_eq!(
            parsed.panel_position,
            Some(PanelPosition { x: -1280, y: 140 })
        );
    }

    #[test]
    fn theme_defaults_to_system_and_unknown_values_fall_back() {
        assert_eq!(Settings::default().theme, AppTheme::System);
        let dark: Settings = serde_json::from_str(r#"{"theme":"dark"}"#).expect("dark parse");
        assert_eq!(dark.theme, AppTheme::Dark);
        let light: Settings = serde_json::from_str(r#"{"theme":"light"}"#).expect("light parse");
        assert_eq!(light.theme, AppTheme::Light);
        let unknown: Settings =
            serde_json::from_str(r#"{"theme":"sepia"}"#).expect("unknown parse");
        assert_eq!(unknown.theme, AppTheme::System);
        let json = serde_json::to_string(&Settings {
            theme: AppTheme::Light,
            ..Settings::default()
        })
        .expect("serialize");
        assert!(json.contains(r#""theme":"light""#));
    }

    #[test]
    fn sanitize_clears_ctrl_v_for_every_shortcut() {
        let ctrl_v = HotKey::new(Some(Modifiers::CONTROL), Code::KeyV);
        let mut settings = Settings::default();
        for action in Shortcut::ALL {
            settings.set_shortcut(action, Some(ctrl_v));
        }
        assert!(settings.sanitize_reserved_shortcuts());
        for action in Shortcut::ALL {
            assert_eq!(settings.shortcut(action), None, "{action:?}");
        }
        assert!(!settings.sanitize_reserved_shortcuts());
    }

    #[test]
    fn sanitize_keeps_allowed_shortcuts() {
        let bindings = [
            (
                Shortcut::Panel,
                HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyV),
            ),
            (
                Shortcut::Pause,
                HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyV),
            ),
            (
                Shortcut::PastePlain,
                HotKey::new(Some(Modifiers::ALT), Code::KeyV),
            ),
        ];
        let mut settings = Settings::default();
        for (action, hotkey) in bindings {
            settings.set_shortcut(action, Some(hotkey));
        }
        assert!(!settings.sanitize_reserved_shortcuts());
        for (action, hotkey) in bindings {
            assert_eq!(settings.shortcut(action), Some(hotkey), "{action:?}");
        }
    }

    #[test]
    fn zero_limits_mean_unlimited_and_omitted_fields_keep_defaults() {
        let defaults: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(defaults.max_entry_mib, DEFAULT_MAX_ENTRY_MIB);
        assert_eq!(defaults.max_entry_bytes(), 64 * MIB);
        assert_eq!(defaults.retention.max_entries, 500);
        assert_eq!(defaults.retention.max_age_days, 7);

        let unlimited: Settings = serde_json::from_str(
            r#"{"max_entry_mib":0,"retention":{"max_entries":0,"max_age_days":0}}"#,
        )
        .unwrap();
        assert_eq!(unlimited.max_entry_mib, 0);
        assert_eq!(unlimited.max_entry_bytes(), u64::MAX);
        assert_eq!(unlimited.retention.max_entries, 0);
        assert_eq!(unlimited.retention.max_age_days, 0);
    }

    #[test]
    fn paste_shortcut_is_reserved_only_for_plain_ctrl_v() {
        let ctrl_v = HotKey::new(Some(Modifiers::CONTROL), Code::KeyV);
        assert!(reserved_paste_shortcut(&ctrl_v));
        for hotkey in [
            HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyV),
            HotKey::new(Some(Modifiers::CONTROL), Code::KeyC),
            HotKey::new(Some(Modifiers::ALT), Code::KeyV),
            HotKey::new(None, Code::KeyV),
        ] {
            assert!(!reserved_paste_shortcut(&hotkey), "{hotkey:?}");
        }
    }

    #[test]
    fn parse_hotkey_normalizes_win_modifier_case_insensitively() {
        let expected = HotKey::new(Some(Modifiers::META | Modifiers::ALT), Code::KeyV);
        for raw in ["Win+Alt+V", "win+Alt+V", "WIN+Alt+V", "wIn+alt+v"] {
            assert_eq!(parse_hotkey(raw), Some(expected), "{raw}");
        }
    }
}
