use std::sync::Arc;

use clipmini::history::{HistorySnapshot, HistoryUsage, PruneEstimate, SearchResult};

use crate::config::{CaptureProblem, OcrOutcome, Thumbnail};
use crate::core::{
    compose::{ComposeEntry, ComposeError},
    filters::Filters,
};
use crate::platform::{
    panel_keys::FrozenPanelKey,
    paste::PasteOutcome,
    storage::HistoryOpenErrorKind,
    update::{InstallProbe, UpdateCheckOutcome},
};

#[derive(Clone, Debug)]
pub enum HoverPayload {
    Image(Option<Thumbnail>),
    Text(Option<String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SequenceStepIntent {
    ExplicitCopy,
    AutomaticPaste,
}

/// Identifies the input and history snapshot before starting a worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchRequestKey {
    pub panel_generation: u64,
    pub token: u64,
    pub version: u64,
    pub max_id: Option<i64>,
    pub query: String,
    pub literal_search: bool,
    pub filters: Filters,
}

#[derive(Clone, Debug)]
pub enum HistoryWrite {
    Delete,
    Undo { restored: bool },
    Cleanup,
    Prune,
    Retention,
    Reconcile,
}

pub struct HistoryCommit {
    pub deleted_ids: Vec<i64>,
    pub usage_snapshot: Option<HistoryUsage>,
    pub database_size: Option<u64>,
}

pub enum QuickLookPayload {
    Document {
        doc: Arc<crate::ui::quicklook_doc::TextDocument>,
        grid: Option<Arc<crate::ui::quicklook_doc::GridIndex>>,
        table: bool,
    },
    Image(windows_reactor::EncodedImage),
    Failed(String),
}

#[derive(Clone, Copy, Debug)]
pub enum PanelKey {
    Digit(u8, bool),
    Filters,
    QuickLook,
    Settings,
    Actions,
}

pub enum UiEvent {
    StorageReady,
    OpenRequested,
    PanelDeactivated {
        hwnd: isize,
        generation: u64,
        hid: bool,
    },
    PanelMoved {
        x: i32,
        y: i32,
    },
    PanelKey {
        generation: u64,
        key: PanelKey,
    },
    QuickLookReady {
        id: i64,
        token: u64,
        preview: QuickLookPayload,
    },
    HoverReady {
        id: i64,
        token: u64,
        payload: HoverPayload,
    },
    DetailsReady {
        id: i64,
        token: u64,
        text: Option<String>,
    },
    StorageError {
        kind: HistoryOpenErrorKind,
        message: String,
    },
    HistoryWriteFinished {
        version: u64,
        operation: HistoryWrite,
        result: Result<HistoryCommit, String>,
    },
    DraftEstimated {
        version: u64,
        estimate: Result<PruneEstimate, String>,
    },
    RetentionEstimated(Result<PruneEstimate, String>),
    SettingsSaved {
        version: u64,
        success: bool,
    },
    CleanupReady(Result<crate::CleanupPlan, String>),
    SequenceReady {
        target: crate::ui::panel::BatchTarget,
        valid: bool,
        request: u64,
    },
    CleanupQueueOverflow,
    FrozenPanelKey(FrozenPanelKey),
    ComposePreflight {
        request: u64,
        target: crate::ui::panel::BatchTarget,
        result: Result<Vec<ComposeEntry>, ComposeError>,
    },
    LiteralMigrationReady {
        key: Box<SearchRequestKey>,
        result: Result<HistorySnapshot<clipmini::EntrySummary>, String>,
    },
    SearchRefreshed {
        key: Box<SearchRequestKey>,
        result: Result<HistorySnapshot<SearchResult>, String>,
    },
    Captured {
        initial_sequence: u32,
        sequence: u32,
        id: i64,
    },
    CaptureProblem(CaptureProblem),
    CaptureSlow,
    SkippedCopy,
    ThumbnailReady {
        token: u64,
        id: i64,
        image: Option<Arc<crate::core::thumbnail::Thumbnail>>,
    },
    PasteOutcome {
        feedback_seq: u64,
        task: u64,
        outcome: PasteOutcome,
        explicit_copy: bool,
        written_sequence: Option<u32>,
    },
    SequenceOutcome {
        feedback_seq: u64,
        task: u64,
        item: usize,
        intent: SequenceStepIntent,
        written_sequence: Option<u32>,
        outcome: PasteOutcome,
    },
    OcrReady {
        id: i64,
        generation: u64,
        outcome: OcrOutcome,
    },
    Hotkey(crate::platform::hotkey::HotkeyAction),
    InstallProbeReady(InstallProbe),
    UpdateChecked(UpdateCheckOutcome),
    UpdateStatus(String),
    UpdateFailed(String),
    UpdateInstalled,
}

/// UI event sender that wakes the event pump immediately after queueing, so
/// hotkeys, tray clicks and background results do not wait for the 50 ms timer.
#[derive(Clone)]
pub struct UiSender(std::sync::mpsc::Sender<UiEvent>);

impl UiSender {
    pub fn new(sender: std::sync::mpsc::Sender<UiEvent>) -> Self {
        Self(sender)
    }

    pub fn send(&self, event: UiEvent) -> bool {
        let ok = self.0.send(event).is_ok();
        if ok {
            crate::platform::ticker::wake();
        }
        ok
    }
}
