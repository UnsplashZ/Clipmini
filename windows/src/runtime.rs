//! Shared application runtime and clipboard capture workers.

use clipmini::history::{CleanupCandidate, DeleteOutcome, SaveOutcome};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, mpsc};
use std::thread;
use std::time::Duration;

use clipmini::{History, Retention};
#[cfg(test)]
use clipmini::now_millis;

use crate::config::{
    CaptureProblem, FrontmostApp, POLL_INTERVAL, PasteOutcome, SLOW_READ_THRESHOLD, Settings,
    TargetSnapshot,
};
use crate::events::{UiEvent, UiSender};
use crate::platform::{clipboard, process, session, storage};

#[cfg(not(test))]
use crate::platform::clipboard::sequence as clipboard_sequence;
#[cfg(test)]
fn clipboard_sequence() -> Option<u32> {
    Some(0)
}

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
    capture_batch: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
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
    fn capture_ticket(&mut self) -> mpsc::Sender<()> {
        self.capture_batch
            .get_or_insert_with(mpsc::channel)
            .0
            .clone()
    }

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
        if generation != self.baseline_generation {
            return false;
        }
        let Some(pos) = self.in_flight.iter().position(|&pending| pending == old) else {
            return false;
        };
        // A delayed read must not requeue a sequence already seen, skipped, or ignored.
        if self.baseline_ready
            && (new == self.last_seen || self.last_seen.wrapping_sub(new) < 0x8000_0000)
        {
            self.in_flight.remove(pos);
            return false;
        }
        if self.in_flight.contains(&new) {
            self.in_flight.remove(pos);
        } else {
            self.in_flight[pos] = new;
        }
        true
    }

    fn forget_in_flight(&mut self, sequence: u32) {
        self.in_flight.retain(|pending| *pending != sequence);
    }

    #[cfg(test)]
    fn observe(
        &mut self,
        sequence: u32,
        classify: impl FnOnce() -> NotificationClass,
    ) -> Observation {
        self.observe_with_in_flight(sequence, |_| classify())
    }

    fn observe_with_in_flight(
        &mut self,
        sequence: u32,
        classify: impl FnOnce(&[u32]) -> NotificationClass,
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
        let classification = classify(&self.in_flight);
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

const MAX_BUFFERED: usize = 32;
const MAX_BUFFERED_BYTES: usize = 64 * 1024 * 1024;

struct Snapshot {
    job: CaptureJob,
    result: clipboard::CaptureResult,
}

impl Snapshot {
    fn bytes(&self) -> usize {
        match &self.result {
            clipboard::CaptureResult::Captured { capture, .. } => capture
                .representations
                .iter()
                .map(|rep| rep.data.capacity())
                .sum(),
            clipboard::CaptureResult::Image { image, .. } => image.bytes(),
            _ => 0,
        }
    }
}

#[derive(Default)]
struct Backlog {
    entries: VecDeque<Snapshot>,
    bytes: usize,
    clear_in_progress: usize,
}

impl Backlog {
    fn push(&mut self, snapshot: Snapshot) -> bool {
        let bytes = self.bytes.saturating_add(snapshot.bytes());
        if self.entries.len() >= MAX_BUFFERED
            || (self.clear_in_progress != 0 && bytes > MAX_BUFFERED_BYTES)
        {
            return false;
        }
        self.entries.push_back(snapshot);
        self.bytes = bytes;
        true
    }

    fn pop(&mut self) -> Option<Snapshot> {
        if self.clear_in_progress != 0 {
            return None;
        }
        let entry = self.entries.pop_front()?;
        self.bytes -= entry.bytes();
        Some(entry)
    }
}

#[derive(Default)]
struct Snapshots {
    backlog: Mutex<Backlog>,
    ready: Condvar,
}

struct ActiveTask {
    source_ids: Vec<i64>,
    cancelled: Arc<AtomicBool>,
    cleanup_epoch: u64,
    owner: Option<clipboard::InitialOwnerEvidence>,
}

#[derive(Default)]
struct Tasks {
    active: HashMap<u64, ActiveTask>,
    paste: Option<u64>,
}

#[must_use]
pub struct CleanupFreeze(Arc<AtomicU64>);

impl Drop for CleanupFreeze {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct ClearGuard<'a>(&'a Runtime);

impl Drop for ClearGuard<'_> {
    fn drop(&mut self) {
        let runtime = self.0;
        let mut backlog = runtime
            .snapshots
            .backlog
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        backlog.clear_in_progress -= 1;
        runtime.history_version.fetch_add(1, Ordering::SeqCst);
        runtime.snapshots.ready.notify_all();
    }
}

type HistoryWrite = Box<dyn FnOnce(&Runtime) + Send>;

#[derive(Default)]
struct HistoryQueue {
    tx: Option<std::sync::mpsc::Sender<HistoryWrite>>,
    worker: Option<thread::JoinHandle<()>>,
    deleting: HashSet<i64>,
}

pub struct Runtime {
    pub settings: RwLock<Settings>,
    pub ui: UiSender,
    history: RwLock<Option<Arc<History>>>,
    pub coord: Mutex<Coord>,
    history_queue: Mutex<HistoryQueue>,
    policy: Mutex<(Retention, u64)>,
    pub history_high_water_id: AtomicI64,
    pub cleanup_epoch: AtomicU64,
    pub session_epoch: AtomicU64,
    pub session_listener_ready: AtomicBool,
    pub session_listener_failed: AtomicBool,
    pub(crate) session_notifications: OnceLock<std::sync::mpsc::Sender<session::Notification>>,
    pub manual_paste_watch_seq: AtomicU64,
    pub skip_once_atomic: AtomicBool,
    tasks: Mutex<Tasks>,
    snapshots: Snapshots,
    cleanup_freezes: Arc<AtomicU64>,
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
    pending_save: AtomicU32,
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
    initial_sequence: u32,
    sequence: u32,
    // Held through read, off-board conversion and save, including every early exit.
    ticket: Option<mpsc::Sender<()>>,
    epoch: u64,
    source: Option<FrontmostApp>,
    owner: clipboard::InitialOwnerEvidence,
    generation: u64,
}

