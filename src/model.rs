//! Data model shared by capture, storage, and the native interface.
//!
//! Timestamps are Unix epoch milliseconds. This is the unit used by the
//! native pasteboard layer and by retention calculations.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// Central byte, count, pixel, and timer budgets.
pub mod constants {
    pub const KIB: u64 = 1024;
    pub const MIB: u64 = 1024 * KIB;

    /// Upper bound for finite per-entry limits; `0` disables the per-entry cap.
    pub const MAX_CONFIGURABLE_CAPTURE_BYTES: u64 = 256 * MIB;
    pub const MAX_TEXT_CAPTURE_BYTES: u64 = MAX_CONFIGURABLE_CAPTURE_BYTES;
    pub const MAX_STANDARD_CAPTURE_BYTES: u64 = MAX_CONFIGURABLE_CAPTURE_BYTES;
    /// Output limit for text composition and table transformations.
    pub const MAX_TEXT_OUTPUT_BYTES: u64 = 64 * MIB;
    /// Plain text above this size is recorded as text-only by the native
    /// capture policy. Storage itself only distinguishes `Standard` from the
    /// text-only modes.
    pub const LARGE_TEXT_THRESHOLD_BYTES: u64 = 256 * KIB;

    /// How many source bytes of a plain-text representation a summary may
    /// inspect.
    pub const SUMMARY_PREFIX_BYTES: usize = 4 * 1024;
    /// Maximum number of Unicode scalar values retained in a summary.
    pub const SUMMARY_MAX_CHARS: usize = 512;

    pub const DEFAULT_MAX_ENTRIES: usize = 500;
    pub const DEFAULT_MAX_AGE_DAYS: u32 = 7;

    pub const CLIPBOARD_POLL_INTERVAL_MS: u64 = 50;
    pub const SLOW_READ_THRESHOLD_MS: u64 = 2_000;
    pub const MODIFIER_RELEASE_TIMEOUT_MS: u64 = 1_000;

    pub const THUMBNAIL_MAX_EDGE_PX: u32 = 160;
    pub const THUMBNAIL_CACHE_BYTES: usize = 8 * 1024 * 1024;
    pub const OCR_INPUT_MAX_EDGE_PX: u32 = 2_048;
    pub const MAX_IMAGE_PIXELS: u64 = 100_000_000;
}

/// UTF-8 plain text pasteboard representation.
pub const UTI_UTF8_PLAIN_TEXT: &str = "public.utf8-plain-text";
/// UTF-16 plain text in the host's native byte order when no BOM is present.
pub const UTI_UTF16_PLAIN_TEXT: &str = "public.utf16-plain-text";
/// UTF-16 external plain text; big-endian when no BOM is present.
pub const UTI_UTF16_EXTERNAL_PLAIN_TEXT: &str = "public.utf16-external-plain-text";
/// Legacy plain text pasteboard representation; previewed as UTF-8.
pub const UTI_PLAIN_TEXT: &str = "public.plain-text";
/// Deprecated AppKit `NSStringPboardType`; previewed as UTF-8.
pub const UTI_NS_STRING_PBOARD_TYPE: &str = "NSStringPboardType";
pub const UTI_RTF: &str = "public.rtf";
pub const UTI_HTML: &str = "public.html";
pub const UTI_PNG: &str = "public.png";
pub const UTI_TIFF: &str = "public.tiff";
/// Raw Windows CF_HTML bytes, including the CF_HTML header.
pub const UTI_WINDOWS_CF_HTML: &str = "windows.cf-html";

/// Returns whether `uti` is a plain-text representation understood by the
/// summary and text-availability rules.
pub fn is_plain_text_uti(uti: &str) -> bool {
    uti == UTI_UTF8_PLAIN_TEXT
        || uti == UTI_UTF16_PLAIN_TEXT
        || uti == UTI_UTF16_EXTERNAL_PLAIN_TEXT
        || uti == UTI_PLAIN_TEXT
        || uti == UTI_NS_STRING_PBOARD_TYPE
}

/// Returns whether `uti` is a rich-text representation.
pub fn is_rich_text_uti(uti: &str) -> bool {
    uti == UTI_RTF || uti == UTI_HTML || uti == UTI_WINDOWS_CF_HTML
}

