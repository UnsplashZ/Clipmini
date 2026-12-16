use clipmini::history::SearchResult;

use crate::config::{CaptureProblem, OcrOutcome, PasteOutcome, Thumbnail};

#[derive(Clone, Debug)]
pub enum QuickLookPayload {
    Text(String),
    Image(Vec<u8>),
    Table(String),
}

#[derive(Clone, Copy, Debug)]
pub enum PanelKey {
    Digit(u8, bool),
    Filters,
    QuickLook,
    Settings,
    Actions,
}

#[derive(Clone, Debug)]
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
        image: Option<Thumbnail>,
    },
    DetailsReady {
        token: u64,
        text: Option<String>,
    },
    StorageError,
    Captured,
    CaptureProblem(CaptureProblem),
    CaptureSlow,
    CaptureFinished,
    SkippedCopy,
    SearchReady {
        token: u64,
        version: u64,
        query: String,
        rows: Vec<SearchResult>,
    },
    SearchFailed {
        token: u64,
        version: u64,
        query: String,
    },
    ThumbnailReady {
        token: u64,
        id: i64,
        image: Option<Thumbnail>,
    },
    NoPlainText(u64),
    PasteOutcome {
        task: u64,
        outcome: PasteOutcome,
        explicit_copy: bool,
    },
    SequenceOutcome {
        task: u64,
        item: usize,
        written_sequence: Option<u32>,
        outcome: PasteOutcome,
    },
    OcrReady {
        id: i64,
        generation: u64,
        outcome: OcrOutcome,
    },
    Hotkey(crate::platform::hotkey::HotkeyAction),
    UpdateStatus(String),
    UpdateFailed(String),
    UpdateAvailable(Option<crate::platform::update::ReleaseInfo>),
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