impl CaptureJob {
    fn new(sequence: u32, epoch: u64, target: Option<&TargetSnapshot>) -> Self {
        Self {
            initial_sequence: sequence,
            sequence,
            ticket: None,
            epoch,
            source: target.map(FrontmostApp::from),
            owner: clipboard::InitialOwnerEvidence::NoOwner,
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
        self.still_valid(runtime) && self.sequence_matches(clipboard_sequence())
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
        let initial = clipboard_sequence();
        let baseline_ready = initial.is_some();
        Arc::new(Self {
            history_queue: Mutex::default(),
            policy: Mutex::new((settings.retention.retention(), 0)),
            history_high_water_id: AtomicI64::new(-1),
            cleanup_epoch: AtomicU64::new(0),
            session_epoch: AtomicU64::new(0),
            session_listener_ready: AtomicBool::new(false),
            session_listener_failed: AtomicBool::new(false),
            session_notifications: OnceLock::new(),
            manual_paste_watch_seq: AtomicU64::new(0),
            skip_once_atomic: AtomicBool::new(false),
            tasks: Mutex::default(),
            snapshots: Snapshots::default(),
            cleanup_freezes: Arc::default(),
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
            pending_save: AtomicU32::new(0),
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
        if let Ok(id) = history.current_high_water_id() {
            self.note_history_id(id);
        }
        *self.history.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(history));
    }

    pub fn settings(&self) -> Settings {
        self.settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    // UI edits never replace a policy published concurrently by the writer.
    pub fn update_preferences(&self, mut settings: Settings) {
        let mut current = self.settings.write().unwrap_or_else(|e| e.into_inner());
        settings.retention.clone_from(&current.retention);
        *current = settings;
    }

    pub fn update_settings(&self, settings: Settings) {
        let mut current = self.settings.write().unwrap_or_else(|e| e.into_inner());
        if current.retention != settings.retention {
            self.publish_retention(settings.retention.retention());
        }
        *current = settings;
    }

    pub fn retention_policy(&self) -> (Retention, u64) {
        *self.policy.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Called under the History writer after the confirmed transaction commits.
    pub fn publish_retention(&self, retention: Retention) {
        let mut policy = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        if policy.0 != retention {
            *policy = (retention, policy.1.wrapping_add(1));
        }
    }

    pub fn note_history_id(&self, id: i64) {
        self.history_high_water_id.fetch_max(id, Ordering::AcqRel);
    }

    pub fn high_water_id(&self) -> Option<i64> {
        let id = self.history_high_water_id.load(Ordering::Acquire);
        (id >= 0).then_some(id)
    }

    fn insert_task(&self, tasks: &mut Tasks, serial: u64, ids: &[i64]) -> Arc<AtomicBool> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let task = ActiveTask {
            owner: None,
            source_ids: ids.to_vec(),
            cancelled: cancelled.clone(),
            cleanup_epoch: self.cleanup_epoch.load(Ordering::Acquire),
        };
        if let Some(old) = tasks.active.insert(serial, task) {
            old.cancelled.store(true, Ordering::Release);
        }
        cancelled
    }

    #[cfg(test)]
    pub fn register_task(&self, serial: u64, ids: &[i64]) -> Arc<AtomicBool> {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        self.insert_task(&mut tasks, serial, ids)
    }

    pub fn unregister_task(&self, serial: u64) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(task) = tasks.active.remove(&serial) {
            task.cancelled.store(true, Ordering::Release);
        }
    }

    pub(crate) fn begin_paste(
        &self,
        ids: &[i64],
        owner: Option<clipboard::InitialOwnerEvidence>,
    ) -> u64 {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let serial = self
            .paste_serial
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        if let Some(old) = tasks.paste.replace(serial)
            && let Some(task) = tasks.active.remove(&old)
        {
            task.cancelled.store(true, Ordering::Release);
        }
        self.insert_task(&mut tasks, serial, ids);
        tasks.active.get_mut(&serial).unwrap().owner = owner;
        serial
    }

    pub(crate) fn paste_owner(&self, serial: u64) -> Option<clipboard::InitialOwnerEvidence> {
        self.tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .get(&serial)?
            .owner
            .clone()
    }

    pub(crate) fn bind_task_source(&self, serial: u64, id: i64) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(task) = tasks.active.get_mut(&serial)
            && !task.source_ids.contains(&id)
        {
            task.source_ids.push(id);
        }
    }

    pub fn task_current(&self, serial: u64) -> bool {
        let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.active.get(&serial).is_some_and(|task| {
            task.cleanup_epoch == self.cleanup_epoch.load(Ordering::Acquire)
                && !task.cancelled.load(Ordering::Acquire)
        })
    }

    pub fn cancel_tasks_for_ids(&self, ids: &[i64]) {
        if ids.is_empty() {
            return;
        }
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if tasks.active.is_empty() {
            return;
        }
        let ids: HashSet<_> = ids.iter().copied().collect();
        let epoch = self
            .cleanup_epoch
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        for task in tasks.active.values_mut() {
            if task.source_ids.iter().any(|id| ids.contains(id)) {
                task.cancelled.store(true, Ordering::Release);
            } else {
                task.cleanup_epoch = epoch;
            }
        }
    }

    // Save may evict older rows. Only check active sources, never scan history.
    fn check_task_sources(&self, history: &History) {
        let pending: Vec<_> = {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            tasks
                .active
                .values()
                .filter(|t| !t.source_ids.is_empty() && !t.cancelled.load(Ordering::Acquire))
                .map(|t| (t.source_ids.clone(), t.cancelled.clone()))
                .collect()
        };
        for (ids, cancelled) in pending {
            if !history.contains_all(&ids).unwrap_or(false) {
                cancelled.store(true, Ordering::Release);
            }
        }
    }

    pub fn freeze_cleanup(&self) -> CleanupFreeze {
        self.cleanup_freezes.fetch_add(1, Ordering::AcqRel);
        CleanupFreeze(self.cleanup_freezes.clone())
    }

    pub fn session_current(&self, epoch: u64) -> bool {
        self.session_listener_ready.load(Ordering::Acquire)
            && self.session_active.load(Ordering::SeqCst)
            && !self.stopped.load(Ordering::SeqCst)
            && self.session_epoch.load(Ordering::Acquire) == epoch
    }

    pub fn undo_allowed(&self, epoch: u64) -> bool {
        self.session_current(epoch) && self.cleanup_freezes.load(Ordering::Acquire) == 0
    }

    /// Serialize UI-requested mutations (including confirmed policy changes and
    /// cleanup). Neither the queue lock nor coord spans a database operation.
    pub fn enqueue_history_write(
        self: &Arc<Self>,
        write: impl FnOnce(&Runtime) + Send + 'static,
    ) -> bool {
        let mut queue = self.history_queue.lock().unwrap_or_else(|e| e.into_inner());
        if self.stopped.load(Ordering::Acquire) {
            return false;
        }
        if queue.tx.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<HistoryWrite>();
            let weak = Arc::downgrade(self);
            let worker = thread::Builder::new()
                .name("clipmini-history".into())
                .spawn(move || {
                    for work in rx {
                        let Some(runtime) = weak.upgrade() else {
                            return;
                        };
                        // Drain accepted configuration writes. Database jobs check the session
                        // or stopped flag themselves before starting a transaction.
                        work(&runtime);
                    }
                });
            let Ok(worker) = worker else {
                return false;
            };
            queue.worker = Some(worker);
            queue.tx = Some(tx);
        }
        queue.tx.as_ref().unwrap().send(Box::new(write)).is_ok()
    }

