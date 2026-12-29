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

use clipmini::constants::LARGE_TEXT_THRESHOLD_BYTES;
use clipmini::{
    now_millis, Capture, Representation, SaveMode, UTI_HTML, UTI_NS_STRING_PBOARD_TYPE,
    UTI_PLAIN_TEXT, UTI_PNG, UTI_RTF, UTI_TIFF, UTI_UTF16_EXTERNAL_PLAIN_TEXT,
    UTI_UTF16_PLAIN_TEXT, UTI_UTF8_PLAIN_TEXT,
};
use objc2_app_kit::NSPasteboard;

use crate::app::{CoordInner, Runtime, WriterMsg};
use crate::config::{
    CaptureProblem, ClipboardAccess, FrontmostApp, Settings, TableMode, UiEvent, POLL_INTERVAL,
    SLOW_READ_THRESHOLD,
};
use crate::macos::{bridge, pasteboard, system};

pub(crate) const TYPED_TEXT_ORDER: &[&str] = &[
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

struct MonitorWake {
    pending: bool,
    explicit: bool,
}

pub(crate) struct CaptureQueue {
    pending: Mutex<Option<CaptureJob>>,
    ready: Condvar,
    monitor_wake: Mutex<MonitorWake>,
    monitor_changed: Condvar,
    stopped: AtomicBool,
}

impl CaptureQueue {
    pub(crate) fn new() -> Self {
        Self {
            pending: Mutex::new(None),
            ready: Condvar::new(),
            monitor_wake: Mutex::new(MonitorWake {
                pending: true,
                explicit: true,
            }),
            monitor_changed: Condvar::new(),
            stopped: AtomicBool::new(false),
        }
    }

    fn push(&self, job: CaptureJob) {
        if let Ok(mut slot) = self.pending.lock() {
            if self.stopped.load(Ordering::SeqCst) {
                return;
            }
            *slot = Some(job);
            self.ready.notify_one();
        }
    }

    pub(crate) fn stop(&self) {
        let mut slot = self.pending.lock().unwrap_or_else(|err| err.into_inner());
        self.stopped.store(true, Ordering::SeqCst);
        *slot = None;
        self.ready.notify_all();
        drop(slot);
        self.wake_monitor();
    }

    pub(crate) fn wake_monitor(&self) {
        let mut wake = self
            .monitor_wake
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        wake.pending = true;
        wake.explicit = true;
        self.monitor_changed.notify_one();
    }

    #[cfg(test)]
    fn wait_for_poll(&self, suspended: impl Fn() -> bool) -> bool {
        self.wait_for_poll_with_interval(POLL_INTERVAL, suspended)
            .is_some()
    }

    /// Returns `None` when stopped, `Some(true)` on explicit wakeup, and
    /// `Some(false)` when the polling interval elapsed.
    fn wait_for_poll_with_interval(
        &self,
        interval: Duration,
        suspended: impl Fn() -> bool,
    ) -> Option<bool> {
        // Latch notifications that arrive during an active poll. Only gates
        // with explicit wakeups can sleep indefinitely (secure input cannot).
        let mut wake = self
            .monitor_wake
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        while !self.stopped.load(Ordering::SeqCst) {
            if suspended() {
                wake = self
                    .monitor_changed
                    .wait(wake)
                    .unwrap_or_else(|err| err.into_inner());
            } else if wake.pending {
                let explicit = wake.explicit;
                wake.pending = false;
                wake.explicit = false;
                return Some(explicit);
            } else {
                let (guard, timeout) = self
                    .monitor_changed
                    .wait_timeout(wake, interval)
                    .unwrap_or_else(|err| err.into_inner());
                wake = guard;
                if timeout.timed_out() {
                    wake.pending = true;
                }
            }
        }
        None
    }

    fn observe(&self, coord: &mut CoordInner, own_pid: i32, job: CaptureJob) -> bool {
        if coord.last_seen == job.count {
            return false;
        }
        coord.last_seen = job.count;
        // Native text editors copy directly through AppKit, without a self_write count.
        if coord.self_write.take() == Some(job.count)
            || coord.nonactivating_panel_key
            || job.source.as_ref().is_some_and(|app| app.pid == own_pid)
        {
            return false;
        }
        if let Some(notify) = coord.skip_once.take() {
            let _ = notify.send(UiEvent::SkippedCopy);
            return true;
        }
        self.push(job);
        false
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
        crate::app::wake_ui(&self.runtime);
    }
}

/// Starts the monitor and single capture worker. Call once.
pub fn start(runtime: Arc<Runtime>) {
    spawn_monitor(Arc::clone(&runtime));
    spawn_worker(runtime);
}

pub fn observe_before_activation(runtime: &Arc<Runtime>, source: Option<FrontmostApp>) {
    let board = runtime.board();
    let mut coord = runtime.coord.lock();
    observe_current(runtime, &board, &mut coord, source);
}

// Floating editors can receive Cmd+C without NSWorkspace ever switching apps.
// Observe the last count on each side of the key-window transition, including
// a native copy immediately followed by a click back into the target app.
pub fn panel_key_changed(runtime: &Arc<Runtime>, key: bool) {
    let source = runtime.frontmost.read().ok().and_then(|slot| slot.clone());
    let board = runtime.board();
    let mut coord = runtime.coord.lock();
    observe_current(runtime, &board, &mut coord, source);
    coord.nonactivating_panel_key = key;
}

fn observe_current(
    runtime: &Arc<Runtime>,
    board: &NSPasteboard,
    coord: &mut CoordInner,
    source: Option<FrontmostApp>,
) {
    if !runtime.access().allows_automatic_capture()
        || !runtime.capture_gate_open_for(pasteboard::access_behavior(board))
        || system::secure_input_enabled()
    {
        return;
    }
    if let Some(count) = pasteboard::change_count(board) {
        let epoch = runtime.epoch.load(Ordering::SeqCst);
        if runtime.capture_queue.observe(
            coord,
            runtime.own_pid,
            CaptureJob {
                count,
                epoch,
                source,
            },
        ) {
            crate::app::wake_ui(runtime);
        }
    }
}

fn monitor_poll_interval(idle_ticks: u32, allows_capture: bool) -> Duration {
    if !allows_capture {
        Duration::from_millis(500)
    } else if idle_ticks < 20 {
        POLL_INTERVAL
    } else if idle_ticks < 50 {
        Duration::from_millis(200)
    } else {
        Duration::from_millis(500)
    }
}

fn spawn_monitor(runtime: Arc<Runtime>) {
    let mut last_baseline = runtime.coord.lock().baseline_generation;
    thread::Builder::new()
        .name("clipmini-clipboard-monitor".into())
        .spawn(move || {
            let board = bridge::pool(|| runtime.board());
            let mut last_access = ClipboardAccess::Unknown;
            let mut last_secure: Option<bool> = None;
            let mut last_allowed: Option<bool> = None;
            let mut idle_ticks: u32 = 0;
            while let Some(woken) = runtime.capture_queue.wait_for_poll_with_interval(
                monitor_poll_interval(idle_ticks, runtime.access().allows_automatic_capture()),
                || {
                    runtime.paused.load(Ordering::SeqCst)
                        || runtime.locked.load(Ordering::SeqCst)
                        || !runtime.session_active.load(Ordering::SeqCst)
                        || runtime.storage_failed.load(Ordering::SeqCst)
                },
            ) {
                let changed = bridge::pool(|| {
                    let access = pasteboard::access_behavior(&board);
                    let secure = system::secure_input_enabled();
                    let mut coord = runtime.coord.lock();
                    let Some(count) = pasteboard::change_count(&board) else {
                        return false;
                    };
                    let observed_epoch = runtime.epoch.load(Ordering::SeqCst);
                    let explicit_baseline = last_baseline != coord.baseline_generation;
                    last_baseline = coord.baseline_generation;
                    let first_tick = last_secure.is_none();
                    let access_changed = access != last_access;
                    let secure_changed = last_secure != Some(secure);
                    runtime.secure_input.store(secure, Ordering::SeqCst);
                    let allowed = runtime.capture_gate_open_for(access);
                    let gate_changed = last_allowed != Some(allowed);

                    if access_changed || secure_changed {
                        runtime
                            .access
                            .store(access.atomic_value(), Ordering::SeqCst);
                    }

                    if access_changed || secure_changed || gate_changed {
                        if baseline_on_gate_transition(
                            explicit_baseline,
                            access_changed,
                            secure_changed,
                        ) {
                            runtime.epoch.fetch_add(1, Ordering::SeqCst);
                            coord.last_seen = count;
                            coord.self_write = None;
                            coord.baseline_generation = coord.baseline_generation.wrapping_add(1);
                        }
                        last_access = access;
                        last_secure = Some(secure);
                        last_allowed = Some(allowed);
                        last_baseline = coord.baseline_generation;
                        if !first_tick && access_changed {
                            let _ = runtime.ui.send(UiEvent::PermissionChanged);
                            crate::app::wake_ui(&runtime);
                        }
                        if !first_tick && (access_changed || secure_changed) {
                            let _ = runtime.ui.send(UiEvent::SystemChanged);
                            crate::app::wake_ui(&runtime);
                        }
                    }

                    let transitioned =
                        access_changed || secure_changed || gate_changed || explicit_baseline;

                    if !allowed {
                        coord.last_seen = count;
                        coord.self_write = None;
                        return transitioned;
                    }

                    if count == coord.last_seen {
                        return transitioned;
                    }
                    let candidate_baseline = coord.baseline_generation;
                    drop(coord);

                    let source = runtime.frontmost.read().ok().and_then(|slot| slot.clone());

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
                        return true;
                    }
                    if runtime.capture_queue.observe(
                        &mut coord,
                        runtime.own_pid,
                        CaptureJob {
                            count,
                            epoch: observed_epoch,
                            source,
                        },
                    ) {
                        crate::app::wake_ui(&runtime);
                    }
                    true
                });
                if woken || changed {
                    idle_ticks = 0;
                } else {
                    idle_ticks = idle_ticks.saturating_add(1);
                }
            }
        })
        .expect("clipboard monitor thread");
}

