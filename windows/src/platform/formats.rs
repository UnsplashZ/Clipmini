//! CF_HTML handling and bounded HTML/RTF plain-text extraction.

use std::collections::HashMap;
use windows::Win32::Globalization::{IsValidCodePage, MB_ERR_INVALID_CHARS, MultiByteToWideChar};

const MAX_TEXT: usize = clipmini::constants::MAX_TEXT_OUTPUT_BYTES as usize;

const CF_HTML_HEADER: &str = "Version:0.9\r\nStartHTML:{:010}\r\nEndHTML:{:010}\r\nStartFragment:{:010}\r\nEndFragment:{:010}\r\nStartSelection:{:010}\r\nEndSelection:{:010}\r\n";
const START_FRAGMENT: &str = "<!--StartFragment-->";
const END_FRAGMENT: &str = "<!--EndFragment-->";

const CF_HTML_HEADER_SCAN_LIMIT: usize = 4096;

fn field(data: &[u8], name: &str) -> Option<usize> {
    // Only the ASCII header before the first `<` needs to be parsed; a
    // clipboard GlobalAlloc block can carry trailing non-UTF-8 bytes past the
    // HTML body, and SourceURL/HTML text must not spoof header fields.
    let cap = data.len().min(CF_HTML_HEADER_SCAN_LIMIT);
    let head_end = data[..cap]
        .iter()
        .position(|&byte| byte == b'<')
        .unwrap_or(cap);
    let header = &data[..head_end];
    let name_bytes = name.as_bytes();
    for line in header.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(rest) = line.strip_prefix(name_bytes) else {
            continue;
        };
        let Some(rest) = rest.strip_prefix(b":") else {
            continue;
        };
        let digits_start = rest.iter().position(|&b| b != b' ').unwrap_or(rest.len());
        let digits_end = rest[digits_start..]
            .iter()
            .position(|b| !b.is_ascii_digit())
            .map_or(rest.len(), |rel| digits_start + rel);
        let digits = std::str::from_utf8(&rest[digits_start..digits_end]).ok()?;
        return digits.parse().ok();
    }
    None
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Extracts the UTF-8 fragment from a CF_HTML payload. If the payload has no
/// CF_HTML header (some applications put raw HTML on the clipboard), it is
/// returned unchanged.
pub fn fragment(data: &[u8]) -> Option<&[u8]> {
    let data = data.split(|byte| *byte == 0).next()?;
    if !data.starts_with(b"Version:") {
        return Some(data);
    }
    let marked = find_subslice(data, START_FRAGMENT.as_bytes()).and_then(|marker| {
        let start = marker.checked_add(START_FRAGMENT.len())?;
        let rel_end = find_subslice(&data[start..], END_FRAGMENT.as_bytes())?;
        let end = start.checked_add(rel_end)?;
        Some(&data[start..end])
    });
    if let (Some(start), Some(end)) = (field(data, "StartFragment"), field(data, "EndFragment"))
        && start <= end
        && end <= data.len()
        && let slice = &data[start..end]
        && std::str::from_utf8(slice).is_ok()
        && marked.is_none_or(|value| value == slice)
    {
        return Some(slice);
    }
    marked.filter(|slice| std::str::from_utf8(slice).is_ok())
}

pub fn replay_html(data: &[u8]) -> Vec<u8> {
    let data = data.split(|byte| *byte == 0).next().unwrap_or_default();
    if !data.starts_with(b"Version:") {
        return build(&String::from_utf8_lossy(data));
    }
    let text = String::from_utf8_lossy(data);
    let marked = text
        .split_once(START_FRAGMENT)
        .and_then(|(_, body)| body.split_once(END_FRAGMENT).map(|(part, _)| part));
    if let (Some(start), Some(end), Some(first), Some(last)) = (
        field(data, "StartHTML"),
        field(data, "EndHTML"),
        field(data, "StartFragment"),
        field(data, "EndFragment"),
    ) && start > 0
        && start <= first
        && first <= last
        && last <= end
        && end <= data.len()
        && data.get(start) == Some(&b'<')
        && let Ok(body) = std::str::from_utf8(&data[start..end])
        && let Some(part) = body.get(first - start..last - start)
        && marked.is_none_or(|value| value == part)
    {
        return data[..end].to_vec();
    }
    let html = text
        .find('<')
        .map(|start| &text[start..])
        .unwrap_or_default();
    build(marked.unwrap_or(html))
}

