//! Native application constants and small shared state types.
//!
//! Byte budgets and polling intervals are re-exported from the core library so
//! there is exactly one source of truth for them.

use std::collections::HashSet;
use std::time::Duration;

use clipmini::constants::MIB;
use clipmini::{EntrySummary, Retention};
use global_hotkey::hotkey::HotKey;

pub use clipmini::constants::{
    CLIPBOARD_POLL_INTERVAL_MS, MODIFIER_RELEASE_TIMEOUT_MS, SLOW_READ_THRESHOLD_MS,
};

pub const POLL_INTERVAL: Duration = Duration::from_millis(CLIPBOARD_POLL_INTERVAL_MS);
pub const SLOW_READ_THRESHOLD: Duration = Duration::from_millis(SLOW_READ_THRESHOLD_MS);
pub const MODIFIER_RELEASE_TIMEOUT: Duration = Duration::from_millis(MODIFIER_RELEASE_TIMEOUT_MS);
pub const MODIFIER_POLL_INTERVAL: Duration = Duration::from_millis(20);

pub const KEYCHAIN_SERVICE: &str = "Clipmini.History";
pub const KEYCHAIN_ACCOUNT: &str = "history-key";
pub const HISTORY_DB_FILE: &str = "history.db";

pub const TABLE_APP_BUNDLE_IDS: &[&str] = &["com.microsoft.Excel", "com.apple.iWork.Numbers"];

pub const DEFAULT_MAX_ENTRY_MIB: u32 = 64;

pub fn history_byte_limit(mib: isize) -> Option<u64> {
    if mib <= 0 {
        return None;
    }
    u64::try_from(mib).ok()?.checked_mul(MIB)
}

pub fn parse_history_byte_limit(raw: &str) -> Option<Option<u64>> {
    let mib = raw.trim().parse::<u64>().ok()?;
    if mib == 0 {
        return Some(None);
    }
    isize::try_from(mib).ok()?;
    mib.checked_mul(MIB).map(Some)
}

pub const SNAPSHOT_LIMIT: usize = 2_000;

pub const PANEL_WIDTH: f64 = 480.0;
pub const PANEL_TOP_MARGIN: f64 = 64.0;
pub const PANEL_BOTTOM_MARGIN: f64 = 32.0;
pub const PANEL_SIDE_MARGIN: f64 = 24.0;
pub const PANEL_HORIZONTAL_INSET: f64 = 18.0;
pub const ROW_HEIGHT: f64 = 68.0;
pub const DEFAULT_VISIBLE_ROWS: usize = 7;
pub const VISIBLE_ROWS: std::ops::RangeInclusive<usize> = 4..=10;
pub const EMPTY_LIST_HEIGHT: f64 = 132.0;
pub const FOOTER_HEIGHT: f64 = 20.0;
pub const PANEL_CORNER_RADIUS: f64 = 24.0;
pub const PREVIEW_PADDING: f64 = 14.0;
pub const MENU_FEEDBACK_DURATION: Duration = Duration::from_millis(1200);
pub const ONBOARDING_WIDTH: f64 = 520.0;
pub const SETTINGS_WIDTH: f64 = 560.0;
pub const SETTINGS_HEIGHT: f64 = 520.0;
pub const SCALE_MIN: isize = 85;
pub const SCALE_MAX: isize = 135;
pub const SCALE_STEP: isize = 5;
pub const STATUS_TRANSIENT_DURATION: Duration = Duration::from_millis(1500);

pub const OCR_WIDTH: f64 = 480.0;
pub const OCR_HEIGHT: f64 = 380.0;
pub const OCR_SIDE_MARGIN: f64 = 24.0;
pub const OCR_VERTICAL_MARGIN: f64 = 64.0;

pub const TABLE_MODE_TEXT_FIRST: &str = "textFirst";
pub const TABLE_MODE_RICH_TEXT: &str = "richText";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TableMode {
    TextFirst = 0,
    RichText = 1,
}

impl TableMode {
    pub fn from_setting(value: Option<&str>) -> Self {
        match value {
            Some(TABLE_MODE_RICH_TEXT) => Self::RichText,
            _ => Self::TextFirst,
        }
    }