fn baseline_on_gate_transition(
    explicit_baseline: bool,
    access_changed: bool,
    secure_changed: bool,
) -> bool {
    access_changed || secure_changed || !explicit_baseline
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

fn spawn_worker(runtime: Arc<Runtime>) {
    thread::Builder::new()
        .name("clipmini-capture".into())
        .spawn(move || {
            while let Some(job) = runtime.capture_queue.pop() {
                bridge::pool(|| {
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
                        return;
                    };
                    let Some(writer) = runtime.writer.get() else {
                        return;
                    };
                    save_and_wait(writer, capture, epoch);
                });
            }
        })
        .expect("capture worker thread");
}

fn capture_mode(table_source: bool, table_mode: TableMode, text_len: Option<usize>) -> SaveMode {
    let Some(text_len) = text_len else {
        return SaveMode::Standard;
    };
    if table_source {
        return match table_mode {
            TableMode::TextFirst => SaveMode::TableText,
            TableMode::RichText => SaveMode::Standard,
        };
    }
    if text_len > LARGE_TEXT_THRESHOLD_BYTES as usize {
        return SaveMode::TextOnly;
    }
    SaveMode::Standard
}

fn skip_item(
    settings: &Settings,
    types: &[String],
    read_extension: impl FnOnce() -> Option<String>,
) -> bool {
    pasteboard::has_sensitive_marker(types)
        || (!settings.excluded_file_types.is_empty()
            && types.iter().any(|uti| uti == pasteboard::FILE_URL_TYPE)
            && read_extension().is_some_and(|ext| settings.excludes_file_extension(&ext)))
}

struct CaptureTypes {
    text: Option<&'static str>,
    rich: Vec<&'static str>,
    image: Option<&'static str>,
}

