//! Native About window with the app's bundle icon and repository link.

mod installer;
pub(crate) mod updates;

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;

use block2::RcBlock;
use objc2::rc::{Retained, Weak};
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSAccessibilityLinkRole, NSAutoresizingMaskOptions, NSBackingStoreType,
    NSBundleImageExtension, NSButton, NSColor, NSFocusRingType, NSFont, NSFontAttributeName,
    NSForegroundColorAttributeName, NSImageScaling, NSImageView, NSResponder, NSTextAlignment,
    NSTextField, NSUnderlineStyle, NSUnderlineStyleAttributeName, NSView, NSWindow,
    NSWindowCollectionBehavior, NSWindowStyleMask, NSWindowTitleVisibility, NSWorkspace,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSArray, NSAttributedString, NSBundle, NSDictionary, NSNumber,
    NSObject, NSOperationQueue, NSPoint, NSRect, NSSize, NSString, NSURL,
};

use super::{actions::Actions, strings::Strings};
use installer::{InstallMode, PreparedInstall};
use updates::{CheckError, DownloadError, DownloadHandle, Release, Releases, Version};

const WIDTH: f64 = 480.0;
const HEIGHT: f64 = 372.0;

struct AboutIvars {
    app: std::rc::Weak<crate::app::App>,
    checking: Cell<bool>,
    check_button: Retained<NSButton>,
    release_button: Retained<NSButton>,
    action_button: Retained<NSButton>,
    release: RefCell<Option<Release>>,
    transfer: RefCell<Option<DownloadHandle>>,
    prepared: RefCell<Option<PreparedInstall>>,
    update_status: Retained<NSTextField>,
    version: Option<Version>,
    strings: Strings,
}

struct PendingUpdate {
    token: Arc<AtomicBool>,
    window: Weak<AboutWindow>,
}

thread_local! {
    static PENDING_UPDATE: RefCell<Option<PendingUpdate>> = const { RefCell::new(None) };
}

define_class!(
    #[unsafe(super(NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = AboutIvars]
    struct AboutWindow;

    impl AboutWindow {
        #[unsafe(method(openRelease:))]
        fn open_release(&self, _sender: Option<&AnyObject>) {
            let ui = self.ivars();
            let url = ui.release.borrow().as_ref().and_then(|release| {
                NSURL::URLWithString(&NSString::from_str(&release.html_url()))
            });
            if !url.is_some_and(|url| NSWorkspace::sharedWorkspace().openURL(&url)) {
                self.status(ui.strings.t("无法打开发行页面，请重试。", "Couldn't open the release page. Try again."));
            }
        }

        #[unsafe(method(checkUpdates:))]
        fn check_updates(&self, _sender: Option<&AnyObject>) {
            trigger_check(self);
        }

        #[unsafe(method(updateAction:))]
        fn update_action(&self, _sender: Option<&AnyObject>) {
            let ui = self.ivars();
            let strings = ui.strings;
            let running = ui.transfer.take();
            if let Some(handle) = running {
                PENDING_UPDATE.with(|pending| {
                    if let Some(operation) = pending.take() {
                        operation.token.store(true, AtomicOrdering::Release);
                    }
                });
                handle.cancel();
                self.status(strings.t("已取消更新。", "Update cancelled."));
                self.refresh_buttons();
                return;
            }
            match ui.prepared.take() {
                Some(PreparedInstall::Ready(install)) => {
                    if installer::launch_installer_and_quit(install, self.mtm()).is_err() {
                        self.status(strings.t("无法启动安装程序，请重试。", "Couldn't start the installer. Try again."));
                        self.refresh_buttons();
                    }
                }
                Some(PreparedInstall::RevealOnly { zip_path, directory, .. }) => {
                    if let Some(url) = NSURL::from_file_path(zip_path) {
                        NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&[url]));
                        directory.keep();
                    } else {
                        self.status(strings.t("无法显示下载文件。", "Couldn't reveal the archive."));
                    }
                    self.refresh_buttons();
                }
                None => self.start_download(),
            }
        }
    }
);

fn about_window(window: &NSWindow) -> Option<&AboutWindow> {
    let object: &AnyObject = window;
    object.downcast_ref::<AboutWindow>()
}

