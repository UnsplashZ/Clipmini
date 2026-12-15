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

pub const RETENTION_MIN_ENTRIES: usize = 10;
pub const RETENTION_MAX_ENTRIES: usize = 2_000;
pub const RETENTION_MIN_DAYS: u32 = 1;
pub const RETENTION_MAX_DAYS: u32 = 365;
pub const MAX_ENTRY_MIN_MIB: u32 = 1;
pub const MAX_ENTRY_MAX_MIB: u32 = 256;
pub const DEFAULT_MAX_ENTRY_MIB: u32 = 64;
pub const SNAPSHOT_LIMIT: usize = RETENTION_MAX_ENTRIES;

pub const PANEL_WIDTH: f64 = 480.0;
pub const PANEL_TOP_MARGIN: f64 = 64.0;
pub const PANEL_BOTTOM_MARGIN: f64 = 32.0;
pub const PANEL_SIDE_MARGIN: f64 = 24.0;
pub const ROW_HEIGHT: f64 = 60.0;
pub const DEFAULT_VISIBLE_ROWS: usize = 7;
pub const VISIBLE_ROWS: std::ops::RangeInclusive<usize> = 4..=10;
pub const EMPTY_LIST_HEIGHT: f64 = 132.0;
pub const FOOTER_HEIGHT: f64 = 40.0;
pub const SEARCH_HEIGHT: f64 = 70.0;
pub const PANEL_CORNER_RADIUS: f64 = 8.0;
pub const TOAST_DURATION: Duration = Duration::from_secs(3);
pub const ONBOARDING_WIDTH: f64 = 520.0;
pub const ONBOARDING_HEIGHT: f64 = 420.0;
pub const SETTINGS_WIDTH: f64 = 640.0;
pub const SETTINGS_HEIGHT: f64 = 720.0;
pub const QUICKLOOK_WIDTH: f64 = 720.0;
pub const QUICKLOOK_HEIGHT: f64 = 560.0;
pub const HOVER_WIDTH: f64 = 380.0;
pub const HOVER_MIN_WIDTH: f64 = 210.0;
pub const HOVER_TEXT_HEIGHT: f64 = 280.0;
pub const HOVER_IMAGE_HEIGHT: f64 = 260.0;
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
pub const STATUS_TRANSIENT_DURATION: Duration = Duration::from_secs(6);
pub const TABLE_MODE_TEXT_FIRST: &str = "textFirst";
pub const TABLE_MODE_RICH_TEXT: &str = "richText";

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

impl TableMode {
    pub fn setting_value(self) -> &'static str {
        match self {
            Self::TextFirst => TABLE_MODE_TEXT_FIRST,
            Self::RichText => TABLE_MODE_RICH_TEXT,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Shortcut {
    Panel = 0,
    Pause = 1,
}

impl Shortcut {
    pub const ALL: [Self; 2] = [Self::Panel, Self::Pause];
}

pub fn default_hotkey(action: Shortcut) -> HotKey {
    match action {
        Shortcut::Panel => HotKey::new(Some(Modifiers::META | Modifiers::ALT), Code::KeyV),
        Shortcut::Pause => HotKey::new(
            Some(Modifiers::META | Modifiers::ALT | Modifiers::SHIFT),
            Code::KeyV,
        ),
    }
}

pub fn storage_hotkey(hotkey: HotKey) -> String {
    hotkey.to_string()
}

pub fn parse_hotkey(text: &str) -> Option<HotKey> {
    let normalized = text.replace("Win+", "Meta+").replace("win+", "meta+");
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
        "KeyV" => "V".into(),
        "KeyC" => "C".into(),
        "KeyX" => "X".into(),
        "Digit1" => "1".into(),
        "Digit0" => "0".into(),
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
        .map(str::to_ascii_lowercase)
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
        }
    }
}