impl CaptureTypes {
    fn select(types: &[String], settings: &Settings) -> Self {
        let allowed = |uti: &&str| {
            types.iter().any(|declared| declared == uti) && !settings.excludes_uti(uti)
        };
        Self {
            text: TYPED_TEXT_ORDER.iter().copied().find(allowed),
            rich: [UTI_RTF, UTI_HTML].into_iter().filter(allowed).collect(),
            image: [UTI_PNG, UTI_TIFF].into_iter().find(allowed),
        }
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
enum CaptureError {
    Skipped,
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

    fn read_from_item(
        &self,
        item: &pasteboard::CaptureItem,
        uti: &str,
        max_bytes: u64,
    ) -> Result<Representation, CaptureError> {
        self.read_with(uti, max_bytes, |u, limit| {
            pasteboard::read_type_bytes_from_item(item, u, limit)
        })
    }

    fn read_with(
        &self,
        uti: &str,
        max_bytes: u64,
        fetch: impl FnOnce(&str, u64) -> pasteboard::ReadBytes,
    ) -> Result<Representation, CaptureError> {
        if !self.still_current() {
            return Err(CaptureError::Skipped);
        }
        let read = fetch(uti, max_bytes);
        if !self.still_current() {
            return Err(CaptureError::Skipped);
        }
        match read {
            pasteboard::ReadBytes::Data(data) => Ok(Representation {
                uti: uti.to_owned(),
                data,
            }),
            pasteboard::ReadBytes::Missing => Err(CaptureError::Missing),
            pasteboard::ReadBytes::OverBudget => Err(CaptureError::OverBudget),
        }
    }
}

fn hint_bundle(hint: Option<&str>) -> Option<&str> {
    hint.filter(|value| looks_like_bundle_id(value))
}

fn source_excluded(
    settings: &Settings,
    source: Option<&FrontmostApp>,
    hint: Option<&str>,
    inferred: Option<&str>,
) -> bool {
    settings.excludes(source.and_then(|app| app.bundle_id.as_deref()))
        || settings.excludes(hint)
        || settings.excludes(inferred)
}

fn source_is_table(source: Option<&FrontmostApp>, hint: Option<&str>) -> bool {
    let frontmost = source.and_then(|app| app.bundle_id.as_deref());
    match (frontmost, hint) {
        (Some(frontmost), Some(hint)) if frontmost != hint => false,
        _ => Settings::is_table_source(frontmost.or(hint)),
    }
}

fn wps_table_source(types: &[String]) -> Option<&'static str> {
    const WPS_CELL_TYPES: [&str; 2] = [
        "com.trolltech.anymime.WPS Spreadsheets 6.0 Format",
        "com.trolltech.anymime.XML Spreadsheet",
    ];
    (types.iter().any(|uti| clipmini::is_plain_text_uti(uti))
        && WPS_CELL_TYPES
            .iter()
            .all(|marker| types.iter().any(|declared| declared == marker)))
    .then_some("com.kingsoft.wpsoffice.mac")
}

// prepareForNewContents advances changeCount before the producer publishes
// its first item. Retry only that empty interval, on the capture worker.
#[cfg(test)]
fn capture_metadata(
    expected_count: i64,
    mut read_current: impl FnMut() -> Option<pasteboard::BoardMeta>,
) -> Option<pasteboard::BoardMeta> {
    let mut meta = read_current()?;
    for delay in [5, 10, 20, 40] {
        if meta.item_count != 0 || meta.change_count != expected_count {
            break;
        }
        thread::sleep(Duration::from_millis(delay));
        meta = read_current()?;
    }
    (meta.change_count == expected_count && meta.item_count == 1).then_some(meta)
}

/// Reads one complete stage-one capture from `board` under the same policy as
/// the automatic worker.
///
/// The worker passes the general board. The isolated acceptance harness passes
/// a unique named board; the board's real access behavior and the same epoch,
/// settings, exclusion and completeness checks still apply. This performs no
/// storage and never writes the board.
pub fn capture_from_board(
    runtime: &Arc<Runtime>,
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
        if settings.excludes(source.bundle_id.as_deref()) {
            return None;
        }
    }

    let Some((meta, Some(item))) = ({
        let initial = if reader.still_current() {
            pasteboard::read_meta_for_capture(board)
        } else {
            None
        };
        if let Some((mut meta, mut item)) = initial {
            let mut valid = true;
            for delay in [5, 10, 20, 40] {
                if meta.item_count != 0 || meta.change_count != job.count {
                    break;
                }
                thread::sleep(Duration::from_millis(delay));
                if !reader.still_current() {
                    valid = false;
                    break;
                }
                let Some(next) = pasteboard::read_meta_for_capture(board) else {
                    valid = false;
                    break;
                };
                meta = next.0;
                item = next.1;
            }
            if valid && meta.change_count == job.count && meta.item_count == 1 {
                Some((meta, item))
            } else {
                None
            }
        } else {
            None
        }
    }) else {
        return None;
    };
    if !reader.still_current() {
        return None;
    }
    if skip_item(&settings, &meta.types, || {
        pasteboard::read_file_extension_from_item(&item)
    }) || !reader.still_current()
    {
        return None;
    }

    let source_hint = if meta
        .types
        .iter()
        .any(|uti| uti == pasteboard::SOURCE_HINT_TYPE)
    {
        let hint = pasteboard::read_source_hint_from_item(&item);
        if !reader.still_current() {
            return None;
        }
        hint
    } else {
        None
    };
    let hint = hint_bundle(source_hint.as_deref());
    let problem = match capture_from_types(
        &settings,
        job.source.as_ref(),
        hint,
        &meta.types,
        |uti, limit| reader.read_from_item(&item, uti, limit),
    ) {
        Ok(capture) => return Some(capture),
        Err(CaptureError::Skipped) => return None,
        Err(CaptureError::Missing) => CaptureProblem::ReadFailed,
        Err(CaptureError::OverBudget) => CaptureProblem::TooLarge,
    };
    let _ = runtime.ui.send(UiEvent::CaptureProblem(problem));
    crate::app::wake_ui(runtime);
    None
}

fn is_http_url_chars(mut chars: impl Iterator<Item = char>) -> bool {
    let mut first = None;
    for ch in &mut chars {
        if !ch.is_whitespace() {
            first = Some(ch);
            break;
        }
    }
    let Some(first) = first else {
        return true;
    };
    // Match "http://" or "https://" case-insensitively without buffering the input.
    let mut scheme = [0u8; 5];
    let mut len = 0usize;
    let mut pending = Some(first);
    while len < 5 {
        let Some(ch) = pending.take().or_else(|| chars.next()) else {
            return false;
        };
        if !ch.is_ascii() {
            return false;
        }
        let byte = (ch as u8).to_ascii_lowercase();
        if byte == b':' {
            break;
        }
        scheme[len] = byte;
        len += 1;
    }
    let valid_scheme = &scheme[..len] == b"http" || &scheme[..len] == b"https";
    if !valid_scheme {
        return false;
    }
    // If we stopped at index 5 without seeing ':', consume ':'.
    if len == 5 && chars.next() != Some(':') {
        return false;
    }
    if chars.next() != Some('/') || chars.next() != Some('/') {
        return false;
    }
    let Some(host_start) = chars.next() else {
        return false;
    };
    if matches!(host_start, '/' | '?' | '#')
        || host_start.is_whitespace()
        || host_start.is_control()
    {
        return false;
    }
    let mut trailing_ws = false;
    for ch in chars {
        if ch.is_whitespace() {
            trailing_ws = true;
        } else if trailing_ws || ch.is_control() {
            return false;
        }
    }
    true
}

