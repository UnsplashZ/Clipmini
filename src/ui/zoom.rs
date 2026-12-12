//! An expanded image uses one document coordinate system for scrolling and zoom.

use objc2::rc::Retained;
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSClipView, NSEvent, NSImage, NSImageCacheMode, NSImageView, NSScrollView,
};
use objc2_core_graphics::CGImage;
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};

use crate::ui::strings::Strings;

const ZOOM_STEP: f64 = 1.25;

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
            // Round margins to backing pixels, accounting for the new magnification.
            let scale = self.ivars().backing_scale * self.frame().size.width / bounds.size.width;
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

define_class!(
    // SAFETY: A read-only image view has no editing or drag state to forward.
    #[unsafe(super = NSImageView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    struct ClipZoomImage;

    impl ClipZoomImage {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            if event.clickCount() == 2 {
                if let Some(view) = self.enclosingScrollView() {
                    let point = view
                        .contentView()
                        .convertPoint_fromView(event.locationInWindow(), None);
                    toggle_fit_at(&view, Some(point));
                }
            }
        }
    }
);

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

pub(super) struct ZoomView {
    pub(super) view: Retained<NSScrollView>,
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
        let size = NSSize::new(
            CGImage::width(Some(image)) as f64 / backing_scale,
            CGImage::height(Some(image)) as f64 / backing_scale,
        );
        let view = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), frame);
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
        let this = ClipZoomImage::alloc(mtm).set_ivars(());
        let document: Retained<ClipZoomImage> =
            unsafe { msg_send![super(this), initWithFrame: NSRect::new(NSPoint::ZERO, size)] };
        document.setImage(Some(&bitmap));
        document.setAccessibilityLabel(Some(&NSString::from_str(
            strings.t("图片预览", "Image preview"),
        )));
        document.setAccessibilityHelp(Some(&NSString::from_str(strings.t(
            "捏合缩放，双击切换原始大小和适合窗口。",
            "Pinch to zoom. Double-click to switch between actual size and fit to window.",
        ))));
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
        Self { view }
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
