//! Win32 clipboard capture and replay.

use std::time::Duration;

use clipmini::{
    Capture, Representation, SaveMode, UTI_PNG, UTI_RTF, UTI_UTF16_PLAIN_TEXT, UTI_WINDOWS_CF_HTML,
    now_millis,
};
use windows::Win32::Foundation::{HANDLE, HGLOBAL};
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
use windows::core::PCSTR;
use windows::core::PCWSTR;

use crate::config::{CaptureProblem, FrontmostApp, Settings, TableMode};

const LARGE_TEXT_THRESHOLD: usize = clipmini::constants::LARGE_TEXT_THRESHOLD_BYTES as usize;
const OPEN_ATTEMPTS: usize = 12;
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(10);

pub const OPT_OUT_FORMATS: &[&str] = &[
    "ExcludeClipboardContentFromMonitorProcessing",
    "CanIncludeInClipboardHistory",
    "CanUploadToCloudClipboard",
    "Clipboard Viewer Ignore",
    "1Password",
    "com.agilebits.onepassword",
    "Bitwarden",
    "KeePassXC",
];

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
}

fn register(name: &str) -> u32 {
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
}

pub fn sequence() -> Option<u32> {
    let value = unsafe { GetClipboardSequenceNumber() };
    (value != 0).then_some(value)
}

struct Board {
    open: bool,
}

