//! Native About window with the app's bundle icon and repository link.

mod updates;

use std::cell::RefCell;
use std::cmp::Ordering;
use std::sync::Arc;

use block2::RcBlock;
use objc2::rc::{Retained, Weak};
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSAccessibilityLinkRole, NSAlert, NSAlertFirstButtonReturn,
    NSBackingStoreType, NSBundleImageExtension, NSButton, NSColor, NSFocusRingType, NSFont,
    NSFontAttributeName, NSForegroundColorAttributeName, NSImageScaling, NSImageView, NSResponder,
    NSTextAlignment, NSTextField, NSUnderlineStyle, NSUnderlineStyleAttributeName, NSView,
    NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask, NSWindowTitleVisibility,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSAttributedString, NSBundle, NSDictionary, NSNumber, NSObject,
    NSOperationQueue, NSPoint, NSRect, NSSize, NSString,
};

use super::{actions::Actions, strings::Strings};
use updates::{Release, Releases, Version};

const WIDTH: f64 = 388.0;
const HEIGHT: f64 = 328.0;

struct AboutIvars {
    check_button: Retained<NSButton>,
    update_status: Retained<NSTextField>,
    version: Option<Version>,
    strings: Strings,
}

struct PendingCheck {
    token: Arc<()>,
    window: Weak<AboutWindow>,
}

thread_local! {
    static PENDING_CHECK: RefCell<Option<PendingCheck>> = const { RefCell::new(None) };
}

define_class!(
    #[unsafe(super(NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = AboutIvars]
    struct AboutWindow;

    impl AboutWindow {
        #[unsafe(method(confirmUpdateCheck:))]
        fn confirm_update_check(&self, _sender: Option<&AnyObject>) {
            let ui = self.ivars();
            if !ui.check_button.isEnabled() {
                return;
            }
            ui.check_button.setEnabled(false);
            let strings = ui.strings;
            let consent = NSAlert::new(self.mtm());
            consent.setMessageText(&NSString::from_str(strings.t(
                "连接 GitHub 检查更新？",
                "Connect to GitHub to check for updates?",
            )));
            consent.setInformativeText(&NSString::from_str(strings.t(
                "本次仅向 api.github.com 查询 Clipmini 的公开正式版和预发布信息。GitHub 会收到这次请求及你的 IP 地址。请求不会发送剪贴板历史、搜索词或设备标识，也不会下载或安装更新。",
                "This check asks api.github.com for public Clipmini releases and prereleases. GitHub receives the request and your IP address. Clipmini sends no clipboard history, search terms, or device identifiers and will not download or install an update.",
            )));
            consent.addButtonWithTitle(&NSString::from_str(strings.t("检查", "Check")));
            consent.addButtonWithTitle(&NSString::from_str(strings.t("取消", "Cancel")));
            let window = Weak::new(self);
            let confirmed = RcBlock::new(move |response| {
                if let Some(window) = window.load() {
                    if response == NSAlertFirstButtonReturn {
                        window.check_updates();
                    } else {
                        window.ivars().check_button.setEnabled(true);
                    }
                }
            });
            consent.beginSheetModalForWindow_completionHandler(self, Some(&confirmed));
        }
    }
);

impl AboutWindow {
    fn check_updates(&self) {
        let ui = self.ivars();
        ui.update_status.setStringValue(&NSString::from_str(
            ui.strings.t("正在查询 GitHub…", "Checking GitHub…"),
        ));
        let token = Arc::new(());
        PENDING_CHECK.with(|pending| {
            pending.replace(Some(PendingCheck {
                token: Arc::clone(&token),
                window: Weak::new(self),
            }));
        });
        updates::check(move |result| {
            let token = Arc::clone(&token);
            let present = RcBlock::new(move || {
                let pending = PENDING_CHECK.with(|pending| {
                    let mut pending = pending.borrow_mut();
                    let ready = pending
                        .as_ref()
                        .is_some_and(|check| Arc::ptr_eq(&check.token, &token));
                    if ready {
                        pending.take()
                    } else {
                        None
                    }
                });
                if let Some(window) = pending.and_then(|check| check.window.load()) {
                    window.present_update_result(&result);
                }
            });
            unsafe { NSOperationQueue::mainQueue().addOperationWithBlock(&present) };
        });
    }

    fn present_update_result(&self, result: &Result<Releases, ()>) {
        let ui = self.ivars();
        let strings = ui.strings;
        let status = match result {
            Ok(releases) => format!(
                "{}\n{}",
                release_status(
                    strings.t("正式版", "Stable"),
                    releases.stable.as_ref(),
                    ui.version.as_ref(),
                    strings,
                ),
                release_status(
                    strings.t("预发布", "Prerelease"),
                    releases.preview.as_ref(),
                    ui.version.as_ref(),
                    strings,
                ),
            ),
            Err(()) => strings
                .t(
                    "暂时无法确认更新。请稍后重试。",
                    "Could not check for updates. Try again later.",
                )
                .to_owned(),
        };
        ui.update_status
            .setStringValue(&NSString::from_str(&status));
        ui.check_button.setEnabled(true);
    }
}

fn release_status(
    channel: &str,
    release: Option<&Release>,
    installed: Option<&Version>,
    strings: Strings,
) -> String {
    let Some(release) = release else {
        let unavailable = strings.t("暂无可识别的公开版本", "No recognized public version");
        return format!("{channel} · {unavailable}");
    };
    let comparison = match installed.map(|version| release.version.cmp(version)) {
        Some(Ordering::Greater) => strings.t("有新版本", "Update available"),
        Some(Ordering::Equal) => strings.t("与当前版本相同", "Same version"),
        Some(Ordering::Less) => strings.t("早于当前版本", "Older than installed"),
        None => strings.t("无法比较当前版本", "Cannot compare installed version"),
    };
    let tag = &release.tag;
    format!("{channel} {tag} · {comparison}")
}

