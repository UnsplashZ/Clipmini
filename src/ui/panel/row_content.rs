use std::borrow::Cow;
use std::ops::Range;

use clipmini::{constants::SUMMARY_MAX_CHARS, history::SearchHit, EntryKind, SaveMode};
use objc2::rc::Retained;
use objc2::{define_class, msg_send, AnyThread, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSAccessibilityCheckBoxRole, NSAttributedStringNSStringDrawing,
    NSBackgroundColorAttributeName, NSBezierPath, NSButton, NSButtonType, NSCellImagePosition,
    NSColor, NSControlStateValueOn, NSForegroundColorAttributeName, NSTextField,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSMutableAttributedString, NSPoint, NSRange, NSRect, NSSize,
    NSString,
};

use super::{as_any, centered, Palette, RowModel, Strings};
use clipmini::table::Table;

pub(super) const CHECKBOX_HEIGHT: f64 = 24.0;

pub(super) fn title<'a>(
    original: &'a str,
    hit: Option<&'a SearchHit>,
) -> (Cow<'a, str>, Option<Range<usize>>) {
    if let Some(hit) = hit {
        return (
            Cow::Owned(hit.snippet.replace(['\r', '\n', '\t'], " ")),
            Some(hit.range.clone()),
        );
    }
    let text = original.trim();
    let line = text.split_once(['\r', '\n']).map_or(text, |(line, _)| line);
    let text = if line.contains('\t') {
        Cow::Owned(line.replace('\t', "　"))
    } else {
        Cow::Borrowed(line)
    };
    (text, None)
}

pub(super) fn row_table_dimensions(row: &RowModel, strings: &Strings) -> Option<String> {
    if row.summary.mode != SaveMode::TableText || row.summary.kind == EntryKind::Image {
        return None;
    }
    table_dimensions(&row.summary.summary, strings)
}

fn table_dimensions(summary: &str, strings: &Strings) -> Option<String> {
    if summary.chars().count() == SUMMARY_MAX_CHARS {
        return None;
    }
    let table = Table::parse(summary)?;
    let (rows, cols) = (table.rows(), table.cols());
    Some(if strings.zh() {
        format!("{rows} 行 × {cols} 列")
    } else {
        format!("{rows} × {cols}")
    })
}

pub(super) fn metadata(
    row: &RowModel,
    table_dim: Option<&str>,
    original: &str,
) -> String {
    let detail = match (row.summary.kind, row.summary.mode) {
        (EntryKind::Image, _) => row.thumbnail.as_ref().map(|thumbnail| {
            let (width, height) = thumbnail.pixels;
            format!("{width} × {height}")
        }),
        (_, SaveMode::TableText) => {
            table_dim.map(|size| format!("{} · {size}", row.mode_label))
        }
        _ => None,
    };
    let detail = detail.as_deref().unwrap_or(&row.mode_label);
    if detail == original && row.summary.kind == EntryKind::Image {
        format!("· {}", row.time_label)
    } else {
        format!("· {} · {detail}", row.time_label)
    }
}

define_class!(
    #[unsafe(super = NSButton)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    struct RowCheckbox;

    impl RowCheckbox {
        #[unsafe(method(drawRect:))]
        fn draw_check(&self, _dirty: NSRect) {
            let square = self.mark_bounds();
            let side = square.size.width;
            let scale = self.bounds().size.height / CHECKBOX_HEIGHT;
            let outline = self.mark_outline();
            if self.state() == NSControlStateValueOn {
                NSColor::controlAccentColor().setFill();
                outline.fill();
                NSColor::alternateSelectedControlTextColor().setStroke();
                let origin = square.origin;
                let mark = NSBezierPath::bezierPath();
                mark.moveToPoint(NSPoint::new(origin.x + side * 0.24, origin.y + side * 0.48));
                mark.lineToPoint(NSPoint::new(origin.x + side * 0.43, origin.y + side * 0.66));
                mark.lineToPoint(NSPoint::new(origin.x + side * 0.77, origin.y + side * 0.32));
                mark.setLineWidth(2.0 * scale);
                mark.stroke();
            } else {
                NSColor::secondaryLabelColor().setStroke();
                outline.setLineWidth(scale);
                outline.stroke();
            }
        }

        #[unsafe(method(drawFocusRingMask))]
        fn draw_focus_mask(&self) {
            self.mark_outline().fill();
        }

        #[unsafe(method(focusRingMaskBounds))]
        fn focus_mask_bounds(&self) -> NSRect {
            self.mark_bounds()
        }
    }
);

