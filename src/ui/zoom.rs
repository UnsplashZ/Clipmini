//! An expanded image uses one document coordinate system for scrolling and zoom.

use std::cell::{Cell, RefCell};
use std::rc::Weak;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSAutoresizingMaskOptions, NSBezierPath, NSButton, NSClipView, NSColor,
    NSCursor, NSEvent, NSFont, NSImage, NSImageCacheMode, NSImageFrameStyle, NSImageScaling,
    NSImageView, NSLineBreakMode, NSScrollView, NSTextField, NSView,
};
use objc2_core_foundation::{CFRetained, Type};
use objc2_core_graphics::CGImage;
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};

use crate::app::App;
use crate::ui::font;
use crate::ui::strings::Strings;

const ZOOM_STEP: f64 = 1.25;
const SELECTION_BAR_HEIGHT: f64 = 34.0;

struct Viewport {
    image: NSSize,
    backing_scale: f64,
}

define_class!(
    // SAFETY: The clip view only changes the origin on axes without overflow.
    #[unsafe(super = NSClipView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = Viewport]
    struct ClipImageViewport;

    impl ClipImageViewport {
        #[unsafe(method(constrainBoundsRect:))]
        fn constrain(&self, proposed: NSRect) -> NSRect {
            let mut bounds: NSRect = unsafe { msg_send![super(self), constrainBoundsRect: proposed] };
            let size = self.ivars().image;
            if size.width >= bounds.size.width && size.height >= bounds.size.height {
                return bounds;
            }
            if bounds.size.width <= 0.0 {
                return bounds;
            }
            // Round margins to backing pixels, accounting for the new magnification.
            let scale = self.ivars().backing_scale.max(1.0) * self.frame().size.width / bounds.size.width;
            if !scale.is_finite() || scale <= 0.0 {
                return bounds;
            }
            let center = |space: f64| (space * 0.5 * scale).round() / scale;
            if size.width < bounds.size.width {
                bounds.origin.x = center(size.width - bounds.size.width);
            }
            if size.height < bounds.size.height {
                bounds.origin.y = center(size.height - bounds.size.height);
            }
            bounds
        }
    }
);

struct ImageCoordinates {
    bounds: NSRect,
    pixels: NSSize,
    flipped: bool,
}

impl ImageCoordinates {
    fn to_pixels(&self, point: NSPoint) -> NSPoint {
        let x = (point.x - self.bounds.origin.x) / self.bounds.size.width;
        let y = (point.y - self.bounds.origin.y) / self.bounds.size.height;
        let from_top = if self.flipped { y } else { 1.0 - y };
        NSPoint::new(
            x.clamp(0.0, 1.0) * self.pixels.width,
            from_top.clamp(0.0, 1.0) * self.pixels.height,
        )
    }

    fn to_document(&self, rect: NSRect) -> NSRect {
        let y = if self.flipped {
            rect.origin.y
        } else {
            self.pixels.height - rect.origin.y - rect.size.height
        };
        let width_per_pixel = self.bounds.size.width / self.pixels.width;
        let height_per_pixel = self.bounds.size.height / self.pixels.height;
        NSRect::new(
            NSPoint::new(
                self.bounds.origin.x + rect.origin.x * width_per_pixel,
                self.bounds.origin.y + y * height_per_pixel,
            ),
            NSSize::new(
                rect.size.width * width_per_pixel,
                rect.size.height * height_per_pixel,
            ),
        )
    }
}

fn selection_rect(first: NSPoint, last: NSPoint) -> Option<NSRect> {
    let snap = |pixel: f64| {
        let nearest = pixel.round();
        if (pixel - nearest).abs() <= 1e-8 {
            nearest
        } else {
            pixel
        }
    };
    let first = NSPoint::new(snap(first.x), snap(first.y));
    let last = NSPoint::new(snap(last.x), snap(last.y));
    if first.x == last.x || first.y == last.y {
        return None;
    }
    let left = first.x.min(last.x).floor();
    let top = first.y.min(last.y).floor();
    Some(NSRect::new(
        NSPoint::new(left, top),
        NSSize::new(
            first.x.max(last.x).ceil() - left,
            first.y.max(last.y).ceil() - top,
        ),
    ))
}

#[derive(Clone, Copy)]
struct Drag {
    start: NSPoint,
    moved: bool,
}

