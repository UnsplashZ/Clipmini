//! About and software updates in Settings.

mod installer;
pub(crate) mod updates;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use block2::RcBlock;
use objc2::rc::{Retained, Weak};
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSAccessibilityLinkRole, NSBox, NSBoxType, NSBundleImageExtension, NSButton,
    NSColor, NSControlStateValueOff, NSControlStateValueOn, NSFocusRingType, NSFont,
    NSImageScaling, NSImageView, NSResponder, NSTextAlignment, NSTextField, NSView, NSWorkspace,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSArray, NSBundle, NSObject, NSOperationQueue, NSPoint, NSRect,
    NSSize, NSString, NSURL,
};

use super::{actions::Actions, font, strings::Strings};
use installer::{InstallMode, PreparedInstall};
use updates::{CheckError, DownloadError, DownloadHandle, Release, Releases, Version};

type UpdateCallback = Rc<dyn Fn(&Releases)>;

pub(crate) struct AboutIvars {
    app: std::rc::Weak<crate::app::App>,
    on_update_checked: RefCell<Option<UpdateCallback>>,
    checking: Cell<bool>,
    auto_check: Retained<NSButton>,
    action_button: Retained<NSButton>,
    release_button: Retained<NSButton>,
    update_status: Retained<NSTextField>,
    release: RefCell<Option<Release>>,
    transfer: RefCell<Option<DownloadHandle>>,
    prepared: RefCell<Option<PreparedInstall>>,
    version: Option<Version>,
    strings: Strings,
}

struct PendingUpdate {
    token: Arc<AtomicBool>,
    view: Weak<AboutTab>,
}

thread_local! {
    static PENDING_UPDATE: RefCell<Option<PendingUpdate>> = const { RefCell::new(None) };
}

define_class!(
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = AboutIvars]
    pub(crate) struct AboutTab;

    impl AboutTab {
        #[unsafe(method(openRelease:))]
        fn open_release(&self, _sender: Option<&AnyObject>) {
            let ui = self.ivars();
            let url = ui.release.borrow().as_ref().and_then(|release| {
                NSURL::URLWithString(&NSString::from_str(&release.html_url()))
            });
            if !url.is_some_and(|url| NSWorkspace::sharedWorkspace().openURL(&url)) {
                self.update_error(ui.strings.t("无法打开更新说明，请重试", "Couldn't open release notes. Try again."));
            }
        }

        #[unsafe(method(updateAction:))]
        fn update_action(&self, _sender: Option<&AnyObject>) {
            self.perform_update_action();
        }
    }
);

// Only Send values cross queues. A cancelled or superseded operation can never
// deliver progress or an install action to a subsequently opened view.
fn on_main(
    token: &Arc<AtomicBool>,
    finished: bool,
    deliver: impl FnOnce(&AboutTab) + Send + 'static,
) {
    let token = Arc::clone(token);
    let callback = RefCell::new(Some(deliver));
    let block = RcBlock::new(move || {
        let view = PENDING_UPDATE.with(|pending| {
            let mut slot = pending.borrow_mut();
            let operation = slot.as_ref().filter(|op| Arc::ptr_eq(&op.token, &token))?;
            let view = operation.view.load();
            if finished {
                slot.take();
            }
            view
        });
        if let (Some(view), Some(deliver)) = (view, callback.take()) {
            deliver(&view);
        }
    });
    unsafe { NSOperationQueue::mainQueue().addOperationWithBlock(&block) };
}