pub(crate) fn trigger_check(window: &NSWindow) {
    let Some(window) = about_window(window) else {
        return;
    };
    let ui = window.ivars();
    if !ui.check_button.isEnabled()
        || !ui
            .app
            .upgrade()
            .is_some_and(|app| app.request_update_check(false))
    {
        return;
    }
    ui.checking.set(true);
    window.set_release(None);
    ui.check_button.setEnabled(false);
    window.status(ui.strings.t("正在查询 GitHub…", "Checking GitHub…"));
}

pub(crate) fn finish_check(window: &NSWindow, result: Result<&Releases, &CheckError>) {
    let Some(window) = about_window(window) else {
        return;
    };
    let manual = window.ivars().checking.replace(false);
    match result {
        Ok(releases) => apply_releases(window, releases),
        Err(error) if manual => window.present_update_result(Err(error)),
        Err(_) => {}
    }
}

pub(crate) fn apply_releases(window: &NSWindow, releases: &Releases) {
    let Some(window) = about_window(window) else {
        return;
    };
    let ui = window.ivars();
    if !ui.checking.get()
        && ui.transfer.borrow().is_none()
        && ui.prepared.borrow().is_none()
        && PENDING_UPDATE.with(|pending| pending.borrow().is_none())
    {
        window.present_update_result(Ok(releases));
    }
}

// Only Send values cross queues. A cancelled or superseded operation can never
// deliver progress or an install action to a subsequently opened window.
fn on_main(
    token: &Arc<AtomicBool>,
    finished: bool,
    deliver: impl FnOnce(&AboutWindow) + Send + 'static,
) {
    let token = Arc::clone(token);
    let callback = RefCell::new(Some(deliver));
    let block = RcBlock::new(move || {
        let window = PENDING_UPDATE.with(|pending| {
            let mut slot = pending.borrow_mut();
            let operation = slot.as_ref().filter(|op| Arc::ptr_eq(&op.token, &token))?;
            let window = operation.window.load();
            if finished {
                slot.take();
            }
            window
        });
        if let (Some(window), Some(deliver)) = (window, callback.take()) {
            deliver(&window);
        }
    });
    unsafe { NSOperationQueue::mainQueue().addOperationWithBlock(&block) };
}

impl AboutWindow {
    fn begin_operation(&self) -> Arc<AtomicBool> {
        let token = Arc::new(AtomicBool::new(false));
        PENDING_UPDATE.with(|pending| {
            pending.replace(Some(PendingUpdate {
                token: Arc::clone(&token),
                window: Weak::new(self),
            }));
        });
        token
    }

    fn status(&self, text: &str) {
        let label = &self.ivars().update_status;
        label.setStringValue(&NSString::from_str(text));
        let height = label
            .sizeThatFits(NSSize::new(WIDTH - 40.0, f64::MAX))
            .height
            .ceil()
            .max(16.0);
        let extra = (height - 54.0).max(0.0);
        if self
            .contentView()
            .is_some_and(|view| view.frame().size.height != HEIGHT + extra)
        {
            self.setContentSize(NSSize::new(WIDTH, HEIGHT + extra));
        }
        label.setFrame(centered_frame(
            94.0 + (54.0 + extra - height) / 2.0,
            WIDTH - 40.0,
            height,
        ));
    }

    fn refresh_buttons(&self) {
        let ui = self.ivars();
        let strings = ui.strings;
        let downloading = ui.transfer.borrow().is_some();
        let title = if downloading {
            strings.t("取消", "Cancel")
        } else {
            match ui.prepared.borrow().as_ref() {
                Some(PreparedInstall::Ready(_)) => strings.t("安装并重启", "Install & Relaunch"),
                Some(PreparedInstall::RevealOnly { .. }) => {
                    strings.t("在 Finder 中显示", "Reveal in Finder")
                }
                None => strings.t("下载并安装", "Download & Install"),
            }
        };
        ui.action_button.setTitle(&NSString::from_str(title));
        ui.action_button.setHidden(
            ui.release
                .borrow()
                .as_ref()
                .is_none_or(|release| release.download_url.is_none()),
        );
        ui.release_button.setHidden(ui.release.borrow().is_none());
        ui.check_button.setEnabled(!downloading);
        let buttons = [&ui.check_button, &ui.release_button, &ui.action_button];
        let visible = buttons
            .into_iter()
            .filter(|button| !button.isHidden())
            .collect::<Vec<_>>();
        let gap = 6.0;
        let width = (WIDTH - 32.0 + gap) / visible.len() as f64 - gap;
        let width = width.min(180.0);
        let left = (WIDTH - (width + gap) * visible.len() as f64 + gap) / 2.0;
        for (index, button) in visible.iter().enumerate() {
            button.setFrame(NSRect::new(
                NSPoint::new(left + (width + gap) * index as f64, 51.0),
                NSSize::new(width, 32.0),
            ));
        }
    }