struct SelectionBar {
    copy: Retained<NSButton>,
    ocr: Retained<NSButton>,
    cancel: Retained<NSButton>,
    hint: Retained<NSTextField>,
}

struct ImageDocument {
    image: CFRetained<CGImage>,
    pixels: NSSize,
    app: RefCell<Weak<App>>,
    drag: Cell<Option<Drag>>,
    selection: Cell<Option<NSRect>>,
    bar: SelectionBar,
    strings: Strings,
}

define_class!(
    // SAFETY: Drawing, mouse events and button actions run on the main thread.
    #[unsafe(super = NSImageView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ImageDocument]
    struct ClipZoomImage;

    impl ClipZoomImage {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            if event.clickCount() == 2 {
                self.ivars().drag.take();
                if let Some(view) = self.enclosingScrollView() {
                    let point = view
                        .contentView()
                        .convertPoint_fromView(event.locationInWindow(), None);
                    toggle_fit_at(&view, Some(point));
                }
            } else {
                self.ivars().drag.set(Some(Drag {
                    start: self.event_pixel(event),
                    moved: false,
                }));
            }
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            let Some(mut drag) = self.ivars().drag.take() else {
                return;
            };
            self.autoscroll(event);
            self.set_selection(selection_rect(drag.start, self.event_pixel(event)));
            drag.moved = true;
            self.ivars().drag.set(Some(drag));
            self.refresh_selection_bar();
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            if let Some(drag) = self.ivars().drag.take() {
                let selection = if drag.moved {
                    selection_rect(drag.start, self.event_pixel(event))
                } else {
                    None
                };
                self.set_selection(selection);
                self.refresh_selection_bar();
            }
        }

        #[unsafe(method(resetCursorRects))]
        fn reset_cursor_rects(&self) {
            self.addCursorRect_cursor(self.bounds(), &NSCursor::crosshairCursor());
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, dirty: NSRect) {
            let _: () = unsafe { msg_send![super(self), drawRect: dirty] };
            let Some(selected) = self.ivars().selection.get() else {
                return;
            };
            let outline = NSBezierPath::bezierPathWithRect(self.coordinates().to_document(selected));
            NSColor::controlAccentColor().colorWithAlphaComponent(0.18).setFill();
            outline.fill();
            let point = self.convertSize_fromView(NSSize::new(1.0, 1.0), None).width.abs();
            NSColor::blackColor().setStroke();
            outline.setLineWidth(3.0 * point);
            outline.stroke();
            NSColor::whiteColor().setStroke();
            outline.setLineWidth(point);
            outline.stroke();
        }

        #[unsafe(method(copyPreviewSelection:))]
        fn copy_selection(&self, _sender: &AnyObject) {
            self.use_selection(false);
        }

        #[unsafe(method(recognizePreviewSelection:))]
        fn recognize_selection(&self, _sender: &AnyObject) {
            self.use_selection(true);
        }

        #[unsafe(method(cancelPreviewSelection:))]
        fn cancel_selection_action(&self, _sender: &AnyObject) {
            self.cancel_selection();
        }
    }
);

impl ClipZoomImage {
    fn coordinates(&self) -> ImageCoordinates {
        ImageCoordinates {
            bounds: self.bounds(),
            pixels: self.ivars().pixels,
            flipped: self.isFlipped(),
        }
    }

    fn event_pixel(&self, event: &NSEvent) -> NSPoint {
        self.coordinates()
            .to_pixels(self.convertPoint_fromView(event.locationInWindow(), None))
    }

    fn set_selection(&self, selection: Option<NSRect>) {
        let previous = self.ivars().selection.replace(selection);
        if previous == selection {
            return;
        }
        let coords = self.coordinates();
        let pad = self
            .convertSize_fromView(NSSize::new(4.0, 4.0), None)
            .width
            .abs()
            .max(4.0);
        let to_dirty = |rect: NSRect| {
            let doc = coords.to_document(rect);
            NSRect::new(
                NSPoint::new(doc.origin.x - pad, doc.origin.y - pad),
                NSSize::new(doc.size.width + 2.0 * pad, doc.size.height + 2.0 * pad),
            )
        };
        let dirty = match (previous, selection) {
            (Some(a), Some(b)) => {
                let da = to_dirty(a);
                let db = to_dirty(b);
                let min_x = da.origin.x.min(db.origin.x);
                let min_y = da.origin.y.min(db.origin.y);
                let max_x = da.max().x.max(db.max().x);
                let max_y = da.max().y.max(db.max().y);
                NSRect::new(NSPoint::new(min_x, min_y), NSSize::new(max_x - min_x, max_y - min_y))
            }
            (Some(a), None) => to_dirty(a),
            (None, Some(b)) => to_dirty(b),
            (None, None) => return,
        };
        self.setNeedsDisplayInRect(dirty);
    }

