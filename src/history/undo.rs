//! Single-use undo shared by the history writer and the UI's expiry timer.

use super::*;
use std::sync::Arc;
use std::time::Instant;

const UNDO_WINDOW: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct UndoSlot {
    state: Mutex<UndoState>,
    generation: AtomicU64,
    available_until: AtomicU64,
    needs_wal_truncate: AtomicBool,
    writer: OnceLock<Weak<Mutex<Connection>>>,
}

fn ticks(at: Instant) -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    at.saturating_duration_since(*START.get_or_init(Instant::now))
        .as_nanos() as u64
}

#[derive(Default)]
struct UndoState {
    timer_running: bool,
    discard_epoch: u64,
    pending: Option<PendingUndo>,
}

struct PendingUndo {
    expires: Instant,
    restoring: bool,
    mutation_gen: u64,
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
    summary_complete: i64,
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
                "SELECT created_at, kind, source_app, mode, summary_header, summary, size_bytes, has_text, summary_complete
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
                        summary_complete: row.get(8)?,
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
                (id, created_at, kind, source_app, mode, summary_header, summary, size_bytes, has_text, summary_complete)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                self.id,
                self.created_at,
                self.kind,
                self.source_app,
                self.mode,
                self.summary_header,
                self.encrypted_summary,
                self.size_bytes,
                self.has_text,
                self.summary_complete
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

impl UndoSlot {
    pub(super) fn new(writer: Weak<Mutex<Connection>>) -> Self {
        let slot = Self::default();
        let _ = slot.writer.set(writer);
        slot
    }

    pub(super) fn needs_wal_truncate(&self) -> bool {
        self.needs_wal_truncate.load(Ordering::Acquire)
    }

    pub(super) fn mark_wal_truncate(&self) {
        self.needs_wal_truncate.store(true, Ordering::Release);
    }

    pub(super) fn clear_wal_truncate(&self) {
        self.needs_wal_truncate.store(false, Ordering::Release);
    }

    // Never call while holding `self.state` (lock order: writer -> undo.state).
    // Uses `try_lock` so callers invoked under the writer lock cannot deadlock.
    pub(super) fn try_truncate_wal(&self) {
        if !self.needs_wal_truncate.load(Ordering::Acquire) {
            return;
        }
        let Some(writer_arc) = self.writer.get().and_then(Weak::upgrade) else {
            return;
        };
        if let Ok(writer) = writer_arc.try_lock() {
            if self.needs_wal_truncate.swap(false, Ordering::AcqRel) && !truncate_wal(&writer) {
                self.needs_wal_truncate.store(true, Ordering::Release);
            }
        };
    }

    fn lock(&self) -> MutexGuard<'_, UndoState> {
        loop {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if state
                .pending
                .as_ref()
                .is_none_or(|p| Instant::now() < p.expires)
            {
                return state;
            }
            self.available_until.store(0, Ordering::Release);
            let expired = state.pending.take();
            if expired.is_some() {
                self.needs_wal_truncate.store(true, Ordering::Release);
            }
            drop(state);
            drop(expired);
        }
    }

    // At most one sleeper per active slot. It owns neither History nor the
    // ciphertext while sleeping, and exits when there is no pending deletion.
    fn start_timer(self: &Arc<Self>, expires: Instant) {
        let weak = Arc::downgrade(self);
        let result = std::thread::Builder::new()
            .name("undo expiry".into())
            .spawn(move || {
                let mut deadline = expires;
                loop {
                    std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                    let Some(slot) = weak.upgrade() else { break };
                    let mut state = slot.lock();
                    let Some(pending) = &state.pending else {
                        state.timer_running = false;
                        drop(state);
                        slot.try_truncate_wal();
                        break;
                    };
                    deadline = pending.expires;
                }
            });
        if result.is_err() {
            let mut state = self.lock();
            state.timer_running = false;
            if state.pending.take().is_some() {
                self.needs_wal_truncate.store(true, Ordering::Release);
            }
            self.available_until.store(0, Ordering::Release);
        }
    }
}

impl History {
    pub fn can_undo(&self) -> bool {
        ticks(Instant::now()) < self.undo.available_until.load(Ordering::Acquire)
    }

    pub fn undo_gen(&self) -> u64 {
        self.undo.generation.load(Ordering::Acquire)
    }

    pub fn undo_available(&self) -> bool {
        self.undo
            .lock()
            .pending
            .as_ref()
            .is_some_and(|p| !p.restoring)
    }

    pub fn discard_undo(&self) {
        self.discard_undo_through_locked(u64::MAX);
    }

    /// Returns whether a deleted entry's WAL frames still need scrubbing.
    pub fn needs_wal_truncate(&self) -> bool {
        self.undo.needs_wal_truncate()
    }

