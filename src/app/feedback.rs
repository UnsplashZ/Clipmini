use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Recovery {
    Storage,
    Save,
    History,
    HistorySettings,
    Prune,
    Undo,
    Clear,
    Paste,
    Clipboard,
    CheckUpdate,
    Update,
}

impl App {
    pub(super) fn show_storage_error(&self) {
        let strings = self.ui.strings;
        let message = self
            .storage_failure
            .get()
            .map(|failure| strings.storage_failure(failure));
        self.show_error(
            Recovery::Storage,
            message.as_deref().unwrap_or(strings.storage_unavailable()),
        );
    }

    pub(super) fn show_error(&self, recovery: Recovery, message: &str) {
        // Keep one message per action. A repeated failure must not hide other actions.
        let mut errors = self.errors.borrow_mut();
        errors.retain(|(action, _)| *action != recovery);
        errors.push((recovery, message.to_owned()));
        drop(errors);
        self.transient.take();
        self.feedback_until.set(None);
        self.ui.menu.clear_feedback();
        self.ui.menu.set_error(Some(message));
        self.refresh_status();
    }

    pub(super) fn has_error(&self, recovery: Recovery) -> bool {
        self.errors
            .borrow()
            .iter()
            .any(|(action, _)| *action == recovery)
    }

    pub(super) fn resolve_error(&self, recovery: Recovery) {
        let mut errors = self.errors.borrow_mut();
        let Some(index) = errors.iter().position(|(action, _)| *action == recovery) else {
            return;
        };
        errors.remove(index);
        self.ui
            .menu
            .set_error(errors.last().map(|(_, message)| message.as_str()));
        drop(errors);
        self.refresh_status();
    }

    pub(crate) fn update_failed(&self, message: &str) {
        self.show_error(Recovery::Update, message);
    }

    pub(crate) fn update_prepared(&self) {
        self.resolve_error(Recovery::Update);
    }

    pub fn review_error(&self) {
        let Some((action, message)) = self.errors.borrow().last().cloned() else {
            return;
        };
        let strings = self.ui.strings;
        let retry_storage = action == Recovery::Storage && self.storage_failure.get().is_some();
        let title = match action {
            Recovery::Storage if retry_storage => strings.retry_storage(),
            Recovery::Storage | Recovery::Save | Recovery::HistorySettings => {
                strings.t("打开历史设置", "History Settings")
            }
            Recovery::Prune => strings.t("重试清理", "Retry Cleanup"),
            Recovery::Clear => strings.t("重新确认清空…", "Review Clear History…"),
            Recovery::History | Recovery::Paste | Recovery::Undo => {
                strings.t("打开历史", "Open History")
            }
            Recovery::Clipboard => strings.t("打开系统设置", "System Settings"),
            Recovery::CheckUpdate | Recovery::Update => strings.t("打开更新", "Show Updates"),
        };
        let alert = NSAlert::new(self.mtm);
        alert.setMessageText(&NSString::from_str(&message));
        alert.addButtonWithTitle(&NSString::from_str(title));
        alert.addButtonWithTitle(&NSString::from_str(strings.t("关闭提示", "Dismiss")));
        let response = self.run_alert(&alert);
        if response != NSAlertFirstButtonReturn && response != NSAlertSecondButtonReturn {
            return;
        }
        // The modal loop can deliver a different failure or a successful retry.
        if !self
            .errors
            .borrow()
            .iter()
            .any(|(key, text)| *key == action && text == &message)
        {
            return;
        }
        self.resolve_error(action);
        if response == NSAlertSecondButtonReturn {
            return;
        }
        match action {
            Recovery::Storage if retry_storage => self.retry_storage(),
            Recovery::Prune => {
                self.submit_history(HistoryAction::Prune);
            }
            Recovery::Clear => self.request_clear_history(),
            Recovery::History | Recovery::Paste | Recovery::Undo => {
                self.refresh_history();
                self.open_panel();
            }
            Recovery::Clipboard => self.open_system_settings(system::open_clipboard_settings),
            Recovery::CheckUpdate | Recovery::Update => {
                self.show_settings();
                if let Some(window) = self.ui.settings.borrow().as_ref() {
                    window.select_about_tab();
                }
            }
            Recovery::Storage | Recovery::Save | Recovery::HistorySettings => {
                self.show_settings();
                if let Some(window) = self.ui.settings.borrow().as_ref() {
                    window.select_history_tab();
                }
            }
        }
    }
}
