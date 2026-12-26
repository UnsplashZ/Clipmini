//! Shared application runtime and clipboard capture workers.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::Duration;

use clipmini::now_millis;
use clipmini::{History, Retention};

use crate::config::{
    CaptureProblem, FrontmostApp, POLL_INTERVAL, PasteOutcome, SLOW_READ_THRESHOLD, Settings,
    TargetSnapshot,
};
use crate::events::{UiEvent, UiSender};
use crate::platform::{clipboard, process, session, storage};

const LISTENER_WATCHDOG: Duration = Duration::from_millis(250);
const CAPTURE_RETRY_MS: [u64; 4] = [40, 80, 160, 320];

#[derive(Default)]
pub struct Coord {
    pub last_seen: u32,
    pub baseline_ready: bool,
    pub self_write: Option<u32>,
    pub baseline_generation: u64,
    pub skip_once: bool,
    pub self_write_active: bool,
    disconnected: bool,
    suspended: bool,
    in_flight: Vec<u32>,
}

#[derive(Debug, PartialEq, Eq)]
enum Observation {
    Ignore,
    Skipped,
    Capture,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotificationClass {
    Own,
    External,
    Unknown,
}

impl Coord {
    fn baseline(&mut self, sequence: Option<u32>) {
        self.last_seen = sequence.unwrap_or_default();
        self.baseline_ready = sequence.is_some();
        self.self_write = None;
        self.in_flight.clear();
    }

    fn advance_seen(&mut self, sequence: u32) {
        if sequence.wrapping_sub(self.last_seen) < 0x8000_0000 {
            self.last_seen = sequence;
        }
    }

    fn complete_capture(&mut self, sequence: u32, generation: u64, terminal: bool) {
        if generation != self.baseline_generation {
            // A baseline reset already cancelled this generation's captures.
            return;
        }
        self.in_flight.retain(|pending| *pending != sequence);
        if terminal {
            self.advance_seen(sequence);
        }
    }

    fn adopt_sequence(&mut self, old: u32, new: u32, generation: u64) -> bool {
        if generation != self.baseline_generation || !self.in_flight.contains(&old) {
            return false;
        }
        self.forget_in_flight(old);
        // A delayed read must not requeue a sequence already skipped or ignored.
        if self.last_seen == new {
            return false;
        }
        if !self.in_flight.contains(&new) {
            self.in_flight.push(new);
        }
        true
    }

    fn forget_in_flight(&mut self, sequence: u32) {
        self.in_flight.retain(|pending| *pending != sequence);
    }

    fn observe(
        &mut self,
        sequence: u32,
        classify: impl FnOnce() -> NotificationClass,
    ) -> Observation {
        // A replay can publish several intermediate sequences. Its final sequence
        // is recorded by note_self_write while holding this same lock.
        if self.self_write_active || self.last_seen == sequence {
            return Observation::Ignore;
        }
        if !self.baseline_ready {
            self.baseline(Some(sequence));
            return Observation::Ignore;
        }
        // A capture is already queued or running for this sequence; leave
        // last_seen untouched until it reaches a terminal outcome.
        if self.in_flight.contains(&sequence) {
            return Observation::Ignore;
        }
        if self.self_write == Some(sequence) {
            self.self_write = None;
            self.advance_seen(sequence);
            return Observation::Ignore;
        }
        let classification = classify();
        if classification != NotificationClass::Unknown {
            self.self_write = None;
        }
        match classification {
            NotificationClass::Own => {
                self.advance_seen(sequence);
                return Observation::Ignore;
            }
            // The clipboard could not be classified yet; leave last_seen and
            // skip_once untouched so the monitor retries the same sequence.
            NotificationClass::Unknown => return Observation::Ignore,
            NotificationClass::External => {}
        }
        // Consume the first external change before filtering or coalescing jobs.
        if std::mem::take(&mut self.skip_once) {
            self.advance_seen(sequence);
            return Observation::Skipped;
        }
        self.in_flight.push(sequence);
        Observation::Capture
    }
}

struct CheckpointState {
    pending: Mutex<bool>,
    ready: Condvar,
    thread: Mutex<Option<thread::JoinHandle<()>>>,
}

impl CheckpointState {
    fn new() -> Self {
        Self {
            pending: Mutex::new(false),
            ready: Condvar::new(),
            thread: Mutex::new(None),
        }
    }
}

pub struct Runtime {
    pub settings: RwLock<Settings>,
    pub ui: UiSender,
    history: RwLock<Option<Arc<History>>>,
    pub coord: Mutex<Coord>,
    pub capture_epoch: AtomicU64,
    pub paste_epoch: AtomicU64,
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
    pub session_thread: Mutex<session::Listener>,
    monitor: OnceLock<thread::Thread>,
    checkpoint: CheckpointState,
}

#[derive(Clone)]
struct CaptureJob {
    sequence: u32,
    epoch: u64,
    source: Option<FrontmostApp>,
    generation: u64,
}

impl CaptureJob {
    fn new(sequence: u32, epoch: u64, target: Option<&TargetSnapshot>) -> Self {
        Self {
            sequence,
            epoch,
            source: target.map(FrontmostApp::from),
            generation: 0,
        }
    }