/// Returns whether `uti` is an image representation accepted by stage one.
pub fn is_image_uti(uti: &str) -> bool {
    uti == UTI_PNG || uti == UTI_TIFF
}

pub(crate) fn utf16_default_big_endian(uti: &str) -> Option<bool> {
    if uti == UTI_UTF16_PLAIN_TEXT {
        Some(cfg!(target_endian = "big"))
    } else if uti == UTI_UTF16_EXTERNAL_PLAIN_TEXT {
        Some(true)
    } else {
        None
    }
}

/// Splits an optional UTF-16 BOM from `data` and selects the byte order.
/// A BOM always overrides the UTI default.
pub(crate) fn utf16_byte_order(data: &[u8], default_big_endian: bool) -> (&[u8], bool) {
    if let Some(rest) = data.strip_prefix(&[0xFE, 0xFF]) {
        (rest, true)
    } else if let Some(rest) = data.strip_prefix(&[0xFF, 0xFE]) {
        (rest, false)
    } else {
        (data, default_big_endian)
    }
}

/// One pasteboard representation, preserving the exact source bytes and UTI.
///
/// The payload is intentionally not `Clone`; capture and storage move it.
pub struct Representation {
    pub uti: String,
    pub data: Vec<u8>,
}

impl fmt::Debug for Representation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Representation")
            .field("uti", &self.uti)
            .field("data_len", &self.data.len())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum EntryKind {
    Text = 0,
    RichText = 1,
    Image = 2,
}

impl EntryKind {
    pub(crate) const fn code(self) -> i64 {
        match self {
            Self::Text => 0,
            Self::RichText => 1,
            Self::Image => 2,
        }
    }

    pub(crate) const fn from_code(code: i64) -> Option<Self> {
        match code {
            0 => Some(Self::Text),
            1 => Some(Self::RichText),
            2 => Some(Self::Image),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SaveMode {
    Standard = 0,
    TextOnly = 1,
    TableText = 2,
}

impl SaveMode {
    pub(crate) const fn code(self) -> i64 {
        match self {
            Self::Standard => 0,
            Self::TextOnly => 1,
            Self::TableText => 2,
        }
    }

    pub(crate) const fn from_code(code: i64) -> Option<Self> {
        match code {
            0 => Some(Self::Standard),
            1 => Some(Self::TextOnly),
            2 => Some(Self::TableText),
            _ => None,
        }
    }
}

/// A complete capture to store. `created_at` is Unix epoch milliseconds.
///
/// The capture is moved into storage so representation buffers can be
/// encrypted in place without copying their payloads.
pub struct Capture {
    pub created_at: i64,
    pub source_app: Option<String>,
    pub mode: SaveMode,
    pub representations: Vec<Representation>,
}

impl fmt::Debug for Capture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Capture")
            .field("created_at", &self.created_at)
            .field("source_app", &self.source_app)
            .field("mode", &self.mode)
            .field("representations", &self.representations)
            .finish()
    }
}

/// History metadata returned by `History::summaries`.
#[derive(Clone, PartialEq, Eq)]
pub struct EntrySummary {
    pub id: i64,
    pub created_at: i64,
    pub source_app: Option<String>,
    pub kind: EntryKind,
    pub mode: SaveMode,
    pub summary: String,
    pub size_bytes: u64,
    pub has_text: bool,
}

impl fmt::Debug for EntrySummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EntrySummary")
            .field("id", &self.id)
            .field("created_at", &self.created_at)
            .field("source_app", &self.source_app)
            .field("kind", &self.kind)
            .field("mode", &self.mode)
            .field("summary_len", &self.summary.len())
            .field("size_bytes", &self.size_bytes)
            .field("has_text", &self.has_text)
            .finish()
    }
}

/// Hard retention limits. Zero disables the count or age limit; `Some(0)` for
/// `max_bytes` keeps nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retention {
    pub max_entries: usize,
    pub max_age_days: u32,
    /// Optional total history budget. `None` applies only the count and age limits.
    pub max_bytes: Option<u64>,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            max_entries: constants::DEFAULT_MAX_ENTRIES,
            max_age_days: constants::DEFAULT_MAX_AGE_DAYS,
            max_bytes: None,
        }
    }
}

