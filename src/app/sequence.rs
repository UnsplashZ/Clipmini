use super::commands::{Command, Menu};
use super::*;
use objc2_app_kit::NSEvent;

const WINDOW_CHECK_INTERVAL: Duration = Duration::from_millis(250);

pub(super) struct Sequence {
    pub(super) ids: Vec<i64>,
    item: usize,
    target: TargetSnapshot,
    expected_count: i64,
    sending: Option<u64>,
    last_window_check: Instant,
}

impl Sequence {
    fn advance(&mut self, forward: bool) -> bool {
        if forward {
            self.item += 1;
        } else {
            self.item = self.item.saturating_sub(1);
        }
        self.item < self.ids.len()
    }
}

impl App {
    pub fn start_sequence(&self) {
        let Some(ids) = self
            .commands
            .selection
            .borrow()
            .clone()
            .filter(|ids| ids.len() >= 2)
        else {
            return;
        };
        let Some(target) = self
            .current_target()
            .filter(|target| target.window_id.is_some())
        else {
            self.show_toast(self.ui.strings.t(
                "请从要填写的窗口打开历史",
                "Open history from the destination window",
            ));
            return;
        };
        let Some(expected_count) = pasteboard::change_count(&self.runtime.board()) else {
            self.handle_paste_outcome(PasteOutcome::Failed);
            return;
        };
        self.sequence.replace(Some(Sequence {
            ids,
            item: 0,
            target,
            expected_count,
            sending: None,
            last_window_check: Instant::now(),
        }));
        self.send_sequence_step(true);
    }

    fn validate_sequence_inputs(&self, expected_count: i64) -> Result<(), PasteOutcome> {
        if self.runtime.locked.load(Ordering::SeqCst)
            || !self.runtime.session_active.load(Ordering::SeqCst)
        {
            return Err(PasteOutcome::CancelStale);
        }
        if pasteboard::change_count(&self.runtime.board()) != Some(expected_count) {
            return Err(PasteOutcome::CancelClipboardChanged);
        }
        Ok(())
    }

    pub(super) fn check_sequence(&self) {
        self.check_sequence_state(false);
    }

    fn check_sequence_state(&self, force_window_check: bool) {
        let mut slot = self.sequence.borrow_mut();
        let Some(sequence) = slot.as_mut() else {
            return;
        };
        if let Some(task) = sequence.sending {
            if task != self.runtime.paste_serial.load(Ordering::SeqCst) {
                slot.take();
            }
            return;
        }
        let now = Instant::now();
        let invalid = self
            .validate_sequence_inputs(sequence.expected_count)
            .is_err()
            || if force_window_check
                || now.duration_since(sequence.last_window_check) >= WINDOW_CHECK_INTERVAL
            {
                sequence.last_window_check = now;
                paste::validate_sequence_target(&sequence.target).is_err()
            } else {
                !paste::target_is_frontmost(&sequence.target)
            };
        if !invalid {
            return;
        }
        slot.take();
        drop(slot);
        self.show_toast(
            self.ui
                .strings
                .t("逐项粘贴已停止", "Sequential paste stopped"),
        );
    }

    pub(super) fn present_sequence(&self) -> bool {
        if self.sequence.borrow().is_none() {
            return false;
        }
        self.check_sequence_state(true);
        let slot = self.sequence.borrow();
        let Some(sequence) = slot.as_ref() else {
            return true;
        };
        if sequence.sending.is_some() {
            return true;
        }
        let strings = self.ui.strings;
        let label = format!(
            "{}  {} / {}",
            strings.t("粘贴当前项", "Paste current item"),
            sequence.item + 1,
            sequence.ids.len()
        );
        let mut menu = Menu::new(self);
        menu.add(&label, Command::Next, true, false);
        menu.add(
            strings.t("返回上一项", "Previous item"),
            Command::Back,
            sequence.item > 0,
            false,
        );
        menu.add(
            strings.t("跳过此项", "Skip this item"),
            Command::Skip,
            true,
            false,
        );
        menu.separator();
        menu.add(
            strings.t("退出逐项粘贴", "Stop sequential paste"),
            Command::Stop,
            true,
            false,
        );
        drop(slot);
        menu.show(NSEvent::mouseLocation(), None);
        true
    }