    fn refresh_selection_bar(&self) {
        let ui = self.ivars();
        let selected = ui.selection.get();
        let dragging = ui.drag.get().is_some();
        let has_app = ui.app.borrow().strong_count() > 0;
        let selection_ready = selected.is_some() && !dragging && has_app;
        ui.bar.copy.setEnabled(selection_ready);
        ui.bar.ocr.setEnabled(!dragging && has_app);
        ui.bar.cancel.setEnabled(selected.is_some() || dragging);
        let ocr_title = if selected.is_some() {
            ui.strings.t("识别选区文字", "Recognize Selection")
        } else {
            ui.strings.t("识别文字", "Recognize Text")
        };
        let title = NSString::from_str(ocr_title);
        if !ui.bar.ocr.title().isEqualToString(&title) {
            ui.bar.ocr.setTitle(&title);
            layout_selection_bar(&ui.bar);
        }
        let hint = match selected {
            Some(rect) => format!(
                "{} × {} {}",
                rect.size.width,
                rect.size.height,
                ui.strings.t("像素", "px"),
            ),
            None => ui
                .strings
                .t("拖动以框选区域", "Drag to select an area")
                .to_string(),
        };
        ui.bar.hint.setStringValue(&NSString::from_str(&hint));
    }

    fn cancel_selection(&self) -> bool {
        let dragging = self.ivars().drag.take().is_some();
        let selected = self.ivars().selection.get().is_some();
        if dragging || selected {
            self.set_selection(None);
            self.refresh_selection_bar();
        }
        dragging || selected
    }

    fn use_selection(&self, ocr: bool) {
        let ui = self.ivars();
        let Some(app) = ui.app.borrow().upgrade() else {
            return;
        };
        let image = match ui.selection.get() {
            Some(rect) => {
                let Some(cropped) = CGImage::with_image_in_rect(Some(&ui.image), rect) else {
                    ui.bar.hint.setStringValue(&NSString::from_str(
                        ui.strings.t("无法裁剪选区", "Couldn't crop the selection"),
                    ));
                    return;
                };
                cropped
            }
            None if ocr => ui.image.retain(),
            None => return,
        };
        app.use_preview_image(image, ocr);
    }
}

fn layout_selection_bar(bar: &SelectionBar) {
    let mut left = 0.0;
    for button in [&bar.copy, &bar.ocr, &bar.cancel] {
        button.sizeToFit();
        let size = button.frame().size;
        button.setFrameOrigin(NSPoint::new(
            left,
            (SELECTION_BAR_HEIGHT - size.height) * 0.5,
        ));
        left += size.width + 5.0;
    }
    let container_width =
        unsafe { bar.hint.superview() }.map_or(0.0, |view| view.bounds().size.width);
    bar.hint.setFrame(NSRect::new(
        NSPoint::new(left + 4.0, (SELECTION_BAR_HEIGHT - 18.0) * 0.5),
        NSSize::new((container_width - left - 4.0).max(0.0), 18.0),
    ));
}

fn selection_bar(container: &NSView, mtm: MainThreadMarker, strings: Strings) -> SelectionBar {
    let button = |title: &str| {
        let button = unsafe {
            NSButton::buttonWithTitle_target_action(&NSString::from_str(title), None, None, mtm)
        };
        button.setFont(Some(&font::regular(NSFont::systemFontSize())));
        container.addSubview(&button);
        button
    };
    let copy = button(strings.t("复制选区", "Copy Selection"));
    let ocr = button(strings.t("识别文字", "Recognize Text"));
    let cancel = button(strings.t("取消选择", "Deselect"));
    let hint = NSTextField::labelWithString(&NSString::from_str(""), mtm);
    hint.setFont(Some(&font::regular(NSFont::smallSystemFontSize())));
    hint.setTextColor(Some(&NSColor::secondaryLabelColor()));
    hint.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    hint.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
    container.addSubview(&hint);
    let bar = SelectionBar {
        copy,
        ocr,
        cancel,
        hint,
    };
    layout_selection_bar(&bar);
    bar
}

