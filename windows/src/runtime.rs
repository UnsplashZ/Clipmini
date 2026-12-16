//! Shared application runtime and clipboard capture workers.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread;

use clipmini::now_millis;
use clipmini::{History, Retention};

use crate::config::{
    CaptureProblem, FrontmostApp, POLL_INTERVAL, PasteOutcome, SLOW_READ_THRESHOLD, Settings,
    TargetSnapshot,
};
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

#[derive(Debug, PartialEq, Eq)]
enum Observation {
    Ignore,
    Skipped,
    Capture,
}

impl Coord {
    fn baseline(&mut self, sequence: Option<u32>) {
        self.last_seen = sequence.unwrap_or_default();
        self.baseline_ready = sequence.is_some();
        self.self_write = None;
    }

    fn observe(&mut self, sequence: u32, is_own: impl FnOnce() -> bool) -> Observation {
        // A replay can publish several intermediate sequences. Its final sequence
        // is recorded by note_self_write while holding this same lock.
        if self.self_write_active || self.last_seen == sequence {
            return Observation::Ignore;
        }
        if !self.baseline_ready {
            self.baseline(Some(sequence));
            return Observation::Ignore;
        }
        self.last_seen = sequence;
        if self.self_write.take() == Some(sequence) || is_own() {
            return Observation::Ignore;
        }
        if std::mem::take(&mut self.skip_once) {
            return Observation::Skipped;
        }
        Observation::Capture
    }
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
    pub clipboard_listener: AtomicBool,
    monitor: OnceLock<thread::Thread>,
}

#[derive(Clone)]
struct CaptureJob {
    sequence: u32,
    epoch: u64,
    source: Option<FrontmostApp>,
}

impl CaptureJob {
    fn new(sequence: u32, epoch: u64, target: Option<&TargetSnapshot>) -> Self {
        Self {
            sequence,
            epoch,
            source: target.map(FrontmostApp::from),
        }
    }

