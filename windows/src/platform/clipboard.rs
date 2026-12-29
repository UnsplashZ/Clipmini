//! Win32 clipboard capture and replay.

use std::borrow::Cow;
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, mpsc};
use std::time::Duration;

use clipmini::{
    Capture, Representation, SaveMode, UTI_PNG, UTI_RTF, UTI_UTF16_PLAIN_TEXT, UTI_WINDOWS_CF_HTML,
    now_millis,
};
use sha2::{Digest, Sha256};
use windows::Win32::Foundation::{
    ERROR_SUCCESS, GetLastError, HANDLE, HGLOBAL, HWND, SetLastError,
};
use windows::Win32::Globalization::{
    CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar, WideCharToMultiByte,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardFormatNameW, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{
    CF_BITMAP, CF_DIB, CF_DIBV5, CF_HDROP, CF_LOCALE, CF_OEMTEXT, CF_PALETTE, CF_TEXT, CF_TIFF,
    CF_UNICODETEXT,
};
use windows::Win32::UI::Shell::DragQueryFileW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE, IsWindow, MSG,
    TranslateMessage, WS_POPUP,
};
use windows::core::PCSTR;
use windows::core::PCWSTR;

use crate::config::{FrontmostApp, PasteOutcome, Settings, TableMode};
use crate::platform::process::{self, ProcessIdentity};

const LARGE_TEXT_THRESHOLD: usize = clipmini::constants::LARGE_TEXT_THRESHOLD_BYTES as usize;
const OPEN_ATTEMPTS: usize = 12;
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(10);
const WRITE_OPEN_ATTEMPTS: usize = 20;
const WRITE_OPEN_RETRY_DELAY: Duration = Duration::from_millis(25);
const VERIFY_OPEN_BACKOFF_MS: [u64; 14] =
    [5, 10, 15, 20, 25, 30, 35, 40, 50, 50, 50, 50, 50, 50];
const VERIFY_SEQUENCE_RETRIES: usize = 3;
static CLIPBOARD_SECTION: Mutex<()> = Mutex::new(());

thread_local! {
    static OWNS_CLIPBOARD_SECTION: Cell<bool> = const { Cell::new(false) };
}

struct SectionGuard {
    _guard: MutexGuard<'static, ()>,
    previous: bool,
}

impl SectionGuard {
    fn lock() -> Self {
        let guard = CLIPBOARD_SECTION.lock().unwrap_or_else(|e| e.into_inner());
        let previous = OWNS_CLIPBOARD_SECTION.with(|owned| owned.replace(true));
        Self {
            _guard: guard,
            previous,
        }
    }
}

impl Drop for SectionGuard {
    fn drop(&mut self) {
        OWNS_CLIPBOARD_SECTION.with(|owned| owned.set(self.previous));
    }
}

fn owns_clipboard_section() -> bool {
    OWNS_CLIPBOARD_SECTION.with(Cell::get)
}

const EXCLUDE_MONITOR: &str = "ExcludeClipboardContentFromMonitorProcessing";

/// Formats whose mere presence opts the clipboard payload out of history.
pub const PRESENCE_OPT_OUT_FORMATS: &[&str] = &[
    EXCLUDE_MONITOR,
    "Clipboard Viewer Ignore",
    "1Password",
    "com.agilebits.onepassword",
    "Bitwarden",
    "KeePassXC",
];

/// Windows history/cloud opt-out formats that carry a DWORD `0` to exclude
/// and non-zero (`1`) to allow.
pub const DWORD_ZERO_OPT_OUT_FORMATS: [&str; 2] =
    ["CanIncludeInClipboardHistory", "CanUploadToCloudClipboard"];

#[derive(Clone, Copy, Debug, Default)]
pub struct Formats {
    pub unicode: u32,
    pub ole_text: u32,
    pub rtf: u32,
    pub html: u32,
    pub png: u32,
    pub dib: u32,
    pub dibv5: u32,
    pub hdrop: u32,
    pub wps_spreadsheet: u32,
}

impl Formats {
    fn register() -> Self {
        static CACHED: LazyLock<Formats> = LazyLock::new(|| Formats {
            unicode: CF_UNICODETEXT.0 as u32,
            ole_text: CF_TEXT.0 as u32,
            rtf: register("Rich Text Format"),
            html: register("HTML Format"),
            png: register("PNG"),
            dib: CF_DIB.0 as u32,
            dibv5: CF_DIBV5.0 as u32,
            hdrop: CF_HDROP.0 as u32,
            wps_spreadsheet: register("WPS Spreadsheets 6.0 Format"),
        });
        *CACHED
    }

    fn text_format(&self, available: &[u32], settings: &Settings) -> Result<u32, PasteOutcome> {
        let format = [self.unicode, self.ole_text]
            .into_iter()
            .find(|format| available.contains(format))
            .ok_or(PasteOutcome::NoClipboardText)?;
        if settings.excludes_format("text") {
            return Err(PasteOutcome::ClipboardProtected);
        }
        Ok(format)
    }

    fn read_native_text(&self, format: u32, budget: u64) -> Result<Option<Vec<u8>>, ReadError> {
        let data = read_handle(format, budget)?;
        let text = if format == self.unicode {
            text_from_utf16(data)
        } else {
            text_from_ansi(&data, budget)?
        };
        if text
            .as_ref()
            .is_some_and(|bytes| bytes.len() as u64 > budget)
        {
            return Err(ReadError::OverBudget);
        }
        Ok(text)
    }

    fn read_text(&self, format: u32, budget: u64) -> Result<Option<StoredText>, ReadError> {
        self.read_native_text(format, budget)?
            .map(|data| stored_text(data, budget))
            .transpose()
    }
}

struct StoredText {
    representation: Representation,
    native_text_len: usize,
    stored_text_len: usize,
}

fn stored_text(mut data: Vec<u8>, budget: u64) -> Result<StoredText, ReadError> {
    let native_text_len = data.len();
    let escape = data.starts_with(&[0xff, 0xfe]) || data.starts_with(&[0xfe, 0xff]);
    let stored_text_len = native_text_len
        .checked_add(if escape { 2 } else { 0 })
        .ok_or(ReadError::OverBudget)?;
    if stored_text_len as u64 > budget {
        return Err(ReadError::OverBudget);
    }
    if escape {
        data.splice(..0, [0xff, 0xfe]);
    }
    Ok(StoredText {
        representation: Representation {
            uti: UTI_UTF16_PLAIN_TEXT.into(),
            data,
        },
        native_text_len,
        stored_text_len,
    })
}

#[cfg(test)]
pub(crate) fn stored_native_text(text: &str) -> Representation {
    let data = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    stored_text(data, u64::MAX).unwrap().representation
}

fn register(name: &str) -> u32 {
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
}

fn sequence_from_raw(value: u32) -> Option<u32> {
    (value != 0).then_some(value)
}

pub fn sequence() -> Option<u32> {
    #[cfg(not(test))]
    {
        sequence_from_raw(unsafe {
            windows::Win32::System::DataExchange::GetClipboardSequenceNumber()
        })
    }
    #[cfg(test)]
    {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SequenceTransition {
    old: u32,
    new: u32,
}

static TRUSTED_TRANSITION: Mutex<Option<SequenceTransition>> = Mutex::new(None);

pub(crate) fn trusted_transition_source(seq: u32) -> Option<u32> {
    TRUSTED_TRANSITION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .filter(|t| t.new == seq)
        .map(|t| t.old)
}

fn record_transition(slot: &mut Option<SequenceTransition>, old: u32, new: u32) {
    if old != new {
        *slot = Some(SequenceTransition { old, new });
    }
}

fn record_trusted_transition(old: u32, new: u32) {
    record_transition(
        &mut TRUSTED_TRANSITION.lock().unwrap_or_else(|e| e.into_inner()),
        old,
        new,
    );
}

fn transition_matches(
    transition: Option<SequenceTransition>,
    expected: u32,
    observed: Option<u32>,
) -> bool {
    match observed {
        Some(current) if current == expected => true,
        Some(current) => transition.is_some_and(|t| t.old == expected && t.new == current),
        None => false,
    }
}

fn current_sequence_matches(expected: u32) -> bool {
    let transition = *TRUSTED_TRANSITION.lock().unwrap_or_else(|e| e.into_inner());
    transition_matches(transition, expected, sequence())
}

fn resolve_sequence_match(
    mut matches: impl FnMut() -> bool,
    owns_section: bool,
    mut wait_and_matches: impl FnMut() -> bool,
) -> bool {
    if matches() {
        return true;
    }
    if owns_section {
        return false;
    }
    wait_and_matches()
}

/// True when the clipboard is still at the expected sequence, or at the
/// single trusted sequence our own capture read advanced it to.
pub fn sequence_matches(expected: u32) -> bool {
    resolve_sequence_match(
        || current_sequence_matches(expected),
        owns_clipboard_section(),
        || {
            // Wait for an in-progress own capture/write to record its delayed
            // render transition, then re-check while the section is held so a
            // new capture cannot race the re-check.
            let _section = SectionGuard::lock();
            current_sequence_matches(expected)
        },
    )
}

fn hash_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&digest);
    hash
}

/// Strip the NUL terminator or padding that GlobalSize may include for text
/// formats, so unchanged own content compares consistently.
fn normalized_content<'a>(formats: &Formats, format: u32, bytes: &'a [u8]) -> &'a [u8] {
    if format == formats.unicode && formats.unicode != 0 {
        let usable = bytes.len() & !1;
        let end = bytes[..usable]
            .chunks_exact(2)
            .position(|pair| pair == [0, 0])
            .map(|units| units * 2)
            .unwrap_or(bytes.len());
        &bytes[..end]
    } else if format != 0 && (format == formats.ole_text || format == formats.html) {
        let end = bytes
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(bytes.len());
        &bytes[..end]
    } else if format == formats.rtf && formats.rtf != 0 {
        let end = bytes
            .iter()
            .rposition(|byte| *byte != 0)
            .map(|index| index + 1)
            .unwrap_or(0);
        &bytes[..end]
    } else {
        bytes
    }
}

#[cfg(test)]
fn content_hash(formats: &Formats, format: u32, bytes: &[u8]) -> [u8; 32] {
    hash_bytes(normalized_content(formats, format, bytes))
}

struct Board {
    _section: SectionGuard,
    open: bool,
}

fn retry_open<T>(
    attempts: usize,
    mut attempt: impl FnMut() -> Option<T>,
    mut wait: impl FnMut(),
) -> Option<(SectionGuard, T)> {
    let mut index = 0;
    retry_open_with_index(attempts, &mut attempt, |_| {
        wait();
        index += 1;
    })
}

fn retry_open_with_index<T>(
    attempts: usize,
    mut attempt: impl FnMut() -> Option<T>,
    mut wait: impl FnMut(usize),
) -> Option<(SectionGuard, T)> {
    for index in 0..attempts {
        {
            let guard = SectionGuard::lock();
            if let Some(value) = attempt() {
                return Some((guard, value));
            }
        }
        if index + 1 < attempts {
            wait(index);
        }
    }
    None
}

impl Board {
    fn open(owner: Option<HWND>) -> Option<Self> {
        Self::open_with(owner, OPEN_ATTEMPTS, OPEN_RETRY_DELAY)
    }

    fn open_for_write(owner: Option<HWND>) -> Option<Self> {
        Self::open_with(owner, WRITE_OPEN_ATTEMPTS, WRITE_OPEN_RETRY_DELAY)
    }

    fn open_for_verify(owner: Option<HWND>) -> Option<Self> {
        let (section, ()) = retry_open_with_index(
            VERIFY_OPEN_BACKOFF_MS.len() + 1,
            || unsafe { OpenClipboard(owner) }.ok(),
            |index| std::thread::sleep(Duration::from_millis(VERIFY_OPEN_BACKOFF_MS[index])),
        )?;
        Some(Self {
            _section: section,
            open: true,
        })
    }

    fn open_with(owner: Option<HWND>, attempts: usize, delay: Duration) -> Option<Self> {
        let (section, ()) = retry_open(
            attempts,
            || unsafe { OpenClipboard(owner) }.ok(),
            || std::thread::sleep(delay),
        )?;
        Some(Self {
            _section: section,
            open: true,
        })
    }

    fn close(mut self) -> bool {
        self.open = false;
        unsafe { CloseClipboard() }.is_ok()
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        if self.open {
            let _ = unsafe { CloseClipboard() };
        }
    }
}

static READING: AtomicUsize = AtomicUsize::new(0);
static MONITOR_THREAD: Mutex<Option<std::thread::Thread>> = Mutex::new(None);

pub(crate) fn register_monitor_thread(thread: std::thread::Thread) {
    *MONITOR_THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(thread);
}

pub(crate) fn reading_clipboard() -> bool {
    READING.load(Ordering::Acquire) != 0
}

struct HeldBoard {
    _board: Board,
    expected: u32,
}

impl HeldBoard {
    fn new(board: Board, expected: u32) -> Self {
        READING.fetch_add(1, Ordering::AcqRel);
        Self {
            _board: board,
            expected,
        }
    }

    fn observe(&self) -> HeldSequence {
        let held = held_sequence(self.expected, sequence());
        if let HeldSequence::Advanced(new) = held {
            record_trusted_transition(self.expected, new);
        }
        held
    }

    fn final_sequence(&self) -> Option<u32> {
        observed_sequence(self.observe(), self.expected)
    }
}

impl Drop for HeldBoard {
    fn drop(&mut self) {
        let _ = self.observe();
        if READING.fetch_sub(1, Ordering::Release) == 1
            && let Some(thread) = MONITOR_THREAD
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        {
            thread.unpark();
        }
    }
}

fn format_name(format: u32) -> Option<String> {
    let mut buffer = [0u16; 256];
    let len = unsafe { GetClipboardFormatNameW(format, &mut buffer) };
    (len > 0).then(|| String::from_utf16_lossy(&buffer[..len as usize]))
}

fn list_formats() -> Option<Vec<u32>> {
    let mut formats = Vec::new();
    let mut format = 0;
    loop {
        unsafe { SetLastError(ERROR_SUCCESS) };
        format = unsafe { EnumClipboardFormats(format) };
        if format == 0 {
            // A partially enumerated board can be missing a privacy marker.
            return (unsafe { GetLastError() } == ERROR_SUCCESS).then_some(formats);
        }
        formats.push(format);
    }
}

struct GlobalLockGuard {
    handle: HGLOBAL,
    ptr: *mut core::ffi::c_void,
}

impl GlobalLockGuard {
    fn lock(handle: HGLOBAL) -> Option<Self> {
        let ptr = unsafe { GlobalLock(handle) };
        (!ptr.is_null()).then_some(Self { handle, ptr })
    }

    fn as_ptr(&self) -> *const u8 {
        self.ptr.cast()
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.ptr.cast()
    }
}

impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        let _ = unsafe { GlobalUnlock(self.handle) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextReadKind {
    None,
    Utf16,
    ByteNul,
}

fn read_text_kind(format: u32) -> TextReadKind {
    if format == CF_UNICODETEXT.0 as u32 {
        TextReadKind::Utf16
    } else if format == CF_TEXT.0 as u32 {
        TextReadKind::ByteNul
    } else {
        let html = Formats::register().html;
        if html != 0 && format == html {
            TextReadKind::ByteNul
        } else {
            TextReadKind::None
        }
    }
}

fn unicode_read_cap(size: usize, limit: u64) -> usize {
    usize::try_from(limit).map_or(size, |cap| size.min((cap & !1).saturating_add(2)))
}

fn copy_slice_bounded(bytes: &[u8], kind: TextReadKind, limit: u64) -> Result<Vec<u8>, ReadError> {
    let end = match kind {
        TextReadKind::Utf16 => {
            let cap = unicode_read_cap(bytes.len(), limit);
            let usable = cap & !1;
            bytes[..usable]
                .chunks_exact(2)
                .position(|pair| pair == [0, 0])
                .map(|units| units * 2)
                .unwrap_or(usable)
        }
        TextReadKind::ByteNul => {
            let cap =
                usize::try_from(limit).map_or(bytes.len(), |cap| bytes.len().min(cap.saturating_add(1)));
            bytes[..cap]
                .iter()
                .position(|&byte| byte == 0)
                .unwrap_or(cap)
        }
        TextReadKind::None => bytes.len(),
    };
    if end as u64 > limit {
        return Err(ReadError::OverBudget);
    }
    let mut out = Vec::new();
    out.try_reserve_exact(end)
        .map_err(|_| ReadError::OverBudget)?;
    out.extend_from_slice(&bytes[..end]);
    Ok(out)
}

fn read_handle(format: u32, limit: u64) -> Result<Vec<u8>, ReadError> {
    let handle = match unsafe { GetClipboardData(format) } {
        Ok(handle) if !handle.0.is_null() => handle,
        _ => return Err(ReadError::Missing),
    };
    let global = HGLOBAL(handle.0);
    let size = unsafe { GlobalSize(global) };
    if size == 0 {
        return Err(ReadError::Missing);
    }
    // GlobalSize may include arbitrary padding. For NUL-terminated text
    // formats, scan at most through the first terminator unit beyond the
    // budget so trailing heap garbage neither triggers false OverBudget nor
    // allocates past `limit`.
    let kind = read_text_kind(format);
    let scan_len = match kind {
        TextReadKind::Utf16 => unicode_read_cap(size, limit),
        TextReadKind::ByteNul => {
            usize::try_from(limit).map_or(size, |cap| size.min(cap.saturating_add(1)))
        }
        TextReadKind::None => {
            if size as u64 > limit {
                return Err(ReadError::OverBudget);
            }
            size
        }
    };
    let guard = GlobalLockGuard::lock(global).ok_or(ReadError::Missing)?;
    let bytes = unsafe { std::slice::from_raw_parts(guard.as_ptr(), scan_len) };
    copy_slice_bounded(bytes, kind, limit)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadError {
    Missing,
    OverBudget,
}

fn dword_value_excludes(data: Option<&[u8]>) -> bool {
    match data {
        None => true,
        Some(bytes) => bytes.get(..4).is_none_or(|bytes| bytes == [0; 4]),
    }
}

#[cfg(test)]
fn marker_excludes(name: &str, read: impl FnOnce() -> Result<Vec<u8>, ReadError>) -> bool {
    if PRESENCE_OPT_OUT_FORMATS
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(name))
    {
        return true;
    }
    if !DWORD_ZERO_OPT_OUT_FORMATS
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(name))
    {
        return false;
    }
    let data = read().ok();
    dword_value_excludes(data.as_deref())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WrittenMarker {
    format: u32,
    name: String,
    value: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WrittenContent {
    format: u32,
    len: usize,
    hash: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WrittenBoard {
    sequence: u32,
    owner: isize,
    markers: Vec<WrittenMarker>,
    content_hashes: Vec<WrittenContent>,
    /// Canonical pixel evidence for a DIB we published (possibly via PNG
    /// conversion), so Windows-synthesized CF_DIBV5 copies are recognized as
    /// our own without treating a new external image as ours.
    dib_image_hash: Option<[u8; 32]>,
}

static LAST_WRITE: LazyLock<Mutex<Option<WrittenBoard>>> = LazyLock::new(|| Mutex::new(None));

fn last_write() -> Option<WrittenBoard> {
    LAST_WRITE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn remember_write(board: WrittenBoard) {
    *LAST_WRITE.lock().unwrap_or_else(|e| e.into_inner()) = Some(board);
}

fn forget_write() {
    *LAST_WRITE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn last_write_sequence() -> Option<u32> {
    LAST_WRITE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|write| write.sequence)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MarkerEvidence {
    Presence {
        format: u32,
        name: Cow<'static, str>,
    },
    Dword {
        format: u32,
        name: Cow<'static, str>,
        value: Option<Vec<u8>>,
    },
}

fn marker_matches_own(marker: &MarkerEvidence, own: &WrittenBoard) -> bool {
    let (format, name, value) = match marker {
        MarkerEvidence::Presence { format, name } => (*format, name, None),
        MarkerEvidence::Dword {
            format,
            name,
            value,
        } => (*format, name, Some(value)),
    };
    let Some(record) = own
        .markers
        .iter()
        .find(|record| record.format == format && record.name.eq_ignore_ascii_case(name))
    else {
        return false;
    };
    match value {
        // Presence markers carry no value to compare.
        None => true,
        Some(None) => false,
        Some(Some(bytes)) => bytes.get(..record.value.len()) == Some(record.value.as_slice()),
    }
}

fn own_add_only_evidence(
    own: Option<&WrittenBoard>,
    own_owner: bool,
    current_sequence: Option<u32>,
) -> Option<&WrittenBoard> {
    own.filter(|own| own_owner && own.owner != 0 && current_sequence != Some(own.sequence))
}

/// Returns true when the clipboard must stay excluded. When our persistent
/// owner window is still the owner after an add-only external update, markers
/// that exactly match our previous write are leftovers and ignored; any other
/// marker still excludes.
fn opt_out_from_evidence(
    own: Option<&WrittenBoard>,
    own_owner: bool,
    current_sequence: Option<u32>,
    markers: &[MarkerEvidence],
) -> bool {
    if markers.is_empty() {
        return false;
    }
    let Some(own) = own else {
        return true;
    };
    // A fresh external write (or any unknown owner) may carry the same marker
    // ids and values as our last replay; honor them unless our persistent
    // owner window is still the clipboard owner.
    if !own_owner || own.owner == 0 {
        return true;
    }
    // The board is still exactly our own write.
    if current_sequence == Some(own.sequence) {
        return false;
    }
    markers
        .iter()
        .any(|marker| !marker_matches_own(marker, own))
}

struct OptOutFormatCache {
    presence: [u32; 6],
    dword_zero: [u32; 2],
    all_registered: bool,
}

fn cached_opt_out_formats() -> &'static OptOutFormatCache {
    static CACHE: LazyLock<OptOutFormatCache> = LazyLock::new(|| {
        let presence = [
            register(PRESENCE_OPT_OUT_FORMATS[0]),
            register(PRESENCE_OPT_OUT_FORMATS[1]),
            register(PRESENCE_OPT_OUT_FORMATS[2]),
            register(PRESENCE_OPT_OUT_FORMATS[3]),
            register(PRESENCE_OPT_OUT_FORMATS[4]),
            register(PRESENCE_OPT_OUT_FORMATS[5]),
        ];
        let dword_zero = [
            register(DWORD_ZERO_OPT_OUT_FORMATS[0]),
            register(DWORD_ZERO_OPT_OUT_FORMATS[1]),
        ];
        let all_registered = !presence.contains(&0) && !dword_zero.contains(&0);
        OptOutFormatCache {
            presence,
            dword_zero,
            all_registered,
        }
    });
    &CACHE
}

fn opt_out_with_own(
    formats: &[u32],
    own: Option<&WrittenBoard>,
    own_owner: bool,
    current_sequence: Option<u32>,
) -> bool {
    // Windows assigns registered (named) clipboard formats IDs in 0xC000..=0xFFFF.
    let cache = cached_opt_out_formats();
    let mut markers = Vec::new();
    for format in formats.iter().copied().filter(|format| *format >= 0xc000) {
        if cache.all_registered {
            if let Some(index) = cache.presence.iter().position(|&id| id == format) {
                markers.push(MarkerEvidence::Presence {
                    format,
                    name: Cow::Borrowed(PRESENCE_OPT_OUT_FORMATS[index]),
                });
                continue;
            }
            let Some(index) = cache.dword_zero.iter().position(|&id| id == format) else {
                continue;
            };
            let value = read_handle(format, 16).ok();
            if dword_value_excludes(value.as_deref()) {
                markers.push(MarkerEvidence::Dword {
                    format,
                    name: Cow::Borrowed(DWORD_ZERO_OPT_OUT_FORMATS[index]),
                    value,
                });
            }
            continue;
        }
        let Some(name) = format_name(format) else {
            return true;
        };
        if PRESENCE_OPT_OUT_FORMATS
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(&name))
        {
            markers.push(MarkerEvidence::Presence {
                format,
                name: Cow::Owned(name),
            });
            continue;
        }
        if !DWORD_ZERO_OPT_OUT_FORMATS
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(&name))
        {
            continue;
        }
        let value = read_handle(format, 16).ok();
        if dword_value_excludes(value.as_deref()) {
            markers.push(MarkerEvidence::Dword {
                format,
                name: Cow::Owned(name),
                value,
            });
        }
    }
    opt_out_from_evidence(own, own_owner, current_sequence, &markers)
}

#[cfg(test)]
fn opt_out(formats: &[u32], own_owner: bool) -> bool {
    let own = last_write();
    opt_out_with_own(formats, own.as_ref(), own_owner, sequence())
}

fn format_has_text_terminator(formats: &Formats, format: u32) -> bool {
    (format == formats.unicode && formats.unicode != 0)
        || (format == formats.ole_text && formats.ole_text != 0)
        || (format == formats.rtf && formats.rtf != 0)
        || (format == formats.html && formats.html != 0)
}

/// Canonical geometry, palette and top-down pixel bytes of an uncompressed
/// DIB or DIBV5. Windows synthesizes a V5 header from our CF_DIB; comparing
/// this evidence recognizes that equivalent image while still rejecting any
/// genuinely different external DIBV5.
fn dib_pixel_evidence(bytes: &[u8]) -> Option<[u8; 32]> {
    let header_size = u32::from_le_bytes(bytes.get(0..4)?.try_into().ok()?) as usize;
    if header_size < 40 || bytes.len() < header_size {
        return None;
    }
    let width = i32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?).unsigned_abs();
    let height_raw = i32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?);
    let height = height_raw.unsigned_abs();
    if width == 0 || height == 0 {
        return None;
    }
    let planes = u16::from_le_bytes(bytes.get(12..14)?.try_into().ok()?);
    let bit_count = u16::from_le_bytes(bytes.get(14..16)?.try_into().ok()?);
    if bit_count == 0 {
        return None;
    }
    let compression = u32::from_le_bytes(bytes.get(16..20)?.try_into().ok()?);
    if compression != 0 && compression != 3 {
        return None;
    }
    let colors = u32::from_le_bytes(bytes.get(32..36)?.try_into().ok()?);
    let palette_bytes = crate::platform::image::dib_palette_bytes(bit_count, colors)?;
    // A 40-byte BITMAPINFOHEADER with BI_BITFIELDS stores its masks after the
    // header; a V5 header stores them inside the header.
    let mask_bytes = usize::from(header_size == 40 && compression == 3) * 12;
    let pixel_offset = header_size
        .checked_add(mask_bytes)?
        .checked_add(palette_bytes)?;
    let row_bytes = usize::try_from(
        (u64::from(width) * u64::from(bit_count))
            .div_ceil(32)
            .checked_mul(4)?,
    )
    .ok()?;
    let pixel_len = row_bytes.checked_mul(height as usize)?;
    let pixels = bytes.get(pixel_offset..pixel_offset.checked_add(pixel_len)?)?;
    let palette = bytes.get(pixel_offset.checked_sub(palette_bytes)?..pixel_offset)?;
    let mut hasher = Sha256::new();
    hasher.update(width.to_le_bytes());
    hasher.update(height.to_le_bytes());
    hasher.update(planes.to_le_bytes());
    hasher.update(bit_count.to_le_bytes());
    hasher.update(colors.to_le_bytes());
    hasher.update(palette);
    let bottom_up = height_raw > 0;
    for row in 0..height as usize {
        let source_row = if bottom_up {
            height as usize - 1 - row
        } else {
            row
        };
        let start = source_row * row_bytes;
        hasher.update(&pixels[start..start + row_bytes]);
    }
    let digest = hasher.finalize();
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&digest);
    Some(hash)
}

fn own_content_matches(formats: &Formats, format: u32, bytes: &[u8], own: &WrittenBoard) -> bool {
    let is_dib = format != 0 && (format == formats.dib || format == formats.dibv5);
    if is_dib && let Some(hash) = own.dib_image_hash {
        return dib_pixel_evidence(bytes) == Some(hash);
    }
    if let Some(record) = own
        .content_hashes
        .iter()
        .find(|record| record.format == format)
    {
        let normalized = normalized_content(formats, format, bytes);
        return if format_has_text_terminator(formats, format) {
            normalized.len() == record.len && hash_bytes(normalized) == record.hash
        } else {
            // Binary formats may carry arbitrary GlobalSize padding after our bytes.
            normalized.len() >= record.len && hash_bytes(&normalized[..record.len]) == record.hash
        };
    }
    false
}

/// Remove only formats whose bytes still match our own previous write.
/// Changed, missing, or newly added formats stay for the external capture.
fn filter_own_formats(
    available: Vec<u32>,
    own: &WrittenBoard,
    formats: &Formats,
    mut read_content: impl FnMut(u32) -> Result<Vec<u8>, ReadError>,
    mut matches_own: impl FnMut(u32, &[u8]) -> bool,
) -> Vec<u32> {
    if own.content_hashes.is_empty() && own.dib_image_hash.is_none() {
        return available;
    }
    available
        .into_iter()
        .filter(|format| {
            let tracked = own
                .content_hashes
                .iter()
                .any(|record| record.format == *format)
                || (*format == formats.dibv5 && formats.dibv5 != 0 && own.dib_image_hash.is_some());
            if !tracked {
                return true;
            }
            match read_content(*format) {
                Ok(bytes) => !matches_own(*format, &bytes),
                Err(_) => true,
            }
        })
        .collect()
}

fn filter_own_content(
    available: Vec<u32>,
    own: &WrittenBoard,
    formats: &Formats,
    limit: u64,
) -> Vec<u32> {
    filter_own_formats(
        available,
        own,
        formats,
        |format| read_handle(format, limit),
        |format, bytes| own_content_matches(formats, format, bytes, own),
    )
}

