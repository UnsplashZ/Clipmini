//! Background clipboard observation and bounded capture.
//!
//! One monitor thread reads only the pasteboard change count (plus permission,
//! secure-input and lock transitions). One worker thread performs every content
//! read and hands a complete capture to the serialized history writer. A
//! single replaceable "newest observed metadata" slot prevents large copies
//! from queueing up while one provider is slow.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use clipmini::constants::{
    LARGE_TEXT_THRESHOLD_BYTES, MAX_STANDARD_CAPTURE_BYTES, MAX_TEXT_CAPTURE_BYTES,
};
use clipmini::{
    now_millis, Capture, Representation, Retention, SaveMode, UTI_HTML, UTI_NS_STRING_PBOARD_TYPE,
    UTI_PLAIN_TEXT, UTI_PNG, UTI_RTF, UTI_TIFF, UTI_UTF16_EXTERNAL_PLAIN_TEXT,
    UTI_UTF16_PLAIN_TEXT, UTI_UTF8_PLAIN_TEXT,
};
use objc2_app_kit::NSPasteboard;

use crate::app::{Runtime, WriterMsg};
use crate::config::{
    CaptureProblem, ClipboardAccess, FrontmostApp, Settings, TableMode, UiEvent, POLL_INTERVAL,
    SLOW_READ_THRESHOLD,
};
use crate::macos::{pasteboard, system};

const TYPED_TEXT_ORDER: &[&str] = &[
    UTI_UTF8_PLAIN_TEXT,
    UTI_NS_STRING_PBOARD_TYPE,
    UTI_UTF16_EXTERNAL_PLAIN_TEXT,
    UTI_UTF16_PLAIN_TEXT,
    UTI_PLAIN_TEXT,
];

#[derive(Clone, Debug)]
struct CaptureJob {
    count: i64,
    epoch: u64,
    source: Option<FrontmostApp>,
}

struct CaptureQueue {
    pending: Mutex<Option<CaptureJob>>,
    ready: Condvar,
    stopped: AtomicBool,
}

impl CaptureQueue {
    fn new() -> Self {
        Self {
            pending: Mutex::new(None),
            ready: Condvar::new(),
            stopped: AtomicBool::new(false),
        }
    }

    fn push(&self, job: CaptureJob) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        if let Ok(mut slot) = self.pending.lock() {
            *slot = Some(job);
            self.ready.notify_one();
        }
    }

    fn pop(&self) -> Option<CaptureJob> {
        let mut slot = self.pending.lock().ok()?;
        loop {
            if self.stopped.load(Ordering::SeqCst) {
                return None;
            }
            if let Some(job) = slot.take() {
                return Some(job);
            }
            slot = self.ready.wait(slot).ok()?;
        }
    }
}

struct CaptureActivity {
    runtime: Arc<Runtime>,
}

impl Drop for CaptureActivity {
    fn drop(&mut self) {
        self.runtime.capture_busy.store(false, Ordering::SeqCst);
        let _ = self.runtime.ui.send(UiEvent::SlowCaptureFinished);
    }
}

/// Starts the monitor and single capture worker. Call once.
pub fn start(runtime: Arc<Runtime>) {
    let queue = Arc::new(CaptureQueue::new());
    spawn_monitor(Arc::clone(&runtime), Arc::clone(&queue));
    spawn_worker(runtime, queue);
}

