//! Objective-C target/action receiver shared by menus, buttons, and the
//! table's double-click action.

use std::rc::Weak;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, DefinedClass, MainThreadOnly};
use objc2_app_kit::NSWindowDelegate;
use objc2_foundation::{MainThreadMarker, NSNotification, NSObject, NSObjectProtocol, NSString};

use crate::app::App;

pub struct ActionsIvars {
    app: Weak<App>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and all selectors are
    // plain target/action entry points invoked on the main thread.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ActionsIvars]
    pub struct Actions;

    unsafe impl NSObjectProtocol for Actions {}

    // SAFETY: Only the settings window uses this main-thread delegate.
    unsafe impl NSWindowDelegate for Actions {
        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _notification: &NSNotification) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.stop_hotkey_recording();
            }
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.settings_will_close();
            }
        }
    }

    impl Actions {
        #[unsafe(method(chooseCommand:))]
        fn choose_command(&self, sender: &objc2_app_kit::NSMenuItem) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.choose_command(sender.tag() as usize);
            }
        }

        #[unsafe(method(pauseFive:))]
        fn pause_five(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.pause_minutes(5);
            }
        }

        #[unsafe(method(pauseFifteen:))]
        fn pause_fifteen(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.pause_minutes(15);
            }
        }

        #[unsafe(method(pauseHour:))]
        fn pause_hour(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.pause_minutes(60);
            }
        }

        #[unsafe(method(skipNext:))]
        fn skip_next(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.toggle_skip_next();
            }
        }

        #[unsafe(method(clearHour:))]
        fn clear_hour(&self, _sender: Option<&AnyObject>) {
            self.show_window_after_menu(App::clear_hour);
        }

        #[unsafe(method(clearToday:))]
        fn clear_today(&self, _sender: Option<&AnyObject>) {
            self.show_window_after_menu(App::clear_today);
        }

        #[unsafe(method(performClose:))]
        fn perform_close(&self, sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.close_key_window(sender);
            }
        }

        #[unsafe(method(openHistory:))]
        fn open_history(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.open_panel();
            }
        }

        #[unsafe(method(togglePanel:))]
        fn toggle_panel(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.toggle_panel();
            }
        }

        #[unsafe(method(pauseResume:))]
        fn pause_resume(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.pause_resume();
            }
        }

        #[unsafe(method(clearHistory:))]
        fn clear_history(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.request_clear_history();
            }
        }

        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&AnyObject>) {
            self.show_window_after_menu(App::show_settings);
        }

        #[unsafe(method(openAboutRepository:))]
        fn open_about_repository(&self, _sender: Option<&AnyObject>) {
            let url = objc2_foundation::NSURL::URLWithString(objc2_foundation::ns_string!(
                "https://github.com/UnsplashZ/Clipmini"
            ))
            .expect("valid Clipmini repository URL");
            objc2_app_kit::NSWorkspace::sharedWorkspace().openURL(&url);
        }

        #[unsafe(method(quitApp:))]
        fn quit_app(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.quit();
            }
        }

        #[unsafe(method(pasteSelected:))]
        fn paste_selected(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.paste_selected(false);
            }
        }

        #[unsafe(method(textOnlySelected:))]
        fn text_only_selected(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.paste_selected(true);
            }
        }

        #[unsafe(method(copySelected:))]
        fn copy_selected(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.copy_selected();
            }
        }

        #[unsafe(method(undoDelete:))]
        fn undo_delete(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.undo_delete();
            }
        }

        #[unsafe(method(deleteSelected:))]
        fn delete_selected(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.delete_selected();
            }
        }

        #[unsafe(method(enableRecording:))]
        fn enable_recording(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.enable_recording();
            }
        }

        #[unsafe(method(openAccessibilitySettings:))]
        fn open_accessibility_settings(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.open_system_settings(crate::macos::system::open_accessibility_settings);
            }
        }

        #[unsafe(method(onboardingLater:))]
        fn onboarding_later(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.dismiss_onboarding();
            }
        }

        #[unsafe(method(addExclusion:))]
        fn add_exclusion(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.add_exclusion();
            }
        }

        #[unsafe(method(removeExclusion:))]
        fn remove_exclusion(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.remove_exclusion();
            }
        }

        #[unsafe(method(applyHistorySettings:))]
        fn apply_history_settings(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.apply_history_settings();
            }
        }

        #[unsafe(method(applyExcludedFileTypes:))]
        fn apply_excluded_file_types(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.apply_excluded_file_types();
            }
        }

        #[unsafe(method(retryStorage:))]
        fn retry_storage(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.retry_storage();
            }
        }

        #[unsafe(method(clearFromSettings:))]
        fn clear_from_settings(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.request_clear_history();
            }
        }

        #[unsafe(method(ocrSelected:))]
        fn ocr_selected(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.ocr_selected();
            }
        }

        #[unsafe(method(copyOcrText:))]
        fn copy_ocr_text(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.copy_ocr_text();
            }
        }

        #[unsafe(method(pasteOcrText:))]
        fn paste_ocr_text(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.paste_ocr_text();
            }
        }

        #[unsafe(method(closeOcr:))]
        fn close_ocr(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.close_ocr_window(true);
            }
        }

        #[unsafe(method(recordHotkey:))]
        fn record_hotkey(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.toggle_hotkey_recording(crate::config::Shortcut::Panel);
            }
        }

        #[unsafe(method(recordPlainPasteHotkey:))]
        fn record_plain_paste_hotkey(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.toggle_hotkey_recording(crate::config::Shortcut::PlainPaste);
            }
        }

        #[unsafe(method(clearPlainPasteHotkey:))]
        fn clear_plain_paste_hotkey(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.clear_shortcut(crate::config::Shortcut::PlainPaste);
            }
        }

        #[unsafe(method(toggleHidePreviews:))]
        fn toggle_hide_previews(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.toggle_hide_previews();
            }
        }

        #[unsafe(method(reviewError:))]
        fn review_error(&self, _sender: Option<&AnyObject>) {
            self.show_window_after_menu(App::review_error);
        }

        #[unsafe(method(recordPauseHotkey:))]
        fn record_pause_hotkey(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.toggle_hotkey_recording(crate::config::Shortcut::Pause);
            }
        }

        #[unsafe(method(clearHotkey:))]
        fn clear_hotkey(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.clear_shortcut(crate::config::Shortcut::Panel);
            }
        }

        #[unsafe(method(clearPauseHotkey:))]
        fn clear_pause_hotkey(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.clear_shortcut(crate::config::Shortcut::Pause);
            }
        }

        #[unsafe(method(slidePanelScale:))]
        fn slide_panel_scale(&self, sender: &objc2_app_kit::NSSlider) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.change_panel_scale(sender.integerValue());
            }
        }

        #[unsafe(method(chooseVisibleRows:))]
        fn choose_visible_rows(&self, sender: &objc2_app_kit::NSPopUpButton) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.change_visible_rows(sender.selectedTag() as usize);
            }
        }

        #[unsafe(method(choosePanelScale:))]
        fn choose_panel_scale(&self, sender: &objc2_app_kit::NSPopUpButton) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.change_panel_scale(sender.selectedTag());
            }
        }

        #[unsafe(method(chooseFontFamily:))]
        fn choose_font_family(&self, sender: &objc2_app_kit::NSPopUpButton) {
            let family = sender
                .selectedItem()
                .and_then(|item| item.representedObject())
                .and_then(|value| value.downcast::<NSString>().ok())
                .map(|value| value.to_string());
            if let Some(app) = self.ivars().app.upgrade() {
                app.change_font_family(family);
            }
        }

        #[unsafe(method(toggleLoginItem:))]
        fn toggle_login_item(&self, sender: Option<&AnyObject>) {
            let enabled = sender
                .and_then(|sender| sender.downcast_ref::<objc2_app_kit::NSButton>())
                .map(|button| button.state() == objc2_app_kit::NSControlStateValueOn)
                .unwrap_or(false);
            if let Some(app) = self.ivars().app.upgrade() {
                app.set_login_item(enabled);
            }
        }

        #[unsafe(method(toggleAutoCheckUpdates:))]
        fn toggle_auto_check_updates(&self, sender: &objc2_app_kit::NSButton) {
            if let Some(app) = self.ivars().app.upgrade() {
                let enabled = sender.state() == objc2_app_kit::NSControlStateValueOn;
                app.set_auto_check_updates(enabled);
            }
        }

        #[unsafe(method(openLoginItemsSettings:))]
        fn open_login_items_settings(&self, _sender: Option<&AnyObject>) {
            if let Some(app) = self.ivars().app.upgrade() {
                app.open_system_settings(crate::macos::login::open_settings);
            }
        }
    }
);

impl Actions {
    pub(super) fn app(&self) -> Weak<App> {
        self.ivars().app.clone()
    }

    fn show_window_after_menu(&self, show_window: fn(&App)) {
        // Present after the status menu finishes tracking and relinquishes focus.
        let app = self.ivars().app.clone();
        let show = block2::RcBlock::new(move || {
            if let Some(app) = app.upgrade() {
                show_window(&app);
            }
        });
        // SAFETY: The main run loop copies the block and invokes it on
        // the same main thread that owns the weak application reference.
        unsafe { objc2_foundation::NSRunLoop::mainRunLoop().performBlock(&show) };
    }

    pub fn new(mtm: MainThreadMarker, app: Weak<App>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ActionsIvars { app });
        unsafe { msg_send![super(this), init] }
    }
}
