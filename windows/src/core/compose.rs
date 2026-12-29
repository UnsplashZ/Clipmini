//! Merge ordering, separators and bounded output for the compose window.

use std::cmp::Reverse;

#[cfg(test)]
use crate::config::RowKind;
use crate::config::RowModel;
use crate::platform::formats::{RichTextExtract, capture_text_result};
use clipmini::History;
use clipmini::constants::MAX_TEXT_OUTPUT_BYTES;
use clipmini::table::Table;
use clipmini::transform::{OUTPUT_TOO_LARGE, Transform, output_len};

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
    /// List summary only. The worker loads the body by ID.
    pub text: String,
    pub copied_at: i64,
}

impl From<&RowModel> for ComposeEntry {
    fn from(row: &RowModel) -> Self {
        Self {
            id: row.summary.id,
            text: row.summary.summary.clone(),
            copied_at: row.summary.created_at,
        }
    }
}

#[cfg(test)]
pub fn selection(
    rows: &[RowModel],
    checked: &[i64],
    zh: bool,
) -> Result<(Vec<ComposeEntry>, usize), String> {
    let mut entries = Vec::new();
    let mut skipped_images = 0;
    for id in checked {
        let Some(row) = rows.iter().find(|row| row.summary.id == *id) else {
            return Err(ComposeError::Missing.message(zh).to_owned());
        };
        if row.kind == RowKind::Image {
            skipped_images += 1;
        } else {
            entries.push(ComposeEntry::from(row));
        }
    }
    if entries.len() < 2 {
        let counts = selection_counts(entries.len(), skipped_images, zh);
        return Err(if zh {
            format!("{counts}，至少需要两条文本")
        } else {
            format!("{counts}. Select at least two text items.")
        });
    }
    Ok((entries, skipped_images))
}