fn spawn_monitor(runtime: Arc<Runtime>, queue: Arc<CaptureQueue>) {
    thread::Builder::new()
        .name("clipmini-clipboard-monitor".into())
        .spawn(move || {
            let board = runtime.board();
            let mut last_access = ClipboardAccess::Unknown;
            let mut last_secure: Option<bool> = None;
            let mut last_allowed: Option<bool> = None;
            let mut last_baseline: Option<u64> = None;
            let mut first_tick = true;
            loop {
                let access = pasteboard::access_behavior(&board);
                let secure = system::secure_input_enabled();
                let allowed = runtime.capture_gate_open_for(access);
                let mut coord = runtime.coord.lock();
                let Some(count) = pasteboard::change_count(&board) else {
                    drop(coord);
                    thread::sleep(POLL_INTERVAL);
                    continue;
                };
                let observed_epoch = runtime.epoch.load(Ordering::SeqCst);
                let baseline_before = coord.baseline_generation;
                let explicit_baseline = last_baseline != Some(baseline_before);
                last_baseline = Some(baseline_before);
                let access_changed = access != last_access;
                let secure_changed = last_secure != Some(secure);
                let gate_changed = last_allowed != Some(allowed);

                if first_tick {
                    runtime
                        .access
                        .store(access.atomic_value(), Ordering::SeqCst);
                    runtime.secure_input.store(secure, Ordering::SeqCst);
                    runtime.epoch.fetch_add(1, Ordering::SeqCst);
                    coord.last_seen = count;
                    coord.self_write = None;
                    coord.baseline_generation = coord.baseline_generation.wrapping_add(1);
                    last_baseline = Some(coord.baseline_generation);
                    last_access = access;
                    last_secure = Some(secure);
                    last_allowed = Some(allowed);
                    first_tick = false;
                    drop(coord);
                    thread::sleep(POLL_INTERVAL);
                    continue;
                }

                let mut permission_event = false;
                let mut system_event = false;
                if access_changed || secure_changed {
                    runtime
                        .access
                        .store(access.atomic_value(), Ordering::SeqCst);
                    runtime.secure_input.store(secure, Ordering::SeqCst);
                    permission_event = access_changed;
                    system_event = true;
                }

                if access_changed || secure_changed || gate_changed {
                    if baseline_on_gate_transition(explicit_baseline) {
                        runtime.epoch.fetch_add(1, Ordering::SeqCst);
                        coord.last_seen = count;
                        coord.self_write = None;
                        coord.baseline_generation = coord.baseline_generation.wrapping_add(1);
                    }
                    last_access = access;
                    last_secure = Some(secure);
                    last_allowed = Some(allowed);
                    last_baseline = Some(coord.baseline_generation);
                    if permission_event {
                        let _ = runtime.ui.send(UiEvent::PermissionChanged);
                    }
                    if system_event {
                        let _ = runtime.ui.send(UiEvent::SystemChanged);
                    }
                }

                if !allowed {
                    coord.last_seen = count;
                    coord.self_write = None;
                    drop(coord);
                    thread::sleep(POLL_INTERVAL);
                    continue;
                }

                if count == coord.last_seen {
                    drop(coord);
                    thread::sleep(POLL_INTERVAL);
                    continue;
                }
                if coord.self_write == Some(count) {
                    coord.last_seen = count;
                    coord.self_write = None;
                    drop(coord);
                    thread::sleep(POLL_INTERVAL);
                    continue;
                }
                let candidate_baseline = coord.baseline_generation;
                drop(coord);

                let source = runtime.frontmost.read().ok().and_then(|slot| slot.clone());
                let skip_source = match &source {
                    Some(source) => {
                        source.pid == runtime.own_pid
                            || (runtime.own_bundle.as_deref().is_some()
                                && runtime.own_bundle.as_deref() == source.bundle_id.as_deref())
                            || runtime
                                .settings
                                .read()
                                .map(|settings| settings.excludes(source.bundle_id.as_deref()))
                                .unwrap_or(false)
                    }
                    None => false,
                };
                let source = if skip_source { None } else { source };

                // Revalidate under the same coordination lock used by
                // invalidation and baseline changes before replacing the one
                // pending metadata slot.
                let mut coord = runtime.coord.lock();
                let current = observation_current(
                    runtime.epoch.load(Ordering::SeqCst),
                    observed_epoch,
                    coord.baseline_generation,
                    candidate_baseline,
                    pasteboard::change_count(&board),
                    count,
                ) && runtime
                    .capture_gate_open_for(pasteboard::access_behavior(&board))
                    && !system::secure_input_enabled();
                if !current {
                    drop(coord);
                    thread::sleep(POLL_INTERVAL);
                    continue;
                }
                coord.last_seen = count;
                coord.self_write = None;
                if !skip_source {
                    queue.push(CaptureJob {
                        count,
                        epoch: observed_epoch,
                        source,
                    });
                }
                drop(coord);
                thread::sleep(POLL_INTERVAL);
            }
        })
        .expect("clipboard monitor thread");
}