fn utf16_iter<'a>(data: &'a [u8], default_big_endian: bool) -> impl Iterator<Item = char> + 'a {
    let (body, big_endian) = if let Some(rest) = data.strip_prefix(&[0xFE, 0xFF]) {
        (rest, true)
    } else if let Some(rest) = data.strip_prefix(&[0xFF, 0xFE]) {
        (rest, false)
    } else {
        (data, default_big_endian)
    };
    let units = body.chunks_exact(2).map(move |pair| {
        if big_endian {
            u16::from_be_bytes([pair[0], pair[1]])
        } else {
            u16::from_le_bytes([pair[0], pair[1]])
        }
    });
    char::decode_utf16(units)
        .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
        .chain((!body.len().is_multiple_of(2)).then_some(char::REPLACEMENT_CHARACTER))
}

fn image_copy_text(text: &Representation) -> bool {
    match text.uti.as_str() {
        UTI_UTF16_PLAIN_TEXT => is_http_url_chars(utf16_iter(
            &text.data,
            cfg!(target_endian = "big"),
        )),
        UTI_UTF16_EXTERNAL_PLAIN_TEXT => is_http_url_chars(utf16_iter(&text.data, true)),
        _ => {
            let Ok(value) = std::str::from_utf8(&text.data) else {
                return false;
            };
            let value = value.trim_start_matches('\u{feff}');
            is_http_url_chars(value.chars())
        }
    }
}