#[derive(Debug, PartialEq, Eq)]
pub enum FileDropExclusion {
    Allowed,
    Excluded,
    Indeterminate,
}

fn hdrop_excluded(format: u32, settings: &Settings) -> FileDropExclusion {
    if settings.excluded_file_types.is_empty() {
        return FileDropExclusion::Allowed;
    }
    let Ok(handle) = (unsafe { GetClipboardData(format) }) else {
        return FileDropExclusion::Indeterminate;
    };
    if handle.0.is_null() || !valid_drop_header(HGLOBAL(handle.0)) {
        return FileDropExclusion::Indeterminate;
    }
    let drop = windows::Win32::UI::Shell::HDROP(handle.0);
    check_file_drop(settings, |index, path| unsafe {
        DragQueryFileW(drop, index, path)
    })
}

fn valid_drop_header(handle: HGLOBAL) -> bool {
    use windows::Win32::UI::Shell::DROPFILES;
    unsafe {
        let size = GlobalSize(handle);
        if size < size_of::<DROPFILES>() {
            return false;
        }
        let Some(guard) = GlobalLockGuard::lock(handle) else {
            return false;
        };
        let header = guard.as_ptr().cast::<DROPFILES>().read_unaligned();
        drop(guard);
        let offset = header.pFiles as usize;
        let wide = header.fWide.0 != 0;
        offset >= size_of::<DROPFILES>()
            && offset <= size.saturating_sub(if wide { 4 } else { 2 })
            && (!wide || offset.is_multiple_of(2))
    }
}

fn check_file_drop(
    settings: &Settings,
    mut query: impl FnMut(u32, Option<&mut [u16]>) -> u32,
) -> FileDropExclusion {
    use FileDropExclusion::*;
    if settings.excluded_file_types.is_empty() {
        return Allowed;
    }
    let count = query(u32::MAX, None);
    if count == 0 || count == u32::MAX {
        return Indeterminate;
    }
    let mut path = Vec::new();
    for index in 0..count {
        let len = query(index, None) as usize;
        if !(1..32768).contains(&len) {
            return Indeterminate;
        }
        path.resize(len + 1, 0);
        path[len] = 0xffff;
        if query(index, Some(&mut path)) as usize != len
            || path[len] != 0
            || path[..len].contains(&0)
        {
            return Indeterminate;
        }
        let Ok(file) = String::from_utf16(&path[..len]) else {
            return Indeterminate;
        };
        if std::path::Path::new(&file)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| settings.excludes_file_extension(ext))
        {
            return Excluded;
        }
    }
    Allowed
}

fn text_from_utf16(mut data: Vec<u8>) -> Option<Vec<u8>> {
    // CF_UNICODETEXT is NUL-terminated inside a GlobalAlloc block whose
    // GlobalSize may include uninitialized trailing padding. Stop at the
    // first UTF-16 NUL code unit rather than only trimming from the end.
    let usable = data.len() & !1;
    let end = data[..usable]
        .chunks_exact(2)
        .position(|pair| pair == [0, 0])
        .map(|units| units * 2)
        .unwrap_or(usable);
    if end == 0 {
        return None;
    }
    data.truncate(end);
    Some(data)
}

/// CF_TEXT is ANSI; convert the current ANSI code page to our UTF-16 storage
/// representation instead of decoding it as UTF-16.
fn text_from_ansi(data: &[u8], budget: u64) -> Result<Option<Vec<u8>>, ReadError> {
    let end = data
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(data.len());
    let ansi = &data[..end];
    if ansi.is_empty() || ansi.len() > i32::MAX as usize {
        return Ok(None);
    }
    let len = unsafe { MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), ansi, None) };
    if len <= 0 {
        return Ok(None);
    }
    if (len as u64).saturating_mul(2) > budget {
        return Err(ReadError::OverBudget);
    }
    let mut wide = Vec::new();
    wide.try_reserve_exact(len as usize)
        .map_err(|_| ReadError::OverBudget)?;
    wide.resize(len as usize, 0);
    let written = unsafe {
        MultiByteToWideChar(
            CP_ACP,
            MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0),
            ansi,
            Some(&mut wide),
        )
    };
    if written <= 0 {
        return Ok(None);
    }
    let byte_len = (written as usize)
        .checked_mul(2)
        .ok_or(ReadError::OverBudget)?;
    if byte_len as u64 > budget {
        return Err(ReadError::OverBudget);
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(byte_len)
        .map_err(|_| ReadError::OverBudget)?;
    for unit in &wide[..written as usize] {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    Ok(Some(bytes))
}

fn is_image_copy_text(data: &[u8]) -> bool {
    if !data.len().is_multiple_of(2) {
        return false;
    }
    let units = data
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
    let mut chars = char::decode_utf16(units).map(|res| res.unwrap_or(char::REPLACEMENT_CHARACTER));
    // Match `text.trim_start_matches('\u{feff}').trim()`: strip leading BOMs,
    // then leading whitespace.
    let first = loop {
        match chars.next() {
            Some('\u{feff}') => continue,
            other => break other,
        }
    };
    let first = match first {
        Some(c) if c.is_whitespace() => chars.find(|c| !c.is_whitespace()),
        other => other,
    };
    let Some(first) = first else {
        return true;
    };
    // Short-circuit immediately without allocating for non-http(s) text.
    if !matches!(first, 'h' | 'H') {
        return false;
    }
    let mut prefix = [0u8; 8];
    prefix[0] = (first as u8).to_ascii_lowercase();
    let mut len = 1;
    while len < 8 {
        let Some(c) = chars.next() else {
            return false;
        };
        if !c.is_ascii() {
            return false;
        }
        prefix[len] = (c as u8).to_ascii_lowercase();
        len += 1;
        if len == 7 && &prefix[..7] == b"http://" {
            break;
        }
    }
    if !((len == 7 && &prefix[..7] == b"http://") || (len == 8 && &prefix[..8] == b"https://")) {
        return false;
    }
    let Some(rest_first) = chars.next() else {
        return false;
    };
    if matches!(rest_first, '/' | '?' | '#') || rest_first.is_whitespace() || rest_first.is_control()
    {
        return false;
    }
    let mut saw_trailing_ws = false;
    for c in chars {
        if c.is_whitespace() {
            saw_trailing_ws = true;
        } else if c.is_control() || saw_trailing_ws {
            return false;
        }
    }
    true
}

fn table_source_fast(source: Option<&FrontmostApp>, has_wps_spreadsheet: bool) -> bool {
    // XML Spreadsheet can also be advertised by non-spreadsheet applications.
    if has_wps_spreadsheet {
        return true;
    }
    let executable = source
        .and_then(|app| app.exe.as_deref())
        .and_then(|path| std::path::Path::new(path).file_name())
        .and_then(|name| name.to_str());
    Settings::is_table_source(executable)
}

#[cfg(test)]
fn table_source(source: Option<&FrontmostApp>, names: &[String]) -> bool {
    let has_wps = names
        .iter()
        .any(|name| name.eq_ignore_ascii_case("WPS Spreadsheets 6.0 Format"));
    table_source_fast(source, has_wps)
}

fn office_source(source: Option<&FrontmostApp>) -> bool {
    source
        .and_then(|app| app.exe.as_deref())
        .and_then(|path| std::path::Path::new(path).file_name())
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            ["winword.exe", "excel.exe", "et.exe", "wps.exe"]
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(name))
        })
}

pub fn excluded_source(settings: &Settings, app: &FrontmostApp) -> bool {
    settings.excludes_app(app.identity.as_deref())
        || settings.excludes_app(app.exe.as_deref())
        || settings.excludes_app(app.name.as_deref())
}

static CLIPBOARD_OWNER: AtomicIsize = AtomicIsize::new(0);

fn create_clipboard_owner_window() -> Option<isize> {
    let (tx, rx) = mpsc::sync_channel(0);
    std::thread::Builder::new()
        .name("clipmini-clipboard-owner".into())
        .spawn(move || unsafe {
            match CreateWindowExW(
                Default::default(),
                windows::core::w!("STATIC"),
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            ) {
                Ok(window) => {
                    if tx.send(window.0 as isize).is_err() {
                        let _ = DestroyWindow(window);
                        return;
                    }
                    let mut message = MSG::default();
                    while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                    let _ = DestroyWindow(window);
                }
                Err(_) => {
                    let _ = tx.send(0);
                }
            }
        })
        .ok()?;
    let raw = rx.recv_timeout(Duration::from_millis(1500)).ok()?;
    (raw != 0).then_some(raw)
}

fn valid_owner_window(raw: isize) -> bool {
    raw != 0
        && unsafe { IsWindow(Some(HWND(raw as *mut _))) }.as_bool()
        && process::window_pid(raw) == process::own_pid()
}

fn clipboard_owner_hwnd() -> Option<HWND> {
    let raw = CLIPBOARD_OWNER.load(Ordering::Acquire);
    if valid_owner_window(raw) {
        return Some(HWND(raw as *mut _));
    }
    // Only writers initialize the window. Readers never wait for its thread.
    static INIT: Mutex<()> = Mutex::new(());
    let _init = INIT.lock().unwrap_or_else(|e| e.into_inner());
    let mut raw = CLIPBOARD_OWNER.load(Ordering::Acquire);
    if !valid_owner_window(raw) {
        raw = create_clipboard_owner_window()?;
        if !valid_owner_window(raw) {
            return None;
        }
        CLIPBOARD_OWNER.store(raw, Ordering::Release);
    }
    Some(HWND(raw as *mut _))
}

