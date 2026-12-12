//! Native About window with the app's bundle icon and repository link.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AllocAnyThread, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSAccessibilityLinkRole, NSBackingStoreType, NSBundleImageExtension, NSButton,
    NSColor, NSFocusRingType, NSFont, NSFontAttributeName, NSForegroundColorAttributeName,
    NSImageScaling, NSImageView, NSTextAlignment, NSTextField, NSUnderlineStyle,
    NSUnderlineStyleAttributeName, NSView, NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask,
    NSWindowTitleVisibility,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSAttributedString, NSBundle, NSDictionary, NSNumber, NSPoint,
    NSRect, NSSize, NSString,
};

use super::{actions::Actions, strings::Strings};

const WIDTH: f64 = 286.0;
const HEIGHT: f64 = 214.0;

fn centered_frame(y: f64, width: f64, height: f64) -> NSRect {
    NSRect::new(
        NSPoint::new((WIDTH - width) / 2.0, y),
        NSSize::new(width, height),
    )
}

fn add_label(content: &NSView, text: &NSString, font: &NSFont, y: f64, height: f64) {
    let label = NSTextField::labelWithString(text, content.mtm());
    label.setFont(Some(font));
    label.setAlignment(NSTextAlignment::Center);
    label.setFrame(centered_frame(y, WIDTH - 48.0, height));
    content.addSubview(&label);
}

pub(crate) fn new(
    mtm: MainThreadMarker,
    actions: &Actions,
    strings: Strings,
) -> Retained<NSWindow> {
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            centered_frame(0.0, WIDTH, HEIGHT),
            NSWindowStyleMask::Titled
                | NSWindowStyleMask::Closable
                | NSWindowStyleMask::FullSizeContentView,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    // The app retains this window so it can be reopened after the native close action.
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitleVisibility(NSWindowTitleVisibility::Hidden);
    window.setTitlebarAppearsTransparent(true);
    window.setCollectionBehavior(
        NSWindowCollectionBehavior::Auxiliary
            | NSWindowCollectionBehavior::MoveToActiveSpace
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    window.setAutorecalculatesKeyViewLoop(true);

    let name = NSBundle::mainBundle()
        .objectForInfoDictionaryKey(ns_string!("CFBundleDisplayName"))
        .and_then(|name| name.downcast::<NSString>().ok());
    let name = name.as_deref().unwrap_or(ns_string!("Clipmini"));
    window.setTitle(&NSString::from_str(&format!(
        "{} {name}",
        strings.t("关于", "About")
    )));

    let content = window.contentView().expect("about content view");
    let icon =
        NSImageView::initWithFrame(NSImageView::alloc(mtm), centered_frame(109.0, 74.0, 74.0));
    icon.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
    // Use the packaged artwork directly so AppKit doesn't add a second background plate.
    let bundle = NSBundle::mainBundle();
    let artwork = bundle
        .objectForInfoDictionaryKey(ns_string!("CFBundleIconFile"))
        .and_then(|file| file.downcast::<NSString>().ok())
        .and_then(|file| bundle.imageForResource(&file));
    icon.setImage(artwork.as_deref());
    icon.setAccessibilityElement(false);
    content.addSubview(&icon);

    let regular = NSFont::systemFontOfSize(11.0);
    add_label(
        &content,
        name,
        &NSFont::boldSystemFontOfSize(14.0),
        87.0,
        20.0,
    );
    add_label(
        &content,
        &NSString::from_str(strings.t(
            concat!("版本 ", env!("CARGO_PKG_VERSION")),
            concat!("Version ", env!("CARGO_PKG_VERSION")),
        )),
        &regular,
        69.0,
        16.0,
    );
    add_label(
        &content,
        &NSString::from_str(strings.t(
            concat!("开发者：", env!("CARGO_PKG_AUTHORS")),
            concat!("Developer: ", env!("CARGO_PKG_AUTHORS")),
        )),
        &regular,
        49.0,
        16.0,
    );

    let link = unsafe {
        NSButton::buttonWithTitle_target_action(
            ns_string!("GitHub"),
            Some(actions),
            Some(objc2::sel!(openAboutRepository:)),
            mtm,
        )
    };
    link.setBordered(false);
    link.setFocusRingType(NSFocusRingType::Exterior);
    let attributes = unsafe {
        NSDictionary::<NSString, AnyObject>::from_slices(
            &[
                NSFontAttributeName,
                NSForegroundColorAttributeName,
                NSUnderlineStyleAttributeName,
            ],
            &[
                &regular,
                &NSColor::linkColor(),
                &NSNumber::numberWithInteger(NSUnderlineStyle::Single.bits()),
            ],
        )
    };
    // SAFETY: The attributes contain an NSFont, NSColor and NSNumber respectively.
    let title = unsafe {
        NSAttributedString::initWithString_attributes(
            NSAttributedString::alloc(),
            ns_string!("GitHub"),
            Some(&attributes),
        )
    };
    link.setAttributedTitle(&title);
    link.setFrame(centered_frame(25.0, 72.0, 20.0));
    link.setAccessibilityRole(Some(unsafe { NSAccessibilityLinkRole }));
    content.addSubview(&link);

    window.center();
    window
}