fn baseline_on_gate_transition(explicit_baseline: bool) -> bool {
    !explicit_baseline
}

fn observation_current(
    epoch: u64,
    observed_epoch: u64,
    baseline: u64,
    observed_baseline: u64,
    count: Option<i64>,
    observed_count: i64,
) -> bool {
    epoch == observed_epoch && baseline == observed_baseline && count == Some(observed_count)
}

fn spawn_worker(runtime: Arc<Runtime>, queue: Arc<CaptureQueue>) {
    thread::Builder::new()
        .name("clipmini-capture".into())
        .spawn(move || {
            while let Some(job) = queue.pop() {
                let CaptureJob {
                    count,
                    epoch,
                    source,
                } = job;
                let capture = {
                    // The activity guard covers native reads only, so a slow
                    // database commit is never reported as a slow provider.
                    let _activity = CaptureActivity {
                        runtime: Arc::clone(&runtime),
                    };
                    let serial = runtime.capture_serial.fetch_add(1, Ordering::SeqCst) + 1;
                    runtime.capture_serial_last.store(serial, Ordering::SeqCst);
                    runtime
                        .capture_started_ms
                        .store(now_millis().max(0) as u64, Ordering::SeqCst);
                    runtime.capture_busy.store(true, Ordering::SeqCst);
                    capture_job(&runtime, count, epoch, source)
                };
                let Some(capture) = capture else {
                    continue;
                };
                let Some(writer) = runtime.writer.get() else {
                    continue;
                };
                let retention = runtime
                    .settings
                    .read()
                    .map(|settings| settings.retention)
                    .unwrap_or_default();
                save_and_wait(writer, capture, retention, epoch);
            }
        })
        .expect("capture worker thread");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlanKind {
    TableText,
    TextOnly,
    Standard,
    Skip,
}

fn decide_initial_plan(
    has_text: bool,
    table_source: bool,
    table_mode: TableMode,
    text_len: usize,
) -> PlanKind {
    if table_source {
        return match (table_mode, has_text) {
            (TableMode::TextFirst, true) => PlanKind::TableText,
            (TableMode::TextFirst, false) => PlanKind::Skip,
            (TableMode::RichText, _) => PlanKind::Standard,
        };
    }
    if !has_text {
        return PlanKind::Standard;
    }
    if text_len > LARGE_TEXT_THRESHOLD_BYTES as usize {
        return PlanKind::TextOnly;
    }
    PlanKind::Standard
}

fn capture_budget(mode: SaveMode) -> u64 {
    match mode {
        SaveMode::Standard => MAX_STANDARD_CAPTURE_BYTES,
        SaveMode::TextOnly | SaveMode::TableText => MAX_TEXT_CAPTURE_BYTES,
    }
}

fn choose_text_uti(types: &[String]) -> Option<&'static str> {
    TYPED_TEXT_ORDER
        .iter()
        .copied()
        .find(|candidate| types.iter().any(|declared| declared == candidate))
}

fn choose_rich_utis(types: &[String]) -> Vec<&'static str> {
    let mut rich = Vec::new();
    if types.iter().any(|declared| declared == UTI_RTF) {
        rich.push(UTI_RTF);
    }
    if types.iter().any(|declared| declared == UTI_HTML) {
        rich.push(UTI_HTML);
    }
    rich
}

fn choose_image_uti(types: &[String]) -> Option<&'static str> {
    if types.iter().any(|declared| declared == UTI_PNG) {
        Some(UTI_PNG)
    } else if types.iter().any(|declared| declared == UTI_TIFF) {
        Some(UTI_TIFF)
    } else {
        None
    }
}

fn looks_like_bundle_id(hint: &str) -> bool {
    !hint.is_empty()
        && hint.len() <= 256
        && !hint.contains(' ')
        && !hint.contains("://")
        && hint.contains('.')
        && hint.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
        })
}