fn is_own_owner_window(owner: Option<HWND>) -> bool {
    owner.is_some_and(|window| window.0 as isize == CLIPBOARD_OWNER.load(Ordering::Acquire))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InitialOwnerEvidence {
    NoOwner,
    OwnerPresentUnresolved,
    ExternalPid(u32),
    Verified(FrontmostApp),
}

impl InitialOwnerEvidence {
    fn sample(hwnd: Option<HWND>, pid: u32) -> Self {
        match (hwnd, pid) {
            (None, _) => Self::NoOwner,
            (Some(_), 0) => Self::OwnerPresentUnresolved,
            (Some(_), pid) => Self::ExternalPid(pid),
        }
    }

    pub fn pid(&self) -> Option<u32> {
        match self {
            Self::NoOwner => None,
            Self::OwnerPresentUnresolved => Some(0),
            Self::ExternalPid(pid) => Some(*pid),
            Self::Verified(app) => Some(app.pid),
        }
    }

    fn resolve(&self, current: Option<u32>) -> ProcessIdentity {
        if self
            .pid()
            .is_some_and(|pid| pid != 0 && Some(pid) != current)
            || (current.is_none() && !matches!(self, Self::NoOwner))
        {
            return ProcessIdentity::Indeterminate;
        }
        if let Self::Verified(app) = self {
            return ProcessIdentity::Verified(app.clone());
        }
        process::process_identity(current)
    }
}

pub fn notification_owner() -> (InitialOwnerEvidence, bool) {
    let owner = owner_window();
    let pid = owner.map_or(0, |hwnd| process::window_pid(hwnd.0 as isize));
    (
        InitialOwnerEvidence::sample(owner, pid),
        is_own_owner_window(owner) && pid == process::own_pid(),
    )
}

// A null owner is valid for data published without an owner window.
fn owner_window() -> Option<HWND> {
    #[link(name = "user32")]
    unsafe extern "system" {
        #[link_name = "GetClipboardOwner"]
        fn get_clipboard_owner() -> HWND;
    }
    let hwnd = unsafe { get_clipboard_owner() };
    (!hwnd.0.is_null()).then_some(hwnd)
}

fn owner_pid() -> Option<u32> {
    let hwnd = owner_window()?;
    Some(process::window_pid(hwnd.0 as isize))
}

fn checked_owner(
    initial: &InitialOwnerEvidence,
    current: Option<u32>,
    settings: &Settings,
) -> Result<Option<FrontmostApp>, ()> {
    match initial.resolve(current) {
        ProcessIdentity::NoOwner => Ok(None),
        ProcessIdentity::Verified(app) => Ok(Some(app)),
        ProcessIdentity::Indeterminate if !settings.excluded_apps.is_empty() => Err(()),
        ProcessIdentity::Indeterminate => Ok(Some(FrontmostApp {
            pid: current.unwrap_or_default(),
            identity: None,
            exe: None,
            name: None,
        })),
    }
}

fn capture_source(
    owner: Option<FrontmostApp>,
    foreground: Option<FrontmostApp>,
) -> Option<FrontmostApp> {
    match owner {
        Some(owner) if owner.exe.is_none() => foreground.filter(|app| app.pid == owner.pid),
        Some(owner) => Some(owner),
        None => foreground,
    }
}

fn owner_allowed(settings: &Settings, owner: Option<&FrontmostApp>, own_owner: bool) -> bool {
    !owner.is_some_and(|app| {
        (app.pid == process::own_pid() && !own_owner) || excluded_source(settings, app)
    })
}

fn plain_text_owner_allowed(settings: &Settings, owner: Option<&FrontmostApp>) -> bool {
    !owner.is_some_and(|app| excluded_source(settings, app))
}

fn allowed_formats_under_board(
    settings: &Settings,
    formats: &Formats,
    own_owner: bool,
    own: Option<&WrittenBoard>,
) -> Result<Option<Vec<u32>>, ()> {
    let Some(available) = list_formats() else {
        return Err(());
    };
    if opt_out_with_own(&available, own, own_owner, sequence()) {
        return Ok(None);
    }
    if !settings.excluded_file_types.is_empty() && available.contains(&formats.hdrop) {
        match hdrop_excluded(formats.hdrop, settings) {
            FileDropExclusion::Allowed => {}
            FileDropExclusion::Excluded => return Ok(None),
            FileDropExclusion::Indeterminate => return Err(()),
        }
    }
    Ok(Some(available))
}

/// Read only the current plain text, without decoding rich formats or consulting history.
pub fn read_current_plain_text(
    settings: &Settings,
    expected_sequence: u32,
    initial: Option<InitialOwnerEvidence>,
) -> Result<(Representation, u32), PasteOutcome> {
    let initial = initial.unwrap_or_else(|| notification_owner().0);
    let board = Board::open(None).ok_or(PasteOutcome::Failed)?;
    if !sequence_matches(expected_sequence) {
        return Err(PasteOutcome::CancelClipboardChanged);
    }
    let board = HeldBoard::new(board, expected_sequence);
    let formats = Formats::register();
    let (current, own_owner) = notification_owner();
    let owner = checked_owner(&initial, current.pid(), settings)
        .map_err(|_| PasteOutcome::ClipboardProtected)?;
    if !plain_text_owner_allowed(settings, owner.as_ref()) {
        return Err(PasteOutcome::ClipboardProtected);
    }
    let own = last_write();
    let available = allowed_formats_under_board(settings, &formats, own_owner, own.as_ref())
        .map_err(|()| PasteOutcome::ClipboardProtected)?
        .ok_or(PasteOutcome::ClipboardProtected)?;
    let format = formats.text_format(&available, settings)?;
    let text = formats
        .read_native_text(format, settings.max_entry_bytes())
        .map_err(|_| PasteOutcome::Failed)?;
    if !settings.excluded_apps.is_empty() && owner_pid() != current.pid() {
        return Err(PasteOutcome::ClipboardProtected);
    }
    let final_sequence = match board.observe() {
        HeldSequence::Unchanged => expected_sequence,
        HeldSequence::Advanced(sequence) => sequence,
        HeldSequence::Unavailable => return Err(PasteOutcome::CancelClipboardChanged),
    };
    drop(board);
    Ok((
        Representation {
            uti: UTI_UTF16_PLAIN_TEXT.into(),
            data: text.ok_or(PasteOutcome::NoClipboardText)?,
        },
        final_sequence,
    ))
}

pub enum CaptureResult {
    Captured { capture: Capture, sequence: u32 },
    Image { image: PendingImage, sequence: u32 },
    Empty { sequence: u32 },
    Stale,
    ReadFailed { sequence: u32 },
    TooLarge { sequence: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeldSequence {
    Unchanged,
    Advanced(u32),
    Unavailable,
}

#[cfg(test)]
fn open_sequence_matches(expected: u32, observed: Option<u32>) -> bool {
    observed == Some(expected)
}

/// While Clipmini holds the clipboard open no other process can change it, so
/// a sequence increase after opening is delayed rendering by the owner.
fn held_sequence(expected: u32, observed: Option<u32>) -> HeldSequence {
    match observed {
        Some(sequence) if sequence == expected => HeldSequence::Unchanged,
        Some(sequence) => HeldSequence::Advanced(sequence),
        None => HeldSequence::Unavailable,
    }
}

fn observed_sequence(held: HeldSequence, expected: u32) -> Option<u32> {
    match held {
        HeldSequence::Unchanged => Some(expected),
        HeldSequence::Advanced(sequence) => Some(sequence),
        HeldSequence::Unavailable => None,
    }
}

fn held_capture_result(
    board: &HeldBoard,
    result: impl FnOnce(u32) -> CaptureResult,
) -> CaptureResult {
    board.final_sequence().map_or(CaptureResult::Stale, result)
}

enum RawImage {
    Png(Vec<u8>),
    Dib(Vec<u8>),
    Tiff(Vec<u8>),
}

struct PendingCapture {
    created_at: i64,
    source: Option<FrontmostApp>,
    mode: SaveMode,
    representations: Vec<Representation>,
    final_sequence: u32,
    produced: bool,
    missing_declared: bool,
}

pub struct PendingImage {
    raw: RawImage,
    pending: PendingCapture,
    budget: u64,
}

impl PendingImage {
    pub fn bytes(&self) -> usize {
        let raw = match &self.raw {
            RawImage::Png(data) | RawImage::Dib(data) | RawImage::Tiff(data) => data,
        };
        raw.capacity()
            + self
                .pending
                .representations
                .iter()
                .map(|rep| rep.data.capacity())
                .sum::<usize>()
    }

    pub fn finish(self) -> CaptureResult {
        finish_image_capture(self.raw, self.pending, self.budget)
    }
}

fn declared_read_failed(produced: bool, missing_declared: bool) -> bool {
    missing_declared && !produced
}

fn convert_image(raw: RawImage, budget: u64) -> Result<Vec<u8>, ReadError> {
    let png = match raw {
        RawImage::Png(data) => data,
        RawImage::Dib(data) => {
            crate::platform::image::dib_to_png(&data).ok_or(ReadError::Missing)?
        }
        RawImage::Tiff(data) => {
            crate::platform::image::tiff_to_png(&data).ok_or(ReadError::Missing)?
        }
    };
    if png.len() as u64 > budget {
        Err(ReadError::OverBudget)
    } else {
        Ok(png)
    }
}

fn finish_capture(
    created_at: i64,
    source: Option<FrontmostApp>,
    mode: SaveMode,
    mut representations: Vec<Representation>,
    final_sequence: u32,
    produced: bool,
    missing_declared: bool,
) -> CaptureResult {
    representations.retain(|rep| !rep.data.is_empty());
    // Only a real non-empty representation counts as produced; an empty
    // declared text does not hide a missing deferred image/rich format.
    let produced = produced && !representations.is_empty();
    if !produced {
        if declared_read_failed(produced, missing_declared) {
            return CaptureResult::ReadFailed {
                sequence: final_sequence,
            };
        }
        return CaptureResult::Empty {
            sequence: final_sequence,
        };
    }
    CaptureResult::Captured {
        capture: Capture {
            created_at,
            source_app: source.and_then(|app| app.exe),
            mode,
            representations,
        },
        sequence: final_sequence,
    }
}

fn finish_image_capture(raw: RawImage, pending: PendingCapture, budget: u64) -> CaptureResult {
    match convert_image(raw, budget) {
        Ok(png) => {
            let mut representations = pending.representations;
            representations.clear();
            let produced = pending.produced || !png.is_empty();
            representations.push(Representation {
                uti: UTI_PNG.to_string(),
                data: png,
            });
            finish_capture(
                pending.created_at,
                pending.source,
                pending.mode,
                representations,
                pending.final_sequence,
                produced,
                pending.missing_declared,
            )
        }
        Err(ReadError::OverBudget) => CaptureResult::TooLarge {
            sequence: pending.final_sequence,
        },
        Err(ReadError::Missing) => finish_capture(
            pending.created_at,
            pending.source,
            pending.mode,
            pending.representations,
            pending.final_sequence,
            pending.produced,
            true,
        ),
    }
}

fn dib_candidates(available: &[u32], formats: &Formats, allowed: bool) -> (bool, bool) {
    (
        allowed && available.contains(&formats.dib),
        allowed && available.contains(&formats.dibv5),
    )
}

fn capture_mode(native_text_len: Option<usize>, table: bool, table_mode: TableMode) -> SaveMode {
    match native_text_len {
        Some(_) if table && table_mode == TableMode::TextFirst => SaveMode::TableText,
        Some(len) if !table && len > LARGE_TEXT_THRESHOLD => SaveMode::TextOnly,
        _ => SaveMode::Standard,
    }
}

pub fn capture(
    settings: &Settings,
    source: Option<FrontmostApp>,
    expected_sequence: u32,
    initial: &InitialOwnerEvidence,
) -> CaptureResult {
    let Some(board) = Board::open(None) else {
        if !sequence_matches(expected_sequence) {
            return CaptureResult::Stale;
        }
        return CaptureResult::ReadFailed {
            sequence: expected_sequence,
        };
    };
    if !sequence_matches(expected_sequence) {
        return CaptureResult::Stale;
    }
    let board = HeldBoard::new(board, expected_sequence);
    let created_at = now_millis();
    let formats = Formats::register();
    let owner_win_before = owner_window();
    let owner_pid_before = owner_win_before.map(|hwnd| process::window_pid(hwnd.0 as isize));
    let own_owner =
        is_own_owner_window(owner_win_before) && owner_pid_before == Some(process::own_pid());
    let own = last_write();
    if own_owner {
        if own
            .as_ref()
            .is_some_and(|write| write.sequence == expected_sequence)
        {
            return held_capture_result(&board, |sequence| CaptureResult::Empty { sequence });
        }
    } else if owner_pid_before == Some(process::own_pid()) {
        return held_capture_result(&board, |sequence| CaptureResult::Empty { sequence });
    }
    let Ok(owner) = checked_owner(initial, owner_pid_before, settings) else {
        return held_capture_result(&board, |sequence| CaptureResult::Empty { sequence });
    };
    if !owner_allowed(settings, owner.as_ref(), own_owner) {
        return held_capture_result(&board, |sequence| CaptureResult::Empty { sequence });
    }
    let budget = settings.max_entry_bytes();
    let mut available =
        match allowed_formats_under_board(settings, &formats, own_owner, own.as_ref()) {
            Ok(Some(available)) => available,
            Ok(None) => {
                return held_capture_result(&board, |sequence| CaptureResult::Empty { sequence });
            }
            Err(()) => {
                return held_capture_result(&board, |sequence| CaptureResult::ReadFailed {
                    sequence,
                });
            }
        };
    if let Some(own) = own_add_only_evidence(own.as_ref(), own_owner, Some(expected_sequence)) {
        available = filter_own_content(available, own, &formats, budget);
    }
    let has = |format: u32| available.contains(&format);
    let text_format = formats.text_format(&available, settings).ok();
    let rtf = has(formats.rtf) && !settings.excludes_format("rtf");
    let html = has(formats.html) && !settings.excludes_format("html");
    let png = has(formats.png) && !settings.excludes_format("png");
    let (dib, dibv5) = dib_candidates(&available, &formats, !settings.excludes_format("dib"));
    let tiff_format = CF_TIFF.0 as u32;
    let tiff = has(tiff_format) && !settings.excludes_format("tiff");
    if text_format.is_none() && !rtf && !html && !png && !dib && !dibv5 && !tiff {
        return held_capture_result(&board, |sequence| CaptureResult::Empty { sequence });
    }

    // During an add-only external update the clipboard owner is still our
    // persistent window, so use the foreground snapshot as the source.
    let source = capture_source(if own_owner { None } else { owner.clone() }, source);
    let has_wps = formats.wps_spreadsheet != 0 && available.contains(&formats.wps_spreadsheet);
    let table = table_source_fast(source.as_ref(), has_wps);

    let mut produced = false;
    let mut missing_declared = false;
    let mut representations = Vec::new();
    let text = match text_format {
        Some(format) => match formats.read_text(format, budget) {
            Ok(text) => {
                if text.is_some() {
                    produced = true;
                }
                text
            }
            Err(ReadError::OverBudget) => {
                return held_capture_result(&board, |sequence| CaptureResult::TooLarge {
                    sequence,
                });
            }
            Err(ReadError::Missing) => {
                missing_declared = true;
                None
            }
        },
        None => None,
    };
    let native_text_len = text.as_ref().map(|text| text.native_text_len);
    let stored_text_len = text.as_ref().map_or(0, |text| text.stored_text_len);
    if let Some(text) = text {
        representations.push(text.representation);
    }

    let mut mode = capture_mode(native_text_len, table, settings.table_mode);

    if mode == SaveMode::Standard {
        let office = table || office_source(source.as_ref());
        let use_image = (text_format.is_none() && !rtf && !html)
            || (!office
                && !rtf
                && representations
                    .first()
                    .is_none_or(|rep| is_image_copy_text(&rep.data)));
        if use_image && (png || dib || dibv5 || tiff) {
            let read_image = || -> Result<RawImage, ReadError> {
                if png {
                    match read_handle(formats.png, budget) {
                        Ok(raw) => return Ok(RawImage::Png(raw)),
                        Err(ReadError::OverBudget) => return Err(ReadError::OverBudget),
                        Err(ReadError::Missing) => {}
                    }
                }
                if dib {
                    match read_handle(formats.dib, budget) {
                        Ok(raw) => return Ok(RawImage::Dib(raw)),
                        Err(ReadError::OverBudget) => return Err(ReadError::OverBudget),
                        Err(ReadError::Missing) => {}
                    }
                }
                if dibv5 {
                    match read_handle(formats.dibv5, budget) {
                        Ok(raw) => return Ok(RawImage::Dib(raw)),
                        Err(ReadError::OverBudget) => return Err(ReadError::OverBudget),
                        Err(ReadError::Missing) => {}
                    }
                }
                if tiff {
                    let raw = read_handle(tiff_format, budget)?;
                    return Ok(RawImage::Tiff(raw));
                }
                Err(ReadError::Missing)
            };
            match read_image() {
                Ok(raw) => {
                    // Verify the owner did not hand off during delayed rendering.
                    // A short-lived source (e.g. clip.exe or a closing dialog)
                    // may legally exit while we hold the clipboard open.
                    if owner_changed_during_read(owner_pid_before, owner_pid()) {
                        return held_capture_result(&board, |sequence| CaptureResult::Empty {
                            sequence,
                        });
                    }
                    let Some(final_sequence) = board.final_sequence() else {
                        return CaptureResult::Stale;
                    };
                    let pending = PendingCapture {
                        created_at,
                        source,
                        mode,
                        representations,
                        final_sequence,
                        produced,
                        missing_declared,
                    };
                    return CaptureResult::Image {
                        image: PendingImage {
                            raw,
                            pending,
                            budget,
                        },
                        sequence: final_sequence,
                    };
                }
                Err(ReadError::OverBudget) => {
                    return held_capture_result(&board, |sequence| CaptureResult::TooLarge {
                        sequence,
                    });
                }
                Err(ReadError::Missing) => {
                    missing_declared = true;
                }
            }
        } else {
            let mut remaining = budget.saturating_sub(stored_text_len as u64);
            let rich = [
                (rtf, formats.rtf, UTI_RTF),
                (html, formats.html, UTI_WINDOWS_CF_HTML),
            ];
            for (allowed, format, uti) in rich {
                if !allowed {
                    continue;
                }
                match read_handle(format, remaining) {
                    Ok(mut data) => {
                        if format == formats.html {
                            if let Some(end) = data.iter().position(|&b| b == 0) {
                                data.truncate(end);
                            }
                        } else {
                            while data.last() == Some(&0) {
                                data.pop();
                            }
                        }
                        if data.is_empty() {
                            continue;
                        }
                        produced = true;
                        remaining = remaining.saturating_sub(data.len() as u64);
                        representations.push(Representation {
                            uti: uti.to_string(),
                            data,
                        });
                    }
                    Err(ReadError::Missing) if native_text_len.is_some() => {
                        missing_declared = true;
                        representations.truncate(1);
                        mode = SaveMode::TextOnly;
                        break;
                    }
                    Err(ReadError::OverBudget) => {
                        return held_capture_result(&board, |sequence| CaptureResult::TooLarge {
                            sequence,
                        });
                    }
                    Err(ReadError::Missing) => {
                        missing_declared = true;
                    }
                }
            }
        }
    }

    // The owner cannot change while we hold the board, but verify it did not
    // hand off during delayed rendering (short-lived owners may legally exit).
    if owner_changed_during_read(owner_pid_before, owner_pid()) {
        return held_capture_result(&board, |sequence| CaptureResult::Empty { sequence });
    }
    let Some(final_sequence) = board.final_sequence() else {
        return CaptureResult::Stale;
    };
    drop(board);

    finish_capture(
        created_at,
        source,
        mode,
        representations,
        final_sequence,
        produced,
        missing_declared,
    )
}

fn owner_changed_during_read(before: Option<u32>, after: Option<u32>) -> bool {
    after.is_some() && after != before
}

fn set_bytes(format: u32, bytes: &[u8]) -> bool {
    unsafe {
        let flags = if bytes.is_empty() {
            GMEM_MOVEABLE | GMEM_ZEROINIT
        } else {
            GMEM_MOVEABLE
        };
        let Ok(handle) = GlobalAlloc(flags, bytes.len().max(1)) else {
            return false;
        };
        let Some(mut guard) = GlobalLockGuard::lock(handle) else {
            let _ = windows::Win32::Foundation::GlobalFree(Some(handle));
            return false;
        };
        if !bytes.is_empty() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), guard.as_mut_ptr(), bytes.len());
        }
        drop(guard);
        if SetClipboardData(format, Some(HANDLE(handle.0))).is_err() {
            let _ = windows::Win32::Foundation::GlobalFree(Some(handle));
            return false;
        }
        true
    }
}