    fn still_valid(&self, runtime: &Runtime) -> bool {
        self.epoch == runtime.capture_epoch.load(Ordering::SeqCst)
            && !runtime.stopped.load(Ordering::SeqCst)
            && runtime.gate_open()
    }

    fn sequence_matches(&self, sequence: Option<u32>) -> bool {
        sequence == Some(self.sequence)
    }

    fn current(&self, runtime: &Runtime) -> bool {
        self.still_valid(runtime) && self.sequence_matches(clipboard::sequence())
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

    fn push(&self, job: CaptureJob) -> Option<CaptureJob> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let replaced = pending.replace(job);
        self.ready.notify_one();
        replaced
    }

    fn pop(&self, runtime: &Runtime) -> Option<CaptureJob> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if runtime.stopped.load(Ordering::SeqCst) {
                return None;
            }
            if let Some(job) = pending.take() {
                return Some(job);
            }
            if runtime.monitor.get().is_some() {
                pending = self.ready.wait(pending).unwrap_or_else(|e| e.into_inner());
            } else {
                // Poll on this worker if the separate monitor could not start.
                let (guard, timeout) = self
                    .ready
                    .wait_timeout(pending, POLL_INTERVAL)
                    .unwrap_or_else(|e| e.into_inner());
                drop(guard);
                if timeout.timed_out() && runtime.monitor.get().is_none() {
                    runtime.observe_foreground();
                }
                pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    fn wake(&self) {
        // Pair with pop's predicate check so shutdown cannot miss a waiter.
        let _pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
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
            history: RwLock::new(None),
            coord: Mutex::new(Coord {
                last_seen: initial.unwrap_or(0),
                baseline_ready,
                ..Coord::default()
            }),
            capture_epoch: AtomicU64::new(0),
            paste_epoch: AtomicU64::new(0),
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
            session_thread: Mutex::default(),
            monitor: OnceLock::new(),
            checkpoint: CheckpointState::new(),
        })
    }

    pub fn history(&self) -> Option<Arc<History>> {
        self.history
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn install_history(&self, history: History) {
        *self.history.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(history));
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
            && self.history().is_some()
    }

