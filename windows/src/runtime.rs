//! Shared application runtime and clipboard capture workers.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread;

use clipmini::now_millis;
use clipmini::{History, Retention};

use crate::config::{CaptureProblem, FrontmostApp, POLL_INTERVAL, SLOW_READ_THRESHOLD, Settings};
use crate::events::{UiEvent, UiSender};
use crate::platform::{clipboard, process, storage};

#[derive(Default)]
pub struct Coord {
    pub last_seen: u32,
    pub baseline_ready: bool,
    pub self_write: Option<u32>,
    pub baseline_generation: u64,
    pub skip_once: bool,
    pub self_write_active: bool,
}

pub struct Runtime {
    pub settings: RwLock<Settings>,
    pub ui: UiSender,
    pub history: OnceLock<Arc<History>>,
    pub coord: Mutex<Coord>,
    pub capture_epoch: AtomicU64,
    pub history_version: AtomicU64,
    pub paste_serial: AtomicU64,
    writer: Mutex<()>,
    pub paused: AtomicBool,
    pub locked: AtomicBool,
    pub session_active: AtomicBool,
    pub capture_enabled: AtomicBool,
    pub stopped: AtomicBool,
    pub capture_busy: AtomicBool,
    pub capture_started_ms: AtomicU64,
    pub slow_reported: AtomicBool,
    pub own_pid: u32,
    pub capture_queue: Arc<CaptureQueue>,
}

#[derive(Clone)]
struct CaptureJob {
    sequence: u32,
    epoch: u64,
    source: Option<FrontmostApp>,
}

pub struct CaptureQueue {
    pending: Mutex<Option<CaptureJob>>,
    ready: Condvar,
}

impl CaptureQueue {
    fn new() -> Self {
        Self {
            pending: Mutex::new(None),
            ready: Condvar::new(),
        }
    }

    fn push(&self, job: CaptureJob) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        *pending = Some(job);
        self.ready.notify_one();
    }

    fn pop(&self, stopped: &AtomicBool) -> Option<CaptureJob> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if stopped.load(Ordering::SeqCst) {
                return None;
            }
            if let Some(job) = pending.take() {
                return Some(job);
            }
            pending = self.ready.wait(pending).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn wake(&self) {
        self.ready.notify_all();
    }
}

impl Runtime {
    pub fn new(settings: Settings, ui: UiSender) -> Arc<Self> {
        let paused = settings.paused;
        let capture_enabled = settings.capture_enabled;
        let initial = clipboard::sequence();
        let baseline_ready = initial.is_some();
        Arc::new(Self {
            settings: RwLock::new(settings),
            ui,
            history: OnceLock::new(),
            coord: Mutex::new(Coord {
                last_seen: initial.unwrap_or(0),
                baseline_ready,
                ..Coord::default()
            }),
            capture_epoch: AtomicU64::new(0),
            history_version: AtomicU64::new(0),
            paste_serial: AtomicU64::new(0),
            writer: Mutex::new(()),
            paused: AtomicBool::new(paused),
            locked: AtomicBool::new(false),
            session_active: AtomicBool::new(true),
            capture_enabled: AtomicBool::new(capture_enabled),
            stopped: AtomicBool::new(false),
            capture_busy: AtomicBool::new(false),
            capture_started_ms: AtomicU64::new(0),
            slow_reported: AtomicBool::new(false),
            own_pid: process::own_pid(),
            capture_queue: Arc::new(CaptureQueue::new()),
        })
    }

    pub fn history(&self) -> Option<Arc<History>> {
        self.history.get().cloned()
    }

    pub fn install_history(&self, history: Arc<History>) -> bool {
        self.history.set(history).is_ok()
    }

