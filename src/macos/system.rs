//! Permission state, frontmost application, workspace/session/screen-lock
//! observation, and small ApplicationServices queries.

use std::path::Path;
use std::process;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSApplicationActivationOptions, NSApplicationDidChangeScreenParametersNotification,
    NSApplicationWillTerminateNotification, NSRunningApplication, NSWindow,
    NSWindowDidBecomeKeyNotification, NSWindowDidResignKeyNotification, NSWindowStyleMask,
    NSWorkspace, NSWorkspaceApplicationKey, NSWorkspaceDidActivateApplicationNotification,
    NSWorkspaceDidDeactivateApplicationNotification,
    NSWorkspaceDidTerminateApplicationNotification, NSWorkspaceSessionDidBecomeActiveNotification,
    NSWorkspaceSessionDidResignActiveNotification,
};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFString, CFType};
use objc2_foundation::{
    MainThreadMarker, NSBundle, NSDictionary, NSDistributedNotificationCenter, NSNotification,
    NSNotificationCenter, NSNotificationName, NSNotificationSuspensionBehavior, NSObject,
    NSObjectProtocol, NSString, NSURL,
};

use super::{defaults, keys};
use crate::app::Runtime;
use crate::config::{ClipboardAccess, FrontmostApp, UiEvent};

pub(crate) fn codesign(args: &[&str], app: &Path) -> Option<String> {
    let result = process::Command::new("/usr/bin/codesign")
        .args(args)
        .arg(app)
        .output()
        .ok()?;
    if !result.status.success() {
        return None;
    }
    // codesign displays metadata on stderr and requirements on stdout.
    Some(format!(
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    ))
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: &CFDictionary) -> u8;
    static kAXTrustedCheckOptionPrompt: &'static CFString;
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

pub fn own_pid() -> i32 {
    process::id() as i32
}

pub fn own_bundle_id() -> Option<String> {
    NSBundle::mainBundle()
        .bundleIdentifier()
        .map(|id| id.to_string())
}

pub fn pasteboard_access() -> ClipboardAccess {
    let pasteboard = objc2_app_kit::NSPasteboard::generalPasteboard();
    match super::bridge::guard(|| pasteboard.accessBehavior()) {
        Some(behavior) => ClipboardAccess::from_raw(behavior.0),
        None => ClipboardAccess::Unknown,
    }
}

pub fn frontmost_app() -> Option<FrontmostApp> {
    let workspace = NSWorkspace::sharedWorkspace();
    let app = workspace.frontmostApplication()?;
    Some(FrontmostApp {
        pid: app.processIdentifier(),
        bundle_id: app.bundleIdentifier().map(|value| value.to_string()),
        name: app.localizedName().map(|value| value.to_string()),
    })
}

pub fn running_app(pid: i32) -> Option<Retained<NSRunningApplication>> {
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
}

pub fn activate_pid(mtm: MainThreadMarker, pid: i32) -> bool {
    match running_app(pid) {
        Some(app) if !app.isTerminated() => {
            objc2_app_kit::NSApplication::sharedApplication(mtm).yieldActivationToApplication(&app);
            app.activateFromApplication_options(
                &NSRunningApplication::currentApplication(),
                NSApplicationActivationOptions::empty(),
            )
        }
        _ => false,
    }
}

pub fn app_is_alive(pid: i32) -> bool {
    match running_app(pid) {
        Some(app) => !app.isTerminated(),
        None => false,
    }
}

pub fn ax_trusted() -> bool {
    unsafe { AXIsProcessTrusted() != 0 }
}

/// Requests the system prompt asynchronously and returns the current trust state.
pub fn prompt_accessibility_permission() -> bool {
    let options = CFDictionary::<CFString, CFType>::from_slices(
        &[unsafe { kAXTrustedCheckOptionPrompt }],
        &[CFBoolean::new(true)],
    );
    unsafe { AXIsProcessTrustedWithOptions(options.as_opaque()) != 0 }
}

pub fn secure_input_enabled() -> bool {
    unsafe { IsSecureEventInputEnabled() != 0 }
}

pub fn bundle_identifier_at_path(path: &str) -> Option<String> {
    let path = NSString::from_str(path);
    let url = NSURL::fileURLWithPath(&path);
    NSBundle::bundleWithURL(&url)
        .and_then(|bundle| bundle.bundleIdentifier())
        .map(|value| value.to_string())
}

