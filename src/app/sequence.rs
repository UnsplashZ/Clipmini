use super::commands::{Command, Menu};
use super::*;
use objc2_app_kit::NSEvent;

const WINDOW_CHECK_INTERVAL: Duration = Duration::from_millis(250);

pub(super) struct Sequence {
    pub(super) ids: Vec<i64>,
    entries: HashMap<i64, EntrySummary>,
    item: usize,
    target: TargetSnapshot,
    expected_count: i64,
    sending: Option<u64>,
    copied_current: bool,
    last_window_check: Instant,
}

fn item_snippet(row: &EntrySummary) -> String {
    if row.mode == clipmini::SaveMode::TableText {
        if let Some(table) = clipmini::table::Table::parse(&row.summary) {
            let cells = (0..table.cols().min(3))
                .map(|col| table.cell(&row.summary, 0, col))
                .collect::<Vec<_>>();
            return snippet(&cells.join(" · "));
        }
    }
    snippet(&row.summary)
}

fn snippet(summary: &str) -> String {
    let single_line = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    match single_line.char_indices().nth(36) {
        Some((end, _)) => format!("{}…", &single_line[..end]),
        None => single_line,
    }
}

impl Sequence {
    pub(super) fn matching_ids(&self, pred: impl Fn(&EntrySummary) -> bool) -> Vec<i64> {
        self.entries
            .values()
            .filter(|entry| pred(entry))
            .map(|entry| entry.id)
            .collect()
    }

    fn copied(&mut self, count: i64) {
        self.expected_count = count;
        self.copied_current = true;
    }

    fn can_copy_next(&self) -> bool {
        self.copied_current && self.item + 1 < self.ids.len()
    }

    fn prepare_send(&mut self, next: bool) -> Option<(i64, bool)> {
        if self.sending.is_some() || (next && !self.can_copy_next()) {
            return None;
        }
        let force_copy = self.copied_current;
        if next {
            self.advance(true);
        }
        Some((self.ids[self.item], force_copy))
    }

