use std::cell::Cell;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSApplication, NSBezelStyle, NSBezierPath, NSButton, NSCellImagePosition,
    NSColor, NSFocusRingPlacement, NSFocusRingType, NSFont, NSFontAttributeName,
    NSForegroundColorAttributeName, NSGraphicsContext, NSImage, NSImageSymbolConfiguration,
    NSSearchField, NSSearchFieldCell, NSSetFocusRingStyle, NSView, NSWorkspace,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSDictionary, NSMutableAttributedString, NSPoint, NSRange, NSRect,
    NSSize, NSString,
};

use super::{as_any, frame, line_height, style::Palette, PanelDataSource};

#[derive(Default)]
pub(super) struct SearchColumns {
    pub icon_center: f64,
    pub text_start: f64,
}

define_class!(
    #[unsafe(super = NSSearchFieldCell)]
    #[thread_kind = MainThreadOnly]
    #[ivars = Cell<(f64, f64)>]
    pub(super) struct SearchCell;

    impl SearchCell {
        #[unsafe(method(drawWithFrame:inView:))]
        fn draw_without_border(&self, bounds: NSRect, view: &NSView) {
            let bordered = self.isBordered();
            self.setBordered(false);
            unsafe { let _: () = msg_send![super(self), drawWithFrame: bounds, inView: view]; }
            self.setBordered(bordered);
        }

        #[unsafe(method(searchButtonRectForBounds:))]
        fn search_button_rect(&self, bounds: NSRect) -> NSRect {
            let mut rect: NSRect =
                unsafe { msg_send![super(self), searchButtonRectForBounds: bounds] };
            let (icon_center, _) = self.ivars().get();
            rect.origin.x = bounds.origin.x + icon_center - rect.size.width / 2.0;
            rect
        }

        #[unsafe(method(searchTextRectForBounds:))]
        fn search_text_rect(&self, bounds: NSRect) -> NSRect {
            let mut rect: NSRect =
                unsafe { msg_send![super(self), searchTextRectForBounds: bounds] };
            let (_, text_start) = self.ivars().get();
            let right = rect.origin.x + rect.size.width;
            rect.origin.x = bounds.origin.x + text_start;
            rect.size.width = (right - rect.origin.x).max(0.0);
            if let Some(font) = self.font() {
                let height = line_height(&font).min(rect.size.height);
                rect.origin.y += (rect.size.height - height) / 2.0;
                rect.size.height = height;
            }
            rect
        }
    }
);

impl SearchCell {
    pub(super) fn new(mtm: MainThreadMarker, field: &NSSearchField) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Cell::new((0.0, 0.0)));
        let cell: Retained<Self> = unsafe { msg_send![super(this), initTextCell: ns_string!("")] };
        field.setCell(Some(&cell));
        field.setBezeled(false);
        field.setBordered(true);
        field.setDrawsBackground(false);
        field.setEditable(true);
        field.setSelectable(true);
        field.setUsesSingleLineMode(true);
        field.setFocusRingType(NSFocusRingType::None);
        field.setMaximumRecents(0);
        cell
    }

    pub(super) fn set_columns(&self, columns: SearchColumns) {
        self.ivars().set((columns.icon_center, columns.text_start));
    }

    pub(super) fn set_icon_scale(&self, scale: f64) {
        let config =
            NSImageSymbolConfiguration::configurationWithPointSize_weight(16.0 * scale, unsafe {
                objc2_app_kit::NSFontWeightRegular
            });
        if let Some(button) = self.searchButtonCell() {
            let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                ns_string!("magnifyingglass"),
                None,
            )
            .and_then(|image| image.imageWithSymbolConfiguration(&config));
            button.setImage(image.as_deref());
        }
    }
}

pub(super) struct HeaderIvars {
    search: Retained<NSSearchField>,
    scale: Cell<f64>,
}

define_class!(
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = HeaderIvars]
    pub(super) struct SearchHeader;

    impl SearchHeader {
        #[unsafe(method(drawRect:))]
        fn draw_header(&self, _dirty: NSRect) {
            let focused = self.window().is_some_and(|window| {
                window.isKeyWindow() && search_has_focus(&self.ivars().search)
            });
            let contrast =
                NSWorkspace::sharedWorkspace().accessibilityDisplayShouldIncreaseContrast();
            let full_keyboard = NSApplication::sharedApplication(self.mtm())
                .isFullKeyboardAccessEnabled();
            if focused && (contrast || full_keyboard) {
                let field = self.ivars().search.frame();
                let scale = self.ivars().scale.get();
                let ring = frame(
                    field.origin.x + 3.0,
                    field.origin.y,
                    (field.size.width - 6.0).max(0.0),
                    field.size.height,
                );
                NSGraphicsContext::saveGraphicsState_class();
                NSSetFocusRingStyle(NSFocusRingPlacement::Only);
                NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                    ring, 6.0 * scale, 6.0 * scale,
                )
                .fill();
                NSGraphicsContext::restoreGraphicsState_class();
            }
        }
    }
);