fn bundle_name(info: &NSDictionary<NSString, AnyObject>) -> Option<String> {
    ["CFBundleDisplayName", "CFBundleName"]
        .into_iter()
        .find_map(|key| {
            info.objectForKey(&NSString::from_str(key))?
                .downcast::<NSString>()
                .ok()
                .map(|value| value.to_string())
                .filter(|value| !value.is_empty())
        })
}

fn app_name_for_url(url: &NSURL) -> Option<String> {
    if let Some(bundle) = NSBundle::bundleWithURL(url) {
        if let Some(name) = bundle
            .localizedInfoDictionary()
            .as_deref()
            .and_then(bundle_name)
            .or_else(|| bundle.infoDictionary().as_deref().and_then(bundle_name))
        {
            return Some(name);
        }
    }
    url.lastPathComponent().map(|component| {
        let value = component.to_string();
        match value.strip_suffix(".app") {
            Some(name) => name.to_owned(),
            None => value,
        }
    })
}

pub fn app_name_for_bundle(bundle_id: &str) -> Option<String> {
    let workspace = NSWorkspace::sharedWorkspace();
    let id = NSString::from_str(bundle_id);
    let url = workspace.URLForApplicationWithBundleIdentifier(&id)?;
    app_name_for_url(&url)
}

pub fn app_info_for_bundle(
    bundle_id: &str,
) -> (Option<String>, Option<Retained<objc2_app_kit::NSImage>>) {
    let workspace = NSWorkspace::sharedWorkspace();
    let id = NSString::from_str(bundle_id);
    let Some(url) = workspace.URLForApplicationWithBundleIdentifier(&id) else {
        return (None, None);
    };
    let name = app_name_for_url(&url);
    let icon = url.path().map(|path| workspace.iconForFile(&path));
    (name, icon)
}

const SYSTEM_SETTINGS_ID: &str = "com.apple.systempreferences";

pub fn open_settings_url(url: &str) {
    let workspace = NSWorkspace::sharedWorkspace();
    if let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) {
        workspace.openURL(&url);
    }
}

pub fn open_accessibility_settings() {
    prompt_accessibility_permission();
    open_settings_url(
        "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_Accessibility",
    );
}

pub fn open_clipboard_settings() {
    open_settings_url(
        "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_Pasteboard",
    );
}

/// Kept alive for the application lifetime.
#[derive(Default)]
pub struct SystemObservers {
    observer: Option<Retained<SystemObserver>>,
}

impl Drop for SystemObservers {
    fn drop(&mut self) {
        if let Some(observer) = self.observer.as_deref() {
            unsafe {
                NSWorkspace::sharedWorkspace()
                    .notificationCenter()
                    .removeObserver(observer);
                NSNotificationCenter::defaultCenter().removeObserver(observer);
                NSDistributedNotificationCenter::defaultCenter().removeObserver(observer);
            }
        }
    }
}

struct SystemObserverIvars {
    runtime: Arc<Runtime>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and the observer does
    // not implement Drop or own Objective-C resources outside its ivars.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = SystemObserverIvars]
    struct SystemObserver;

    // SAFETY: NSObjectProtocol has no extra requirements.
    unsafe impl NSObjectProtocol for SystemObserver {}

    impl SystemObserver {
        #[unsafe(method(workspaceActivated:))]
        fn workspace_activated(&self, _notification: &NSNotification) {
            let runtime = &self.ivars().runtime;
            let frontmost = frontmost_app();
            let front_pid = frontmost.as_ref().map(|app| app.pid);
            // Publish the new PID only after attributing a pending change to the
            // old one. The monitor keeps the first observation for each count.
            let previous = runtime.frontmost.read().ok().and_then(|slot| slot.clone());
            if let (Some(previous), Some(front_pid)) = (previous, front_pid) {
                if front_pid != previous.pid {
                    crate::clipboard::observe_before_activation(runtime, Some(previous.clone()));
                }
                if previous.bundle_id.as_deref() == Some(SYSTEM_SETTINGS_ID)
                    && previous.pid != front_pid
                {
                    let _ = runtime.ui.send(UiEvent::LeftSystemSettings(previous.pid));
                    crate::app::wake_ui(runtime);
                }
            }
            if let Ok(mut slot) = runtime.frontmost.write() {
                *slot = frontmost;
            }
            let _ = runtime.ui.send(UiEvent::SystemChanged);
            crate::app::wake_ui(runtime);
        }