impl AboutTab {
    fn perform_update_action(&self) {
        let ui = self.ivars();
        let strings = ui.strings;
        if let Some(handle) = ui.transfer.take() {
            PENDING_UPDATE.with(|pending| {
                if let Some(operation) = pending.take() {
                    operation.token.store(true, Ordering::Release);
                }
            });
            handle.cancel();
            self.status(strings.t("已取消", "Canceled"));
            self.refresh_buttons();
            return;
        }
        match ui.prepared.take() {
            Some(PreparedInstall::Ready(install)) => {
                if let Err(boxed) = installer::launch_installer_and_quit(install, self.mtm()) {
                    let (install, _) = *boxed;
                    ui.prepared.replace(Some(PreparedInstall::Ready(install)));
                    self.update_error(strings.t(
                        "无法启动安装程序，请重试",
                        "Couldn't start the installer. Try again.",
                    ));
                    self.refresh_buttons();
                }
            }
            Some(PreparedInstall::RevealOnly {
                zip_path,
                directory,
                ..
            }) => {
                if let Some(url) = NSURL::from_file_path(zip_path) {
                    NSWorkspace::sharedWorkspace()
                        .activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&[url]));
                    directory.keep();
                } else {
                    self.update_error(strings.t(
                        "无法在 Finder 中显示下载文件",
                        "Couldn't show the download in Finder.",
                    ));
                }
                self.refresh_buttons();
            }
            None => {
                if let Some(release) = ui
                    .release
                    .borrow()
                    .as_ref()
                    .filter(|release| release.download_url.is_some())
                {
                    self.start_download(release);
                    return;
                }
                self.trigger_check();
            }
        }
    }

    fn begin_operation(&self) -> Arc<AtomicBool> {
        let token = Arc::new(AtomicBool::new(false));
        PENDING_UPDATE.with(|pending| {
            pending.replace(Some(PendingUpdate {
                token: Arc::clone(&token),
                view: Weak::new(self),
            }));
        });
        token
    }

    fn update_error(&self, text: &str) {
        self.status(text);
        if let Some(app) = self.ivars().app.upgrade() {
            app.update_failed(text);
        }
    }

    fn status(&self, text: &str) {
        self.ivars()
            .update_status
            .setStringValue(&NSString::from_str(text));
    }

    fn busy(&self) -> bool {
        let ui = self.ivars();
        ui.checking.get() || ui.transfer.borrow().is_some() || ui.prepared.borrow().is_some()
    }

    pub(crate) fn trigger_check(&self) {
        let ui = self.ivars();
        if self.busy()
            || !ui
                .app
                .upgrade()
                .is_some_and(|app| app.request_update_check(false))
        {
            return;
        }
        self.begin_check();
    }

    fn begin_check(&self) {
        let ui = self.ivars();
        ui.checking.set(true);
        ui.release.take();
        self.refresh_buttons();
        self.status(ui.strings.t("正在检查更新…", "Checking for updates…"));
    }

    pub(super) fn refresh_buttons(&self) {
        let ui = self.ivars();
        let strings = ui.strings;
        let downloading = ui.transfer.borrow().is_some();
        let release = ui.release.borrow();
        let title = if downloading {
            strings.t("取消", "Cancel")
        } else {
            match ui.prepared.borrow().as_ref() {
                Some(PreparedInstall::Ready(_)) => strings.t("安装并重启", "Install & Relaunch"),
                Some(PreparedInstall::RevealOnly { .. }) => {
                    strings.t("在 Finder 中显示", "Reveal in Finder")
                }
                None if release.as_ref().is_some_and(|r| r.download_url.is_some()) => {
                    strings.t("下载并安装", "Download & Install")
                }
                None => strings.t("检查更新", "Check for Updates"),
            }
        };
        let primary = &ui.action_button;
        primary.setTitle(&NSString::from_str(title));
        primary.setEnabled(!ui.checking.get());
        let frame = primary.frame();
        let width = primary.fittingSize().width.ceil().max(96.0);
        primary.setFrame(NSRect::new(
            frame.origin,
            NSSize::new(width, frame.size.height),
        ));
        ui.release_button
            .setHidden(downloading || release.is_none());
        ui.release_button
            .setFrameOrigin(NSPoint::new(frame.origin.x + width + 8.0, frame.origin.y));
    }

    fn start_download(&self, release: &Release) {
        let ui = self.ivars();
        let strings = ui.strings;
        let token = self.begin_operation();
        let progress = Arc::clone(&token);
        let last_progress = AtomicU64::new(u64::MAX);
        self.download_status(&release.tag, "0%");
        let tag = release.tag.clone();
        let handle = updates::download_release(
            release,
            move |received, expected| {
                let percent = (received * 100).checked_div(expected);
                let value = percent.unwrap_or(received / 100_000);
                if progress.load(Ordering::Acquire)
                    || last_progress.swap(value, Ordering::Relaxed) == value
                {
                    return;
                }
                let tag = tag.clone();
                on_main(&progress, false, move |view| {
                    let amount = if let Some(percent) = percent {
                        format!("{percent}%")
                    } else {
                        format!("{:.1} MB", value as f64 / 10.0)
                    };
                    view.download_status(&tag, &amount);
                });
            },
            move |result| {
                let prepared = match result {
                    Ok(download) => {
                        on_main(&token, false, move |view| {
                            view.status(strings.t("正在校验更新…", "Verifying update…"));
                        });
                        // NSURLSession invokes completion on its private delegate queue.
                        installer::prepare(download, &token, strings)
                    }
                    Err(error) => Err(match error {
                        DownloadError::Cancelled => strings.t("已取消", "Canceled"),
                        DownloadError::TooLarge => {
                            strings.t("更新文件过大", "Update file is too large")
                        }
                        DownloadError::Storage => strings.t(
                            "无法保存更新文件，请检查磁盘空间",
                            "Couldn't save the update. Check available disk space.",
                        ),
                        DownloadError::Checksum => strings.t(
                            "下载文件校验失败，请重试",
                            "Checksum verification failed. Try again.",
                        ),
                        DownloadError::InvalidAsset | DownloadError::Network => {
                            strings.t("下载失败，请重试", "Download failed. Try again.")
                        }
                    }),
                };
                on_main(&token, true, move |view| view.finish_download(prepared));
            },
        );
        ui.transfer.replace(Some(handle));
        self.refresh_buttons();
    }

    fn download_status(&self, tag: &str, amount: &str) {
        let message = if self.ivars().strings.zh() {
            format!("正在下载 {tag}（{amount}）…")
        } else {
            format!("Downloading {tag} ({amount})…")
        };
        self.status(&message);
    }

    fn finish_download(&self, result: Result<PreparedInstall, &'static str>) {
        let ui = self.ivars();
        ui.transfer.take();
        match &result {
            Ok(PreparedInstall::Ready(install)) => {
                let release = ui.release.borrow();
                let tag = &release.as_ref().expect("active download has a release").tag;
                let message = match install.mode {
                    InstallMode::DirectNoReauth | InstallMode::ResignedLocalDevNoReauth => {
                        if ui.strings.zh() {
                            format!("已准备好安装 {tag}，重启后保留原有权限")
                        } else {
                            format!("Ready to install {tag}. Permissions are preserved.")
                        }
                    }
                    InstallMode::AdHocReplace => {
                        if ui.strings.zh() {
                            format!("已下载 {tag}，重启后可能需要重新授予辅助功能权限")
                        } else {
                            format!(
                                "{tag} ready. macOS may ask to re-authorize Accessibility after relaunch."
                            )
                        }
                    }
                };
                self.status(&message);
            }
            Ok(PreparedInstall::RevealOnly { reason, .. }) => self.status(reason),
            Err(reason) => self.update_error(reason),
        }
        if result.is_ok() {
            if let Some(app) = ui.app.upgrade() {
                app.update_prepared();
            }
        }
        ui.prepared.replace(result.ok());
        self.refresh_buttons();
    }
}