    fn current(&self, runtime: &Runtime) -> bool {
        self.epoch == runtime.capture_epoch.load(Ordering::SeqCst)
            && !runtime.stopped.load(Ordering::SeqCst)
            && runtime.gate_open()
            && clipboard::sequence() == Some(self.sequence)
    }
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
            clipboard_listener: AtomicBool::new(false),
            monitor: OnceLock::new(),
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
        self.reset_locked(&mut coord);
    }

    fn reset_locked(&self, coord: &mut Coord) {
        self.capture_epoch.fetch_add(1, Ordering::SeqCst);
        coord.baseline(clipboard::sequence());
        coord.baseline_generation = coord.baseline_generation.wrapping_add(1);
    }

    pub fn with_history_clear<T>(&self, clear: impl FnOnce() -> T) -> T {
        // Keep new observations out until the clear finishes. History::save and
        // clear/delete_ids share the database writer. Save checks this epoch
        // again under that writer and immediately before committing.
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        self.reset_locked(&mut coord);
        let result = clear();
        self.history_version.fetch_add(1, Ordering::SeqCst);
        result
    }

    pub fn invalidate(&self) {
        self.history_version.fetch_add(1, Ordering::SeqCst);
        self.capture_epoch.fetch_add(1, Ordering::SeqCst);
    }

    pub fn set_paused(&self, paused: bool) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        self.reset_locked(&mut coord);
        if !paused {
            coord.skip_once = false;
        }
        self.paused.store(paused, Ordering::SeqCst);
    }

    pub fn set_capture_enabled(&self, enabled: bool) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        self.reset_locked(&mut coord);
        self.capture_enabled.store(enabled, Ordering::SeqCst);
    }

    pub fn capture_before_panel(&self, target: Option<&TargetSnapshot>) {
        self.observe_clipboard(|sequence, epoch| CaptureJob::new(sequence, epoch, target));
    }

    fn observe_clipboard(&self, job: impl FnOnce(u32, u64) -> CaptureJob) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        if !self.gate_open() || self.stopped.load(Ordering::SeqCst) {
            return;
        }
        let Some(sequence) = clipboard::sequence() else {
            return;
        };
        match coord.observe(sequence, || {
            clipboard::owner_pid() == Some(self.own_pid)
                || process::foreground_is_own()
                || clipboard::sequence() != Some(sequence)
        }) {
            Observation::Ignore => return,
            Observation::Skipped => {
                let _ = self.ui.send(UiEvent::SkippedCopy);
                return;
            }
            Observation::Capture => {}
        }
        self.capture_queue
            .push(job(sequence, self.capture_epoch.load(Ordering::SeqCst)));
    }

    pub fn self_write(
        &self,
        write: impl FnOnce() -> Result<clipboard::WriteReceipt, PasteOutcome>,
    ) -> Result<u32, PasteOutcome> {
        let _guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let generation = self.begin_self_write();
        let result = match write() {
            Ok(receipt) => {
                self.note_self_write(receipt.sequence, generation);
                if receipt.published {
                    Ok(receipt.sequence)
                } else {
                    Err(PasteOutcome::Failed)
                }
            }
            Err(error) => {
                self.cancel_self_write();
                Err(error)
            }
        };
        // An external copy can arrive between CloseClipboard and the receipt.
        // The monitor ignores notifications while self_write_active is set.
        self.wake_monitor();
        result
    }

    fn begin_self_write(&self) -> u64 {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        coord.self_write_active = true;
        coord.self_write = None;
        coord.baseline_generation
    }

    fn note_self_write(&self, sequence: u32, generation: u64) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        coord.self_write = Some(sequence);
        coord.self_write_active = false;
        // A clear or resume during replay may already have sampled a newer copy.
        if generation == coord.baseline_generation {
            coord.last_seen = sequence;
            coord.baseline_ready = true;
        }
    }

    fn cancel_self_write(&self) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        coord.self_write_active = false;
    }

    pub fn shutdown(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.capture_queue.wake();
        self.wake_monitor();
    }

    pub fn wake_monitor(&self) {
        if let Some(thread) = self.monitor.get() {
            thread.unpark();
        }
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
    let _ = runtime.monitor.set(thread::current());
    while !runtime.stopped.load(Ordering::SeqCst) {
        if runtime.capture_busy.load(Ordering::SeqCst) {
            let started = runtime.capture_started_ms.load(Ordering::SeqCst);
            let elapsed = (now_millis().max(0) as u64).saturating_sub(started);
            if elapsed > SLOW_READ_THRESHOLD.as_millis() as u64
                && !runtime.slow_reported.swap(true, Ordering::SeqCst)
            {
                let _ = runtime.ui.send(UiEvent::CaptureSlow);
            }
        }
        runtime.observe_clipboard(|sequence, epoch| {
            CaptureJob::new(sequence, epoch, process::foreground_target().as_ref())
        });
        // Keep a watchdog for missed notifications and delayed clipboard rendering.
        // unpark also retains a notification received during observe_clipboard.
        let timeout = if runtime.clipboard_listener.load(Ordering::Acquire)
            && !runtime.capture_busy.load(Ordering::SeqCst)
        {
            SLOW_READ_THRESHOLD
        } else {
            POLL_INTERVAL
        };
        thread::park_timeout(timeout);
    }
}

