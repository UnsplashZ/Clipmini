use super::*;

impl Runtime {
    pub fn discard_undo(&self) {
        self.undo_generation.fetch_add(1, Ordering::SeqCst);
        if let Some(history) = self.history.get() {
            history.discard_undo();
            if history.needs_wal_truncate() {
                if let Some(writer) = self.writer.get() {
                    let _ = writer.send(WriterMsg::TruncateWal);
                }
            }
        }
    }

    pub(super) fn undo_current(&self, generation: u64) -> bool {
        self.undo_generation.load(Ordering::SeqCst) == generation
            && self.session_active.load(Ordering::SeqCst)
            && !self.locked.load(Ordering::SeqCst)
    }
}

impl App {
    pub(super) fn set_undo(&self, entry: Option<(i64, u64)>) {
        if self.undo.replace(entry) != entry {
            self.ui.menu.set_undo_available(entry.is_some());
            if let Some(panel) = self.ui.panel.borrow().clone() {
                panel.set_undo_available(entry.is_some());
            }
        }
    }

    pub(super) fn discard_undo(&self) {
        self.runtime.discard_undo();
        self.set_undo(None);
    }

    pub(super) fn offer_undo(&self, id: i64, generation: u64) {
        if self.runtime.undo_current(generation)
            && self
                .runtime
                .history
                .get()
                .is_some_and(|history| history.undo_available())
        {
            self.set_undo(Some((id, generation)));
        }
    }

    pub(super) fn expire_undo(&self) {
        let Some((_, generation)) = self.undo.get() else {
            return;
        };
        if !self.runtime.undo_current(generation)
            || !self
                .runtime
                .history
                .get()
                .is_some_and(|history| history.can_undo())
        {
            self.set_undo(None);
            if let Some(history) = self.runtime.history.get() {
                let _ = history.undo_available();
                if history.needs_wal_truncate() {
                    if let Some(writer) = self.runtime.writer.get() {
                        let _ = writer.send(WriterMsg::TruncateWal);
                    }
                }
            }
        }
    }

    pub fn undo_delete(&self) {
        self.expire_undo();
        let Some((id, generation)) = self.undo.get() else {
            return;
        };
        self.set_undo(None);
        if !self.runtime.writer.get().is_some_and(|writer| {
            writer
                .send(WriterMsg::UndoDelete { id, generation })
                .is_ok()
        }) {
            self.discard_undo();
            self.show_storage_error();
        }
    }

    pub(super) fn finish_undo(&self, id: i64, generation: u64, result: Result<bool, ()>) {
        let strings = self.ui.strings;
        match result {
            Ok(true) => {
                self.resolve_error(Recovery::Undo);
                if self.panel_visible() && !self.clear_pending.get() {
                    self.restored_ids.borrow_mut().insert(id);
                }
                self.refresh_history();
                self.show_feedback(
                    FeedbackKind::Success,
                    strings.t("已撤销删除", "Deletion undone"),
                );
            }
            Ok(false) => self.show_feedback(
                FeedbackKind::Warning,
                strings.t(
                    "撤销已过期或超出保留限制",
                    "Undo expired or exceeds retention limits",
                ),
            ),
            Err(()) => {
                self.offer_undo(id, generation);
                self.show_error(
                    Recovery::Undo,
                    strings.t("撤销删除失败", "Could not undo deletion"),
                );
            }
        }
    }