/// Builds a standards-compliant CF_HTML payload around a fragment.
pub fn build(fragment: &str) -> Vec<u8> {
    let body = format!(
        "<html><head><meta charset=\"utf-8\"></head><body>{START_FRAGMENT}{fragment}{END_FRAGMENT}</body></html>"
    );
    // Header offsets are byte offsets from the beginning of the payload.
    let placeholder = CF_HTML_HEADER.replacen("{:010}", "0000000000", 6);
    let mut header = String::new();
    let mut payload = Vec::new();
    let base = placeholder.len();
    let start_html = base;
    let end_html = base + body.len();
    let start_fragment = base + body.find(START_FRAGMENT).unwrap_or(0) + START_FRAGMENT.len();
    let end_fragment = start_fragment + fragment.len();
    header.push_str(&format!(
        "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\nStartSelection:{start_fragment:010}\r\nEndSelection:{end_fragment:010}\r\n"
    ));
    payload.extend_from_slice(header.as_bytes());
    payload.extend_from_slice(body.as_bytes());
    payload
}

#[derive(Debug, PartialEq, Eq)]
pub enum RichTextExtract {
    Text(String),
    NoText,
    Malformed,
    TooLarge,
}

fn plain_index(reps: &[clipmini::Representation]) -> Option<usize> {
    reps.iter()
        .position(|r| r.uti == clipmini::UTI_UTF16_PLAIN_TEXT)
        .or_else(|| {
            reps.iter()
                .position(|r| clipmini::is_plain_text_uti(&r.uti))
        })
}

pub fn preview_text(mut capture: clipmini::Capture) -> RichTextExtract {
    if let Some(index) = plain_index(&capture.representations) {
        let rep = capture.representations.swap_remove(index);
        drop(capture);
        return RichTextExtract::Text(clipmini::model::decode_plain_text(rep));
    }
    rich_text(&capture.representations)
}

pub fn capture_text_result(capture: &clipmini::Capture) -> RichTextExtract {
    let reps = &capture.representations;
    if let Some(index) = plain_index(reps) {
        let rep = &reps[index];
        let text = clipmini::model::decode_plain_text(clipmini::Representation {
            uti: rep.uti.clone(),
            data: rep.data.clone(),
        });
        return if text.len() > MAX_TEXT {
            RichTextExtract::TooLarge
        } else {
            RichTextExtract::Text(text)
        };
    }
    rich_text(reps)
}

fn rich_text(reps: &[clipmini::Representation]) -> RichTextExtract {
    use clipmini::{UTI_HTML, UTI_RTF, UTI_WINDOWS_CF_HTML};
    let mut fallback = RichTextExtract::NoText;
    for rep in reps
        .iter()
        .filter(|r| matches!(r.uti.as_str(), UTI_HTML | UTI_WINDOWS_CF_HTML))
        .chain(reps.iter().filter(|r| r.uti == UTI_RTF))
    {
        let result = if rep.uti == UTI_RTF {
            rtf_plain_text(&rep.data, MAX_TEXT)
        } else {
            html_plain_text_extract(&rep.data, MAX_TEXT)
        };
        match result {
            RichTextExtract::NoText => {}
            RichTextExtract::Malformed => fallback = result,
            _ => return result,
        }
    }
    fallback
}

#[cfg(test)]
pub fn plain_text(data: &[u8]) -> String {
    match html_plain_text_extract(data, MAX_TEXT) {
        RichTextExtract::Text(text) => text,
        _ => String::new(),
    }
}

type ExtractResult<T = ()> = Result<T, RichTextExtract>;

struct Output {
    text: String,
    limit: usize,
}

impl Output {
    fn new(max_bytes: usize) -> Self {
        Self {
            text: String::new(),
            limit: max_bytes.min(MAX_TEXT),
        }
    }

    fn push(&mut self, ch: char) -> ExtractResult {
        if self.text.len() + ch.len_utf8() > self.limit {
            return Err(RichTextExtract::TooLarge);
        }
        self.text.push(ch);
        Ok(())
    }

    fn finish(self) -> RichTextExtract {
        if self.text.trim_start().is_empty() {
            RichTextExtract::NoText
        } else {
            RichTextExtract::Text(self.text)
        }
    }
}