fn capture_from_types(
    settings: &Settings,
    source: Option<&FrontmostApp>,
    hint: Option<&str>,
    types: &[String],
    mut read: impl FnMut(&str, u64) -> Result<Representation, CaptureError>,
) -> Result<Capture, CaptureError> {
    // Source exclusions use the original declarations, even when text is filtered.
    let wps_source = wps_table_source(types);
    if source_excluded(settings, source, hint, wps_source) {
        return Err(CaptureError::Skipped);
    }
    let source_app = wps_source
        .or_else(|| source.and_then(|app| app.bundle_id.as_deref()))
        .or(hint)
        .map(str::to_owned);
    let table_source = wps_source.is_some() || source_is_table(source, hint);

    let CaptureTypes {
        text: text_uti,
        rich: rich_utis,
        image: image_uti,
    } = CaptureTypes::select(types, settings);
    if text_uti.is_none() && rich_utis.is_empty() && image_uti.is_none() {
        // Unsupported stage-one content is skipped without touching history
        // or the clipboard.
        return Err(CaptureError::Skipped);
    }

    let budget = settings.max_entry_bytes();
    let mut representations = Vec::new();
    let text_len = if let Some(uti) = text_uti {
        let text = read(uti, budget)?;
        let len = text.data.len();
        representations.push(text);
        Some(len)
    } else {
        None
    };
    let mut mode = capture_mode(table_source, settings.table_mode, text_len);
    if mode == SaveMode::Standard {
        // Browser image copies can advertise HTML and a URL. Office often
        // supplies the same image flavors as a snapshot of the text selection.
        let office = table_source
            || matches!(
                source_app.as_deref(),
                Some("com.microsoft.Word" | "com.apple.iWork.Pages" | "com.kingsoft.wpsoffice.mac")
            );
        let image = image_uti.filter(|_| {
            (text_uti.is_none() && rich_utis.is_empty())
                || (!office
                    && !rich_utis.contains(&UTI_RTF)
                    && representations.first().is_none_or(image_copy_text))
        });
        if let Some(uti) = image {
            representations.clear();
            representations.push(read(uti, budget)?);
        } else {
            let mut remaining = budget.saturating_sub(text_len.unwrap_or_default() as u64);
            for uti in rich_utis {
                match read(uti, remaining) {
                    Ok(representation) => {
                        remaining = remaining.saturating_sub(representation.data.len() as u64);
                        representations.push(representation);
                    }
                    Err(CaptureError::Missing) if text_uti.is_some() => {
                        representations.truncate(1);
                        mode = SaveMode::TextOnly;
                        break;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }

    Ok(Capture {
        created_at: now_millis(),
        source_app,
        mode,
        representations,
    })
}

fn capture_job(
    runtime: &Arc<Runtime>,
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
fn save_and_wait(writer: &Sender<WriterMsg>, capture: Capture, expected_epoch: u64) {
    let (ack, done) = mpsc::channel();
    if writer
        .send(WriterMsg::Save {
            capture,
            expected_epoch,
            ack,
        })
        .is_ok()
    {
        let _ = done.recv();
    }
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
    use crate::config::parse_excluded_file_types;
    use clipmini::constants::MIB;
    use clipmini::is_plain_text_uti;

    #[test]
    fn explicit_resume_baseline_survives_monitor_gate_reopen() {
        assert!(baseline_on_gate_transition(false, false, false));
        assert!(!baseline_on_gate_transition(true, false, false));
        assert!(baseline_on_gate_transition(true, true, false));
        assert!(baseline_on_gate_transition(true, false, true));
    }

    #[test]
    fn empty_board_can_fill_without_advancing_the_change_count() {
        let meta = |change_count, item_count| pasteboard::BoardMeta {
            change_count,
            item_count,
            types: Vec::new(),
        };
        for (next, accepted) in [
            (Some(meta(8, 1)), true),
            (Some(meta(9, 1)), false),
            (Some(meta(8, 2)), false),
            (None, false),
        ] {
            let mut reads = [Some(meta(8, 0)), next].into_iter();
            let result = capture_metadata(8, || reads.next().unwrap());
            assert_eq!(result.is_some(), accepted);
            assert_eq!(reads.len(), 0);
        }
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
    fn text_first_tables_keep_standalone_formats_when_text_is_absent() {
        assert_eq!(
            capture_mode(true, TableMode::TextFirst, Some(5_000)),
            SaveMode::TableText
        );
        assert_eq!(
            capture_mode(true, TableMode::TextFirst, None),
            SaveMode::Standard
        );
        assert_eq!(
            capture_mode(true, TableMode::RichText, Some(5_000)),
            SaveMode::Standard
        );
    }

    #[test]
    fn large_non_table_text_is_text_only_regardless_of_format_availability() {
        let boundary = LARGE_TEXT_THRESHOLD_BYTES as usize;
        assert_eq!(
            capture_mode(false, TableMode::TextFirst, Some(boundary)),
            SaveMode::Standard
        );
        assert_eq!(
            capture_mode(false, TableMode::TextFirst, Some(boundary + 1)),
            SaveMode::TextOnly
        );
        assert_eq!(
            capture_mode(true, TableMode::TextFirst, Some(boundary + 1)),
            SaveMode::TableText
        );
    }

    #[test]
    fn declared_plain_text_types_are_recognized() {
        let declared = vec!["public.html".to_owned(), UTI_UTF16_PLAIN_TEXT.to_owned()];
        assert_eq!(
            CaptureTypes::select(&declared, &Settings::default()).text,
            Some(UTI_UTF16_PLAIN_TEXT)
        );
        let declared = vec![UTI_UTF8_PLAIN_TEXT.to_owned(), UTI_PLAIN_TEXT.to_owned()];
        assert_eq!(
            CaptureTypes::select(&declared, &Settings::default()).text,
            Some(UTI_UTF8_PLAIN_TEXT)
        );
        let declared = vec![UTI_NS_STRING_PBOARD_TYPE.to_owned()];
        assert_eq!(
            CaptureTypes::select(&declared, &Settings::default()).text,
            Some(UTI_NS_STRING_PBOARD_TYPE)
        );
        assert_eq!(
            CaptureTypes::select(&["public.png".to_owned()], &Settings::default()).text,
            None
        );
        assert!(is_plain_text_uti(UTI_UTF16_EXTERNAL_PLAIN_TEXT));
    }

    #[test]
    fn standalone_images_prefer_png_without_reading_both() {
        let declared = vec![UTI_TIFF.to_owned(), UTI_PNG.to_owned()];
        assert_eq!(
            CaptureTypes::select(&declared, &Settings::default()).image,
            Some(UTI_PNG)
        );
        assert_eq!(
            CaptureTypes::select(&[UTI_TIFF.to_owned()], &Settings::default()).image,
            Some(UTI_TIFF)
        );
        assert_eq!(
            CaptureTypes::select(&["public.jpeg".to_owned()], &Settings::default()).image,
            None
        );
    }

    fn read_fixture(uti: &str, bytes: &[u8]) -> Representation {
        Representation {
            uti: uti.into(),
            data: bytes.to_vec(),
        }
    }

    #[test]
    fn custom_budget_applies_to_text_tables_and_images_before_copying_bytes() {
        for (uti, source, table_mode, expected) in [
            (
                UTI_UTF8_PLAIN_TEXT,
                None,
                TableMode::TextFirst,
                SaveMode::TextOnly,
            ),
            (
                UTI_UTF8_PLAIN_TEXT,
                Some("com.microsoft.Excel"),
                TableMode::TextFirst,
                SaveMode::TableText,
            ),
            (
                UTI_UTF8_PLAIN_TEXT,
                Some("com.microsoft.Excel"),
                TableMode::RichText,
                SaveMode::Standard,
            ),
            (UTI_PNG, None, TableMode::TextFirst, SaveMode::Standard),
        ] {
            for (max_entry_mib, size) in [(0, 65 * MIB), (1, 2 * MIB), (128, 65 * MIB)] {
                let settings = Settings {
                    max_entry_mib,
                    table_mode,
                    ..Settings::default()
                };
                let expected_budget = if max_entry_mib == 0 {
                    u64::MAX
                } else {
                    u64::from(max_entry_mib) * MIB
                };
                let result =
                    capture_from_types(&settings, None, source, &[uti.into()], |kind, budget| {
                        assert_eq!(kind, uti);
                        assert_eq!(budget, expected_budget);
                        if size > budget {
                            return Err(CaptureError::OverBudget);
                        }
                        Ok(Representation {
                            uti: kind.to_owned(),
                            data: vec![0; size as usize],
                        })
                    });
                if max_entry_mib == 1 {
                    assert_eq!(result.err(), Some(CaptureError::OverBudget));
                } else {
                    let capture = result.unwrap();
                    assert_eq!(capture.mode, expected);
                    assert_eq!(capture.representations[0].data.len(), size as usize);
                }
            }
        }
    }

    #[test]
    fn rich_formats_share_the_item_budget_and_large_text_stops_early() {
        let settings = Settings {
            max_entry_mib: 1,
            ..Settings::default()
        };
        let types = [UTI_UTF8_PLAIN_TEXT, UTI_RTF, UTI_HTML].map(str::to_owned);
        for extra in [0, 1] {
            let result = capture_from_types(&settings, None, None, &types, |uti, remaining| {
                let length = match uti {
                    UTI_UTF8_PLAIN_TEXT => LARGE_TEXT_THRESHOLD_BYTES,
                    UTI_RTF => MIB / 2,
                    UTI_HTML => {
                        assert_eq!(remaining, MIB / 4);
                        MIB / 4 + extra
                    }
                    _ => unreachable!(),
                };
                if length > remaining {
                    return Err(CaptureError::OverBudget);
                }
                Ok(Representation {
                    uti: uti.into(),
                    data: vec![0; length as usize],
                })
            });
            if extra == 0 {
                assert_eq!(result.unwrap().representations.len(), 3);
            } else {
                assert_eq!(result.err(), Some(CaptureError::OverBudget));
            }
        }
        let capture = capture_from_types(&settings, None, None, &types, |uti, budget| {
            assert_eq!(uti, UTI_UTF8_PLAIN_TEXT);
            assert_eq!(budget, MIB);
            Ok(Representation {
                uti: uti.into(),
                data: vec![0; MIB as usize],
            })
        })
        .unwrap();
        assert_eq!(capture.mode, SaveMode::TextOnly);
    }

    #[test]
    fn excluded_file_urls_skip_all_formats_and_only_read_relevant_metadata() {
        let settings = Settings {
            excluded_file_types: parse_excluded_file_types(".pdf"),
            ..Settings::default()
        };
        let file = [pasteboard::FILE_URL_TYPE, UTI_UTF8_PLAIN_TEXT, UTI_PNG].map(str::to_owned);
        assert!(skip_item(&settings, &file, || Some("PDF".into())));
        assert!(!skip_item(&settings, &file, || Some("txt".into())));
        assert!(!skip_item(&settings, &file, || None));
        assert!(!skip_item(&Settings::default(), &file, || panic!(
            "empty exclusions"
        )));
        assert!(!skip_item(&settings, &file[1..], || panic!("no file URL")));
        let sensitive =
            [pasteboard::FILE_URL_TYPE, pasteboard::SENSITIVE_TYPES[0]].map(str::to_owned);
        assert!(skip_item(&settings, &sensitive, || panic!(
            "sensitive item"
        )));
    }

    #[test]
    fn excluded_representations_are_never_requested() {
        for (excluded, declared, kept) in [
            ("png", vec![UTI_PNG], vec![]),
            ("pdf", vec!["com.adobe.pdf"], vec![]),
            ("png", vec![UTI_PNG, UTI_TIFF], vec![UTI_TIFF]),
            (
                "html",
                vec![UTI_UTF8_PLAIN_TEXT, UTI_HTML],
                vec![UTI_UTF8_PLAIN_TEXT],
            ),
            ("rtf", vec![UTI_RTF, UTI_HTML], vec![UTI_HTML]),
            ("txt", vec![UTI_UTF8_PLAIN_TEXT, UTI_RTF], vec![UTI_RTF]),
            (
                "public.utf8-plain-text",
                vec![UTI_UTF8_PLAIN_TEXT, UTI_PLAIN_TEXT],
                vec![UTI_PLAIN_TEXT],
            ),
            (
                "txt，html;rtf",
                vec![UTI_UTF8_PLAIN_TEXT, UTI_RTF, UTI_HTML],
                vec![],
            ),
        ] {
            let settings = Settings {
                excluded_file_types: parse_excluded_file_types(excluded),
                ..Settings::default()
            };
            let types: Vec<_> = declared.into_iter().map(str::to_owned).collect();
            let result = capture_from_types(&settings, None, None, &types, |uti, _| {
                assert!(kept.contains(&uti), "unexpected read of {uti}");
                Ok(read_fixture(uti, b"body"))
            });
            if kept.is_empty() {
                assert_eq!(result.err(), Some(CaptureError::Skipped));
            } else {
                let capture = result.unwrap();
                assert_eq!(
                    capture
                        .representations
                        .iter()
                        .map(|rep| rep.uti.as_str())
                        .collect::<Vec<_>>(),
                    kept
                );
            }
        }
    }

    #[test]
    fn browser_copy_image_skips_html_and_keeps_the_image_budget() {
        for (image, text, html) in [
            (UTI_PNG, None, true),
            (UTI_TIFF, Some(" https://example.org/image?a=1 "), true),
            (UTI_PNG, Some("http://example.org/img"), false),
            (UTI_TIFF, Some(" \t\n"), true),
        ] {
            let mut types = vec![image.to_owned()];
            if html {
                types.push(UTI_HTML.into());
            }
            if text.is_some() {
                types.push(UTI_UTF8_PLAIN_TEXT.into());
            }
            let capture = capture_from_types(
                &Settings::default(),
                None,
                Some("com.apple.Safari"),
                &types,
                |uti, budget| {
                    if uti == UTI_UTF8_PLAIN_TEXT {
                        return Ok(read_fixture(uti, text.unwrap().as_bytes()));
                    }
                    assert_eq!(uti, image);
                    assert_eq!(budget, 64 * MIB);
                    Ok(read_fixture(uti, b"bitmap"))
                },
            )
            .unwrap();
            assert_eq!(capture.mode, SaveMode::Standard);
            assert_eq!(capture.representations.len(), 1);
            assert_eq!(capture.representations[0].uti, image);
        }
    }

    #[test]
    fn image_copy_requires_empty_text_or_one_http_url() {
        for text in [
            "https://example.com caption",
            "https://",
            "https:///a",
            "ftp://host",
            "a\tb",
        ] {
            assert!(!image_copy_text(&read_fixture(
                UTI_UTF8_PLAIN_TEXT,
                text.as_bytes()
            )));
        }
        let url: Vec<_> = "https://example.org"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        assert!(image_copy_text(&read_fixture(
            UTI_UTF16_EXTERNAL_PLAIN_TEXT,
            &url
        )));
    }

    #[test]
    fn rich_text_and_office_snapshots_do_not_become_images() {
        for (source, rich, text) in [
            (Some("com.microsoft.Word"), UTI_RTF, "paragraph"),
            (
                Some("com.apple.iWork.Pages"),
                UTI_HTML,
                "https://example.org",
            ),
            (Some("com.microsoft.Excel"), UTI_HTML, "https://example.org"),
            (None, UTI_RTF, "https://example.org"),
            (None, UTI_HTML, "article text"),
        ] {
            let types = [UTI_UTF8_PLAIN_TEXT, rich, UTI_PNG].map(str::to_owned);
            let settings = Settings {
                table_mode: TableMode::RichText,
                ..Settings::default()
            };
            let capture = capture_from_types(&settings, None, source, &types, |uti, _| {
                assert_ne!(uti, UTI_PNG);
                Ok(read_fixture(uti, text.as_bytes()))
            })
            .unwrap();
            assert_eq!(capture.representations.len(), 2);
            assert_eq!(capture.representations[1].uti, rich);
        }
    }

    #[test]
    fn only_missing_rich_data_after_plain_text_allows_fallback() {
        let types = [UTI_UTF8_PLAIN_TEXT, UTI_RTF, UTI_HTML].map(str::to_owned);
        for missing in [UTI_RTF, UTI_HTML] {
            let capture = capture_from_types(&Settings::default(), None, None, &types, |uti, _| {
                if uti == missing {
                    return Err(CaptureError::Missing);
                }
                Ok(read_fixture(uti, b"body"))
            })
            .unwrap();
            assert_eq!(capture.mode, SaveMode::TextOnly);
            assert_eq!(capture.representations.len(), 1);
            assert_eq!(capture.representations[0].uti, UTI_UTF8_PLAIN_TEXT);
            assert_eq!(capture.representations[0].data, b"body");
        }
        for error in [CaptureError::Skipped, CaptureError::OverBudget] {
            let result = capture_from_types(&Settings::default(), None, None, &types, |uti, _| {
                if uti == UTI_UTF8_PLAIN_TEXT {
                    return Ok(read_fixture(uti, b"body"));
                }
                Err(error)
            });
            assert_eq!(result.err(), Some(error));
        }
        for declared in [&types[..], &types[1..]] {
            let result = capture_from_types(&Settings::default(), None, None, declared, |_, _| {
                Err(CaptureError::Missing)
            });
            assert_eq!(result.err(), Some(CaptureError::Missing));
        }
    }

    #[test]
    fn unknown_or_conflicting_source_metadata_uses_general_capture() {
        let wps_id = "com.kingsoft.wpsoffice.mac";
        let excel_id = crate::config::TABLE_APP_BUNDLE_IDS[0];
        let numbers_id = crate::config::TABLE_APP_BUNDLE_IDS[1];
        let wps = FrontmostApp {
            pid: 1,
            bundle_id: Some(wps_id.to_owned()),
            name: Some("WPS Spreadsheets".to_owned()),
        };
        let excel = FrontmostApp {
            pid: 2,
            bundle_id: Some(excel_id.to_owned()),
            name: None,
        };
        let browser_id = "com.apple.Safari";
        let browser = FrontmostApp {
            pid: 3,
            bundle_id: Some(browser_id.to_owned()),
            name: None,
        };
        for (source, hint) in [
            (None, None),
            (Some(&wps), None),
            (Some(&wps), Some(wps_id)),
            (None, Some(wps_id)),
            (Some(&wps), Some(excel_id)),
            (Some(&excel), Some(wps_id)),
            (Some(&browser), Some(excel_id)),
            (Some(&excel), Some(browser_id)),
            (Some(&excel), Some(numbers_id)),
        ] {
            let table_source = source_is_table(source, hint);
            assert!(!table_source);
            assert_eq!(
                capture_mode(table_source, TableMode::TextFirst, Some("A\tB\n1\t2".len())),
                SaveMode::Standard
            );
            assert_eq!(
                capture_mode(
                    table_source,
                    TableMode::RichText,
                    Some(LARGE_TEXT_THRESHOLD_BYTES as usize + 1)
                ),
                SaveMode::TextOnly
            );
        }
        assert!(source_is_table(Some(&excel), None));
        assert!(source_is_table(Some(&excel), Some(excel_id)));
        assert!(source_is_table(None, Some(numbers_id)));
    }

    #[test]
    fn recorded_wps_declarations_use_existing_modes_and_exclusion() {
        let codex = FrontmostApp {
            pid: 1,
            bundle_id: Some("com.openai.codex".to_owned()),
            name: Some("Codex".to_owned()),
        };
        let declared = [
            "com.trolltech.anymime.WPS Spreadsheets 6.0 Format",
            "com.trolltech.anymime.XML Spreadsheet",
            UTI_PNG,
            "public.jpeg",
            UTI_HTML,
            UTI_UTF8_PLAIN_TEXT,
        ]
        .map(str::to_owned);
        let mut settings = Settings::default();
        for (table_mode, expected_mode, text_budget, expected_formats) in [
            (
                TableMode::TextFirst,
                SaveMode::TableText,
                64 * MIB,
                &[UTI_UTF8_PLAIN_TEXT][..],
            ),
            (
                TableMode::RichText,
                SaveMode::Standard,
                64 * MIB,
                &[UTI_UTF8_PLAIN_TEXT, UTI_HTML][..],
            ),
        ] {
            settings.table_mode = table_mode;
            let capture =
                capture_from_types(&settings, Some(&codex), None, &declared, |uti, limit| {
                    let length = match uti {
                        UTI_UTF8_PLAIN_TEXT => {
                            assert_eq!(limit, text_budget);
                            64
                        }
                        UTI_HTML => {
                            assert_eq!(limit, 64 * MIB - 64);
                            2_030
                        }
                        _ => panic!("unexpected read of {uti}"),
                    };
                    Ok(Representation {
                        uti: uti.to_owned(),
                        data: vec![b'x'; length],
                    })
                })
                .unwrap();
            assert_eq!(capture.mode, expected_mode);
            assert_eq!(
                capture.source_app.as_deref(),
                Some("com.kingsoft.wpsoffice.mac")
            );
            assert_eq!(
                capture
                    .representations
                    .iter()
                    .map(|rep| rep.uti.as_str())
                    .collect::<Vec<_>>(),
                expected_formats
            );
        }

        settings
            .excluded_apps
            .push("com.kingsoft.wpsoffice.mac".to_owned());
        assert!(
            capture_from_types(&settings, Some(&codex), None, &declared, |_, _| {
                panic!("excluded WPS source should be rejected before reading formats")
            })
            .is_err()
        );
    }

    #[test]
    fn wps_requires_both_cell_declarations_and_supported_text() {
        let private_format = "com.trolltech.anymime.WPS Spreadsheets 6.0 Format";
        let xml_format = "com.trolltech.anymime.XML Spreadsheet";
        let settings = Settings::default();
        for (formats, expected_uti) in [
            (
                [private_format, UTI_UTF8_PLAIN_TEXT, "public.jpeg"],
                UTI_UTF8_PLAIN_TEXT,
            ),
            (
                [xml_format, UTI_UTF8_PLAIN_TEXT, "public.jpeg"],
                UTI_UTF8_PLAIN_TEXT,
            ),
            ([private_format, xml_format, UTI_PNG], UTI_PNG),
            ([private_format, xml_format, UTI_RTF], UTI_RTF),
        ] {
            let mut reads = 0;
            let capture = capture_from_types(
                &settings,
                None,
                None,
                &formats.map(str::to_owned),
                |uti, _| {
                    reads += 1;
                    assert_eq!(uti, expected_uti);
                    Ok(Representation {
                        uti: uti.to_owned(),
                        data: b"A\tB\n1\t2".to_vec(),
                    })
                },
            )
            .unwrap();
            assert_eq!(reads, 1);
            assert_eq!(capture.mode, SaveMode::Standard);
            assert_eq!(capture.source_app, None);
        }
    }

    #[test]
    fn wps_unconfirmed_types_use_standard_text_rich_and_image_selection() {
        let wps_id = "com.kingsoft.wpsoffice.mac";
        let table_source = source_is_table(None, Some(wps_id));
        let declared = [
            UTI_UTF8_PLAIN_TEXT,
            UTI_RTF,
            UTI_HTML,
            "org.openwpsformat.spreadsheetml.sheet",
            "org.openwpsformats.spreadsheetml.template",
        ]
        .map(str::to_owned);
        let selected = CaptureTypes::select(&declared, &Settings::default());
        assert_eq!(selected.text, Some(UTI_UTF8_PLAIN_TEXT));
        assert_eq!(selected.rich, [UTI_RTF, UTI_HTML]);
        assert_eq!(
            capture_mode(
                table_source,
                TableMode::TextFirst,
                selected.text.map(|_| 10)
            ),
            SaveMode::Standard
        );

        let declared = [UTI_PNG, "org.opendpsformats.presentation"].map(str::to_owned);
        let selected = CaptureTypes::select(&declared, &Settings::default());
        assert_eq!(selected.text, None);
        assert!(selected.rich.is_empty());
        assert_eq!(selected.image, Some(UTI_PNG));
        assert_eq!(
            capture_mode(table_source, TableMode::TextFirst, None),
            SaveMode::Standard
        );
    }

    fn test_job(count: i64) -> CaptureJob {
        CaptureJob {
            count,
            epoch: 0,
            source: None,
        }
    }

    #[test]
    fn suspended_monitor_wakes_on_resume_and_stop_releases_both_waiters() {
        let queue = CaptureQueue::new();
        let suspended = AtomicBool::new(true);
        let (tx, rx) = mpsc::channel();
        thread::scope(|scope| {
            let monitor = scope.spawn(|| {
                assert!(queue.wait_for_poll(|| {
                    let paused = suspended.load(Ordering::SeqCst);
                    tx.send(paused).unwrap();
                    paused
                }));
                queue.wait_for_poll(|| {
                    tx.send(true).unwrap();
                    true
                })
            });
            let worker = scope.spawn(|| queue.pop());
            assert!(rx.recv().unwrap());
            assert!(matches!(
                rx.recv_timeout(POLL_INTERVAL * 2),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            suspended.store(false, Ordering::SeqCst);
            queue.wake_monitor();
            assert!(!rx.recv().unwrap());
            assert!(rx.recv().unwrap());
            queue.stop();
            assert!(!monitor.join().unwrap());
            assert!(worker.join().unwrap().is_none());
        });
        queue.stop();
        queue.push(test_job(1));
        assert!(queue.pending.lock().unwrap().is_none());
    }

    #[test]
    fn native_editor_changes_preserve_skip_for_the_next_external_copy() {
        let queue = CaptureQueue::new();
        let (notify, skipped) = mpsc::channel();
        let mut coord = CoordInner {
            last_seen: 0,
            nonactivating_panel_key: false,
            self_write: None,
            skip_once: Some(notify),
            baseline_generation: 0,
        };
        for count in [1, 2] {
            let mut job = test_job(count);
            job.source = Some(FrontmostApp {
                pid: 42,
                bundle_id: None,
                name: None,
            });
            queue.observe(&mut coord, 42, job);
            queue.observe(&mut coord, 42, test_job(count));
            assert!(coord.skip_once.is_some());
            assert_eq!(coord.last_seen, count);
        }
        coord.nonactivating_panel_key = true;
        let mut external = test_job(3);
        external.source = Some(FrontmostApp {
            pid: 7,
            bundle_id: None,
            name: None,
        });
        queue.observe(&mut coord, 42, external.clone());
        assert!(coord.skip_once.is_some());
        coord.nonactivating_panel_key = false;
        queue.observe(&mut coord, 42, external.clone());
        assert!(coord.skip_once.is_some());
        external.count += 1;
        queue.observe(&mut coord, 42, external);
        assert!(matches!(skipped.try_recv(), Ok(UiEvent::SkippedCopy)));
        assert!(coord.skip_once.is_none());
        assert!(queue.pending.lock().unwrap().is_none());
    }

    #[test]
    fn panel_and_monitor_keep_the_first_source_for_each_change() {
        let queue = CaptureQueue::new();
        let mut coord = CoordInner {
            last_seen: 0,
            nonactivating_panel_key: false,
            self_write: None,
            skip_once: None,
            baseline_generation: 0,
        };
        let external = FrontmostApp {
            pid: 1,
            bundle_id: Some(crate::config::TABLE_APP_BUNDLE_IDS[0].into()),
            name: None,
        };
        let mut job = test_job(1);
        job.source = Some(external.clone());
        queue.observe(&mut coord, 42, job);
        queue.observe(&mut coord, 42, test_job(1));
        assert_eq!(
            queue.pending.lock().unwrap().take().unwrap().source,
            Some(external)
        );

        let (notify, skipped) = mpsc::channel();
        coord.skip_once = Some(notify);
        coord.self_write = Some(2);
        queue.observe(&mut coord, 42, test_job(2));
        queue.observe(&mut coord, 42, test_job(2));
        assert!(queue.pending.lock().unwrap().is_none());
        assert!(coord.skip_once.is_some());
        assert!(matches!(skipped.try_recv(), Err(mpsc::TryRecvError::Empty)));

        queue.observe(&mut coord, 42, test_job(3));
        queue.observe(&mut coord, 42, test_job(3));
        assert!(queue.pending.lock().unwrap().is_none());
        assert!(coord.skip_once.is_none());
        assert!(matches!(skipped.try_recv(), Ok(UiEvent::SkippedCopy)));

        queue.observe(&mut coord, 42, test_job(4));
        assert_eq!(queue.pending.lock().unwrap().take().unwrap().count, 4);
        assert!(skipped.try_iter().next().is_none());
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
            save_and_wait(&worker_writer, test_capture(), 0);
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