    // Only reinsert explicitly restored IDs. Captures made while the panel was
    // open must not shift the numbered shortcuts until the next open.
    pub(super) fn reconcile_restored_ids(&self) {
        let ids = self.restored_ids.take();
        if ids.is_empty() || !self.panel_visible() {
            return;
        }
        let mut fixed = self.fixed_history.borrow_mut();
        let mut fixed_sources = self.fixed_sources.borrow_mut();
        let mut bound = self.fixed_bound.get();
        for row in self
            .snapshot
            .borrow()
            .iter()
            .filter(|row| ids.contains(&row.id))
        {
            let position = fixed.partition_point(|existing| existing.id > row.id);
            if fixed.get(position).is_none_or(|entry| entry.id != row.id) {
                fixed.insert(position, row.clone());
            }
            if bound.is_some_and(|max_id| row.id > max_id) {
                bound = Some(row.id);
            }
            if let Some(bundle) = &row.source_app {
                if !fixed_sources.contains(bundle) {
                    fixed_sources.push(bundle.clone());
                }
            }
        }
        drop(fixed);
        drop(fixed_sources);
        self.fixed_bound.set(bound);
        self.runtime.search_version.fetch_add(1, Ordering::SeqCst);
        if self.search_active.get() {
            self.resubmit_search();
        } else {
            self.queue_search_view(PendingSearchView::History);
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(crate) fn check_undo(mtm: MainThreadMarker) {
        let path = std::env::temp_dir().join(format!("clipmini-undo-{}.db", std::process::id()));
        let history = Arc::new(History::open(&path, [1; 32]).unwrap());
        let board = NSPasteboard::pasteboardWithUniqueName();
        let app = App::new_with(
            mtm,
            Settings::default(),
            ClipboardAccess::AlwaysDeny,
            Some(history.clone()),
            Some(board),
        );
        let save = |text: &str| {
            let capture = Capture {
                created_at: clipmini::now_millis(),
                source_app: None,
                mode: clipmini::SaveMode::TextOnly,
                representations: vec![clipmini::Representation {
                    uti: clipmini::UTI_UTF8_PLAIN_TEXT.into(),
                    data: text.as_bytes().to_vec(),
                }],
            };
            history
                .save(capture, &Retention::default(), 0, &app.runtime.epoch)
                .unwrap()
                .unwrap()
        };
        let first = save("first");
        let second = save("second");
        let third = save("third");
        assert!(database_file_bytes(&path).unwrap() > history.usage().unwrap().1);
        let original = history.summaries(3, 0).unwrap();
        app.snapshot.replace(original.clone());
        app.snapshot_ready.set(true);
        app.snapshot_dirty.set(false);
        app.freeze_open_history();
        let panel = app.panel();
        panel.set_rows(app.row_models());
        panel.window.orderFront(None);
        let wait_for = |done: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !done() {
                let timeout = Duration::from_secs(3).saturating_sub(start.elapsed());
                let event = app.ui_rx.borrow().recv_timeout(timeout).unwrap();
                app.handle_ui_event(event);
            }
        };
        panel.select_index(1);
        app.delete_selected();
        wait_for(&|| app.undo.get().is_some());
        assert_eq!(history.existing_ids().unwrap(), [third, first]);
        assert_eq!(panel.row_count(), 2);
        let newer = save("newer");
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER reject_undo BEFORE INSERT ON entries
            BEGIN SELECT RAISE(ABORT, 'reject restore'); END;",
            )
            .unwrap();
        panel.click_undo();
        wait_for(&|| app.has_error(Recovery::Undo));
        assert!(app.undo.get().is_some());
        connection
            .execute_batch("DROP TRIGGER reject_undo;")
            .unwrap();
        drop(connection);
        panel.click_undo();
        wait_for(&|| panel.row_count() == 3);
        assert_eq!(
            history.existing_ids().unwrap(),
            [newer, third, second, first]
        );
        assert!(!app.has_error(Recovery::Undo));
        assert_eq!(*app.fixed_history.borrow(), original);
        assert!(!history.undo_available());
        panel.select_index(0);
        app.delete_selected();
        wait_for(&|| app.undo.get().is_some());
        app.runtime.discard_undo();
        app.expire_undo();
        assert!(app.undo.get().is_none());
        assert!(!history.undo_available());
        panel.select_index(0);
        app.delete_selected();
        wait_for(&|| app.undo.get().is_some());
        panel.window.orderOut(None);
        thread::sleep(Duration::from_millis(5050));
        app.tick();
        assert!(app.undo.get().is_none());
        assert!(!history.undo_available());
        app.undo_delete();
        app.runtime.stop_writer();
        assert!(!history.needs_wal_truncate());
        assert_eq!(history.existing_ids().unwrap(), [newer, first]);
        drop(app);
        drop(history);
        std::fs::remove_file(path).unwrap();
    }
}