pub fn selection_counts(texts: usize, images: usize, zh: bool) -> String {
    let selected = texts + images;
    if zh {
        format!("已选 {selected} 项 · 合并 {texts} 条文本 · 跳过 {images} 张图片")
    } else {
        format!("{selected} selected · {texts} text items · {images} images skipped")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposePreview {
    pub text: String,
    pub bytes: usize,
    pub truncated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposeError {
    Missing,
    Unreadable,
    ContainsNull,
    NoExtractableText,
    Cancelled,
    TooLarge,
    Transform(&'static str),
}

impl ComposeError {
    pub fn message(self, zh: bool) -> &'static str {
        match self {
            Self::Missing if zh => "所选记录已删除或过期，请重新选择",
            Self::Missing => "A selected item was deleted or expired. Select the items again.",
            Self::Unreadable if zh => "无法读取所选记录的文本，请重新选择",
            Self::Unreadable => "Could not read the selected text. Select the items again.",
            Self::ContainsNull if zh => "文本中含有空字符（NUL），无法写入剪贴板",
            Self::ContainsNull => "Text containing NUL cannot be written to the clipboard.",
            Self::NoExtractableText if zh => "所选记录中没有可提取的文本",
            Self::NoExtractableText => "A selected item has no extractable text.",
            Self::Cancelled if zh => "已取消合并",
            Self::Cancelled => "Merge cancelled",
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposeRequest {
    pub ids: Vec<i64>,
    pub separator: String,
    pub transform: Option<Transform>,
}

impl ComposeRequest {
    pub fn new(
        entries: &[ComposeEntry],
        order: MergeOrder,
        separator: &str,
        transform: Option<Transform>,
    ) -> Self {
        let ids = ordered_indices(entries, order)
            .into_iter()
            .map(|index| entries[index].id)
            .collect();
        Self {
            ids,
            separator: separator.to_owned(),
            transform,
        }
    }

    pub fn load(
        &self,
        history: &History,
        preview: bool,
        cancelled: impl Fn() -> bool,
    ) -> Result<ComposePreview, ComposeError> {
        const FALLBACK_PLAIN_UTIS: &[&str] = &[
            clipmini::UTI_UTF8_PLAIN_TEXT,
            clipmini::UTI_UTF16_EXTERNAL_PLAIN_TEXT,
            clipmini::UTI_PLAIN_TEXT,
            clipmini::UTI_NS_STRING_PBOARD_TYPE,
        ];
        self.merge(
            preview,
            |id, remaining| {
                let mut found = history
                    .load_first_matching(id, &[clipmini::UTI_UTF16_PLAIN_TEXT])
                    .map_err(|_| ComposeError::Unreadable)?
                    .ok_or(ComposeError::Missing)?;
                if cancelled() {
                    return Err(ComposeError::Cancelled);
                }
                if found.representations.is_empty() {
                    found = history
                        .load_first_matching(id, FALLBACK_PLAIN_UTIS)
                        .map_err(|_| ComposeError::Unreadable)?
                        .ok_or(ComposeError::Missing)?;
                    if cancelled() {
                        return Err(ComposeError::Cancelled);
                    }
                }
                if let Some(rep) = found.representations.first() {
                    return clipmini::model::decode_plain_text_limited(rep, remaining).map_err(
                        |error| match error {
                            clipmini::model::BoundedTextError::TooLarge => ComposeError::TooLarge,
                            clipmini::model::BoundedTextError::NulByte => {
                                ComposeError::ContainsNull
                            }
                        },
                    );
                }
                let capture = history
                    .load(id)
                    .map_err(|_| ComposeError::Unreadable)?
                    .ok_or(ComposeError::Missing)?;
                if cancelled() {
                    return Err(ComposeError::Cancelled);
                }
                match capture_text_result(&capture) {
                    RichTextExtract::Text(text) => Ok(text),
                    RichTextExtract::NoText => Err(ComposeError::NoExtractableText),
                    RichTextExtract::Malformed => Err(ComposeError::Unreadable),
                    RichTextExtract::TooLarge => Err(ComposeError::TooLarge),
                }
            },
            || {
                history
                    .contains_all(&self.ids)
                    .map_err(|_| ComposeError::Unreadable)
            },
            &cancelled,
        )
    }

    fn merge(
        &self,
        preview: bool,
        mut load: impl FnMut(i64, usize) -> Result<String, ComposeError>,
        still_present: impl FnOnce() -> Result<bool, ComposeError>,
        cancelled: impl Fn() -> bool,
    ) -> Result<ComposePreview, ComposeError> {
        let check = || {
            if cancelled() {
                Err(ComposeError::Cancelled)
            } else {
                Ok(())
            }
        };
        check()?;
        if self.ids.is_empty() {
            return Err(ComposeError::Missing);
        }
        if self.separator.contains('\0') {
            return Err(ComposeError::ContainsNull);
        }
        let separators = self
            .separator
            .len()
            .checked_mul(self.ids.len() - 1)
            .ok_or(ComposeError::TooLarge)?;
        let mut bytes = output_len([separators]).map_err(|_| ComposeError::TooLarge)?;
        let needs_full_text =
            !preview || matches!(self.transform, Some(t) if t != Transform::PlainText);
        let mut text = String::new();
        let mut prefix_complete = false;
        for (position, &id) in self.ids.iter().enumerate() {
            check()?;
            let remaining = MAX_OUTPUT_BYTES.saturating_sub(bytes);
            let body = load(id, remaining)?;
            check()?;
            if body.contains('\0') {
                return Err(ComposeError::ContainsNull);
            }
            bytes = output_len([bytes, body.len()]).map_err(|_| ComposeError::TooLarge)?;
            let separator = if position == 0 {
                ""
            } else {
                self.separator.as_str()
            };
            if needs_full_text {
                let needed = text.len() + separator.len() + body.len();
                if needed > text.capacity() {
                    let capacity = (2 * text.capacity()).clamp(needed, MAX_OUTPUT_BYTES);
                    text.reserve_exact(capacity - text.len());
                }
                text.push_str(separator);
                text.push_str(&body);
            } else if !prefix_complete {
                prefix_complete =
                    !append_limited(&mut text, separator) || !append_limited(&mut text, &body);
            }
        }
        check()?;
        if let Some(transform) = self.transform
            && transform != Transform::PlainText
        {
            text = apply_transform(transform, &text).map_err(|error| match error {
                OUTPUT_TOO_LARGE => ComposeError::TooLarge,
                _ => ComposeError::Transform(error),
            })?;
            if text.contains('\0') {
                return Err(ComposeError::ContainsNull);
            }
            bytes = output_len([text.len()]).map_err(|_| ComposeError::TooLarge)?;
            if preview && bytes > PREVIEW_BYTES {
                let mut prefix = String::with_capacity(PREVIEW_BYTES);
                append_limited(&mut prefix, &text);
                text = prefix;
            }
        }
        check()?;
        if !still_present()? {
            return Err(ComposeError::Missing);
        }
        check()?;
        Ok(ComposePreview {
            truncated: bytes > text.len(),
            text,
            bytes,
        })
    }
}

/// Windows text is already decoded, so a leading BOM is actual cell content.
pub fn apply_transform(transform: Transform, text: &str) -> Result<String, &'static str> {
    if transform == Transform::Transpose {
        let table = Table::parse_preserving_bom(text).ok_or(clipmini::transform::INVALID_TABLE)?;
        table
            .export(text, 0..table.rows(), 0..table.cols(), true)
            .ok_or(OUTPUT_TOO_LARGE)
    } else {
        transform.apply(text)
    }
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

    fn render(
        entries: &[ComposeEntry],
        order: MergeOrder,
        separator: &str,
        preview: bool,
    ) -> ComposePreview {
        ComposeRequest::new(entries, order, separator, None)
            .merge(
                preview,
                |id, _| {
                    Ok(entries
                        .iter()
                        .find(|entry| entry.id == id)
                        .unwrap()
                        .text
                        .clone())
                },
                || Ok(true),
                || false,
            )
            .unwrap()
    }

    fn joined(entries: &[ComposeEntry], order: MergeOrder, separator: &str) -> String {
        render(entries, order, separator, false).text
    }

    #[test]
    fn checks_full_input_separator_and_result_before_preview_truncation() {
        for (body, separator, transform) in [
            ("x".repeat(PREVIEW_BYTES + 1) + "\0", "", None),
            ("x".repeat(PREVIEW_BYTES + 1), "\0", None),
            ("\0".to_string(), "", Some(Transform::UrlEncode)),
            (
                "x".repeat(PREVIEW_BYTES + 1) + "%00",
                "",
                Some(Transform::UrlDecode),
            ),
        ] {
            let request = ComposeRequest {
                ids: vec![1, 2],
                separator: separator.into(),
                transform,
            };
            for preview in [true, false] {
                assert_eq!(
                    request.merge(preview, |_, _| Ok(body.clone()), || Ok(true), || false),
                    Err(ComposeError::ContainsNull)
                );
            }
        }
        assert_eq!(
            apply_transform(Transform::Transpose, "\u{feff}A\tB").unwrap(),
            "\u{feff}A\nB"
        );
    }

    #[test]
    fn loads_rtf_only_history_and_rejects_nontext_and_nulls() {
        let dir = std::env::temp_dir().join(format!(
            "clipmini-compose-rtf-{}",
            getrandom::u64().unwrap()
        ));
        std::fs::create_dir(&dir).unwrap();
        let history = History::open(&dir.join("history.db"), [0x19; 32]).unwrap();
        for (data, expected) in [
            (r"{\rtf1 hello}", Ok("hello".to_owned())),
            (r"{\rtf1 {\pict abc}}", Err(ComposeError::NoExtractableText)),
            (r"{\rtf1 \u0?}", Err(ComposeError::ContainsNull)),
        ] {
            let id = history
                .save(
                    clipmini::Capture {
                        created_at: clipmini::now_millis(),
                        source_app: None,
                        mode: clipmini::SaveMode::Standard,
                        representations: vec![clipmini::Representation {
                            uti: clipmini::UTI_RTF.into(),
                            data: data.as_bytes().to_vec(),
                        }],
                    },
                    &Default::default(),
                    0,
                    &Default::default(),
                )
                .unwrap()
                .unwrap();
            let request = ComposeRequest {
                ids: vec![id],
                separator: String::new(),
                transform: None,
            };
            assert_eq!(
                request.load(&history, true, || false).map(|p| p.text),
                expected
            );
        }
        drop(history);
        std::fs::remove_dir_all(dir).unwrap();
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
        assert_eq!(render(&entries, MergeOrder::Selection, "😺", true).bytes, 6);
    }

    #[test]
    fn preview_stops_at_a_utf8_boundary_and_reports_the_full_size() {
        let entries = [entry(1, "x".repeat(PREVIEW_BYTES), 0), entry(2, "b", 0)];
        let rendered = render(&entries, MergeOrder::Selection, "😺", true);
        assert_eq!(rendered.text.len(), PREVIEW_BYTES);
        assert_eq!(rendered.bytes, PREVIEW_BYTES + 4 + 1);
        assert!(rendered.truncated);
        assert_eq!(rendered.text, "x".repeat(PREVIEW_BYTES));
        let entries = [entry(1, "x".repeat(PREVIEW_BYTES - 1), 0), entry(2, "b", 0)];
        assert_eq!(
            render(&entries, MergeOrder::Selection, "😺", true).text,
            "x".repeat(PREVIEW_BYTES - 1)
        );
    }

    #[test]
    fn includes_utf8_separator_in_exact_output_limit_and_stops_at_overflow() {
        let request = ComposeRequest {
            ids: vec![4, 9],
            separator: "😺".into(),
            transform: None,
        };
        let run = |extra: usize| {
            request.merge(
                true,
                |id, _| {
                    Ok(if id == 4 {
                        "x".repeat(MAX_OUTPUT_BYTES - 5)
                    } else {
                        "b".repeat(1 + extra)
                    })
                },
                || Ok(true),
                || false,
            )
        };
        assert_eq!(run(0).unwrap().bytes, MAX_OUTPUT_BYTES);
        assert_eq!(run(1), Err(ComposeError::TooLarge));
        assert!(ComposeError::TooLarge.message(true).contains("64 MiB"));
    }

    #[test]
    fn transform_uses_entire_body_and_reports_expanded_size() {
        let mut request = ComposeRequest {
            ids: vec![2],
            separator: String::new(),
            transform: Some(Transform::Trim),
        };
        let preview = request
            .merge(
                true,
                |_, _| Ok(" ".repeat(PREVIEW_BYTES) + "结果"),
                || Ok(true),
                || false,
            )
            .unwrap();
        assert_eq!(preview.text, "结果");
        assert_eq!(preview.bytes, 6);
        request.transform = Some(Transform::UrlEncode);
        let result = request.merge(
            true,
            |_, _| Ok(" ".repeat(MAX_OUTPUT_BYTES / 3 + 1)),
            || Ok(true),
            || false,
        );
        assert_eq!(result, Err(ComposeError::TooLarge));
    }

    #[test]
    fn plain_text_transform_skips_full_preview_materialization_and_checks_budget() {
        let request = ComposeRequest {
            ids: vec![1, 2],
            separator: "|".into(),
            transform: Some(Transform::PlainText),
        };
        let mut seen_budgets = Vec::new();
        let preview = request
            .merge(
                true,
                |id, remaining| {
                    seen_budgets.push((id, remaining));
                    Ok(if id == 1 {
                        "a".repeat(PREVIEW_BYTES + 10)
                    } else {
                        "b".into()
                    })
                },
                || Ok(true),
                || false,
            )
            .unwrap();
        assert_eq!(
            seen_budgets,
            [
                (1, MAX_OUTPUT_BYTES - 1),
                (2, MAX_OUTPUT_BYTES - 1 - (PREVIEW_BYTES + 10)),
            ]
        );
        assert!(preview.truncated);
        assert_eq!(preview.text.len(), PREVIEW_BYTES);
        assert_eq!(preview.bytes, PREVIEW_BYTES + 10 + 1 + 1);

        let with_nul = request.merge(
            true,
            |_, _| Ok("a".repeat(PREVIEW_BYTES + 1) + "\0"),
            || Ok(true),
            || false,
        );
        assert_eq!(with_nul, Err(ComposeError::ContainsNull));

        let oversized = request.merge(
            false,
            |_, remaining| Ok("x".repeat(remaining + 1)),
            || Ok(true),
            || false,
        );
        assert_eq!(oversized, Err(ComposeError::TooLarge));
    }

    #[test]
    fn load_uses_bounded_plain_text_decoding_and_fallback_utis() {
        let dir = std::env::temp_dir().join(format!(
            "clipmini-compose-bounded-{}",
            getrandom::u64().unwrap()
        ));
        std::fs::create_dir(&dir).unwrap();
        let history = History::open(&dir.join("history.db"), [0x21; 32]).unwrap();
        let save = |uti: &str, data: Vec<u8>| {
            history
                .save(
                    clipmini::Capture {
                        created_at: clipmini::now_millis(),
                        source_app: None,
                        mode: clipmini::SaveMode::TextOnly,
                        representations: vec![clipmini::Representation {
                            uti: uti.to_owned(),
                            data,
                        }],
                    },
                    &Default::default(),
                    0,
                    &Default::default(),
                )
                .unwrap()
                .unwrap()
        };
        let half = MAX_OUTPUT_BYTES / 2;
        let big_utf8 = save(clipmini::UTI_UTF8_PLAIN_TEXT, vec![b'a'; half + 1]);
        let other_utf8 = save(clipmini::UTI_UTF8_PLAIN_TEXT, vec![b'b'; half]);
        let nul_utf8 = save(clipmini::UTI_UTF8_PLAIN_TEXT, b"ok\0bad".to_vec());
        let valid_utf8 = save(clipmini::UTI_UTF8_PLAIN_TEXT, b"hello".to_vec());

        assert_eq!(
            ComposeRequest {
                ids: vec![big_utf8, other_utf8],
                separator: String::new(),
                transform: None,
            }
            .load(&history, true, || false),
            Err(ComposeError::TooLarge)
        );
        assert_eq!(
            ComposeRequest {
                ids: vec![nul_utf8],
                separator: String::new(),
                transform: None,
            }
            .load(&history, true, || false),
            Err(ComposeError::ContainsNull)
        );
        assert_eq!(
            ComposeRequest {
                ids: vec![valid_utf8],
                separator: String::new(),
                transform: Some(Transform::PlainText),
            }
            .load(&history, true, || false)
            .unwrap()
            .text,
            "hello"
        );
        drop(history);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stops_between_reads_and_rechecks_deleted_sources_after_loading() {
        let request = ComposeRequest {
            ids: vec![8, 4, 9],
            separator: "|".into(),
            transform: None,
        };
        let cancelled = std::cell::Cell::new(false);
        let mut read = Vec::new();
        let result = request.merge(
            false,
            |id, _| {
                read.push(id);
                cancelled.set(true);
                Ok("ab".into())
            },
            || Ok(true),
            || cancelled.get(),
        );
        assert_eq!(result, Err(ComposeError::Cancelled));
        assert_eq!(read, [8]);
        let result = request.merge(
            false,
            |id, _| {
                if id == 4 {
                    Err(ComposeError::Missing)
                } else {
                    Ok(id.to_string())
                }
            },
            || Ok(true),
            || false,
        );
        assert_eq!(result, Err(ComposeError::Missing));
        let result = request.merge(true, |id, _| Ok(id.to_string()), || Ok(false), || false);
        assert_eq!(result, Err(ComposeError::Missing));
    }

    #[test]
    fn loads_full_encrypted_bodies_by_id_and_refuses_deleted_source_on_submit() {
        let dir =
            std::env::temp_dir().join(format!("clipmini-compose-{}", getrandom::u64().unwrap()));
        std::fs::create_dir(&dir).unwrap();
        let history = History::open(&dir.join("history.db"), [0x19; 32]).unwrap();
        let save = |text: &str| {
            let capture = clipmini::Capture {
                created_at: clipmini::now_millis(),
                source_app: None,
                mode: clipmini::SaveMode::TextOnly,
                representations: vec![clipmini::Representation {
                    uti: clipmini::UTI_UTF16_PLAIN_TEXT.to_owned(),
                    data: text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
                }],
            };
            history
                .save(
                    capture,
                    &clipmini::Retention::default(),
                    0,
                    &Default::default(),
                )
                .unwrap()
                .unwrap()
        };
        let body = "甲".repeat(PREVIEW_BYTES);
        let first = save(&body);
        let second = save("乙");
        let request = ComposeRequest {
            ids: vec![second, first],
            separator: "|".into(),
            transform: None,
        };
        let preview = request.load(&history, true, || false).unwrap();
        assert!(preview.truncated);
        assert_eq!(preview.bytes, body.len() + "乙|".len());
        assert_eq!(
            request.load(&history, false, || false).unwrap().text,
            format!("乙|{body}")
        );
        history.delete(first).unwrap();
        assert_eq!(
            request.load(&history, false, || false),
            Err(ComposeError::Missing)
        );
        drop(history);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn skips_images_in_selection_order_and_explains_insufficient_text() {
        let rows: Vec<_> = (1..=3)
            .map(|id| {
                let summary = clipmini::EntrySummary {
                    id,
                    created_at: id,
                    source_app: None,
                    kind: if id == 2 {
                        clipmini::EntryKind::Image
                    } else {
                        clipmini::EntryKind::Text
                    },
                    mode: clipmini::SaveMode::Standard,
                    summary: id.to_string(),
                    size_bytes: 1,
                    has_text: id != 2,
                };
                RowModel {
                    kind: RowKind::from_entry(&summary),
                    display_title: summary.summary.clone(),
                    summary,
                    hit: None,
                    source_label: String::new(),
                    time_label: String::new(),
                }
            })
            .collect();
        let (entries, skipped) = selection(&rows, &[3, 2, 1], true).unwrap();
        assert_eq!(skipped, 1);
        assert_eq!(
            entries.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            [3, 1]
        );
        assert_eq!(
            selection(&rows, &[2, 1], true).unwrap_err(),
            "已选 2 项 · 合并 1 条文本 · 跳过 1 张图片，至少需要两条文本"
        );
        assert!(
            selection(&rows, &[2], false)
                .unwrap_err()
                .contains("at least two")
        );
        assert_eq!(
            selection(&rows, &[3, 1, 7], false).unwrap_err(),
            ComposeError::Missing.message(false)
        );
    }
}
