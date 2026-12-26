//! Single-use undo shared by the history writer and the UI's expiry timer.

use super::*;
use std::sync::Arc;
use std::time::Instant;

const UNDO_WINDOW: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct UndoState {
    discard_epoch: u64,
    pending: Option<PendingUndo>,
}

struct PendingUndo {
    expires: Instant,
    entry: Arc<DeletedEntry>,
}

#[cfg_attr(test, derive(PartialEq))]
struct DeletedEntry {
    id: i64,
    created_at: i64,
    kind: i64,
    source_app: Option<String>,
    mode: i64,
    summary_header: Vec<u8>,
    encrypted_summary: Vec<u8>,
    size_bytes: i64,
    has_text: i64,
    formats: Vec<StoredFormat>,
}

#[cfg_attr(test, derive(PartialEq))]
struct StoredFormat {
    ord: i64,
    uti: String,
    header: Vec<u8>,
    ciphertext: Vec<u8>,
}

impl DeletedEntry {
    fn read(tx: &Transaction<'_>, id: i64) -> Result<Option<Self>> {
        let entry = tx
            .query_row(
                "SELECT created_at, kind, source_app, mode, summary_header, summary, size_bytes, has_text
                 FROM entries WHERE id = ?1",
                [id],
                |row| {
                    Ok(Self {
                        id,
                        created_at: row.get(0)?,
                        kind: row.get(1)?,
                        source_app: row.get(2)?,
                        mode: row.get(3)?,
                        summary_header: row.get(4)?,
                        encrypted_summary: row.get(5)?,
                        size_bytes: row.get(6)?,
                        has_text: row.get(7)?,
                        formats: Vec::new(),
                    })
                },
            )
            .optional()?;
        let Some(mut entry) = entry else {
            return Ok(None);
        };
        let mut stmt = tx.prepare(
            "SELECT ord, uti, header, data FROM representations WHERE entry_id = ?1 ORDER BY ord",
        )?;
        let formats = stmt.query_map([id], |row| {
            Ok(StoredFormat {
                ord: row.get(0)?,
                uti: row.get(1)?,
                header: row.get(2)?,
                ciphertext: row.get(3)?,
            })
        })?;
        entry.formats = formats.collect::<rusqlite::Result<_>>()?;
        Ok(Some(entry))
    }

    fn insert_entry(&self, tx: &Transaction<'_>) -> Result<()> {
        tx.execute(
            "INSERT INTO entries
                (id, created_at, kind, source_app, mode, summary_header, summary, size_bytes, has_text)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                self.id,
                self.created_at,
                self.kind,
                self.source_app,
                self.mode,
                self.summary_header,
                self.encrypted_summary,
                self.size_bytes,
                self.has_text
            ],
        )?;
        Ok(())
    }

    fn insert_formats(&self, tx: &Transaction<'_>) -> Result<()> {
        let mut stmt = tx.prepare(
            "INSERT INTO representations (entry_id, ord, uti, header, data)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for format in &self.formats {
            stmt.execute(params![
                self.id,
                format.ord,
                format.uti,
                format.header,
                format.ciphertext
            ])?;
        }
        Ok(())
    }
}