fn bundle_string(bundle: &NSBundle, key: &NSString) -> Option<Retained<NSString>> {
    bundle
        .objectForInfoDictionaryKey(key)
        .and_then(|value| value.downcast::<NSString>().ok())
        .filter(|value| value.length() > 0)
}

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
    let bundle = NSBundle::mainBundle();
    let name = bundle_string(&bundle, ns_string!("CFBundleDisplayName"));
    let name = name.as_deref().unwrap_or(ns_string!("Clipmini"));
    let bundled_version = bundle_string(&bundle, ns_string!("CFBundleShortVersionString"));
    let version = bundled_version
        .as_deref()
        .map_or_else(|| env!("CARGO_PKG_VERSION").to_owned(), ToString::to_string);
    let check_button = unsafe {
        NSButton::buttonWithTitle_target_action(
            &NSString::from_str(strings.t("检查更新…", "Check for Updates…")),
            None,
            Some(objc2::sel!(confirmUpdateCheck:)),
            mtm,
        )
    };
    let update_status = NSTextField::wrappingLabelWithString(
        &NSString::from_str(strings.t(
            "确认后查询 GitHub 公开发行信息。",
            "Checks public GitHub releases after you confirm.",
        )),
        mtm,
    );
    let this = AboutWindow::alloc(mtm).set_ivars(AboutIvars {
        check_button,
        update_status,
        version: Version::parse(&version),
        strings,
    });
    let frame = centered_frame(0.0, WIDTH, HEIGHT);
    let style = NSWindowStyleMask::Titled
        | NSWindowStyleMask::Closable
        | NSWindowStyleMask::FullSizeContentView;
    let window: Retained<AboutWindow> = unsafe {
        msg_send![super(this), initWithContentRect: frame, styleMask: style, backing: NSBackingStoreType::Buffered, defer: false]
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

    window.setTitle(&NSString::from_str(&format!(
        "{} {name}",
        strings.t("关于", "About")
    )));

    let content = window.contentView().expect("about content view");
    let icon =
        NSImageView::initWithFrame(NSImageView::alloc(mtm), centered_frame(232.0, 68.0, 68.0));
    icon.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
    // Use the packaged artwork directly so AppKit doesn't add a second background plate.
    let artwork = bundle_string(&bundle, ns_string!("CFBundleIconFile"))
        .and_then(|file| bundle.imageForResource(&file));
    icon.setImage(artwork.as_deref());
    icon.setAccessibilityElement(false);
    content.addSubview(&icon);

    let regular = NSFont::systemFontOfSize(11.0);
    add_label(
        &content,
        name,
        &NSFont::boldSystemFontOfSize(14.0),
        208.0,
        20.0,
    );
    let version_label = strings.t("版本", "Version");
    let build = bundle_string(&bundle, ns_string!("CFBundleVersion"));
    let identity = match build {
        Some(build) => format!(
            "{version_label} {version} ({} {build})",
            strings.t("构建", "Build")
        ),
        None => format!("{version_label} {version}"),
    };
    add_label(
        &content,
        &NSString::from_str(&identity),
        &regular,
        187.0,
        17.0,
    );
    let kind = bundle_string(&bundle, ns_string!("ClipminiBuildKind"));
    let kind = match kind.as_deref().map(ToString::to_string).as_deref() {
        Some("development") => Some(strings.t("开发构建", "Development Build")),
        Some("distribution") => Some(strings.t("发行构建", "Distribution Build")),
        _ if bundled_version.is_none() => Some(strings.t("本地构建", "Local Build")),
        _ => None,
    };
    if let Some(kind) = kind {
        let revision = bundle_string(&bundle, ns_string!("ClipminiSourceRevision"));
        let metadata = match revision.as_deref() {
            Some(revision) if revision != ns_string!("unknown") => format!("{kind} · {revision}"),
            _ => kind.to_owned(),
        };
        add_label(
            &content,
            &NSString::from_str(&metadata),
            &regular,
            169.0,
            16.0,
        );
    }
    add_label(
        &content,
        &NSString::from_str(strings.t(
            concat!("开发者：", env!("CARGO_PKG_AUTHORS")),
            concat!("Developer: ", env!("CARGO_PKG_AUTHORS")),
        )),
        &regular,
        150.0,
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
    link.setFrame(centered_frame(124.0, 72.0, 20.0));
    link.setAccessibilityRole(Some(unsafe { NSAccessibilityLinkRole }));
    content.addSubview(&link);

    let ui = window.ivars();
    unsafe { ui.check_button.setTarget(Some(&*window)) };
    ui.check_button.setFrame(centered_frame(76.0, 172.0, 32.0));
    content.addSubview(&ui.check_button);

    ui.update_status.setFont(Some(&regular));
    ui.update_status.setAlignment(NSTextAlignment::Center);
    ui.update_status
        .setTextColor(Some(&NSColor::secondaryLabelColor()));
    ui.update_status.setMaximumNumberOfLines(4);
    ui.update_status
        .setFrame(centered_frame(14.0, WIDTH - 48.0, 54.0));
    content.addSubview(&ui.update_status);

    window.center();
    window.into_super()
}
