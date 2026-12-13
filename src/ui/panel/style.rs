use std::cell::Cell;
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::{define_class, msg_send, DefinedClass, MainThreadOnly};
use objc2_app_kit::{NSBezierPath, NSColor, NSView};
use objc2_foundation::{MainThreadMarker, NSRect};

use super::{frame, PanelLayout, HORIZONTAL_INSET};

pub(super) struct Palette {
    pub text: Retained<NSColor>,
    pub secondary: Retained<NSColor>,
    pub rule: Retained<NSColor>,
    pub selection: Retained<NSColor>,
    pub accent: Retained<NSColor>,
    pub highlight: Retained<NSColor>,
    pub highlight_text: Retained<NSColor>,
}

impl Palette {
    pub fn new() -> Rc<Self> {
        let accent = NSColor::controlAccentColor();
        Rc::new(Self {
            text: NSColor::labelColor(),
            secondary: NSColor::secondaryLabelColor(),
            rule: NSColor::separatorColor(),
            selection: accent.colorWithAlphaComponent(0.2),
            accent,
            highlight: NSColor::selectedTextBackgroundColor(),
            highlight_text: NSColor::selectedTextColor(),
        })
    }
}

pub(super) struct SurfaceIvars {
    colors: Rc<Palette>,
    rules: Cell<[NSRect; 3]>,
}

define_class!(
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = SurfaceIvars]
    pub(super) struct PanelSurface;

    impl PanelSurface {
        #[unsafe(method(drawRect:))]
        fn draw_surface(&self, _dirty: NSRect) {
            self.ivars().colors.rule.setFill();
            for rule in self.ivars().rules.get() {
                NSBezierPath::fillRect(rule);
            }
        }
    }
);

impl PanelSurface {
    pub fn new(mtm: MainThreadMarker, bounds: NSRect, colors: Rc<Palette>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(SurfaceIvars {
            colors,
            rules: Cell::new([NSRect::ZERO; 3]),
        });
        unsafe { msg_send![super(this), initWithFrame: bounds] }
    }

    pub fn layout_rules(&self, metrics: PanelLayout, actions_start: Option<f64>) {
        let size = self.bounds().size;
        let inset = metrics.scaled(HORIZONTAL_INSET);
        let width = size.width - inset * 2.0;
        let divider_height = metrics.scaled(13.0);
        let rules = [
            frame(inset, size.height - metrics.header - 1.0, width, 1.0),
            frame(inset, metrics.footer, width, 1.0),
            actions_start.map_or(NSRect::ZERO, |start| {
                frame(
                    start,
                    (metrics.footer - divider_height) / 2.0,
                    1.0,
                    divider_height,
                )
            }),
        ];
        if self.ivars().rules.replace(rules) != rules {
            self.setNeedsDisplay(true);
        }
    }
}
