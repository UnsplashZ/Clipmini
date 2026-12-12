use std::ops::Range;

use objc2::rc::Retained;
use objc2::{define_class, msg_send, AnyThread, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSAccessibilityCheckBoxRole, NSBackgroundColorAttributeName, NSBezierPath,
    NSButton, NSButtonType, NSCellImagePosition, NSColor, NSControlStateValueOn,
    NSForegroundColorAttributeName, NSTextField,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSMutableAttributedString, NSPoint, NSRange, NSRect, NSSize,
    NSString,
};

use super::{as_any, centered};

pub(super) const CHECKBOX_HEIGHT: f64 = 24.0;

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

pub(super) fn set_label(label: &NSTextField, text: &str, hit: Option<Range<usize>>) {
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
            as_any(&*NSColor::findHighlightColor()),
            range,
        );
        highlighted.addAttribute_value_range(
            NSForegroundColorAttributeName,
            as_any(&*NSColor::blackColor()),
            range,
        );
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
    fn panel_hit_range_maps_utf8_to_utf16() {
        let prefix = "…甲🙂 ";
        let matched = "e\u{301}\n🧾";
        let snippet = format!("{prefix}{matched} 再出现 {matched}");
        let hit = prefix.len()..prefix.len() + matched.len();
        assert_eq!(utf16_range(&snippet, hit), NSRange::new(5, 5));
    }
}