    pub fn reset_baseline(&self) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        self.reset_locked(&mut coord);
    }

    fn reset_locked(&self, coord: &mut Coord) {
        self.capture_epoch.fetch_add(1, Ordering::SeqCst);
        self.paste_epoch.fetch_add(1, Ordering::SeqCst);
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
        // History edits must not cancel an in-progress capture or paste.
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

    pub fn set_session_state(&self, locked: Option<bool>, connected: Option<bool>) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(connected) = connected {
            coord.disconnected = !connected;
        }
        let locked = locked.unwrap_or_else(|| self.locked.load(Ordering::SeqCst));
        self.update_session(&mut coord, locked);
    }

    pub fn set_power_active(&self, active: bool) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        coord.suspended = !active;
        self.update_session(&mut coord, self.locked.load(Ordering::SeqCst));
    }

    fn update_session(&self, coord: &mut Coord, locked: bool) {
        let active = !locked && !coord.disconnected && !coord.suspended;
        // Duplicate resume notifications must not swallow a copy made after wake.
        if active == self.session_active.load(Ordering::SeqCst) {
            self.locked.store(locked, Ordering::SeqCst);
            return;
        }
        // Close before invalidating work, and sample the new baseline before reopening.
        self.session_active.store(false, Ordering::SeqCst);
        self.reset_locked(coord);
        self.locked.store(locked, Ordering::SeqCst);
        self.session_active.store(active, Ordering::SeqCst);
        if !active && let Some(history) = self.history() {
            history.discard_undo();
        }
    }

    pub fn capture_before_panel(&self, target: Option<&TargetSnapshot>) {
        self.observe_clipboard(|sequence, epoch| CaptureJob::new(sequence, epoch, target));
    }

    fn observe_foreground(&self) {
        self.observe_clipboard(|sequence, epoch| {
            CaptureJob::new(sequence, epoch, process::foreground_target().as_ref())
        });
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
            let (owner, persistent) = clipboard::notification_owner();
            let last_write = clipboard::last_write_sequence();
            classify_notification(
                sequence,
                clipboard::sequence(),
                owner,
                self.own_pid,
                last_write,
                persistent,
            )
        }) {
            Observation::Ignore => return,
            Observation::Skipped => {
                self.ui.send(UiEvent::SkippedCopy);
                return;
            }
            Observation::Capture => {}
        }
        let mut capture_job = job(sequence, self.capture_epoch.load(Ordering::SeqCst));
        capture_job.generation = coord.baseline_generation;
        enqueue_capture(&mut coord, &self.capture_queue, capture_job);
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
        session::stop(self);
        self.capture_queue.wake();
        self.wake_monitor();
        {
            let _pending = self
                .checkpoint
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner());
        }
        self.checkpoint.ready.notify_all();
        let worker = self
            .checkpoint
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = worker {
            let _ = handle.join();
        }
    }

    pub fn wake_monitor(&self) {
        if let Some(thread) = self.monitor.get() {
            thread.unpark();
        }
    }

    pub fn start_capture(self: &Arc<Self>) {
        let runtime = Arc::clone(self);
        if let Err(error) = thread::Builder::new()
            .name("clipmini-capture".into())
            .spawn(move || worker(runtime))
        {
            eprintln!("Failed to start clipboard capture: {error}");
            self.ui
                .send(UiEvent::CaptureProblem(CaptureProblem::ReadFailed));
            return;
        }
        let runtime = Arc::clone(self);
        if let Err(error) = thread::Builder::new()
            .name("clipmini-clipboard-monitor".into())
            .spawn(move || monitor(runtime))
        {
            eprintln!("Failed to start clipboard monitor: {error}");
        }
        let runtime = Arc::clone(self);
        if let Ok(handle) = thread::Builder::new()
            .name("clipmini-checkpoint".into())
            .spawn(move || checkpoint_worker(runtime))
        {
            *self
                .checkpoint
                .thread
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(handle);
        }
    }

    fn complete_capture(&self, sequence: u32, generation: u64, terminal: bool) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        coord.complete_capture(sequence, generation, terminal);
    }

    fn job_tracked(&self, sequence: u32) -> bool {
        self.coord
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_flight
            .contains(&sequence)
    }

    fn adopt_sequence(&self, old: u32, new: u32, generation: u64) -> bool {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        coord.adopt_sequence(old, new, generation)
    }

    fn request_checkpoint(&self) {
        let mut pending = self
            .checkpoint
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.stopped.load(Ordering::SeqCst)
            || self
                .checkpoint
                .thread
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none()
        {
            drop(pending);
            if let Some(history) = self.history() {
                history.checkpoint_if_needed();
            }
            return;
        }
        *pending = true;
        self.checkpoint.ready.notify_one();
    }
}

fn classify_notification(
    sequence: u32,
    current: Option<u32>,
    owner_pid: Option<u32>,
    own_pid: u32,
    last_write: Option<u32>,
    persistent_owner: bool,
) -> NotificationClass {
    let Some(current) = current else {
        return NotificationClass::Unknown;
    };
    if current != sequence {
        // The clipboard already moved on while this notification was observed.
        return NotificationClass::Own;
    }
    if owner_pid.is_some_and(|pid| pid != own_pid) {
        return NotificationClass::External;
    }
    if owner_pid == Some(own_pid) {
        // In-app controls own separate windows. Only our persistent owner
        // can also represent an external add-only format update.
        return if persistent_owner && last_write != Some(sequence) {
            NotificationClass::External
        } else {
            NotificationClass::Own
        };
    }
    if last_write == Some(sequence) {
        // A recorded self write whose owner window was replaced is still ours.
        return NotificationClass::Own;
    }
    // A null owner is legal when the original owner has exited.
    NotificationClass::External
}

fn enqueue_capture(coord: &mut Coord, queue: &CaptureQueue, job: CaptureJob) {
    let sequence = job.sequence;
    if let Some(replaced) = queue.push(job)
        && replaced.sequence != sequence
    {
        coord.forget_in_flight(replaced.sequence);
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
        runtime.observe_foreground();
        // Keep a watchdog for missed notifications and delayed clipboard rendering.
        // unpark also retains a notification received during observe_clipboard.
        let timeout = if runtime.clipboard_listener.load(Ordering::Acquire)
            && !runtime.capture_busy.load(Ordering::SeqCst)
        {
            LISTENER_WATCHDOG
        } else {
            POLL_INTERVAL
        };
        thread::park_timeout(timeout);
    }
}