pub fn html_plain_text_extract(data: &[u8], max_bytes: usize) -> RichTextExtract {
    let Some(bytes) = fragment(data) else {
        return RichTextExtract::Malformed;
    };
    let Ok(html) = std::str::from_utf8(bytes) else {
        return RichTextExtract::Malformed;
    };
    let mut output = Output::new(max_bytes);
    match extract_html(html, &mut output) {
        Ok(()) => output.finish(),
        Err(reason) => reason,
    }
}

fn tag_end(input: &str) -> Option<usize> {
    let mut quote = None;
    for (index, byte) in input.bytes().enumerate() {
        if let Some(q) = quote {
            if q == byte {
                quote = None;
            }
        } else if matches!(byte, b'\'' | b'"') {
            quote = Some(byte);
        } else if byte == b'>' {
            return Some(index);
        } else if byte == b'<' {
            return None;
        }
    }
    None
}

fn skip_element<'a>(mut input: &'a str, name: &str) -> &'a str {
    while let Some((_, tail)) = input.split_once("</") {
        if let Some((tag, rest)) = tail.split_at_checked(name.len())
            && tag.eq_ignore_ascii_case(name)
            && let Some(after) = rest.trim_start().strip_prefix('>')
        {
            return after;
        }
        input = tail;
    }
    ""
}

fn extract_html(mut input: &str, out: &mut Output) -> ExtractResult {
    // Block breaks are deferred until the next text. Explicit breaks and cell
    // separators are real output, including repeated breaks and empty cells.
    let mut block = false;
    let mut space = false;
    let mut cell = false;
    let mut pre = false;
    while !input.is_empty() {
        if let Some(comment) = input.strip_prefix("<!--") {
            input = comment.split_once("-->").map_or("", |(_, rest)| rest);
            continue;
        }
        if let Some(body) = input.strip_prefix('<')
            && body
                .as_bytes()
                .first()
                .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, b'/' | b'!' | b'?'))
        {
            let Some(end) = tag_end(body) else { break };
            let tag = &body[..end];
            input = &body[end + 1..];
            let closing = tag.starts_with('/');
            let name = tag
                .trim_start_matches('/')
                .split(|c: char| c.is_whitespace() || c == '/')
                .next()
                .unwrap_or("");
            match name.to_ascii_lowercase().as_str() {
                "script" | "style" | "head" if !closing => input = skip_element(input, name),
                "br" if !closing => {
                    out.push('\n')?;
                    space = false;
                    block = false;
                }
                "td" | "th" if !closing => {
                    if cell {
                        out.push('\t')?;
                    } else if block {
                        out.push('\n')?;
                    }
                    block = false;
                    cell = true;
                    space = false;
                }
                "p" | "div" | "section" | "article" | "aside" | "blockquote" | "header"
                | "footer" | "li" | "ul" | "ol" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                | "hr" | "pre" | "table" | "tr" => {
                    if name.eq_ignore_ascii_case("pre") {
                        pre = !closing;
                    }
                    if name.eq_ignore_ascii_case("tr") || name.eq_ignore_ascii_case("table") {
                        cell = false;
                    }
                    block = !(out.text.is_empty()
                        || out.text.ends_with('\n')
                        || cell && out.text.ends_with('\t'));
                    space = false;
                }
                _ => {}
            }
            continue;
        }
        let mut ch = input.chars().next().unwrap();
        if ch == '&'
            && let Some(end) = input.as_bytes().iter().take(16).position(|&c| c == b';')
            && let Some(decoded) = decode_entity(&input[1..end])
        {
            ch = decoded;
            input = &input[end + 1..];
        } else {
            input = &input[ch.len_utf8()..];
            if ch == '\r' {
                continue;
            }
            if !pre && ch.is_ascii_whitespace() {
                space = !block && !out.text.is_empty() && !out.text.ends_with(['\n', '\t']);
                continue;
            }
        }
        if block {
            out.push('\n')?;
        } else if space {
            out.push(' ')?;
        }
        space = false;
        block = false;
        out.push(ch)?;
    }
    Ok(())
}

fn decode_entity(entity: &str) -> Option<char> {
    Some(match entity {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        other => {
            let number = other.strip_prefix('#')?;
            let value = if let Some(hex) = number.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                number.parse().ok()?
            };
            char::from_u32(value)?
        }
    })
}