impl Retention {
    pub(crate) fn keeps_nothing(&self) -> bool {
        self.max_bytes == Some(0)
    }
}

/// Current Unix epoch time in milliseconds.
pub fn now_millis() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

pub(crate) struct CaptureMeta {
    pub(crate) kind: EntryKind,
    pub(crate) has_text: bool,
    pub(crate) summary: String,
    pub(crate) charged_bytes: u64,
}

/// Validates selection budgets and derives kind, text availability, summary,
/// and content accounting from the actual representations.
pub(crate) fn inspect_capture(
    representations: &[Representation],
    mode: SaveMode,
) -> Result<CaptureMeta, &'static str> {
    if representations.is_empty() {
        return Err("capture has no representations");
    }
    if representations.iter().any(|rep| rep.uti.is_empty()) {
        return Err("representation UTI is empty");
    }

    let mut payload_bytes = 0u64;
    for rep in representations {
        let len = u64::try_from(rep.data.len()).map_err(|_| "capture is too large")?;
        payload_bytes = payload_bytes
            .checked_add(len)
            .ok_or("capture is too large")?;
    }

    match mode {
        SaveMode::TextOnly | SaveMode::TableText => {
            if representations
                .iter()
                .any(|rep| !is_plain_text_uti(&rep.uti))
            {
                return Err("text modes require plain text representations");
            }
        }
        SaveMode::Standard => {}
    }

    let has_text = representations
        .iter()
        .any(|rep| is_plain_text_uti(&rep.uti));
    let kind = if representations.iter().any(|rep| is_image_uti(&rep.uti)) {
        EntryKind::Image
    } else if representations.iter().any(|rep| is_rich_text_uti(&rep.uti)) {
        EntryKind::RichText
    } else {
        EntryKind::Text
    };

    let summary = summarize(representations);
    let summary_len = u64::try_from(summary.len()).map_err(|_| "capture is too large")?;
    let charged_bytes = payload_bytes
        .checked_add(summary_len)
        .ok_or("capture is too large")?;
    if charged_bytes > i64::MAX as u64 {
        return Err("capture size exceeds storage limits");
    }

    Ok(CaptureMeta {
        kind,
        has_text,
        summary,
        charged_bytes,
    })
}

fn summarize(representations: &[Representation]) -> String {
    for rep in representations {
        if let Some(default_big_endian) = utf16_default_big_endian(&rep.uti) {
            return decode_utf16_prefix(&rep.data, default_big_endian);
        }
        if is_plain_text_uti(&rep.uti) {
            return decode_utf8_prefix(&rep.data);
        }
    }
    String::new()
}

fn decode_utf8_prefix(data: &[u8]) -> String {
    let prefix = &data[..data.len().min(constants::SUMMARY_PREFIX_BYTES)];
    utf8_chars(prefix, prefix.len() < data.len())
        .take(constants::SUMMARY_MAX_CHARS)
        .collect()
}