    pub fn settings(&self) -> Settings {
        self.settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn update_settings(&self, settings: Settings) {
        *self.settings.write().unwrap_or_else(|e| e.into_inner()) = settings;
    }

    pub fn retention(&self) -> Retention {
        self.settings().retention.retention()
    }

    pub fn gate_open(&self) -> bool {
        self.capture_enabled.load(Ordering::SeqCst)
            && !self.paused.load(Ordering::SeqCst)
            && !self.locked.load(Ordering::SeqCst)
            && self.session_active.load(Ordering::SeqCst)
            && self.history.get().is_some()
    }

    pub fn reset_baseline(&self) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sequence) = clipboard::sequence() {
            coord.last_seen = sequence;
            coord.baseline_ready = true;
        }
        coord.self_write = None;
        coord.baseline_generation = coord.baseline_generation.wrapping_add(1);
        self.capture_epoch.fetch_add(1, Ordering::SeqCst);
    }

    pub fn invalidate(&self) {
        self.history_version.fetch_add(1, Ordering::SeqCst);
        self.capture_epoch.fetch_add(1, Ordering::SeqCst);
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        self.reset_baseline();
    }

    pub fn set_capture_enabled(&self, enabled: bool) {
        self.capture_enabled.store(enabled, Ordering::SeqCst);
        self.reset_baseline();
    }

    pub fn self_write(
        &self,
        write: impl FnOnce() -> Result<u32, crate::config::PasteOutcome>,
    ) -> Result<u32, crate::config::PasteOutcome> {
        let _guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        self.begin_self_write();
        let result = write();
        match result {
            Ok(sequence) => self.note_self_write(sequence),
            Err(_) => self.cancel_self_write(),
        }
        result
    }

    fn begin_self_write(&self) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        coord.self_write_active = true;
        coord.self_write = None;
    }

    fn note_self_write(&self, sequence: u32) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        coord.self_write = Some(sequence);
        coord.self_write_active = false;
        coord.last_seen = sequence;
        coord.baseline_ready = true;
    }

    fn cancel_self_write(&self) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        coord.self_write_active = false;
    }

    pub fn shutdown(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.capture_queue.wake();
    }

    pub fn start_capture(self: &Arc<Self>) {
        let runtime = Arc::clone(self);
        thread::Builder::new()
            .name("clipmini-clipboard-monitor".into())
            .spawn(move || monitor(runtime))
            .ok();
        let runtime = Arc::clone(self);
        thread::Builder::new()
            .name("clipmini-capture".into())
            .spawn(move || worker(runtime))
            .ok();
    }
}

fn monitor(runtime: Arc<Runtime>) {
    let mut last_gate = runtime.gate_open();
    loop {
        if runtime.stopped.load(Ordering::SeqCst) {
            return;
        }
        thread::sleep(POLL_INTERVAL);
        let gate = runtime.gate_open();
        if gate != last_gate {
            runtime.reset_baseline();
            last_gate = gate;
        }
        if !gate {
            if let Some(sequence) = clipboard::sequence()
                && let Ok(mut coord) = runtime.coord.lock()
            {
                coord.last_seen = sequence;
                coord.baseline_ready = true;
                coord.self_write = None;
            }
            continue;
        }
        let Some(sequence) = clipboard::sequence() else {
            continue;
        };
        if runtime.capture_busy.load(Ordering::SeqCst) {
            let started = runtime.capture_started_ms.load(Ordering::SeqCst);
            let elapsed = (now_millis().max(0) as u64).saturating_sub(started);
            if elapsed > SLOW_READ_THRESHOLD.as_millis() as u64
                && !runtime.slow_reported.swap(true, Ordering::SeqCst)
            {
                let _ = runtime.ui.send(UiEvent::CaptureSlow);
            }
        }
        let mut coord = runtime.coord.lock().unwrap_or_else(|e| e.into_inner());
        if clipboard::sequence() != Some(sequence) {
            continue;
        }
        if !coord.baseline_ready {
            coord.last_seen = sequence;
            coord.baseline_ready = true;
            continue;
        }
        if sequence == coord.last_seen {
            continue;
        }
        coord.last_seen = sequence;
        // A write spans EmptyClipboard and multiple SetClipboardData calls,
        // each of which can advance the sequence before the final number is
        // recorded. Skip every sequence observed during that window.
        if coord.self_write_active {
            continue;
        }
        if coord.self_write.take() == Some(sequence) {
            continue;
        }
        if coord.skip_once {
            coord.skip_once = false;
            let _ = runtime.ui.send(UiEvent::SkippedCopy);
            continue;
        }
        drop(coord);
        if process::foreground_is_own() {
            continue;
        }
        let epoch = runtime.capture_epoch.load(Ordering::SeqCst);
        let source = process::foreground_target().map(|target| FrontmostApp {
            pid: target.pid,
            identity: target.identity.clone(),
            exe: target.exe.clone(),
            name: target.name.clone(),
        });
        if source
            .as_ref()
            .is_some_and(|app| app.pid == runtime.own_pid)
        {
            continue;
        }
        runtime.capture_queue.push(CaptureJob {
            sequence,
            epoch,
            source,
        });
    }
}