impl Board {
    fn open() -> Option<Self> {
        for attempt in 0..OPEN_ATTEMPTS {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Some(Self { open: true });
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
        if self.open {
            let _ = unsafe { CloseClipboard() };
        }
    }
}

fn format_name(format: u32) -> Option<String> {
    let mut buffer = [0u16; 256];
    let len = unsafe { GetClipboardFormatNameW(format, &mut buffer) };
    (len > 0).then(|| String::from_utf16_lossy(&buffer[..len as usize]))
}

fn list_formats() -> Vec<u32> {
    let mut formats = Vec::new();
    let mut format = 0;
    loop {
        format = unsafe { EnumClipboardFormats(format) };
        if format == 0 {
            break;
        }
        formats.push(format);
    }
    formats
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
    if size as u64 > limit {
        return Err(ReadError::OverBudget);
    }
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

fn opt_out(formats: &[u32]) -> bool {
    for &format in formats {
        let Some(name) = format_name(format) else {
            continue;
        };
        if !OPT_OUT_FORMATS
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(&name))
        {
            continue;
        }
        let Ok(data) = read_handle(format, 16) else {
            return true;
        };
        if data.len() >= 4 {
            let value = u32::from_le_bytes(data[..4].try_into().unwrap());
            if value == 0 {
                return true;
            }
        } else {
            return true;
        }
    }
    false
}

fn file_extension(format: u32) -> Option<String> {
    let handle = unsafe { GetClipboardData(format) }.ok()?;
    if handle.0.is_null() {
        return None;
    }
    let hdrop = windows::Win32::UI::Shell::HDROP(handle.0);
    let mut path = [0u16; 1024];
    let len = unsafe { DragQueryFileW(hdrop, 0, Some(&mut path)) };
    if len == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(&path[..len as usize]);
    std::path::Path::new(&path)
        .extension()
        .map(|ext| ext.to_string_lossy().to_string())
}

fn text_from_utf16(data: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = data.to_vec();
    while bytes.len() >= 2 && bytes[bytes.len() - 2..] == [0, 0] {
        bytes.truncate(bytes.len() - 2);
    }
    if bytes.is_empty() {
        return None;
    }
    Some(bytes)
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
    if data.len() % 2 != 0 {
        return false;
    }
    let text = String::from_utf16_lossy(
        &data
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>(),
    );
    let value = text.trim();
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

fn wps_table_source(names: &[String]) -> bool {
    names.iter().any(|name| {
        name.eq_ignore_ascii_case("WPS Spreadsheets 6.0 Format")
            || name.eq_ignore_ascii_case("XML Spreadsheet")
    })
}

fn table_source(source: Option<&FrontmostApp>, wps: bool) -> bool {
    wps || source
        .and_then(|app| app.exe.as_deref())
        .map(|exe| {
            std::path::Path::new(exe)
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| Settings::is_table_source(Some(name)))
        })
        .unwrap_or(false)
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

pub fn capture(
    settings: &Settings,
    source: Option<FrontmostApp>,
) -> Result<Option<Capture>, CaptureProblem> {
    let Some(_board) = Board::open() else {
        return Err(CaptureProblem::ReadFailed);
    };
    let formats = Formats::register();
    let available = list_formats();
    if available.is_empty() {
        return Ok(None);
    }
    if opt_out(&available) {
        return Ok(None);
    }
    let names: Vec<String> = available
        .iter()
        .filter_map(|format| format_name(*format))
        .collect();
    if let Some(extension) = file_extension(formats.hdrop) {
        if settings.excludes_file_extension(&extension) {
            return Ok(None);
        }
    }
    if source.as_ref().is_some_and(|app| {
        settings.excludes_app(app.identity.as_deref()) || settings.excludes_app(app.name.as_deref())
    }) {
        return Ok(None);
    }
    let wps = wps_table_source(&names);
    let table = table_source(source.as_ref(), wps);
    let has = |format: u32| available.iter().any(|value| *value == format);
    let text_format = [formats.unicode, formats.ole_text]
        .into_iter()
        .find(|format| has(*format) && !settings.excludes_format("text"));
    let rtf = has(formats.rtf) && !settings.excludes_format("rtf");
    let html = has(formats.html) && !settings.excludes_format("html");
    let png = has(formats.png) && !settings.excludes_format("png");
    let dib = (has(formats.dib) || has(formats.dibv5)) && !settings.excludes_format("bmp");
    let tiff = has(CF_TIFF.0 as u32) && !settings.excludes_format("tiff");
    if text_format.is_none() && !rtf && !html && !png && !dib && !tiff {
        return Ok(None);
    }

    let budget = settings.max_entry_bytes();
    let mut representations = Vec::new();
    let text = if let Some(format) = text_format {
        match read_handle(format, budget) {
            Ok(data) => {
                let text = if format == formats.unicode {
                    text_from_utf16(&data)
                } else {
                    text_from_ansi(&data)
                };
                text.map(|data| Representation {
                    uti: UTI_UTF16_PLAIN_TEXT.to_string(),
                    data,
                })
            }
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
        let image_copy = text_len.is_some_and(|_| {
            representations
                .first()
                .is_some_and(|rep| is_image_copy_text(&rep.data))
        });
        let use_image = (text_format.is_none() && !rtf && !html)
            || (text_format.is_some() && !office && !rtf && image_copy);
        if use_image && (png || dib || tiff) {
            let data = if png {
                read_handle(formats.png, budget)
            } else if dib {
                read_handle(formats.dib, budget).or_else(|_| read_handle(formats.dibv5, budget))
            } else {
                read_handle(CF_TIFF.0 as u32, budget)
            };
            match data {
                Ok(raw) => {
                    let png = if png {
                        raw
                    } else if dib {
                        crate::platform::image::dib_to_png(&raw)
                            .ok_or(CaptureProblem::ReadFailed)?
                    } else {
                        let image =
                            image::load_from_memory_with_format(&raw, image::ImageFormat::Tiff)
                                .map_err(|_| CaptureProblem::ReadFailed)?;
                        let mut png = std::io::Cursor::new(Vec::new());
                        image
                            .write_to(&mut png, image::ImageFormat::Png)
                            .map_err(|_| CaptureProblem::ReadFailed)?;
                        png.into_inner()
                    };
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
            let rich: Vec<(u32, &str)> =
                [(formats.rtf, UTI_RTF), (formats.html, UTI_WINDOWS_CF_HTML)]
                    .into_iter()
                    .filter(|(format, _)| has(*format))
                    .map(|(format, uti)| (format, uti))
                    .collect();
            for (format, uti) in rich {
                if (uti == UTI_RTF && !rtf) || (uti == UTI_WINDOWS_CF_HTML && !html) {
                    continue;
                }
                match read_handle(format, remaining) {
                    Ok(data) => {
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

    if representations.is_empty() {
        return Ok(None);
    }
    Ok(Some(Capture {
        created_at: now_millis(),
        source_app: source.and_then(|app| app.identity.or(app.name)),
        mode,
        representations,
    }))
}

fn decode_text(rep: &Representation) -> Option<String> {
    if rep.uti == UTI_UTF16_PLAIN_TEXT {
        let units: Vec<u16> = rep
            .data
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        Some(String::from_utf16_lossy(&units))
    } else {
        String::from_utf8(rep.data.clone()).ok()
    }
}

fn set_bytes(format: u32, bytes: &[u8]) -> bool {
    unsafe {
        let Ok(handle) = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1)) else {
            return false;
        };
        let pointer = GlobalLock(handle);
        if pointer.is_null() {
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

pub fn write(representations: &[Representation]) -> Result<u32, String> {
    let formats = Formats::register();
    let Some(_board) = Board::open() else {
        return Err("The clipboard is busy.".into());
    };
    unsafe { EmptyClipboard() }.map_err(|error| error.to_string())?;
    let mut wrote = false;
    for rep in representations {
        match rep.uti.as_str() {
            UTI_UTF16_PLAIN_TEXT => {
                if let Some(text) = decode_text(rep) {
                    let mut utf16: Vec<u16> = text.encode_utf16().collect();
                    let units = utf16.clone();
                    utf16.push(0);
                    let bytes = unsafe {
                        std::slice::from_raw_parts(utf16.as_ptr() as *const u8, utf16.len() * 2)
                    };
                    wrote |= set_bytes(formats.unicode, bytes);
                    let len = unsafe {
                        WideCharToMultiByte(CP_ACP, 0, &units, None, PCSTR::null(), None)
                    };
                    if len > 0 {
                        let mut ansi = vec![0u8; len as usize];
                        let written = unsafe {
                            WideCharToMultiByte(
                                CP_ACP,
                                0,
                                &units,
                                Some(&mut ansi),
                                PCSTR::null(),
                                None,
                            )
                        };
                        if written > 0 {
                            ansi.truncate(written as usize);
                            ansi.push(0);
                            wrote |= set_bytes(formats.ole_text, &ansi);
                        }
                    }
                }
            }
            UTI_RTF => {
                let mut bytes = rep.data.clone();
                bytes.push(0);
                wrote |= set_bytes(formats.rtf, &bytes);
            }
            UTI_WINDOWS_CF_HTML => {
                let payload = if rep.data.starts_with(b"Version:") {
                    rep.data.clone()
                } else {
                    crate::platform::formats::build(&String::from_utf8_lossy(&rep.data))
                };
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
    if !wrote {
        return Err("No supported clipboard format was written.".into());
    }
    // The sequence changes again when the clipboard closes; read it only
    // after releasing ownership so the self-write guard matches what the
    // monitor observes.
    drop(_board);
    Ok(sequence().unwrap_or(0))
}