    /// Truncates the WAL if a prior delete, expiry, discard, or refused undo
    /// flagged it for scrubbing. Intended for background worker threads only.
    pub fn scrub_wal_if_needed(&self) {
        if !self.undo.needs_wal_truncate() {
            return;
        }
        match self.lock_writer() {
            Ok(writer) => {
                self.run_truncate_wal(&writer);
            }
            Err(error) => eprintln!("Clipmini WAL checkpoint failed: {error}"),
        }
    }

    pub(super) fn discard_undo_locked(&self, generation: u64) -> bool {
        self.discard_undo_through_locked(generation)
    }

    pub(super) fn discard_undo_through_locked(&self, generation: u64) -> bool {
        let mut state = self.undo.lock();
        if self.undo_gen() <= generation {
            state.discard_epoch = state.discard_epoch.wrapping_add(1);
            self.undo.available_until.store(0, Ordering::Release);
            let discarded = state.pending.take();
            let had_pending = discarded.is_some();
            if had_pending {
                self.undo.needs_wal_truncate.store(true, Ordering::Release);
            }
            drop(state);
            drop(discarded);
            had_pending
        } else {
            false
        }
    }

    pub(super) fn lock_privacy_writer(&self) -> Result<MutexGuard<'_, Connection>> {
        self.discard_undo_locked(u64::MAX);
        let writer = self.lock_writer()?;
        self.discard_undo_locked(u64::MAX);
        Ok(writer)
    }

    pub fn delete_with_undo(&self, id: i64) -> Result<()> {
        self.delete_single(id, false).map(|_| ())
    }

    pub fn delete_with_undo_checked(&self, id: i64) -> Result<DeleteOutcome> {
        self.delete_single(id, true)
    }

    fn delete_single(&self, id: i64, preserve_missing: bool) -> Result<DeleteOutcome> {
        let epoch = self.undo.lock().discard_epoch;
        let mut writer = self.lock_writer()?;
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(entry) = DeletedEntry::read(&tx, id)? else {
            drop(tx);
            if !preserve_missing {
                let discarded = self.discard_undo_locked(u64::MAX);
                if discarded || self.undo.needs_wal_truncate() {
                    self.run_truncate_wal(&writer);
                }
            }
            return Ok(DeleteOutcome::AlreadyMissing);
        };
        delete_entries(&tx, std::iter::once(id))?;
        tx.commit()?;
        self.account_write(entry.size_bytes.max(0) as u64);
        let mutation_gen = self.mutations().remove(&id).unwrap_or_default();
        let expires = Instant::now() + UNDO_WINDOW;
        let eligible = !entry.formats.is_empty() && entry.created_at >= self.cutoff();
        let pending = eligible.then(|| PendingUndo {
            expires,
            restoring: false,
            mutation_gen,
            entry: Arc::new(entry),
        });
        let mut replaced = false;
        let mut installed = false;
        let mut state = self.undo.lock();
        if state.discard_epoch == epoch {
            self.undo.available_until.store(0, Ordering::Release);
            self.undo.generation.fetch_add(1, Ordering::Release);
            let previous = std::mem::replace(&mut state.pending, pending);
            replaced = previous.is_some();
            installed = eligible;
            let start_timer = eligible && !state.timer_running;
            if eligible {
                self.undo
                    .available_until
                    .store(ticks(expires), Ordering::Release);
                state.timer_running = true;
            }
            drop(state);
            drop(previous);
            if start_timer {
                self.undo.start_timer(expires);
            }
        } else {
            drop(state);
        }
        if !installed || replaced || self.undo.needs_wal_truncate() {
            self.run_truncate_wal(&writer);
        }
        Ok(DeleteOutcome::Deleted)
    }

    pub fn undo_delete(&self, retention: &Retention) -> Result<bool> {
        self.undo_delete_with_policy(retention, self.undo_gen(), || true)
    }

    pub fn undo_delete_with_policy(
        &self,
        retention: &Retention,
        target_undo_gen: u64,
        policy_current: impl Fn() -> bool,
    ) -> Result<bool> {
        let (request, epoch, expires, mutation_gen) = {
            let mut state = self.undo.lock();
            let epoch = state.discard_epoch;
            let Some(pending) = state.pending.as_mut() else {
                return Ok(false);
            };
            if pending.restoring || target_undo_gen != self.undo_gen() {
                return Ok(false);
            }
            pending.restoring = true;
            self.undo.available_until.store(0, Ordering::Release);
            (
                Arc::downgrade(&pending.entry),
                epoch,
                pending.expires,
                pending.mutation_gen,
            )
        };
        // A weak reservation lets discard and expiry free the slot even while
        // a previous writer is busy. Never hold the slot across SQLite calls.
        let mut retry = false;
        let result = (|| {
            let mut writer = self.lock_writer()?;
            if !policy_current() {
                retry = true;
                return Ok(false);
            }
            let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let Some(entry) = request.upgrade() else {
                return Ok(false);
            };
            let now = model::now_millis();
            if Instant::now() >= expires
                || retention.keeps_nothing()
                || entry.created_at < age_cutoff(now, retention.max_age_days)
                || entry_exists(&tx, entry.id)?
            {
                return Ok(false);
            }
            entry.insert_entry(&tx)?;
            let plan = prune_plan(&tx, retention, now)?;
            if plan.total() > plan.expired_count {
                return Ok(false);
            }
            entry.insert_formats(&tx)?;
            if !policy_current() {
                retry = true;
                return Ok(false);
            }
            {
                let state = self.undo.lock();
                if state.discard_epoch != epoch
                    || self.undo_gen() != target_undo_gen
                    || state.pending.is_none()
                    || Instant::now() >= expires
                    || entry.created_at < age_cutoff(model::now_millis(), retention.max_age_days)
                {
                    return Ok(false);
                }
            }
            tx.commit()?;
            if mutation_gen != 0 {
                self.mutations().insert(entry.id, mutation_gen);
            }
            self.set_max_age_days(retention.max_age_days);
            Ok(true)
        })();
        let mut state = self.undo.lock();
        if state.discard_epoch == epoch && self.undo_gen() == target_undo_gen {
            if retry || result.is_err() {
                if let Some(pending) = state.pending.as_mut() {
                    pending.restoring = false;
                    self.undo
                        .available_until
                        .store(ticks(pending.expires), Ordering::Release);
                }
            } else {
                let completed = state.pending.take();
                if matches!(result, Ok(false)) && completed.is_some() {
                    self.undo.mark_wal_truncate();
                }
                drop(state);
                drop(completed);
            }
        } else {
            drop(state);
        }
        self.undo.try_truncate_wal();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::tests::{save_search_text, TempDb};
    use crate::{UTI_HTML, UTI_UTF8_PLAIN_TEXT};

    #[test]
    fn missing_delete_and_stale_requests_preserve_the_right_slot() {
        let db = TempDb::new();
        let h = db.open();
        let first = save_search_text(&h, None, "first");
        let second = save_search_text(&h, None, "second");
        assert_eq!(
            h.delete_with_undo_checked(first).unwrap(),
            DeleteOutcome::Deleted
        );
        let old = h.undo_gen();
        h.delete_with_undo_checked(second).unwrap();
        let current = h.undo_gen();
        assert_eq!(
            h.delete_with_undo_checked(second).unwrap(),
            DeleteOutcome::AlreadyMissing
        );
        assert_eq!(h.undo_gen(), current);
        let policy = Retention::default();
        assert!(!h.undo_delete_with_policy(&policy, old, || true).unwrap());
        assert!(!h
            .undo_delete_with_policy(&policy, current, || false)
            .unwrap());
        assert!(h.can_undo());
        let calls = std::cell::Cell::new(0);
        assert!(!h
            .undo_delete_with_policy(&policy, current, || {
                calls.set(calls.get() + 1);
                if calls.get() == 2 {
                    h.discard_undo();
                }
                true
            })
            .unwrap());
        assert_eq!(calls.get(), 2);
        assert!(!h.can_undo());
        assert!(h.existing_ids().unwrap().is_empty());
    }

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
                let mut state = history.undo.lock();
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
                let deadline = Instant::now() + UNDO_WINDOW;
                while history.can_undo() {
                    assert!(Instant::now() < deadline, "undo did not reserve its slot");
                    std::thread::yield_now();
                }
                assert!(history.undo.lock().pending.as_ref().unwrap().restoring);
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

    #[test]
    fn delete_single_accounts_write_and_truncates_wal_when_ineligible_discarded_or_expired() {
        let db = TempDb::new();
        let history = db.open();
        let wal_len = || fs::metadata(db.dir.join("history.db-wal")).unwrap().len();

        let id = save_search_text(&history, None, "single");
        let before_charge = history.pending_checkpoint_bytes.load(Ordering::Relaxed);
        history.delete_with_undo(id).unwrap();
        assert!(
            history.pending_checkpoint_bytes.load(Ordering::Relaxed)
                >= before_charge + 64 * constants::KIB as u32
        );
        // Eligible undo kept; discard_undo only flags WAL scrubbing without blocking.
        assert!(wal_len() > 0);
        history.discard_undo();
        assert!(wal_len() > 0);
        assert!(history.undo.needs_wal_truncate());
        history.scrub_wal_if_needed();
        assert_eq!(wal_len(), 0);
        assert!(!history.undo.needs_wal_truncate());

        // Ineligible (expired) single delete truncates immediately.
        let expired = save_search_text(&history, None, "old");
        db.raw()
            .execute("UPDATE entries SET created_at = 0 WHERE id = ?1", [expired])
            .unwrap();
        assert!(wal_len() > 0);
        history.delete_with_undo(expired).unwrap();
        assert!(!history.undo_available());
        assert_eq!(wal_len(), 0);

        // Replacing a previous pending undo scrubs the superseded entry's WAL frames.
        let first = save_search_text(&history, None, "first");
        let second = save_search_text(&history, None, "second");
        history.delete_with_undo(first).unwrap();
        assert!(wal_len() > 0);
        history.delete_with_undo(second).unwrap();
        assert_eq!(wal_len(), 0);
        assert!(history.undo_available());

        // Expiry cleared via undo_available() flags scrubbing without blocking;
        // checkpoint_if_needed() runs the deferred truncation even below 4 MiB.
        history.discard_undo();
        history.scrub_wal_if_needed();
        let expiring = save_search_text(&history, None, "expiring");
        history.delete_with_undo(expiring).unwrap();
        assert!(wal_len() > 0);
        {
            let mut state = history.undo.lock();
            state.pending.as_mut().unwrap().expires = Instant::now();
        }
        assert!(!history.undo_available());
        assert!(wal_len() > 0);
        assert!(history.undo.needs_wal_truncate());
        history.checkpoint_if_needed();
        assert_eq!(wal_len(), 0);
        assert!(!history.undo.needs_wal_truncate());
    }

    #[test]
    fn discard_and_undo_available_never_block_on_writer_lock() {
        let db = TempDb::new();
        let history = db.open();
        let id = save_search_text(&history, None, "nonblocking");
        history.delete_with_undo(id).unwrap();
        let _writer = history.lock_writer().unwrap();
        assert!(history.undo_available());
        history.discard_undo();
        assert!(!history.undo_available());
        assert!(history.undo.needs_wal_truncate());
    }

    #[test]
    fn active_reader_defers_wal_truncation_until_released() {
        let db = TempDb::new();
        let history = db.open();
        let wal_len = || fs::metadata(db.dir.join("history.db-wal")).unwrap().len();
        let id = save_search_text(&history, None, "deferred");

        // Hold an open read transaction so TRUNCATE returns busy=1.
        let mut reader = history.reader().unwrap();
        let tx = reader.transaction().unwrap();
        let _: i64 = tx
            .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
            .unwrap();

        history.delete(id).unwrap();
        assert!(history.undo.needs_wal_truncate());
        assert!(wal_len() > 0);

        // Still blocked: flag must remain armed.
        history.checkpoint_if_needed();
        assert!(history.undo.needs_wal_truncate());

        // Release snapshot; next checkpoint truncates WAL and resets bytes.
        drop(tx);
        drop(reader);
        history.checkpoint_if_needed();
        assert!(!history.undo.needs_wal_truncate());
        assert_eq!(wal_len(), 0);
        assert_eq!(history.pending_checkpoint_bytes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn refused_undo_marks_wal_truncate_when_deferred() {
        let db = TempDb::new();
        let history = db.open();
        let wal_len = || fs::metadata(db.dir.join("history.db-wal")).unwrap().len();
        let id = save_search_text(&history, None, "refused");
        history.delete_with_undo(id).unwrap();

        let mut reader = history.reader().unwrap();
        let tx = reader.transaction().unwrap();
        let _: i64 = tx
            .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
            .unwrap();

        let reject = Retention {
            max_bytes: Some(0),
            ..Retention::default()
        };
        assert!(!history.undo_delete(&reject).unwrap());
        assert!(!history.undo_available());
        assert!(history.undo.needs_wal_truncate());

        drop(tx);
        drop(reader);
        history.scrub_wal_if_needed();
        assert!(!history.undo.needs_wal_truncate());
        assert_eq!(wal_len(), 0);
    }

    #[test]
    fn delete_single_discard_race_still_truncates_wal() {
        let db = TempDb::new();
        let history = db.open();
        let wal_len = || fs::metadata(db.dir.join("history.db-wal")).unwrap().len();
        let id = save_search_text(&history, None, "race");

        // Trigger a discarded epoch inside delete_single by holding writer lock
        // until discard_undo advances discard_epoch before delete_single commits.
        std::thread::scope(|scope| {
            let writer = history.lock_writer().unwrap();
            let handle = scope.spawn(|| history.delete_with_undo(id).unwrap());
            // Give delete_single a moment to capture `epoch` and wait on `writer`.
            std::thread::sleep(Duration::from_millis(25));
            history.discard_undo();
            drop(writer);
            handle.join().unwrap();
        });
        assert!(!history.undo_available());
        assert_eq!(wal_len(), 0);
        assert!(!history.undo.needs_wal_truncate());
    }
}