    pub fn enqueue_delete(
        self: &Arc<Self>,
        id: i64,
        done: impl FnOnce(clipmini::Result<Option<DeleteOutcome>>) + Send + 'static,
    ) -> bool {
        let session = self.session_epoch.load(Ordering::Acquire);
        if !self.undo_allowed(session)
            || !self
                .history_queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .deleting
                .insert(id)
        {
            return false;
        }
        if self.enqueue_history_write(move |runtime| {
            let result = runtime.delete_checked(id, session);
            runtime
                .history_queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .deleting
                .remove(&id);
            done(result);
        }) {
            return true;
        }
        self.history_queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .deleting
            .remove(&id);
        false
    }

    pub fn enqueue_undo(
        self: &Arc<Self>,
        done: impl FnOnce(clipmini::Result<bool>) + Send + 'static,
    ) -> bool {
        let session = self.session_epoch.load(Ordering::Acquire);
        let Some(history) = self.history().filter(|_| self.undo_allowed(session)) else {
            return false;
        };
        let generation = history.undo_gen();
        self.enqueue_history_write(move |runtime| done(runtime.undo_checked(generation, session)))
    }

    pub fn delete_checked(&self, id: i64, session: u64) -> clipmini::Result<Option<DeleteOutcome>> {
        let Some(history) = self.history().filter(|_| self.undo_allowed(session)) else {
            return Ok(None);
        };
        let outcome = history.delete_with_undo_checked(id)?;
        if outcome == DeleteOutcome::Deleted {
            if !self.session_current(session) {
                history.discard_undo();
                self.request_checkpoint();
            }
            self.cancel_tasks_for_ids(&[id]);
            self.invalidate();
        }
        Ok(Some(outcome))
    }

    pub fn undo_checked(&self, generation: u64, session: u64) -> clipmini::Result<bool> {
        let Some(history) = self.history().filter(|_| self.undo_allowed(session)) else {
            return Ok(false);
        };
        let (policy, epoch) = self.retention_policy();
        let restored = history.undo_delete_with_policy(&policy, generation, || {
            self.undo_allowed(session) && self.retention_policy().1 == epoch
        })?;
        if restored {
            if let Ok(id) = history.current_high_water_id() {
                self.note_history_id(id);
            }
            self.check_task_sources(&history);
            self.invalidate();
        }
        Ok(restored)
    }

    // Rotate the batch under the observation lock. Disconnect signals that
    // every earlier job was saved, cancelled or coalesced. Later copies use
    // a new sender, so a busy clipboard cannot starve cleanup.
    pub fn capture_cutoff(&self) -> Option<mpsc::Receiver<()>> {
        self.coord
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .capture_batch
            .take()
            .map(|(_, done)| done)
    }

