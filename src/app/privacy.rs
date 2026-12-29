use super::filters::start_of_day;
use super::*;
use objc2_foundation::{NSDate, NSDateFormatter, NSDateFormatterStyle};

impl App {
    pub fn pause_minutes(&self, minutes: u64) {
        self.set_pause(
            true,
            Some(clipmini::now_millis() + Duration::from_secs(minutes * 60).as_millis() as i64),
        );
    }

    pub fn toggle_skip_next(&self) {
        let mut coord = self.runtime.coord.lock();
        let armed = coord.skip_once.is_none();
        if armed {
            if let Some(count) = pasteboard::change_count(&self.runtime.board()) {
                coord.reset_baseline(Some(count));
            }
        }
        coord.skip_once = armed.then(|| self.ui_tx.clone());
        drop(coord);
        self.refresh_pause_menu();
        self.show_feedback(
            FeedbackKind::Success,
            if armed {
                self.ui
                    .strings
                    .t("将跳过下次复制", "Skipping the next copy")
            } else {
                self.ui.strings.t("已取消跳过", "Skip canceled")
            },
        );
    }

    pub(super) fn refresh_pause_menu(&self) {
        let skip = self.runtime.coord.lock().skip_once.is_some();
        let paused = self.runtime.paused.load(Ordering::SeqCst);
        let time = self.pause_until.get().map(|until| {
            NSDateFormatter::localizedStringFromDate_dateStyle_timeStyle(
                &NSDate::dateWithTimeIntervalSince1970(until as f64 / 1000.),
                NSDateFormatterStyle::NoStyle,
                NSDateFormatterStyle::ShortStyle,
            )
            .to_string()
        });
        self.ui
            .menu
            .set_status_indicator(paused, skip, self.sequence.borrow().is_some());
        self.ui
            .menu
            .set_pause_state(paused, time.as_deref(), skip, self.ui.strings);
        self.pause_status.replace(paused.then(|| match time {
            Some(time) => format!("{} {time}", self.ui.strings.t("暂停至", "Paused until")),
            None => self.ui.strings.paused().into(),
        }));
    }

    pub fn clear_hour(&self) {
        let now = clipmini::now_millis();
        self.confirm_range(now - Duration::from_secs(60 * 60).as_millis() as i64, now);
    }

    pub fn clear_today(&self) {
        let now = clipmini::now_millis();
        self.confirm_range(start_of_day(now), now);
    }

    fn confirm_range(&self, start: i64, end: i64) {
        if self.clear_pending.get() || !self.runtime.storage_ready.load(Ordering::SeqCst) {
            self.request_cached_summaries();
            self.show_feedback(
                FeedbackKind::Warning,
                self.ui.strings.t(
                    "正在更新历史，请稍后重试",
                    "Updating history. Try again shortly",
                ),
            );
            return;
        }
        let strings = self.ui.strings;
        let Some(history) = self.runtime.history() else {
            self.show_feedback(
                FeedbackKind::Warning,
                strings.t(
                    "无法读取该时间段的记录，请重试",
                    "Couldn't read entries in this range. Try again.",
                ),
            );
            return;
        };
        let token = self.range_confirm_token.get().wrapping_add(1);
        self.range_confirm_token.set(token);
        let runtime = Arc::clone(&self.runtime);
        let spawn = thread::Builder::new()
            .name("clipmini-range-check".into())
            .spawn(move || {
                let ids = history
                    .cleanup_candidates_between(start, end)
                    .ok()
                    .map(|candidates| candidates.into_iter().map(|c| c.id).collect::<Vec<_>>());
                on_main(&runtime, move |app| {
                    app.present_range_confirm(token, start, end, ids.as_deref());
                });
            });
        if spawn.is_err() {
            self.show_feedback(
                FeedbackKind::Warning,
                strings.t(
                    "无法读取该时间段的记录，请重试",
                    "Couldn't read entries in this range. Try again.",
                ),
            );
        }
    }

    fn present_range_confirm(
        &self,
        token: u64,
        start: i64,
        end: i64,
        ids: Option<&[i64]>,
    ) {
        if token != self.range_confirm_token.get()
            || self.clear_pending.get()
            || !self.runtime.storage_ready.load(Ordering::SeqCst)
            || self.runtime.locked.load(Ordering::SeqCst)
            || !self.runtime.session_active.load(Ordering::SeqCst)
        {
            return;
        }
        let strings = self.ui.strings;
        let Some(ids) = ids else {
            self.show_feedback(
                FeedbackKind::Warning,
                strings.t(
                    "无法读取该时间段的记录，请重试",
                    "Couldn't read entries in this range. Try again.",
                ),
            );
            return;
        };
        if ids.is_empty() {
            self.show_feedback(
                FeedbackKind::Warning,
                strings.t("这段时间没有记录", "No entries in this time range"),
            );
            return;
        }
        let format = |millis: i64| {
            NSDateFormatter::localizedStringFromDate_dateStyle_timeStyle(
                &NSDate::dateWithTimeIntervalSince1970(millis as f64 / 1000.),
                NSDateFormatterStyle::ShortStyle,
                NSDateFormatterStyle::MediumStyle,
            )
        };
        let alert = NSAlert::new(self.mtm);
        let title = if strings.zh() {
            format!("删除这 {} 条记录？", ids.len())
        } else if ids.len() == 1 {
            "Delete this entry?".to_owned()
        } else {
            format!("Delete {} entries?", ids.len())
        };
        alert.setMessageText(&NSString::from_str(&title));
        alert.setInformativeText(&NSString::from_str(&format!(
            "{} – {}\n{}",
            format(start),
            format(end),
            strings.t("删除后无法恢复。", "This cannot be undone.")
        )));
        alert.addButtonWithTitle(&NSString::from_str(strings.cancel()));
        alert
            .addButtonWithTitle(&NSString::from_str(strings.t("删除", "Delete")))
            .setHasDestructiveAction(true);
        if self.run_alert(&alert) == NSAlertSecondButtonReturn
            && self.submit_history(HistoryAction::DeleteRange {
                ids: ids.to_vec(),
                start,
                end,
            })
        {
            self.runtime.cancel_paste_tasks();
        }
    }
}