fn checkpoint_worker(runtime: Arc<Runtime>) {
    loop {
        let mut pending = runtime
            .checkpoint
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while !*pending && !runtime.stopped.load(Ordering::SeqCst) {
            pending = runtime
                .checkpoint
                .ready
                .wait(pending)
                .unwrap_or_else(|e| e.into_inner());
        }
        if !*pending {
            return;
        }
        *pending = false;
        drop(pending);
        if let Some(history) = runtime.history() {
            history.checkpoint_if_needed();
        }
    }
}

fn capture_with_retry(
    mut attempt: impl FnMut() -> clipboard::CaptureResult,
    mut current: impl FnMut() -> bool,
    mut wait: impl FnMut(u64) -> bool,
) -> Option<clipboard::CaptureResult> {
    let mut result = attempt();
    for delay in CAPTURE_RETRY_MS {
        if !matches!(
            result,
            clipboard::CaptureResult::Stale | clipboard::CaptureResult::ReadFailed { .. }
        ) {
            return Some(result);
        }
        if !current() || !wait(delay) || !current() {
            return None;
        }
        result = attempt();
    }
    Some(result)
}

fn wait_retry(runtime: &Runtime, job: &CaptureJob, delay_ms: u64) -> bool {
    let mut remaining = delay_ms;
    while remaining > 0 {
        let step = remaining.min(10);
        thread::sleep(Duration::from_millis(step));
        remaining -= step;
        if !job.current(runtime) {
            return false;
        }
    }
    job.current(runtime)
}