    pub fn cleanup_checked(
        &self,
        snapshot: &[CleanupCandidate],
        all: bool,
        session: u64,
        undo_gen: u64,
        cancelled: &AtomicBool,
    ) -> clipmini::Result<Option<Vec<i64>>> {
        let Some(history) = self.history() else {
            return Ok(None);
        };
        let proceed = || self.session_current(session) && !cancelled.load(Ordering::Acquire);
        if !proceed() {
            return Ok(None);
        }
        let _freeze = self.freeze_cleanup();
        let _guard = self.begin_clear();
        let committed = |ids: &[i64]| self.cancel_tasks_for_ids(ids);
        if all {
            history.clear_checked(snapshot, proceed, undo_gen, committed)
        } else {
            history.delete_ids_checked(snapshot, proceed, undo_gen, committed)
        }
    }

    pub fn gate_open(&self) -> bool {
        self.session_listener_ready.load(Ordering::Acquire)
            && self.capture_enabled.load(Ordering::SeqCst)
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
        self.pending_save.store(0, Ordering::Release);
        self.capture_epoch.fetch_add(1, Ordering::SeqCst);
        self.paste_epoch.fetch_add(1, Ordering::SeqCst);
        coord.baseline(clipboard_sequence());
        coord.baseline_generation = coord.baseline_generation.wrapping_add(1);
    }