fn fit_scale(room: NSSize, image: NSSize) -> f64 {
    (room.width / image.width).min(room.height / image.height)
}

fn toggle_fit_at(view: &NSScrollView, point: Option<NSPoint>) {
    let Some(document) = view.documentView() else {
        return;
    };
    let fit = fit_scale(view.contentSize(), document.frame().size).min(view.maxMagnification());
    let target = if (view.magnification() - 1.0).abs() > 0.001 {
        1.0
    } else if (fit - 1.0).abs() < 0.001 {
        // Actual size already fills the viewport. Offer a closer look instead.
        2.0
    } else {
        fit
    };
    if let Some(point) = point {
        view.setMagnification_centeredAtPoint(target, point);
    } else {
        view.setMagnification(target);
    }
}

#[derive(Clone)]
pub(super) struct ZoomView {
    pub(super) view: Retained<NSScrollView>,
    container: Retained<NSView>,
    document: Retained<ClipZoomImage>,
}

impl ZoomView {
    pub(super) fn new(
        mtm: MainThreadMarker,
        frame: NSRect,
        image: &CGImage,
        backing_scale: f64,
        strings: Strings,
    ) -> Self {
        // At 1x each source pixel occupies exactly one backing pixel. AppKit
        // magnifies the clip view, so zoom changes never resize the bitmap.
        let backing_scale = backing_scale.max(1.0);
        let pixels = NSSize::new(
            CGImage::width(Some(image)) as f64,
            CGImage::height(Some(image)) as f64,
        );
        let size = NSSize::new(pixels.width / backing_scale, pixels.height / backing_scale);
        let container = NSView::initWithFrame(NSView::alloc(mtm), frame);
        let viewport = NSRect::new(
            NSPoint::new(0.0, SELECTION_BAR_HEIGHT),
            NSSize::new(frame.size.width, frame.size.height - SELECTION_BAR_HEIGHT),
        );
        let view = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), viewport);
        view.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        container.addSubview(&view);
        let this = ClipImageViewport::alloc(mtm).set_ivars(Viewport {
            image: size,
            backing_scale,
        });
        let clip: Retained<ClipImageViewport> =
            unsafe { msg_send![super(this), initWithFrame: view.bounds()] };
        view.setContentView(&clip);
        view.setDrawsBackground(false);
        view.setAutohidesScrollers(true);
        view.setHasVerticalScroller(true);
        view.setHasHorizontalScroller(true);

        let bitmap = NSImage::initWithCGImage_size(NSImage::alloc(), image, size);
        bitmap.setCacheMode(NSImageCacheMode::Never);
        let this = ClipZoomImage::alloc(mtm).set_ivars(ImageDocument {
            image: image.retain(),
            pixels,
            app: RefCell::new(Weak::new()),
            drag: Cell::new(None),
            selection: Cell::new(None),
            bar: selection_bar(&container, mtm, strings),
            strings,
        });
        let document: Retained<ClipZoomImage> =
            unsafe { msg_send![super(this), initWithFrame: NSRect::new(NSPoint::ZERO, size)] };
        document.setImageFrameStyle(NSImageFrameStyle::None);
        document.setImageScaling(NSImageScaling::ScaleAxesIndependently);
        document.setImage(Some(&bitmap));
        document.setAccessibilityLabel(Some(&NSString::from_str(
            strings.t("图片预览", "Image preview"),
        )));
        document.setAccessibilityHelp(Some(&NSString::from_str(strings.t(
            "拖动以框选区域，捏合以缩放。双击可在实际大小和适合窗口之间切换。",
            "Drag to select an area. Pinch to zoom. Double-click to switch between actual size and fit to window.",
        ))));
        let bar = &document.ivars().bar;
        for (button, action) in [
            (&bar.copy, sel!(copyPreviewSelection:)),
            (&bar.ocr, sel!(recognizePreviewSelection:)),
            (&bar.cancel, sel!(cancelPreviewSelection:)),
        ] {
            unsafe {
                button.setTarget(Some(&*document));
                button.setAction(Some(action));
            }
        }
        document.refresh_selection_bar();
        let room = view.contentSize();
        let fit = fit_scale(room, size).min(1.0);
        view.setDocumentView(Some(&document));
        view.setAllowsMagnification(true);
        view.setMinMagnification(fit);
        view.setMaxMagnification(8.0);
        // Start long screenshots at their top, with a readable width. Pinching
        // out still reaches the overview of the entire screenshot.
        let initial = if size.height >= 2.5 * size.width {
            (room.width / size.width).min(1.0)
        } else {
            fit
        };
        view.setMagnification(initial);
        let mut bounds = clip.bounds();
        bounds.origin.y = if clip.isFlipped() {
            0.0
        } else {
            size.height - bounds.size.height
        };
        clip.scrollToPoint(clip.constrainBoundsRect(bounds).origin);
        view.reflectScrolledClipView(&clip);
        Self {
            view,
            container,
            document,
        }
    }

    pub(super) fn container(&self) -> &NSView {
        &self.container
    }

    pub(super) fn set_app(&self, app: Weak<App>) {
        self.document.ivars().app.replace(app);
        self.document.refresh_selection_bar();
    }

    pub(super) fn cancel_selection(&self) -> bool {
        self.document.cancel_selection()
    }

    pub(super) fn copy_image(&self) {
        let ui = self.document.ivars();
        if ui.drag.get().is_some() {
            return;
        }
        if ui.selection.get().is_some() {
            self.document.use_selection(false);
        } else if let Some(app) = ui.app.borrow().upgrade() {
            app.copy_selected();
        }
    }

    pub(super) fn reset_zoom(&self) {
        self.view.setMagnification(self.view.minMagnification());
    }

    pub(super) fn zoom_in(&self) {
        let next = self.view.magnification() * ZOOM_STEP;
        self.view
            .setMagnification(next.min(self.view.maxMagnification()));
    }

    pub(super) fn zoom_out(&self) {
        let next = self.view.magnification() / ZOOM_STEP;
        self.view
            .setMagnification(next.max(self.view.minMagnification()));
    }

    pub(super) fn toggle_fit(&self) {
        toggle_fit_at(&self.view, None);
    }
}

