//! Merge ordering, separators and bounded output for the compose window.

use std::cmp::Reverse;

use clipmini::constants::MAX_TEXT_OUTPUT_BYTES;
use clipmini::transform::Transform;

/// Longest merged text rendered in the compose preview pane.
pub const PREVIEW_BYTES: usize = 16 * 1024;

const MAX_OUTPUT_BYTES: usize = MAX_TEXT_OUTPUT_BYTES as usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeOrder {
    Selection,
    OldestFirst,
    NewestFirst,
}

impl MergeOrder {
    pub const ALL: [Self; 3] = [Self::Selection, Self::OldestFirst, Self::NewestFirst];

    pub fn label(self, zh: bool) -> &'static str {
        match self {
            Self::Selection if zh => "选择顺序",
            Self::Selection => "Selection order",
            Self::OldestFirst if zh => "按复制时间（旧→新）",
            Self::OldestFirst => "Oldest copy first",
            Self::NewestFirst if zh => "按复制时间（新→旧）",
            Self::NewestFirst => "Newest copy first",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::Selection => 0,
            Self::OldestFirst => 1,
            Self::NewestFirst => 2,
        }
    }

    pub fn from_index(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or(Self::Selection)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Separator {
    Newline,
    Tab,
    Comma,
    Space,
    Custom(String),
}

impl Separator {
    pub const PRESETS: [Self; 4] = [Self::Newline, Self::Tab, Self::Comma, Self::Space];

    pub fn text(&self) -> &str {
        match self {
            Self::Newline => "\n",
            Self::Tab => "\t",
            Self::Comma => ",",
            Self::Space => " ",
            Self::Custom(text) => text,
        }
    }

    pub fn label(&self, zh: bool) -> &'static str {
        match self {
            Self::Newline if zh => "换行",
            Self::Newline => "Newline",
            Self::Tab if zh => "制表符",
            Self::Tab => "Tab",
            Self::Comma if zh => "逗号",
            Self::Comma => "Comma",
            Self::Space if zh => "空格",
            Self::Space => "Space",
            Self::Custom(_) if zh => "自定义",
            Self::Custom(_) => "Custom",
        }
    }

    pub fn index(&self) -> usize {
        match self {
            Self::Newline => 0,
            Self::Tab => 1,
            Self::Comma => 2,
            Self::Space => 3,
            Self::Custom(_) => 4,
        }
    }

    pub fn from_index(index: usize, custom: impl Into<String>) -> Self {
        match index {
            0 => Self::Newline,
            1 => Self::Tab,
            2 => Self::Comma,
            3 => Self::Space,
            _ => Self::Custom(custom.into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposeEntry {
    pub id: i64,
    pub text: String,
    pub copied_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposePreview {
    pub text: String,
    pub bytes: usize,
    pub truncated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposeError {
    TooLarge,
    Transform(&'static str),
}

impl ComposeError {
    pub fn message(self, zh: bool) -> &'static str {
        match self {
            Self::TooLarge if zh => "结果超过 64 MiB 上限",
            Self::TooLarge => "The result exceeds the 64 MiB limit",
            Self::Transform(_) if zh => "无法应用所选转换，请检查内容格式",
            Self::Transform(_) => "The selected transform can't be applied. Check the content.",
        }
    }
}

/// Indices into `entries` in merge order. Ties keep selection order.
pub fn ordered_indices(entries: &[ComposeEntry], order: MergeOrder) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..entries.len()).collect();
    match order {
        MergeOrder::Selection => {}
        MergeOrder::OldestFirst => {
            indices.sort_by_key(|&index| (entries[index].copied_at, index));
        }
        MergeOrder::NewestFirst => {
            indices.sort_by_key(|&index| (Reverse(entries[index].copied_at), index));
        }
    }
    indices
}

/// Bytes of the merged text, including every separator, before an optional transform.
pub fn merged_bytes(entries: &[ComposeEntry], separator: &str) -> Result<usize, ComposeError> {
    let mut total = 0usize;
    for entry in entries {
        total = total
            .checked_add(entry.text.len())
            .ok_or(ComposeError::TooLarge)?;
        if total > MAX_OUTPUT_BYTES {
            return Err(ComposeError::TooLarge);
        }
    }
    let separators = separator
        .len()
        .checked_mul(entries.len().saturating_sub(1))
        .ok_or(ComposeError::TooLarge)?;
    let total = total
        .checked_add(separators)
        .ok_or(ComposeError::TooLarge)?;
    if total > MAX_OUTPUT_BYTES {
        return Err(ComposeError::TooLarge);
    }
    Ok(total)
}

/// A bounded preview of the final output. A transform runs on the complete text so the
/// displayed prefix is the beginning of what Copy and Paste will produce.
pub fn preview(
    entries: &[ComposeEntry],
    order: MergeOrder,
    separator: &str,
    transform: Option<Transform>,
) -> Result<ComposePreview, ComposeError> {
    let bytes = merged_bytes(entries, separator)?;
    let text = match transform {
        Some(transform) => {
            let output = build_output(entries, order, separator, bytes)?;
            let output = transform.apply(&output).map_err(ComposeError::Transform)?;
            let bytes = output.len();
            let text = prefix(&output);
            return Ok(ComposePreview {
                truncated: bytes > text.len(),
                text,
                bytes,
            });
        }
        None => build_prefix(entries, order, separator, bytes),
    };
    Ok(ComposePreview {
        truncated: bytes > text.len(),
        text,
        bytes,
    })
}

/// The complete output for Copy or Paste, bounded by [`MAX_TEXT_OUTPUT_BYTES`].
pub fn output(
    entries: &[ComposeEntry],
    order: MergeOrder,
    separator: &str,
    transform: Option<Transform>,
) -> Result<String, ComposeError> {
    let bytes = merged_bytes(entries, separator)?;
    let output = build_output(entries, order, separator, bytes)?;
    match transform {
        Some(transform) => transform.apply(&output).map_err(ComposeError::Transform),
        None => Ok(output),
    }
}

fn build_output(
    entries: &[ComposeEntry],
    order: MergeOrder,
    separator: &str,
    bytes: usize,
) -> Result<String, ComposeError> {
    let mut output = String::with_capacity(bytes);
    for (position, index) in ordered_indices(entries, order).into_iter().enumerate() {
        if position > 0 {
            output.push_str(separator);
        }
        output.push_str(&entries[index].text);
    }
    Ok(output)
}

fn build_prefix(
    entries: &[ComposeEntry],
    order: MergeOrder,
    separator: &str,
    bytes: usize,
) -> String {
    let mut text = String::with_capacity(bytes.min(PREVIEW_BYTES));
    for (position, index) in ordered_indices(entries, order).into_iter().enumerate() {
        if position > 0 && !append_limited(&mut text, separator) {
            return text;
        }
        if !append_limited(&mut text, &entries[index].text) {
            return text;
        }
    }
    text
}

fn prefix(text: &str) -> String {
    let mut preview = String::with_capacity(text.len().min(PREVIEW_BYTES));
    append_limited(&mut preview, text);
    preview
}

fn append_limited(output: &mut String, piece: &str) -> bool {
    let remaining = PREVIEW_BYTES - output.len();
    if piece.len() <= remaining {
        output.push_str(piece);
        return true;
    }
    let mut end = remaining;
    while !piece.is_char_boundary(end) {
        end -= 1;
    }
    output.push_str(&piece[..end]);
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: i64, text: impl Into<String>, copied_at: i64) -> ComposeEntry {
        ComposeEntry {
            id,
            text: text.into(),
            copied_at,
        }
    }

    fn joined(entries: &[ComposeEntry], order: MergeOrder, separator: &str) -> String {
        output(entries, order, separator, None).unwrap()
    }

    #[test]
    fn keeps_selection_order_and_sorts_copy_times_with_stable_ties() {
        let entries = [entry(40, "a", 20), entry(20, "b", 20), entry(10, "c", 10)];
        assert_eq!(joined(&entries, MergeOrder::Selection, "|"), "a|b|c");
        assert_eq!(joined(&entries, MergeOrder::OldestFirst, "|"), "c|a|b");
        assert_eq!(joined(&entries, MergeOrder::NewestFirst, "|"), "a|b|c");
    }

    #[test]
    fn joins_with_every_preset_separator_and_custom_text() {
        let entries = [entry(1, "a", 0), entry(2, "b", 0)];
        assert_eq!(joined(&entries, MergeOrder::Selection, "\n"), "a\nb");
        assert_eq!(joined(&entries, MergeOrder::Selection, "\t"), "a\tb");
        assert_eq!(joined(&entries, MergeOrder::Selection, ","), "a,b");
        assert_eq!(joined(&entries, MergeOrder::Selection, " "), "a b");
        assert_eq!(joined(&entries, MergeOrder::Selection, "😺"), "a😺b");
        assert_eq!(merged_bytes(&entries, "😺"), Ok(1 + 4 + 1));
    }

    #[test]
    fn preview_stops_at_a_utf8_boundary_and_reports_the_full_size() {
        let entries = [entry(1, "x".repeat(PREVIEW_BYTES), 0), entry(2, "b", 0)];
        let rendered = preview(&entries, MergeOrder::Selection, "😺", None).unwrap();
        assert_eq!(rendered.text.len(), PREVIEW_BYTES);
        assert_eq!(rendered.bytes, PREVIEW_BYTES + 4 + 1);
        assert!(rendered.truncated);
        assert_eq!(
            preview(&entries, MergeOrder::Selection, "😺", None)
                .unwrap()
                .text,
            "x".repeat(PREVIEW_BYTES)
        );
    }
}
