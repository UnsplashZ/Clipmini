//! Text transformations used by the command menu and the compose preview.

mod json;

use std::collections::HashSet;

use crate::table::{Table, MAX_OUTPUT_BYTES};

struct Strings {
    zh: bool,
}

impl Strings {
    fn new(zh: bool) -> Self {
        Self { zh }
    }

    fn t(&self, zh: &'static str, en: &'static str) -> &'static str {
        if self.zh {
            zh
        } else {
            en
        }
    }
}

pub const OUTPUT_TOO_LARGE: &str = "Output exceeds the text size limit.";
pub const INVALID_TABLE: &str = "A rectangular CSV or TSV table is required.";
pub const INVALID_JSON: &str = "The text is not valid JSON.";
pub const INVALID_URL_ESCAPE: &str = "Each percent escape must contain two hex digits.";
pub const INVALID_URL_UTF8: &str = "The decoded URL text is not valid UTF-8.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transform {
    Trim,
    RemoveEmptyLines,
    DeduplicateLines,
    NewlinesToComma,
    Uppercase,
    Lowercase,
    FormatJson,
    UrlEncode,
    UrlDecode,
    PlainText,
    Transpose,
}

impl Transform {
    pub const ALL: &[Self] = &[
        Self::Trim,
        Self::RemoveEmptyLines,
        Self::DeduplicateLines,
        Self::NewlinesToComma,
        Self::Uppercase,
        Self::Lowercase,
        Self::FormatJson,
        Self::UrlEncode,
        Self::UrlDecode,
        Self::PlainText,
        Self::Transpose,
    ];

    pub fn label(self, zh: bool) -> &'static str {
        let strings = Strings::new(zh);
        match self {
            Self::Trim => strings.t("去首尾空白", "Trim Whitespace"),
            Self::RemoveEmptyLines => strings.t("移除空行", "Remove Empty Lines"),
            Self::DeduplicateLines => strings.t("按行去重", "Deduplicate Lines"),
            Self::NewlinesToComma => strings.t("换行转逗号", "Replace Line Breaks with Commas"),
            Self::Uppercase => strings.t("转大写", "Uppercase"),
            Self::Lowercase => strings.t("转小写", "Lowercase"),
            Self::FormatJson => strings.t("JSON 格式化", "Format JSON"),
            Self::UrlEncode => strings.t("URL 编码", "URL Encode"),
            Self::UrlDecode => strings.t("URL 解码", "URL Decode"),
            Self::PlainText => strings.t("纯文本粘贴", "Paste as Plain Text"),
            Self::Transpose => strings.t("行列转置", "Transpose Rows and Columns"),
        }
    }

    pub fn apply(self, text: &str) -> Result<String, &'static str> {
        match self {
            Self::Trim => copy(text.trim()),
            Self::RemoveEmptyLines => filter_lines(text, |line| !line.trim().is_empty()),
            Self::DeduplicateLines => {
                let mut seen = HashSet::new();
                filter_lines(text, |line| seen.insert(line))
            }
            Self::NewlinesToComma => {
                let mut output = String::new();
                for (index, (line, _)) in lines(text).enumerate() {
                    if index > 0 {
                        append(&mut output, ",")?;
                    }
                    append(&mut output, line)?;
                }
                Ok(output)
            }
            Self::Uppercase => {
                if text.is_ascii() {
                    output_len([text.len()])?;
                    return Ok(text.to_ascii_uppercase());
                }
                let bytes = output_len(
                    text.chars()
                        .flat_map(char::to_uppercase)
                        .map(char::len_utf8),
                )?;
                let mut output = String::with_capacity(bytes);
                output.extend(text.chars().flat_map(char::to_uppercase));
                Ok(output)
            }
            Self::Lowercase => {
                if text.is_ascii() {
                    output_len([text.len()])?;
                    return Ok(text.to_ascii_lowercase());
                }
                let bytes = output_len(
                    text.chars()
                        .flat_map(char::to_lowercase)
                        .map(char::len_utf8),
                )?;
                let mut output = String::with_capacity(bytes);
                if text.contains('Σ') {
                    lowercase_with_sigma(&mut output, text);
                } else {
                    output.extend(text.chars().flat_map(char::to_lowercase));
                }
                debug_assert_eq!(output.len(), bytes);
                Ok(output)
            }
            Self::FormatJson => json::format(text),
            Self::UrlEncode => url_encode(text),
            Self::UrlDecode => url_decode(text),
            Self::PlainText => copy(text),
            Self::Transpose => {
                let table = Table::parse(text).ok_or(INVALID_TABLE)?;
                table
                    .export(text, 0..table.rows(), 0..table.cols(), true)
                    .ok_or(OUTPUT_TOO_LARGE)
            }
        }
    }
}