        #[unsafe(method(panelKeyChanged:))]
        fn panel_key_changed(&self, notification: &NSNotification) {
            let Some(window) = notification.object().and_then(|obj| obj.downcast::<NSWindow>().ok()) else {
                return;
            };
            if window.styleMask().contains(NSWindowStyleMask::NonactivatingPanel) {
                let key = &*notification.name() == unsafe { NSWindowDidBecomeKeyNotification };
                crate::clipboard::panel_key_changed(&self.ivars().runtime, key);
            }
        }

        #[unsafe(method(workspaceTerminated:))]
        fn workspace_terminated(&self, notification: &NSNotification) {
            let app = notification.userInfo()
                .and_then(|info| info.objectForKey(unsafe { NSWorkspaceApplicationKey }))
                .and_then(|app| app.downcast::<NSRunningApplication>().ok());
            if app.and_then(|app| app.bundleIdentifier()).is_some_and(|id| id.to_string() == SYSTEM_SETTINGS_ID) {
                let _ = self.ivars().runtime.ui.send(UiEvent::SystemSettingsTerminated);
                crate::app::wake_ui(&self.ivars().runtime);
            }
        }

        #[unsafe(method(workspaceDeactivated:))]
        fn workspace_deactivated(&self, _notification: &NSNotification) {
            let _ = self.ivars().runtime.ui.send(UiEvent::SystemChanged);
            crate::app::wake_ui(&self.ivars().runtime);
        }

        #[unsafe(method(screenParametersChanged:))]
        fn screen_parameters_changed(&self, _notification: &NSNotification) {
            let _ = self.ivars().runtime.ui.send(UiEvent::SystemChanged);
            crate::app::wake_ui(&self.ivars().runtime);
        }

        #[unsafe(method(inputSourceChanged:))]
        fn input_source_changed(&self, _notification: &NSNotification) {
            keys::refresh_paste_key(self.mtm());
        }

        #[unsafe(method(recordingPauseChanged:))]
        fn recording_pause_changed(&self, _notification: &NSNotification) {
            self.ivars().runtime.capture_queue.wake_monitor();
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn application_will_terminate(&self, _notification: &NSNotification) {
            self.ivars().runtime.capture_queue.stop();
        }

        #[unsafe(method(sessionResigned:))]
        fn session_resigned(&self, _notification: &NSNotification) {
            self.update_capture_state(&self.ivars().runtime.session_active, false);
        }

        #[unsafe(method(sessionBecameActive:))]
        fn session_became_active(&self, _notification: &NSNotification) {
            self.update_capture_state(&self.ivars().runtime.session_active, true);
        }

        #[unsafe(method(screenLocked:))]
        fn screen_locked(&self, _notification: &NSNotification) {
            self.update_capture_state(&self.ivars().runtime.locked, true);
        }

        #[unsafe(method(screenUnlocked:))]
        fn screen_unlocked(&self, _notification: &NSNotification) {
            self.update_capture_state(&self.ivars().runtime.locked, false);
        }
    }
);

impl SystemObserver {
    fn update_capture_state(&self, flag: &std::sync::atomic::AtomicBool, value: bool) {
        let runtime = &self.ivars().runtime;
        flag.store(value, Ordering::SeqCst);
        if runtime.locked.load(Ordering::SeqCst) || !runtime.session_active.load(Ordering::SeqCst) {
            runtime.discard_undo();
        }
        runtime.reset_clipboard_baseline_current();
        runtime.capture_queue.wake_monitor();
        let _ = runtime.ui.send(UiEvent::SystemChanged);
        crate::app::wake_ui(runtime);
    }

    fn new(runtime: Arc<Runtime>) -> Retained<Self> {
        let mtm = MainThreadMarker::new().expect("system observers must be installed on main");
        let this = Self::alloc(mtm).set_ivars(SystemObserverIvars { runtime });
        unsafe { msg_send![super(this), init] }
    }

