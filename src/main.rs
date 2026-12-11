//! Menu-bar-only entry point. No Dock icon and no main window.

use std::cell::RefCell;
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, DefinedClass, MainThreadOnly};
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate};
use objc2_foundation::{MainThreadMarker, NSNotification, NSObject, NSObjectProtocol};

mod app;
mod clipboard;
mod config;
mod macos;
mod paste;
mod ui;

use app::App;

struct AppDelegateIvars {
    app: RefCell<Option<Rc<App>>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and both delegate
    // callbacks run on the main thread.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = AppDelegateIvars]
    struct AppDelegate;

    // SAFETY: NSObjectProtocol has no extra requirements.
    unsafe impl NSObjectProtocol for AppDelegate {}

    // SAFETY: Every implemented optional callback matches the protocol's
    // main-thread contract.
    unsafe impl NSApplicationDelegate for AppDelegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _notification: &NSNotification) {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let app = App::new(mtm);
            app.start();
            *self.ivars().app.borrow_mut() = Some(app);
        }

        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn should_terminate_after_last_window_closed(&self, _sender: &NSApplication) -> bool {
            false
        }

        #[unsafe(method(applicationSupportsSecureRestorableState:))]
        fn supports_secure_restorable_state(&self, _app: &NSApplication) -> bool {
            true
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn will_terminate(&self, _notification: &NSNotification) {
            // The serialized writer commits transactionally. Dropping the
            // application graph here does not clear the clipboard or history.
            *self.ivars().app.borrow_mut() = None;
        }
    }
);

impl AppDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(AppDelegateIvars {
            app: RefCell::new(None),
        });
        unsafe { msg_send![super(this), init] }
    }
}

fn main() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let delegate = AppDelegate::new(mtm);
    let protocol: &ProtocolObject<dyn NSApplicationDelegate> = ProtocolObject::from_ref(&*delegate);
    app.setDelegate(Some(protocol));
    // Keeping the delegate on this stack frame also keeps the Optional target
    // alive for the whole run loop.
    let _keep_alive = &delegate;
    app.run();
}