    fn begin_clear(&self) -> ClearGuard<'_> {
        let mut backlog = self
            .snapshots
            .backlog
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        backlog.clear_in_progress += 1;
        self.snapshots.ready.notify_all();
        ClearGuard(self)
    }

    // Legacy clear lacks a checked snapshot and must invalidate older captures.
    #[cfg(test)]
    pub fn with_history_clear<T>(&self, clear: impl FnOnce() -> T) -> T {
        let _freeze = self.freeze_cleanup();
        let _guard = self.begin_clear();
        self.reset_baseline();
        clear()
    }

    pub fn invalidate(&self) {
        self.history_version.fetch_add(1, Ordering::SeqCst);
        // History edits must not cancel an in-progress capture or paste.
    }

    pub fn toggle_skip_once(&self) -> bool {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        if !self.gate_open() {
            return false;
        }
        coord.skip_once = !coord.skip_once;
        if coord.skip_once
            && let Some(sequence) = clipboard_sequence()
        {
            coord.last_seen = sequence;
            coord.baseline_ready = true;
        }
        self.skip_once_atomic
            .store(coord.skip_once, Ordering::Release);
        coord.skip_once
    }

    pub fn set_paused(&self, paused: bool) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        self.reset_locked(&mut coord);
        if !paused {
            coord.skip_once = false;
            self.skip_once_atomic.store(false, Ordering::Release);
        }
        self.paused.store(paused, Ordering::SeqCst);
    }

    pub fn set_capture_enabled(&self, enabled: bool) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        self.reset_locked(&mut coord);
        coord.skip_once = false;
        self.skip_once_atomic.store(false, Ordering::Release);
        let mut settings = self.settings.write().unwrap_or_else(|e| e.into_inner());
        settings.capture_enabled = enabled;
        if enabled && !self.capture_enabled.load(Ordering::SeqCst) {
            self.paused.store(false, Ordering::SeqCst);
            settings.paused = false;
            settings.pause_until_ms = None;
        }
        self.capture_enabled.store(enabled, Ordering::SeqCst);
    }

    fn end_session(&self) {
        self.session_epoch.fetch_add(1, Ordering::AcqRel);
        if let Some(history) = self.history() {
            history.discard_undo();
            self.request_checkpoint();
        }
    }

    pub(crate) fn listener_status(&self, ready: bool) {
        self.session_listener_ready.store(false, Ordering::Release);
        self.reset_baseline();
        self.session_listener_failed
            .store(!ready, Ordering::Release);
        if !ready {
            self.session_active.store(false, Ordering::SeqCst);
            self.end_session();
        }
        if ready {
            let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
            self.update_session(&mut coord, self.locked.load(Ordering::Acquire));
        }
        self.session_listener_ready.store(ready, Ordering::Release);
        self.wake_monitor();
    }

    pub fn watch_manual_paste(&self, expected: Option<u32>) {
        self.manual_paste_watch_seq
            .store(u64::from(expected.unwrap_or(0)), Ordering::Release);
    }

    pub fn set_session_state(&self, locked: Option<bool>, connected: Option<bool>) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(connected) = connected {
            coord.disconnected = !connected;
        }
        let invalidate = locked == Some(true) || connected == Some(false);
        let locked = locked.unwrap_or_else(|| self.locked.load(Ordering::SeqCst));
        self.update_session(&mut coord, locked);
        drop(coord);
        if invalidate {
            self.end_session();
        }
    }

    pub fn set_power_active(&self, active: bool) {
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        coord.suspended = !active;
        self.update_session(&mut coord, self.locked.load(Ordering::SeqCst));
        drop(coord);
        if !active {
            self.end_session();
        }
    }

    fn update_session(&self, coord: &mut Coord, locked: bool) {
        let active = !self.session_listener_failed.load(Ordering::Acquire)
            && !locked
            && !coord.disconnected
            && !coord.suspended;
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
    }

    pub fn capture_before_panel(&self, target: Option<&TargetSnapshot>) -> Option<u32> {
        self.observe_clipboard(|sequence, epoch| CaptureJob::new(sequence, epoch, target))
    }

    fn observe_foreground(&self) {
        self.observe_clipboard(|sequence, epoch| {
            CaptureJob::new(sequence, epoch, process::foreground_target().as_ref())
        });
    }

    fn observe_clipboard(&self, job: impl FnOnce(u32, u64) -> CaptureJob) -> Option<u32> {
        if clipboard::has_pending_verify() {
            clipboard::try_reconcile_pending_verify();
        }
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        if !self.gate_open() || self.stopped.load(Ordering::SeqCst) {
            return None;
        }
        let sequence = clipboard_sequence()?;
        let mut initial = clipboard::InitialOwnerEvidence::NoOwner;
        let observation = coord.observe_with_in_flight(sequence, |in_flight| {
            // Leave last_seen and skip_once untouched while another thread is
            // reading the clipboard (delayed rendering can advance the sequence)
            // or while this sequence is a known delayed-render transition of an
            // in-flight capture.
            if clipboard::reading_clipboard()
                || clipboard::trusted_transition_source(sequence)
                    .is_some_and(|old| in_flight.contains(&old))
            {
                return NotificationClass::Unknown;
            }
            let (owner, persistent) = clipboard::notification_owner();
            if persistent && (clipboard::verifying_write() || clipboard::has_pending_verify()) {
                return NotificationClass::Unknown;
            }
            let pid = owner.pid();
            initial = owner;
            let last_write = clipboard::last_write_sequence();
            classify_notification(
                sequence,
                clipboard_sequence(),
                pid,
                self.own_pid,
                last_write,
                persistent,
            )
        });
        self.skip_once_atomic
            .store(coord.skip_once, Ordering::Release);
        match observation {
            Observation::Ignore => {
                return (coord.in_flight.contains(&sequence)
                    || self.pending_save.load(Ordering::Acquire) == sequence)
                    .then_some(sequence);
            }
            Observation::Skipped => {
                self.ui.send(UiEvent::SkippedCopy);
                return None;
            }
            Observation::Capture => {}
        }
        let ticket = coord.capture_ticket();
        let generation = coord.baseline_generation;
        let epoch = self.capture_epoch.load(Ordering::SeqCst);
        drop(coord);
        let mut capture_job = job(sequence, epoch);
        capture_job.owner = match (&initial, &capture_job.source) {
            (clipboard::InitialOwnerEvidence::ExternalPid(pid), Some(app))
                if *pid == app.pid && app.exe.is_some() =>
            {
                clipboard::InitialOwnerEvidence::Verified(app.clone())
            }
            _ => initial,
        };
        capture_job.generation = generation;
        capture_job.ticket = Some(ticket);
        let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
        if generation != coord.baseline_generation || coord.in_flight.last() != Some(&sequence) {
            if generation == coord.baseline_generation {
                coord.forget_in_flight(sequence);
            }
            return None;
        }
        enqueue_capture(&mut coord, &self.capture_queue, capture_job);
        Some(sequence)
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
        self.capture_epoch.fetch_add(1, Ordering::SeqCst);
        let history_worker = {
            let mut queue = self.history_queue.lock().unwrap_or_else(|e| e.into_inner());
            queue.tx.take();
            queue.worker.take()
        };
        self.end_session();
        {
            let mut backlog = self
                .snapshots
                .backlog
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            backlog.entries.clear();
            backlog.bytes = 0;
            self.snapshots.ready.notify_all();
        }
        if let Some(worker) = history_worker
            && worker.thread().id() != thread::current().id()
        {
            let _ = worker.join();
        }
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
            .name("clipmini-save".into())
            .spawn(move || save_worker(runtime))
        {
            eprintln!("Failed to start clipboard saver: {error}");
            self.ui
                .send(UiEvent::CaptureProblem(CaptureProblem::SaveFailed));
            return;
        }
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

    pub fn wake_checkpoint(&self) {
        self.request_checkpoint();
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
                history.scrub_wal_if_needed();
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

fn monotonic_millis() -> u64 {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

fn monitor(runtime: Arc<Runtime>) {
    let current = thread::current();
    let _ = runtime.monitor.set(current.clone());
    clipboard::register_monitor_thread(current);
    while !runtime.stopped.load(Ordering::SeqCst) {
        if runtime.capture_busy.load(Ordering::SeqCst) {
            let started = runtime.capture_started_ms.load(Ordering::SeqCst);
            let elapsed = monotonic_millis().saturating_sub(started);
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
            history.scrub_wal_if_needed();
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

fn queue_snapshot(runtime: &Runtime, snapshot: Snapshot) {
    let queue = &runtime.snapshots;
    let mut backlog = queue.backlog.lock().unwrap_or_else(|e| e.into_inner());
    // Outside cleanup use a single handoff slot. During cleanup keep reading
    // the board even when an older save is waiting for SQLite's writer.
    while backlog.clear_in_progress == 0
        && !backlog.entries.is_empty()
        && snapshot.job.still_valid(runtime)
    {
        backlog = queue.ready.wait(backlog).unwrap_or_else(|e| e.into_inner());
    }
    if !snapshot.job.still_valid(runtime) {
        return;
    }
    if backlog.push(snapshot) {
        queue.ready.notify_one();
    } else {
        runtime.pending_save.store(0, Ordering::Release);
        runtime.ui.send(UiEvent::CleanupQueueOverflow);
    }
}

fn save_worker(runtime: Arc<Runtime>) {
    let queue = &runtime.snapshots;
    loop {
        let mut backlog = queue.backlog.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = loop {
            if runtime.stopped.load(Ordering::SeqCst) {
                return;
            }
            if let Some(entry) = backlog.pop() {
                break entry;
            }
            backlog = queue.ready.wait(backlog).unwrap_or_else(|e| e.into_inner());
        };
        queue.ready.notify_all();
        drop(backlog);
        let sequence = snapshot.job.sequence;
        save_snapshot(&runtime, snapshot);
        let _ =
            runtime
                .pending_save
                .compare_exchange(sequence, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

fn allowed_snapshot(settings: &Settings, job: &CaptureJob, source: Option<&str>) -> bool {
    settings.excluded_apps.is_empty()
        || (!settings.excludes_app(source)
            && !job
                .source
                .as_ref()
                .is_some_and(|app| clipboard::excluded_source(settings, app))
            && (source.is_some() || matches!(job.owner, clipboard::InitialOwnerEvidence::NoOwner)))
}

fn save_snapshot(runtime: &Runtime, snapshot: Snapshot) {
    use clipboard::CaptureResult;
    let Snapshot { job, result } = snapshot;
    if !job.still_valid(runtime) {
        return;
    }
    let result = match result {
        CaptureResult::Image { image, .. } => image.finish(),
        other => other,
    };
    let mut capture = match result {
        CaptureResult::Captured { capture, .. } => capture,
        other => {
            if job.still_valid(runtime) {
                let problem = if matches!(other, CaptureResult::TooLarge { .. }) {
                    CaptureProblem::TooLarge
                } else {
                    CaptureProblem::ReadFailed
                };
                runtime.ui.send(UiEvent::CaptureProblem(problem));
            }
            return;
        }
    };
    let Some(history) = runtime.history() else {
        runtime
            .ui
            .send(UiEvent::CaptureProblem(CaptureProblem::StorageUnavailable));
        return;
    };
    let source = capture.source_app.clone();
    let allowed = || {
        allowed_snapshot(
            &runtime.settings.read().unwrap_or_else(|e| e.into_inner()),
            &job,
            source.as_deref(),
        )
    };
    let outcome = save_with_current_policy(
        runtime,
        || job.still_valid(runtime),
        |retention, epoch| {
            history.save_with_policy(
                &mut capture,
                &retention,
                job.epoch,
                &runtime.capture_epoch,
                || runtime.retention_policy().1 == epoch,
                allowed,
            )
        },
    );
    match outcome {
        Ok(SaveOutcome::PolicyStale) => unreachable!("stale saves are retried"),
        Ok(SaveOutcome::Inserted(id) | SaveOutcome::Refreshed(id)) => {
            runtime.note_history_id(id);
            runtime.invalidate();
            runtime.check_task_sources(&history);
            runtime.ui.send(UiEvent::Captured {
                initial_sequence: job.initial_sequence,
                sequence: job.sequence,
                id,
            });
            runtime.request_checkpoint();
        }
        Ok(SaveOutcome::Cancelled | SaveOutcome::PolicyRejected) => {}
        Err(_) if job.still_valid(runtime) => {
            runtime
                .ui
                .send(UiEvent::CaptureProblem(CaptureProblem::SaveFailed));
        }
        Err(_) => {}
    }
}

fn save_with_current_policy(
    runtime: &Runtime,
    current: impl Fn() -> bool,
    mut save: impl FnMut(Retention, u64) -> clipmini::Result<SaveOutcome>,
) -> clipmini::Result<SaveOutcome> {
    while current() {
        let (retention, epoch) = runtime.retention_policy();
        match save(retention, epoch)? {
            SaveOutcome::PolicyStale => continue,
            outcome => return Ok(outcome),
        }
    }
    Ok(SaveOutcome::Cancelled)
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
            .store(monotonic_millis(), Ordering::SeqCst);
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
            runtime.complete_capture(job.sequence, job.generation, true);
            continue;
        }
        let mut job = job;
        // Screenshot tools and delayed-rendering owners can leave the clipboard
        // settling for a moment after publishing a sequence change. Retry
        // transient outcomes with bounded backoff instead of marking the
        // sequence seen before a terminal result.
        let result = {
            let attempt =
                || clipboard::capture(&settings, job.source.clone(), job.sequence, &job.owner);
            let current = || job.current(&runtime);
            let wait = |delay_ms: u64| wait_retry(&runtime, &job, delay_ms);
            capture_with_retry(attempt, current, wait)
        };
        runtime.capture_busy.store(false, Ordering::SeqCst);
        let Some(result) = result else {
            runtime.complete_capture(job.sequence, job.generation, !job.still_valid(&runtime));
            continue;
        };
        let result_sequence = match &result {
            clipboard::CaptureResult::Captured { sequence, .. }
            | clipboard::CaptureResult::Image { sequence, .. }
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
            clipboard::CaptureResult::Captured { .. } | clipboard::CaptureResult::Image { .. } => {
                if !job.still_valid(&runtime) {
                    runtime.complete_capture(job.sequence, job.generation, true);
                    continue;
                }
                // The board was held while reading. Newer copies cannot invalidate
                // this snapshot once the delayed-render sequence was adopted.
                runtime.pending_save.store(job.sequence, Ordering::Release);
                runtime.complete_capture(job.sequence, job.generation, true);
                queue_snapshot(&runtime, Snapshot { job, result });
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

    fn snapshot_for(runtime: &Runtime, sequence: u32, source: &str) -> Snapshot {
        let job = CaptureJob::new(
            sequence,
            runtime.capture_epoch.load(Ordering::Acquire),
            None,
        );
        let mut capture = test_capture();
        capture.created_at = now_millis() - 5000 + i64::from(sequence);
        capture.source_app = Some(source.to_owned());
        capture.representations[0].data = sequence.to_string().into_bytes();
        Snapshot {
            job,
            result: clipboard::CaptureResult::Captured { capture, sequence },
        }
    }

    #[test]
    fn stale_save_retries_with_a_coherent_policy_and_epoch() {
        let runtime = test_runtime();
        let previous = runtime.retention_policy();
        let latest = Retention {
            max_entries: 1,
            ..previous.0
        };
        let mut attempts = 0;
        let outcome = save_with_current_policy(
            &runtime,
            || true,
            |policy, epoch| {
                attempts += 1;
                if attempts == 1 {
                    assert_eq!((policy, epoch), previous);
                    runtime.publish_retention(latest);
                    return Ok(SaveOutcome::PolicyStale);
                }
                assert_eq!((policy, epoch), (latest, previous.1 + 1));
                Ok(SaveOutcome::Inserted(5))
            },
        )
        .unwrap();
        assert_eq!(outcome, SaveOutcome::Inserted(5));
        assert_eq!(attempts, 2);
    }

    #[test]
    fn serialized_deletes_coalesce_and_undo_cannot_switch_generations() {
        let dir =
            std::env::temp_dir().join(format!("clipmini-queue-{}", getrandom::u64().unwrap()));
        std::fs::create_dir(&dir).unwrap();
        let runtime = test_runtime();
        runtime.install_history(History::open(&dir.join("history.db"), [7; 32]).unwrap());
        runtime.listener_status(true);
        for seq in 1..=2 {
            save_snapshot(&runtime, snapshot_for(&runtime, seq, "source"));
        }
        let history = runtime.history().unwrap();
        let ids = history.existing_ids().unwrap();
        history.delete_with_undo_checked(ids[0]).unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(runtime.enqueue_history_write(move |_| wait.recv().unwrap()));
        assert!(runtime.enqueue_delete(ids[1], |r| assert_eq!(
            r.unwrap(),
            Some(DeleteOutcome::Deleted)
        )));
        assert!(!runtime.enqueue_delete(ids[1], |_| panic!("duplicate delete")));
        assert!(runtime.enqueue_undo(move |r| tx.send(r.unwrap()).unwrap()));
        release.send(()).unwrap();
        assert!(!rx.recv_timeout(Duration::from_secs(3)).unwrap());
        assert!(history.can_undo());
        assert!(history.existing_ids().unwrap().is_empty());
        runtime.shutdown();
        drop(history);
        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cleanup_fifo_freezes_order_and_enforces_both_limits() {
        let runtime = test_runtime();
        let mut backlog = Backlog {
            clear_in_progress: 1,
            ..Default::default()
        };
        for n in 1..=MAX_BUFFERED as u32 {
            assert!(backlog.push(snapshot_for(&runtime, n, "editor")));
        }
        assert!(!backlog.push(snapshot_for(&runtime, 99, "editor")));
        assert!(backlog.pop().is_none());
        backlog.clear_in_progress = 0;
        for n in 1..=MAX_BUFFERED as u32 {
            assert_eq!(backlog.pop().unwrap().job.sequence, n);
        }
        assert_eq!(backlog.bytes, 0);
        backlog.clear_in_progress = 1;
        backlog.bytes = MAX_BUFFERED_BYTES;
        assert!(!backlog.push(snapshot_for(&runtime, 1, "editor")));
    }

    #[test]
    fn cleanup_waits_for_queued_capture_and_preserves_copies_during_confirmation() {
        let dir =
            std::env::temp_dir().join(format!("clipmini-cutoff-{}", getrandom::u64().unwrap()));
        std::fs::create_dir(&dir).unwrap();
        let (tx, rx) = mpsc::channel();
        let runtime = Runtime::new(Settings::default(), UiSender::new(tx));
        runtime.install_history(History::open(&dir.join("history.db"), [9; 32]).unwrap());
        runtime
            .session_listener_ready
            .store(true, Ordering::Release);
        let history = runtime.history().unwrap();
        for all in [true, false] {
            let mut entry = snapshot_for(&runtime, 11, "editor");
            entry.job.ticket = Some(runtime.coord.lock().unwrap().capture_ticket());
            entry.job.initial_sequence = 10;
            let clipboard::CaptureResult::Captured { capture, .. } = &mut entry.result else {
                unreachable!()
            };
            capture.representations[0].uti = clipmini::UTI_PNG.into();
            queue_snapshot(&runtime, entry);
            let cutoff = runtime.capture_cutoff().unwrap();
            let later = runtime.coord.lock().unwrap().capture_ticket();
            assert_eq!(cutoff.try_recv(), Err(mpsc::TryRecvError::Empty));
            let queued = runtime.snapshots.backlog.lock().unwrap().pop().unwrap();
            assert_eq!(cutoff.try_recv(), Err(mpsc::TryRecvError::Empty));
            save_snapshot(&runtime, queued);
            assert_eq!(cutoff.try_recv(), Err(mpsc::TryRecvError::Disconnected));
            drop(later);
            let UiEvent::Captured {
                initial_sequence: 10,
                sequence: 11,
                id,
            } = rx.try_recv().unwrap()
            else {
                panic!()
            };
            let snapshot = if all {
                history.clear_candidates()
            } else {
                history.cleanup_candidates_between(0, now_millis())
            }
            .unwrap();
            assert!(snapshot.iter().any(|item| item.id == id));
            save_snapshot(&runtime, snapshot_for(&runtime, 12, "other"));
            let UiEvent::Captured { id: new, .. } = rx.try_recv().unwrap() else {
                panic!()
            };
            let deleted = runtime
                .cleanup_checked(&snapshot, all, 0, history.undo_gen(), &runtime.stopped)
                .unwrap()
                .unwrap();
            assert!(deleted.contains(&id));
            assert_eq!(history.existing_ids().unwrap(), [new]);
        }
        drop(history);
        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn checked_cleanup_revalidates_sources_cancels_tasks_and_respects_session() {
        let dir =
            std::env::temp_dir().join(format!("clipmini-wave2-{}", getrandom::u64().unwrap()));
        std::fs::create_dir(&dir).unwrap();
        let runtime = test_runtime();
        assert_eq!(runtime.high_water_id(), None);
        runtime.install_history(History::open(&dir.join("history.db"), [9; 32]).unwrap());
        assert_eq!(runtime.high_water_id(), Some(0));
        runtime.listener_status(true);
        let history = runtime.history().unwrap();
        let session = runtime.session_epoch.load(Ordering::Acquire);
        let clear = runtime.begin_clear();
        assert!(runtime.coord.try_lock().is_ok());
        assert!(runtime.toggle_skip_once());
        assert!(runtime.skip_once_atomic.load(Ordering::Acquire));
        runtime.set_capture_enabled(false);
        assert!(!runtime.skip_once_atomic.load(Ordering::Acquire));
        runtime.set_paused(true);
        runtime.set_capture_enabled(true);
        assert!(!runtime.paused.load(Ordering::Acquire));
        assert!(runtime.gate_open());
        let first = snapshot_for(&runtime, 1, r"C:\Apps\editor.exe");
        let created_at = match &first.result {
            clipboard::CaptureResult::Captured { capture, .. } => capture.created_at,
            _ => unreachable!(),
        };
        queue_snapshot(&runtime, first);
        queue_snapshot(&runtime, snapshot_for(&runtime, 2, r"C:\Apps\chrome.exe"));
        queue_snapshot(&runtime, snapshot_for(&runtime, 3, r"C:\Apps\other.exe"));
        let mut settings = runtime.settings();
        settings.excluded_apps.push("Google Chrome".into());
        runtime.update_settings(settings);
        assert!(runtime.snapshots.backlog.lock().unwrap().pop().is_none());
        drop(clear);
        loop {
            let entry = runtime.snapshots.backlog.lock().unwrap().pop();
            let Some(entry) = entry else { break };
            save_snapshot(&runtime, entry);
        }
        let ids = history.existing_ids().unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(
            history.load(ids[1]).unwrap().unwrap().created_at,
            created_at
        );
        assert_eq!(runtime.high_water_id(), Some(ids[0]));
        let cancelled = runtime.register_task(8, &[ids[1]]);
        let alive = runtime.register_task(9, &[ids[0]]);
        let freeze = runtime.freeze_cleanup();
        assert!(!runtime.undo_allowed(session));
        assert_eq!(runtime.delete_checked(ids[1], session).unwrap(), None);
        drop(freeze);
        assert_eq!(
            runtime.delete_checked(ids[1], session).unwrap(),
            Some(DeleteOutcome::Deleted)
        );
        assert!(cancelled.load(Ordering::Acquire));
        assert!(!alive.load(Ordering::Acquire));
        assert!(runtime.task_current(9));
        assert!(runtime.undo_checked(history.undo_gen(), session).unwrap());
        assert_eq!(runtime.high_water_id(), Some(ids[0]));
        runtime.delete_checked(ids[1], session).unwrap();
        assert!(history.can_undo());
        let candidates = history.clear_candidates().unwrap();
        assert_eq!(
            runtime
                .cleanup_checked(
                    &candidates,
                    true,
                    session,
                    history.undo_gen(),
                    &AtomicBool::new(true)
                )
                .unwrap(),
            None
        );
        assert!(history.can_undo());
        runtime.set_session_state(Some(true), None);
        assert!(!history.can_undo());
        assert!(!runtime.undo_allowed(session));
        runtime.set_session_state(Some(false), None);
        let epoch = runtime.session_epoch.load(Ordering::Acquire);
        assert_eq!(
            runtime
                .cleanup_checked(
                    &candidates,
                    true,
                    epoch,
                    history.undo_gen(),
                    &AtomicBool::new(false)
                )
                .unwrap(),
            Some(vec![ids[0]])
        );
        assert!(alive.load(Ordering::Acquire));
        runtime.unregister_task(8);
        runtime.unregister_task(9);
        drop(history);
        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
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
                    &runtime.retention_policy().0,
                    epoch,
                    &runtime.capture_epoch,
                )
                .unwrap()
        };
        let prior = runtime.capture_epoch.load(Ordering::SeqCst);
        assert!(save(prior, "before").is_some());
        runtime
            .with_history_clear(|| {
                assert!(runtime.coord.try_lock().is_ok());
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
    fn adopt_sequence_replaces_in_place_and_rejects_older_wrapping_sequences() {
        let mut coord = Coord {
            baseline_ready: true,
            last_seen: 99,
            baseline_generation: 5,
            ..Coord::default()
        };
        assert_eq!(
            coord.observe(100, || NotificationClass::External),
            Observation::Capture
        );
        assert_eq!(
            coord.observe(102, || NotificationClass::External),
            Observation::Capture
        );
        // Replacing 100 with 101 keeps 102 as the newest element (in_flight.last()).
        assert!(coord.adopt_sequence(100, 101, 5));
        assert_eq!(coord.in_flight, vec![101, 102]);

        // A sequence behind last_seen (including across u32 wraparound) is rejected.
        let mut wrap = Coord {
            baseline_ready: true,
            last_seen: 2,
            baseline_generation: 1,
            in_flight: vec![10],
            ..Coord::default()
        };
        assert!(!wrap.adopt_sequence(10, u32::MAX, 1));
        assert!(wrap.in_flight.is_empty());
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
        let job = CaptureJob::new(0, 0, None);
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