impl RowCheckbox {
    fn mark_bounds(&self) -> NSRect {
        let bounds = self.bounds();
        let side = (15.0 * bounds.size.height / CHECKBOX_HEIGHT).round();
        centered(bounds, NSSize::new(side, side))
    }

    fn mark_outline(&self) -> Retained<NSBezierPath> {
        let square = self.mark_bounds();
        let radius = square.size.width / 4.0;
        NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(square, radius, radius)
    }
}

pub(super) fn checkbox(mtm: MainThreadMarker) -> Retained<NSButton> {
    let this = RowCheckbox::alloc(mtm).set_ivars(());
    let button: Retained<RowCheckbox> =
        unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
    button.setButtonType(NSButtonType::Switch);
    button.setTitle(ns_string!(""));
    button.setImagePosition(NSCellImagePosition::ImageOnly);
    button.setAccessibilityElement(true);
    button.setAccessibilityRole(Some(unsafe { NSAccessibilityCheckBoxRole }));
    button.into_super()
}

pub(super) fn set_label(
    label: &NSTextField,
    text: &str,
    hit: Option<Range<usize>>,
    width: f64,
    colors: &Palette,
) {
    label.setStringValue(&NSString::from_str(text));
    let Some(range) = hit.filter(|range| !range.is_empty()) else {
        return;
    };
    let range = utf16_range(text, range);
    let plain = label.attributedStringValue();
    let highlighted = NSMutableAttributedString::initWithAttributedString(
        NSMutableAttributedString::alloc(),
        &plain,
    );
    unsafe {
        highlighted.addAttribute_value_range(
            NSBackgroundColorAttributeName,
            as_any(&*colors.highlight),
            range,
        );
        highlighted.addAttribute_value_range(
            NSForegroundColorAttributeName,
            as_any(&*colors.highlight_text),
            range,
        );
    }
    if range.location > 0 && plain.size().width > width {
        let string = plain.string();
        let mut start = 0;
        while start < range.location {
            let prefix = NSRange::new(start, range.location - start);
            if plain.attributedSubstringFromRange(prefix).size().width <= width / 2.0 {
                break;
            }
            let middle = start + prefix.length / 2;
            let cluster = string.rangeOfComposedCharacterSequenceAtIndex(middle);
            start = (cluster.location + cluster.length).min(range.location);
        }
        if start > 0 {
            highlighted
                .replaceCharactersInRange_withString(NSRange::new(0, start), ns_string!("…"));
        }
    }
    label.setAttributedStringValue(&highlighted);
}

fn utf16_range(text: &str, hit: Range<usize>) -> NSRange {
    NSRange::new(
        text[..hit.start].encode_utf16().count(),
        text[hit].encode_utf16().count(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_title_is_one_line_and_preserves_hit_offsets() {
        let body = "编号\t渠道\r\n0001\t中文";
        assert_eq!(title(body, None).0, "编号　渠道");
        assert_eq!(title("\n  订单\r明细", None).0, "订单");
        assert_eq!(title("（未公证）", None).0, "（未公证）");
        let hit = SearchHit {
            snippet: body.into(),
            range: body.find("中文").unwrap()..body.len(),
            source: false,
        };
        let (text, highlight) = title(body, Some(&hit));
        assert_eq!(&text[highlight.unwrap()], "中文");
        assert!(!text.contains(['\n', '\r', '\t']));
    }

    #[test]
    fn table_size_requires_a_complete_summary() {
        let strings = Strings::new(true);
        assert_eq!(
            table_dimensions("甲\t乙\n1\t2", &strings).as_deref(),
            Some("2 行 × 2 列")
        );
        let prefix = format!("甲\t{}", "乙".repeat(SUMMARY_MAX_CHARS - 2));
        assert_eq!(table_dimensions(&prefix, &strings), None);
    }

    #[test]
    fn panel_hit_range_maps_utf8_to_utf16() {
        let prefix = "…甲🙂 ";
        let matched = "e\u{301}\n🧾";
        let snippet = format!("{prefix}{matched} 再出现 {matched}");
        let hit = prefix.len()..prefix.len() + matched.len();
        assert_eq!(utf16_range(&snippet, hit), NSRange::new(5, 5));
    }
}
