//! CF_HTML parsing, fragment extraction, and construction.

const CF_HTML_HEADER: &str = "Version:0.9\r\nStartHTML:{:010}\r\nEndHTML:{:010}\r\nStartFragment:{:010}\r\nEndFragment:{:010}\r\nStartSelection:{:010}\r\nEndSelection:{:010}\r\n";
const START_FRAGMENT: &str = "<!--StartFragment-->";
const END_FRAGMENT: &str = "<!--EndFragment-->";

fn field(data: &[u8], name: &str) -> Option<usize> {
    // Only the ASCII header needs to be parsed; a clipboard GlobalAlloc block
    // can carry trailing non-UTF-8 bytes past the HTML body.
    let head_len = data.len().min(512);
    let text = String::from_utf8_lossy(&data[..head_len]);
    let marker = format!("{name}:");
    let start = text.find(&marker)? + marker.len();
    let digits: String = text[start..]
        .chars()
        .skip_while(|c| *c == ' ')
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// Extracts the UTF-8 fragment from a CF_HTML payload. If the payload has no
/// CF_HTML header (some applications put raw HTML on the clipboard), it is
/// returned unchanged.
pub fn fragment(data: &[u8]) -> Option<&[u8]> {
    let data = data.split(|byte| *byte == 0).next()?;
    let start = if data.starts_with(b"Version:") {
        field(data, "StartFragment")
    } else {
        None
    };
    let end = if data.starts_with(b"Version:") {
        field(data, "EndFragment")
    } else {
        None
    };
    match (start, end) {
        (Some(start), Some(end)) if start <= end && end <= data.len() => Some(&data[start..end]),
        _ => {
            if data.starts_with(b"Version:") {
                let text = std::str::from_utf8(data).ok()?;
                let start = text
                    .find(START_FRAGMENT)?
                    .checked_add(START_FRAGMENT.len())?;
                let end = text[start..].find(END_FRAGMENT)?.checked_add(start)?;
                Some(&data[start..end])
            } else {
                Some(data)
            }
        }
    }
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

pub fn plain_text(data: &[u8]) -> String {
    let Some(fragment) = fragment(data) else {
        return String::new();
    };
    let html = String::from_utf8_lossy(fragment);
    let mut text = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut in_entity = String::new();
    for ch in html.chars() {
        if !in_entity.is_empty() && !ch.is_ascii_alphanumeric() && !matches!(ch, '#' | ';') {
            text.push_str(&in_entity);
            in_entity.clear();
        }
        if in_tag {
            if ch == '>' {
                in_tag = false;
                if text.ends_with('\n') && text.ends_with("\n\n") {
                    text.pop();
                }
            }
        } else if ch == '<' {
            in_tag = true;
            if !text.ends_with(char::is_whitespace) {
                text.push('\n');
            }
        } else if ch == '&' {
            in_entity.clear();
            in_entity.push(ch);
        } else if !in_entity.is_empty() {
            in_entity.push(ch);
            if ch == ';' {
                text.push_str(&decode_entity(&in_entity));
                in_entity.clear();
            } else if in_entity.len() > 12 {
                text.push_str(&in_entity);
                in_entity.clear();
            }
        } else if ch == '\r' {
        } else if ch == '\n' || ch == '\t' || !ch.is_control() {
            text.push(ch);
        }
    }
    if !in_entity.is_empty() {
        text.push_str(&in_entity);
    }
    while text.contains("\n\n") {
        text = text.replace("\n\n", "\n");
    }
    text.trim().to_string()
}

fn decode_entity(entity: &str) -> String {
    match entity {
        "&amp;" => "&".into(),
        "&lt;" => "<".into(),
        "&gt;" => ">".into(),
        "&quot;" => "\"".into(),
        "&#39;" | "&apos;" => "'".into(),
        "&nbsp;" => " ".into(),
        other if other.starts_with("&#x") || other.starts_with("&#X") => {
            let digits = other
                .trim_start_matches("&#x")
                .trim_start_matches("&#X")
                .trim_end_matches(';');
            u32::from_str_radix(digits, 16)
                .ok()
                .and_then(char::from_u32)
                .map(|c| c.to_string())
                .unwrap_or_else(|| other.to_string())
        }
        other if other.starts_with("&#") => other
            .trim_start_matches("&#")
            .trim_end_matches(';')
            .parse::<u32>()
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string())
            .unwrap_or_else(|| other.to_string()),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