#[cfg(test)]
mod tests {
    use super::{selection_rect, ImageCoordinates, NSPoint, NSRect, NSSize};

    fn rect(x: f64, y: f64, width: f64, height: f64) -> NSRect {
        NSRect::new(NSPoint::new(x, y), NSSize::new(width, height))
    }

    #[test]
    fn maps_the_same_pixels_at_different_scales_and_document_origins() {
        for scale in [1.0, 1.5, 2.0, 3.0] {
            for flipped in [false, true] {
                let bounds = rect(11.0, -20.0, 120.0 / scale, 3500.0 / scale);
                let coordinates = ImageCoordinates {
                    bounds,
                    pixels: NSSize::new(120.0, 3500.0),
                    flipped,
                };
                let document_point = |x: f64, y: f64| {
                    let y = if flipped { y } else { 3500.0 - y };
                    NSPoint::new(bounds.origin.x + x / scale, bounds.origin.y + y / scale)
                };
                let start = coordinates.to_pixels(document_point(15.0, 2499.0));
                let end = coordinates.to_pixels(document_point(28.1, 2510.9));
                let expected = rect(15.0, 2499.0, 14.0, 12.0);
                assert_eq!(selection_rect(start, end), Some(expected));
                assert_eq!(selection_rect(end, start), Some(expected));

                let overlay = coordinates.to_document(expected);
                let first = coordinates.to_pixels(overlay.origin);
                let last = coordinates.to_pixels(NSPoint::new(
                    overlay.origin.x + overlay.size.width,
                    overlay.origin.y + overlay.size.height,
                ));
                assert_eq!(selection_rect(first, last), Some(expected));
            }
        }
    }

    #[test]
    fn clamps_drag_outside_the_image_and_rejects_zero_area() {
        let coordinates = ImageCoordinates {
            bounds: rect(0.0, 0.0, 50.0, 25.0),
            pixels: NSSize::new(100.0, 50.0),
            flipped: false,
        };
        let start = coordinates.to_pixels(NSPoint::new(0.75, 24.75));
        let outside = coordinates.to_pixels(NSPoint::new(70.0, -10.0));
        assert_eq!(
            selection_rect(start, outside),
            Some(rect(1.0, 0.0, 99.0, 50.0))
        );
        assert_eq!(selection_rect(start, start), None);
        assert_eq!(selection_rect(start, NSPoint::new(start.x, 27.0)), None);
        assert_eq!(
            selection_rect(NSPoint::new(99.2, 49.1), outside),
            Some(rect(99.0, 49.0, 1.0, 1.0))
        );
    }
}