struct Reader<'a> {
    runtime: &'a Runtime,
    job: &'a CaptureJob,
    board: &'a NSPasteboard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadFailure {
    Stale,
    Missing,
    OverBudget,
}

impl<'a> Reader<'a> {
    fn still_current(&self) -> bool {
        if self.runtime.epoch.load(Ordering::SeqCst) != self.job.epoch {
            return false;
        }
        if !self
            .runtime
            .capture_gate_open_for(pasteboard::access_behavior(self.board))
        {
            return false;
        }
        if system::secure_input_enabled() {
            return false;
        }
        pasteboard::change_count(self.board) == Some(self.job.count)
    }

    fn read(&self, uti: &str, max_bytes: u64) -> Result<Vec<u8>, ReadFailure> {
        if !self.still_current() {
            return Err(ReadFailure::Stale);
        }
        match pasteboard::read_type_bytes(self.board, uti, max_bytes) {
            pasteboard::ReadBytes::Data(data) => {
                if !self.still_current() {
                    return Err(ReadFailure::Stale);
                }
                Ok(data)
            }
            pasteboard::ReadBytes::Missing => Err(ReadFailure::Missing),
            pasteboard::ReadBytes::OverBudget => Err(ReadFailure::OverBudget),
        }
    }

    fn source_app_for(&self, hint: Option<&str>) -> Option<String> {
        if let Some(source) = &self.job.source {
            if source.pid != self.runtime.own_pid {
                if let Some(bundle) = &source.bundle_id {
                    return Some(bundle.clone());
                }
            }
        }
        hint.map(str::to_owned)
    }
}

fn hint_bundle(hint: Option<&str>) -> Option<&str> {
    hint.filter(|value| looks_like_bundle_id(value))
}

fn source_excluded(settings: &Settings, source: Option<&FrontmostApp>, hint: Option<&str>) -> bool {
    settings.excludes(source.and_then(|app| app.bundle_id.as_deref())) || settings.excludes(hint)
}

fn source_is_table(source: Option<&FrontmostApp>, hint: Option<&str>) -> bool {
    Settings::is_table_source(source.and_then(|app| app.bundle_id.as_deref()))
        || Settings::is_table_source(hint)
}