fn worker(runtime: Arc<Runtime>) {
    while let Some(job) = runtime.capture_queue.pop(&runtime.stopped) {
        if runtime.stopped.load(Ordering::SeqCst) {
            return;
        }
        if job.epoch != runtime.capture_epoch.load(Ordering::SeqCst)
            || !runtime.gate_open()
            || clipboard::sequence() != Some(job.sequence)
        {
            continue;
        }
        runtime.capture_busy.store(true, Ordering::SeqCst);
        runtime
            .capture_started_ms
            .store(now_millis().max(0) as u64, Ordering::SeqCst);
        runtime.slow_reported.store(false, Ordering::SeqCst);
        let settings = runtime.settings();
        if job
            .source
            .as_ref()
            .is_some_and(|app| clipboard::excluded_source(&settings, app))
        {
            runtime.capture_busy.store(false, Ordering::SeqCst);
            let _ = runtime.ui.send(UiEvent::CaptureFinished);
            continue;
        }
        let mut capture = clipboard::capture(&settings, job.source.clone(), job.sequence);
        // Screenshot tools can hold or finish populating the clipboard a few
        // milliseconds after publishing the first sequence change. Retry a
        // transient read failure instead of reporting it while the image is
        // still arriving.
        if matches!(capture, Err(CaptureProblem::ReadFailed)) {
            for _ in 0..3 {
                if job.epoch != runtime.capture_epoch.load(Ordering::SeqCst)
                    || !runtime.gate_open()
                    || clipboard::sequence() != Some(job.sequence)
                {
                    break;
                }
                thread::sleep(std::time::Duration::from_millis(40));
                capture = clipboard::capture(&settings, job.source.clone(), job.sequence);
                if !matches!(capture, Err(CaptureProblem::ReadFailed)) {
                    break;
                }
            }
        }
        runtime.capture_busy.store(false, Ordering::SeqCst);
        let _ = runtime.ui.send(UiEvent::CaptureFinished);
        match capture {
            Ok(Some(capture)) => {
                let Some(history) = runtime.history() else {
                    let _ = runtime
                        .ui
                        .send(UiEvent::CaptureProblem(CaptureProblem::StorageUnavailable));
                    continue;
                };
                if job.epoch != runtime.capture_epoch.load(Ordering::SeqCst)
                    || !runtime.gate_open()
                    || clipboard::sequence() != Some(job.sequence)
                {
                    continue;
                }
                match history.save(
                    capture,
                    &runtime.retention(),
                    job.epoch,
                    &runtime.capture_epoch,
                ) {
                    Ok(Some(_)) => {
                        runtime.history_version.fetch_add(1, Ordering::SeqCst);
                        let _ = runtime.ui.send(UiEvent::Captured);
                    }
                    Ok(None) => {}
                    Err(_) => {
                        let _ = runtime
                            .ui
                            .send(UiEvent::CaptureProblem(CaptureProblem::ReadFailed));
                    }
                }
            }
            Ok(None) => {}
            Err(problem) => {
                if clipboard::sequence() == Some(job.sequence) {
                    let _ = runtime.ui.send(UiEvent::CaptureProblem(problem));
                }
            }
        }
    }
}

pub fn save_settings_file(settings: &Settings) -> Result<(), String> {
    storage::save_settings(settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PasteOutcome;

    #[test]
    fn writer_holds_lock_through_failure_and_records_next_sequence() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let runtime = Runtime::new(Settings::default(), UiSender::new(tx));
        let failed = runtime.self_write(|| {
            assert!(runtime.writer.try_lock().is_err());
            assert!(runtime.coord.lock().unwrap().self_write_active);
            Err(PasteOutcome::Failed)
        });
        assert_eq!(failed, Err(PasteOutcome::Failed));
        assert!(!runtime.coord.lock().unwrap().self_write_active);
        assert_eq!(runtime.self_write(|| Ok(42)), Ok(42));
        let coord = runtime.coord.lock().unwrap();
        assert!(!coord.self_write_active);
        assert_eq!(coord.self_write, Some(42));
        assert_eq!(coord.last_seen, 42);
    }
}