#[derive(Clone, Copy, Default)]
struct RtfGroup {
    skip: bool,
    fonts: bool,
    hidden: bool,
    deleted: bool,
    starred: bool,
    upr: bool,
    font: Option<i32>,
    default_font: Option<i32>,
    ansi: u32,
    uc: usize,
}

impl RtfGroup {
    fn visible(self) -> bool {
        !(self.skip || self.fonts || self.hidden || self.deleted)
    }
}

fn charset_page(charset: i32) -> Option<u32> {
    Some(match charset {
        0 => 1252,
        77 => 10000,
        128 => 932,
        129 => 949,
        130 => 1361,
        134 => 936,
        136 => 950,
        161 => 1253,
        162 => 1254,
        163 => 1258,
        177 => 1255,
        178 => 1256,
        186 => 1257,
        204 => 1251,
        222 => 874,
        238 => 1250,
        254 => 437,
        255 => 850,
        _ => return None,
    })
}

fn invisible_destination(word: &[u8]) -> bool {
    matches!(
        word,
        b"colortbl"
            | b"stylesheet"
            | b"info"
            | b"pict"
            | b"object"
            | b"objdata"
            | b"filetbl"
            | b"revtbl"
            | b"rsidtbl"
            | b"listtable"
            | b"listoverridetable"
            | b"generator"
            | b"fldinst"
            | b"datafield"
            | b"header"
            | b"headerl"
            | b"headerr"
            | b"headerf"
            | b"footer"
            | b"footerl"
            | b"footerr"
            | b"footerf"
            | b"annotation"
            | b"footnote"
            | b"nonshppict"
            | b"shppict"
            | b"shp"
            | b"xmlnstbl"
            | b"themedata"
            | b"datastore"
            | b"pntext"
            | b"listtext"
            | b"latentstyles"
    )
}

// Feed Unicode controls and decoded ANSI bytes into the same bounded output.
// A high surrogate may span groups and skipped ANSI fallbacks.
struct RtfText {
    out: Output,
    high: Option<u16>,
    bytes: Vec<u8>,
    wide: Vec<u16>,
}

impl RtfText {
    fn unit(&mut self, value: u16) -> ExtractResult {
        if let Some(high) = self.high.take() {
            if !(0xdc00..=0xdfff).contains(&value) {
                return Err(RichTextExtract::Malformed);
            }
            let scalar = 0x10000 + ((u32::from(high) - 0xd800) << 10) + (u32::from(value) - 0xdc00);
            self.out
                .push(char::from_u32(scalar).ok_or(RichTextExtract::Malformed)?)
        } else if (0xd800..=0xdbff).contains(&value) {
            self.high = Some(value);
            Ok(())
        } else {
            self.out
                .push(char::from_u32(value.into()).ok_or(RichTextExtract::Malformed)?)
        }
    }

    fn byte(&mut self, byte: u8, page: u32) -> ExtractResult {
        if self.bytes.is_empty() && byte.is_ascii() {
            return self.unit(byte.into());
        }
        self.bytes.push(byte);
        if self.bytes.len() >= 8192 {
            self.flush(page, true)?;
        }
        Ok(())
    }

    fn flush(&mut self, page: u32, partial: bool) -> ExtractResult {
        if self.bytes.is_empty() {
            return Ok(());
        }
        // At a chunk boundary a UTF-8 or DBCS character may still be incomplete.
        // Retain at most three trailing bytes for the next chunk.
        self.wide.resize(self.bytes.len(), 0);
        for tail in 0..=if partial { 3 } else { 0 } {
            let len = self.bytes.len() - tail;
            let count = unsafe {
                MultiByteToWideChar(
                    page,
                    MB_ERR_INVALID_CHARS,
                    &self.bytes[..len],
                    Some(&mut self.wide),
                )
            };
            if count > 0 {
                for index in 0..count as usize {
                    self.unit(self.wide[index])?;
                }
                self.bytes.drain(..len);
                return Ok(());
            }
        }
        Err(RichTextExtract::Malformed)
    }
}

pub fn rtf_plain_text(data: &[u8], max_bytes: usize) -> RichTextExtract {
    match extract_rtf(data, max_bytes) {
        Ok(output) => output.finish(),
        Err(reason) => reason,
    }
}