fn cached_privacy_markers() -> Result<[u32; 3], PasteOutcome> {
    static CACHED: LazyLock<Result<[u32; 3], PasteOutcome>> =
        LazyLock::new(|| privacy_markers(register));
    *CACHED
}

fn privacy_markers(register_format: impl Fn(&str) -> u32) -> Result<[u32; 3], PasteOutcome> {
    let [history, cloud] = DWORD_ZERO_OPT_OUT_FORMATS.map(&register_format);
    let markers = [register_format(EXCLUDE_MONITOR), history, cloud];
    if markers.contains(&0) {
        return Err(PasteOutcome::Failed);
    }
    Ok(markers)
}

fn write_privacy_markers(
    markers: [u32; 3],
    mut publish: impl FnMut(u32, &[u8]) -> bool,
) -> (bool, Vec<u32>) {
    let mut written = Vec::with_capacity(markers.len());
    for format in markers {
        if !publish(format, &0u32.to_le_bytes()) {
            return (false, written);
        }
        written.push(format);
    }
    (true, written)
}

fn written_marker_records(markers: [u32; 3], written: &[u32]) -> Vec<WrittenMarker> {
    let names = [
        EXCLUDE_MONITOR,
        DWORD_ZERO_OPT_OUT_FORMATS[0],
        DWORD_ZERO_OPT_OUT_FORMATS[1],
    ];
    let value = 0u32.to_le_bytes().to_vec();
    markers
        .into_iter()
        .zip(names)
        .filter(|(format, _)| written.contains(format))
        .map(|(format, name)| WrittenMarker {
            format,
            name: name.to_string(),
            value: value.clone(),
        })
        .collect()
}