impl RetentionSettings {
    pub fn retention(&self) -> Retention {
        Retention {
            max_entries: self.max_entries,
            max_age_days: self.max_age_days,
            max_bytes: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortcutSettings {
    #[serde(default = "default_panel_shortcut")]
    pub panel: Option<String>,
    #[serde(default = "default_pause_shortcut")]
    pub pause: Option<String>,
}

fn default_panel_shortcut() -> Option<String> {
    Some(storage_hotkey(default_hotkey(Shortcut::Panel)))
}

fn default_pause_shortcut() -> Option<String> {
    Some(storage_hotkey(default_hotkey(Shortcut::Pause)))
}

impl Default for ShortcutSettings {
    fn default() -> Self {
        Self {
            panel: default_panel_shortcut(),
            pause: default_pause_shortcut(),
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
        u64::from(self.max_entry_mib) * MIB
    }

    pub fn shortcut(&self, action: Shortcut) -> Option<HotKey> {
        match action {
            Shortcut::Panel => self.shortcuts.panel.as_deref().and_then(parse_hotkey),
            Shortcut::Pause => self.shortcuts.pause.as_deref().and_then(parse_hotkey),
        }
    }

    pub fn set_shortcut(&mut self, action: Shortcut, hotkey: Option<HotKey>) {
        let value = hotkey.map(storage_hotkey);
        match action {
            Shortcut::Panel => self.shortcuts.panel = value,
            Shortcut::Pause => self.shortcuts.pause = value,
        }
    }

    pub fn excludes_file_extension(&self, ext: &str) -> bool {
        let ext = file_extension(ext);
        self.excluded_file_types
            .iter()
            .any(|excluded| excluded.eq_ignore_ascii_case(ext))
    }

    pub fn excludes_format(&self, format: &str) -> bool {
        if self.excluded_file_types.is_empty() {
            return false;
        }
        let value = format.to_ascii_lowercase();
        let suffix = value.rsplit_once('.').map(|(_, suffix)| suffix);
        let alias = match value.as_str() {
            "public.png" | "png" => Some("png"),
            "public.rtf" | "rich text format" | "rich_text" => Some("rtf"),
            "windows.cf-html" | "html format" => Some("html"),
            "cf_dib" | "cf_dibv5" => Some("bmp"),
            _ => None,
        };
        let plain = matches!(
            value.as_str(),
            "text"
                | "txt"
                | "public.text"
                | "public.utf8-plain-text"
                | "public.utf16-plain-text"
                | "public.utf16-external-plain-text"
                | "cf_unicodetext"
                | "cf_text"
        );
        self.excluded_file_types.iter().any(|excluded| {
            value.eq_ignore_ascii_case(excluded)
                || suffix.is_some_and(|s| s.eq_ignore_ascii_case(excluded))
                || alias.is_some_and(|a| a.eq_ignore_ascii_case(excluded))
                || (plain
                    && (excluded.eq_ignore_ascii_case("txt")
                        || excluded.eq_ignore_ascii_case("text")))
        })
    }

    pub fn excludes_app(&self, identity: Option<&str>) -> bool {
        let Some(identity) = identity else {
            return false;
        };
        let path = std::path::Path::new(identity);
        let file_name = path.file_name().and_then(|name| name.to_str());
        let stem = path.file_stem().and_then(|name| name.to_str());
        self.excluded_apps.iter().any(|excluded| {
            excluded.eq_ignore_ascii_case(identity)
                || file_name.is_some_and(|name| name.eq_ignore_ascii_case(excluded))
                || stem.is_some_and(|stem| stem.eq_ignore_ascii_case(excluded))
        })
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
    pub hit: Option<clipmini::history::SearchHit>,
    pub source_label: String,
    pub time_label: String,
    pub kind: RowKind,
    pub thumbnail: Option<std::rc::Rc<Thumbnail>>,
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
    StorageUnavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteOutcome {
    Pasted,
    Copied,
    Failed,
    CancelStale,
    CancelClipboardChanged,
    CancelTargetChanged,
    CancelTargetExited,
    CancelModifiersHeld,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OcrOutcome {
    Text(String),
    NoText,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewKind {
    Text,
    Table,
    Image,
}

#[derive(Clone)]
pub enum PreviewBody {
    Text(String),
    Image(std::rc::Rc<Vec<u8>>),
}

pub struct SizedImage<T> {
    pub image: T,
    pub width: u32,
    pub height: u32,
    pub decoded_bytes: usize,
}

pub type ThumbnailImage = SizedImage<std::rc::Rc<Vec<u8>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryAction {
    DeleteRange { start: i64, end: i64 },
    DeleteIds,
    Clear,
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
    pub exe: Option<String>,
    pub name: Option<String>,
    pub window_rect: Option<[i32; 4]>,
    pub identity: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_format_filter_accepts_txt() {
        let mut settings = Settings::default();
        settings.excluded_file_types.push("txt".into());
        assert!(settings.excludes_format("text"));
        assert!(settings.excludes_format("public.utf8-plain-text"));
        assert!(!settings.excludes_format("html"));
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
}