/// Reads one complete stage-one capture from `board` under the same policy as
/// the automatic worker.
///
/// The worker passes the general board. The isolated acceptance harness passes
/// a unique named board; the board's real access behavior and the same epoch,
/// settings, exclusion and completeness checks still apply. This performs no
/// storage and never writes the board.
pub fn capture_from_board(
    runtime: &Runtime,
    board: &NSPasteboard,
    expected_count: i64,
    expected_epoch: u64,
    source: Option<FrontmostApp>,
) -> Option<Capture> {
    if expected_epoch != runtime.epoch.load(Ordering::SeqCst) {
        return None;
    }
    if !runtime.capture_gate_open_for(pasteboard::access_behavior(board)) {
        return None;
    }
    let settings = runtime.settings.read().ok()?.clone();
    let job = CaptureJob {
        count: expected_count,
        epoch: expected_epoch,
        source,
    };
    let reader = Reader {
        runtime,
        job: &job,
        board,
    };
    if !reader.still_current() {
        return None;
    }
    if let Some(source) = &job.source {
        if source.pid == runtime.own_pid {
            return None;
        }
        if let Some(own) = runtime.own_bundle.as_deref() {
            if source.bundle_id.as_deref() == Some(own) {
                return None;
            }
        }
        if source_excluded(&settings, Some(source), None) {
            return None;
        }
    }

    let meta = pasteboard::read_meta(board)?;
    if !reader.still_current() || meta.change_count != job.count || meta.item_count != 1 {
        return None;
    }
    if pasteboard::has_sensitive_marker(&meta.types) {
        return None;
    }

    let source_hint = pasteboard::read_source_hint(board);
    if !reader.still_current() {
        return None;
    }
    let hint = hint_bundle(source_hint.as_deref());
    if source_excluded(&settings, job.source.as_ref(), hint) {
        return None;
    }
    let source_app = reader.source_app_for(hint);
    let table_source = source_is_table(job.source.as_ref(), hint);

    let text_uti = choose_text_uti(&meta.types);
    let rich_utis = choose_rich_utis(&meta.types);
    let image_uti = if text_uti.is_none() && rich_utis.is_empty() {
        choose_image_uti(&meta.types)
    } else {
        None
    };
    if text_uti.is_none() && rich_utis.is_empty() && image_uti.is_none() {
        // Unsupported stage-one content is skipped without touching history
        // or the clipboard.
        return None;
    }

    let mut representations = Vec::new();
    let mut aggregate = 0u64;
    let mode;
    let mut problem = None;

    if let Some(uti) = text_uti {
        // A known Excel/Numbers source in rich-text mode is a 16 MiB standard
        // capture from its first format; other sources must read text to learn
        // whether the 256 KiB text-only rule applies.
        let text_budget = if table_source && settings.table_mode == TableMode::RichText {
            MAX_STANDARD_CAPTURE_BYTES
        } else {
            MAX_TEXT_CAPTURE_BYTES
        };
        let text = match reader.read(uti, text_budget) {
            Ok(data) => data,
            Err(ReadFailure::Stale) => return None,
            Err(ReadFailure::Missing) => {
                let _ = runtime
                    .ui
                    .send(UiEvent::CaptureProblem(CaptureProblem::ReadFailed));
                return None;
            }
            Err(ReadFailure::OverBudget) => {
                let _ = runtime
                    .ui
                    .send(UiEvent::CaptureProblem(CaptureProblem::TooLarge));
                return None;
            }
        };
        let text_len = text.len();
        aggregate = aggregate.saturating_add(text_len as u64);
        representations.push(Representation {
            uti: uti.to_owned(),
            data: text,
        });

        let plan = decide_initial_plan(true, table_source, settings.table_mode, text_len);
        match plan {
            PlanKind::TableText => mode = SaveMode::TableText,
            PlanKind::TextOnly => mode = SaveMode::TextOnly,
            PlanKind::Standard => {
                mode = SaveMode::Standard;
                for rich_uti in rich_utis {
                    let remaining = MAX_STANDARD_CAPTURE_BYTES.saturating_sub(aggregate);
                    match reader.read(rich_uti, remaining) {
                        Ok(data) => {
                            aggregate = aggregate.saturating_add(data.len() as u64);
                            representations.push(Representation {
                                uti: rich_uti.to_owned(),
                                data,
                            });
                        }
                        Err(ReadFailure::Stale) => return None,
                        Err(ReadFailure::Missing) => {
                            problem = Some(CaptureProblem::ReadFailed);
                            break;
                        }
                        Err(ReadFailure::OverBudget) => {
                            problem = Some(CaptureProblem::TooLarge);
                            break;
                        }
                    }
                }
            }
            PlanKind::Skip => return None,
        }
    } else {
        if decide_initial_plan(false, table_source, settings.table_mode, 0) == PlanKind::Skip {
            return None;
        }
        mode = SaveMode::Standard;
        if rich_utis.is_empty() {
            let uti = image_uti?;
            match reader.read(uti, MAX_STANDARD_CAPTURE_BYTES) {
                Ok(data) => {
                    aggregate = data.len() as u64;
                    representations.push(Representation {
                        uti: uti.to_owned(),
                        data,
                    });
                }
                Err(ReadFailure::Stale) => return None,
                Err(ReadFailure::Missing) => {
                    problem = Some(CaptureProblem::ReadFailed);
                }
                Err(ReadFailure::OverBudget) => {
                    problem = Some(CaptureProblem::TooLarge);
                }
            }
        } else {
            for rich_uti in rich_utis {
                let remaining = MAX_STANDARD_CAPTURE_BYTES.saturating_sub(aggregate);
                match reader.read(rich_uti, remaining) {
                    Ok(data) => {
                        aggregate = aggregate.saturating_add(data.len() as u64);
                        representations.push(Representation {
                            uti: rich_uti.to_owned(),
                            data,
                        });
                    }
                    Err(ReadFailure::Stale) => return None,
                    Err(ReadFailure::Missing) => {
                        problem = Some(CaptureProblem::ReadFailed);
                        break;
                    }
                    Err(ReadFailure::OverBudget) => {
                        problem = Some(CaptureProblem::TooLarge);
                        break;
                    }
                }
            }
        }
        if representations.is_empty() && problem.is_none() {
            return None;
        }
    }

    if let Some(problem) = problem {
        let _ = runtime.ui.send(UiEvent::CaptureProblem(problem));
        return None;
    }
    if representations.is_empty() || !reader.still_current() {
        return None;
    }
    if aggregate > capture_budget(mode) {
        let _ = runtime
            .ui
            .send(UiEvent::CaptureProblem(CaptureProblem::TooLarge));
        return None;
    }

    Some(Capture {
        created_at: now_millis(),
        source_app,
        mode,
        representations,
    })
}

