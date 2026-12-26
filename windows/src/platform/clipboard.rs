//! Win32 clipboard capture and replay.

use std::cell::Cell;
use std::sync::{LazyLock, Mutex, MutexGuard, mpsc};
use std::time::Duration;

use clipmini::{
    Capture, Representation, SaveMode, UTI_PNG, UTI_RTF, UTI_UTF16_PLAIN_TEXT, UTI_WINDOWS_CF_HTML,
    now_millis,
};
use windows::Win32::Foundation::{
    ERROR_SUCCESS, GetLastError, HANDLE, HGLOBAL, HWND, SetLastError,
};
use windows::Win32::Globalization::{
    CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar, WideCharToMultiByte,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardFormatNameW, GetClipboardSequenceNumber, OpenClipboard, RegisterClipboardFormatW,
    SetClipboardData,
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
use sha2::{Digest, Sha256};

use crate::config::{FrontmostApp, PasteOutcome, Settings, TableMode};
use crate::platform::process;

const LARGE_TEXT_THRESHOLD: usize = clipmini::constants::LARGE_TEXT_THRESHOLD_BYTES as usize;
const OPEN_ATTEMPTS: usize = 12;
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(10);
const WRITE_OPEN_ATTEMPTS: usize = 20;
const WRITE_OPEN_RETRY_DELAY: Duration = Duration::from_millis(25);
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
        let guard = CLIPBOARD_SECTION
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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
}