fn worker(runtime: Arc<Runtime>) {
    while let Some(job) = runtime.capture_queue.pop(&runtime.stopped) {
        if runtime.stopped.load(Ordering::SeqCst) {
            return;
        }
        if !job.current(&runtime) {
            continue;
        }
        runtime
            .capture_started_ms
            .store(now_millis().max(0) as u64, Ordering::SeqCst);
        runtime.slow_reported.store(false, Ordering::SeqCst);
        runtime.capture_busy.store(true, Ordering::SeqCst);
        runtime.wake_monitor();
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
                thread::sleep(std::time::Duration::from_millis(40));
                if !job.current(&runtime) {
                    break;
                }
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
                if !job.current(&runtime) {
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
                        history.checkpoint_if_needed();
                    }
                    Ok(None) => history.checkpoint_if_needed(),
                    Err(_) => {
                        let _ = runtime
                            .ui
                            .send(UiEvent::CaptureProblem(CaptureProblem::ReadFailed));
                    }
                }
            }
            Ok(None) => {}
            Err(problem) => {
                if job.current(&runtime) {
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
    use clipmini::{Capture, Representation, SaveMode, UTI_UTF8_PLAIN_TEXT};

    fn test_runtime() -> Arc<Runtime> {
        let (tx, _rx) = std::sync::mpsc::channel();
        Runtime::new(Settings::default(), UiSender::new(tx))
    }

    #[test]
    fn internal_writes_and_control_copies_leave_skip_for_the_next_external_copy() {
        let mut coord = Coord {
            baseline_ready: true,
            last_seen: 10,
            skip_once: true,
            self_write_active: true,
            ..Coord::default()
        };
        assert_eq!(coord.observe(11, || false), Observation::Ignore);
        coord.self_write_active = false;
        coord.self_write = Some(12);
        assert_eq!(coord.observe(12, || false), Observation::Ignore);
        assert_eq!(coord.observe(13, || true), Observation::Ignore);
        assert!(coord.skip_once);
        assert_eq!(coord.observe(14, || false), Observation::Skipped);
        assert_eq!(coord.observe(14, || false), Observation::Ignore);
        assert_eq!(coord.observe(15, || false), Observation::Capture);
    }

    #[test]
    fn panel_observation_snapshots_the_source_once_before_focus_changes() {
        let mut coord = Coord::default();
        coord.baseline(Some(19));
        let target = TargetSnapshot {
            pid: 8,
            hwnd: 9,
            exe: Some("editor.exe".into()),
            identity: Some("editor.exe".into()),
            name: Some("editor".into()),
            window_rect: None,
        };
        assert_eq!(coord.observe(20, || false), Observation::Capture);
        let job = CaptureJob::new(20, 2, Some(&target));
        drop(target);
        assert_eq!(coord.observe(20, || true), Observation::Ignore);
        assert_eq!(job.source.unwrap().exe.as_deref(), Some("editor.exe"));
        assert_eq!(coord.observe(21, || false), Observation::Capture);
    }

    #[test]
    fn resuming_clears_skip_and_reopening_capture_invalidates_previous_jobs() {
        let runtime = test_runtime();
        runtime.set_paused(true);
        runtime.coord.lock().unwrap().skip_once = true;
        runtime.set_paused(false);
        assert!(!runtime.coord.lock().unwrap().skip_once);
        assert!(!runtime.paused.load(Ordering::SeqCst));
        runtime.set_capture_enabled(false);
        runtime.set_capture_enabled(true);
        assert!(runtime.capture_enabled.load(Ordering::SeqCst));
        assert_eq!(runtime.capture_epoch.load(Ordering::SeqCst), 4);
        let mut coord = runtime.coord.lock().unwrap();
        assert_eq!(coord.baseline_generation, 4);
        coord.baseline(None);
        assert_eq!(coord.observe(71, || false), Observation::Ignore);
        assert_eq!(coord.observe(72, || false), Observation::Capture);
    }

    #[test]
    fn clear_rejects_delayed_saves_and_keeps_new_copies_after_reopen() {
        let runtime = test_runtime();
        let dir = std::env::temp_dir().join(format!(
            "clipmini-runtime-clear-{}-{}",
            std::process::id(),
            now_millis()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("history.db");
        let key = [0x5a; 32];
        let history = History::open(&path, key).unwrap();
        let save = |epoch, text: &str| {
            history
                .save(
                    Capture {
                        created_at: now_millis(),
                        source_app: None,
                        mode: SaveMode::Standard,
                        representations: vec![Representation {
                            uti: UTI_UTF8_PLAIN_TEXT.to_owned(),
                            data: text.as_bytes().to_vec(),
                        }],
                    },
                    &runtime.retention(),
                    epoch,
                    &runtime.capture_epoch,
                )
                .unwrap()
        };
        let prior = runtime.capture_epoch.load(Ordering::SeqCst);
        assert!(save(prior, "before").is_some());
        runtime
            .with_history_clear(|| {
                assert!(runtime.coord.try_lock().is_err());
                assert_eq!(save(prior, "pending commit"), None);
                history.clear()
            })
            .unwrap();
        assert_eq!(save(prior, "delayed read"), None);
        let current = runtime.capture_epoch.load(Ordering::SeqCst);
        let retained = save(current, "after").unwrap();
        drop(history);
        let reopened = History::open(&path, key).unwrap();
        let rows = reopened.summaries(10, 0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, retained);
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_clear_invalidates_search_results_and_propagates_the_error() {
        let runtime = test_runtime();
        let result: Result<(), &str> = runtime.with_history_clear(|| Err("clear failed"));
        assert_eq!(result, Err("clear failed"));
        assert_eq!(runtime.capture_epoch.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.history_version.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn late_write_receipt_cannot_rewind_the_resume_baseline() {
        let runtime = test_runtime();
        let result = runtime.self_write(|| {
            runtime.set_paused(true);
            runtime.set_paused(false);
            runtime.coord.lock().unwrap().baseline(Some(52));
            Ok(clipboard::WriteReceipt {
                sequence: 51,
                published: true,
            })
        });
        assert_eq!(result, Ok(51));
        let mut coord = runtime.coord.lock().unwrap();
        assert_eq!(coord.observe(52, || false), Observation::Ignore);
        assert_eq!(coord.observe(53, || false), Observation::Capture);
    }

    #[test]
    fn copy_during_write_receipt_is_observed_after_replay() {
        let runtime = test_runtime();
        runtime.coord.lock().unwrap().baseline(Some(40));
        let observer = Arc::clone(&runtime);
        let (tx, rx) = std::sync::mpsc::channel();
        let monitor = thread::spawn(move || {
            thread::park();
            let mut coord = observer.coord.lock().unwrap();
            tx.send(coord.observe(42, || false)).unwrap();
        });
        runtime.monitor.set(monitor.thread().clone()).unwrap();
        let result = runtime.self_write(|| {
            let mut coord = runtime.coord.lock().unwrap();
            assert_eq!(coord.observe(42, || false), Observation::Ignore);
            Ok(clipboard::WriteReceipt {
                sequence: 41,
                published: true,
            })
        });
        assert_eq!(result, Ok(41));
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(2)),
            Ok(Observation::Capture)
        );
        monitor.join().unwrap();
    }

    #[test]
    fn writer_holds_lock_through_failure_and_records_next_sequence() {
        let runtime = test_runtime();
        let failed = runtime.self_write(|| {
            assert!(runtime.writer.try_lock().is_err());
            assert!(runtime.coord.lock().unwrap().self_write_active);
            Err(PasteOutcome::Failed)
        });
        assert_eq!(failed, Err(PasteOutcome::Failed));
        assert!(!runtime.coord.lock().unwrap().self_write_active);
        runtime.coord.lock().unwrap().skip_once = true;
        let partial = runtime.self_write(|| {
            Ok(clipboard::WriteReceipt {
                sequence: 41,
                published: false,
            })
        });
        assert_eq!(partial, Err(PasteOutcome::Failed));
        {
            let mut coord = runtime.coord.lock().unwrap();
            assert_eq!(coord.observe(41, || false), Observation::Ignore);
            assert!(coord.skip_once);
        }
        let complete = runtime.self_write(|| {
            Ok(clipboard::WriteReceipt {
                sequence: 42,
                published: true,
            })
        });
        assert_eq!(complete, Ok(42));
        let coord = runtime.coord.lock().unwrap();
        assert!(!coord.self_write_active);
        assert_eq!(coord.self_write, Some(42));
        assert_eq!(coord.last_seen, 42);
    }
}