    pub fn setting_value(self) -> &'static str {
        match self {
            Self::TextFirst => TABLE_MODE_TEXT_FIRST,
            Self::RichText => TABLE_MODE_RICH_TEXT,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shortcut {
    Panel,
    Pause,
    PlainPaste,
}

impl Shortcut {
    pub const ALL: [Self; 3] = [Self::Panel, Self::Pause, Self::PlainPaste];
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub excluded_apps: Vec<String>,
    pub excluded_file_types: Vec<String>,
    pub max_entry_mib: u32,
    pub retention: Retention,
    pub table_mode: TableMode,
    pub has_seen_onboarding: bool,
    pub shortcuts: [Option<HotKey>; Shortcut::ALL.len()],
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            excluded_apps: Vec::new(),
            excluded_file_types: Vec::new(),
            max_entry_mib: DEFAULT_MAX_ENTRY_MIB,
            retention: Retention::default(),
            table_mode: TableMode::TextFirst,
            has_seen_onboarding: false,
            shortcuts: Shortcut::ALL.map(crate::macos::hotkey::default_hotkey),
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

    pub fn excludes_file_extension(&self, ext: &str) -> bool {
        let ext = file_extension(ext);
        self.excluded_file_types
            .iter()
            .any(|excluded| excluded.eq_ignore_ascii_case(ext))
    }

    pub fn excludes_uti(&self, uti: &str) -> bool {
        if self.excluded_file_types.is_empty() {
            return false;
        }
        let uti = uti.to_ascii_lowercase();
        // Most common UTIs already end in the extension (public.png,
        // com.adobe.pdf, etc.). Only aliases need an explicit mapping.
        let alias = match uti.as_str() {
            clipmini::UTI_TIFF => Some("tif"),
            "public.jpeg" => Some("jpg"),
            "public.svg-image" => Some("svg"),
            clipmini::UTI_HTML => Some("htm"),
            _ => None,
        };
        let plain = clipmini::is_plain_text_uti(&uti)
            || uti.eq_ignore_ascii_case(clipmini::UTI_NS_STRING_PBOARD_TYPE);
        let suffix = uti.rsplit_once('.').map(|(_, suffix)| suffix);
        self.excluded_file_types.iter().any(|ext| {
            uti.eq_ignore_ascii_case(ext)
                || suffix.is_some_and(|suffix| suffix.eq_ignore_ascii_case(ext))
                || alias.is_some_and(|alias| alias.eq_ignore_ascii_case(ext))
                || (plain && (ext.eq_ignore_ascii_case("txt") || ext.eq_ignore_ascii_case("text")))
        })
    }

    pub fn shortcut(&self, action: Shortcut) -> Option<HotKey> {
        self.shortcuts[action as usize]
    }

    pub fn excludes(&self, bundle_id: Option<&str>) -> bool {
        match bundle_id {
            Some(bundle_id) => self
                .excluded_apps
                .iter()
                .any(|excluded| excluded == bundle_id),
            None => false,
        }
    }

    pub fn is_table_source(bundle_id: Option<&str>) -> bool {
        bundle_id
            .map(|bundle| TABLE_APP_BUNDLE_IDS.contains(&bundle))
            .unwrap_or(false)
    }
}

/// Real macOS pasteboard access state. `Unknown` is used only when the system
/// call itself failed; it never enables capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ClipboardAccess {
    Unknown = 0,
    Default = 1,
    Ask = 2,
    AlwaysAllow = 3,
    AlwaysDeny = 4,
}

impl ClipboardAccess {
    pub fn from_raw(value: isize) -> Self {
        match value {
            0 => Self::Default,
            1 => Self::Ask,
            2 => Self::AlwaysAllow,
            3 => Self::AlwaysDeny,
            _ => Self::Unknown,
        }
    }

    pub fn atomic_value(self) -> u8 {
        self as u8
    }

    pub fn from_atomic(value: u8) -> Self {
        match value {
            1 => Self::Default,
            2 => Self::Ask,
            3 => Self::AlwaysAllow,
            4 => Self::AlwaysDeny,
            _ => Self::Unknown,
        }
    }