    pub(super) fn send_sequence_item(&self) {
        self.send_sequence_step(false);
    }

    fn send_sequence_step(&self, from_panel: bool) {
        let slot = self.sequence.borrow();
        let Some(sequence) = slot.as_ref().filter(|sequence| sequence.sending.is_none()) else {
            return;
        };
        let count = sequence.expected_count;
        let ready = self.validate_sequence_inputs(count).and_then(|()| {
            if from_panel {
                Ok(())
            } else {
                paste::validate_sequence_target(&sequence.target)
            }
        });
        if let Err(outcome) = ready {
            drop(slot);
            self.stop_sequence();
            self.handle_paste_outcome(outcome);
            return;
        }
        let id = sequence.ids[sequence.item];
        let target = sequence.target.clone();
        drop(slot);
        let Some(serial) =
            self.dispatch_paste(PasteSource::Sequence(id), false, false, Some(target), count)
        else {
            self.stop_sequence();
            return;
        };
        if let Some(sequence) = self.sequence.borrow_mut().as_mut() {
            sequence.sending = Some(serial);
        }
    }

    pub(super) fn sequence_outcome(&self, serial: u64, outcome: PasteOutcome) {
        let mut slot = self.sequence.borrow_mut();
        let Some(sequence) = slot
            .as_mut()
            .filter(|sequence| sequence.sending == Some(serial))
        else {
            return;
        };
        sequence.sending = None;
        sequence.last_window_check = Instant::now();
        match outcome {
            PasteOutcome::AutoPasted(count) => {
                sequence.expected_count = count;
                drop(slot);
                self.advance_sequence(true);
            }
            PasteOutcome::CopiedForManualPaste(count) => sequence.expected_count = count,
            _ => {
                slot.take();
            }
        }
    }

    pub(super) fn move_sequence(&self, forward: bool) {
        self.check_sequence_state(true);
        self.advance_sequence(forward);
    }

    fn advance_sequence(&self, forward: bool) {
        let mut slot = self.sequence.borrow_mut();
        let Some(sequence) = slot.as_mut().filter(|sequence| sequence.sending.is_none()) else {
            return;
        };
        let strings = self.ui.strings;
        if !sequence.advance(forward) {
            slot.take();
            drop(slot);
            self.show_toast(strings.t("逐项粘贴已结束", "End of sequence"));
            return;
        }
        let item = sequence.item + 1;
        let total = sequence.ids.len();
        drop(slot);
        let binding = hotkey::display(&self.bindings[Shortcut::Panel as usize].key.get());
        self.show_toast(&format!(
            "{}  {item} / {total} · {binding}",
            strings.t("逐项粘贴", "Paste in order"),
        ));
    }

    pub(super) fn stop_sequence(&self) {
        let sending = self.sequence.take().and_then(|sequence| sequence.sending);
        if sending == Some(self.runtime.paste_serial.load(Ordering::SeqCst)) {
            self.runtime.cancel_paste_tasks();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sequential_paste_preserves_selection_order() {
        let mut sequence = Sequence {
            ids: vec![8, 2, 6],
            item: 0,
            target: TargetSnapshot {
                pid: 10,
                window_id: Some(3),
                name: None,
                bundle_id: None,
                window_frame: None,
            },
            expected_count: 7,
            sending: None,
            last_window_check: Instant::now(),
        };
        assert!(sequence.advance(true));
        assert_eq!(sequence.ids[sequence.item], 2);
        assert!(sequence.advance(false));
        assert_eq!(sequence.ids[sequence.item], 8);
        assert!(sequence.advance(true));
        assert!(sequence.advance(true));
        assert!(!sequence.advance(true));
    }
}