pub(crate) fn utf8_chars(data: &[u8], capped: bool) -> impl Iterator<Item = char> + '_ {
    let body = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data);
    let mut remaining = body.len();
    body.utf8_chunks().flat_map(move |chunk| {
        let invalid = chunk.invalid();
        remaining -= chunk.valid().len() + invalid.len();
        let split = capped
            && remaining == 0
            && std::str::from_utf8(invalid).is_err_and(|error| error.error_len().is_none());
        chunk
            .valid()
            .chars()
            .chain((!invalid.is_empty() && !split).then_some(char::REPLACEMENT_CHARACTER))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundedTextError {
    NulByte,
    TooLarge,
}

/// Decodes one plain-text representation, stopping immediately if the decoded
/// UTF-8 output would exceed `max_bytes` or contains a NUL byte (`'\0'`).
pub fn decode_plain_text_limited(
    rep: &Representation,
    max_bytes: usize,
) -> Result<String, BoundedTextError> {
    if let Some(default) = utf16_default_big_endian(&rep.uti) {
        let (body, _) = utf16_byte_order(&rep.data, default);
        // Every UTF-16 code unit produces at least 1 UTF-8 byte (surrogate pairs
        // are 2 units -> 4 bytes; an odd trailing byte produces 3-byte U+FFFD).
        let min_bytes = body.len() / 2 + usize::from(!body.len().is_multiple_of(2));
        if min_bytes > max_bytes {
            return Err(BoundedTextError::TooLarge);
        }
        let mut text = String::with_capacity(min_bytes);
        for ch in utf16_chars(&rep.data, default) {
            if ch == '\0' {
                return Err(BoundedTextError::NulByte);
            }
            if ch.len_utf8() > max_bytes - text.len() {
                return Err(BoundedTextError::TooLarge);
            }
            text.push(ch);
        }
        return Ok(text);
    }

    let body = rep.data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&rep.data);
    // Valid UTF-8 keeps `body.len()`; each invalid maximal subpart becomes a
    // 3-byte U+FFFD, so decoded UTF-8 length is never smaller than `body.len()`.
    if body.len() > max_bytes {
        return Err(BoundedTextError::TooLarge);
    }
    if body.contains(&0) {
        return Err(BoundedTextError::NulByte);
    }
    if let Ok(valid) = std::str::from_utf8(body) {
        return Ok(valid.to_owned());
    }
    let mut text = String::with_capacity(body.len());
    for chunk in body.utf8_chunks() {
        let valid = chunk.valid();
        if valid.len() > max_bytes - text.len() {
            return Err(BoundedTextError::TooLarge);
        }
        text.push_str(valid);
        if !chunk.invalid().is_empty() {
            if char::REPLACEMENT_CHARACTER.len_utf8() > max_bytes - text.len() {
                return Err(BoundedTextError::TooLarge);
            }
            text.push(char::REPLACEMENT_CHARACTER);
        }
    }
    Ok(text)
}

/// Decode one complete plain-text representation on the preview worker.
/// Reuse the original buffer for valid UTF-8, including legacy string types.
pub fn decode_plain_text(rep: Representation) -> String {
    if let Some(default) = utf16_default_big_endian(&rep.uti) {
        let mut text = String::with_capacity(rep.data.len() / 2);
        text.extend(utf16_chars(&rep.data, default));
        return text;
    }
    let mut bytes = rep.data;
    if bytes.starts_with(b"\xEF\xBB\xBF") {
        bytes.drain(..3);
    }
    String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

/// Decodes at most 4 KiB of UTF-16. A BOM always overrides the UTI's default
/// byte order; only the native plain-text UTI defaults to host order.
fn decode_utf16_prefix(data: &[u8], default_big_endian: bool) -> String {
    let prefix = &data[..data.len().min(constants::SUMMARY_PREFIX_BYTES)];
    utf16_chars(prefix, default_big_endian)
        .take(constants::SUMMARY_MAX_CHARS)
        .collect()
}

pub(crate) fn utf16_chars(
    data: &[u8],
    default_big_endian: bool,
) -> impl Iterator<Item = char> + '_ {
    let (body, big_endian) = utf16_byte_order(data, default_big_endian);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn text_rep(uti: &str, bytes: Vec<u8>) -> Representation {
        Representation {
            uti: uti.to_owned(),
            data: bytes,
        }
    }

    fn utf16_bytes(text: &str, big_endian: bool) -> Vec<u8> {
        let mut bytes = Vec::new();
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&if big_endian {
                unit.to_be_bytes()
            } else {
                unit.to_le_bytes()
            });
        }
        bytes
    }

    #[test]
    fn malformed_short_summaries_match_full_preview() {
        for (uti, data, expected) in [
            (
                UTI_UTF8_PLAIN_TEXT,
                b"\xef\xbb\xbfA\xffB\xe2\x82Z\xf0\x9f".to_vec(),
                "A�B�Z�",
            ),
            (
                UTI_UTF16_PLAIN_TEXT,
                vec![0xff, 0xfe, b'A', 0, 0, 0xd8, 1],
                "A��",
            ),
            (UTI_UTF16_EXTERNAL_PLAIN_TEXT, vec![0, b'B', 0], "B�"),
            (UTI_UTF16_EXTERNAL_PLAIN_TEXT, vec![0], "�"),
        ] {
            let rep = text_rep(uti, data);
            assert_eq!(summarize(std::slice::from_ref(&rep)), expected);
            assert_eq!(decode_plain_text(rep), expected);
        }
    }

    #[test]
    fn only_a_split_final_utf8_sequence_is_omitted_at_the_byte_cap() {
        let mut data = vec![b'a'; constants::SUMMARY_PREFIX_BYTES - 3];
        data.push(0xff);
        data.extend_from_slice("😀".as_bytes());
        let prefix = &data[..constants::SUMMARY_PREFIX_BYTES];
        assert_eq!(utf8_chars(prefix, true).last(), Some('�'));
        assert_eq!(
            utf8_chars(prefix, true).count(),
            constants::SUMMARY_PREFIX_BYTES - 2
        );
        assert_eq!(
            utf8_chars(prefix, false).count(),
            constants::SUMMARY_PREFIX_BYTES - 1
        );
        assert_eq!(utf8_chars(b"x\xff", true).collect::<String>(), "x�");
        assert_eq!(
            decode_utf8_prefix(&data),
            "a".repeat(constants::SUMMARY_MAX_CHARS)
        );
    }

    #[test]
    fn preview_decodes_past_summary_and_preserves_table_text() {
        let text = "中\tvalue\r\n".repeat(constants::SUMMARY_PREFIX_BYTES);
        let mut external = vec![0xFF, 0xFE];
        external.extend(utf16_bytes(&text, false));
        assert_eq!(
            decode_plain_text(text_rep(UTI_UTF16_EXTERNAL_PLAIN_TEXT, external)),
            text
        );
        let utf8 = b"\xEF\xBB\xBFa\xFFb".to_vec();
        assert_eq!(
            decode_plain_text(text_rep(UTI_UTF8_PLAIN_TEXT, utf8)),
            "a�b"
        );
    }

    #[test]
    fn summary_is_bounded_and_decodes_source_encodings() {
        let long = text_rep(UTI_UTF8_PLAIN_TEXT, vec![b'a'; 10_000]);
        let summary = summarize(std::slice::from_ref(&long));
        assert_eq!(summary.chars().count(), constants::SUMMARY_MAX_CHARS);
        assert!(summary.bytes().all(|b| b == b'a'));

        let mut cut = vec![b'a'; constants::SUMMARY_PREFIX_BYTES - 1];
        cut.extend_from_slice("中".as_bytes());
        cut.extend(std::iter::repeat_n(b'b', 6_000));
        let summary = summarize(&[text_rep(UTI_UTF8_PLAIN_TEXT, cut)]);
        assert_eq!(summary.chars().count(), constants::SUMMARY_MAX_CHARS);
        assert!(summary.bytes().all(|b| b == b'a'));

        let host_big_endian = cfg!(target_endian = "big");
        assert_eq!(
            summarize(&[text_rep(
                UTI_UTF16_PLAIN_TEXT,
                utf16_bytes("原生😀", host_big_endian)
            )]),
            "原生😀"
        );
        assert_eq!(
            summarize(&[text_rep(
                UTI_UTF16_EXTERNAL_PLAIN_TEXT,
                utf16_bytes("外部😀", true)
            )]),
            "外部😀"
        );

        let mut external_le_bom = vec![0xFF, 0xFE];
        external_le_bom.extend_from_slice(&utf16_bytes("小端😀", false));
        assert_eq!(
            summarize(&[text_rep(UTI_UTF16_EXTERNAL_PLAIN_TEXT, external_le_bom)]),
            "小端😀"
        );

        let mut native_be_bom = vec![0xFE, 0xFF];
        native_be_bom.extend_from_slice(&utf16_bytes("大端😀", true));
        assert_eq!(
            summarize(&[text_rep(UTI_UTF16_PLAIN_TEXT, native_be_bom)]),
            "大端😀"
        );

        assert!(is_plain_text_uti(UTI_NS_STRING_PBOARD_TYPE));
        assert_eq!(
            summarize(&[text_rep(UTI_NS_STRING_PBOARD_TYPE, b"legacy text".to_vec())]),
            "legacy text"
        );

        let mut many = vec![0xFF, 0xFE];
        for _ in 0..600 {
            many.extend_from_slice(&0xD83D_u16.to_le_bytes());
            many.extend_from_slice(&0xDE00_u16.to_le_bytes());
        }
        let summary = summarize(&[text_rep(UTI_UTF16_PLAIN_TEXT, many)]);
        assert_eq!(summary.chars().count(), constants::SUMMARY_MAX_CHARS);
        assert!(summary.chars().all(|c| c == '😀'));

        assert_eq!(summarize(&[]), "");
    }

    #[test]
    fn decode_plain_text_limited_enforces_byte_budget_and_nul() {
        // UTF-8 valid, exact boundary and over boundary.
        let utf8 = text_rep(UTI_UTF8_PLAIN_TEXT, b"hello".to_vec());
        assert_eq!(decode_plain_text_limited(&utf8, 5), Ok("hello".into()));
        assert_eq!(
            decode_plain_text_limited(&utf8, 4),
            Err(BoundedTextError::TooLarge)
        );

        // UTF-8 with BOM does not double-strip BOM or count BOM against limit.
        let bom_utf8 = text_rep(UTI_UTF8_PLAIN_TEXT, b"\xEF\xBB\xBF\xEF\xBB\xBFhi".to_vec());
        assert_eq!(
            decode_plain_text_limited(&bom_utf8, 5),
            Ok("\u{feff}hi".into())
        );
        assert_eq!(
            decode_plain_text_limited(&bom_utf8, 4),
            Err(BoundedTextError::TooLarge)
        );

        // UTF-8 malformed byte expands to 3-byte U+FFFD and triggers TooLarge.
        let bad_utf8 = text_rep(UTI_UTF8_PLAIN_TEXT, b"a\xff".to_vec());
        assert_eq!(decode_plain_text_limited(&bad_utf8, 4), Ok("a\u{fffd}".into()));
        assert_eq!(
            decode_plain_text_limited(&bad_utf8, 3),
            Err(BoundedTextError::TooLarge)
        );

        // UTF-8 NUL byte rejected.
        let nul_utf8 = text_rep(UTI_UTF8_PLAIN_TEXT, b"a\0b".to_vec());
        assert_eq!(
            decode_plain_text_limited(&nul_utf8, 10),
            Err(BoundedTextError::NulByte)
        );
        // Oversized UTF-8 rejected before NUL check.
        assert_eq!(
            decode_plain_text_limited(&nul_utf8, 2),
            Err(BoundedTextError::TooLarge)
        );

        // UTF-16 BMP, CJK expansion, surrogate pair, odd byte, and NUL.
        let utf16_ascii = text_rep(UTI_UTF16_PLAIN_TEXT, [vec![0xFF, 0xFE], utf16_bytes("ab", false)].concat());
        assert_eq!(decode_plain_text_limited(&utf16_ascii, 2), Ok("ab".into()));
        assert_eq!(
            decode_plain_text_limited(&utf16_ascii, 1),
            Err(BoundedTextError::TooLarge)
        );

        let utf16_cjk = text_rep(UTI_UTF16_PLAIN_TEXT, utf16_bytes("中", cfg!(target_endian = "big")));
        assert_eq!(decode_plain_text_limited(&utf16_cjk, 3), Ok("中".into()));
        assert_eq!(
            decode_plain_text_limited(&utf16_cjk, 2),
            Err(BoundedTextError::TooLarge)
        );

        let utf16_emoji = text_rep(UTI_UTF16_EXTERNAL_PLAIN_TEXT, utf16_bytes("😀", true));
        assert_eq!(decode_plain_text_limited(&utf16_emoji, 4), Ok("😀".into()));
        assert_eq!(
            decode_plain_text_limited(&utf16_emoji, 3),
            Err(BoundedTextError::TooLarge)
        );

        let utf16_odd = text_rep(UTI_UTF16_EXTERNAL_PLAIN_TEXT, vec![0]);
        assert_eq!(decode_plain_text_limited(&utf16_odd, 3), Ok("\u{fffd}".into()));
        assert_eq!(
            decode_plain_text_limited(&utf16_odd, 2),
            Err(BoundedTextError::TooLarge)
        );

        let utf16_nul = text_rep(UTI_UTF16_EXTERNAL_PLAIN_TEXT, vec![0, b'A', 0, 0]);
        assert_eq!(
            decode_plain_text_limited(&utf16_nul, 10),
            Err(BoundedTextError::NulByte)
        );
    }
}