    fn set_release(&self, release: Option<&Release>) {
        let ui = self.ivars();
        ui.prepared.take();
        ui.release.replace(release.cloned());
        if let Some(release) = release {
            let tip = NSString::from_str(&format!("GitHub · {}", release.tag));
            ui.release_button.setToolTip(Some(&tip));
            ui.release_button.setAccessibilityHelp(Some(&tip));
            ui.action_button.setToolTip(Some(&tip));
        }
        self.refresh_buttons();
    }

    fn start_download(&self) {
        let ui = self.ivars();
        let Some(release) = ui.release.borrow().clone() else {
            return;
        };
        let strings = ui.strings;
        let token = self.begin_operation();
        let progress = Arc::clone(&token);
        let last_progress = AtomicU64::new(u64::MAX);
        self.status(strings.t("正在下载…", "Downloading…"));
        let handle = updates::download_release(
            &release,
            move |received, expected| {
                let percent = (received * 100).checked_div(expected);
                let value = percent.unwrap_or(received * 10 / (1024 * 1024));
                if progress.load(AtomicOrdering::Acquire)
                    || last_progress.swap(value, AtomicOrdering::Relaxed) == value
                {
                    return;
                }
                on_main(&progress, false, move |window| {
                    let amount = if let Some(percent) = percent {
                        format!("{percent}%")
                    } else {
                        format!("{:.1} MiB", value as f64 / 10.0)
                    };
                    window.status(&format!(
                        "{} {amount}…",
                        strings.t("正在下载", "Downloading")
                    ));
                });
            },
            move |result| {
                let download = match result {
                    Ok(download) => download,
                    Err(error) => {
                        let message = match error {
                            DownloadError::Cancelled => {
                                strings.t("已取消更新。", "Update cancelled.")
                            }
                            DownloadError::TooLarge => strings
                                .t("更新文件超过大小限制。", "Update exceeds the size limit."),
                            DownloadError::Storage => strings.t(
                                "无法保存更新文件，请检查磁盘空间。",
                                "Couldn't save the update. Check available disk space.",
                            ),
                            DownloadError::Checksum => strings.t(
                                "校验清单无效，已停止下载。",
                                "Invalid checksum manifest. Download stopped.",
                            ),
                            DownloadError::InvalidAsset | DownloadError::Network => strings.t(
                                "下载失败，请重试或打开发行页。",
                                "Download failed. Try again or open the release page.",
                            ),
                        };
                        on_main(&token, true, move |window| {
                            window.finish_download(Err(message))
                        });
                        return;
                    }
                };
                on_main(&token, false, move |window| {
                    window.status(
                        strings.t("正在校验并准备更新…", "Verifying and preparing the update…"),
                    )
                });
                // NSURLSession invokes completion on its private delegate queue.
                let prepared = installer::prepare(download, &token, strings);
                on_main(&token, true, move |window| window.finish_download(prepared));
            },
        );
        ui.transfer.replace(Some(handle));
        self.refresh_buttons();
    }

    fn finish_download(&self, result: Result<PreparedInstall, &'static str>) {
        let ui = self.ivars();
        let strings = ui.strings;
        ui.transfer.take();
        let message = match &result {
            Ok(PreparedInstall::Ready(install)) => match install.mode {
                InstallMode::DirectNoReauth | InstallMode::ResignedLocalDevNoReauth => strings.t(
                    "已完成校验与签名匹配，重启后无需重新授权。",
                    "Verified with matching signature. Permissions and history key are preserved.",
                ),
                InstallMode::AdHocReplace => strings.t(
                    "此版本使用临时签名，重启后系统可能会重新请求权限或钥匙串访问。",
                    "Ad hoc signature. macOS may ask for Accessibility or Keychain access again after relaunch.",
                ),
            },
            Ok(PreparedInstall::RevealOnly { reason, .. }) => *reason,
            Err(message) => *message,
        };
        ui.prepared.replace(result.ok());
        self.status(message);
        self.refresh_buttons();
    }