fn worker(runtime: Arc<Runtime>) {
    while let Some(job) = runtime.capture_queue.pop(&runtime) {
        if runtime.stopped.load(Ordering::SeqCst) {
            return;
        }
        if !runtime.job_tracked(job.sequence) {
            continue;
        }
        if !job.current(&runtime) {
            runtime.complete_capture(job.sequence, job.generation, !job.still_valid(&runtime));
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
            runtime.complete_capture(job.sequence, job.generation, true);
            continue;
        }
        let mut job = job;
        // Screenshot tools and delayed-rendering owners can leave the clipboard
        // settling for a moment after publishing a sequence change. Retry
        // transient outcomes with bounded backoff instead of marking the
        // sequence seen before a terminal result.
        let result = {
            let attempt = || clipboard::capture(&settings, job.source.clone(), job.sequence);
            let current = || job.current(&runtime);
            let wait = |delay_ms: u64| wait_retry(&runtime, &job, delay_ms);
            capture_with_retry(attempt, current, wait)
        };
        runtime.capture_busy.store(false, Ordering::SeqCst);
        let _ = runtime.ui.send(UiEvent::CaptureFinished);
        let Some(result) = result else {
            runtime.complete_capture(job.sequence, job.generation, !job.still_valid(&runtime));
            continue;
        };
        let result_sequence = match &result {
            clipboard::CaptureResult::Captured { sequence, .. }
            | clipboard::CaptureResult::Empty { sequence }
            | clipboard::CaptureResult::ReadFailed { sequence }
            | clipboard::CaptureResult::TooLarge { sequence } => Some(*sequence),
            clipboard::CaptureResult::Stale => None,
        };
        if let Some(sequence) = result_sequence
            && sequence != job.sequence
            && job.still_valid(&runtime)
        {
            if !runtime.adopt_sequence(job.sequence, sequence, job.generation) {
                continue;
            }
            job.sequence = sequence;
        }
        match result {
            clipboard::CaptureResult::Captured { capture, .. } => {
                if !job.still_valid(&runtime) {
                    runtime.complete_capture(job.sequence, job.generation, true);
                    continue;
                }
                if !job.current(&runtime) {
                    runtime.complete_capture(
                        job.sequence,
                        job.generation,
                        !job.still_valid(&runtime),
                    );
                    continue;
                }
                let Some(history) = runtime.history() else {
                    let _ = runtime
                        .ui
                        .send(UiEvent::CaptureProblem(CaptureProblem::StorageUnavailable));
                    runtime.complete_capture(job.sequence, job.generation, true);
                    continue;
                };
                match history.save(
                    capture,
                    &runtime.retention(),
                    job.epoch,
                    &runtime.capture_epoch,
                ) {
                    Ok(Some(_)) => {
                        runtime.history_version.fetch_add(1, Ordering::SeqCst);
                        let _ = runtime.ui.send(UiEvent::Captured);
                        runtime.request_checkpoint();
                        runtime.complete_capture(job.sequence, job.generation, true);
                    }
                    Ok(None) => {
                        runtime.request_checkpoint();
                        runtime.complete_capture(job.sequence, job.generation, true);
                    }
                    Err(_) => {
                        if job.still_valid(&runtime) {
                            let _ = runtime
                                .ui
                                .send(UiEvent::CaptureProblem(CaptureProblem::SaveFailed));
                        }
                        runtime.complete_capture(job.sequence, job.generation, true);
                    }
                }
            }
            clipboard::CaptureResult::Empty { .. } => {
                runtime.complete_capture(job.sequence, job.generation, true);
            }
            clipboard::CaptureResult::Stale | clipboard::CaptureResult::ReadFailed { .. } => {
                let current = job.current(&runtime);
                if current {
                    let _ = runtime
                        .ui
                        .send(UiEvent::CaptureProblem(CaptureProblem::ReadFailed));
                }
                runtime.complete_capture(
                    job.sequence,
                    job.generation,
                    current || !job.still_valid(&runtime),
                );
            }
            clipboard::CaptureResult::TooLarge { .. } => {
                let current = job.current(&runtime);
                if current {
                    let _ = runtime
                        .ui
                        .send(UiEvent::CaptureProblem(CaptureProblem::TooLarge));
                }
                runtime.complete_capture(
                    job.sequence,
                    job.generation,
                    current || !job.still_valid(&runtime),
                );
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
    fn shutdown_drains_a_pending_checkpoint_and_stops_idle_capture() {
        let runtime = test_runtime();
        *runtime.checkpoint.pending.lock().unwrap() = true;
        let capture = Arc::clone(&runtime);
        let worker = thread::spawn(move || capture.capture_queue.pop(&capture));
        runtime.shutdown();
        assert!(worker.join().unwrap().is_none());
        checkpoint_worker(Arc::clone(&runtime));
        assert!(!*runtime.checkpoint.pending.lock().unwrap());
    }

    #[test]
    fn internal_writes_and_control_copies_leave_skip_for_the_next_external_copy() {
        let mut coord = Coord {
            baseline_ready: true,
            last_seen: 10,
            skip_once: true,
            self_write_active: true,
            baseline_generation: 3,
            ..Coord::default()
        };
        assert_eq!(
            coord.observe(11, || NotificationClass::External),
            Observation::Ignore
        );
        coord.self_write_active = false;
        coord.self_write = Some(12);
        assert_eq!(
            coord.observe(12, || NotificationClass::External),
            Observation::Ignore
        );
        assert_eq!(
            coord.observe(13, || NotificationClass::Own),
            Observation::Ignore
        );
        assert!(coord.skip_once);
        assert_eq!(
            coord.observe(14, || NotificationClass::External),
            Observation::Skipped
        );
        assert!(!coord.skip_once);
        assert_eq!(coord.last_seen, 14);
        assert_eq!(
            coord.observe(14, || NotificationClass::External),
            Observation::Ignore
        );
        assert_eq!(
            coord.observe(15, || NotificationClass::External),
            Observation::Capture
        );
    }

    #[test]
    fn panel_observation_snapshots_the_source_once_before_focus_changes() {
        let mut coord = Coord::default();
        coord.baseline(Some(19));
        let target = TargetSnapshot {
            pid: 8,
            hwnd: 9,
            focus_hwnd: 0,
            exe: Some("editor.exe".into()),
            identity: Some("editor.exe".into()),
            name: Some("editor".into()),
            window_rect: None,
        };
        assert_eq!(
            coord.observe(20, || NotificationClass::External),
            Observation::Capture
        );
        let job = CaptureJob::new(20, 2, Some(&target));
        drop(target);
        assert_eq!(
            coord.observe(20, || NotificationClass::Own),
            Observation::Ignore
        );
        assert_eq!(job.source.unwrap().exe.as_deref(), Some("editor.exe"));
        assert_eq!(
            coord.observe(21, || NotificationClass::External),
            Observation::Capture
        );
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
        assert_eq!(
            coord.observe(71, || NotificationClass::External),
            Observation::Ignore
        );
        assert_eq!(
            coord.observe(72, || NotificationClass::External),
            Observation::Capture
        );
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
        assert_eq!(
            coord.observe(52, || NotificationClass::External),
            Observation::Ignore
        );
        assert_eq!(
            coord.observe(53, || NotificationClass::External),
            Observation::Capture
        );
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
            tx.send(coord.observe(42, || NotificationClass::External))
                .unwrap();
        });
        runtime.monitor.set(monitor.thread().clone()).unwrap();
        let result = runtime.self_write(|| {
            let mut coord = runtime.coord.lock().unwrap();
            assert_eq!(
                coord.observe(42, || NotificationClass::External),
                Observation::Ignore
            );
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
            assert_eq!(
                coord.observe(41, || NotificationClass::External),
                Observation::Ignore
            );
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

    #[test]
    fn terminal_capture_outcomes_advance_last_seen_only_after_completion() {
        let mut coord = Coord {
            baseline_ready: true,
            last_seen: 10,
            baseline_generation: 7,
            ..Coord::default()
        };
        assert_eq!(
            coord.observe(11, || NotificationClass::External),
            Observation::Capture
        );
        assert_eq!(coord.last_seen, 10);
        // Duplicate observation of the in-flight sequence does not queue again
        // and does not mark it seen.
        assert_eq!(
            coord.observe(11, || NotificationClass::External),
            Observation::Ignore
        );
        assert_eq!(coord.last_seen, 10);
        // Aborts are transient: the sequence can be observed again.
        coord.complete_capture(11, 7, false);
        assert_eq!(coord.last_seen, 10);
        assert_eq!(
            coord.observe(11, || NotificationClass::External),
            Observation::Capture
        );
        coord.complete_capture(11, 7, true);
        assert_eq!(coord.last_seen, 11);
        assert_eq!(
            coord.observe(11, || NotificationClass::External),
            Observation::Ignore
        );
        assert_eq!(
            coord.observe(12, || NotificationClass::External),
            Observation::Capture
        );
        // A reset invalidates a late terminal completion.
        coord.complete_capture(12, 7, true);
        assert_eq!(coord.last_seen, 12);
        assert_eq!(
            coord.observe(13, || NotificationClass::External),
            Observation::Capture
        );
        coord.complete_capture(13, 6, true);
        assert_eq!(coord.last_seen, 12);
    }

    #[test]
    fn delayed_rendering_adopts_the_advanced_sequence() {
        let mut coord = Coord {
            baseline_ready: true,
            last_seen: 99,
            baseline_generation: 3,
            ..Coord::default()
        };
        assert_eq!(
            coord.observe(100, || NotificationClass::External),
            Observation::Capture
        );
        // The monitor observes the owner's delayed render sequence mid-capture.
        assert_eq!(
            coord.observe(101, || NotificationClass::External),
            Observation::Capture
        );
        assert!(coord.adopt_sequence(100, 101, 3));
        assert_eq!(coord.in_flight, vec![101]);
        coord.complete_capture(101, 3, true);
        assert_eq!(coord.last_seen, 101);
        assert!(coord.in_flight.is_empty());
    }

    #[test]
    fn zero_sequence_is_a_valid_baseline() {
        let mut coord = Coord::default();
        coord.baseline(Some(0));
        assert!(coord.baseline_ready);
        assert_eq!(coord.last_seen, 0);
        assert_eq!(
            coord.observe(0, || NotificationClass::External),
            Observation::Ignore
        );
        assert_eq!(
            coord.observe(1, || NotificationClass::External),
            Observation::Capture
        );
        let job = CaptureJob {
            sequence: 0,
            epoch: 0,
            source: None,
            generation: 0,
        };
        assert!(job.sequence_matches(Some(0)));
        assert!(!job.sequence_matches(Some(1)));
        assert!(!job.sequence_matches(None));
    }

    #[test]
    fn paste_epoch_skips_history_edits_and_follows_capture_resets() {
        let runtime = test_runtime();
        let paste = runtime.paste_epoch.load(Ordering::SeqCst);
        let capture = runtime.capture_epoch.load(Ordering::SeqCst);
        let history = runtime.history_version.load(Ordering::SeqCst);
        runtime.invalidate();
        assert_eq!(runtime.paste_epoch.load(Ordering::SeqCst), paste);
        assert_eq!(runtime.capture_epoch.load(Ordering::SeqCst), capture);
        assert_eq!(runtime.history_version.load(Ordering::SeqCst), history + 1);
        runtime.set_paused(true);
        runtime.set_paused(false);
        runtime.set_capture_enabled(false);
        runtime.set_capture_enabled(true);
        runtime.reset_baseline();
        runtime.with_history_clear(|| ());
        assert_eq!(runtime.paste_epoch.load(Ordering::SeqCst), paste + 6);
        assert_eq!(runtime.capture_epoch.load(Ordering::SeqCst), capture + 6);
    }

    #[test]
    fn rapid_external_copy_after_replay_is_captured_once_and_not_marked_early() {
        let runtime = test_runtime();
        runtime.coord.lock().unwrap().baseline(Some(40));
        let result = runtime.self_write(|| {
            Ok(clipboard::WriteReceipt {
                sequence: 41,
                published: true,
            })
        });
        assert_eq!(result, Ok(41));
        let mut coord = runtime.coord.lock().unwrap();
        assert_eq!(
            coord.observe(42, || NotificationClass::External),
            Observation::Capture
        );
        assert_eq!(coord.last_seen, 41);
        assert_eq!(
            coord.observe(42, || NotificationClass::External),
            Observation::Ignore
        );
    }

    fn test_capture() -> Capture {
        Capture {
            created_at: 0,
            source_app: None,
            mode: SaveMode::Standard,
            representations: vec![Representation {
                uti: UTI_UTF8_PLAIN_TEXT.to_owned(),
                data: b"x".to_vec(),
            }],
        }
    }

    #[test]
    fn notification_classification_distinguishes_own_external_and_unknown() {
        let pid = 4242;
        // Our persistent owner window still holds the exact write we made.
        assert_eq!(
            classify_notification(10, Some(10), Some(pid), pid, Some(10), true),
            NotificationClass::Own
        );
        // A recorded self write whose owner window was replaced is still ours.
        assert_eq!(
            classify_notification(10, Some(10), Some(pid), pid, Some(10), false),
            NotificationClass::Own
        );
        // An external add-only update advances the sequence while our
        // persistent owner window remains the clipboard owner.
        assert_eq!(
            classify_notification(11, Some(11), Some(pid), pid, Some(10), true),
            NotificationClass::External
        );
        // Only a persistent owner can carry external add-only updates.
        assert_eq!(
            classify_notification(10, Some(10), Some(pid), pid, None, true),
            NotificationClass::External
        );
        assert_eq!(
            classify_notification(10, Some(10), Some(pid), pid, None, false),
            NotificationClass::Own
        );
        // Another process wrote the clipboard.
        assert_eq!(
            classify_notification(12, Some(12), Some(7), pid, Some(11), false),
            NotificationClass::External
        );
        // The sequence changed while the notification was being observed.
        assert_eq!(
            classify_notification(10, Some(11), Some(7), pid, None, false),
            NotificationClass::Own
        );
        // A missing sequence cannot be classified yet.
        assert_eq!(
            classify_notification(10, None, Some(pid), pid, Some(10), true),
            NotificationClass::Unknown
        );
        assert_eq!(
            classify_notification(10, None, None, pid, None, false),
            NotificationClass::Unknown
        );
        // Windows legally keeps clipboard content with a NULL owner (its owner
        // exited). It is external content and is captured.
        assert_eq!(
            classify_notification(12, Some(12), None, pid, None, false),
            NotificationClass::External
        );
        assert_eq!(
            classify_notification(12, Some(12), None, pid, Some(11), true),
            NotificationClass::External
        );
        // A recorded self write is still ours even if its owner vanished.
        assert_eq!(
            classify_notification(12, Some(12), None, pid, Some(12), false),
            NotificationClass::Own
        );
    }

    #[test]
    fn unknown_notifications_leave_state_for_the_monitor_to_retry() {
        let mut coord = Coord {
            baseline_ready: true,
            last_seen: 20,
            skip_once: true,
            baseline_generation: 4,
            ..Coord::default()
        };
        assert_eq!(
            coord.observe(21, || NotificationClass::Unknown),
            Observation::Ignore
        );
        assert_eq!(coord.last_seen, 20);
        assert!(coord.skip_once);
        assert!(coord.in_flight.is_empty());
        // Consume the skip only when the owner can be classified.
        assert_eq!(
            coord.observe(21, || NotificationClass::External),
            Observation::Skipped
        );
        assert!(coord.in_flight.is_empty());
        assert!(!coord.skip_once);
    }

    #[test]
    fn internal_copy_advances_last_seen_without_consuming_skip() {
        let mut coord = Coord {
            baseline_ready: true,
            last_seen: 30,
            skip_once: true,
            ..Coord::default()
        };
        assert_eq!(
            coord.observe(31, || classify_notification(
                31,
                Some(31),
                Some(9),
                9,
                Some(31),
                true
            )),
            Observation::Ignore
        );
        assert_eq!(coord.last_seen, 31);
        assert!(coord.skip_once);
        assert!(coord.in_flight.is_empty());
    }

    #[test]
    fn excluded_private_and_empty_external_copies_consume_skip_before_reading() {
        // Owner, format and privacy filters run in the worker. No job should
        // reach it for a skipped change, even when the clipboard has no owner.
        for owner in [Some(42), None] {
            let mut coord = Coord::default();
            coord.baseline(Some(10));
            coord.skip_once = true;
            assert_eq!(
                coord.observe(11, || classify_notification(
                    11,
                    Some(11),
                    owner,
                    9,
                    None,
                    false
                )),
                Observation::Skipped
            );
            assert!(coord.in_flight.is_empty());
            assert!(!coord.skip_once);
            assert_eq!(
                coord.observe(12, || NotificationClass::External),
                Observation::Capture
            );
        }
    }

    #[test]
    fn control_copy_and_stale_notification_preserve_skip_for_external_add_only_update() {
        let mut coord = Coord::default();
        coord.baseline(Some(10));
        coord.skip_once = true;
        assert_eq!(
            coord.observe(11, || classify_notification(
                11,
                Some(11),
                Some(9),
                9,
                None,
                false
            )),
            Observation::Ignore
        );
        assert_eq!(
            coord.observe(12, || classify_notification(
                12,
                Some(13),
                Some(42),
                9,
                None,
                false
            )),
            Observation::Ignore
        );
        assert!(coord.skip_once);
        assert_eq!(
            coord.observe(13, || classify_notification(
                13,
                Some(13),
                Some(9),
                9,
                Some(11),
                true
            )),
            Observation::Skipped
        );
        assert!(!coord.skip_once);
    }

    #[test]
    fn delayed_read_cannot_adopt_a_skipped_sequence() {
        let mut coord = Coord::default();
        coord.baseline(Some(10));
        assert_eq!(
            coord.observe(11, || NotificationClass::External),
            Observation::Capture
        );
        coord.skip_once = true;
        assert_eq!(
            coord.observe(12, || NotificationClass::External),
            Observation::Skipped
        );
        assert!(!coord.adopt_sequence(11, 12, 0));
        assert!(coord.in_flight.is_empty());
    }

    #[test]
    fn earlier_terminal_jobs_cannot_consume_a_later_skip() {
        let mut coord = Coord::default();
        coord.baseline(Some(10));
        assert_eq!(
            coord.observe(11, || NotificationClass::External),
            Observation::Capture
        );
        coord.skip_once = true;
        coord.complete_capture(11, 0, true);
        assert!(coord.skip_once);
        assert_eq!(
            coord.observe(12, || NotificationClass::External),
            Observation::Skipped
        );
        coord.skip_once = true;
        assert_eq!(
            coord.observe(12, || NotificationClass::External),
            Observation::Ignore
        );
        assert!(coord.skip_once);
    }

    #[test]
    fn stale_sequence_is_retried_until_capture_succeeds() {
        use clipboard::CaptureResult;
        // Stale because the sequence changed: abort without waiting.
        let mut attempts = 0;
        let sequence_changed = std::cell::Cell::new(false);
        let mut waited = false;
        let result = capture_with_retry(
            || {
                attempts += 1;
                sequence_changed.set(true);
                CaptureResult::Stale
            },
            || !sequence_changed.get(),
            |_| {
                waited = true;
                true
            },
        );
        assert!(result.is_none());
        assert_eq!(attempts, 1);
        assert!(!waited);

        // Stale while the sequence stays current (for example an owner change):
        // retry on the backoff schedule until capture succeeds.
        let mut stale_remaining = 2;
        let mut attempts = 0;
        let mut waits = Vec::new();
        let result = capture_with_retry(
            || {
                attempts += 1;
                if stale_remaining > 0 {
                    stale_remaining -= 1;
                    CaptureResult::Stale
                } else {
                    CaptureResult::Captured {
                        capture: test_capture(),
                        sequence: 0,
                    }
                }
            },
            || true,
            |delay| {
                waits.push(delay);
                true
            },
        );
        assert!(matches!(
            result,
            Some(CaptureResult::Captured { sequence: 0, .. })
        ));
        assert_eq!(attempts, 3);
        assert_eq!(waits, vec![40, 80]);
    }

    #[test]
    fn read_failed_is_retried_before_reporting_or_settling() {
        use clipboard::CaptureResult;
        let mut failures = 2;
        let mut attempts = 0;
        let mut waits = Vec::new();
        let result = capture_with_retry(
            || {
                attempts += 1;
                if failures > 0 {
                    failures -= 1;
                    CaptureResult::ReadFailed { sequence: 7 }
                } else {
                    CaptureResult::Captured {
                        capture: test_capture(),
                        sequence: 7,
                    }
                }
            },
            || true,
            |delay| {
                waits.push(delay);
                true
            },
        );
        assert!(matches!(
            result,
            Some(CaptureResult::Captured { sequence: 7, .. })
        ));
        assert_eq!(attempts, 3);
        assert_eq!(waits, vec![40, 80]);

        // A persistent transient failure stops after the bounded schedule.
        let mut attempts = 0;
        let result = capture_with_retry(
            || {
                attempts += 1;
                CaptureResult::ReadFailed { sequence: 9 }
            },
            || true,
            |_| true,
        );
        assert!(matches!(
            result,
            Some(CaptureResult::ReadFailed { sequence: 9 })
        ));
        assert_eq!(attempts, CAPTURE_RETRY_MS.len() + 1);

        // A newer sequence aborts retries without waiting.
        let mut waited = false;
        let result = capture_with_retry(
            || CaptureResult::Stale,
            || false,
            |_| {
                waited = true;
                true
            },
        );
        assert!(result.is_none());
        assert!(!waited);
    }
}