fn extract_rtf(data: &[u8], max_bytes: usize) -> ExtractResult<Output> {
    use RichTextExtract::Malformed;
    if !data.starts_with(br"{\rtf1") || data.get(6).is_some_and(u8::is_ascii_digit) {
        return Err(Malformed);
    }
    let mut text = RtfText {
        out: Output::new(max_bytes),
        high: None,
        bytes: Vec::new(),
        wide: Vec::new(),
    };
    let mut stack = Vec::new();
    let mut group = RtfGroup {
        uc: 1,
        ansi: 1252,
        ..Default::default()
    };
    let mut pages = HashMap::new();
    let mut fallback: usize = 0;
    let mut pos = 0;
    while pos < data.len() {
        let byte = data[pos];
        pos += 1;
        let page = || {
            group
                .font
                .or(group.default_font)
                .and_then(|font| pages.get(&font))
                .copied()
                .unwrap_or(group.ansi)
        };
        match byte {
            b'\r' | b'\n' => continue,
            b'{' | b'}' => {
                text.flush(page(), false)?;
                fallback = 0;
                if byte == b'{' {
                    if stack.len() == 256 {
                        return Err(Malformed);
                    }
                    // \upr has an ANSI child followed by the preferred \*\ud child.
                    let ansi_variant = std::mem::take(&mut group.upr);
                    stack.push(group);
                    group.skip |= ansi_variant;
                } else {
                    group = stack.pop().ok_or(Malformed)?;
                    if stack.is_empty() {
                        if text.high.is_some()
                            || !data[pos..]
                                .iter()
                                .all(|c| *c == 0 || c.is_ascii_whitespace())
                        {
                            return Err(Malformed);
                        }
                        return Ok(text.out);
                    }
                }
                continue;
            }
            b'\\' => {}
            _ => {
                // Copy plain ASCII runs in one operation. In particular, a large
                // ignored picture must not trigger a font lookup for each byte.
                let start = pos - 1;
                while pos < data.len() && !matches!(data[pos], b'{' | b'}' | b'\\' | b'\r' | b'\n')
                {
                    pos += 1;
                }
                let skipped = fallback.min(pos - start);
                fallback -= skipped;
                let run = &data[start + skipped..pos];
                if group.visible() && !run.is_empty() {
                    if text.high.is_none() && text.bytes.is_empty() && run.is_ascii() {
                        if text.out.text.len() + run.len() > text.out.limit {
                            return Err(RichTextExtract::TooLarge);
                        }
                        text.out
                            .text
                            .push_str(std::str::from_utf8(run).map_err(|_| Malformed)?);
                    } else {
                        let page = page();
                        for &value in run {
                            text.byte(value, page)?;
                        }
                    }
                }
                continue;
            }
        }
        let symbol = *data.get(pos).ok_or(Malformed)?;
        pos += 1;
        if symbol == b'\'' {
            let digits = std::str::from_utf8(data.get(pos..pos + 2).ok_or(Malformed)?)
                .map_err(|_| Malformed)?;
            let value = u8::from_str_radix(digits, 16).map_err(|_| Malformed)?;
            pos += 2;
            if fallback > 0 {
                fallback -= 1;
            } else if group.visible() {
                text.byte(value, page())?;
            }
            continue;
        }
        text.flush(page(), false)?;
        if !symbol.is_ascii_alphabetic() {
            if fallback > 0 {
                fallback -= 1;
                continue;
            }
            if symbol == b'*' {
                group.starred = true;
            } else if group.visible() {
                match symbol {
                    b'{' | b'}' | b'\\' => text.unit(symbol.into())?,
                    b'~' => text.unit(0xa0)?,
                    b'_' => text.unit(0x2011)?,
                    b'\n' | b'\r' => text.unit(10)?,
                    _ => {}
                }
            }
            continue;
        }
        let start = pos - 1;
        while data.get(pos).is_some_and(u8::is_ascii_alphabetic) {
            pos += 1;
        }
        let word = &data[start..pos];
        let start = pos;
        if data.get(pos) == Some(&b'-') && data.get(pos + 1).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        while data.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        let num_bytes = &data[start..pos];
        if data.get(pos) == Some(&b' ') {
            pos += 1;
        }
        let parse_number = || -> ExtractResult<Option<i32>> {
            if num_bytes.is_empty() {
                return Ok(None);
            }
            std::str::from_utf8(num_bytes)
                .map_err(|_| Malformed)?
                .parse()
                .map(Some)
                .map_err(|_| Malformed)
        };
        if word == b"bin" {
            let number = parse_number()?;
            let len = usize::try_from(number.ok_or(Malformed)?).map_err(|_| Malformed)?;
            pos = pos
                .checked_add(len)
                .filter(|end| *end <= data.len())
                .ok_or(Malformed)?;
            fallback = fallback.saturating_sub(1);
            continue;
        }
        if fallback > 0 {
            fallback -= 1;
            continue;
        }
        if std::mem::take(&mut group.starred) && word != b"ud" || invisible_destination(word) {
            group.skip = true;
        }
        if group.skip {
            continue;
        }
        let param = || -> ExtractResult<i32> { parse_number()?.ok_or(Malformed) };
        let code_page = || {
            let page = u32::try_from(param()?).map_err(|_| Malformed)?;
            Ok::<_, RichTextExtract>(
                (page != 0 && unsafe { IsValidCodePage(page) }.as_bool()).then_some(page),
            )
        };
        match word {
            b"fonttbl" => group.fonts = true,
            b"deff" => group.default_font = Some(param()?),
            b"f" => group.font = Some(param()?),
            b"cpg" if group.fonts => {
                if let (Some(font), Some(page)) = (group.font, code_page()?) {
                    pages.insert(font, page);
                }
            }
            b"fcharset" if group.fonts => {
                if let (Some(font), Some(page)) = (group.font, charset_page(param()?)) {
                    pages.entry(font).or_insert(page);
                }
            }
            b"ansicpg" => group.ansi = code_page()?.unwrap_or(1252),
            b"upr" => group.upr = true,
            b"v" => group.hidden = parse_number()? != Some(0),
            b"deleted" => group.deleted = parse_number()? != Some(0),
            b"plain" => {
                group.hidden = false;
                group.deleted = false;
                group.font = None;
            }
            b"uc" => group.uc = usize::try_from(param()?).map_err(|_| Malformed)?,
            b"u" => {
                let unit = param()?;
                if !(-32768..=65535).contains(&unit) {
                    return Err(Malformed);
                }
                if group.visible() {
                    text.unit(unit as u16)?;
                }
                fallback = group.uc;
            }
            _ if group.visible() => {
                let value = match word {
                    b"par" | b"line" | b"row" | b"page" => 10,
                    b"tab" | b"cell" => 9,
                    b"emdash" => 0x2014,
                    b"endash" => 0x2013,
                    b"bullet" => 0x2022,
                    b"lquote" => 0x2018,
                    b"rquote" => 0x2019,
                    b"ldblquote" => 0x201c,
                    b"rdblquote" => 0x201d,
                    _ => continue,
                };
                text.unit(value)?;
            }
            _ => {}
        }
    }
    Err(Malformed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structural_breaks_alone_are_not_rich_text() {
        assert_eq!(
            rtf_plain_text(br"{\rtf1\ansi{\pict\pngblip 89504e47}\par}", MAX_TEXT),
            RichTextExtract::NoText
        );
        assert_eq!(
            html_plain_text_extract(b"<img src='pic'><br>", MAX_TEXT),
            RichTextExtract::NoText
        );
        assert_eq!(plain_text(b"<br><pre> A </pre><br>"), "\n A \n");
        assert_eq!(
            rtf_plain_text(br"{\rtf1\par  A \par}", MAX_TEXT),
            RichTextExtract::Text("\n A \n".into())
        );
    }

    #[test]
    fn html_distinguishes_inline_blocks_cells_and_explicit_breaks() {
        for (html, expected) in [
            ("A<b>B</b>C", "ABC"),
            (
                "<tr><td>A</td><td></td></tr><tr><td></td><td>B</td></tr>",
                "A\t\n\tB",
            ),
            ("<p>A</p>\r\n <p>B</p>", "A\nB"),
            ("A<br><br/>B<br>", "A\n\nB\n"),
            (
                "<table><tr><th>A</th><th>B</th></tr>\n<tr><td>C</td><td></td><td>D</td></tr></table>",
                "A\tB\nC\t\tD",
            ),
            ("<a title='a>b'>A</a><!-- > --><b title=\"1>2\">B</b>", "AB"),
            (
                "<head>bad</head>A<script>if (a < b) {}</script ><style>hidden</style>B",
                "AB",
            ),
            ("A &lt;b&gt; &amp;lt; &#x1F600; &#0;", "A <b> &lt; 😀 \0"),
            ("<pre>A\n\n B</pre>", "A\n\n B"),
            ("1 < 2 and 3 <span title='broken", "1 < 2 and 3"),
        ] {
            assert_eq!(plain_text(html.as_bytes()), expected, "{html}");
            assert_eq!(
                html_plain_text_extract(html.as_bytes(), expected.len() - 1),
                RichTextExtract::TooLarge
            );
        }
        assert_eq!(
            html_plain_text_extract(b"<script>ignored", 8),
            RichTextExtract::NoText
        );
        assert_eq!(
            html_plain_text_extract(b"\xff", 8),
            RichTextExtract::Malformed
        );
    }

    #[test]
    fn rich_text_decodes_code_pages_scoped_fonts_and_unicode() {
        for (rtf, expected) in [
            (r"{\rtf1\ansi Caf\'e9\par A\tab B}", "Café\nA\tB"),
            (r"{\rtf1\ansicpg936 \'d6\'d0\'ce\'c4}", "中文"),
            (
                r"{\rtf1\ansicpg936{\fonttbl{\f1\cpg999999 Test;}}\f1\'d6\'d0}",
                "中",
            ),
            (r"{\rtf1\ansicpg999999 \'e9}", "é"),
            (
                r"{\rtf1\ansi\deff1{\fonttbl{\f0\fcharset0 Latin;}{\f1\fcharset134 Chinese;}}\'d6\'d0{\f0\'e9}\'ce\'c4}",
                "中é文",
            ),
            (
                r"{\rtf1{\fonttbl{\f1\cpg936\fcharset0 font;}}\f1\'d6\'d0\plain \'e9}",
                "中é",
            ),
            (
                r"{\rtf1\uc1\u-10179?\u-8704?{\uc2\u20013\'d6\'d0}\u25991?}",
                "😀中文",
            ),
            (r"{\rtf1 A{\upr{ansi}{\*\ud \u20013?}}B}", "A中B"),
            (
                r"{\rtf1 A{\v secret}B\deleted hidden\plain C{\*\unknown bad}{\field{\*\fldinst HIDDEN}{\fldrslt D}}}",
                "ABCD",
            ),
            (r"{\rtf1 A{\pict\bin5 {}}\x}B}", "AB"),
            (r"{\rtf1 \u0?}", "\0"),
            (r"{\rtf1 \{x\}\\}", "{x}\\"),
        ] {
            assert_eq!(
                rtf_plain_text(rtf.as_bytes(), expected.len()),
                RichTextExtract::Text(expected.into()),
                "{rtf}"
            );
            assert_eq!(
                rtf_plain_text(rtf.as_bytes(), expected.len() - 1),
                RichTextExtract::TooLarge,
                "{rtf}"
            );
        }
    }

    #[test]
    fn rtf_byte_runs_cross_utf8_and_dbcs_chunk_boundaries() {
        for (page, encoded, expected) in [
            (65001, "😀".as_bytes(), '😀'),
            (936, &[0xd6, 0xd0][..], '中'),
        ] {
            let mut rtf = format!(r"{{\rtf1\ansicpg{page} ").into_bytes();
            rtf.extend_from_slice(encoded);
            rtf.resize(rtf.len() + 8191 - encoded.len(), b'x');
            rtf.extend_from_slice(encoded);
            rtf.push(b'}');
            let body = format!("{expected}{}{expected}", "x".repeat(8191 - encoded.len()));
            assert_eq!(rtf_plain_text(&rtf, MAX_TEXT), RichTextExtract::Text(body));
        }
    }

    #[test]
    fn rich_text_reports_missing_malformed_and_over_limit_data() {
        for rtf in [
            r"not rtf",
            r"{\rtf1",
            r"{\rtf1}}",
            r"{\rtf1\'zz}",
            r"{\rtf1\bin99 x}",
            r"{\rtf1\bin-1 x}",
            r"{\rtf1\u-10179?}",
            r"{\rtf1{\v hidden}",
        ] {
            assert_eq!(
                rtf_plain_text(rtf.as_bytes(), MAX_TEXT),
                RichTextExtract::Malformed,
                "{rtf}"
            );
        }
        assert_eq!(
            rtf_plain_text(br"{\rtf1{\pict 0102}}", 0),
            RichTextExtract::NoText
        );
        let nested = format!(r"{{\rtf1 {}x{}}}", "{".repeat(256), "}".repeat(256));
        assert_eq!(
            rtf_plain_text(nested.as_bytes(), MAX_TEXT),
            RichTextExtract::Malformed
        );
        let mut huge = br"{\rtf1 ".to_vec();
        huge.resize(huge.len() + 64 * 1024 * 1024 + 1, b'x');
        huge.push(b'}');
        assert_eq!(rtf_plain_text(&huge, usize::MAX), RichTextExtract::TooLarge);
    }

    #[test]
    fn round_trip_fragment() {
        let payload = build("<p>Hello &amp; 世界</p>");
        assert_eq!(
            String::from_utf8_lossy(fragment(&payload).unwrap()),
            "<p>Hello &amp; 世界</p>"
        );
        assert_eq!(plain_text(&payload), "Hello & 世界");
    }

    #[test]
    fn replay_rebuilds_invalid_byte_offsets() {
        let payload = build("<b>中文😀</b>");
        assert_eq!(replay_html(&payload), payload);
        for field_name in ["StartHTML", "EndHTML", "StartFragment", "EndFragment"] {
            let mut broken = payload.clone();
            let index = std::str::from_utf8(&broken)
                .unwrap()
                .find(field_name)
                .unwrap()
                + field_name.len()
                + 1;
            broken[index..index + 10].fill(b'9');
            assert_eq!(replay_html(&broken), payload);
        }
    }

    #[test]
    fn plain_text_keeps_literal_ampersands_and_ignores_clipboard_padding() {
        assert_eq!(plain_text(b"AT&T &amp; A&B\0ignored"), "AT&T & A&B");
        assert_eq!(plain_text(b"<b>One & two</b>"), "One & two");
    }

    #[test]
    fn raw_html_is_tolerated() {
        assert_eq!(fragment(b"<b>raw</b>").unwrap(), b"<b>raw</b>");
    }

    #[test]
    fn cf_html_anchors_header_fields_and_validates_utf8_and_markers() {
        // SourceURL or body text containing StartFragment:/EndFragment: must not hijack offsets.
        let spoofed = concat!(
            "Version:0.9\r\n",
            "SourceURL:https://example.com/?StartFragment:0000000000&EndFragment:0000000001\r\n",
            "<html><body><!--StartFragment--><b>ok</b><!--EndFragment--></body></html>"
        );
        assert_eq!(fragment(spoofed.as_bytes()), Some(b"<b>ok</b>".as_slice()));

        // Bogus offsets that split a UTF-8 CJK code point fall back to comment markers.
        let body = "<html><body><!--StartFragment-->中文<!--EndFragment--></body></html>";
        let mid_cjk = body.find('中').unwrap() + 1;
        let header_placeholder = format!(
            "Version:0.9\r\nStartHTML:{:010}\r\nEndHTML:{:010}\r\nStartFragment:{:010}\r\nEndFragment:{:010}\r\n",
            0, 0, 0, 0
        );
        let base = header_placeholder.len();
        let bad_utf8_offsets = format!(
            "Version:0.9\r\nStartHTML:{base:010}\r\nEndHTML:{:010}\r\nStartFragment:{:010}\r\nEndFragment:{:010}\r\n{body}",
            base + body.len(),
            base + mid_cjk,
            base + mid_cjk + 3
        );
        assert_eq!(
            fragment(bad_utf8_offsets.as_bytes()),
            Some("中文".as_bytes())
        );

        // Valid UTF-8 offsets that disagree with comment markers fall back to comment markers.
        let disagree = format!(
            "Version:0.9\r\nStartHTML:{base:010}\r\nEndHTML:{:010}\r\nStartFragment:{base:010}\r\nEndFragment:{:010}\r\n{body}",
            base + body.len(),
            base + 6
        );
        assert_eq!(fragment(disagree.as_bytes()), Some("中文".as_bytes()));

        // Header fields past 4 KiB or after `<` are ignored.
        let raw_with_field = b"<html>StartFragment:0000000000\r\nEndFragment:0000000004</html>";
        assert_eq!(field(raw_with_field, "StartFragment"), None);
    }

    #[test]
    fn rtf_ignores_unsigned_32bit_unused_params_and_stray_hyphens() {
        let word_rtf = br"{\rtf1\ansi{\*\listtable{\list\listtemplateid2500000000{\listlevel}}}\rsidroot4294967295 Hello\foo-bar}";
        assert_eq!(
            rtf_plain_text(word_rtf, MAX_TEXT),
            RichTextExtract::Text("Hello-bar".into())
        );
    }
}