impl History {
    fn undo_state(&self) -> MutexGuard<'_, UndoState> {
        let mut state = self.undo.lock().unwrap_or_else(|error| error.into_inner());
        if state
            .pending
            .as_ref()
            .is_some_and(|entry| Instant::now() >= entry.expires)
        {
            state.pending = None;
        }
        state
    }

    /// Also releases expired ciphertext when called by the UI timer.
    pub fn undo_available(&self) -> bool {
        self.undo_state().pending.is_some()
    }

    /// Call on lock and shutdown. A delete already in flight cannot republish its snapshot.
    pub fn discard_undo(&self) {
        let mut state = self.undo_state();
        state.discard_epoch = state.discard_epoch.wrapping_add(1);
        state.pending = None;
    }

    pub(super) fn lock_privacy_writer(&self) -> Result<MutexGuard<'_, Connection>> {
        // Cancel an in-flight restore before waiting for the writer, then invalidate
        // any single deletion that acquired the writer ahead of this cleanup.
        self.discard_undo();
        let writer = self.lock_writer()?;
        self.discard_undo();
        Ok(writer)
    }

    /// Deletes immediately. Only the latest committed single deletion can be undone.
    pub fn delete_with_undo(&self, id: i64) -> Result<()> {
        let epoch = self.undo_state().discard_epoch;
        let mut writer = self.lock_writer()?;
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(entry) = DeletedEntry::read(&tx, id)? else {
            self.undo_state().pending = None;
            return Ok(());
        };
        delete_entries(&tx, std::iter::once(id))?;
        tx.commit()?;
        let mut state = self.undo_state();
        if state.discard_epoch == epoch {
            state.pending =
                (!entry.formats.is_empty() && entry.created_at >= self.cutoff()).then(|| {
                    PendingUndo {
                        expires: Instant::now() + UNDO_WINDOW,
                        entry: Arc::new(entry),
                    }
                });
        }
        Ok(())
    }

    /// Restores the original encrypted rows only if every unexpired entry fits.
    /// Returns false if undo expired, was discarded, or would evict an active entry.
    pub fn undo_delete(&self, retention: &Retention) -> Result<bool> {
        // Do not pin the ciphertext or pick up a newer deletion while waiting for a writer.
        let Some(request) = self
            .undo_state()
            .pending
            .as_ref()
            .map(|undo| Arc::downgrade(&undo.entry))
        else {
            return Ok(false);
        };
        let mut writer = self.lock_writer()?;
        if !self.undo_available() {
            return Ok(false);
        }
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(entry) = request.upgrade() else {
            return Ok(false);
        };
        let now = model::now_millis();
        let cutoff = age_cutoff(now, retention.max_age_days);
        if !self.undo_available()
            || retention.keeps_nothing()
            || entry.created_at < cutoff
            || entry_exists(&tx, entry.id)?
        {
            self.undo_state().pending = None;
            return Ok(false);
        }
        entry.insert_entry(&tx)?;
        // Unrelated already-expired rows awaiting the next scheduled prune must
        // not block restoring a freshly deleted entry.
        if prune_plan(&tx, retention, now)?.evicts_active {
            self.undo_state().pending = None;
            return Ok(false);
        }
        entry.insert_formats(&tx)?;
        // Serialize only the final commit with discard. A lock or timeout during a
        // large insert must still cancel the entire restore.
        let mut state = self.undo_state();
        if state.pending.is_none()
            || entry.created_at < age_cutoff(model::now_millis(), retention.max_age_days)
        {
            state.pending = None;
            return Ok(false);
        }
        tx.commit()?;
        state.pending = None;
        self.max_age_days
            .store(retention.max_age_days, Ordering::Relaxed);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::tests::{save_search_text, TempDb};
    use crate::{UTI_HTML, UTI_UTF8_PLAIN_TEXT};

    #[test]
    fn restores_original_metadata_and_ciphertext_once() {
        let db = TempDb::new();
        let history = db.open();
        let policy = Retention::default();
        let capture = Capture {
            created_at: model::now_millis() - 1000,
            source_app: Some("editor".into()),
            mode: SaveMode::Standard,
            representations: vec![
                Representation {
                    uti: UTI_UTF8_PLAIN_TEXT.into(),
                    data: b"secret".to_vec(),
                },
                Representation {
                    uti: UTI_HTML.into(),
                    data: b"<b>secret</b>".to_vec(),
                },
            ],
        };
        let id = history
            .save(capture, &policy, 0, &Default::default())
            .unwrap()
            .unwrap();
        let mut conn = db.raw();
        let mut snapshot = || DeletedEntry::read(&conn.transaction().unwrap(), id).unwrap();
        let before = snapshot().unwrap();
        history.delete_with_undo(id).unwrap();
        assert!(snapshot().is_none());
        assert!(history.undo_available());
        let bodies: i64 = db
            .raw()
            .query_row("SELECT COUNT(*) FROM representations", [], |row| row.get(0))
            .unwrap();
        assert_eq!(bodies, 0);
        let newer = save_search_text(&history, None, "next");
        assert!(newer > id);
        let exact = Retention {
            max_entries: 2,
            max_bytes: Some(before.size_bytes as u64 + 8),
            ..policy
        };
        assert!(history.undo_delete(&exact).unwrap());
        assert!(!history.undo_available());
        assert!(!history.undo_delete(&exact).unwrap());
        assert!(snapshot().unwrap() == before);
        assert_eq!(history.existing_ids().unwrap(), [newer, id]);
        assert_eq!(
            history.load(id).unwrap().unwrap().representations[1].data,
            b"<b>secret</b>"
        );
    }

    #[test]
    fn refuses_restore_when_limits_would_remove_any_entry() {
        let policy = Retention::default();
        for retention in [
            Retention {
                max_entries: 1,
                ..policy
            },
            Retention {
                max_bytes: Some(9),
                ..policy
            },
            Retention {
                max_bytes: Some(0),
                ..policy
            },
            Retention {
                max_age_days: 1,
                ..policy
            },
        ] {
            let db = TempDb::new();
            let history = db.open();
            let kept = save_search_text(&history, None, "old");
            let deleted = save_search_text(&history, None, "xx");
            db.raw()
                .execute(
                    "UPDATE entries SET created_at = ?1 WHERE id = ?2",
                    [model::now_millis() - 2 * MILLIS_PER_DAY, deleted],
                )
                .unwrap();
            history.delete_with_undo(deleted).unwrap();
            assert!(history.undo_available());
            assert!(!history.undo_delete(&retention).unwrap());
            assert!(!history.undo_available());
            assert_eq!(history.existing_ids().unwrap(), [kept]);
            assert_eq!(history.usage().unwrap(), (1, 6));
            assert_eq!(
                history.load(kept).unwrap().unwrap().representations[0].data,
                b"old"
            );
        }
    }

    #[test]
    fn only_latest_delete_survives_and_expired_ciphertext_is_released() {
        let db = TempDb::new();
        let history = db.open();
        let first = save_search_text(&history, None, "first");
        let last = save_search_text(&history, None, "last");
        history.delete_with_undo(first).unwrap();
        history.delete_with_undo(last).unwrap();
        assert!(history.undo_delete(&Retention::default()).unwrap());
        assert_eq!(history.existing_ids().unwrap(), [last]);
        for check_timer in [true, false] {
            let id = save_search_text(&history, None, "expire");
            let start = Instant::now();
            history.delete_with_undo(id).unwrap();
            let weak = {
                let mut state = history.undo.lock().unwrap();
                let pending = state.pending.as_mut().unwrap();
                assert!(pending.expires >= start + Duration::from_secs(5));
                assert!(pending.expires <= Instant::now() + Duration::from_secs(5));
                pending.expires = Instant::now();
                Arc::downgrade(&pending.entry)
            };
            if check_timer {
                assert!(!history.undo_available());
            } else {
                assert!(!history.undo_delete(&Retention::default()).unwrap());
            }
            assert!(weak.upgrade().is_none());
            assert!(!history.exists(id).unwrap());
        }
    }

    #[test]
    fn privacy_actions_invalidate_even_when_no_matching_rows_remain() {
        let db = TempDb::new();
        let history = db.open();
        let check = |cleanup: fn(&History, i64)| {
            let id = save_search_text(&history, Some("editor"), "item");
            history.delete_with_undo(id).unwrap();
            assert!(history.undo_available());
            cleanup(&history, id);
            assert!(!history.undo_available());
            assert!(!history.undo_delete(&Retention::default()).unwrap());
            assert_eq!(history.usage().unwrap(), (0, 0));
        };
        check(|history, _| history.discard_undo());
        check(|history, _| history.clear().unwrap());
        check(|history, _| history.delete_source("editor").unwrap());
        check(|history, id| history.delete(id).unwrap());
        check(|history, id| {
            history.delete_ids(&[id, id + 1], 0, i64::MAX).unwrap();
        });
        check(|history, _| {
            history.delete_ids(&[], 0, model::now_millis()).unwrap();
        });
    }

    #[test]
    fn queued_undo_can_be_discarded_and_competing_requests_restore_once() {
        let db = TempDb::new();
        let history = db.open();
        let policy = Retention::default();
        for cancel in [true, false] {
            let id = save_search_text(&history, None, "queued");
            history.delete_with_undo(id).unwrap();
            std::thread::scope(|scope| {
                let writer = history.lock_writer().unwrap();
                let first = scope.spawn(|| history.undo_delete(&policy).unwrap());
                let second = scope.spawn(|| history.undo_delete(&policy).unwrap());
                // Each queued request holds a weak reference to the same deletion.
                let deadline = Instant::now() + UNDO_WINDOW;
                while Arc::weak_count(&history.undo.lock().unwrap().pending.as_ref().unwrap().entry)
                    < 2
                {
                    assert!(Instant::now() < deadline, "undo requests did not queue");
                    std::thread::yield_now();
                }
                if cancel {
                    history.discard_undo();
                }
                drop(writer);
                let restored = [first.join().unwrap(), second.join().unwrap()];
                assert_eq!(
                    restored.iter().filter(|&&ok| ok).count(),
                    usize::from(!cancel)
                );
            });
            assert_eq!(history.exists(id).unwrap(), !cancel);
            assert!(!history.undo_available());
        }
    }

    #[test]
    fn failed_transactions_roll_back_and_restore_can_retry() {
        let db = TempDb::new();
        let history = db.open();
        let id = save_search_text(&history, None, "retry");
        history
            .lock_writer()
            .unwrap()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_delete BEFORE DELETE ON entries
             BEGIN SELECT RAISE(ABORT, 'test delete rollback'); END;",
            )
            .unwrap();
        assert!(matches!(
            history.delete_with_undo(id),
            Err(Error::Sqlite(_))
        ));
        assert!(!history.undo_available());
        assert!(history.load(id).unwrap().is_some());
        history
            .lock_writer()
            .unwrap()
            .execute_batch(
                "DROP TRIGGER fail_delete;
             CREATE TEMP TRIGGER fail_insert BEFORE INSERT ON representations
             BEGIN SELECT RAISE(ABORT, 'test restore rollback'); END;",
            )
            .unwrap();
        history.delete_with_undo(id).unwrap();
        let policy = Retention::default();
        assert!(matches!(
            history.undo_delete(&policy),
            Err(Error::Sqlite(_))
        ));
        assert_eq!(history.usage().unwrap(), (0, 0));
        assert!(history.undo_available());
        history
            .lock_writer()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_insert")
            .unwrap();
        assert!(history.undo_delete(&policy).unwrap());
        assert!(history.load(id).unwrap().is_some());
    }

    #[test]
    fn expired_row_does_not_mask_eviction_of_an_active_entry() {
        for policy in [
            Retention {
                max_entries: 1,
                ..Retention::default()
            },
            Retention {
                max_bytes: Some(12),
                ..Retention::default()
            },
        ] {
            let db = TempDb::new();
            let history = db.open();
            let active = save_search_text(&history, None, "active");
            let expired = save_search_text(&history, None, "expired");
            let deleted = save_search_text(&history, None, "fresh");
            db.raw()
                .execute("UPDATE entries SET created_at = 0 WHERE id = ?1", [expired])
                .unwrap();
            history.delete_with_undo(deleted).unwrap();
            assert!(!history
                .undo_delete(&Retention {
                    max_age_days: 7,
                    ..policy
                })
                .unwrap());
            assert!(!history.undo_available());
            assert!(history.exists(active).unwrap());
            assert!(!history.exists(deleted).unwrap());
            assert_eq!(
                history
                    .prune_count(&Retention {
                        max_age_days: 7,
                        ..policy
                    })
                    .unwrap(),
                1
            );
        }
    }

    #[test]
    fn unrelated_expired_entries_do_not_block_undo_of_fresh_entry() {
        let db = TempDb::new();
        let history = db.open();
        let expired_id = save_search_text(&history, None, "old expired entry");
        let fresh_id = save_search_text(&history, None, "fresh entry");
        let policy = Retention {
            max_entries: 1,
            max_age_days: 7,
            max_bytes: None,
        };
        // Age the older row past cutoff without pruning it yet.
        let expired_at = model::now_millis() - 10 * MILLIS_PER_DAY;
        history
            .lock_writer()
            .unwrap()
            .execute(
                "UPDATE entries SET created_at = ?1 WHERE id = ?2",
                params![expired_at, expired_id],
            )
            .unwrap();
        history.delete_with_undo(fresh_id).unwrap();
        assert!(history.undo_delete(&policy).unwrap());
        assert!(history.load(fresh_id).unwrap().is_some());
    }
}