fn capture_job(
    runtime: &Runtime,
    count: i64,
    epoch: u64,
    source: Option<FrontmostApp>,
) -> Option<Capture> {
    let board = runtime.board();
    capture_from_board(runtime, &board, count, epoch, source)
}

/// Hands one capture to the serialized writer and waits for that write to
/// finish. The worker therefore holds at most one payload; the monitor keeps
/// only a replaceable metadata slot while the writer catches up. The wait never
/// holds the clipboard coordination lock and does not touch the history read
/// connections.
fn save_and_wait(
    writer: &Sender<WriterMsg>,
    capture: Capture,
    retention: Retention,
    expected_epoch: u64,
) {
    let (ack, done) = mpsc::channel();
    if writer
        .send(WriterMsg::Save {
            capture,
            retention,
            expected_epoch,
            ack,
        })
        .is_ok()
    {
        let _ = done.recv();
    }
}

/// User-initiated one-time authorization read. Runs on its own bounded thread,
/// never uses the capture worker, and never stores any pasteboard content.
pub fn request_authorization(runtime: Arc<Runtime>) {
    thread::Builder::new()
        .name("clipmini-authorization".into())
        .spawn(move || {
            let board = runtime.board();
            pasteboard::authorization_probe(&board);
            let access = pasteboard::access_behavior(&board);
            runtime
                .access
                .store(access.atomic_value(), Ordering::SeqCst);
            runtime.reset_clipboard_baseline_current();
            let _ = runtime.ui.send(UiEvent::AuthorizationFinished(access));
        })
        .expect("authorization probe thread");
}