    fn present_update_result(&self, result: Result<&Releases, &CheckError>) {
        let ui = self.ivars();
        let strings = ui.strings;
        self.set_release(
            result
                .as_ref()
                .ok()
                .and_then(|releases| releases.update(ui.version.as_ref())),
        );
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
            Err(CheckError::Offline) => strings
                .t(
                    "网络已断开，请联网后重试。",
                    "You're offline. Reconnect and try again.",
                )
                .to_owned(),
            Err(CheckError::RateLimited) => strings
                .t(
                    "GitHub 请求次数已达上限，请稍后重试。",
                    "GitHub rate limit reached. Try again later.",
                )
                .to_owned(),
            Err(CheckError::Failed) => strings
                .t(
                    "暂时无法确认更新。请稍后重试。",
                    "Could not check for updates. Try again later.",
                )
                .to_owned(),
        };
        self.status(&status);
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
    label.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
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
            &NSString::from_str(strings.t("检查更新", "Check for Updates")),
            None,
            Some(objc2::sel!(checkUpdates:)),
            mtm,
        )
    };
    let release_button = unsafe {
        NSButton::buttonWithTitle_target_action(
            &NSString::from_str(strings.t("打开发行页", "Release Page")),
            None,
            Some(objc2::sel!(openRelease:)),
            mtm,
        )
    };
    let action_button = unsafe {
        NSButton::buttonWithTitle_target_action(
            &NSString::from_str(strings.t("下载并安装", "Download & Install")),
            None,
            Some(objc2::sel!(updateAction:)),
            mtm,
        )
    };
    let update_status = NSTextField::wrappingLabelWithString(ns_string!(""), mtm);
    let this = AboutWindow::alloc(mtm).set_ivars(AboutIvars {
        app: actions.app(),
        checking: Cell::new(false),
        check_button,
        release_button,
        action_button,
        release: RefCell::new(None),
        transfer: RefCell::new(None),
        prepared: RefCell::new(None),
        update_status,
        version: updates::installed_version(),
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
        NSImageView::initWithFrame(NSImageView::alloc(mtm), centered_frame(276.0, 68.0, 68.0));
    icon.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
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
        252.0,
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
        231.0,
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
            213.0,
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
        194.0,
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
    link.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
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
    link.setFrame(centered_frame(168.0, 72.0, 20.0));
    link.setAccessibilityRole(Some(unsafe { NSAccessibilityLinkRole }));
    content.addSubview(&link);

    let ui = window.ivars();
    unsafe {
        ui.check_button.setTarget(Some(&*window));
        ui.release_button.setTarget(Some(&*window));
        ui.action_button.setTarget(Some(&*window));
    }
    for button in [&ui.check_button, &ui.release_button, &ui.action_button] {
        button.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        content.addSubview(button);
    }
    window.set_release(None);
    ui.update_status
        .setFont(Some(&NSFont::systemFontOfSize(12.0)));
    ui.update_status.setAlignment(NSTextAlignment::Center);
    ui.update_status.setPreferredMaxLayoutWidth(WIDTH - 40.0);
    content.addSubview(&ui.update_status);
    window.status(strings.t(
        "可检查正式版和预发布版本。",
        "Check for stable releases and prereleases.",
    ));
    let privacy = NSTextField::wrappingLabelWithString(
        &NSString::from_str(strings.t(
            "查询时 GitHub 会收到你的 IP 地址，剪贴板内容仅保留在本机。",
            "GitHub receives your IP address. Clipboard data stays on this Mac.",
        )),
        mtm,
    );
    privacy.setFont(Some(&regular));
    privacy.setTextColor(Some(&NSColor::secondaryLabelColor()));
    privacy.setAlignment(NSTextAlignment::Center);
    privacy.setFrame(centered_frame(10.0, WIDTH - 32.0, 28.0));
    content.addSubview(&privacy);

    window.center();
    window.into_super()
}