impl SearchHeader {
    pub(super) fn new(mtm: MainThreadMarker, search: Retained<NSSearchField>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(HeaderIvars {
            search,
            scale: Cell::new(1.0),
        });
        let header: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
        header.addSubview(&header.ivars().search);
        header
    }

    pub(super) fn set_scale(&self, scale: f64) {
        self.ivars().scale.set(scale);
        self.setNeedsDisplay(true);
    }
}

pub(super) fn search_has_focus(search: &NSSearchField) -> bool {
    let Some(responder) = search.window().and_then(|window| window.firstResponder()) else {
        return false;
    };
    std::ptr::eq(as_any(&*responder), as_any(search))
        || search
            .currentEditor()
            .is_some_and(|editor| std::ptr::eq(as_any(&*responder), as_any(&*editor)))
}

pub(super) fn button(
    mtm: MainThreadMarker,
    controller: &PanelDataSource,
    title: &str,
    action: Sel,
) -> Retained<NSButton> {
    let button = NSButton::initWithFrame(NSButton::alloc(mtm), NSRect::ZERO);
    button.setTitle(&NSString::from_str(title));
    button.setBezelStyle(NSBezelStyle::AccessoryBarAction);
    button.setShowsBorderOnlyWhileMouseInside(true);
    unsafe {
        button.setTarget(Some(as_any(controller)));
        button.setAction(Some(action));
    }
    button
}

pub(super) fn styled_text(
    text: &NSString,
    font: &NSFont,
    color: &NSColor,
) -> Retained<NSMutableAttributedString> {
    unsafe {
        let attributes = NSDictionary::<NSString, AnyObject>::from_slices(
            &[NSFontAttributeName, NSForegroundColorAttributeName],
            &[font, color],
        );
        NSMutableAttributedString::initWithString_attributes(
            NSMutableAttributedString::alloc(),
            text,
            Some(&attributes),
        )
    }
}

pub(super) fn style_shortcut(button: &NSButton, font: &NSFont, colors: &Palette, primary: bool) {
    let title = button.title();
    let color = if primary {
        &colors.text
    } else {
        &colors.secondary
    };
    let label_font = crate::ui::font::regular(font.pointSize());
    let styled = styled_text(&title, &label_font, color);
    if let Some((key, _)) = title.to_string().split_once(' ') {
        let range = NSRange::new(0, key.encode_utf16().count());
        unsafe {
            styled.addAttribute_value_range(NSFontAttributeName, as_any(font), range);
            styled.addAttribute_value_range(
                NSForegroundColorAttributeName,
                as_any(&*colors.text),
                range,
            );
        }
    }
    button.setAttributedTitle(&styled);
}

pub(super) fn filter_symbol(button: &NSButton, scale: f64, active: bool, colors: &Palette) {
    let symbol = if active {
        ns_string!("line.3.horizontal.decrease.circle.fill")
    } else {
        ns_string!("line.3.horizontal.decrease")
    };
    let config =
        NSImageSymbolConfiguration::configurationWithPointSize_weight(15.0 * scale, unsafe {
            objc2_app_kit::NSFontWeightRegular
        });
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        symbol,
        button.accessibilityLabel().as_deref(),
    )
    .and_then(|image| image.imageWithSymbolConfiguration(&config));
    button.setImage(image.as_deref());
    button.setBordered(false);
    button.setImagePosition(NSCellImagePosition::ImageOnly);
    let tint = if active {
        &colors.accent
    } else {
        &colors.secondary
    };
    button.setContentTintColor(Some(tint));
}

pub(super) fn centered(rect: NSRect, size: NSSize) -> NSRect {
    NSRect::new(
        NSPoint::new(
            rect.origin.x + (rect.size.width - size.width) / 2.0,
            rect.origin.y + (rect.size.height - size.height) / 2.0,
        ),
        size,
    )
}