/// EmptyClipboard changes the sequence even if publishing the payload then fails.
pub struct WriteReceipt {
    pub sequence: u32,
    pub published: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayOrigin {
    History,
    Synthesized,
    NativeClipboardUtf16,
}

pub struct PreparedWrite {
    entries: Vec<(WrittenContent, Vec<u8>)>,
    dib_image_hash: Option<[u8; 32]>,
}

#[cfg(test)]
fn prepare_content(formats: &Formats, representations: &[Representation]) -> PreparedWrite {
    let owned = representations
        .iter()
        .map(|rep| Representation {
            uti: rep.uti.clone(),
            data: rep.data.clone(),
        })
        .collect();
    prepare_content_with_origin(formats, owned, ReplayOrigin::History).unwrap()
}

fn decode_utf16_le_units(data: &[u8]) -> Result<Vec<u16>, PasteOutcome> {
    let (body, big_endian) = if let Some(rest) = data.strip_prefix(&[0xFE, 0xFF]) {
        (rest, true)
    } else if let Some(rest) = data.strip_prefix(&[0xFF, 0xFE]) {
        (rest, false)
    } else {
        (data, false)
    };
    let mut units = Vec::with_capacity(body.len() / 2 + usize::from(!body.len().is_multiple_of(2)));
    let raw_units = body.chunks_exact(2).map(|pair| {
        if big_endian {
            u16::from_be_bytes([pair[0], pair[1]])
        } else {
            u16::from_le_bytes([pair[0], pair[1]])
        }
    });
    for decoded in char::decode_utf16(raw_units) {
        match decoded {
            Ok('\0') => return Err(PasteOutcome::UnsupportedNullText),
            Ok(ch) => {
                let mut buf = [0u16; 2];
                units.extend_from_slice(ch.encode_utf16(&mut buf));
            }
            Err(_) => units.push(char::REPLACEMENT_CHARACTER as u16),
        }
    }
    if !body.len().is_multiple_of(2) {
        units.push(char::REPLACEMENT_CHARACTER as u16);
    }
    Ok(units)
}

pub fn prepare_content_with_origin(
    formats: &Formats,
    representations: Vec<Representation>,
    origin: ReplayOrigin,
) -> Result<PreparedWrite, PasteOutcome> {
    // Publish rich/image formats before plain text so receivers pick the
    // highest-fidelity representation first, matching macOS replay ordering.
    // Perform all encoding/decoding (especially png_to_dib) BEFORE opening the
    // global clipboard lock so other apps never stall on large images.
    let (plain, rich): (Vec<_>, Vec<_>) = representations
        .into_iter()
        .partition(|rep| clipmini::is_plain_text_uti(&rep.uti));
    let mut entries: Vec<(WrittenContent, Vec<u8>)> = Vec::new();
    let mut dib_image_hash = None;
    let mut wrote_text = false;
    let mut wrote_image = false;
    let mut push = |format: u32, bytes: Vec<u8>| {
        if format == 0 || entries.iter().any(|(entry, _)| entry.format == format) {
            return;
        }
        let normalized = normalized_content(formats, format, &bytes);
        if normalized.is_empty() {
            return;
        }
        let hash = if format == formats.dib {
            dib_image_hash = dib_pixel_evidence(&bytes);
            dib_image_hash.unwrap_or_else(|| hash_bytes(normalized))
        } else {
            hash_bytes(normalized)
        };
        let content = WrittenContent {
            format,
            len: normalized.len(),
            hash,
        };
        entries.push((content, bytes));
    };
    for rep in rich.into_iter().chain(plain) {
        if rep.data.is_empty() {
            continue;
        }
        if clipmini::is_plain_text_uti(&rep.uti) {
            let units: Vec<u16> = match origin {
                ReplayOrigin::History => {
                    if rep.uti == UTI_UTF16_PLAIN_TEXT && rep.data == [0, 0] {
                        continue;
                    }
                    if wrote_text {
                        if rep.uti == UTI_UTF16_PLAIN_TEXT {
                            let _ = decode_utf16_le_units(&rep.data)?;
                        } else {
                            let text = clipmini::model::decode_plain_text(rep);
                            if text.contains('\0') {
                                return Err(PasteOutcome::UnsupportedNullText);
                            }
                        }
                        continue;
                    }
                    if rep.uti == UTI_UTF16_PLAIN_TEXT {
                        decode_utf16_le_units(&rep.data)?
                    } else {
                        let text = clipmini::model::decode_plain_text(rep);
                        if text.contains('\0') {
                            return Err(PasteOutcome::UnsupportedNullText);
                        }
                        text.encode_utf16().collect()
                    }
                }
                ReplayOrigin::Synthesized if rep.uti == clipmini::UTI_UTF8_PLAIN_TEXT => {
                    let text = std::str::from_utf8(&rep.data).map_err(|_| PasteOutcome::Failed)?;
                    if text.contains('\0') {
                        return Err(PasteOutcome::UnsupportedNullText);
                    }
                    text.encode_utf16().collect()
                }
                ReplayOrigin::Synthesized | ReplayOrigin::NativeClipboardUtf16 => {
                    if rep.uti != UTI_UTF16_PLAIN_TEXT || !rep.data.len().is_multiple_of(2) {
                        return Err(PasteOutcome::Failed);
                    }
                    let units: Vec<_> = rep
                        .data
                        .chunks_exact(2)
                        .map(|p| u16::from_le_bytes([p[0], p[1]]))
                        .collect();
                    if units.contains(&0) {
                        return Err(PasteOutcome::UnsupportedNullText);
                    }
                    units
                }
            };
            if wrote_text || units.is_empty() {
                continue;
            }
            let mut bytes = Vec::with_capacity((units.len() + 1) * 2);
            for &unit in &units {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            bytes.extend_from_slice(&[0, 0]);
            push(formats.unicode, bytes);
            wrote_text = true;
            if units.len() > i32::MAX as usize {
                continue;
            }
            let len = unsafe { WideCharToMultiByte(CP_ACP, 0, &units, None, PCSTR::null(), None) };
            if len > 0 {
                let mut ansi = vec![0u8; len as usize];
                let written = unsafe {
                    WideCharToMultiByte(CP_ACP, 0, &units, Some(&mut ansi), PCSTR::null(), None)
                };
                if written > 0 {
                    ansi.truncate(written as usize);
                    ansi.push(0);
                    push(formats.ole_text, ansi);
                }
            }
            continue;
        }
        match rep.uti.as_str() {
            UTI_RTF => {
                let mut bytes = rep.data;
                if bytes.last() != Some(&0) {
                    bytes.push(0);
                }
                push(formats.rtf, bytes);
            }
            UTI_WINDOWS_CF_HTML => {
                if rep.data[0] == 0 {
                    continue;
                }
                let mut payload = crate::platform::formats::replay_html(&rep.data);
                if payload.last() != Some(&0) {
                    payload.push(0);
                }
                push(formats.html, payload);
            }
            UTI_PNG if !wrote_image => {
                wrote_image = true;
                let dib = crate::platform::image::png_to_dib(&rep.data);
                push(formats.png, rep.data);
                if let Some(dib) = dib {
                    push(formats.dib, dib);
                }
            }
            _ => {}
        }
    }
    Ok(PreparedWrite {
        entries,
        dib_image_hash,
    })
}

fn matches_written_formats(written: &[u32], available: &[u32]) -> bool {
    let wrote_text =
        written.contains(&(CF_UNICODETEXT.0 as u32)) || written.contains(&(CF_TEXT.0 as u32));
    let wrote_dib = written.contains(&(CF_DIB.0 as u32));
    let text_formats = [CF_UNICODETEXT, CF_TEXT, CF_LOCALE, CF_OEMTEXT].map(|f| f.0 as u32);
    let dib_formats = [CF_BITMAP, CF_DIBV5, CF_PALETTE].map(|f| f.0 as u32);
    written.iter().all(|format| available.contains(format))
        && available.iter().all(|format| {
            written.contains(format)
                || (wrote_text && text_formats.contains(format))
                || (wrote_dib && dib_formats.contains(format))
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VerifyError {
    ForeignFormat,
    Unavailable,
}

fn verify_write_sequence(
    before: u32,
    after: u32,
    written: &[u32],
    mut inspect: impl FnMut() -> Option<(u32, Vec<u32>)>,
) -> Result<u32, VerifyError> {
    if before == after {
        return Ok(after);
    }
    let (verified_sequence, formats) = inspect().ok_or(VerifyError::Unavailable)?;
    if !matches_written_formats(written, &formats) {
        return Err(VerifyError::ForeignFormat);
    }
    Ok(verified_sequence)
}

#[cfg(test)]
fn verified_write_sequence(
    before: u32,
    after: u32,
    written: &[u32],
    inspect: impl FnOnce() -> Option<Vec<u32>>,
) -> Result<u32, PasteOutcome> {
    let mut inspect = Some(inspect);
    verify_write_sequence(before, after, written, || {
        inspect.take()?().map(|formats| (after, formats))
    })
    .map_err(|_| PasteOutcome::CancelClipboardChanged)
}

struct PendingVerify {
    owner: isize,
    before: u32,
    written: Vec<u32>,
}

static HAS_PENDING_VERIFY: AtomicBool = AtomicBool::new(false);
static PENDING_VERIFY: Mutex<Option<PendingVerify>> = Mutex::new(None);

pub(crate) fn has_pending_verify() -> bool {
    HAS_PENDING_VERIFY.load(Ordering::Acquire)
}

fn set_pending_verify(owner: isize, before: u32, written: Vec<u32>) {
    *PENDING_VERIFY.lock().unwrap_or_else(|e| e.into_inner()) = Some(PendingVerify {
        owner,
        before,
        written,
    });
    HAS_PENDING_VERIFY.store(true, Ordering::Release);
}

fn clear_pending_verify() {
    HAS_PENDING_VERIFY.store(false, Ordering::Release);
    *PENDING_VERIFY.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Attempts a single non-blocking reconciliation if a prior write could not
/// reopen the clipboard during verification. Clears the pending state once
/// verified as ours, superseded by another owner, or containing foreign formats.
pub(crate) fn try_reconcile_pending_verify() {
    if !has_pending_verify() || verifying_write() {
        return;
    }
    let Some(pending) = PENDING_VERIFY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|p| (p.owner, p.before, p.written.clone()))
    else {
        HAS_PENDING_VERIFY.store(false, Ordering::Release);
        return;
    };
    let (owner_raw, before, written) = pending;
    if owner_window().map(|h| h.0 as isize) != Some(owner_raw) {
        clear_pending_verify();
        return;
    }
    let Some(board) = Board::open_with(None, 1, Duration::ZERO) else {
        return;
    };
    if owner_window().map(|h| h.0 as isize) != Some(owner_raw) {
        clear_pending_verify();
        return;
    }
    let current = sequence();
    let formats = list_formats();
    let _ = board.close();
    let (Some(current), Some(formats)) = (current, formats) else {
        return;
    };
    if matches_written_formats(&written, &formats) {
        update_last_write_sequence(before, current);
    }
    clear_pending_verify();
}

fn update_last_write_sequence(before: u32, final_sequence: u32) {
    if before != final_sequence {
        let mut last = LAST_WRITE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(write) = last.as_mut().filter(|w| w.sequence == before) {
            write.sequence = final_sequence;
        }
        record_trusted_transition(before, final_sequence);
    }
}

// A synthesised sequence can arrive before the post-close inspection.
// Defer only persistent-owner notifications, so an external replacement
// remains immediately observable and an add-only change is retried.
static VERIFYING: AtomicUsize = AtomicUsize::new(0);

pub fn verifying_write() -> bool {
    VERIFYING.load(Ordering::Acquire) != 0
}

struct Verifying<'a>(&'a crate::runtime::Runtime);

impl Drop for Verifying<'_> {
    fn drop(&mut self) {
        VERIFYING.fetch_sub(1, Ordering::Release);
        self.0.wake_monitor();
    }
}

pub fn write(
    runtime: &crate::runtime::Runtime,
    representations: Vec<Representation>,
    origin: ReplayOrigin,
    validate: impl FnOnce() -> Result<(), PasteOutcome>,
) -> Result<u32, PasteOutcome> {
    let formats = Formats::register();
    let prepared = prepare_content_with_origin(&formats, representations, origin)?;
    if prepared.entries.is_empty() {
        return Err(PasteOutcome::Failed);
    }
    let markers = cached_privacy_markers()?;
    let owner = clipboard_owner_hwnd().ok_or(PasteOutcome::Failed)?;
    let board = Board::open_for_write(Some(owner)).ok_or(PasteOutcome::Failed)?;
    // OpenClipboard already serializes publishers. Only bracket actual
    // publication, never conversion, owner creation, open retries or verification.
    clear_pending_verify();
    let mut written_formats = Vec::new();
    let mut receipt_sequence = None;
    let mut published = false;
    VERIFYING.fetch_add(1, Ordering::AcqRel);
    let _verifying = Verifying(runtime);
    let write_result = runtime.self_write(|| {
        validate()?;
        unsafe { EmptyClipboard() }.map_err(|_| PasteOutcome::Failed)?;
        forget_write();
        let (complete, written_markers) = write_privacy_markers(markers, set_bytes);
        let (did_publish, content_hashes, dib_image_hash) = if complete {
            write_prepared(&formats, &prepared, set_bytes)
        } else {
            (false, Vec::new(), None)
        };
        let sequence = sequence().ok_or(PasteOutcome::Failed)?;
        receipt_sequence = Some(sequence);
        published = did_publish;
        let records = written_marker_records(markers, &written_markers);
        written_formats = written_markers;
        written_formats.extend(content_hashes.iter().map(|content| content.format));
        remember_write(WrittenBoard {
            sequence,
            owner: owner.0 as isize,
            markers: records,
            content_hashes,
            dib_image_hash,
        });
        if !board.close() {
            return Err(PasteOutcome::Failed);
        }
        Ok(WriteReceipt {
            sequence,
            published: did_publish,
        })
    });
    let before = match (write_result, receipt_sequence) {
        (Ok(seq), _) => seq,
        (Err(_), Some(seq)) if !published => seq,
        (Err(error), _) => return Err(error),
    };
    let Some(after) = sequence() else {
        return Err(PasteOutcome::Failed);
    };
    let owner_still_ours = owner_window() == Some(owner);
    if !owner_still_ours {
        return Err(if published {
            PasteOutcome::CancelClipboardChanged
        } else {
            PasteOutcome::Failed
        });
    }
    let verify_result = verify_write_sequence(before, after, &written_formats, || {
        for _ in 0..VERIFY_SEQUENCE_RETRIES {
            let board = Board::open_for_verify(None)?;
            if owner_window() != Some(owner) {
                return None;
            }
            let current = sequence()?;
            let formats = list_formats()?;
            let settled = sequence() == Some(current) && owner_window() == Some(owner);
            let _ = board.close();
            if settled {
                return Some((current, formats));
            }
            if owner_window() != Some(owner) {
                return None;
            }
        }
        None
    });
    match verify_result {
        Ok(final_sequence) => {
            update_last_write_sequence(before, final_sequence);
            if published {
                Ok(final_sequence)
            } else {
                Err(PasteOutcome::Failed)
            }
        }
        Err(VerifyError::ForeignFormat) => Err(if published {
            PasteOutcome::CancelClipboardChanged
        } else {
            PasteOutcome::Failed
        }),
        Err(VerifyError::Unavailable) => {
            if owner_window() == Some(owner) {
                set_pending_verify(owner.0 as isize, before, written_formats);
            }
            Err(if published {
                PasteOutcome::CancelClipboardChanged
            } else {
                PasteOutcome::Failed
            })
        }
    }
}

fn write_prepared(
    formats: &Formats,
    prepared: &PreparedWrite,
    mut publish: impl FnMut(u32, &[u8]) -> bool,
) -> (bool, Vec<WrittenContent>, Option<[u8; 32]>) {
    let mut hashes = Vec::with_capacity(prepared.entries.len());
    let mut dib_written = false;
    for (content, bytes) in &prepared.entries {
        if publish(content.format, bytes) {
            hashes.push(content.clone());
            dib_written |= content.format == formats.dib;
        }
    }
    (
        !hashes.is_empty() && hashes.len() == prepared.entries.len(),
        hashes,
        dib_written.then_some(prepared.dib_image_hash).flatten(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_image_conversion_preserves_board_timestamp() {
        let pending = PendingCapture {
            created_at: 123,
            source: None,
            mode: SaveMode::Standard,
            representations: vec![],
            final_sequence: 22,
            produced: false,
            missing_declared: false,
        };
        let image = PendingImage {
            raw: RawImage::Png(vec![1, 2, 3]),
            pending,
            budget: 3,
        };
        assert_eq!(image.bytes(), 3);
        let CaptureResult::Captured { capture, sequence } = image.finish() else {
            panic!("expected image")
        };
        assert_eq!(capture.created_at, 123);
        assert_eq!(sequence, 22);
    }

    #[test]
    fn retry_wait_is_outside_clipboard_section() {
        let mut count = 0;
        let (guard, ()) = retry_open(
            3,
            || {
                assert!(owns_clipboard_section());
                count += 1;
                (count == 3).then_some(())
            },
            || {
                assert!(!owns_clipboard_section());
                let _guard = SectionGuard::lock();
            },
        )
        .unwrap();
        drop(guard);
        assert_eq!(count, 3);
    }

    #[test]
    fn non_null_owner_is_never_reclassified_as_initially_ownerless() {
        let hwnd = Some(HWND(std::ptr::dangling_mut()));
        for pid in [0, 42] {
            let initial = InitialOwnerEvidence::sample(hwnd, pid);
            assert_eq!(initial.pid(), Some(pid));
            assert_eq!(initial.resolve(None), ProcessIdentity::Indeterminate);
            let settings = Settings {
                excluded_apps: vec!["private".into()],
                ..Default::default()
            };
            assert!(checked_owner(&initial, None, &settings).is_err());
        }
        assert_eq!(
            InitialOwnerEvidence::sample(None, 0).resolve(None),
            ProcessIdentity::NoOwner
        );
    }

    #[test]
    fn file_drop_uses_full_utf16_lengths_and_rejects_bad_reads() {
        use FileDropExclusion::*;
        let settings = Settings {
            excluded_file_types: vec![".pdf".into(), " .DOCX ".into()],
            ..Default::default()
        };
        assert_eq!(
            check_file_drop(&Settings::default(), |_, _| panic!("unnecessary query")),
            Allowed
        );
        assert_eq!(check_file_drop(&settings, |_, _| 0), Indeterminate);
        unsafe {
            let invalid = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, 32).unwrap();
            assert!(!valid_drop_header(invalid));
            let _ = windows::Win32::Foundation::GlobalFree(Some(invalid));
        }
        for bad in [0, 1, 2] {
            assert_eq!(
                check_file_drop(&settings, |i, out| {
                    if i == u32::MAX {
                        return 1;
                    }
                    if bad == 0 {
                        return 0;
                    }
                    if out.is_some() && bad == 1 {
                        return 1;
                    }
                    2
                }),
                Indeterminate
            );
        }
        for len in [1023, 1024, 1056] {
            // Construct a real wide DROPFILES block in movable memory.
            let suffix = "文📄.pdf";
            let file = format!(
                "C:\\{}{}",
                "a".repeat(len - 3 - suffix.encode_utf16().count()),
                suffix
            );
            assert_eq!(file.encode_utf16().count(), len);
            let paths = format!("C:\\first.txt\0{file}\0\0");
            let mut bytes = vec![0u8; 20];
            bytes[0] = 20;
            bytes[16] = 1;
            bytes.extend(paths.encode_utf16().flat_map(u16::to_le_bytes));
            unsafe {
                let block = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).unwrap();
                let dst = GlobalLock(block);
                assert!(!dst.is_null());
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst.cast(), bytes.len());
                let _ = GlobalUnlock(block);
                assert!(valid_drop_header(block));
                let drop = windows::Win32::UI::Shell::HDROP(block.0);
                let result = check_file_drop(&settings, |i, out| DragQueryFileW(drop, i, out));
                let _ = windows::Win32::Foundation::GlobalFree(Some(block));
                assert_eq!(result, Excluded);
            }
        }
    }

    #[test]
    fn native_leading_code_units_survive_storage_and_all_replay_origins() {
        let formats = Formats {
            unicode: 13,
            ole_text: 1,
            ..Default::default()
        };
        for head in [0xfeffu16, 0xfffe] {
            let data: Vec<_> = [head, 65].into_iter().flat_map(u16::to_le_bytes).collect();
            let stored = stored_text(data.clone(), 6).unwrap();
            assert_eq!(stored.native_text_len, 4);
            assert_eq!(stored.stored_text_len, 6);
            assert!(matches!(
                stored_text(data.clone(), 5),
                Err(ReadError::OverBudget)
            ));
            let history = prepare_content_with_origin(
                &formats,
                vec![stored.representation],
                ReplayOrigin::History,
            )
            .unwrap();
            for origin in [
                ReplayOrigin::Synthesized,
                ReplayOrigin::NativeClipboardUtf16,
            ] {
                let rep = Representation {
                    uti: UTI_UTF16_PLAIN_TEXT.into(),
                    data: data.clone(),
                };
                let prepared = prepare_content_with_origin(&formats, vec![rep], origin).unwrap();
                assert_eq!(prepared.entries[0].1, [data.as_slice(), &[0, 0]].concat());
                assert_eq!(prepared.entries[0].1, history.entries[0].1);
            }
            let mut large = vec![65; LARGE_TEXT_THRESHOLD];
            large[..2].copy_from_slice(&head.to_le_bytes());
            let stored = stored_text(large, u64::MAX).unwrap();
            assert_eq!(stored.native_text_len, LARGE_TEXT_THRESHOLD);
            assert_eq!(stored.stored_text_len, LARGE_TEXT_THRESHOLD + 2);
            assert_eq!(
                capture_mode(Some(stored.native_text_len), false, TableMode::TextFirst),
                SaveMode::Standard
            );
            assert_eq!(
                capture_mode(
                    Some(stored.native_text_len + 2),
                    false,
                    TableMode::TextFirst
                ),
                SaveMode::TextOnly
            );
        }
        for origin in [
            ReplayOrigin::History,
            ReplayOrigin::Synthesized,
            ReplayOrigin::NativeClipboardUtf16,
        ] {
            for data in [vec![65, 0, 0, 0, 66, 0], vec![0, 0]] {
                if data.len() == 2 && origin == ReplayOrigin::History {
                    continue;
                }
                let rep = Representation {
                    uti: UTI_UTF16_PLAIN_TEXT.into(),
                    data,
                };
                assert!(matches!(
                    prepare_content_with_origin(&formats, vec![rep], origin),
                    Err(PasteOutcome::UnsupportedNullText)
                ));
            }
        }
    }

    #[test]
    fn unchanged_write_sequence_skips_reopening() {
        let result = verified_write_sequence(3, 3, &[13, 1], || panic!("unexpected reopen"));
        assert_eq!(result, Ok(3));
    }

    #[test]
    fn text_synthesis_uses_the_post_close_sequence() {
        let written = [0xc001, 0xc002, 0xc003, 13, 1];
        let result = verified_write_sequence(3, 5, &written, || {
            Some(vec![0xc001, 0xc002, 0xc003, 13, 1, 16, 7])
        });
        assert_eq!(result, Ok(5));
        assert!(matches_written_formats(&[13], &[13, 1, 16, 7]));
        assert!(matches_written_formats(&[1], &[1, 13, 16, 7]));
    }

    #[test]
    fn dib_synthesis_uses_the_post_close_sequence() {
        let result =
            verified_write_sequence(9, 12, &[0xc004, 8], || Some(vec![0xc004, 8, 2, 17, 9]));
        assert_eq!(result, Ok(12));
    }

    #[test]
    fn external_add_only_format_cancels_the_write() {
        let result = verified_write_sequence(3, 6, &[13, 1], || Some(vec![13, 1, 16, 7, 0xc005]));
        assert_eq!(result, Err(PasteOutcome::CancelClipboardChanged));
    }

    #[test]
    fn synthesis_requires_the_corresponding_published_content() {
        for format in [2, 17, 9] {
            assert!(!matches_written_formats(&[13, 1], &[13, 1, format]));
            assert!(!matches_written_formats(&[0xc004], &[0xc004, format]));
        }
        for format in [13, 1, 16, 7] {
            assert!(!matches_written_formats(&[8], &[8, format]));
        }
    }

    #[test]
    fn unstable_or_incomplete_reopened_board_cancels_the_write() {
        for observed in [None, Some(vec![13, 1, 16, 7])] {
            let result = verified_write_sequence(3, 5, &[0xc001, 13, 1], || observed);
            assert_eq!(result, Err(PasteOutcome::CancelClipboardChanged));
        }
    }

    #[test]
    fn replay_skips_empty_data_and_preserves_rich_then_unicode_then_ansi_order() {
        let formats = Formats {
            unicode: 13,
            ole_text: 1,
            rtf: 100,
            html: 101,
            ..Formats::default()
        };
        let rep = |uti: &str, data: &[u8]| Representation {
            uti: uti.into(),
            data: data.to_vec(),
        };
        let mut reps = vec![
            rep("unknown", b"ignored"),
            rep(UTI_UTF16_PLAIN_TEXT, &[0, 0]),
            rep(UTI_RTF, &[0]),
            rep(UTI_WINDOWS_CF_HTML, &[]),
        ];
        let empty = prepare_content(&formats, &reps);
        assert!(empty.entries.is_empty());
        assert!(!write_prepared(&formats, &empty, |_, _| unreachable!()).0);
        reps.extend([
            rep(clipmini::UTI_UTF8_PLAIN_TEXT, b"Hi"),
            rep(UTI_RTF, br"{\rtf1 Hi}"),
            rep(UTI_RTF, b"duplicate"),
            rep(UTI_WINDOWS_CF_HTML, b"<b>Hi</b>"),
            rep(clipmini::UTI_UTF8_PLAIN_TEXT, b"other"),
        ]);
        let prepared = prepare_content(&formats, &reps);
        let (published, hashes, dib) = write_prepared(&formats, &prepared, |format, bytes| {
            match format {
                13 => assert_eq!(bytes, b"H\0i\0\0\0"),
                1 => assert_eq!(bytes, b"Hi\0"),
                100 => assert_eq!(bytes, b"{\\rtf1 Hi}\0"),
                101 => assert_eq!(
                    crate::platform::formats::fragment(bytes),
                    Some(b"<b>Hi</b>".as_slice())
                ),
                _ => unreachable!(),
            }
            true
        });
        assert!(published && dib.is_none());
        assert_eq!(
            hashes.iter().map(|h| h.format).collect::<Vec<_>>(),
            [100, 101, 13, 1]
        );
        assert_eq!(hashes[2].len, 4);
        assert_eq!(hashes[2].hash, hash_bytes(b"H\0i\0"));
        assert_eq!(hashes[3].len, 2);
        assert_eq!(hashes[3].hash, hash_bytes(b"Hi"));
    }

    #[test]
    fn partial_image_replay_tracks_only_published_formats() {
        let formats = Formats {
            png: 100,
            dib: 8,
            ..Formats::default()
        };
        let data =
            crate::platform::image::encode_png(&image::DynamicImage::new_rgba8(1, 1)).unwrap();
        let prepared = prepare_content(
            &formats,
            &[Representation {
                uti: UTI_PNG.into(),
                data,
            }],
        );
        assert!(prepared.dib_image_hash.is_some());
        for success in [formats.png, formats.dib] {
            let (published, hashes, dib) =
                write_prepared(&formats, &prepared, |format, _| format == success);
            assert!(!published);
            assert_eq!(hashes.len(), 1);
            assert_eq!(hashes[0].format, success);
            assert_eq!(dib.is_some(), success == formats.dib);
        }
    }

    #[test]
    fn spreadsheet_detection_combines_format_declarations_and_executable_names() {
        let xml = ["XML Spreadsheet".to_owned()];
        let wps = ["WPS Spreadsheets 6.0 Format".to_owned()];
        let both = [
            "XML Spreadsheet".to_owned(),
            "wps spreadsheets 6.0 format".to_owned(),
        ];
        for (exe, known_spreadsheet) in [
            (Some(r"C:\Office\EXCEL.EXE"), true),
            (Some(r"C:\Kingsoft\Et.exe"), true),
            (Some("wps.exe"), false),
            (Some("wpp.exe"), false),
            (Some("winword.exe"), false),
            (Some("excel.exe.bak"), false),
            (None, false),
        ] {
            let source = exe.map(|path| FrontmostApp {
                pid: 1,
                identity: Some(path.into()),
                exe: Some(path.into()),
                name: None,
            });
            let source = source.as_ref();
            assert_eq!(table_source(source, &[]), known_spreadsheet, "{exe:?}");
            assert_eq!(table_source(source, &xml), known_spreadsheet, "{exe:?}");
            assert!(table_source(source, &wps), "{exe:?}");
            assert!(table_source(source, &both), "{exe:?}");
        }
    }

    #[test]
    fn replay_requires_all_three_windows_privacy_markers_before_content() {
        let markers = privacy_markers(|name| match name {
            "ExcludeClipboardContentFromMonitorProcessing" => 11,
            "CanIncludeInClipboardHistory" => 12,
            "CanUploadToCloudClipboard" => 13,
            _ => panic!("unexpected marker: {name}"),
        })
        .unwrap();
        let mut published = Vec::new();
        let (complete, written) = write_privacy_markers(markers, |format, bytes| {
            assert_eq!(bytes, [0; 4]);
            published.push(format);
            true
        });
        assert!(complete);
        assert_eq!(written, [11, 12, 13]);
        assert_eq!(published, [11, 12, 13]);
        assert_eq!(privacy_markers(|_| 0), Err(PasteOutcome::Failed));
        let mut attempted = Vec::new();
        let (complete, written) = write_privacy_markers(markers, |format, _| {
            attempted.push(format);
            format != 12
        });
        assert!(!complete);
        assert_eq!(written, [11]);
        assert_eq!(attempted, [11, 12]);
    }

    #[test]
    fn sensitive_markers_never_require_reading_the_plain_text_payload() {
        for name in PRESENCE_OPT_OUT_FORMATS {
            assert!(marker_excludes(name, || panic!("presence alone excludes")));
        }
        for name in DWORD_ZERO_OPT_OUT_FORMATS {
            assert!(marker_excludes(name, || Ok(vec![0; 4])));
            assert!(marker_excludes(name, || Ok(vec![1; 3])));
            assert!(marker_excludes(name, || Err(ReadError::Missing)));
            assert!(!marker_excludes(name, || Ok(1u32.to_le_bytes().to_vec())));
        }
        assert!(!marker_excludes("HTML Format", || panic!(
            "unrelated format"
        )));
    }

    #[test]
    fn current_text_requires_an_allowed_plain_format_even_on_mixed_boards() {
        let formats = Formats {
            unicode: 13,
            ole_text: 1,
            html: 100,
            rtf: 101,
            ..Formats::default()
        };
        let mut settings = Settings {
            excluded_file_types: vec!["HTML Format".into(), "Rich Text Format".into()],
            ..Settings::default()
        };
        assert_eq!(
            formats.text_format(&[], &settings),
            Err(PasteOutcome::NoClipboardText)
        );
        assert_eq!(
            formats.text_format(&[100, 101], &settings),
            Err(PasteOutcome::NoClipboardText)
        );
        assert_eq!(formats.text_format(&[100, 101, 1, 13], &settings), Ok(13));
        assert_eq!(formats.text_format(&[100, 1], &settings), Ok(1));
        settings.excluded_file_types = vec!["CF_UNICODETEXT".into()];
        assert_eq!(
            formats.text_format(&[1, 13, 100], &settings),
            Err(PasteOutcome::ClipboardProtected)
        );
        assert!(!settings.excludes_format("html"));
        assert!(!settings.excludes_format("rtf"));
    }

    #[test]
    fn inaccessible_owner_cannot_inherit_another_program_or_a_window_title() {
        let owner = FrontmostApp {
            pid: 1,
            identity: None,
            exe: None,
            name: Some("Private document title".into()),
        };
        let other = FrontmostApp {
            pid: 2,
            identity: Some("other.exe".into()),
            exe: Some("other.exe".into()),
            name: None,
        };
        assert!(capture_source(Some(owner.clone()), Some(other.clone())).is_none());
        let same_pid = FrontmostApp {
            pid: owner.pid,
            ..other
        };
        assert_eq!(
            capture_source(Some(owner.clone()), Some(same_pid.clone())),
            Some(same_pid)
        );
        assert!(
            capture_source(None, Some(owner))
                .and_then(|app| app.exe)
                .is_none()
        );
    }

    #[test]
    fn exclusions_match_the_owner_even_after_a_focus_change() {
        let settings = Settings {
            excluded_apps: vec!["private.exe".into()],
            ..Settings::default()
        };
        let foreground = FrontmostApp {
            pid: 1,
            identity: None,
            exe: Some("editor.exe".into()),
            name: None,
        };
        let owner = FrontmostApp {
            pid: 2,
            identity: Some(r"C:\Apps\Private.exe".into()),
            exe: None,
            name: None,
        };
        assert!(!excluded_source(&settings, &foreground));
        assert!(excluded_source(&settings, &owner));
    }

    #[test]
    fn utf16_truncates_at_first_nul_ignoring_heap_garbage() {
        let mut raw = Vec::new();
        for unit in "Hi".encode_utf16() {
            raw.extend_from_slice(&unit.to_le_bytes());
        }
        raw.extend_from_slice(&0u16.to_le_bytes());
        // Trailing uninitialized heap bytes after the NUL terminator.
        raw.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let trimmed = text_from_utf16(raw).expect("non-empty text");
        assert_eq!(trimmed, b"H\0i\0");
        assert_eq!(text_from_utf16(vec![0, 0, 0x41, 0x00]), None);
    }

    #[test]
    fn delayed_rendering_sequence_changes_are_accepted_while_the_board_is_held() {
        assert!(open_sequence_matches(40, Some(40)));
        assert!(!open_sequence_matches(40, Some(41)));
        assert!(open_sequence_matches(42, Some(42)));
        assert_eq!(held_sequence(40, Some(40)), HeldSequence::Unchanged);
        assert_eq!(held_sequence(40, Some(43)), HeldSequence::Advanced(43));
        assert_eq!(held_sequence(40, None), HeldSequence::Unavailable);
        assert_eq!(held_sequence(42, Some(42)), HeldSequence::Unchanged);
        assert_eq!(observed_sequence(HeldSequence::Unchanged, 40), Some(40));
        assert_eq!(observed_sequence(HeldSequence::Advanced(43), 40), Some(43));
        assert_eq!(observed_sequence(HeldSequence::Unavailable, 40), None);
    }

    #[test]
    fn sequence_match_waits_once_for_own_section_unless_it_is_already_owned() {
        let checks = Cell::new(0);
        assert!(resolve_sequence_match(
            || {
                checks.set(checks.get() + 1);
                false
            },
            false,
            || {
                checks.set(checks.get() + 1);
                true
            },
        ));
        assert_eq!(checks.get(), 2);

        let mut waited = false;
        assert!(!resolve_sequence_match(
            || false,
            true,
            || {
                waited = true;
                true
            },
        ));
        assert!(!waited);

        assert!(resolve_sequence_match(
            || true,
            false,
            || panic!("fast match must not wait")
        ));
    }

    #[test]
    fn section_guard_marks_ownership_only_while_held() {
        assert!(!owns_clipboard_section());
        {
            let _guard = SectionGuard::lock();
            assert!(owns_clipboard_section());
        }
        assert!(!owns_clipboard_section());
    }

    #[test]
    fn trusted_transition_accepts_only_its_recorded_new_sequence() {
        let transition = Some(SequenceTransition { old: 40, new: 43 });
        assert!(transition_matches(transition, 40, Some(40)));
        assert!(transition_matches(transition, 40, Some(43)));
        assert!(!transition_matches(transition, 40, Some(44)));
        assert!(!transition_matches(transition, 40, Some(42)));
        assert!(!transition_matches(transition, 41, Some(43)));
        assert!(!transition_matches(transition, 40, None));
        assert!(!transition_matches(None, 40, Some(41)));
        assert!(transition_matches(None, 40, Some(40)));

        let mut slot = Some(SequenceTransition { old: 1, new: 2 });
        record_transition(&mut slot, 40, 43);
        assert_eq!(slot, Some(SequenceTransition { old: 40, new: 43 }));
        record_transition(&mut slot, 40, 40);
        assert_eq!(slot, Some(SequenceTransition { old: 40, new: 43 }));
    }

    #[test]
    fn declared_missing_reads_are_retryable_until_content_is_readable() {
        assert!(declared_read_failed(false, true));
        assert!(!declared_read_failed(true, true));
        assert!(!declared_read_failed(false, false));
    }

    #[test]
    fn empty_text_does_not_mask_missing_declared_content() {
        let result = finish_capture(1, None, SaveMode::Standard, Vec::new(), 7, false, true);
        assert!(matches!(result, CaptureResult::ReadFailed { sequence: 7 }));
        let result = finish_capture(1, None, SaveMode::Standard, Vec::new(), 8, false, false);
        assert!(matches!(result, CaptureResult::Empty { sequence: 8 }));
        let empty = Representation {
            uti: UTI_UTF16_PLAIN_TEXT.to_string(),
            data: Vec::new(),
        };
        let result = finish_capture(1, None, SaveMode::Standard, vec![empty], 9, true, true);
        assert!(matches!(result, CaptureResult::ReadFailed { sequence: 9 }));
        let text = Representation {
            uti: UTI_UTF16_PLAIN_TEXT.to_string(),
            data: b"h\0i\0".to_vec(),
        };
        let result = finish_capture(1, None, SaveMode::TextOnly, vec![text], 10, true, true);
        assert!(matches!(
            result,
            CaptureResult::Captured { sequence: 10, .. }
        ));
    }

    #[test]
    fn own_content_hash_ignores_clipboard_terminators_and_padding() {
        let formats = Formats {
            unicode: 13,
            ole_text: 1,
            rtf: 100,
            html: 101,
            ..Formats::default()
        };
        let mut padded = b"H\0i\0".to_vec();
        padded.extend_from_slice(&[0; 8]);
        assert_eq!(
            content_hash(&formats, 13, &padded),
            content_hash(&formats, 13, b"H\0i\0\0\0")
        );
        assert_eq!(
            content_hash(&formats, 1, b"hi\0\0\0"),
            content_hash(&formats, 1, b"hi\0")
        );
        assert_eq!(
            content_hash(&formats, 100, b"{\\rtf}\0\0"),
            content_hash(&formats, 100, b"{\\rtf}\0")
        );
        assert_eq!(
            content_hash(&formats, 101, b"<b>x</b>\0"),
            content_hash(&formats, 101, b"<b>x</b>")
        );
    }

    fn dib_bytes(header_size: usize, width: i32, height: i32, pixels: &[u8]) -> Vec<u8> {
        let mut data = vec![0u8; header_size];
        data[0..4].copy_from_slice(&(header_size as u32).to_le_bytes());
        data[4..8].copy_from_slice(&width.to_le_bytes());
        data[8..12].copy_from_slice(&height.to_le_bytes());
        data[12..14].copy_from_slice(&1u16.to_le_bytes());
        data[14..16].copy_from_slice(&32u16.to_le_bytes());
        data[20..24].copy_from_slice(&(pixels.len() as u32).to_le_bytes());
        data.extend_from_slice(pixels);
        data
    }

    #[test]
    fn filtered_out_dib_is_not_read_but_dibv5_may_fall_back() {
        let formats = Formats {
            dib: 8,
            dibv5: 17,
            ..Formats::default()
        };
        // Own filtering removed CF_DIB while the synthesized CF_DIBV5 stayed.
        assert_eq!(dib_candidates(&[17], &formats, true), (false, true));
        assert_eq!(dib_candidates(&[8], &formats, true), (true, false));
        assert_eq!(dib_candidates(&[8, 17], &formats, true), (true, true));
        assert_eq!(dib_candidates(&[8, 17], &formats, false), (false, false));
        assert_eq!(dib_candidates(&[], &formats, true), (false, false));
    }

    #[test]
    fn synthesized_dibv5_from_own_dib_is_filtered_but_new_image_is_captured() {
        let formats = Formats {
            dib: 8,
            dibv5: 17,
            ..Formats::default()
        };
        let bottom_up = dib_bytes(40, 1, 2, &[1, 0, 0, 255, 2, 0, 0, 255]);
        let top_down_v5 = dib_bytes(124, 1, -2, &[2, 0, 0, 255, 1, 0, 0, 255]);
        let v5 = dib_bytes(124, 1, 2, &[1, 0, 0, 255, 2, 0, 0, 255]);
        let other = dib_bytes(124, 1, 2, &[1, 0, 0, 255, 9, 0, 0, 255]);
        let hash = dib_pixel_evidence(&bottom_up).expect("DIB evidence");
        assert_eq!(dib_pixel_evidence(&v5), Some(hash));
        assert_eq!(dib_pixel_evidence(&top_down_v5), Some(hash));
        assert_ne!(dib_pixel_evidence(&other), Some(hash));

        let mut own = own_write_fixture();
        own.dib_image_hash = Some(hash);
        assert!(own_content_matches(&formats, 17, &v5, &own));
        assert!(!own_content_matches(&formats, 17, &other, &own));
        assert_eq!(
            filter_own_formats(
                vec![17, 100],
                &own,
                &formats,
                |format| match format {
                    17 => Ok(v5.clone()),
                    100 => Ok(b"new".to_vec()),
                    _ => Err(ReadError::Missing),
                },
                |format, bytes| own_content_matches(&formats, format, bytes, &own),
            ),
            vec![100]
        );
        assert_eq!(
            filter_own_formats(
                vec![17],
                &own,
                &formats,
                |_| Ok(other.clone()),
                |format, bytes| own_content_matches(&formats, format, bytes, &own),
            ),
            vec![17]
        );
    }

    #[test]
    fn partial_write_records_only_succeeded_markers_and_content() {
        let markers = [0xc001, 0xc002, 0xc003];
        let records = written_marker_records(markers, &[0xc001]);
        assert_eq!(
            records,
            vec![WrittenMarker {
                format: 0xc001,
                name: EXCLUDE_MONITOR.to_string(),
                value: 0u32.to_le_bytes().to_vec(),
            }]
        );
        let own = WrittenBoard {
            sequence: 60,
            owner: 0x1234,
            markers: records,
            content_hashes: vec![WrittenContent {
                format: 13,
                len: 5,
                hash: hash_bytes(b"hello"),
            }],
            dib_image_hash: None,
        };
        let evidence = leftover_marker_fixture();
        assert!(!opt_out_from_evidence(
            Some(&own),
            true,
            Some(61),
            &evidence[..1]
        ));
        // Markers that were never written are not ours and still exclude.
        assert!(opt_out_from_evidence(
            Some(&own),
            true,
            Some(61),
            &evidence[1..2]
        ));
        let formats = Formats::default();
        let mut matches =
            |format: u32, bytes: &[u8]| own_content_matches(&formats, format, bytes, &own);
        assert_eq!(
            filter_own_formats(
                vec![0xc001, 13, 1, 100],
                &own,
                &formats,
                own_content_reader,
                &mut matches,
            ),
            vec![0xc001, 1, 100]
        );
    }

    fn own_write_fixture() -> WrittenBoard {
        WrittenBoard {
            sequence: 50,
            owner: 0x1234,
            markers: vec![
                WrittenMarker {
                    format: 0xc001,
                    name: EXCLUDE_MONITOR.to_string(),
                    value: 0u32.to_le_bytes().to_vec(),
                },
                WrittenMarker {
                    format: 0xc002,
                    name: DWORD_ZERO_OPT_OUT_FORMATS[0].to_string(),
                    value: 0u32.to_le_bytes().to_vec(),
                },
                WrittenMarker {
                    format: 0xc003,
                    name: DWORD_ZERO_OPT_OUT_FORMATS[1].to_string(),
                    value: 0u32.to_le_bytes().to_vec(),
                },
            ],
            content_hashes: vec![
                WrittenContent {
                    format: 13,
                    len: 5,
                    hash: hash_bytes(b"hello"),
                },
                WrittenContent {
                    format: 1,
                    len: 5,
                    hash: hash_bytes(b"world"),
                },
            ],
            dib_image_hash: None,
        }
    }

    fn own_content_reader(format: u32) -> Result<Vec<u8>, ReadError> {
        match format {
            13 => Ok(b"hello".to_vec()),
            1 => Ok(b"world".to_vec()),
            _ => Err(ReadError::Missing),
        }
    }

    fn leftover_marker_fixture() -> Vec<MarkerEvidence> {
        vec![
            MarkerEvidence::Presence {
                format: 0xc001,
                name: Cow::Borrowed(EXCLUDE_MONITOR),
            },
            MarkerEvidence::Dword {
                format: 0xc002,
                name: Cow::Borrowed(DWORD_ZERO_OPT_OUT_FORMATS[0]),
                value: Some(0u32.to_le_bytes().to_vec()),
            },
            MarkerEvidence::Dword {
                format: 0xc003,
                name: Cow::Borrowed(DWORD_ZERO_OPT_OUT_FORMATS[1]),
                value: Some(0u32.to_le_bytes().to_vec()),
            },
        ]
    }

    #[test]
    fn leftover_replay_markers_do_not_poison_an_add_only_copy() {
        let own = own_write_fixture();
        let markers = leftover_marker_fixture();
        assert!(!opt_out_from_evidence(Some(&own), true, Some(51), &markers));
        // Even a subset of our own markers still matches our prior evidence.
        assert!(!opt_out_from_evidence(
            Some(&own),
            true,
            Some(51),
            &markers[..1]
        ));
        // The unchanged own write is also ignored, not excluded.
        assert!(!opt_out_from_evidence(Some(&own), true, Some(50), &markers));
        // No markers present at all can never exclude.
        assert!(!opt_out_from_evidence(Some(&own), false, Some(51), &[]));
    }

    #[test]
    fn own_add_only_evidence_requires_persistent_owner_and_new_sequence() {
        let own = own_write_fixture();
        assert!(own_add_only_evidence(Some(&own), true, Some(51)).is_some());
        assert!(own_add_only_evidence(Some(&own), true, Some(50)).is_none());
        assert!(own_add_only_evidence(Some(&own), false, Some(51)).is_none());
        let mut ownerless = own.clone();
        ownerless.owner = 0;
        assert!(own_add_only_evidence(Some(&ownerless), true, Some(51)).is_none());
        assert!(own_add_only_evidence(None, true, Some(51)).is_none());
    }

    #[test]
    fn own_content_filtering_removes_only_unchanged_own_formats() {
        let own = own_write_fixture();
        let formats = Formats::default();
        let mut matches =
            |format: u32, bytes: &[u8]| own_content_matches(&formats, format, bytes, &own);
        let available = vec![0xc001, 13, 1, 100];
        assert_eq!(
            filter_own_formats(
                available.clone(),
                &own,
                &formats,
                own_content_reader,
                &mut matches
            ),
            vec![0xc001, 100]
        );
        // An overwritten own format is new external content and stays.
        let changed = |format: u32| match format {
            13 => Ok(b"replaced".to_vec()),
            1 => Ok(b"world".to_vec()),
            _ => Err(ReadError::Missing),
        };
        assert_eq!(
            filter_own_formats(available.clone(), &own, &formats, changed, &mut matches),
            vec![0xc001, 13, 100]
        );
        // A missing own format stays so the capture can retry it.
        let missing = |format: u32| match format {
            13 => Err(ReadError::Missing),
            1 => Ok(b"world".to_vec()),
            _ => Err(ReadError::Missing),
        };
        assert_eq!(
            filter_own_formats(available, &own, &formats, missing, &mut matches),
            vec![0xc001, 13, 100]
        );
        // Old evidence without hashes cannot filter any representation.
        let mut legacy = own.clone();
        legacy.content_hashes.clear();
        assert_eq!(
            filter_own_formats(
                vec![13, 1, 100],
                &legacy,
                &formats,
                own_content_reader,
                &mut matches
            ),
            vec![13, 1, 100]
        );
        // Binary formats compare the written prefix despite GlobalSize padding.
        let padded_own = WrittenBoard {
            content_hashes: vec![WrittenContent {
                format: 200,
                len: 3,
                hash: hash_bytes(b"png"),
            }],
            ..own
        };
        let padded = |format: u32| match format {
            200 => Ok(b"png\0\0".to_vec()),
            _ => Err(ReadError::Missing),
        };
        assert_eq!(
            filter_own_formats(vec![200], &padded_own, &formats, padded, |format, bytes| {
                own_content_matches(&formats, format, bytes, &padded_own)
            }),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn source_sequence_zero_is_unavailable() {
        assert_eq!(sequence_from_raw(0), None);
        assert_eq!(sequence_from_raw(7), Some(7));
    }

    #[test]
    fn production_opt_out_allows_boards_without_markers() {
        assert!(!opt_out(&[], false));
        assert!(!opt_out(&[13, 1], true));
    }

    #[test]
    fn fresh_external_markers_with_identical_values_stay_excluded() {
        let own = own_write_fixture();
        let markers = leftover_marker_fixture();
        // A fresh external write after EmptyClipboard can reuse the same format
        // ids and marker values; it is not our persistent owner window.
        assert!(opt_out_from_evidence(Some(&own), false, Some(51), &markers));
        // Even a coincidentally equal sequence stays excluded for a fresh owner.
        assert!(opt_out_from_evidence(Some(&own), false, Some(50), &markers));
        // A record without a persistent owner cannot whitelist markers.
        let mut ownerless = own.clone();
        ownerless.owner = 0;
        assert!(opt_out_from_evidence(
            Some(&ownerless),
            true,
            Some(51),
            &markers
        ));
    }

    #[test]
    fn foreign_or_changed_markers_stay_excluded() {
        let own = own_write_fixture();
        let markers = leftover_marker_fixture();
        // No previous write.
        assert!(opt_out_from_evidence(None, true, Some(51), &markers));
        // A different marker value.
        let mut changed = markers.clone();
        if let MarkerEvidence::Dword { value, .. } = &mut changed[1] {
            *value = Some(vec![0, 0]);
        }
        assert!(opt_out_from_evidence(Some(&own), true, Some(51), &changed));
        // A missing marker value cannot match our published DWORD zero.
        let mut missing = markers.clone();
        if let MarkerEvidence::Dword { value, .. } = &mut missing[2] {
            *value = None;
        }
        assert!(opt_out_from_evidence(Some(&own), true, Some(51), &missing));
        // A foreign marker name or id.
        let mut foreign = markers.clone();
        foreign.push(MarkerEvidence::Presence {
            format: 0xc009,
            name: Cow::Borrowed("1Password"),
        });
        assert!(opt_out_from_evidence(Some(&own), true, Some(51), &foreign));
        let mut renamed = markers;
        if let MarkerEvidence::Presence { name, .. } = &mut renamed[0] {
            *name = Cow::Borrowed("1Password");
        }
        assert!(opt_out_from_evidence(Some(&own), true, Some(51), &renamed));
    }

    #[test]
    fn unicode_read_cap_handles_unlimited_budget_without_overflow() {
        assert_eq!(unicode_read_cap(1024, u64::MAX), 1024);
        assert_eq!(unicode_read_cap(1024, 10), 12);
        assert_eq!(unicode_read_cap(1024, 11), 12);
        assert_eq!(unicode_read_cap(8, 10), 8);
        assert_eq!(unicode_read_cap(8, 0), 2);
    }

    #[test]
    fn plain_text_paste_allows_own_ui_window_unless_excluded() {
        let own_app = FrontmostApp {
            pid: process::own_pid(),
            identity: Some(r"C:\Apps\clipmini.exe".into()),
            exe: Some(r"C:\Apps\clipmini.exe".into()),
            name: Some("Clipmini".into()),
        };
        let settings = Settings::default();
        assert!(!owner_allowed(&settings, Some(&own_app), false));
        assert!(plain_text_owner_allowed(&settings, Some(&own_app)));
        let excluded = Settings {
            excluded_apps: vec!["clipmini.exe".into()],
            ..Default::default()
        };
        assert!(!plain_text_owner_allowed(&excluded, Some(&own_app)));
    }

    #[test]
    fn image_copy_text_streams_and_matches_url_rules() {
        let utf16 = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(u16::to_le_bytes).collect() };
        assert!(is_image_copy_text(&utf16("")));
        assert!(is_image_copy_text(&utf16("\u{feff}   \t\n")));
        assert!(is_image_copy_text(&utf16("http://example.com/a.png")));
        assert!(is_image_copy_text(&utf16("HTTPS://example.com/a.png  ")));
        assert!(is_image_copy_text(&utf16(
            "\u{feff}  https://example.com/img"
        )));
        assert!(!is_image_copy_text(&utf16("  \u{feff}https://example.com")));
        assert!(!is_image_copy_text(&utf16("https://")));
        assert!(!is_image_copy_text(&utf16("https:///path")));
        assert!(!is_image_copy_text(&utf16("https://?q=1")));
        assert!(!is_image_copy_text(&utf16("https://#frag")));
        assert!(!is_image_copy_text(&utf16("https://example.com extra")));
        assert!(!is_image_copy_text(&utf16("https://example.com\x07")));
        assert!(!is_image_copy_text(&utf16("ftp://example.com/file")));
        assert!(!is_image_copy_text(&utf16(&"plain text ".repeat(50_000))));
        assert!(!is_image_copy_text(&[0x41]));
    }

    #[test]
    fn verify_write_updates_last_write_when_synthesis_advances_sequence() {
        let result = verify_write_sequence(10, 11, &[13, 1], || {
            Some((12, vec![13, 1, 16, 7]))
        });
        assert_eq!(result, Ok(12));
        remember_write(WrittenBoard {
            sequence: 10,
            owner: 0x9999,
            markers: Vec::new(),
            content_hashes: Vec::new(),
            dib_image_hash: None,
        });
        update_last_write_sequence(10, 12);
        assert_eq!(last_write_sequence(), Some(12));
        forget_write();
    }

    #[test]
    fn verify_write_distinguishes_foreign_format_from_transient_contention() {
        assert_eq!(
            verify_write_sequence(10, 11, &[13, 1], || None),
            Err(VerifyError::Unavailable)
        );
        assert_eq!(
            verify_write_sequence(10, 11, &[13, 1], || Some((11, vec![13, 1, 0xc099]))),
            Err(VerifyError::ForeignFormat)
        );
        assert_eq!(
            verify_write_sequence(10, 11, &[13, 1], || Some((12, vec![13, 1, 16, 7]))),
            Ok(12)
        );
    }

    #[test]
    fn short_lived_owner_exit_does_not_drop_capture_but_handoff_does() {
        assert!(!owner_changed_during_read(Some(42), None));
        assert!(!owner_changed_during_read(Some(42), Some(42)));
        assert!(!owner_changed_during_read(None, None));
        assert!(owner_changed_during_read(Some(42), Some(99)));
        assert!(owner_changed_during_read(None, Some(99)));
    }

    #[test]
    fn bounded_copy_truncates_text_before_padding_and_caps_capacity() {
        let mut padded_u16 = b"H\0i\0\0\0".to_vec();
        padded_u16.extend(vec![0xaa; 256]);
        let copied = copy_slice_bounded(&padded_u16, TextReadKind::Utf16, 4).unwrap();
        assert_eq!(copied, b"H\0i\0");
        assert_eq!(copied.capacity(), 4);
        assert_eq!(
            copy_slice_bounded(&padded_u16, TextReadKind::Utf16, 2),
            Err(ReadError::OverBudget)
        );

        let mut padded_html = b"<b>ok</b>\0".to_vec();
        padded_html.extend(vec![0xff; 256]);
        let copied = copy_slice_bounded(&padded_html, TextReadKind::ByteNul, 9).unwrap();
        assert_eq!(copied, b"<b>ok</b>");
        assert_eq!(copied.capacity(), 9);
        assert_eq!(
            copy_slice_bounded(&padded_html, TextReadKind::ByteNul, 8),
            Err(ReadError::OverBudget)
        );
    }

    #[test]
    fn dib_content_hash_reuses_canonical_pixel_evidence() {
        let formats = Formats {
            png: 100,
            dib: 8,
            dibv5: 17,
            ..Formats::default()
        };
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 30, 255]));
        let png = crate::platform::image::encode_png(&image::DynamicImage::ImageRgba8(img)).unwrap();
        let prepared = prepare_content(
            &formats,
            &[Representation {
                uti: UTI_PNG.into(),
                data: png,
            }],
        );
        let dib_entry = prepared
            .entries
            .iter()
            .find(|(content, _)| content.format == formats.dib)
            .unwrap();
        assert_eq!(Some(dib_entry.0.hash), prepared.dib_image_hash);
        let own = WrittenBoard {
            sequence: 1,
            owner: 1,
            markers: Vec::new(),
            content_hashes: vec![dib_entry.0.clone()],
            dib_image_hash: prepared.dib_image_hash,
        };
        assert!(own_content_matches(&formats, formats.dib, &dib_entry.1, &own));
        let mut modified = dib_entry.1.clone();
        modified[40] ^= 0xff;
        assert!(!own_content_matches(&formats, formats.dib, &modified, &own));
    }
}
