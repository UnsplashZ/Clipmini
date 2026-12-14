//! Native application constants and small shared state types.
//!
//! Byte budgets and polling intervals are re-exported from the core library so
//! there is exactly one source of truth for them.

use std::time::Duration;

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

pub const RETENTION_MIN_ENTRIES: usize = 10;
pub const RETENTION_MAX_ENTRIES: usize = 2_000;
pub const RETENTION_MIN_DAYS: u32 = 1;
pub const RETENTION_MAX_DAYS: u32 = 365;
pub const SNAPSHOT_LIMIT: usize = RETENTION_MAX_ENTRIES;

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
pub const TOAST_DURATION: Duration = Duration::from_secs(3);
pub const ONBOARDING_WIDTH: f64 = 520.0;
pub const SETTINGS_WIDTH: f64 = 560.0;
pub const SETTINGS_HEIGHT: f64 = 472.0;
pub const SCALE_MIN: isize = 85;
pub const SCALE_MAX: isize = 135;
pub const SCALE_STEP: isize = 5;
pub const STATUS_TRANSIENT_DURATION: Duration = Duration::from_secs(6);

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
}

impl Shortcut {
    pub const ALL: [Self; 2] = [Self::Panel, Self::Pause];
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub excluded_apps: Vec<String>,
    pub retention: Retention,
    pub table_mode: TableMode,
    pub has_seen_onboarding: bool,
    pub shortcuts: [HotKey; 2],
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            excluded_apps: Vec::new(),
            retention: Retention::default(),
            table_mode: TableMode::TextFirst,
            has_seen_onboarding: false,
            shortcuts: Shortcut::ALL.map(crate::macos::hotkey::default_hotkey),
        }
    }
}

impl Settings {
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
    Delete(i64),
    DeleteRange { ids: Vec<i64>, start: i64, end: i64 },
    Prune,
    DeleteSource(String),
}

#[derive(Clone, Debug)]
pub enum UiEvent {
    StorageReady,
    StorageFailed,
    SummariesLoaded {
        token: u64,
        rows: Result<Vec<EntrySummary>, String>,
    },
    CaptureSaved(Result<(), ()>),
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
    ThumbnailReady {
        id: i64,
        generation: u64,
        png: Option<SizedImage<Vec<u8>>>,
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
    },
    PermissionChanged,
    AuthorizationFinished(ClipboardAccess),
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