    pub fn allows_automatic_capture(self) -> bool {
        self == Self::AlwaysAllow
    }
}

/// Frontmost application snapshot, updated from workspace notifications on the
/// main thread and read by the background capture worker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrontmostApp {
    pub pid: i32,
    pub bundle_id: Option<String>,
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TargetSnapshot {
    pub pid: i32,
    pub bundle_id: Option<String>,
    pub name: Option<String>,
    pub window_id: Option<u32>,
    pub window_frame: Option<[f64; 4]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedbackKind {
    Success,
    Warning,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureProblem {
    TooLarge,
    ReadFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteOutcome {
    AutoPasted(i64),
    CopiedForManualPaste(i64),
    CancelTargetChanged,
    CancelTargetExited,
    CancelClipboardChanged,
    CancelModifiersHeld,
    NoPlainText,
    ClipboardDenied,
    SecureInput,
    CancelStale,
    Failed,
}

/// Outcome of one explicit OCR request. Recognized text stays only in the
/// window and, for a paste, in the in-memory paste task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OcrOutcome {
    Text(String),
    NoText,
    ImageError,
    HistoryError,
    RecognitionError(String),
    Canceled,
}

#[derive(Clone, Copy)]
pub enum PreviewKind {
    Hover { width_px: u32, height_px: u32 },
    Image,
    Text,
}

#[derive(Clone, Debug)]
pub enum PreviewBody {
    Image(objc2_core_foundation::CFRetained<objc2_core_graphics::CGImage>),
    Text(std::sync::Arc<String>),
}

#[derive(Clone, Debug)]
pub struct SizedImage<T> {
    pub image: T,
    pub pixels: (usize, usize),
}

pub type Thumbnail = SizedImage<objc2::rc::Retained<objc2_app_kit::NSImage>>;

#[derive(Clone, Debug)]
pub enum HistoryAction {
    Clear,
    Delete { id: i64, generation: u64 },
    DeleteRange { ids: Vec<i64>, start: i64, end: i64 },
    Prune,
    DeleteSource(String),
}

#[derive(Clone, Copy, Debug)]
pub enum StorageFailure {
    Location(std::io::ErrorKind),
    Key(crate::macos::keychain::KeychainError),
    Decryption,
    UnsupportedSchema(i64),
    InvalidDatabase,
    DatabaseBusy,
    Open(Option<i32>),
    Prune(Option<i32>),
    Worker(std::io::ErrorKind),
}

#[derive(Clone, Debug)]
pub enum UiEvent {
    StorageReady,
    StorageFailed(StorageFailure),
    SummariesLoaded {
        token: u64,
        rows: Result<clipmini::history::HistorySnapshot<EntrySummary>, String>,
    },
    CaptureSaved(Result<(), ()>),
    UndoFinished {
        id: i64,
        generation: u64,
        result: Result<bool, ()>,
    },
    HistoryFinished {
        action: HistoryAction,
        result: Result<(), ()>,
    },
    SearchResults {
        token: u64,
        version: u64,
        query: String,
        rows: Result<Vec<clipmini::history::SearchResult>, ()>,
    },
    ComposeReady {
        token: u64,
        entries: Option<Vec<(i64, String)>>,
    },
    DetailsReady {
        token: u64,
        details: Option<String>,
    },
    SkippedCopy,
    TableChecked {
        token: u64,
        valid: bool,
    },
    PreviewReady {
        id: i64,
        request: u64,
        generation: u64,
        body: Option<PreviewBody>,
    },
    ThumbnailFailed {
        id: i64,
        generation: u64,
    },
    OcrFinished {
        id: i64,
        generation: u64,
        outcome: OcrOutcome,
    },
    UsageLoaded {
        token: u64,
        version: u64,
        usage: Option<clipmini::history::HistoryUsage>,
        database_bytes: Option<u64>,
    },
    PermissionChanged,
    AuthorizationFinished,
    LeftSystemSettings(i32),
    SystemSettingsTerminated,
    SystemChanged,
    SlowCaptureFinished,
    CaptureProblem(CaptureProblem),
    PasteOutcome(u64, PasteOutcome),
    HotkeyUnavailable(HotKey),
}

/// Localized-ish display data for a history row; the UI owns actual strings.
#[derive(Clone)]
pub struct RowModel {
    pub summary: EntrySummary,
    pub hit: Option<clipmini::history::SearchHit>,
    pub checked: Option<bool>,
    pub source_name: String,
    pub mode_label: String,
    pub time_label: String,
    pub digit: Option<u32>,
    pub thumbnail: Option<Thumbnail>,
}

impl RowModel {
    pub fn new(
        summary: EntrySummary,
        source_name: String,
        mode_label: String,
        time_label: String,
        digit: Option<u32>,
    ) -> Self {
        Self {
            summary,
            hit: None,
            checked: None,
            source_name,
            mode_label,
            time_label,
            digit,
            thumbnail: None,
        }
    }

    pub fn has_text(&self) -> bool {
        self.summary.has_text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_and_history_limits_allow_unlimited_and_custom_values() {
        assert_eq!(Settings::default().max_entry_bytes(), 64 * MIB);
        assert_eq!(
            Settings {
                max_entry_mib: 0,
                ..Settings::default()
            }
            .max_entry_bytes(),
            u64::MAX
        );
        assert_eq!(
            Settings {
                max_entry_mib: 1024,
                ..Settings::default()
            }
            .max_entry_bytes(),
            1024 * MIB
        );
        assert_eq!(parse_history_byte_limit("0"), Some(None));
        assert_eq!(parse_history_byte_limit("2048"), Some(Some(2048 * MIB)));
        assert_eq!(parse_history_byte_limit("-1"), None);
        assert_eq!(parse_history_byte_limit("99999999999999999999"), None);
        assert_eq!(history_byte_limit(0), None);
        assert_eq!(history_byte_limit(-5), None);
        assert_eq!(history_byte_limit(2048), Some(2048 * MIB));
    }

    #[test]
    fn file_type_list_round_trips_in_first_seen_order() {
        let types =
            parse_excluded_file_types(" .PNG, html，.pdf;..PNG； . \n RTF\r\nHtml, ,Public.JPEG ");
        assert_eq!(types, ["png", "html", "pdf", "rtf", "public.jpeg"]);
        let formatted = format_excluded_file_types(&types);
        assert_eq!(formatted, "png, html, pdf, rtf, public.jpeg");
        assert_eq!(parse_excluded_file_types(&formatted), types);
        assert!(parse_excluded_file_types("，.;；\n").is_empty());
    }

    #[test]
    fn exclusions_match_extensions_exact_utis_and_dot_delimited_suffixes() {
        let settings = Settings {
            excluded_file_types: parse_excluded_file_types(".Pdf, PUBLIC.PNG, custom"),
            ..Settings::default()
        };
        assert!(settings.excludes_file_extension("..pDF"));
        assert!(!settings.excludes_file_extension("png"));
        assert!(settings.excludes_uti("Public.PNG"));
        assert!(settings.excludes_uti("org.example.CUSTOM"));
        assert!(!settings.excludes_uti("org.example.mycustom"));
        assert!(!settings.excludes_uti("public.png.preview"));
    }

    #[test]
    fn extensions_cover_supported_aliases_and_plain_text_flavors() {
        for (extensions, uti) in [
            ("png", "public.png"),
            ("tif,tiff", "public.tiff"),
            ("jpg,jpeg", "public.jpeg"),
            ("gif", "com.compuserve.gif"),
            ("webp", "org.webmproject.webp"),
            ("heic", "public.heic"),
            ("heif", "public.heif"),
            ("bmp", "com.microsoft.bmp"),
            ("svg", "public.svg-image"),
            ("html,htm", "public.html"),
            ("rtf", "public.rtf"),
            ("pdf", "com.adobe.pdf"),
            ("txt,text", clipmini::UTI_UTF8_PLAIN_TEXT),
            ("txt,text", clipmini::UTI_UTF16_PLAIN_TEXT),
            ("txt,text", clipmini::UTI_UTF16_EXTERNAL_PLAIN_TEXT),
            ("txt,text", clipmini::UTI_PLAIN_TEXT),
            ("txt,text", clipmini::UTI_NS_STRING_PBOARD_TYPE),
        ] {
            for extension in extensions.split(',') {
                let settings = Settings {
                    excluded_file_types: parse_excluded_file_types(extension),
                    ..Settings::default()
                };
                assert!(
                    settings.excludes_uti(&uti.to_ascii_uppercase()),
                    "{extension} {uti}"
                );
                assert!(!settings.excludes_uti("public.url"));
            }
        }
    }
}