pub fn slow_read_elapsed(runtime: &Runtime) -> Option<Duration> {
    if !runtime.capture_busy.load(Ordering::SeqCst) {
        return None;
    }
    let started = runtime.capture_started_ms.load(Ordering::SeqCst) as i64;
    let now = now_millis();
    let elapsed = now.saturating_sub(started);
    if elapsed <= 0 {
        return None;
    }
    let elapsed = Duration::from_millis(elapsed as u64);
    (elapsed >= SLOW_READ_THRESHOLD).then_some(elapsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipmini::is_plain_text_uti;

    #[test]
    fn explicit_resume_baseline_survives_monitor_gate_reopen() {
        assert!(baseline_on_gate_transition(false));
        assert!(!baseline_on_gate_transition(true));
    }

    #[test]
    fn stale_observation_never_replaces_pending_slot() {
        assert!(observation_current(3, 3, 7, 7, Some(41), 41));
        assert!(!observation_current(4, 3, 7, 7, Some(41), 41));
        assert!(!observation_current(3, 3, 8, 7, Some(41), 41));
        assert!(!observation_current(3, 3, 7, 7, Some(42), 41));
        assert!(!observation_current(3, 3, 7, 7, None, 41));
    }

    #[test]
    fn text_first_table_sources_request_only_text() {
        assert_eq!(
            decide_initial_plan(true, true, TableMode::TextFirst, 5_000),
            PlanKind::TableText
        );
        assert_eq!(
            decide_initial_plan(false, true, TableMode::TextFirst, 0),
            PlanKind::Skip
        );
        assert_eq!(
            decide_initial_plan(true, true, TableMode::RichText, 5_000),
            PlanKind::Standard
        );
    }

    #[test]
    fn large_non_table_text_is_text_only_regardless_of_format_availability() {
        let boundary = LARGE_TEXT_THRESHOLD_BYTES as usize;
        assert_eq!(
            decide_initial_plan(true, false, TableMode::TextFirst, boundary),
            PlanKind::Standard
        );
        assert_eq!(
            decide_initial_plan(true, false, TableMode::TextFirst, boundary + 1),
            PlanKind::TextOnly
        );
        assert_eq!(
            decide_initial_plan(true, true, TableMode::TextFirst, boundary + 1),
            PlanKind::TableText
        );
    }

    #[test]
    fn aggregate_budget_is_per_mode() {
        assert_eq!(
            capture_budget(SaveMode::Standard),
            MAX_STANDARD_CAPTURE_BYTES
        );
        assert_eq!(capture_budget(SaveMode::TextOnly), MAX_TEXT_CAPTURE_BYTES);
        assert_eq!(capture_budget(SaveMode::TableText), MAX_TEXT_CAPTURE_BYTES);
    }

    #[test]
    fn declared_plain_text_types_are_recognized() {
        let declared = vec!["public.html".to_owned(), UTI_UTF16_PLAIN_TEXT.to_owned()];
        assert_eq!(choose_text_uti(&declared), Some(UTI_UTF16_PLAIN_TEXT));
        let declared = vec![UTI_UTF8_PLAIN_TEXT.to_owned(), UTI_PLAIN_TEXT.to_owned()];
        assert_eq!(choose_text_uti(&declared), Some(UTI_UTF8_PLAIN_TEXT));
        let declared = vec![UTI_NS_STRING_PBOARD_TYPE.to_owned()];
        assert_eq!(choose_text_uti(&declared), Some(UTI_NS_STRING_PBOARD_TYPE));
        assert_eq!(choose_text_uti(&["public.png".to_owned()]), None);
        assert!(is_plain_text_uti(UTI_UTF16_EXTERNAL_PLAIN_TEXT));
    }

    #[test]
    fn standalone_images_prefer_png_without_reading_both() {
        let declared = vec![UTI_TIFF.to_owned(), UTI_PNG.to_owned()];
        assert_eq!(choose_image_uti(&declared), Some(UTI_PNG));
        assert_eq!(choose_image_uti(&[UTI_TIFF.to_owned()]), Some(UTI_TIFF));
        assert_eq!(choose_image_uti(&["public.jpeg".to_owned()]), None);
    }

    fn test_job(count: i64) -> CaptureJob {
        CaptureJob {
            count,
            epoch: 0,
            source: None,
        }
    }

    fn test_capture() -> Capture {
        Capture {
            created_at: 0,
            source_app: None,
            mode: SaveMode::Standard,
            representations: vec![Representation {
                uti: UTI_UTF8_PLAIN_TEXT.to_owned(),
                data: b"payload".to_vec(),
            }],
        }
    }

    #[test]
    fn writer_ack_bounds_the_worker_and_keeps_the_latest_metadata() {
        let queue = std::sync::Arc::new(CaptureQueue::new());
        queue.push(test_job(1));
        assert_eq!(queue.pop().expect("first job").count, 1);

        let (writer, writer_rx) = mpsc::channel::<WriterMsg>();
        let (received_tx, received_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let fake_writer = thread::spawn(move || {
            let message = writer_rx.recv().expect("one save");
            let ack = match message {
                WriterMsg::Save { ack, .. } => ack,
                _ => panic!("capture worker sent a non-save message"),
            };
            received_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            ack.send(()).unwrap();
            assert!(writer_rx.try_recv().is_err());
        });

        let worker_writer = writer.clone();
        let worker = thread::spawn(move || {
            save_and_wait(&worker_writer, test_capture(), Retention::default(), 0);
        });
        received_rx.recv().unwrap();
        assert!(!worker.is_finished());
        queue.push(test_job(2));
        queue.push(test_job(3));
        assert_eq!(queue.pop().expect("latest job").count, 3);
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        fake_writer.join().unwrap();
    }
}