pub fn output_len(sizes: impl IntoIterator<Item = usize>) -> Result<usize, &'static str> {
    sizes.into_iter().try_fold(0, |size, added| {
        if added > MAX_OUTPUT_BYTES - size {
            return Err(OUTPUT_TOO_LARGE);
        }
        Ok(size + added)
    })
}

fn copy(text: &str) -> Result<String, &'static str> {
    output_len([text.len()])?;
    Ok(text.to_owned())
}

fn append(output: &mut String, text: &str) -> Result<(), &'static str> {
    let needed = output_len([output.len(), text.len()])?;
    if needed > output.capacity() {
        let capacity = (2 * output.capacity()).clamp(needed, MAX_OUTPUT_BYTES);
        output.reserve_exact(capacity - output.len());
    }
    output.push_str(text);
    Ok(())
}

fn lines(mut remaining: &str) -> impl Iterator<Item = (&str, &str)> {
    std::iter::from_fn(move || {
        if remaining.is_empty() {
            return None;
        }
        let end = remaining.find(['\r', '\n']).unwrap_or(remaining.len());
        let (body, rest) = remaining.split_at(end);
        let separator_len = if rest.starts_with("\r\n") {
            2
        } else {
            usize::from(!rest.is_empty())
        };
        let (separator, rest) = rest.split_at(separator_len);
        remaining = rest;
        Some((body, separator))
    })
}

fn filter_lines<'a>(
    text: &'a str,
    mut keep: impl FnMut(&'a str) -> bool,
) -> Result<String, &'static str> {
    let mut output = String::new();
    let mut previous_separator = "";
    for (line, separator) in lines(text) {
        if keep(line) {
            append(&mut output, previous_separator)?;
            append(&mut output, line)?;
            previous_separator = separator;
        }
    }
    if text.ends_with(['\r', '\n']) {
        append(&mut output, previous_separator)?;
    }
    Ok(output)
}

fn unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

fn url_encode(text: &str) -> Result<String, &'static str> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let size = output_len(
        text.bytes()
            .map(|byte| if unreserved(byte) { 1 } else { 3 }),
    )?;
    let mut output = String::with_capacity(size);
    for byte in text.bytes() {
        if unreserved(byte) {
            output.push(char::from(byte));
        } else {
            output.push('%');
            output.push(char::from(HEX[usize::from(byte >> 4)]));
            output.push(char::from(HEX[usize::from(byte & 0xf)]));
        }
    }
    Ok(output)
}

fn is_cased_for_sigma(ch: char) -> bool {
    let mut buf = [0u8; 10];
    let len = ch.encode_utf8(&mut buf).len();
    let end = len + 'Σ'.encode_utf8(&mut buf[len..]).len();
    std::str::from_utf8(&buf[..end])
        .expect("UTF-8")
        .to_lowercase()
        .ends_with('ς')
}

fn is_case_ignorable_for_sigma(ch: char) -> bool {
    let mut buf = [0u8; 8];
    buf[0] = b'a';
    let len = 1 + ch.encode_utf8(&mut buf[1..]).len();
    let end = len + 'Σ'.encode_utf8(&mut buf[len..]).len();
    std::str::from_utf8(&buf[..end])
        .expect("UTF-8")
        .to_lowercase()
        .ends_with('ς')
}

