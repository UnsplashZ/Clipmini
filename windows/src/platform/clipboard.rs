//! Win32 clipboard capture and replay.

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
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_TIFF, CF_UNICODETEXT};
use windows::Win32::UI::Shell::DragQueryFileW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WS_POPUP,
};
use windows::core::PCSTR;
use windows::core::PCWSTR;

use crate::config::{CaptureProblem, FrontmostApp, PasteOutcome, Settings, TableMode};
use crate::platform::process;

const LARGE_TEXT_THRESHOLD: usize = clipmini::constants::LARGE_TEXT_THRESHOLD_BYTES as usize;
const OPEN_ATTEMPTS: usize = 12;
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(10);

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
            ole_text: windows::Win32::System::Ole::CF_TEXT.0 as u32,
            rtf: register("Rich Text Format"),
            html: register("HTML Format"),
            png: register("PNG"),
            dib: CF_DIB.0 as u32,
            dibv5: CF_DIBV5.0 as u32,
            hdrop: CF_HDROP.0 as u32,
        }
    }

    fn text_format(&self, available: &[u32], settings: &Settings) -> Option<u32> {
        if settings.excludes_format("text") {
            return None;
        }
        [self.unicode, self.ole_text]
            .into_iter()
            .find(|format| available.contains(format))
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

pub fn sequence() -> Option<u32> {
    let value = unsafe { GetClipboardSequenceNumber() };
    (value != 0).then_some(value)
}

struct Board;

impl Board {
    fn open(owner: Option<HWND>) -> Option<Self> {
        for attempt in 0..OPEN_ATTEMPTS {
            if unsafe { OpenClipboard(owner) }.is_ok() {
                return Some(Self);
            }
            if attempt + 1 < OPEN_ATTEMPTS {
                std::thread::sleep(OPEN_RETRY_DELAY);
            }
        }
        None
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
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
        size.min((limit as usize & !1) + 2)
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
    let Ok(data) = read() else {
        return true;
    };
    data.get(..4).is_none_or(|bytes| bytes == [0; 4])
}

fn opt_out(formats: &[u32]) -> bool {
    // Windows assigns registered (named) clipboard formats IDs in 0xC000..=0xFFFF.
    formats
        .iter()
        .copied()
        .filter(|format| *format >= 0xc000)
        .any(|format| {
            format_name(format)
                .is_none_or(|name| marker_excludes(&name, || read_handle(format, 16)))
        })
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
    if ansi.is_empty() {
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

pub fn owner_pid() -> Option<u32> {
    let hwnd = owner_window()?;
    Some(process::window_pid(hwnd.0 as isize))
}

fn clipboard_owner() -> Option<FrontmostApp> {
    let pid = owner_pid()?;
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

fn allowed_formats(
    settings: &Settings,
    owner: Option<&FrontmostApp>,
    formats: &Formats,
) -> Option<Vec<u32>> {
    if owner.is_some_and(|app| app.pid == process::own_pid() || excluded_source(settings, app)) {
        return None;
    }
    let available = list_formats()?;
    if available.is_empty()
        || opt_out(&available)
        || (available.contains(&formats.hdrop) && hdrop_excluded(formats.hdrop, settings))
    {
        return None;
    }
    Some(available)
}

/// Read only the current plain text, without decoding rich formats or consulting history.
pub fn read_current_plain_text(
    settings: &Settings,
    expected_sequence: u32,
) -> Result<Option<Representation>, PasteOutcome> {
    let _board = Board::open(None).ok_or(PasteOutcome::Failed)?;
    if sequence() != Some(expected_sequence) {
        return Err(PasteOutcome::CancelClipboardChanged);
    }
    let formats = Formats::register();
    let Some(available) = allowed_formats(settings, clipboard_owner().as_ref(), &formats) else {
        return Ok(None);
    };
    let Some(format) = formats.text_format(&available, settings) else {
        return Ok(None);
    };
    let text = formats
        .read_text(format, settings.max_entry_bytes())
        .map_err(|_| PasteOutcome::Failed)?;
    if sequence() != Some(expected_sequence) {
        return Err(PasteOutcome::CancelClipboardChanged);
    }
    Ok(text)
}

pub fn capture(
    settings: &Settings,
    source: Option<FrontmostApp>,
    expected_sequence: u32,
) -> Result<Option<Capture>, CaptureProblem> {
    let Some(_board) = Board::open(None) else {
        return Err(CaptureProblem::ReadFailed);
    };
    if sequence() != Some(expected_sequence) {
        return Ok(None);
    }
    let owner = clipboard_owner();
    let formats = Formats::register();
    let Some(available) = allowed_formats(settings, owner.as_ref(), &formats) else {
        return Ok(None);
    };
    let source = capture_source(owner, source);
    let names: Vec<String> = available
        .iter()
        .filter_map(|format| format_name(*format))
        .collect();
    let table = table_source(source.as_ref(), &names);
    let has = |format: u32| available.contains(&format);
    let text_format = formats.text_format(&available, settings);
    let rtf = has(formats.rtf) && !settings.excludes_format("rtf");
    let html = has(formats.html) && !settings.excludes_format("html");
    let png = has(formats.png) && !settings.excludes_format("png");
    let dib = (has(formats.dib) || has(formats.dibv5)) && !settings.excludes_format("dib");
    let tiff = has(CF_TIFF.0 as u32) && !settings.excludes_format("tiff");
    if text_format.is_none() && !rtf && !html && !png && !dib && !tiff {
        return Ok(None);
    }

    let budget = settings.max_entry_bytes();
    let mut representations = Vec::new();
    let text = if let Some(format) = text_format {
        match formats.read_text(format, budget) {
            Ok(text) => text,
            Err(ReadError::OverBudget) => return Err(CaptureProblem::TooLarge),
            Err(ReadError::Missing) => None,
        }
    } else {
        None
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
        if use_image && (png || dib || tiff) {
            let read_image = || -> Result<Vec<u8>, ReadError> {
                if png {
                    match read_handle(formats.png, budget) {
                        Ok(raw) => return Ok(raw),
                        Err(ReadError::OverBudget) => return Err(ReadError::OverBudget),
                        Err(ReadError::Missing) => {}
                    }
                }
                if dib {
                    let raw = match read_handle(formats.dib, budget) {
                        Ok(raw) => Ok(raw),
                        Err(ReadError::OverBudget) => Err(ReadError::OverBudget),
                        Err(ReadError::Missing) => read_handle(formats.dibv5, budget),
                    };
                    match raw {
                        Ok(raw) => {
                            let encoded = crate::platform::image::dib_to_png(&raw)
                                .ok_or(ReadError::Missing)?;
                            if encoded.len() as u64 > budget {
                                return Err(ReadError::OverBudget);
                            }
                            return Ok(encoded);
                        }
                        Err(ReadError::OverBudget) => return Err(ReadError::OverBudget),
                        Err(ReadError::Missing) => {}
                    }
                }
                if tiff {
                    let raw = read_handle(CF_TIFF.0 as u32, budget)?;
                    let encoded =
                        crate::platform::image::tiff_to_png(&raw).ok_or(ReadError::Missing)?;
                    if encoded.len() as u64 > budget {
                        return Err(ReadError::OverBudget);
                    }
                    return Ok(encoded);
                }
                Err(ReadError::Missing)
            };
            match read_image() {
                Ok(png) => {
                    representations.clear();
                    representations.push(Representation {
                        uti: UTI_PNG.to_string(),
                        data: png,
                    });
                }
                Err(ReadError::OverBudget) => return Err(CaptureProblem::TooLarge),
                Err(ReadError::Missing) => {}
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
                        remaining = remaining.saturating_sub(data.len() as u64);
                        representations.push(Representation {
                            uti: uti.to_string(),
                            data,
                        });
                    }
                    Err(ReadError::Missing) if text_len.is_some() => {
                        representations.truncate(1);
                        mode = SaveMode::TextOnly;
                        break;
                    }
                    Err(ReadError::OverBudget) => return Err(CaptureProblem::TooLarge),
                    Err(ReadError::Missing) => {}
                }
            }
        }
    }

    if sequence() != Some(expected_sequence) {
        return Ok(None);
    }

    if representations.is_empty() {
        return Ok(None);
    }
    Ok(Some(Capture {
        created_at: now_millis(),
        source_app: source.and_then(|app| app.exe),
        mode,
        representations,
    }))
}

fn set_bytes(format: u32, bytes: &[u8]) -> bool {
    unsafe {
        let Ok(handle) = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1)) else {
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

struct WriteOwner(HWND);

impl Drop for WriteOwner {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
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

fn write_privacy_markers(markers: [u32; 3], mut publish: impl FnMut(u32, &[u8]) -> bool) -> bool {
    markers
        .into_iter()
        .all(|format| publish(format, &0u32.to_le_bytes()))
}

/// EmptyClipboard changes the sequence even if publishing the payload then fails.
pub struct WriteReceipt {
    pub sequence: u32,
    pub published: bool,
}

pub fn write(
    representations: &[Representation],
    validate: impl FnOnce() -> Result<(), PasteOutcome>,
) -> Result<WriteReceipt, PasteOutcome> {
    let formats = Formats::register();
    let markers = privacy_markers(register)?;
    // The built-in STATIC class needs no registration. Drop the board before
    // destroying its message-only owner on this same thread.
    let owner = WriteOwner(
        unsafe {
            CreateWindowExW(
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
            )
        }
        .map_err(|_| PasteOutcome::Failed)?,
    );
    let board = Board::open(Some(owner.0)).ok_or(PasteOutcome::Failed)?;
    validate()?;
    unsafe { EmptyClipboard() }.map_err(|_| PasteOutcome::Failed)?;
    let published =
        write_privacy_markers(markers, set_bytes) && write_content(&formats, representations);
    drop(board);
    // Reject an intervening external writer before accepting the final sequence.
    let sequence = sequence().ok_or(PasteOutcome::Failed)?;
    if owner_window() != Some(owner.0) {
        return Err(PasteOutcome::CancelClipboardChanged);
    }
    Ok(WriteReceipt {
        sequence,
        published,
    })
}

fn write_content(formats: &Formats, representations: &[Representation]) -> bool {
    // Publish rich/image formats before plain text so receivers pick the
    // highest-fidelity representation first, matching macOS replay ordering.
    let ordered = representations
        .iter()
        .filter(|rep| !clipmini::is_plain_text_uti(&rep.uti))
        .chain(
            representations
                .iter()
                .filter(|rep| clipmini::is_plain_text_uti(&rep.uti)),
        );
    let mut wrote = false;
    let mut wrote_text = false;
    for rep in ordered {
        if clipmini::is_plain_text_uti(&rep.uti) {
            if wrote_text {
                continue;
            }
            let text = clipmini::model::decode_plain_text(Representation {
                uti: rep.uti.clone(),
                data: rep.data.clone(),
            });
            let mut utf16: Vec<u16> = text.encode_utf16().collect();
            let units = utf16.clone();
            utf16.push(0);
            let bytes =
                unsafe { std::slice::from_raw_parts(utf16.as_ptr() as *const u8, utf16.len() * 2) };
            wrote |= set_bytes(formats.unicode, bytes);
            let len = unsafe { WideCharToMultiByte(CP_ACP, 0, &units, None, PCSTR::null(), None) };
            if len > 0 {
                let mut ansi = vec![0u8; len as usize];
                let written = unsafe {
                    WideCharToMultiByte(CP_ACP, 0, &units, Some(&mut ansi), PCSTR::null(), None)
                };
                if written > 0 {
                    ansi.truncate(written as usize);
                    ansi.push(0);
                    wrote |= set_bytes(formats.ole_text, &ansi);
                }
            }
            wrote_text = true;
            continue;
        }
        match rep.uti.as_str() {
            UTI_RTF => {
                let mut bytes = rep.data.clone();
                if bytes.last() != Some(&0) {
                    bytes.push(0);
                }
                wrote |= set_bytes(formats.rtf, &bytes);
            }
            UTI_WINDOWS_CF_HTML => {
                let mut payload = crate::platform::formats::replay_html(&rep.data);
                if payload.last() != Some(&0) {
                    payload.push(0);
                }
                wrote |= set_bytes(formats.html, &payload);
            }
            UTI_PNG => {
                wrote |= set_bytes(formats.png, &rep.data);
                if let Some(dib) = crate::platform::image::png_to_dib(&rep.data) {
                    wrote |= set_bytes(formats.dib, &dib);
                }
            }
            _ => {}
        }
    }
    wrote
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(write_privacy_markers(markers, |format, bytes| {
            assert_eq!(bytes, [0; 4]);
            published.push(format);
            true
        }));
        assert_eq!(published, [11, 12, 13]);
        assert_eq!(privacy_markers(|_| 0), Err(PasteOutcome::Failed));
        let mut attempted = Vec::new();
        let result = write_privacy_markers(markers, |format, _| {
            attempted.push(format);
            format != 12
        });
        assert!(!result);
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
        assert_eq!(formats.text_format(&[100, 101], &settings), None);
        assert_eq!(formats.text_format(&[100, 101, 1, 13], &settings), Some(13));
        assert_eq!(formats.text_format(&[100, 1], &settings), Some(1));
        settings.excluded_file_types = vec!["CF_UNICODETEXT".into()];
        assert_eq!(formats.text_format(&[1, 13, 100], &settings), None);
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
}