    fn register(&self) {
        let workspace = NSWorkspace::sharedWorkspace();
        let center = workspace.notificationCenter();
        let observer: &ProtocolObject<dyn NSObjectProtocol> = ProtocolObject::from_ref(self);
        let observer_object: &objc2::runtime::AnyObject = observer.as_ref();
        unsafe {
            center.addObserver_selector_name_object(
                observer_object,
                objc2::sel!(workspaceActivated:),
                Some(NSWorkspaceDidActivateApplicationNotification),
                None,
            );
            center.addObserver_selector_name_object(
                observer_object,
                objc2::sel!(workspaceDeactivated:),
                Some(NSWorkspaceDidDeactivateApplicationNotification),
                None,
            );
            center.addObserver_selector_name_object(
                observer_object,
                objc2::sel!(workspaceTerminated:),
                Some(NSWorkspaceDidTerminateApplicationNotification),
                None,
            );
            center.addObserver_selector_name_object(
                observer_object,
                objc2::sel!(sessionResigned:),
                Some(NSWorkspaceSessionDidResignActiveNotification),
                None,
            );
            center.addObserver_selector_name_object(
                observer_object,
                objc2::sel!(sessionBecameActive:),
                Some(NSWorkspaceSessionDidBecomeActiveNotification),
                None,
            );
        }
        let local = NSNotificationCenter::defaultCenter();
        unsafe {
            for name in [
                NSWindowDidBecomeKeyNotification,
                NSWindowDidResignKeyNotification,
            ] {
                local.addObserver_selector_name_object(
                    observer_object,
                    objc2::sel!(panelKeyChanged:),
                    Some(name),
                    None,
                );
            }
            local.addObserver_selector_name_object(
                observer_object,
                objc2::sel!(screenParametersChanged:),
                Some(NSApplicationDidChangeScreenParametersNotification),
                None,
            );
            local.addObserver_selector_name_object(
                observer_object,
                objc2::sel!(recordingPauseChanged:),
                Some(defaults::pause_changed()),
                None,
            );
            local.addObserver_selector_name_object(
                observer_object,
                objc2::sel!(applicationWillTerminate:),
                Some(NSApplicationWillTerminateNotification),
                None,
            );
        }
        let distributed = NSDistributedNotificationCenter::defaultCenter();
        let locked_name = NSNotificationName::from_str("com.apple.screenIsLocked");
        let unlocked_name = NSNotificationName::from_str("com.apple.screenIsUnlocked");
        unsafe {
            distributed.addObserver_selector_name_object_suspensionBehavior(
                observer_object,
                objc2::sel!(inputSourceChanged:),
                Some(keys::input_source_changed()),
                None,
                NSNotificationSuspensionBehavior::DeliverImmediately,
            );
            distributed.addObserver_selector_name_object_suspensionBehavior(
                observer_object,
                objc2::sel!(screenLocked:),
                Some(&locked_name),
                None,
                NSNotificationSuspensionBehavior::DeliverImmediately,
            );
            distributed.addObserver_selector_name_object_suspensionBehavior(
                observer_object,
                objc2::sel!(screenUnlocked:),
                Some(&unlocked_name),
                None,
                NSNotificationSuspensionBehavior::DeliverImmediately,
            );
        }
        keys::refresh_paste_key(self.mtm());
    }
}

pub fn install_observers(runtime: Arc<Runtime>) -> SystemObservers {
    let observer = SystemObserver::new(Arc::clone(&runtime));
    observer.register();
    // Keep the snapshot synchronized from the moment observers start.
    if let Ok(mut slot) = runtime.frontmost.write() {
        *slot = frontmost_app();
    }
    SystemObservers {
        observer: Some(observer),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_foundation::ns_string;

    #[test]
    fn localized_display_name_takes_precedence_over_bundle_name() {
        let info = NSDictionary::<NSString, AnyObject>::from_slices(
            &[
                ns_string!("CFBundleName"),
                ns_string!("CFBundleDisplayName"),
            ],
            &[ns_string!("Notes"), ns_string!("备忘录")],
        );
        assert_eq!(bundle_name(&info).as_deref(), Some("备忘录"));
        let info = NSDictionary::<NSString, AnyObject>::from_slices(
            &[ns_string!("CFBundleName")],
            &[ns_string!("Notes")],
        );
        assert_eq!(bundle_name(&info).as_deref(), Some("Notes"));
        assert_eq!(bundle_name(&NSDictionary::new()), None);
    }
}