pub(crate) fn check_error_message(strings: Strings, error: &CheckError) -> &'static str {
    match error {
        CheckError::Offline => strings.t("网络未连接，请联网后重试", "No internet connection"),
        CheckError::RateLimited(_) => strings.t(
            "请求过于频繁，请稍后重试",
            "Too many requests. Try again later.",
        ),
        CheckError::Failed => strings.t("检查更新失败，请稍后重试", "Couldn't check for updates"),
    }
}

fn bundle_string(bundle: &NSBundle, key: &NSString) -> Option<Retained<NSString>> {
    bundle
        .objectForInfoDictionaryKey(key)
        .and_then(|value| value.downcast::<NSString>().ok())
        .filter(|value| value.length() > 0)
}

impl AboutTab {
    pub(crate) fn new(
        mtm: MainThreadMarker,
        size: NSSize,
        actions: &Actions,
        strings: Strings,
    ) -> Retained<Self> {
        let auto_check = unsafe {
            NSButton::checkboxWithTitle_target_action(
                &NSString::from_str(strings.t("自动检查更新", "Automatically check for updates")),
                Some(actions),
                Some(objc2::sel!(toggleAutoCheckUpdates:)),
                mtm,
            )
        };
        let action_button = unsafe {
            NSButton::buttonWithTitle_target_action(
                ns_string!(""),
                None,
                Some(objc2::sel!(updateAction:)),
                mtm,
            )
        };
        let release_button = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(strings.t("更新说明", "Release Notes")),
                None,
                Some(objc2::sel!(openRelease:)),
                mtm,
            )
        };
        for control in [&auto_check, &action_button, &release_button] {
            control.setFont(Some(&font::regular(NSFont::systemFontSize())));
        }
        let this = AboutTab::alloc(mtm).set_ivars(AboutIvars {
            app: actions.app(),
            on_update_checked: RefCell::new(None),
            checking: Cell::new(false),
            auto_check,
            action_button,
            release_button,
            update_status: NSTextField::wrappingLabelWithString(ns_string!(""), mtm),
            release: RefCell::new(None),
            transfer: RefCell::new(None),
            prepared: RefCell::new(None),
            version: updates::installed_version(),
            strings,
        });
        let frame = NSRect::new(NSPoint::ZERO, size);
        let view: Retained<AboutTab> = unsafe { msg_send![super(this), initWithFrame: frame] };
        let ui = view.ivars();
        let inset = 24.0;
        let width = size.width - 2.0 * inset;
        // Match Settings' top-down grid, with each row positioned by its center.
        let top = (size.height - 376.0) / 2.0;
        let row = |x: f64, y: f64, width: f64, height: f64| {
            NSRect::new(
                NSPoint::new(inset + x, (size.height - top - y - height / 2.0).round()),
                NSSize::new(width, height),
            )
        };
        let bundle = NSBundle::mainBundle();
        let icon = NSImageView::initWithFrame(NSImageView::alloc(mtm), row(0.0, 74.0, 60.0, 60.0));
        icon.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        // Use packaged artwork directly so AppKit doesn't add a second background plate.
        let artwork = bundle_string(&bundle, ns_string!("CFBundleIconFile"))
            .and_then(|file| bundle.imageForResource(&file));
        icon.setImage(artwork.as_deref());
        icon.setAccessibilityElement(false);
        view.addSubview(&icon);

        let name = NSTextField::labelWithString(ns_string!("Clipmini"), mtm);
        name.setTag(super::settings::BOLD_TAG);
        name.setFont(Some(&font::bold(16.0)));
        name.setFrame(row(76.0, 51.0, width - 76.0, 22.0));
        view.addSubview(&name);
        let version = bundle_string(&bundle, ns_string!("CFBundleShortVersionString")).map_or_else(
            || env!("CARGO_PKG_VERSION").to_owned(),
            |value| value.to_string(),
        );
        let mut identity = format!("{} {version}", strings.t("版本", "Version"));
        if let Some(build) = bundle_string(&bundle, ns_string!("CFBundleVersion")) {
            if strings.zh() {
                identity.push_str(&format!("（构建 {build}）"));
            } else {
                identity.push_str(&format!(" (Build {build})"));
            }
        }
        let regular = font::regular(12.0);
        let version_label = NSTextField::labelWithString(&NSString::from_str(&identity), mtm);
        version_label.setFont(Some(&regular));
        version_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        version_label.setFrame(row(76.0, 74.0, width - 76.0, 18.0));
        view.addSubview(&version_label);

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
        link.setFont(Some(&regular));
        link.setContentTintColor(Some(&NSColor::linkColor()));
        link.setAlignment(NSTextAlignment::Left);
        link.setAccessibilityRole(Some(unsafe { NSAccessibilityLinkRole }));
        link.setFrame(row(76.0, 96.0, 58.0, 20.0));
        view.addSubview(&link);

        let divider = NSBox::initWithFrame(NSBox::alloc(mtm), row(0.0, 140.0, width, 1.0));
        divider.setBoxType(NSBoxType::Separator);
        view.addSubview(&divider);
        let heading = NSTextField::labelWithString(
            &NSString::from_str(strings.t("软件更新", "Updates")),
            mtm,
        );
        heading.setTag(super::settings::BOLD_TAG);
        heading.setFont(Some(&font::bold(NSFont::systemFontSize())));
        heading.setFrame(row(0.0, 168.0, width, 20.0));
        view.addSubview(&heading);
        ui.auto_check
            .setAccessibilityHelp(Some(&NSString::from_str(strings.t(
                "发现新正式版时在菜单栏的“设置”中提示",
                "Show new stable releases in the Settings menu item",
            ))));
        ui.auto_check.setFrame(row(0.0, 202.0, width, 24.0));
        view.addSubview(&ui.auto_check);
        for button in [&ui.action_button, &ui.release_button] {
            unsafe { button.setTarget(Some(&*view)) };
            button.setFrame(row(
                0.0,
                244.0,
                button.fittingSize().width.ceil().max(96.0),
                32.0,
            ));
            view.addSubview(button);
        }
        ui.update_status.setFont(Some(&regular));
        ui.update_status
            .setTextColor(Some(&NSColor::secondaryLabelColor()));
        ui.update_status.setMaximumNumberOfLines(3);
        ui.update_status.setPreferredMaxLayoutWidth(width);
        ui.update_status.setFrame(row(0.0, 302.0, width, 60.0));
        view.addSubview(&ui.update_status);
        view.refresh_buttons();
        view
    }

    pub(crate) fn view(&self) -> &NSView {
        self
    }

    pub(crate) fn set_auto_check_updates(&self, enabled: bool) {
        self.ivars().auto_check.setState(if enabled {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
    }

    pub(crate) fn apply_releases(&self, releases: &Releases) {
        if self.busy() {
            return;
        }
        let ui = self.ivars();
        let release = releases.update(ui.version.as_ref());
        ui.release.replace(release.cloned());
        self.refresh_buttons();
        if let Some(release) = release {
            let prefix = ui.strings.t("发现新版本", "Update available:");
            self.status(&format!("{prefix} {}", release.tag));
        } else {
            self.status(ui.strings.t("已是最新版本", "You're up to date"));
        }
    }

    pub(crate) fn set_on_update_checked(&self, callback: impl Fn(&Releases) + 'static) {
        self.ivars()
            .on_update_checked
            .replace(Some(Rc::new(callback)));
    }

    // App coalesces manual and automatic checks. Cached releases must never
    // complete a pending manual check or trigger its callback.
    // Returns true when the manual callback has already recorded the result.
    pub(crate) fn finish_check(&self, result: Result<&Releases, &CheckError>) -> bool {
        let ui = self.ivars();
        let manual = ui.checking.replace(false);
        match result {
            Ok(releases) => {
                self.apply_releases(releases);
                if manual {
                    let callback = ui.on_update_checked.borrow().clone();
                    if let Some(callback) = callback {
                        callback(releases);
                        return true;
                    }
                }
            }
            Err(error) if manual => {
                self.refresh_buttons();
                self.status(check_error_message(ui.strings, error));
            }
            Err(_) => {}
        }
        false
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn start_manual_check(tab: &AboutTab) {
        assert!(tab.ivars().action_button.isEnabled());
        tab.begin_check();
        assert!(!tab.ivars().action_button.isEnabled());
    }

    pub fn status(tab: &AboutTab) -> String {
        let ui = tab.ivars();
        assert_eq!(ui.action_button.isEnabled(), !ui.checking.get());
        ui.update_status.stringValue().to_string()
    }
}