fn lowercase_with_sigma(output: &mut String, text: &str) {
    for (start, ch) in text.char_indices() {
        if ch == 'Σ' {
            let end = start + ch.len_utf8();
            let before_cased = text[..start]
                .chars()
                .rev()
                .find(|&c| is_cased_for_sigma(c) || !is_case_ignorable_for_sigma(c))
                .is_some_and(is_cased_for_sigma);
            let after_cased = text[end..]
                .chars()
                .find(|&c| is_cased_for_sigma(c) || !is_case_ignorable_for_sigma(c))
                .is_some_and(is_cased_for_sigma);
            output.push(if before_cased && !after_cased {
                'ς'
            } else {
                'σ'
            });
        } else {
            output.extend(ch.to_lowercase());
        }
    }
}

fn url_decode(text: &str) -> Result<String, &'static str> {
    if !text.as_bytes().contains(&b'%') {
        return copy(text);
    }
    let mut bytes = text.bytes();
    let mut output = Vec::new();
    while let Some(byte) = bytes.next() {
        if output.len() == MAX_OUTPUT_BYTES {
            return Err(OUTPUT_TOO_LARGE);
        }
        let byte = if byte == b'%' {
            let [Some(high), Some(low)] = [bytes.next(), bytes.next()]
                .map(|byte| byte.and_then(|byte| char::from(byte).to_digit(16)))
            else {
                return Err(INVALID_URL_ESCAPE);
            };
            ((high << 4) | low) as u8
        } else {
            byte
        };
        output.push(byte);
    }
    String::from_utf8(output).map_err(|_| INVALID_URL_UTF8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_and_preserves_exact_plain_text_and_unicode_case() {
        let text = "\u{3000}001 \t\r\n";
        assert_eq!(Transform::Trim.apply(text), Ok("001".into()));
        assert_eq!(Transform::PlainText.apply(text), Ok(text.into()));
        assert_eq!(
            Transform::Uppercase.apply("groß ı 😺"),
            Ok("GROSS I 😺".into())
        );
        assert_eq!(
            Transform::Lowercase.apply("ΟΣ İ 中文"),
            Ok("ος i\u{307} 中文".into())
        );
    }

    #[test]
    fn processes_mixed_line_endings_without_changing_retained_line_contents() {
        let text = "001 \r\n\t \r002\n001 \n\n003\r";
        assert_eq!(
            Transform::RemoveEmptyLines.apply(text),
            Ok("001 \r\n002\n001 \n003\r".into())
        );
        assert_eq!(
            Transform::DeduplicateLines.apply(text),
            Ok("001 \r\n\t \r002\n\n003\r".into())
        );
        assert_eq!(
            Transform::NewlinesToComma.apply(text),
            Ok("001 ,\t ,002,001 ,,003".into())
        );
        assert_eq!(
            Transform::DeduplicateLines.apply("01\n02\n01"),
            Ok("01\n02".into())
        );
    }

    #[test]
    fn discarded_tail_does_not_override_the_retained_line_ending() {
        assert_eq!(
            Transform::RemoveEmptyLines.apply("a\r\n  \n\r"),
            Ok("a\r\n".into())
        );
        assert_eq!(
            Transform::DeduplicateLines.apply("a\nb\ra\r\n"),
            Ok("a\nb\r".into())
        );
        assert_eq!(
            Transform::RemoveEmptyLines.apply("\r\n \n"),
            Ok(String::new())
        );
        for (input, expected) in [
            ("a\nb\nc\n", "a,b,c"),
            ("\ra\r\n\r\nb\r", ",a,,b"),
            ("a\n\n", "a,"),
            ("\n", ""),
            ("", ""),
        ] {
            assert_eq!(Transform::NewlinesToComma.apply(input).unwrap(), expected);
        }
    }

    #[test]
    fn url_round_trips_a_component_and_reports_bad_escapes() {
        let text = "a+b 中文/😺~%";
        let encoded = Transform::UrlEncode.apply(text).unwrap();
        assert_eq!(encoded, "a%2Bb%20%E4%B8%AD%E6%96%87%2F%F0%9F%98%BA~%25");
        assert_eq!(Transform::UrlDecode.apply(&encoded), Ok(text.into()));
        assert_eq!(Transform::UrlDecode.apply("a+%2b"), Ok("a++".into()));
        assert_eq!(Transform::UrlDecode.apply("%2"), Err(INVALID_URL_ESCAPE));
        assert_eq!(Transform::UrlDecode.apply("%gg"), Err(INVALID_URL_ESCAPE));
        assert_eq!(Transform::UrlDecode.apply("%E4"), Err(INVALID_URL_UTF8));
    }

    #[test]
    fn transposes_only_rectangular_input_and_checks_output_budget_in_bytes() {
        assert_eq!(
            Transform::Transpose.apply("001\t😺\n002\t"),
            Ok("001\t002\n😺\t".into())
        );
        assert_eq!(
            Transform::Transpose.apply("not a table"),
            Err(INVALID_TABLE)
        );
        assert_eq!(
            output_len([MAX_OUTPUT_BYTES - 4, "😺".len()]),
            Ok(MAX_OUTPUT_BYTES)
        );
        assert_eq!(
            output_len([MAX_OUTPUT_BYTES - 3, "😺".len()]),
            Err(OUTPUT_TOO_LARGE)
        );
    }

    #[test]
    fn ascii_case_fast_path_preserves_output_and_checks_budget() {
        let ascii = "Hello, Clipmini 123!\r\n\t_~";
        assert_eq!(
            Transform::Uppercase.apply(ascii),
            Ok("HELLO, CLIPMINI 123!\r\n\t_~".into())
        );
        assert_eq!(
            Transform::Lowercase.apply(ascii),
            Ok("hello, clipmini 123!\r\n\t_~".into())
        );
        assert_eq!(Transform::Uppercase.apply(""), Ok(String::new()));
        assert_eq!(Transform::Lowercase.apply(""), Ok(String::new()));
        let too_large = "a".repeat(MAX_OUTPUT_BYTES + 1);
        assert_eq!(Transform::Uppercase.apply(&too_large), Err(OUTPUT_TOO_LARGE));
        assert_eq!(Transform::Lowercase.apply(&too_large), Err(OUTPUT_TOO_LARGE));
    }

    #[test]
    fn lowercase_expanding_chars_stay_within_budget_and_match_std_sigma_rules() {
        // 'İ' (2 UTF-8 bytes) expands to "i\u{307}" (3 UTF-8 bytes).
        // Exact budget fit must succeed without over-allocating beyond MAX_OUTPUT_BYTES.
        let fit_count = MAX_OUTPUT_BYTES / 3;
        let fit_input = "İ".repeat(fit_count);
        let output = Transform::Lowercase.apply(&fit_input).unwrap();
        assert_eq!(output.len(), fit_count * 3);
        assert!(output.capacity() <= MAX_OUTPUT_BYTES);

        // One more 'İ' pushes output past MAX_OUTPUT_BYTES.
        let over_input = "İ".repeat(fit_count + 1);
        assert_eq!(
            Transform::Lowercase.apply(&over_input),
            Err(OUTPUT_TOO_LARGE)
        );

        // Greek Final_Sigma matches `str::to_lowercase()` exactly across contexts.
        for sample in [
            "Σ",
            "ΟΣ",
            "ΣΟΣ",
            "ΟΣ.",
            "ΟΣ.Α",
            "ΟΣ'Α",
            "ΟΣ1",
            "1Σ",
            "Α\u{0301}Σ",
            "Α\u{0301}Σ\u{0301}",
            "Α\u{0301}Σ\u{0301}Β",
            "Α\u{0345}Σ",
            "Σ ΣΑ ΣΑ. ΣΑ.Β",
            "ΟΔΥΣΣΕΥΣ",
            "İΣ ΑΣ",
        ] {
            assert_eq!(
                Transform::Lowercase.apply(sample).unwrap(),
                sample.to_lowercase(),
                "mismatch for {sample:?}"
            );
        }

        // URL decode fast path without '%' preserves output and enforces budget.
        let plain = "hello world/abc?x=1&y=2 中文";
        assert_eq!(Transform::UrlDecode.apply(plain), Ok(plain.into()));
        let too_large = "a".repeat(MAX_OUTPUT_BYTES + 1);
        assert_eq!(Transform::UrlDecode.apply(&too_large), Err(OUTPUT_TOO_LARGE));
    }
}