impl Formats {
    fn register() -> Self {
        Self {
            unicode: CF_UNICODETEXT.0 as u32,
            ole_text: CF_TEXT.0 as u32,
            rtf: register("Rich Text Format"),
            html: register("HTML Format"),
            png: register("PNG"),
            dib: CF_DIB.0 as u32,
            dibv5: CF_DIBV5.0 as u32,
            hdrop: CF_HDROP.0 as u32,
        }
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

    fn read_text(&self, format: u32, budget: u64) -> Result<Option<Representation>, ReadError> {
        let data = read_handle(format, budget)?;
        let text = if format == self.unicode {
            text_from_utf16(data)
        } else {
            text_from_ansi(&data)
        };
        if text
            .as_ref()
            .is_some_and(|bytes| bytes.len() as u64 > budget)
        {
            return Err(ReadError::OverBudget);
        }
        Ok(text.map(|data| Representation {
            uti: UTI_UTF16_PLAIN_TEXT.to_string(),
            data,
        }))
    }
}

fn register(name: &str) -> u32 {
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
}

fn sequence_from_raw(value: u32) -> Option<u32> {
    (value != 0).then_some(value)
}

pub fn sequence() -> Option<u32> {
    sequence_from_raw(unsafe { GetClipboardSequenceNumber() })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SequenceTransition {
    old: u32,
    new: u32,
}

static TRUSTED_TRANSITION: Mutex<Option<SequenceTransition>> = Mutex::new(None);

fn record_transition(slot: &mut Option<SequenceTransition>, old: u32, new: u32) {
    if old != new {
        *slot = Some(SequenceTransition { old, new });
    }
}

fn record_trusted_transition(old: u32, new: u32) {
    record_transition(
        &mut TRUSTED_TRANSITION
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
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
    let transition = *TRUSTED_TRANSITION
        .lock()
        .unwrap_or_else(|e| e.into_inner());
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

struct Board;

impl Board {
    fn open(owner: Option<HWND>) -> Option<Self> {
        Self::open_with(owner, OPEN_ATTEMPTS, OPEN_RETRY_DELAY)
    }

    fn open_for_write(owner: Option<HWND>) -> Option<Self> {
        Self::open_with(owner, WRITE_OPEN_ATTEMPTS, WRITE_OPEN_RETRY_DELAY)
    }

    fn open_with(owner: Option<HWND>, attempts: usize, delay: Duration) -> Option<Self> {
        for attempt in 0..attempts {
            if unsafe { OpenClipboard(owner) }.is_ok() {
                return Some(Self);
            }
            if attempt + 1 < attempts {
                std::thread::sleep(delay);
            }
        }
        None
    }

    fn close(self) -> bool {
        let closed = unsafe { CloseClipboard() }.is_ok();
        std::mem::forget(self);
        closed
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

struct HeldBoard {
    _board: Board,
    expected: u32,
}

impl HeldBoard {
    fn new(board: Board, expected: u32) -> Self {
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

fn unicode_read_cap(size: usize, limit: u64) -> usize {
    usize::try_from(limit).map_or(size, |cap| size.min((cap & !1).saturating_add(2)))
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
    // GlobalSize may include arbitrary padding. Read through at most the
    // first code unit beyond the budget so read_text can detect overflow.
    let size = if format == CF_UNICODETEXT.0 as u32 {
        unicode_read_cap(size, limit)
    } else if size as u64 > limit {
        return Err(ReadError::OverBudget);
    } else {
        size
    };
    let pointer = unsafe { GlobalLock(global) };
    if pointer.is_null() {
        return Err(ReadError::Missing);
    }
    let bytes = unsafe { std::slice::from_raw_parts(pointer as *const u8, size) }.to_vec();
    let _ = unsafe { GlobalUnlock(global) };
    Ok(bytes)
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
    LAST_WRITE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn remember_write(board: WrittenBoard) {
    *LAST_WRITE.lock().unwrap_or_else(|e| e.into_inner()) = Some(board);
}

fn forget_write() {
    *LAST_WRITE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn last_write_sequence() -> Option<u32> {
    last_write().map(|write| write.sequence)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MarkerEvidence {
    Presence {
        format: u32,
        name: String,
    },
    Dword {
        format: u32,
        name: String,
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

fn opt_out_with_own(
    formats: &[u32],
    own: Option<&WrittenBoard>,
    own_owner: bool,
    current_sequence: Option<u32>,
) -> bool {
    // Windows assigns registered (named) clipboard formats IDs in 0xC000..=0xFFFF.
    let mut markers = Vec::new();
    for format in formats.iter().copied().filter(|format| *format >= 0xc000) {
        let Some(name) = format_name(format) else {
            return true;
        };
        if PRESENCE_OPT_OUT_FORMATS
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(&name))
        {
            markers.push(MarkerEvidence::Presence { format, name });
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
                name,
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
    let palette =
        bytes.get(pixel_offset.checked_sub(palette_bytes)?..pixel_offset)?;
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

fn own_content_matches(
    formats: &Formats,
    format: u32,
    bytes: &[u8],
    own: &WrittenBoard,
) -> bool {
    if let Some(record) = own
        .content_hashes
        .iter()
        .find(|record| record.format == format)
    {
        let normalized = normalized_content(formats, format, bytes);
        let matches = if format_has_text_terminator(formats, format) {
            normalized.len() == record.len && hash_bytes(normalized) == record.hash
        } else {
            // Binary formats may carry arbitrary GlobalSize padding after our bytes.
            normalized.len() >= record.len
                && hash_bytes(&normalized[..record.len]) == record.hash
        };
        if matches {
            return true;
        }
    }
    format == formats.dibv5
        && formats.dibv5 != 0
        && own
            .dib_image_hash
            .is_some_and(|hash| dib_pixel_evidence(bytes) == Some(hash))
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
                || (*format == formats.dibv5
                    && formats.dibv5 != 0
                    && own.dib_image_hash.is_some());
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

fn hdrop_excluded(format: u32, settings: &Settings) -> bool {
    if settings.excluded_file_types.is_empty() {
        return false;
    }
    let Ok(handle) = (unsafe { GetClipboardData(format) }) else {
        return false;
    };
    if handle.0.is_null() {
        return false;
    }
    let hdrop = windows::Win32::UI::Shell::HDROP(handle.0);
    let count = unsafe { DragQueryFileW(hdrop, u32::MAX, None) };
    let mut path = [0u16; 1024];
    for index in 0..count {
        let len = unsafe { DragQueryFileW(hdrop, index, Some(&mut path)) };
        if len == 0 {
            continue;
        }
        let file = String::from_utf16_lossy(&path[..len as usize]);
        if let Some(ext) = std::path::Path::new(&file)
            .extension()
            .map(|ext| ext.to_string_lossy())
            && settings.excludes_file_extension(&ext)
        {
            return true;
        }
    }
    false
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
fn text_from_ansi(data: &[u8]) -> Option<Vec<u8>> {
    let end = data
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(data.len());
    let ansi = &data[..end];
    if ansi.is_empty() || ansi.len() > i32::MAX as usize {
        return None;
    }
    let len = unsafe { MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), ansi, None) };
    if len <= 0 {
        return None;
    }
    let mut wide = vec![0u16; len as usize];
    let written = unsafe {
        MultiByteToWideChar(
            CP_ACP,
            MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0),
            ansi,
            Some(&mut wide),
        )
    };
    if written <= 0 {
        return None;
    }
    let mut bytes = Vec::with_capacity(written as usize * 2);
    for unit in &wide[..written as usize] {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    Some(bytes)
}

fn is_image_copy_text(data: &[u8]) -> bool {
    if !data.len().is_multiple_of(2) {
        return false;
    }
    let text = String::from_utf16_lossy(
        &data
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>(),
    );
    let value = text.trim_start_matches('\u{feff}').trim();
    if value.is_empty() {
        return true;
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        && !rest.is_empty()
        && !rest.starts_with(['/', '?', '#'])
        && !rest.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn table_source(source: Option<&FrontmostApp>, names: &[String]) -> bool {
    // XML Spreadsheet can also be advertised by non-spreadsheet applications.
    if names
        .iter()
        .any(|name| name.eq_ignore_ascii_case("WPS Spreadsheets 6.0 Format"))
    {
        return true;
    }
    let executable = source
        .and_then(|app| app.exe.as_deref())
        .and_then(|path| std::path::Path::new(path).file_name())
        .and_then(|name| name.to_str());
    Settings::is_table_source(executable)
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

static CLIPBOARD_OWNER: Mutex<Option<isize>> = Mutex::new(None);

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
    let mut cached = CLIPBOARD_OWNER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(raw) = *cached {
        if valid_owner_window(raw) {
            return Some(HWND(raw as *mut _));
        }
        *cached = None;
    }
    let raw = create_clipboard_owner_window()?;
    if !valid_owner_window(raw) {
        return None;
    }
    *cached = Some(raw);
    Some(HWND(raw as *mut _))
}

/// Non-spawning check: own_owner can only be true after a write initialized
/// Clipmini's persistent clipboard owner window.
fn is_own_owner_window(owner: Option<HWND>) -> bool {
    let Some(owner) = owner else {
        return false;
    };
    let mut cached = CLIPBOARD_OWNER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(raw) = *cached else {
        return false;
    };
    if !valid_owner_window(raw) {
        *cached = None;
        return false;
    }
    owner.0 as isize == raw
}

/// Sample the PID and persistent-owner flag from the same clipboard window.
pub fn notification_owner() -> (Option<u32>, bool) {
    let owner = owner_window();
    let pid = owner
        .map(|hwnd| process::window_pid(hwnd.0 as isize))
        .filter(|&pid| pid != 0);
    (pid, is_own_owner_window(owner))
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

fn owner_app(pid: Option<u32>) -> Option<FrontmostApp> {
    let pid = pid?;
    let exe = process::process_path(pid);
    Some(FrontmostApp {
        pid,
        identity: exe.clone(),
        name: exe
            .as_deref()
            .and_then(|path| process::app_name(std::path::Path::new(path))),
        exe,
    })
}

fn clipboard_owner() -> Option<FrontmostApp> {
    owner_app(owner_pid())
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

fn allowed_formats_under_board(
    settings: &Settings,
    formats: &Formats,
    own_owner: bool,
    own: Option<&WrittenBoard>,
) -> Result<Option<Vec<u32>>, ()> {
    let Some(available) = list_formats() else {
        return Err(());
    };
    if opt_out_with_own(&available, own, own_owner, sequence())
        || (available.contains(&formats.hdrop) && hdrop_excluded(formats.hdrop, settings))
    {
        return Ok(None);
    }
    Ok(Some(available))
}

/// Read only the current plain text, without decoding rich formats or consulting history.
pub fn read_current_plain_text(
    settings: &Settings,
    expected_sequence: u32,
) -> Result<(Representation, u32), PasteOutcome> {
    let _section = SectionGuard::lock();
    let board = Board::open(None).ok_or(PasteOutcome::Failed)?;
    if !sequence_matches(expected_sequence) {
        return Err(PasteOutcome::CancelClipboardChanged);
    }
    let board = HeldBoard::new(board, expected_sequence);
    let formats = Formats::register();
    let own_owner = is_own_owner_window(owner_window());
    if !owner_allowed(settings, clipboard_owner().as_ref(), own_owner) {
        return Err(PasteOutcome::ClipboardProtected);
    }
    let own = last_write();
    let available = allowed_formats_under_board(settings, &formats, own_owner, own.as_ref())
        .map_err(|()| PasteOutcome::Failed)?
        .ok_or(PasteOutcome::ClipboardProtected)?;
    let format = formats.text_format(&available, settings)?;
    let text = formats
        .read_text(format, settings.max_entry_bytes())
        .map_err(|_| PasteOutcome::Failed)?;
    let final_sequence = match board.observe() {
        HeldSequence::Unchanged => expected_sequence,
        HeldSequence::Advanced(sequence) => sequence,
        HeldSequence::Unavailable => return Err(PasteOutcome::CancelClipboardChanged),
    };
    drop(board);
    Ok((text.ok_or(PasteOutcome::NoClipboardText)?, final_sequence))
}

pub enum CaptureResult {
    Captured { capture: Capture, sequence: u32 },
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
    board
        .final_sequence()
        .map_or(CaptureResult::Stale, result)
}

enum RawImage {
    Png(Vec<u8>),
    Dib(Vec<u8>),
    Tiff(Vec<u8>),
}

struct PendingCapture {
    source: Option<FrontmostApp>,
    mode: SaveMode,
    representations: Vec<Representation>,
    final_sequence: u32,
    produced: bool,
    missing_declared: bool,
}

enum LockedCapture {
    Done(CaptureResult),
    ConvertImage { raw: RawImage, pending: PendingCapture },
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
            created_at: now_millis(),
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
            pending.source,
            pending.mode,
            pending.representations,
            pending.final_sequence,
            pending.produced,
            true,
        ),
    }
}

pub fn capture(
    settings: &Settings,
    source: Option<FrontmostApp>,
    expected_sequence: u32,
) -> CaptureResult {
    match capture_locked(settings, source, expected_sequence) {
        LockedCapture::Done(result) => result,
        LockedCapture::ConvertImage { raw, pending } => {
            finish_image_capture(raw, pending, settings.max_entry_bytes())
        }
    }
}

fn dib_candidates(available: &[u32], formats: &Formats, allowed: bool) -> (bool, bool) {
    (
        allowed && available.contains(&formats.dib),
        allowed && available.contains(&formats.dibv5),
    )
}

fn capture_locked(
    settings: &Settings,
    source: Option<FrontmostApp>,
    expected_sequence: u32,
) -> LockedCapture {
    let _section = SectionGuard::lock();
    let Some(board) = Board::open(None) else {
        if !sequence_matches(expected_sequence) {
            return LockedCapture::Done(CaptureResult::Stale);
        }
        return LockedCapture::Done(CaptureResult::ReadFailed {
            sequence: expected_sequence,
        });
    };
    if !sequence_matches(expected_sequence) {
        return LockedCapture::Done(CaptureResult::Stale);
    }
    let board = HeldBoard::new(board, expected_sequence);
    let formats = Formats::register();
    let owner_win_before = owner_window();
    let own_owner = is_own_owner_window(owner_win_before);
    let owner_pid_before = owner_win_before.map(|hwnd| process::window_pid(hwnd.0 as isize));
    let own = last_write();
    if own_owner {
        if own
            .as_ref()
            .is_some_and(|write| write.sequence == expected_sequence)
        {
            return LockedCapture::Done(held_capture_result(&board, |sequence| {
                CaptureResult::Empty { sequence }
            }));
        }
    } else if owner_pid_before == Some(process::own_pid()) {
        return LockedCapture::Done(held_capture_result(&board, |sequence| {
            CaptureResult::Empty { sequence }
        }));
    }
    let owner = owner_app(owner_pid_before);
    if !owner_allowed(settings, owner.as_ref(), own_owner) {
        return LockedCapture::Done(held_capture_result(&board, |sequence| {
            CaptureResult::Empty { sequence }
        }));
    }
    let budget = settings.max_entry_bytes();
    let mut available =
        match allowed_formats_under_board(settings, &formats, own_owner, own.as_ref()) {
            Ok(Some(available)) => available,
            Ok(None) => {
                return LockedCapture::Done(held_capture_result(&board, |sequence| {
                    CaptureResult::Empty { sequence }
                }));
            }
            Err(()) => {
                return LockedCapture::Done(held_capture_result(&board, |sequence| {
                    CaptureResult::ReadFailed { sequence }
                }));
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
    let (dib, dibv5) = dib_candidates(
        &available,
        &formats,
        !settings.excludes_format("dib"),
    );
    let tiff_format = CF_TIFF.0 as u32;
    let tiff = has(tiff_format) && !settings.excludes_format("tiff");
    if text_format.is_none() && !rtf && !html && !png && !dib && !dibv5 && !tiff {
        return LockedCapture::Done(held_capture_result(&board, |sequence| {
            CaptureResult::Empty { sequence }
        }));
    }

    // During an add-only external update the clipboard owner is still our
    // persistent window, so use the foreground snapshot as the source.
    let source = capture_source(if own_owner { None } else { owner.clone() }, source);
    let names: Vec<String> = available
        .iter()
        .filter_map(|format| format_name(*format))
        .collect();
    let table = table_source(source.as_ref(), &names);

    let mut produced = false;
    let mut missing_declared = false;
    let mut representations = Vec::new();
    let text = match text_format {
        Some(format) => match formats.read_text(format, budget) {
            Ok(text) => {
                let text = text.filter(|rep| !rep.data.is_empty());
                if text.is_some() {
                    produced = true;
                }
                text
            }
            Err(ReadError::OverBudget) => {
                return LockedCapture::Done(held_capture_result(&board, |sequence| {
                    CaptureResult::TooLarge { sequence }
                }));
            }
            Err(ReadError::Missing) => {
                missing_declared = true;
                None
            }
        },
        None => None,
    };
    let text_len = text.as_ref().map(|rep| rep.data.len());
    if let Some(text) = text {
        representations.push(text);
    }

    let mut mode = if let Some(len) = text_len {
        if table {
            match settings.table_mode {
                TableMode::TextFirst => SaveMode::TableText,
                TableMode::RichText => SaveMode::Standard,
            }
        } else if len > LARGE_TEXT_THRESHOLD {
            SaveMode::TextOnly
        } else {
            SaveMode::Standard
        }
    } else {
        SaveMode::Standard
    };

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
                    // Verify the owner and record the sequence before releasing
                    // the clipboard lock and converting the image outside it.
                    if owner_pid() != owner_pid_before {
                        return LockedCapture::Done(CaptureResult::Stale);
                    }
                    let Some(final_sequence) = board.final_sequence() else {
                        return LockedCapture::Done(CaptureResult::Stale);
                    };
                    let pending = PendingCapture {
                        source,
                        mode,
                        representations,
                        final_sequence,
                        produced,
                        missing_declared,
                    };
                    return LockedCapture::ConvertImage { raw, pending };
                }
                Err(ReadError::OverBudget) => {
                    return LockedCapture::Done(held_capture_result(&board, |sequence| {
                        CaptureResult::TooLarge { sequence }
                    }));
                }
                Err(ReadError::Missing) => {
                    missing_declared = true;
                }
            }
        } else {
            let mut remaining = budget.saturating_sub(text_len.unwrap_or_default() as u64);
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
                        while data.last() == Some(&0) {
                            data.pop();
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
                    Err(ReadError::Missing) if text_len.is_some() => {
                        missing_declared = true;
                        representations.truncate(1);
                        mode = SaveMode::TextOnly;
                        break;
                    }
                    Err(ReadError::OverBudget) => {
                        return LockedCapture::Done(held_capture_result(&board, |sequence| {
                            CaptureResult::TooLarge { sequence }
                        }));
                    }
                    Err(ReadError::Missing) => {
                        missing_declared = true;
                    }
                }
            }
        }
    }

    // The owner cannot change while we hold the board, but verify it did not
    // vanish or hand off during delayed rendering.
    if owner_pid() != owner_pid_before {
        return LockedCapture::Done(CaptureResult::Stale);
    }
    let Some(final_sequence) = board.final_sequence() else {
        return LockedCapture::Done(CaptureResult::Stale);
    };
    drop(board);

    LockedCapture::Done(finish_capture(
        source,
        mode,
        representations,
        final_sequence,
        produced,
        missing_declared,
    ))
}

fn set_bytes(format: u32, bytes: &[u8]) -> bool {
    unsafe {
        let Ok(handle) = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len().max(1)) else {
            return false;
        };
        let pointer = GlobalLock(handle);
        if pointer.is_null() {
            let _ = windows::Win32::Foundation::GlobalFree(Some(handle));
            return false;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer as *mut u8, bytes.len());
        let _ = GlobalUnlock(handle);
        if SetClipboardData(format, Some(HANDLE(handle.0))).is_err() {
            let _ = windows::Win32::Foundation::GlobalFree(Some(handle));
            return false;
        }
        true
    }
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

struct PreparedWrite {
    entries: Vec<(WrittenContent, Vec<u8>)>,
    dib_image_hash: Option<[u8; 32]>,
}

fn prepare_content(formats: &Formats, representations: &[Representation]) -> PreparedWrite {
    // Publish rich/image formats before plain text so receivers pick the
    // highest-fidelity representation first, matching macOS replay ordering.
    // Perform all encoding/decoding (especially png_to_dib) BEFORE opening the
    // global clipboard lock so other apps never stall on large images.
    let ordered = representations
        .iter()
        .filter(|rep| !clipmini::is_plain_text_uti(&rep.uti))
        .chain(
            representations
                .iter()
                .filter(|rep| clipmini::is_plain_text_uti(&rep.uti)),
        );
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
        if format == formats.dib {
            dib_image_hash = dib_pixel_evidence(&bytes);
        }
        let content = WrittenContent {
            format,
            len: normalized.len(),
            hash: hash_bytes(normalized),
        };
        entries.push((content, bytes));
    };
    for rep in ordered {
        if rep.data.is_empty() {
            continue;
        }
        if clipmini::is_plain_text_uti(&rep.uti) {
            if wrote_text {
                continue;
            }
            let text = clipmini::model::decode_plain_text(Representation {
                uti: rep.uti.clone(),
                data: rep.data.clone(),
            });
            let units: Vec<u16> = text.encode_utf16().take_while(|&unit| unit != 0).collect();
            if units.is_empty() {
                continue;
            }
            let bytes = units
                .iter()
                .copied()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect();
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
                let mut bytes = rep.data.clone();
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
                push(formats.png, rep.data.clone());
                if let Some(dib) = crate::platform::image::png_to_dib(&rep.data) {
                    push(formats.dib, dib);
                }
            }
            _ => {}
        }
    }
    PreparedWrite {
        entries,
        dib_image_hash,
    }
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

fn verified_write_sequence(
    before: u32,
    after: u32,
    written: &[u32],
    inspect: impl FnOnce() -> Option<Vec<u32>>,
) -> Result<u32, PasteOutcome> {
    if before == after {
        return Ok(after);
    }
    let formats = inspect().ok_or(PasteOutcome::CancelClipboardChanged)?;
    if !matches_written_formats(written, &formats) {
        return Err(PasteOutcome::CancelClipboardChanged);
    }
    Ok(after)
}

pub fn write(
    representations: &[Representation],
    validate: impl FnOnce() -> Result<(), PasteOutcome>,
) -> Result<WriteReceipt, PasteOutcome> {
    let formats = Formats::register();
    let prepared = prepare_content(&formats, representations);
    if prepared.entries.is_empty() {
        return Err(PasteOutcome::Failed);
    }
    let _section = SectionGuard::lock();
    let markers = privacy_markers(register)?;
    let Some(owner_hwnd) = clipboard_owner_hwnd() else {
        return Err(PasteOutcome::Failed);
    };
    let board = Board::open_for_write(Some(owner_hwnd)).ok_or(PasteOutcome::Failed)?;
    validate()?;
    unsafe { EmptyClipboard() }.map_err(|_| PasteOutcome::Failed)?;
    // The previous write no longer describes this board even if publishing
    // the payload then fails partway.
    forget_write();
    let (markers_complete, written_markers) = write_privacy_markers(markers, set_bytes);
    let (content_written, content_hashes, dib_image_hash) = if markers_complete {
        write_prepared(&formats, &prepared, set_bytes)
    } else {
        (false, Vec::new(), None)
    };
    let published = markers_complete && content_written;
    // Windows can synthesize additional text and bitmap formats during CloseClipboard.
    let seq_before_close = sequence().ok_or(PasteOutcome::Failed)?;
    if !board.close() {
        return Err(PasteOutcome::Failed);
    }
    if owner_window() != Some(owner_hwnd) {
        return Err(PasteOutcome::CancelClipboardChanged);
    }
    let seq_after_close = sequence().ok_or(PasteOutcome::Failed)?;
    let markers = written_marker_records(markers, &written_markers);
    let mut written_formats = written_markers;
    written_formats.extend(content_hashes.iter().map(|content| content.format));
    // Another writer can add formats without replacing our owner window.
    let inspect = || {
        let board = Board::open(None)?;
        if owner_window() != Some(owner_hwnd) {
            return None;
        }
        let formats = list_formats()?;
        if sequence() != Some(seq_after_close) || owner_window() != Some(owner_hwnd) {
            return None;
        }
        board.close().then_some(formats)
    };
    let final_sequence =
        verified_write_sequence(seq_before_close, seq_after_close, &written_formats, inspect)?;
    remember_write(WrittenBoard {
        sequence: final_sequence,
        owner: owner_hwnd.0 as isize,
        markers,
        content_hashes,
        dib_image_hash,
    });
    Ok(WriteReceipt {
        sequence: final_sequence,
        published,
    })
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
        assert_eq!(
            observed_sequence(HeldSequence::Unchanged, 40),
            Some(40)
        );
        assert_eq!(
            observed_sequence(HeldSequence::Advanced(43), 40),
            Some(43)
        );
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
        let result = finish_capture(None, SaveMode::Standard, Vec::new(), 7, false, true);
        assert!(matches!(result, CaptureResult::ReadFailed { sequence: 7 }));
        let result = finish_capture(None, SaveMode::Standard, Vec::new(), 8, false, false);
        assert!(matches!(result, CaptureResult::Empty { sequence: 8 }));
        let empty = Representation {
            uti: UTI_UTF16_PLAIN_TEXT.to_string(),
            data: Vec::new(),
        };
        let result = finish_capture(None, SaveMode::Standard, vec![empty], 9, true, true);
        assert!(matches!(result, CaptureResult::ReadFailed { sequence: 9 }));
        let text = Representation {
            uti: UTI_UTF16_PLAIN_TEXT.to_string(),
            data: b"h\0i\0".to_vec(),
        };
        let result = finish_capture(None, SaveMode::TextOnly, vec![text], 10, true, true);
        assert!(matches!(result, CaptureResult::Captured { sequence: 10, .. }));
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
        let mut matches = |format: u32, bytes: &[u8]| {
            own_content_matches(&formats, format, bytes, &own)
        };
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
                name: EXCLUDE_MONITOR.to_string(),
            },
            MarkerEvidence::Dword {
                format: 0xc002,
                name: DWORD_ZERO_OPT_OUT_FORMATS[0].to_string(),
                value: Some(0u32.to_le_bytes().to_vec()),
            },
            MarkerEvidence::Dword {
                format: 0xc003,
                name: DWORD_ZERO_OPT_OUT_FORMATS[1].to_string(),
                value: Some(0u32.to_le_bytes().to_vec()),
            },
        ]
    }

    #[test]
    fn leftover_replay_markers_do_not_poison_an_add_only_copy() {
        let own = own_write_fixture();
        let markers = leftover_marker_fixture();
        assert!(!opt_out_from_evidence(
            Some(&own),
            true,
            Some(51),
            &markers
        ));
        // Even a subset of our own markers still matches our prior evidence.
        assert!(!opt_out_from_evidence(
            Some(&own),
            true,
            Some(51),
            &markers[..1]
        ));
        // The unchanged own write is also ignored, not excluded.
        assert!(!opt_out_from_evidence(
            Some(&own),
            true,
            Some(50),
            &markers
        ));
        // No markers present at all can never exclude.
        assert!(!opt_out_from_evidence(
            Some(&own),
            false,
            Some(51),
            &[]
        ));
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
        let mut matches = |format: u32, bytes: &[u8]| {
            own_content_matches(&formats, format, bytes, &own)
        };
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
            filter_own_formats(
                vec![200],
                &padded_own,
                &formats,
                padded,
                |format, bytes| own_content_matches(&formats, format, bytes, &padded_own)
            ),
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
        assert!(opt_out_from_evidence(
            Some(&own),
            false,
            Some(51),
            &markers
        ));
        // Even a coincidentally equal sequence stays excluded for a fresh owner.
        assert!(opt_out_from_evidence(
            Some(&own),
            false,
            Some(50),
            &markers
        ));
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
        assert!(opt_out_from_evidence(
            Some(&own),
            true,
            Some(51),
            &changed
        ));
        // A missing marker value cannot match our published DWORD zero.
        let mut missing = markers.clone();
        if let MarkerEvidence::Dword { value, .. } = &mut missing[2] {
            *value = None;
        }
        assert!(opt_out_from_evidence(
            Some(&own),
            true,
            Some(51),
            &missing
        ));
        // A foreign marker name or id.
        let mut foreign = markers.clone();
        foreign.push(MarkerEvidence::Presence {
            format: 0xc009,
            name: "1Password".to_string(),
        });
        assert!(opt_out_from_evidence(
            Some(&own),
            true,
            Some(51),
            &foreign
        ));
        let mut renamed = markers;
        if let MarkerEvidence::Presence { name, .. } = &mut renamed[0] {
            *name = "1Password".to_string();
        }
        assert!(opt_out_from_evidence(
            Some(&own),
            true,
            Some(51),
            &renamed
        ));
    }

    #[test]
    fn unicode_read_cap_handles_unlimited_budget_without_overflow() {
        assert_eq!(unicode_read_cap(1024, u64::MAX), 1024);
        assert_eq!(unicode_read_cap(1024, 10), 12);
        assert_eq!(unicode_read_cap(1024, 11), 12);
        assert_eq!(unicode_read_cap(8, 10), 8);
        assert_eq!(unicode_read_cap(8, 0), 2);
    }
}