    fn advance(&mut self, forward: bool) -> bool {
        self.copied_current = false;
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
            self.show_feedback(
                FeedbackKind::Warning,
                self.ui.strings.t(
                    "请在要粘贴的窗口中打开历史",
                    "Open history where you want to paste",
                ),
            );
            return;
        };
        let Some(expected_count) = pasteboard::change_count(&self.runtime.board()) else {
            self.handle_paste_outcome(PasteOutcome::Failed);
            return;
        };
        let selected_entries = self.commands.selected_entries.borrow();
        let fixed_history = self.fixed_history.borrow();
        let search_results = self.search_results.borrow();
        let mut entries = HashMap::new();
        for &id in &ids {
            if let Some(summary) = selected_entries
                .get(&id)
                .or_else(|| fixed_history.iter().find(|row| row.id == id))
                .or_else(|| {
                    search_results
                        .as_deref()
                        .and_then(|rows| rows.iter().find(|row| row.summary.id == id))
                        .map(|row| &row.summary)
                })
            {
                entries.insert(id, summary.clone());
            }
        }
        drop(selected_entries);
        drop(fixed_history);
        drop(search_results);
        self.sequence.replace(Some(Sequence {
            ids,
            entries,
            item: 0,
            target,
            expected_count,
            sending: None,
            copied_current: false,
            last_window_check: Instant::now(),
        }));
        self.refresh_pause_menu();
        self.send_sequence_step(true, false);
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
                drop(slot);
                self.stop_sequence();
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
        drop(slot);
        self.stop_sequence();
        self.show_feedback(
            FeedbackKind::Warning,
            self.ui
                .strings
                .t("逐项粘贴已停止", "Sequential paste stopped"),
        );
    }

    pub(super) fn present_sequence(&self) -> bool {
        if self.sequence.borrow().is_none() {
            return false;
        }
        if self.ticking.get()
            || self.is_modal_or_tracking()
            || self.commands.pending.borrow().is_some()
        {
            self.commands.pending.replace(Some(Presentation::Sequence));
            return true;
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
        let label = |action: &str, item: usize| {
            let mut label = format!("{action}  {} / {}", item + 1, sequence.ids.len());
            if self.previews_hidden() {
                return label;
            }
            let history = self.fixed_history.borrow();
            if let Some(row) = sequence
                .entries
                .get(&sequence.ids[item])
                .or_else(|| history.iter().find(|row| row.id == sequence.ids[item]))
            {
                let preview = item_snippet(row);
                label.push_str(" — ");
                if preview.is_empty() {
                    label.push_str(&strings.mode_label(row.mode, row.kind));
                } else {
                    label.push_str(&preview);
                }
            }
            label
        };
        let mut menu = Menu::new(self);
        if sequence.can_copy_next() {
            menu.add(
                &label(strings.t("复制下一项", "Copy Next"), sequence.item + 1),
                Command::CopyNext,
                true,
                false,
            );
        }
        let current = if sequence.copied_current {
            strings.t("再次复制", "Copy Again")
        } else {
            strings.t("粘贴当前项", "Paste Current Entry")
        };
        menu.add(
            &label(current, sequence.item),
            Command::Current,
            true,
            false,
        );
        menu.add(
            strings.t("返回上一项", "Previous Entry"),
            Command::Back,
            sequence.item > 0,
            false,
        );
        menu.add(
            strings.t("跳过此项", "Skip This Entry"),
            Command::Skip,
            true,
            false,
        );
        menu.separator();
        menu.add(
            strings.t("停止逐项粘贴", "Stop Sequential Paste"),
            Command::Stop,
            true,
            false,
        );
        drop(slot);
        menu.show(NSEvent::mouseLocation(), None);
        true
    }

    pub(super) fn send_sequence_item(&self, next: bool) {
        self.send_sequence_step(false, next);
    }

    fn send_sequence_step(&self, from_panel: bool, next: bool) {
        let mut slot = self.sequence.borrow_mut();
        let Some(sequence) = slot.as_mut() else {
            return;
        };
        let Some((id, force_copy)) = sequence.prepare_send(next) else {
            return;
        };
        let count = sequence.expected_count;
        let target = sequence.target.clone();
        drop(slot);
        let ready = self.validate_sequence_inputs(count).and_then(|()| {
            if from_panel {
                Ok(())
            } else {
                paste::validate_sequence_target(&target)
            }
        });
        if let Err(outcome) = ready {
            self.stop_sequence();
            self.handle_paste_outcome(outcome);
            return;
        }
        let Some(serial) = self.dispatch_paste(
            PasteSource::Sequence(id),
            false,
            force_copy,
            Some(target),
            count,
        ) else {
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
            PasteOutcome::CopiedForManualPaste(count) => sequence.copied(count),
            _ => {
                drop(slot);
                self.stop_sequence();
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
            drop(slot);
            self.stop_sequence();
            self.show_feedback(
                FeedbackKind::Success,
                strings.t("逐项粘贴已结束", "Sequential paste finished"),
            );
            return;
        }
        let item = sequence.item + 1;
        let total = sequence.ids.len();
        drop(slot);
        let binding = self.bindings[Shortcut::Panel as usize]
            .key
            .get()
            .as_ref()
            .map_or_else(
                || {
                    strings
                        .t("从菜单栏打开历史", "Open History from the menu bar")
                        .to_owned()
                },
                hotkey::display,
            );
        self.show_feedback(
            FeedbackKind::Success,
            &format!(
                "{}  {item} / {total} · {binding}",
                strings.t("逐项粘贴", "Sequential Paste"),
            ),
        );
    }

    pub(super) fn stop_sequence(&self) {
        let Some(sequence) = self.sequence.take() else {
            return;
        };
        if matches!(
            *self.commands.pending.borrow(),
            Some(Presentation::Sequence)
        ) {
            self.commands.pending.take();
        }
        if !self.panel_visible() {
            self.fixed_history.take();
        }
        self.refresh_pause_menu();
        if sequence.sending == Some(self.runtime.paste_serial.load(Ordering::SeqCst)) {
            self.runtime.cancel_paste_tasks();
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    pub(in crate::app) fn fixture() -> Sequence {
        Sequence {
            ids: vec![8, 2, 6],
            entries: HashMap::new(),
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
            copied_current: false,
            last_window_check: Instant::now(),
        }
    }

    #[test]
    fn manual_copy_advances_once_and_recopies_without_skipping() {
        let mut sequence = fixture();
        assert_eq!(sequence.prepare_send(false), Some((8, false)));
        assert_eq!(sequence.prepare_send(true), None);
        sequence.copied(8);
        assert_eq!(sequence.prepare_send(false), Some((8, true)));
        sequence.copied(9);
        assert_eq!(sequence.item, 0);
        assert_eq!(sequence.expected_count, 9);
        assert_eq!(sequence.prepare_send(true), Some((2, true)));
        assert_eq!(sequence.prepare_send(true), None);
        sequence.copied(10);
        sequence.sending = Some(4);
        assert_eq!(sequence.prepare_send(true), None);
        sequence.sending = None;
        assert_eq!(sequence.prepare_send(true), Some((6, true)));
        sequence.copied(11);
        assert_eq!(sequence.prepare_send(true), None);
        assert_eq!(sequence.prepare_send(false), Some((6, true)));
        assert!(sequence.advance(false));
        assert!(!sequence.copied_current);
    }

    #[test]
    fn popup_snippet_is_single_line_and_bounded() {
        assert_eq!(snippet("  甲\t乙\r\n c "), "甲 乙 c");
        assert_eq!(snippet(&"界".repeat(37)), format!("{}…", "界".repeat(36)));
    }

    #[test]
    fn sequential_paste_preserves_selection_order() {
        let mut sequence = fixture();
        assert!(sequence.advance(true));
        assert_eq!(sequence.ids[sequence.item], 2);
        assert!(sequence.advance(false));
        assert_eq!(sequence.ids[sequence.item], 8);
        assert!(sequence.advance(true));
        assert!(sequence.advance(true));
        assert!(!sequence.advance(true));
    }
}
