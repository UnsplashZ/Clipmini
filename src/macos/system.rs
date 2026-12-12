//! Permission state, frontmost application, workspace/session/screen-lock
//! observation, and small ApplicationServices queries.

use std::process;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSApplicationActivationOptions, NSRunningApplication, NSWorkspace, NSWorkspaceApplicationKey,
    NSWorkspaceDidActivateApplicationNotification, NSWorkspaceDidDeactivateApplicationNotification,
    NSWorkspaceDidTerminateApplicationNotification, NSWorkspaceSessionDidBecomeActiveNotification,
    NSWorkspaceSessionDidResignActiveNotification,
};
use objc2_foundation::{
    MainThreadMarker, NSBundle, NSDistributedNotificationCenter, NSNotification,
    NSNotificationName, NSNotificationSuspensionBehavior, NSObject, NSObjectProtocol, NSString,
    NSURL,
};

use crate::app::Runtime;
use crate::config::{ClipboardAccess, FrontmostApp, UiEvent};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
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

pub fn activate_pid(pid: i32) -> bool {
    match running_app(pid) {
        Some(app) if !app.isTerminated() => {
            app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows)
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

pub fn app_name_for_bundle(bundle_id: &str) -> Option<String> {
    let workspace = NSWorkspace::sharedWorkspace();
    let id = NSString::from_str(bundle_id);
    let url = workspace.URLForApplicationWithBundleIdentifier(&id)?;
    if let Some(bundle) = NSBundle::bundleWithURL(&url) {
        if let Some(info) = bundle.infoDictionary() {
            for key in ["CFBundleDisplayName", "CFBundleName"] {
                let key = NSString::from_str(key);
                if let Some(value) = info.objectForKey(&key) {
                    if let Ok(name) = value.downcast::<NSString>() {
                        return Some(name.to_string());
                    }
                }
            }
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

const SYSTEM_SETTINGS_ID: &str = "com.apple.systempreferences";

pub fn open_settings_url(url: &str) {
    let workspace = NSWorkspace::sharedWorkspace();
    if let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) {
        workspace.openURL(&url);
    }
}

pub fn open_accessibility_settings() {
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
    _observer: Option<Retained<SystemObserver>>,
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
            let previous = runtime.frontmost.write().ok()
                .and_then(|mut slot| std::mem::replace(&mut *slot, frontmost));
            if let (Some(previous), Some(front_pid)) = (previous, front_pid) {
                if previous.bundle_id.as_deref() == Some(SYSTEM_SETTINGS_ID)
                    && previous.pid != front_pid
                {
                    let _ = runtime.ui.send(UiEvent::LeftSystemSettings(previous.pid));
                }
            }
            let _ = runtime.ui.send(UiEvent::SystemChanged);
        }

        #[unsafe(method(workspaceTerminated:))]
        fn workspace_terminated(&self, notification: &NSNotification) {
            let app = notification.userInfo()
                .and_then(|info| info.objectForKey(unsafe { NSWorkspaceApplicationKey }))
                .and_then(|app| app.downcast::<NSRunningApplication>().ok());
            if app.and_then(|app| app.bundleIdentifier()).is_some_and(|id| id.to_string() == SYSTEM_SETTINGS_ID) {
                let _ = self.ivars().runtime.ui.send(UiEvent::SystemSettingsTerminated);
            }
        }

        #[unsafe(method(workspaceDeactivated:))]
        fn workspace_deactivated(&self, _notification: &NSNotification) {
            let _ = self.ivars().runtime.ui.send(UiEvent::SystemChanged);
        }

        #[unsafe(method(sessionResigned:))]
        fn session_resigned(&self, _notification: &NSNotification) {
            self.ivars().runtime.session_active.store(false, Ordering::SeqCst);
            self.ivars().runtime.reset_clipboard_baseline_current();
            let _ = self.ivars().runtime.ui.send(UiEvent::SystemChanged);
        }

        #[unsafe(method(sessionBecameActive:))]
        fn session_became_active(&self, _notification: &NSNotification) {
            self.ivars().runtime.session_active.store(true, Ordering::SeqCst);
            self.ivars().runtime.reset_clipboard_baseline_current();
            let _ = self.ivars().runtime.ui.send(UiEvent::SystemChanged);
        }

        #[unsafe(method(screenLocked:))]
        fn screen_locked(&self, _notification: &NSNotification) {
            self.ivars().runtime.locked.store(true, Ordering::SeqCst);
            self.ivars().runtime.reset_clipboard_baseline_current();
            let _ = self.ivars().runtime.ui.send(UiEvent::SystemChanged);
        }

        #[unsafe(method(screenUnlocked:))]
        fn screen_unlocked(&self, _notification: &NSNotification) {
            self.ivars().runtime.locked.store(false, Ordering::SeqCst);
            self.ivars().runtime.reset_clipboard_baseline_current();
            let _ = self.ivars().runtime.ui.send(UiEvent::SystemChanged);
        }
    }
);

impl SystemObserver {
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
        // NSWorkspace also exposes addObserver:selector:name:object: through
        // NSNotificationCenter, which uses the same weak observer contract.

        let distributed = NSDistributedNotificationCenter::defaultCenter();
        let locked_name = NSNotificationName::from_str("com.apple.screenIsLocked");
        let unlocked_name = NSNotificationName::from_str("com.apple.screenIsUnlocked");
        unsafe {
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
        _observer: Some(observer),
    }
}
