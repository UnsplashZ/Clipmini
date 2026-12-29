//! Encrypted, WAL-backed history storage.
//!
//! One serialized writer connection handles all mutations. Reads reuse
//! independent read-only connections so the panel and paste paths never wait on a
//! capture write. Content and summaries are encrypted with AES-256-GCM;
//! metadata remains queryable without decrypting bodies.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior,
};

use crate::crypto::Cipher;
use crate::model::{
    self, constants, Capture, EntryKind, EntrySummary, Representation, Retention, SaveMode,
};
use crate::{Error, Result};

// Keep the snapshot query in the matcher's module so both APIs share its
// streaming body search, cancellation and snippet handling.
mod search {
    use super::{high_water_id, HistorySnapshot};

    impl History {
        /// Builds the query with raw source identifiers from this read transaction.
        /// None means the caller requested reuse of its cached source list.
        pub fn search_in_snapshot<F: Fn(&EntrySummary) -> bool>(
            &self,
            limit: usize,
            max_id: Option<i64>,
            refresh_sources: bool,
            build_query: impl FnOnce(Option<&[String]>) -> (String, F),
            mut resolve_source: Option<&mut SourceNameResolver<'_>>,
            mut is_current: impl FnMut() -> bool,
        ) -> Result<Option<HistorySnapshot<SearchResult>>> {
            if !is_current() {
                return Ok(None);
            }
            let mut conn = self.reader()?;
            let tx = conn.transaction()?;
            let cutoff = self.cutoff();
            // The first SELECT pins the WAL snapshot before calling user code.
            let high_water = high_water_id(&tx)?;
            let bound = max_id.unwrap_or(high_water);
            let sources = if refresh_sources {
                let mut stmt = tx.prepare(
                    "SELECT source_app FROM entries
                    WHERE id <= ?1 AND created_at >= ?2 AND source_app IS NOT NULL
                    GROUP BY source_app ORDER BY MAX(id) DESC",
                )?;
                let mut sources = Vec::new();
                for source in stmt.query_map([bound, cutoff], |row| row.get(0))? {
                    if !is_current() {
                        return Ok(None);
                    }
                    sources.push(source?);
                }
                Some(sources)
            } else {
                None
            };
            let (query, include) = build_query(sources.as_deref());
            let mut search = if query.is_empty() {
                None
            } else {
                Some((SearchMatcher::new(&query), tx.prepare(TEXT_SQL)?))
            };
            let mut stmt = tx.prepare(
                "SELECT id, created_at, source_app, kind, mode,
                        summary_header, summary, size_bytes, has_text, summary_complete
                 FROM entries WHERE id <= ?1 AND created_at >= ?2 ORDER BY id DESC",
            )?;
            let mut entries = stmt.query([bound, cutoff])?;
            let mut rows = Vec::new();
            while rows.len() < limit {
                if !is_current() {
                    return Ok(None);
                }
                let Some(row) = entries.next()? else { break };
                let (summary, summary_complete) =
                    match readable(search_entry_from_row(row, &self.cipher))? {
                        Some(entry) => entry,
                        None => continue,
                    };
                if !include(&summary) {
                    continue;
                }
                let hit = if let Some((matcher, reps)) = &mut search {
                    match self.entry_hit(
                        &summary,
                        summary_complete,
                        reps,
                        matcher,
                        &mut resolve_source,
                        &mut is_current,
                    )? {
                        Some(Some(hit)) => Some(hit),
                        Some(None) => continue,
                        None => return Ok(None),
                    }
                } else {
                    None
                };
                rows.push(SearchResult { summary, hit });
            }
            Ok(is_current().then_some(HistorySnapshot {
                rows,
                bound,
                sources,
            }))
        }
    }

    include!("history/search.rs");
}
mod undo;

pub use search::{SearchHit, SearchResult, SourceNameResolver};

pub const SCHEMA_VERSION: i64 = 3;

const BUSY_TIMEOUT_MS: u64 = 5_000;
const MILLIS_PER_DAY: i64 = 86_400_000;
const SQLITE_MAGIC: &[u8] = b"SQLite format 3\0";

const SUMMARY_AAD: &[u8] = b"clipmini/entry-summary/v1";
const REPRESENTATION_AAD: &[u8] = b"clipmini/representation/v1";

const ENTRY_COLUMNS_V2: &[&str] = &[
    "id",
    "created_at",
    "kind",
    "source_app",
    "mode",
    "summary_header",
    "summary",
    "size_bytes",
    "has_text",
];
const ENTRY_COLUMNS: &[&str] = &[
    "id",
    "created_at",
    "kind",
    "source_app",
    "mode",
    "summary_header",
    "summary",
    "size_bytes",
    "has_text",
    "summary_complete",
];
const REPRESENTATION_COLUMNS: &[&str] = &["entry_id", "ord", "uti", "header", "data"];

const ENTRIES_SQL: &str = "\
CREATE TABLE entries (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at INTEGER NOT NULL,
    kind INTEGER NOT NULL,
    source_app TEXT,
    mode INTEGER NOT NULL,
    summary_header BLOB NOT NULL,
    summary BLOB NOT NULL,
    size_bytes INTEGER NOT NULL,
    has_text INTEGER NOT NULL,
    summary_complete INTEGER NOT NULL DEFAULT 0
);";
const REPRESENTATIONS_SQL: &str = "\
CREATE TABLE representations (
    entry_id INTEGER NOT NULL,
    ord INTEGER NOT NULL,
    uti TEXT NOT NULL,
    header BLOB NOT NULL,
    data BLOB NOT NULL,
    PRIMARY KEY (entry_id, ord)
);
";

#[derive(Clone, Copy, Debug)]
pub struct HistoryUsage {
    pub entries: usize,
    pub bytes: u64,
    pub next_expiration: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PruneEstimate {
    pub ids: Vec<i64>,
    pub oversize_count: usize,
    pub expired_count: usize,
    pub excess_count: usize,
}

impl PruneEstimate {
    pub fn total(&self) -> usize {
        self.ids.len()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PruneOutcome {
    Applied(PruneEstimate),
    NeedsConfirmation(PruneEstimate),
    PolicyStale,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Inserted(i64),
    Refreshed(i64),
    PolicyStale,
    PolicyRejected,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted,
    AlreadyMissing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanupCandidate {
    pub id: i64,
    pub created_at: i64,
    pub mutation_gen: u64,
    pub source_app: Option<String>,
}

#[derive(Clone, Debug)]
pub struct HistorySnapshot<T> {
    pub bound: i64,
    pub rows: Vec<T>,
    /// Raw identifiers, or None if the caller reused cached sources.
    pub sources: Option<Vec<String>>,
}

pub struct History {
    path: PathBuf,
    cipher: Cipher,
    readers: Mutex<Vec<Connection>>,
    writer: Arc<Mutex<Connection>>,
    pending_checkpoint_bytes: AtomicU32,
    undo: Arc<undo::UndoSlot>,
    mutations: Mutex<HashMap<i64, u64>>,
    max_age_days: AtomicU32,
}

impl std::fmt::Debug for History {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("History").field("path", &self.path).finish()
    }
}

impl History {
    /// Opens or creates the history database.
    ///
    /// The parent directory must already exist. Existing databases are never
    /// migrated or rewritten on refusal. Non-empty databases must have an
    /// authenticated summary before migration or enabling WAL.
    pub fn open(path: &Path, mut key: [u8; 32]) -> Result<Self> {
        inspect_existing_file(path)?;
        let cipher = Cipher::new(&key);
        crate::crypto::zeroize_key(&mut key);

        let mut writer = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        writer.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;

        let version: i64 = writer.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version == 0 {
            ensure_empty_database(&writer)?;
            // Fewer WAL frames per large image or table. Existing files keep their page size.
            writer.execute_batch("PRAGMA page_size = 16384;")?;
            init_schema(&mut writer)?;
        } else if version == 1 || version == 2 || version == SCHEMA_VERSION {
            validate_schema(&writer, version)?;
            verify_key(&writer, &cipher)?;
            if version == 1 || version == 2 {
                migrate_entries(&mut writer)?;
            } else {
                maybe_backfill_summary_complete(&mut writer)?;
            }
        } else {
            return Err(Error::UnsupportedSchemaVersion { found: version });
        }

        enable_wal(&writer)?;

        let writer = Arc::new(Mutex::new(writer));
        let undo = Arc::new(undo::UndoSlot::new(Arc::downgrade(&writer)));

        Ok(Self {
            path: path.to_path_buf(),
            cipher,
            readers: Mutex::new(Vec::new()),
            writer,
            pending_checkpoint_bytes: AtomicU32::new(0),
            undo,
            mutations: Mutex::default(),
            max_age_days: AtomicU32::new(Retention::default().max_age_days),
        })
    }

    /// Stores a capture, applying retention in the same transaction.
    ///
    /// Returns `Some(id)` for a new retained entry, `None` for an invalidated
    /// epoch or a consecutive exact duplicate. A capture that cannot be
    /// retained at all returns `None` without changing the database.
    pub fn save(
        &self,
        capture: Capture,
        retention: &Retention,
        expected_epoch: u64,
        epoch: &AtomicU64,
    ) -> Result<Option<i64>> {
        let mut capture = capture;
        Ok(
            match self.save_with_policy(
                &mut capture,
                retention,
                expected_epoch,
                epoch,
                || true,
                || true,
            )? {
                SaveOutcome::Inserted(id) => Some(id),
                _ => None,
            },
        )
    }

    /// The callback compares the sampled retention epoch with the current one.
    /// All policy publication must use the same writer (prune_confirmed_plan).
    /// PolicyStale leaves the capture intact for a retry without copying payloads.
    /// Source admission is checked again at commit. Rejection cancels even
    /// when encryption has already consumed the capture.
    pub fn save_with_policy(
        &self,
        capture: &mut Capture,
        retention: &Retention,
        expected_epoch: u64,
        epoch: &AtomicU64,
        policy_current: impl Fn() -> bool,
        source_allowed: impl Fn() -> bool,
    ) -> Result<SaveOutcome> {
        if epoch.load(Ordering::SeqCst) != expected_epoch {
            return Ok(SaveOutcome::Cancelled);
        }
        let created_at = capture.created_at;
        let mode = capture.mode;
        let source_app = capture.source_app.as_deref();
        let meta = model::inspect_capture(&capture.representations, mode)
            .map_err(Error::InvalidCapture)?;
        let mut writer = self.lock_writer()?;
        if epoch.load(Ordering::SeqCst) != expected_epoch || !source_allowed() {
            return Ok(SaveOutcome::Cancelled);
        }
        if !policy_current() {
            return Ok(SaveOutcome::PolicyStale);
        }
        let now = model::now_millis();
        if retention.keeps_nothing()
            || retention
                .max_bytes
                .is_some_and(|limit| meta.charged_bytes > limit)
            || created_at < age_cutoff(now, retention.max_age_days)
        {
            return Ok(SaveOutcome::PolicyRejected);
        }

        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;

        if let Some(existing_id) = latest_duplicate(
            &tx,
            &self.cipher,
            age_cutoff(now, retention.max_age_days),
            source_app,
            mode,
            &meta,
            &capture.representations,
        )? {
            tx.execute(
                "UPDATE entries SET created_at = MAX(created_at, ?1) WHERE id = ?2",
                params![created_at, existing_id],
            )?;
            let removed = prune_tx(&tx, retention, now)?;

            if epoch.load(Ordering::SeqCst) != expected_epoch || !source_allowed() {
                tx.rollback()?;
                return Ok(SaveOutcome::Cancelled);
            }
            tx.commit()?;
            self.forget_mutations(&removed);
            *self.mutations().entry(existing_id).or_default() += 1;
            self.account_write(0);
            self.max_age_days
                .store(retention.max_age_days, Ordering::Relaxed);
            return Ok(SaveOutcome::Refreshed(existing_id));
        }

        let kind_code = meta.kind.code();
        let mode_code = mode.code();
        let size_bytes = i64::try_from(meta.charged_bytes)
            .map_err(|_| Error::InvalidCapture("capture exceeds storage limits"))?;
        let has_text = if meta.has_text { 1i64 } else { 0i64 };
        let summary_complete = i64::from(is_summary_complete(
            &capture.representations,
            &meta.summary,
        ));
        let sealed_summary = self.cipher.seal(SUMMARY_AAD, meta.summary.into_bytes())?;

        tx.execute(
            "INSERT INTO entries
                (created_at, kind, source_app, mode, summary_header, summary, size_bytes, has_text, summary_complete)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                created_at,
                kind_code,
                source_app,
                mode_code,
                sealed_summary.header.as_slice(),
                sealed_summary.ciphertext.as_slice(),
                size_bytes,
                has_text,
                summary_complete,
            ],
        )?;
        let id = tx.last_insert_rowid();

        for (ord, rep) in capture.representations.drain(..).enumerate() {
            let ord = i64::try_from(ord)
                .map_err(|_| Error::InvalidCapture("too many representations"))?;
            let sealed = self.cipher.seal(REPRESENTATION_AAD, rep.data)?;
            tx.execute(
                "INSERT INTO representations (entry_id, ord, uti, header, data)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    id,
                    ord,
                    rep.uti,
                    sealed.header.as_slice(),
                    sealed.ciphertext.as_slice(),
                ],
            )?;
        }

        let removed = prune_tx(&tx, retention, now)?;
        let retained = entry_exists(&tx, id)?;

        if epoch.load(Ordering::SeqCst) != expected_epoch || !source_allowed() {
            tx.rollback()?;
            return Ok(SaveOutcome::Cancelled);
        }
        tx.commit()?;
        self.max_age_days
            .store(retention.max_age_days, Ordering::Relaxed);

        self.forget_mutations(&removed);
        self.account_write(meta.charged_bytes);
        Ok(if retained {
            SaveOutcome::Inserted(id)
        } else {
            SaveOutcome::PolicyRejected
        })
    }

    // Called under the writer lock. Include a minimum charge for B-tree pages
    // so small clips and timestamp updates also checkpoint within 64 commits.
    fn account_write(&self, bytes: u64) {
        let charge = bytes.clamp(64 * constants::KIB, 4 * constants::MIB) as u32;
        let pending = self.pending_checkpoint_bytes.load(Ordering::Relaxed);
        self.pending_checkpoint_bytes
            .store(pending.saturating_add(charge), Ordering::Relaxed);
    }

    fn run_truncate_wal(&self, writer: &Connection) -> bool {
        self.undo.clear_wal_truncate();
        if truncate_wal(writer) {
            self.pending_checkpoint_bytes.store(0, Ordering::Relaxed);
            true
        } else {
            self.undo.mark_wal_truncate();
            false
        }
    }

    /// Run on the capture worker after notifying the UI of the committed entry.
    pub fn checkpoint_if_needed(&self) {
        if self.undo.needs_wal_truncate() {
            match self.lock_writer() {
                Ok(writer) => {
                    self.run_truncate_wal(&writer);
                }
                Err(error) => eprintln!("Clipmini WAL checkpoint failed: {error}"),
            }
            return;
        }
        if self.pending_checkpoint_bytes.load(Ordering::Relaxed) < 4 * constants::MIB as u32 {
            return;
        }
        let result = self.lock_writer().and_then(|writer| {
            if self.undo.needs_wal_truncate() {
                self.run_truncate_wal(&writer);
                return Ok(());
            }
            let complete = writer.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                Ok(row.get::<_, i64>(0)? == 0 && row.get::<_, i64>(1)? == row.get::<_, i64>(2)?)
            })?;
            if complete {
                self.pending_checkpoint_bytes.store(0, Ordering::Relaxed);
            }
            Ok(())
        });
        if let Err(error) = result {
            eprintln!("Clipmini WAL checkpoint failed: {error}");
        }
    }

    /// For startup preflight, before admitting any writes.
    pub fn set_max_age_days(&self, days: u32) {
        self.max_age_days.store(days, Ordering::Relaxed);
    }

    fn cutoff(&self) -> i64 {
        age_cutoff(
            model::now_millis(),
            self.max_age_days.load(Ordering::Relaxed),
        )
    }

    /// Newest-first metadata, decrypting only the bounded summary column.
    pub fn summaries(&self, limit: usize, offset: usize) -> Result<Vec<EntrySummary>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let conn = self.reader()?;
        let mut stmt = conn.prepare(
            "SELECT id, created_at, source_app, kind, mode,
                    summary_header, summary, size_bytes, has_text
             FROM entries WHERE created_at >= ?1 ORDER BY id DESC",
        )?;
        let mut rows = stmt.query([self.cutoff()])?;

        let mut summaries = Vec::new();
        let mut skip = offset;
        while let Some(row) = rows.next()? {
            let Some(summary) = readable(entry_summary_from_row(row, &self.cipher))? else {
                continue;
            };
            if skip > 0 {
                skip -= 1;
                continue;
            }
            summaries.push(summary);
            if summaries.len() == limit {
                break;
            }
        }
        Ok(summaries)
    }

    pub fn current_high_water_id(&self) -> Result<i64> {
        high_water_id(&*self.reader()?)
    }

    pub fn summaries_snapshot(
        &self,
        limit: usize,
        max_id: Option<i64>,
    ) -> Result<HistorySnapshot<EntrySummary>> {
        let snapshot = self
            .search_in_snapshot(
                limit,
                max_id,
                true,
                |_| (String::new(), |_| true),
                None,
                || true,
            )?
            .expect("uncancellable snapshot");
        Ok(HistorySnapshot {
            rows: snapshot.rows.into_iter().map(|row| row.summary).collect(),
            bound: snapshot.bound,
            sources: snapshot.sources,
        })
    }

    /// All unexpired IDs, newest first, without reading summaries or bodies.
    pub fn existing_ids(&self) -> Result<Vec<i64>> {
        let conn = self.reader()?;
        let mut stmt =
            conn.prepare("SELECT id FROM entries WHERE created_at >= ?1 ORDER BY id DESC")?;
        let rows = stmt.query_map([self.cutoff()], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Returns whether an entry is still present without decrypting its body.
    pub fn exists(&self, id: i64) -> Result<bool> {
        self.contains_all(&[id])
    }

    pub fn contains_all(&self, ids: &[i64]) -> Result<bool> {
        let mut conn = self.reader()?;
        let tx = conn.transaction()?;
        let cutoff = self.cutoff();
        let mut stmt = tx.prepare("SELECT 1 FROM entries WHERE id = ?1 AND created_at >= ?2")?;
        for id in ids {
            if !stmt.exists(params![id, cutoff])? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Loads and decrypts a complete capture.
    ///
    /// Both statements run in one read transaction so a concurrent delete
    /// cannot yield an entry with a partial representation list.
    pub fn load(&self, id: i64) -> Result<Option<Capture>> {
        let mut conn = self.reader()?;
        let tx = conn.transaction()?;
        let entry: Option<(i64, Option<String>, i64)> = tx
            .query_row(
                "SELECT created_at, source_app, mode FROM entries WHERE id = ?1 AND created_at >= ?2",
                params![id, self.cutoff()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((created_at, source_app, mode)) = entry else {
            return Ok(None);
        };
        let mode = SaveMode::from_code(mode).ok_or(Error::Corrupt("invalid save mode"))?;

        let mut stmt = tx.prepare(
            "SELECT uti, header, data FROM representations
             WHERE entry_id = ?1 ORDER BY ord",
        )?;
        let mut rows = stmt.query(params![id])?;

        let mut representations = Vec::new();
        while let Some(row) = rows.next()? {
            let uti: String = row.get(0)?;
            let header = row_blob(row, 1)?;
            let data: Vec<u8> = row.get(2)?;
            let data = self.cipher.open(REPRESENTATION_AAD, header, data)?;
            representations.push(Representation { uti, data });
        }
        drop(rows);
        if representations.is_empty() {
            return Err(Error::Corrupt("entry has no representations"));
        }
        drop(stmt);
        tx.commit()?;

        Ok(Some(Capture {
            created_at,
            source_app,
            mode,
            representations,
        }))
    }

    /// Loads entry metadata and decrypts only the first matching representation
    /// by stored `ord`. Returns an empty `representations` list when `utis` is
    /// empty or none of the requested UTIs exist on the entry.
    pub fn load_first_matching(&self, id: i64, utis: &[&str]) -> Result<Option<Capture>> {
        let mut conn = self.reader()?;
        let tx = conn.transaction()?;
        let entry: Option<(i64, Option<String>, i64)> = tx
            .query_row(
                "SELECT created_at, source_app, mode FROM entries WHERE id = ?1 AND created_at >= ?2",
                params![id, self.cutoff()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((created_at, source_app, mode)) = entry else {
            return Ok(None);
        };
        let mode = SaveMode::from_code(mode).ok_or(Error::Corrupt("invalid save mode"))?;

        let mut representations = Vec::new();
        if !utis.is_empty() {
            let placeholders = std::iter::repeat_n("?", utis.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT uti, header, data FROM representations
                 WHERE entry_id = ?1 AND uti IN ({placeholders}) ORDER BY ord LIMIT 1"
            );
            let params = std::iter::once(&id as &dyn rusqlite::ToSql)
                .chain(utis.iter().map(|uti| uti as &dyn rusqlite::ToSql));
            let mut stmt = tx.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(params))?;
            if let Some(row) = rows.next()? {
                let uti: String = row.get(0)?;
                let header = row_blob(row, 1)?;
                let data: Vec<u8> = row.get(2)?;
                let data = self.cipher.open(REPRESENTATION_AAD, header, data)?;
                representations.push(Representation { uti, data });
            }
        }
        tx.commit()?;

        Ok(Some(Capture {
            created_at,
            source_app,
            mode,
            representations,
        }))
    }

    pub fn delete(&self, id: i64) -> Result<()> {
        self.delete_ids(&[id], i64::MIN, i64::MAX).map(|_| ())
    }

    /// Deletes confirmed entries whose current copy time is in `[start, end]`.
    /// Returns the IDs deleted in the transaction, in input order.
    pub fn delete_ids(&self, ids: &[i64], start: i64, end: i64) -> Result<Vec<i64>> {
        if ids.is_empty() || start > end {
            self.discard_undo();
            return Ok(Vec::new());
        }

        let mut writer = self.lock_privacy_writer()?;
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut deleted = Vec::new();
        {
            let mut delete_entry =
                tx.prepare("DELETE FROM entries WHERE id = ?1 AND created_at BETWEEN ?2 AND ?3")?;
            let mut delete_representations =
                tx.prepare("DELETE FROM representations WHERE entry_id = ?1")?;
            for &id in ids {
                if delete_entry.execute(params![id, start, end])? != 0 {
                    delete_representations.execute([id])?;
                    deleted.push(id);
                }
            }
        }
        tx.commit()?;
        self.forget_mutations(&deleted);
        if !deleted.is_empty() || self.undo.needs_wal_truncate() {
            self.run_truncate_wal(&writer);
        }
        Ok(deleted)
    }

    pub fn clear(&self) -> Result<()> {
        let mut writer = self.lock_privacy_writer()?;
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        delete_all(&tx)?;
        tx.commit()?;
        self.mutations().clear();
        self.run_truncate_wal(&writer);
        Ok(())
    }

    fn mutations(&self) -> MutexGuard<'_, HashMap<i64, u64>> {
        self.mutations.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn forget_mutations(&self, ids: &[i64]) {
        if !ids.is_empty() {
            let mut mutations = self.mutations();
            for id in ids {
                mutations.remove(id);
            }
        }
    }

    pub fn cleanup_candidates_between(
        &self,
        start: i64,
        end: i64,
    ) -> Result<Vec<CleanupCandidate>> {
        self.cleanup_snapshot(Some((start, end)), false)
    }

    /// Includes future timestamps. The platform applies its own path and alias rules.
    pub fn source_cleanup_candidates(&self) -> Result<Vec<CleanupCandidate>> {
        self.cleanup_snapshot(None, true)
    }

    pub fn clear_candidates(&self) -> Result<Vec<CleanupCandidate>> {
        self.cleanup_snapshot(None, false)
    }

    fn cleanup_snapshot(
        &self,
        range: Option<(i64, i64)>,
        sources: bool,
    ) -> Result<Vec<CleanupCandidate>> {
        let mut conn = self.reader()?;
        let tx = conn.transaction()?;
        let sql = if sources {
            "SELECT id, created_at, source_app FROM entries ORDER BY id"
        } else if range.is_some() {
            "SELECT id, created_at, NULL FROM entries WHERE created_at BETWEEN ?1 AND ?2"
        } else {
            "SELECT id, created_at, NULL FROM entries ORDER BY id"
        };
        let mut stmt = tx.prepare(sql)?;
        // Sample before the first SQLite step. A racing refresh can only cause
        // a conservative skip, never attach a newer generation to an older row.
        let generations = self.mutations().clone();
        let mut rows = match range {
            Some((start, end)) => stmt.query([start, end])?,
            None => stmt.query([])?,
        };
        let mut snapshot = Vec::new();
        while let Some(row) = rows.next()? {
            let id = row.get(0)?;
            snapshot.push(CleanupCandidate {
                id,
                created_at: row.get(1)?,
                source_app: row.get(2)?,
                mutation_gen: generations.get(&id).copied().unwrap_or_default(),
            });
        }
        Ok(snapshot)
    }

    /// None indicates cancellation and rollback. Some contains the committed IDs.
    pub fn delete_ids_checked(
        &self,
        snapshot: &[CleanupCandidate],
        should_proceed: impl FnMut() -> bool,
        expected_undo_gen: u64,
        committed: impl FnOnce(&[i64]),
    ) -> Result<Option<Vec<i64>>> {
        self.cleanup_checked(
            snapshot,
            should_proceed,
            expected_undo_gen,
            false,
            committed,
        )
    }

    pub fn clear_checked(
        &self,
        snapshot: &[CleanupCandidate],
        should_proceed: impl FnMut() -> bool,
        expected_undo_gen: u64,
        committed: impl FnOnce(&[i64]),
    ) -> Result<Option<Vec<i64>>> {
        self.cleanup_checked(snapshot, should_proceed, expected_undo_gen, true, committed)
    }

    fn cleanup_checked(
        &self,
        snapshot: &[CleanupCandidate],
        mut should_proceed: impl FnMut() -> bool,
        expected_undo_gen: u64,
        clear: bool,
        committed: impl FnOnce(&[i64]),
    ) -> Result<Option<Vec<i64>>> {
        let mut writer = self.lock_writer()?;
        if !should_proceed() {
            return Ok(None);
        }
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut deleted = Vec::with_capacity(snapshot.len());
        if clear {
            let mut current = tx.prepare("SELECT id, created_at FROM entries ORDER BY id")?;
            let mut rows = current.query([])?;
            let mut index = 0;
            let mut identical = true;
            let mutations = self.mutations();
            while let Some(row) = rows.next()? {
                if index % 128 == 0 && !should_proceed() {
                    return Ok(None);
                }
                let Some(item) = snapshot.get(index) else {
                    identical = false;
                    break;
                };
                if item.id != row.get::<_, i64>(0)?
                    || item.created_at != row.get::<_, i64>(1)?
                    || item.mutation_gen != mutations.get(&item.id).copied().unwrap_or_default()
                {
                    identical = false;
                    break;
                }
                index += 1;
            }
            drop(mutations);
            drop(rows);
            if identical && index == snapshot.len() {
                if !should_proceed() {
                    return Ok(None);
                }
                delete_all(&tx)?;
                deleted.extend(snapshot.iter().map(|item| item.id));
            }
        }
        if deleted.is_empty() && !snapshot.is_empty() {
            let mut entry = tx.prepare("DELETE FROM entries WHERE id = ?1 AND created_at = ?2")?;
            let mut reps = tx.prepare("DELETE FROM representations WHERE entry_id = ?1")?;
            for batch in snapshot.chunks(128) {
                if !should_proceed() {
                    return Ok(None);
                }
                let mutations = self.mutations();
                for item in batch {
                    let generation = mutations.get(&item.id).copied().unwrap_or_default();
                    if generation == item.mutation_gen
                        && entry.execute([item.id, item.created_at])? != 0
                    {
                        reps.execute([item.id])?;
                        deleted.push(item.id);
                    }
                }
            }
        }
        if !should_proceed() {
            return Ok(None);
        }
        tx.commit()?;
        committed(&deleted);
        let discarded = self.discard_undo_through_locked(expected_undo_gen);
        self.forget_mutations(&deleted);
        if !deleted.is_empty() || discarded || self.undo.needs_wal_truncate() {
            self.run_truncate_wal(&writer);
        }
        Ok(Some(deleted))
    }

    /// Counts entries that pruning would remove from the current read snapshot,
    /// including expired entries. Later captures or expirations can change the count.
    pub fn prune_count(&self, retention: &Retention) -> Result<usize> {
        let conn = self.reader()?;
        if retention.keeps_nothing() {
            let count: i64 =
                conn.query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))?;
            return usize::try_from(count).map_err(|_| Error::Corrupt("invalid entry count"));
        }
        Ok(prune_plan(&conn, retention, model::now_millis())?.ids.len())
    }

    pub fn prune_estimate(&self, retention: &Retention) -> Result<PruneEstimate> {
        prune_plan(&*self.reader()?, retention, model::now_millis())
    }

    pub fn prune(&self, retention: &Retention) -> Result<()> {
        self.prune_with_policy(retention, || true, |_| {})
            .map(|_| ())
    }

    pub fn prune_with_policy(
        &self,
        retention: &Retention,
        policy_current: impl Fn() -> bool,
        committed: impl FnOnce(&[i64]),
    ) -> Result<PruneOutcome> {
        self.apply_policy(retention, None, policy_current, || Ok(()), committed)
    }

    /// Persist the settings only after validating the confirmed IDs. Both callbacks
    /// run under the writer. Neither may reenter the writer or wait for the UI.
    pub fn prune_confirmed_plan(
        &self,
        retention: &Retention,
        confirmed: &[i64],
        policy_current: impl Fn() -> bool,
        persist: impl FnOnce() -> Result<()>,
        publish: impl FnOnce(&[i64]),
    ) -> Result<PruneOutcome> {
        self.apply_policy(retention, Some(confirmed), policy_current, persist, publish)
    }

    fn apply_policy(
        &self,
        retention: &Retention,
        confirmed: Option<&[i64]>,
        policy_current: impl Fn() -> bool,
        persist: impl FnOnce() -> Result<()>,
        publish: impl FnOnce(&[i64]),
    ) -> Result<PruneOutcome> {
        let mut writer = self.lock_writer()?;
        if !policy_current() {
            return Ok(PruneOutcome::PolicyStale);
        }
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let plan = prune_plan(&tx, retention, model::now_millis())?;
        if let Some(confirmed) = confirmed {
            let ids: HashSet<_> = confirmed.iter().copied().collect();
            if plan.ids.iter().any(|id| !ids.contains(id)) {
                return Ok(PruneOutcome::NeedsConfirmation(plan));
            }
        }
        persist()?;
        if retention.keeps_nothing() {
            delete_all(&tx)?;
        } else if !plan.ids.is_empty() {
            delete_entries(&tx, plan.ids.iter().copied())?;
        }
        tx.commit()?;
        self.set_max_age_days(retention.max_age_days);
        publish(&plan.ids);
        let discarded = if retention.keeps_nothing() {
            self.discard_undo_locked(u64::MAX)
        } else {
            false
        };
        self.forget_mutations(&plan.ids);
        if !plan.ids.is_empty() || discarded || self.undo.needs_wal_truncate() {
            self.run_truncate_wal(&writer);
        }
        Ok(PruneOutcome::Applied(plan))
    }

    pub fn delete_source(&self, source_app: &str) -> Result<()> {
        let mut writer = self.lock_privacy_writer()?;
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = {
            let mut stmt = tx.prepare("SELECT id FROM entries WHERE source_app = ?1")?;
            let rows = stmt.query_map([source_app], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<i64>>>()?
        };
        delete_entries(&tx, deleted.iter().copied())?;
        tx.commit()?;
        self.forget_mutations(&deleted);
        self.run_truncate_wal(&writer);
        Ok(())
    }

    pub fn usage(&self) -> Result<(usize, u64)> {
        self.usage_and_expiration()
            .map(|usage| (usage.entries, usage.bytes))
    }

    pub fn usage_and_expiration(&self) -> Result<HistoryUsage> {
        let conn = self.reader()?;
        let (count, bytes, oldest): (i64, i64, Option<i64>) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0), MIN(created_at) FROM entries",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let count = usize::try_from(count).map_err(|_| Error::Corrupt("negative entry count"))?;
        let bytes = u64::try_from(bytes).map_err(|_| Error::Corrupt("negative history size"))?;
        let max_age_days = self.max_age_days.load(Ordering::Relaxed);
        let next_expiration = (max_age_days != 0)
            .then(|| {
                let max_age = age_millis(max_age_days);
                oldest.map(|created| created.saturating_add(max_age).saturating_add(1))
            })
            .flatten();
        Ok(HistoryUsage {
            entries: count,
            bytes,
            next_expiration,
        })
    }

    fn lock_writer(&self) -> Result<MutexGuard<'_, Connection>> {
        self.writer
            .lock()
            .map_err(|_| Error::Corrupt("history writer lock poisoned"))
    }

    fn reader(&self) -> Result<Reader<'_>> {
        // Never hold the pool lock during a scan or a caller's search callback.
        let cached = self.readers.lock().unwrap_or_else(|e| e.into_inner()).pop();
        let conn = match cached {
            Some(conn) => conn,
            None => {
                let conn = open_read_only(&self.path)?;
                conn.execute_batch("PRAGMA query_only = ON; PRAGMA cache_size = -512;")?;
                conn
            }
        };
        Ok(Reader {
            conn: Some(conn),
            pool: &self.readers,
        })
    }
}

struct Reader<'a> {
    conn: Option<Connection>,
    pool: &'a Mutex<Vec<Connection>>,
}

impl std::ops::Deref for Reader<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.conn.as_ref().expect("checked-out reader")
    }
}

impl std::ops::DerefMut for Reader<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        self.conn.as_mut().expect("checked-out reader")
    }
}

impl Drop for Reader<'_> {
    fn drop(&mut self) {
        if self.is_autocommit() {
            let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            if pool.len() < 2 {
                pool.push(self.conn.take().expect("checked-out reader"));
            }
        }
    }
}

fn open_read_only(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;
    Ok(conn)
}

fn inspect_existing_file(path: &Path) -> Result<()> {
    match std::fs::metadata(path) {
        Ok(metadata) => {
            if !metadata.is_file() {
                return Err(Error::Io(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    "history path is not a regular file",
                )));
            }
            if metadata.len() == 0 {
                return Ok(());
            }

            let mut file = File::open(path)?;
            let mut header = [0u8; 100];
            match file.read_exact(&mut header) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::UnexpectedEof => {
                    return Err(Error::ForeignDatabase);
                }
                Err(error) => return Err(Error::Io(error)),
            }
            if &header[..16] != SQLITE_MAGIC {
                return Err(Error::ForeignDatabase);
            }

            // SQLite stores user_version as a signed 32-bit integer at offset 60.
            // Defer rejecting it until any non-empty WAL has been checked, since
            // a committed page-one frame in the WAL may update user_version.
            let main_version = i64::from(i32::from_be_bytes([
                header[60], header[61], header[62], header[63],
            ]));
            let version = read_existing_version(path, main_version)?;
            if !(0..=SCHEMA_VERSION).contains(&version) {
                return Err(Error::UnsupportedSchemaVersion { found: version });
            }
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::Io(error)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WalPage1Scan {
    NoPage1,
    MayModifyPage1,
    Unknown,
}

fn wal_checksum(data: &[u8], mut s0: u32, mut s1: u32, big_endian: bool) -> (u32, u32) {
    debug_assert!(data.len().is_multiple_of(8));
    for chunk in data.chunks_exact(8) {
        let (a, b) = if big_endian {
            (
                u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
                u32::from_be_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
            )
        } else {
            (
                u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
                u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
            )
        };
        s0 = s0.wrapping_add(a).wrapping_add(s1);
        s1 = s1.wrapping_add(b).wrapping_add(s0);
    }
    (s0, s1)
}

fn scan_wal_for_page_one(wal_path: &Path) -> std::io::Result<WalPage1Scan> {
    let mut file = File::open(wal_path)?;
    let file_len = file.metadata()?.len();
    if file_len < 32 {
        return Ok(WalPage1Scan::Unknown);
    }
    let mut header = [0u8; 32];
    file.read_exact(&mut header)?;

    let magic = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let big_endian = match magic {
        0x377f_0682 => false,
        0x377f_0683 => true,
        _ => return Ok(WalPage1Scan::Unknown),
    };
    let format_version = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    if format_version != 3_007_000 {
        return Ok(WalPage1Scan::Unknown);
    }
    let page_size = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
    if !(512..=65_536).contains(&page_size) || !page_size.is_power_of_two() {
        return Ok(WalPage1Scan::Unknown);
    }
    let expected_s0 = u32::from_be_bytes([header[24], header[25], header[26], header[27]]);
    let expected_s1 = u32::from_be_bytes([header[28], header[29], header[30], header[31]]);
    let (s0, s1) = wal_checksum(&header[..24], 0, 0, big_endian);
    if s0 != expected_s0 || s1 != expected_s1 {
        return Ok(WalPage1Scan::Unknown);
    }

    let header_salt = &header[16..24];
    let frame_size = 24u64 + u64::from(page_size);
    let mut offset = 32u64;
    let mut frame = [0u8; 24];
    while offset.saturating_add(frame_size) <= file_len {
        file.read_exact(&mut frame)?;
        if &frame[8..16] != header_salt {
            // Remaining frames belong to an older WAL generation.
            break;
        }
        let pgno = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]);
        if pgno == 0 {
            return Ok(WalPage1Scan::Unknown);
        }
        if pgno == 1 {
            return Ok(WalPage1Scan::MayModifyPage1);
        }
        offset += frame_size;
        if offset.saturating_add(frame_size) <= file_len {
            file.seek(SeekFrom::Start(offset))?;
        }
    }
    Ok(WalPage1Scan::NoPage1)
}

fn read_existing_version(path: &Path, main_version: i64) -> Result<i64> {
    fn read(path: &Path) -> Result<i64> {
        Ok(open_read_only(path)?.query_row("PRAGMA user_version", [], |row| row.get(0))?)
    }

    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    match fs::metadata(&wal) {
        Ok(metadata) if metadata.len() > 0 => {}
        Ok(_) => return Ok(main_version),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(main_version),
        Err(error) => return Err(error.into()),
    }

    // Scan WAL frame headers in read-only mode without reading payload bytes or
    // touching shared memory. Only copy the WAL to temp if an active frame may
    // modify page one or the WAL header/frame format is unrecognized.
    match scan_wal_for_page_one(Path::new(&wal)) {
        Ok(WalPage1Scan::NoPage1) => return Ok(main_version),
        Ok(WalPage1Scan::MayModifyPage1 | WalPage1Scan::Unknown) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return read(path),
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => {}
        Err(error) => return Err(error.into()),
    }

    // Even a read-only WAL reader can create or update the shared-memory index.
    // Let SQLite replay committed frames privately. user_version needs only
    // page one of the main file (at most 64 KiB), even for a large history.
    let dir = std::env::temp_dir().join(format!("clipmini-version-{:016x}", getrandom::u64()?));
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir)?;
    let version = (|| {
        let probe = dir.join("probe.db");
        std::io::copy(
            &mut File::open(path)?.take(64 * constants::KIB),
            &mut File::create(&probe)?,
        )?;
        // Only a disappearing source WAL means another connection may have
        // finished checkpointing. Propagate failures creating the private copy.
        let mut source = match File::open(&wal) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return read(path),
            Err(error) => return Err(error.into()),
        };
        std::io::copy(&mut source, &mut File::create(dir.join("probe.db-wal"))?)?;
        read(&probe)
    })();
    // Temp cleanup can fail transiently (e.g. AV scanner lock on Windows); do
    // not block opening a valid database or mask a real schema version error.
    if let Err(error) = fs::remove_dir_all(&dir) {
        eprintln!("Could not remove history version probe: {error}");
    }
    version
}

fn ensure_empty_database(conn: &Connection) -> Result<()> {
    let objects: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_schema WHERE name NOT LIKE 'sqlite_autoindex_%'",
        [],
        |row| row.get(0),
    )?;
    if objects != 0 {
        return Err(Error::ForeignDatabase);
    }
    Ok(())
}

fn init_schema(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute_batch(ENTRIES_SQL)?;
    tx.execute_batch(REPRESENTATIONS_SQL)?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

const SUMMARY_COMPLETE_BACKFILL_WHERE: &str = "\
    summary_complete = 0
    AND has_text = 1
    AND LENGTH(summary) < 512
    AND (
        SELECT COUNT(*) FROM representations r
        WHERE r.entry_id = entries.id
          AND r.uti IN (
              'public.utf8-plain-text',
              'public.utf16-plain-text',
              'public.utf16-external-plain-text',
              'public.plain-text',
              'NSStringPboardType'
          )
    ) = 1
    AND EXISTS (
        SELECT 1 FROM representations r
        WHERE r.entry_id = entries.id
          AND r.uti IN (
              'public.utf8-plain-text',
              'public.plain-text',
              'NSStringPboardType'
          )
          AND LENGTH(r.data) <= 4096
          AND LENGTH(r.data) = LENGTH(entries.summary)
    )";

fn backfill_summary_complete(tx: &Connection) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE entries SET summary_complete = 1 WHERE {SUMMARY_COMPLETE_BACKFILL_WHERE}"
        ),
        [],
    )?;
    Ok(())
}

fn maybe_backfill_summary_complete(conn: &mut Connection) -> Result<()> {
    let needs_backfill: bool = conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM entries WHERE {SUMMARY_COMPLETE_BACKFILL_WHERE})"),
        [],
        |row| row.get(0),
    )?;
    if needs_backfill {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        backfill_summary_complete(&tx)?;
        tx.commit()?;
    }
    Ok(())
}

fn migrate_entries(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version == SCHEMA_VERSION {
        return Ok(());
    }
    match version {
        1 => {
            tx.execute_batch("ALTER TABLE entries RENAME TO old_entries;")?;
            tx.execute_batch(ENTRIES_SQL)?;
            tx.execute_batch(
                "INSERT INTO entries
                    (id, created_at, kind, source_app, mode, summary_header, summary, size_bytes, has_text)
                 SELECT id, created_at, kind, source_app, mode, summary_header, summary, size_bytes, has_text
                 FROM old_entries;
                 DROP TABLE old_entries;",
            )?;
        }
        2 => {
            tx.execute_batch(
                "ALTER TABLE entries ADD COLUMN summary_complete INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        _ => return Err(Error::UnsupportedSchemaVersion { found: version }),
    }
    backfill_summary_complete(&tx)?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

fn validate_schema(conn: &Connection, version: i64) -> Result<()> {
    let objects: Vec<(String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT type, name FROM sqlite_schema
             WHERE name NOT LIKE 'sqlite_autoindex_%' ORDER BY type, name",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut tables = vec!["entries", "representations"];
    if version >= 2 {
        tables.push("sqlite_sequence");
    }
    if !objects
        .iter()
        .map(|(kind, name)| (kind.as_str(), name.as_str()))
        .eq(tables.into_iter().map(|name| ("table", name)))
    {
        return Err(Error::Corrupt("unexpected database schema"));
    }

    let entry_columns = if version == SCHEMA_VERSION {
        ENTRY_COLUMNS
    } else {
        ENTRY_COLUMNS_V2
    };
    validate_columns(conn, "entries", entry_columns)?;
    validate_columns(conn, "representations", REPRESENTATION_COLUMNS)?;
    Ok(())
}

fn validate_columns(conn: &Connection, table: &str, expected: &[&str]) -> Result<()> {
    let columns: Vec<String> = {
        let sql = format!("PRAGMA table_info({table})");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    if columns.len() != expected.len()
        || columns
            .iter()
            .zip(expected)
            .any(|(actual, wanted)| actual.as_str() != *wanted)
    {
        return Err(Error::Corrupt("unexpected table columns"));
    }
    Ok(())
}

fn verify_key(conn: &Connection, cipher: &Cipher) -> Result<()> {
    let mut stmt = conn.prepare("SELECT summary_header, summary FROM entries ORDER BY id DESC")?;
    let mut rows = stmt.query([])?;
    let mut failure = None;
    while let Some(row) = rows.next()? {
        let header = row_blob(row, 0)?;
        match decrypt_summary(cipher, header, row.get(1)?) {
            Ok(_) => return Ok(()),
            Err(error @ (Error::Decryption | Error::Corrupt(_))) => failure = Some(error),
            Err(error) => return Err(error),
        }
    }
    failure.map_or(Ok(()), Err)
}

fn from_sql_err(row: &Row<'_>, index: usize, err: rusqlite::types::FromSqlError) -> Error {
    let col_name = row.as_ref().column_name(index).unwrap_or("").to_owned();
    let ty = row
        .get_ref(index)
        .map_or(rusqlite::types::Type::Null, |v| v.data_type());
    match err {
        rusqlite::types::FromSqlError::InvalidType => {
            rusqlite::Error::InvalidColumnType(index, col_name, ty).into()
        }
        other => rusqlite::Error::FromSqlConversionFailure(index, ty, Box::new(other)).into(),
    }
}

fn row_blob<'a>(row: &'a Row<'_>, index: usize) -> Result<&'a [u8]> {
    row.get_ref(index)?
        .as_blob()
        .map_err(|err| from_sql_err(row, index, err))
}

fn row_str<'a>(row: &'a Row<'_>, index: usize) -> Result<&'a str> {
    row.get_ref(index)?
        .as_str()
        .map_err(|err| from_sql_err(row, index, err))
}

// Browsing and duplicate detection can skip a damaged record. Opening the
// store still requires key verification, and explicit loads report the error.
fn readable<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(
            Error::Decryption
            | Error::Corrupt(_)
            | Error::Sqlite(rusqlite::Error::InvalidColumnType(..)),
        ) => Ok(None),
        Err(error) => Err(error),
    }
}

fn enable_wal(conn: &Connection) -> Result<()> {
    let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(Error::Corrupt("could not enable WAL journal mode"));
    }
    // Keep automatic checkpointing as a backstop for non-capture writes. A
    // normal large capture can publish its committed WAL before copying pages.
    let page_size: u32 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    let pages = 96 * constants::MIB / u64::from(page_size);
    conn.execute_batch(&format!(
        "PRAGMA synchronous = NORMAL; PRAGMA secure_delete = ON;
         PRAGMA cache_size = -512; PRAGMA wal_autocheckpoint = {pages};"
    ))?;
    // Attach the WAL on the writer before the first read-only connection.
    conn.query_row("PRAGMA user_version", [], |_| Ok(()))?;
    Ok(())
}

fn truncate_wal(conn: &Connection) -> bool {
    // Deletion is already committed. Active snapshots may defer truncation.
    match conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        let busy: i64 = row.get(0)?;
        let log: i64 = row.get(1)?;
        let checkpointed: i64 = row.get(2)?;
        Ok(busy == 0 && (log <= 0 || checkpointed == log))
    }) {
        Ok(complete) => complete,
        Err(error) => {
            eprintln!("Clipmini WAL checkpoint failed: {error}");
            false
        }
    }
}

fn decrypt_summary(cipher: &Cipher, header: &[u8], ciphertext: Vec<u8>) -> Result<String> {
    if ciphertext.len() > constants::SUMMARY_PREFIX_BYTES {
        return Err(Error::Corrupt("summary exceeds its bound"));
    }
    let plaintext = cipher.open(SUMMARY_AAD, header, ciphertext)?;
    if plaintext.len() > constants::SUMMARY_PREFIX_BYTES {
        return Err(Error::Corrupt("summary exceeds its bound"));
    }
    String::from_utf8(plaintext).map_err(|_| Error::Corrupt("summary is not valid UTF-8"))
}

fn is_summary_complete(representations: &[Representation], summary: &str) -> bool {
    if summary.chars().count() >= constants::SUMMARY_MAX_CHARS {
        return false;
    }
    let mut plain = representations
        .iter()
        .filter(|rep| model::is_plain_text_uti(&rep.uti));
    let Some(first) = plain.next() else {
        return false;
    };
    plain.next().is_none() && first.data.len() <= constants::SUMMARY_PREFIX_BYTES
}

fn search_entry_from_row(row: &Row<'_>, cipher: &Cipher) -> Result<(EntrySummary, bool)> {
    let summary = entry_summary_from_row(row, cipher)?;
    let summary_complete = match row.get::<_, i64>(9)? {
        0 => false,
        1 => true,
        _ => return Err(Error::Corrupt("invalid summary_complete flag")),
    };
    Ok((summary, summary_complete))
}

fn entry_summary_from_row(row: &Row<'_>, cipher: &Cipher) -> Result<EntrySummary> {
    let id: i64 = row.get(0)?;
    let created_at: i64 = row.get(1)?;
    let source_app: Option<String> = row.get(2)?;
    let kind: i64 = row.get(3)?;
    let mode: i64 = row.get(4)?;
    let header = row_blob(row, 5)?;
    let summary: Vec<u8> = row.get(6)?;
    let size_bytes: i64 = row.get(7)?;
    let has_text: i64 = row.get(8)?;

    let kind = EntryKind::from_code(kind).ok_or(Error::Corrupt("invalid entry kind"))?;
    let mode = SaveMode::from_code(mode).ok_or(Error::Corrupt("invalid save mode"))?;
    let size_bytes =
        u64::try_from(size_bytes).map_err(|_| Error::Corrupt("negative entry size"))?;
    let has_text = match has_text {
        0 => false,
        1 => true,
        _ => return Err(Error::Corrupt("invalid has_text flag")),
    };
    let summary = decrypt_summary(cipher, header, summary)?;

    Ok(EntrySummary {
        id,
        created_at,
        source_app,
        kind,
        mode,
        summary,
        size_bytes,
        has_text,
    })
}

fn age_millis(days: u32) -> i64 {
    i64::from(days).saturating_mul(MILLIS_PER_DAY)
}

fn age_cutoff(now_ms: i64, max_age_days: u32) -> i64 {
    if max_age_days == 0 {
        i64::MIN
    } else {
        now_ms.saturating_sub(age_millis(max_age_days))
    }
}

fn latest_duplicate(
    tx: &Transaction<'_>,
    cipher: &Cipher,
    cutoff: i64,
    source_app: Option<&str>,
    mode: SaveMode,
    meta: &model::CaptureMeta,
    representations: &[Representation],
) -> Result<Option<i64>> {
    let id = {
        let mut stmt = tx.prepare(
            "SELECT id, kind, source_app, mode, summary_header, summary
             FROM entries WHERE created_at >= ?1 ORDER BY id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query([cutoff])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        if row.get::<_, i64>(1)? != meta.kind.code()
            || row.get::<_, i64>(3)? != mode.code()
            || row.get::<_, Option<String>>(2)?.as_deref() != source_app
        {
            return Ok(None);
        }
        let header = row_blob(row, 4)?;
        let Some(previous) = readable(decrypt_summary(cipher, header, row.get(5)?))? else {
            return Ok(None);
        };
        // A different prefix rules out equality before reading a large blob.
        // Older summaries may stop at the first malformed character.
        if !meta.summary.starts_with(&previous) {
            return Ok(None);
        }
        row.get::<_, i64>(0)?
    };

    let metadata: Vec<(String, i64)> = {
        let mut stmt = tx.prepare(
            "SELECT uti, LENGTH(data) FROM representations
             WHERE entry_id = ?1 ORDER BY ord",
        )?;
        let rows = stmt.query_map(params![id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    if metadata.len() != representations.len() {
        return Ok(None);
    }
    for ((uti, len), rep) in metadata.iter().zip(representations) {
        let len =
            usize::try_from(*len).map_err(|_| Error::Corrupt("negative representation size"))?;
        if uti.as_str() != rep.uti.as_str() || len != rep.data.len() {
            return Ok(None);
        }
    }

    let mut stmt = tx.prepare(
        "SELECT uti, header, data FROM representations
         WHERE entry_id = ?1 ORDER BY ord",
    )?;
    let mut rows = stmt.query(params![id])?;
    let mut index = 0usize;
    while let Some(row) = rows.next()? {
        let uti = row_str(row, 0)?;
        let header = row_blob(row, 1)?;
        let data: Vec<u8> = row.get(2)?;
        let rep = representations
            .get(index)
            .ok_or(Error::Corrupt("representation count changed"))?;
        if uti != rep.uti {
            return Ok(None);
        }
        let plaintext = readable(cipher.open(REPRESENTATION_AAD, header, data))?;
        if plaintext.as_ref() != Some(&rep.data) {
            return Ok(None);
        }
        index += 1;
    }
    if index != representations.len() {
        return Ok(None);
    }

    Ok(Some(id))
}

fn high_water_id(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT MAX(COALESCE((SELECT MAX(id) FROM entries), 0),
        COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'entries'), 0))",
        [],
        |row| row.get(0),
    )?)
}

fn entry_exists(tx: &Transaction<'_>, id: i64) -> Result<bool> {
    let exists: Option<i64> = tx
        .query_row("SELECT 1 FROM entries WHERE id = ?1", params![id], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(exists.is_some())
}

fn delete_entries(tx: &Transaction<'_>, ids: impl Iterator<Item = i64>) -> Result<()> {
    let mut delete_representations =
        tx.prepare("DELETE FROM representations WHERE entry_id = ?1")?;
    let mut delete_entry = tx.prepare("DELETE FROM entries WHERE id = ?1")?;
    for id in ids {
        delete_representations.execute([id])?;
        delete_entry.execute([id])?;
    }
    Ok(())
}

fn delete_all(tx: &Transaction<'_>) -> Result<bool> {
    let reps = tx.execute("DELETE FROM representations", [])?;
    let entries = tx.execute("DELETE FROM entries", [])?;
    Ok(reps > 0 || entries > 0)
}

fn prune_tx(tx: &Transaction<'_>, retention: &Retention, now_ms: i64) -> Result<Vec<i64>> {
    let ids = prune_plan(tx, retention, now_ms)?.ids;
    if !ids.is_empty() {
        delete_entries(tx, ids.iter().copied())?;
    }
    Ok(ids)
}

fn prune_plan(conn: &Connection, retention: &Retention, now_ms: i64) -> Result<PruneEstimate> {
    if retention.max_entries == 0 && retention.max_age_days == 0 && retention.max_bytes.is_none() {
        return Ok(PruneEstimate::default());
    }
    let cutoff = age_cutoff(now_ms, retention.max_age_days);
    let mut slots = if retention.max_entries == 0 {
        usize::MAX
    } else {
        retention.max_entries
    };
    let mut remaining = retention.max_bytes.unwrap_or(u64::MAX);
    let mut plan = PruneEstimate::default();
    let mut stmt =
        conn.prepare("SELECT id, created_at, size_bytes FROM entries ORDER BY id DESC")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, i64>(1)? < cutoff {
            plan.expired_count += 1;
        } else if retention.keeps_nothing() {
            plan.oversize_count += 1;
        } else if slots == 0 {
            plan.excess_count += 1;
        } else {
            let size = if retention.max_bytes.is_some() {
                u64::try_from(row.get::<_, i64>(2)?)
                    .map_err(|_| Error::Corrupt("negative entry size"))?
            } else {
                0
            };
            if retention.max_bytes.is_some_and(|limit| size > limit) {
                // Oversized entries do not consume slots or block smaller, older entries.
                plan.oversize_count += 1;
            } else if size > remaining {
                slots = 0;
                plan.excess_count += 1;
            } else {
                remaining -= size;
                slots -= 1;
                continue;
            }
        }
        plan.ids.push(row.get(0)?);
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        UTI_HTML, UTI_PNG, UTI_UTF16_EXTERNAL_PLAIN_TEXT, UTI_UTF16_PLAIN_TEXT, UTI_UTF8_PLAIN_TEXT,
    };
    use rusqlite::params;
    use std::fs;

    pub(super) struct TempDb {
        pub(super) dir: PathBuf,
        path: PathBuf,
    }

    impl TempDb {
        pub(super) fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "clipmini-history-test-{}-{next}",
                std::process::id()
            ));
            fs::remove_dir_all(&dir).ok();
            fs::create_dir_all(&dir).expect("create temp history dir");
            let path = dir.join("history.db");
            Self { dir, path }
        }

        pub(super) fn open(&self) -> History {
            History::open(&self.path, [0x5A; 32]).expect("open history")
        }

        pub(super) fn raw(&self) -> Connection {
            Connection::open(&self.path).expect("open raw history")
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.dir).ok();
        }
    }

    fn rep(uti: &str, data: Vec<u8>) -> Representation {
        Representation {
            uti: uti.to_owned(),
            data,
        }
    }

    fn capture(
        created_at: i64,
        source_app: Option<&str>,
        mode: SaveMode,
        representations: Vec<Representation>,
    ) -> Capture {
        Capture {
            created_at,
            source_app: source_app.map(ToOwned::to_owned),
            mode,
            representations,
        }
    }

    fn prune_at(history: &History, retention: &Retention, now_ms: i64) {
        let mut writer = history.lock_writer().expect("lock writer");
        let tx = writer
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .expect("begin prune");
        prune_tx(&tx, retention, now_ms).expect("prune");
        tx.commit().expect("commit prune");
    }

    fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }

    #[test]
    fn history_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<History>();
    }

    #[test]
    fn round_trip_preserves_bytes_across_modes_and_representations() {
        let db = TempDb::new();
        let history = db.open();
        let retention = Retention::default();
        let epoch = std::sync::atomic::AtomicU64::new(1);
        let now = crate::model::now_millis();

        let utf8_text = "标题\t值\n中文 😀 \"quoted\"".as_bytes().to_vec();
        let html = b"<b>rich</b>".to_vec();
        let rich_id = history
            .save(
                capture(
                    now,
                    Some("com.apple.TextEdit"),
                    SaveMode::Standard,
                    vec![
                        rep(UTI_UTF8_PLAIN_TEXT, utf8_text.clone()),
                        rep(UTI_HTML, html.clone()),
                    ],
                ),
                &retention,
                1,
                &epoch,
            )
            .expect("save rich")
            .expect("rich id");

        let long_text: String = "ab".repeat(5_000);
        let table_id = history
            .save(
                capture(
                    now + 1,
                    None,
                    SaveMode::TableText,
                    vec![rep(UTI_UTF8_PLAIN_TEXT, long_text.as_bytes().to_vec())],
                ),
                &retention,
                1,
                &epoch,
            )
            .expect("save table")
            .expect("table id");

        let mut utf16 = vec![0xFF, 0xFE];
        for unit in "折行\t表".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        let text_id = history
            .save(
                capture(
                    now + 2,
                    None,
                    SaveMode::TextOnly,
                    vec![rep(UTI_UTF16_PLAIN_TEXT, utf16.clone())],
                ),
                &retention,
                1,
                &epoch,
            )
            .expect("save utf16")
            .expect("utf16 id");

        let png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3];
        let image_id = history
            .save(
                capture(
                    now + 3,
                    None,
                    SaveMode::Standard,
                    vec![rep(UTI_PNG, png.clone())],
                ),
                &retention,
                1,
                &epoch,
            )
            .expect("save image")
            .expect("image id");

        let rich = history.load(rich_id).expect("load").expect("rich exists");
        assert_eq!(rich.mode, SaveMode::Standard);
        assert_eq!(rich.created_at, now);
        assert_eq!(rich.source_app.as_deref(), Some("com.apple.TextEdit"));
        assert_eq!(rich.representations.len(), 2);
        assert_eq!(rich.representations[0].uti, UTI_UTF8_PLAIN_TEXT);
        assert_eq!(rich.representations[0].data, utf8_text);
        assert_eq!(rich.representations[1].uti, UTI_HTML);
        assert_eq!(rich.representations[1].data, html);

        let table = history.load(table_id).expect("load").expect("table");
        assert_eq!(table.mode, SaveMode::TableText);
        assert_eq!(
            table.representations[0].data.as_slice(),
            long_text.as_bytes()
        );

        let text = history.load(text_id).expect("load").expect("text");
        assert_eq!(text.mode, SaveMode::TextOnly);
        assert_eq!(text.representations[0].data, utf16);

        let image = history.load(image_id).expect("load").expect("image");
        assert_eq!(image.representations[0].data, png);

        let summaries = history.summaries(10, 0).expect("summaries");
        assert_eq!(summaries.len(), 4);
        assert_eq!(summaries[0].id, image_id);
        assert_eq!(summaries[0].kind, EntryKind::Image);
        assert!(!summaries[0].has_text);
        assert_eq!(summaries[0].summary, "");
        assert_eq!(summaries[0].size_bytes, png.len() as u64);

        assert_eq!(summaries[1].id, text_id);
        assert_eq!(summaries[1].kind, EntryKind::Text);
        assert!(summaries[1].has_text);
        assert_eq!(summaries[1].summary, "折行\t表");
        assert_eq!(
            summaries[1].size_bytes,
            (utf16.len() + summaries[1].summary.len()) as u64
        );

        assert_eq!(summaries[2].id, table_id);
        assert_eq!(summaries[2].kind, EntryKind::Text);
        assert_eq!(
            summaries[2].summary.chars().count(),
            crate::constants::SUMMARY_MAX_CHARS
        );
        assert_eq!(
            summaries[2].summary,
            &long_text[..crate::constants::SUMMARY_MAX_CHARS]
        );
        assert_eq!(
            summaries[2].size_bytes,
            (long_text.len() + summaries[2].summary.len()) as u64
        );

        assert_eq!(summaries[3].id, rich_id);
        assert_eq!(summaries[3].kind, EntryKind::RichText);
        assert!(summaries[3].has_text);
        assert_eq!(
            summaries[3].summary,
            std::str::from_utf8(&utf8_text).expect("utf8")
        );
        assert_eq!(
            summaries[3].size_bytes,
            (utf8_text.len() + html.len() + summaries[3].summary.len()) as u64
        );

        let page = history.summaries(2, 1).expect("page");
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].id, text_id);
        assert_eq!(page[1].id, table_id);
        assert!(history.summaries(0, 0).expect("empty").is_empty());

        let (count, bytes) = history.usage().expect("usage");
        assert_eq!(count, 4);
        assert_eq!(
            bytes,
            summaries.iter().map(|item| item.size_bytes).sum::<u64>()
        );
    }

    #[test]
    fn merges_only_consecutive_exact_duplicates() {
        let db = TempDb::new();
        let history = db.open();
        let retention = Retention::default();
        let epoch = std::sync::atomic::AtomicU64::new(1);
        let now = crate::model::now_millis();

        let sample = |created_at, source: Option<&str>| {
            capture(
                created_at,
                source,
                SaveMode::TableText,
                vec![rep(UTI_UTF8_PLAIN_TEXT, b"same\ttext".to_vec())],
            )
        };

        let first = history
            .save(sample(now, Some("com.apple.Excel")), &retention, 1, &epoch)
            .expect("first save")
            .expect("first id");
        assert_eq!(
            history
                .save(
                    sample(now + 5_000, Some("com.apple.Excel")),
                    &retention,
                    1,
                    &epoch
                )
                .expect("duplicate save"),
            None
        );

        let summaries = history.summaries(10, 0).expect("summaries");
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, first);
        assert_eq!(summaries[0].created_at, now + 5_000);
        assert_eq!(
            history
                .load(first)
                .expect("load")
                .expect("exists")
                .representations[0]
                .data
                .as_slice(),
            b"same\ttext".as_slice()
        );

        assert!(history
            .save(
                sample(now + 6_000, Some("com.apple.Safari")),
                &retention,
                1,
                &epoch
            )
            .expect("different source")
            .is_some());

        let different = capture(
            now + 7_000,
            Some("com.apple.Excel"),
            SaveMode::TableText,
            vec![rep(UTI_UTF8_PLAIN_TEXT, b"other".to_vec())],
        );
        history
            .save(different, &retention, 1, &epoch)
            .expect("different content")
            .expect("different id");

        assert!(history
            .save(
                sample(now + 8_000, Some("com.apple.Excel")),
                &retention,
                1,
                &epoch
            )
            .expect("non-consecutive duplicate")
            .is_some());
        assert_eq!(history.usage().expect("usage").0, 4);

        let raw = db.raw();
        let representation_rows: i64 = raw
            .query_row("SELECT COUNT(*) FROM representations", [], |row| row.get(0))
            .expect("count representations");
        assert_eq!(representation_rows, 4);
    }

    #[test]
    fn inspect_capture_allows_payloads_above_finite_configurable_limit() {
        let over_limit = usize::try_from(crate::constants::MAX_CONFIGURABLE_CAPTURE_BYTES)
            .expect("limit fits usize")
            + 1;
        let text_meta = model::inspect_capture(
            &[rep(UTI_UTF8_PLAIN_TEXT, vec![b'a'; over_limit])],
            SaveMode::TextOnly,
        )
        .expect("unlimited text capture");
        assert_eq!(text_meta.kind, EntryKind::Text);
        assert!(text_meta.has_text);
        assert_eq!(
            text_meta.charged_bytes,
            over_limit as u64 + text_meta.summary.len() as u64
        );

        let half_a = over_limit / 2;
        let half_b = over_limit - half_a;
        let rich_meta = model::inspect_capture(
            &[
                rep(UTI_UTF8_PLAIN_TEXT, vec![b'a'; half_a]),
                rep(UTI_HTML, vec![b'b'; half_b]),
            ],
            SaveMode::Standard,
        )
        .expect("unlimited standard capture");
        assert_eq!(rich_meta.kind, EntryKind::RichText);
        assert!(rich_meta.has_text);
        assert_eq!(
            rich_meta.charged_bytes,
            over_limit as u64 + rich_meta.summary.len() as u64
        );

        let rejected = model::inspect_capture(
            &[rep(UTI_HTML, b"<b>rich</b>".to_vec())],
            SaveMode::TextOnly,
        );
        assert!(rejected.is_err());
    }

    #[test]
    fn unlimited_history_keeps_entries_above_the_former_byte_cap() {
        let db = TempDb::new();
        let history = db.open();
        let epoch = AtomicU64::new(1);
        let retention = Retention::default();
        assert_eq!(retention.max_bytes, None);
        let save = |value| {
            let entry = capture(
                crate::model::now_millis(),
                None,
                SaveMode::TextOnly,
                vec![rep(UTI_UTF8_PLAIN_TEXT, vec![value])],
            );
            history.save(entry, &retention, 1, &epoch).unwrap().unwrap()
        };
        for value in b'a'..=b'd' {
            save(value);
        }
        // Exercise the actual pruning query without encrypting hundreds of MiB.
        let raw = db.raw();
        raw.execute(
            "UPDATE entries SET size_bytes = ?1",
            [64 * crate::constants::MIB as i64],
        )
        .unwrap();
        save(b'e');
        history.prune(&retention).unwrap();
        assert_eq!(
            history.usage().unwrap(),
            (5, 256 * crate::constants::MIB + 2)
        );
    }

    #[test]
    fn retention_count_and_bytes_use_exact_boundaries() {
        let db = TempDb::new();
        let history = db.open();
        let epoch = std::sync::atomic::AtomicU64::new(1);
        let setup = Retention {
            max_entries: 10,
            max_age_days: 100_000,
            max_bytes: None,
        };
        let now = crate::model::now_millis();
        let mut ids = Vec::new();
        for (index, len) in [10usize, 20, 30].into_iter().enumerate() {
            let value = u8::try_from(index).expect("small index") + b'a';
            let id = history
                .save(
                    capture(
                        now + i64::try_from(index).expect("small index"),
                        None,
                        SaveMode::TextOnly,
                        vec![rep(UTI_UTF8_PLAIN_TEXT, vec![value; len])],
                    ),
                    &setup,
                    1,
                    &epoch,
                )
                .expect("setup save")
                .expect("setup id");
            ids.push(id);
        }

        let sizes: Vec<u64> = history
            .summaries(10, 0)
            .expect("summaries")
            .iter()
            .map(|item| item.size_bytes)
            .collect();
        assert_eq!(sizes, vec![60, 40, 20]);

        prune_at(
            &history,
            &Retention {
                max_entries: 3,
                max_age_days: 7,
                max_bytes: None,
            },
            now,
        );
        assert_eq!(history.usage().expect("usage").0, 3);

        prune_at(
            &history,
            &Retention {
                max_entries: 4,
                max_age_days: 7,
                max_bytes: None,
            },
            now,
        );
        assert_eq!(history.usage().expect("usage").0, 3);

        prune_at(
            &history,
            &Retention {
                max_entries: 2,
                max_age_days: 7,
                max_bytes: None,
            },
            now,
        );
        assert_eq!(history.usage().expect("usage").0, 2);
        let remaining = history.summaries(10, 0).expect("summaries");
        assert_eq!(remaining[0].id, ids[2]);
        assert_eq!(remaining[1].id, ids[1]);

        let byte_db = TempDb::new();
        let byte_history = byte_db.open();
        let mut byte_ids = Vec::new();
        for (index, len) in [10usize, 20, 30].into_iter().enumerate() {
            let value = u8::try_from(index).expect("small index") + b'a';
            let id = byte_history
                .save(
                    capture(
                        now + i64::try_from(index).expect("small index"),
                        None,
                        SaveMode::TextOnly,
                        vec![rep(UTI_UTF8_PLAIN_TEXT, vec![value; len])],
                    ),
                    &setup,
                    1,
                    &epoch,
                )
                .expect("setup save")
                .expect("setup id");
            byte_ids.push(id);
        }

        prune_at(
            &byte_history,
            &Retention {
                max_entries: 10,
                max_age_days: 7,
                max_bytes: Some(120),
            },
            now,
        );
        assert_eq!(byte_history.usage().expect("usage").0, 3);

        prune_at(
            &byte_history,
            &Retention {
                max_entries: 10,
                max_age_days: 7,
                max_bytes: Some(100),
            },
            now,
        );
        assert_eq!(byte_history.usage().expect("usage").0, 2);
        assert!(byte_history.load(byte_ids[0]).expect("load").is_none());

        prune_at(
            &byte_history,
            &Retention {
                max_entries: 10,
                max_age_days: 7,
                max_bytes: Some(99),
            },
            now,
        );
        assert_eq!(byte_history.usage().expect("usage").0, 1);
        assert!(byte_history.load(byte_ids[1]).expect("load").is_none());
        assert!(byte_history.load(byte_ids[2]).expect("load").is_some());
    }

    #[test]
    fn prune_count_matches_cleanup_without_changing_history_or_expiration() {
        let db = TempDb::new();
        let history = db.open();
        let oldest = save_search_text(&history, None, "a");
        let first = save_search_text(&history, None, "bb");
        let expired = save_search_text(&history, None, "ccc");
        let second = save_search_text(&history, None, "dd");
        let oversized = save_search_text(&history, None, "eeeee");
        db.raw()
            .execute(
                "UPDATE entries SET created_at = ?1 WHERE id = ?2",
                [model::now_millis() - 2 * MILLIS_PER_DAY, expired],
            )
            .unwrap();

        let before = history.usage_and_expiration().unwrap();
        let policy = Retention {
            max_entries: 2,
            max_age_days: 1,
            max_bytes: Some(8),
        };
        assert_eq!(history.prune_count(&Retention::default()).unwrap(), 0);
        assert_eq!(history.prune_count(&policy).unwrap(), 3);
        assert_eq!(history.usage().unwrap(), (before.entries, before.bytes));
        assert_eq!(
            history.usage_and_expiration().unwrap().next_expiration,
            before.next_expiration
        );
        assert!(history
            .contains_all(&[oldest, first, expired, second, oversized])
            .unwrap());

        history.prune(&policy).unwrap();
        assert_eq!(history.usage().unwrap(), (2, 8));
        assert!(history.contains_all(&[first, second]).unwrap());
        assert_eq!(history.prune_count(&policy).unwrap(), 0);
        let bodies: i64 = db
            .raw()
            .query_row("SELECT COUNT(*) FROM representations", [], |row| row.get(0))
            .unwrap();
        assert_eq!(bodies, 2);
    }

    #[test]
    fn retention_charges_summary_and_preserves_the_newest_prefix() {
        let db = TempDb::new();
        let history = db.open();
        let oldest = save_search_text(&history, None, "a");
        let middle = save_search_text(&history, None, "bb");
        let newest = save_search_text(&history, None, "ccc");
        let policy = Retention {
            max_bytes: Some(8),
            ..Retention::default()
        };
        let oversized = capture(
            model::now_millis(),
            None,
            SaveMode::TextOnly,
            vec![rep(UTI_UTF8_PLAIN_TEXT, b"12345".to_vec())],
        );
        assert_eq!(
            history
                .save(oversized, &policy, 0, &Default::default())
                .unwrap(),
            None
        );
        assert!(history.contains_all(&[oldest, middle, newest]).unwrap());
        assert_eq!(history.usage().unwrap(), (3, 12));
        assert_eq!(history.prune_count(&policy).unwrap(), 2);
        history.prune(&policy).unwrap();
        assert_eq!(history.usage().unwrap(), (1, 6));
        assert!(history.load(newest).unwrap().is_some());
    }

    #[test]
    fn retention_age_uses_a_strict_cutoff() {
        let db = TempDb::new();
        let history = db.open();
        let epoch = std::sync::atomic::AtomicU64::new(1);
        let setup = Retention {
            max_entries: 10,
            max_age_days: 100_000,
            max_bytes: None,
        };
        let now = 1_700_000_000_000i64;
        let days = 7u32;
        let cutoff = now - i64::from(days) * MILLIS_PER_DAY;

        let mut ids = Vec::new();
        for (index, created_at) in [cutoff - 1, cutoff, cutoff + 1].into_iter().enumerate() {
            let value = u8::try_from(index).expect("small index") + b'a';
            let id = history
                .save(
                    capture(
                        created_at,
                        None,
                        SaveMode::TextOnly,
                        vec![rep(UTI_UTF8_PLAIN_TEXT, vec![value; 10])],
                    ),
                    &setup,
                    1,
                    &epoch,
                )
                .expect("setup save")
                .expect("setup id");
            ids.push(id);
        }

        prune_at(
            &history,
            &Retention {
                max_entries: 10,
                max_age_days: days,
                max_bytes: None,
            },
            now,
        );

        let remaining: Vec<i64> = history
            .summaries(10, 0)
            .expect("summaries")
            .iter()
            .map(|item| item.id)
            .collect();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.contains(&ids[1]));
        assert!(remaining.contains(&ids[2]));
        assert!(!remaining.contains(&ids[0]));
    }

    #[test]
    fn zero_count_and_age_disable_limits_while_zero_bytes_keeps_nothing() {
        let db = TempDb::new();
        let history = db.open();
        let epoch = std::sync::atomic::AtomicU64::new(1);
        let now = crate::model::now_millis();
        let defaults = Retention::default();
        let unlimited = Retention {
            max_entries: 0,
            max_age_days: 0,
            max_bytes: None,
        };

        let ancient_id = history
            .save(
                capture(
                    now - 400 * MILLIS_PER_DAY,
                    None,
                    SaveMode::TextOnly,
                    vec![rep(UTI_UTF8_PLAIN_TEXT, b"ancient".to_vec())],
                ),
                &unlimited,
                1,
                &epoch,
            )
            .expect("save ancient")
            .expect("ancient id");
        let recent_id = history
            .save(
                capture(
                    now,
                    None,
                    SaveMode::TextOnly,
                    vec![rep(UTI_UTF8_PLAIN_TEXT, b"recent".to_vec())],
                ),
                &unlimited,
                1,
                &epoch,
            )
            .expect("save recent")
            .expect("recent id");

        assert_eq!(history.prune_count(&unlimited).unwrap(), 0);
        history.prune(&unlimited).expect("unlimited prune");
        let usage = history.usage_and_expiration().expect("usage");
        assert_eq!(usage.entries, 2);
        assert_eq!(usage.next_expiration, None);
        assert!(history.contains_all(&[ancient_id, recent_id]).unwrap());
        assert_eq!(history.summaries(10, 0).unwrap().len(), 2);

        let zero_bytes = Retention {
            max_bytes: Some(0),
            ..defaults
        };
        assert!(history
            .save(
                capture(
                    now + 1,
                    None,
                    SaveMode::TextOnly,
                    vec![rep(UTI_UTF8_PLAIN_TEXT, b"zero".to_vec())],
                ),
                &zero_bytes,
                1,
                &epoch,
            )
            .expect("cannot retain")
            .is_none());
        assert_eq!(history.usage().expect("usage").0, 2);
        assert_eq!(history.prune_count(&zero_bytes).unwrap(), 2);
        history.prune(&zero_bytes).expect("zero bytes prune");
        assert_eq!(history.usage().expect("usage").0, 0);
    }

    #[test]
    fn delete_clear_and_source_deletion_stay_consistent() {
        let db = TempDb::new();
        let history = db.open();
        let retention = Retention::default();
        let epoch = std::sync::atomic::AtomicU64::new(1);
        let now = crate::model::now_millis();

        let excel_id = history
            .save(
                capture(
                    now,
                    Some("com.apple.Excel"),
                    SaveMode::TableText,
                    vec![rep(UTI_UTF8_PLAIN_TEXT, b"excel".to_vec())],
                ),
                &retention,
                1,
                &epoch,
            )
            .expect("save excel")
            .expect("excel id");
        let safari_id = history
            .save(
                capture(
                    now + 1,
                    Some("com.apple.Safari"),
                    SaveMode::Standard,
                    vec![rep(UTI_UTF8_PLAIN_TEXT, b"safari".to_vec())],
                ),
                &retention,
                1,
                &epoch,
            )
            .expect("save safari")
            .expect("safari id");
        let no_source_id = history
            .save(
                capture(
                    now + 2,
                    None,
                    SaveMode::TextOnly,
                    vec![rep(UTI_UTF8_PLAIN_TEXT, b"anonymous".to_vec())],
                ),
                &retention,
                1,
                &epoch,
            )
            .expect("save anonymous")
            .expect("anonymous id");

        history.delete(safari_id).expect("delete safari");
        assert!(history.load(safari_id).expect("load").is_none());
        assert_eq!(history.usage().expect("usage").0, 2);

        let raw = db.raw();
        let representation_rows: i64 = raw
            .query_row(
                "SELECT COUNT(*) FROM representations WHERE entry_id = ?1",
                [safari_id],
                |row| row.get(0),
            )
            .expect("count deleted representations");
        assert_eq!(representation_rows, 0);
        let mode: String = raw
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("journal mode");
        assert_eq!(mode, "wal");
        let tables: i64 = raw
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                [],
                |row| row.get(0),
            )
            .expect("count tables");
        assert_eq!(tables, 2);
        drop(raw);

        history
            .delete_source("com.apple.Excel")
            .expect("delete source");
        assert!(history.load(excel_id).expect("load").is_none());
        assert!(history.load(no_source_id).expect("load").is_some());
        assert_eq!(history.usage().expect("usage").0, 1);

        let other_case_id = history
            .save(
                capture(
                    now + 3,
                    Some("COM.APPLE.EXCEL"),
                    SaveMode::TableText,
                    vec![rep(UTI_UTF8_PLAIN_TEXT, b"other case".to_vec())],
                ),
                &retention,
                1,
                &epoch,
            )
            .expect("save other case")
            .expect("other case id");
        history
            .delete_source("com.apple.Excel")
            .expect("delete absent source");
        assert!(history.load(other_case_id).expect("load").is_some());

        epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        history.clear().expect("clear");
        let (count, bytes) = history.usage().expect("usage");
        assert_eq!(count, 0);
        assert_eq!(bytes, 0);
        let raw = db.raw();
        let representation_rows: i64 = raw
            .query_row("SELECT COUNT(*) FROM representations", [], |row| row.get(0))
            .expect("count representations");
        assert_eq!(representation_rows, 0);
        drop(raw);

        let stale = history
            .save(
                capture(
                    now + 4,
                    None,
                    SaveMode::TextOnly,
                    vec![rep(UTI_UTF8_PLAIN_TEXT, b"stale".to_vec())],
                ),
                &retention,
                1,
                &epoch,
            )
            .expect("stale save");
        assert_eq!(stale, None);
        assert_eq!(history.usage().expect("usage").0, 0);

        let fresh = history
            .save(
                capture(
                    now + 5,
                    None,
                    SaveMode::TextOnly,
                    vec![rep(UTI_UTF8_PLAIN_TEXT, b"fresh".to_vec())],
                ),
                &retention,
                2,
                &epoch,
            )
            .expect("fresh save");
        assert!(fresh.is_some());
        assert_eq!(history.usage().expect("usage").0, 1);
    }

    #[test]
    fn upgrade_preserves_encrypted_history_and_never_reuses_deleted_ids() {
        let db = TempDb::new();
        let legacy = db.raw();
        legacy
            .execute_batch(
                "CREATE TABLE entries (
                    id INTEGER PRIMARY KEY,
                    created_at INTEGER NOT NULL,
                    kind INTEGER NOT NULL,
                    source_app TEXT,
                    mode INTEGER NOT NULL,
                    summary_header BLOB NOT NULL,
                    summary BLOB NOT NULL,
                    size_bytes INTEGER NOT NULL,
                    has_text INTEGER NOT NULL
                );",
            )
            .unwrap();
        legacy.execute_batch(REPRESENTATIONS_SQL).unwrap();
        legacy.pragma_update(None, "user_version", 1).unwrap();
        let policy = Retention::default();
        let legacy_cipher = Cipher::new(&[0x5A; 32]);
        let sealed = legacy_cipher.seal(SUMMARY_AAD, b"original".to_vec()).unwrap();
        let sealed_body = legacy_cipher
            .seal(REPRESENTATION_AAD, b"original".to_vec())
            .unwrap();
        legacy
            .execute(
                "INSERT INTO entries
                    (created_at, kind, source_app, mode, summary_header, summary, size_bytes, has_text)
                 VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, 1)",
                params![
                    model::now_millis(),
                    EntryKind::Text.code(),
                    SaveMode::TextOnly.code(),
                    sealed.header.as_slice(),
                    sealed.ciphertext.as_slice(),
                    16i64,
                ],
            )
            .unwrap();
        let original = legacy.last_insert_rowid();
        legacy
            .execute(
                "INSERT INTO representations (entry_id, ord, uti, header, data)
                 VALUES (?1, 0, ?2, ?3, ?4)",
                params![
                    original,
                    UTI_UTF8_PLAIN_TEXT,
                    sealed_body.header.as_slice(),
                    sealed_body.ciphertext.as_slice(),
                ],
            )
            .unwrap();
        drop(legacy);
        let save = |store: &History| {
            store
                .save(
                    capture(
                        model::now_millis(),
                        None,
                        SaveMode::TextOnly,
                        vec![rep(UTI_UTF8_PLAIN_TEXT, b"original".to_vec())],
                    ),
                    &policy,
                    0,
                    &Default::default(),
                )
                .unwrap()
                .unwrap()
        };
        assert!(matches!(
            History::open(&db.path, [0; 32]),
            Err(Error::Decryption)
        ));
        let mut limited = db.raw();
        let pages: i64 = limited
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        limited
            .pragma_update(None, "max_page_count", pages)
            .unwrap();
        assert!(matches!(
            migrate_entries(&mut limited),
            Err(Error::Sqlite(error)) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull)
        ));
        validate_schema(&limited, 1).unwrap();
        assert_eq!(
            limited
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
        drop(limited);
        let history = db.open();
        let restored = history.load(original).unwrap().unwrap();
        assert_eq!(restored.representations[0].data, b"original");
        history.delete(original).unwrap();
        let replacement = save(&history);
        assert!(replacement > original);
        history.clear().unwrap();
        drop(history);
        let history = db.open();
        assert!(save(&history) > replacement);
        assert!(history.load(original).unwrap().is_none());
        assert!(history.load(replacement).unwrap().is_none());
    }

    #[test]
    fn expired_entries_are_unreadable_before_cleanup() {
        let db = TempDb::new();
        let history = db.open();
        let policy = Retention::default();
        let created = model::now_millis();
        let id = history
            .save(
                capture(
                    created,
                    None,
                    SaveMode::TextOnly,
                    vec![rep(UTI_UTF8_PLAIN_TEXT, b"expired".to_vec())],
                ),
                &policy,
                0,
                &Default::default(),
            )
            .unwrap()
            .unwrap();
        let lifetime = age_millis(policy.max_age_days);
        assert_eq!(
            history.usage_and_expiration().unwrap().next_expiration,
            Some(created + lifetime + 1)
        );
        db.raw()
            .execute(
                "UPDATE entries SET created_at = ?1",
                [created - lifetime - 1],
            )
            .unwrap();
        assert!(history.summaries(1, 0).unwrap().is_empty());
        assert!(history
            .search("expired", 1, || true)
            .unwrap()
            .unwrap()
            .is_empty());
        assert!(!history.exists(id).unwrap());
        assert!(history.existing_ids().unwrap().is_empty());
        assert!(history.load(id).unwrap().is_none());
        assert_eq!(history.usage().unwrap().0, 1);
        assert_eq!(history.prune_count(&policy).unwrap(), 1);
        history.prune(&policy).unwrap();
        assert_eq!(history.usage().unwrap(), (0, 0));
        assert!(history
            .usage_and_expiration()
            .unwrap()
            .next_expiration
            .is_none());
    }

    #[test]
    fn failed_prune_commit_does_not_publish_the_new_retention_policy() {
        let db = TempDb::new();
        let history = db.open();
        let id = save_search_text(&history, None, "keep");
        history
            .lock_writer()
            .unwrap()
            .execute_batch(
                "PRAGMA foreign_keys = ON;
             CREATE TABLE guard (id INTEGER REFERENCES entries(id) DEFERRABLE INITIALLY DEFERRED);
             INSERT INTO guard SELECT id FROM entries;",
            )
            .unwrap();
        let before = history.usage_and_expiration().unwrap().next_expiration;
        let policy = Retention {
            max_age_days: 0,
            max_bytes: Some(0),
            ..Retention::default()
        };
        assert!(matches!(history.prune(&policy), Err(Error::Sqlite(error))
            if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)));
        assert_eq!(
            history.usage_and_expiration().unwrap().next_expiration,
            before
        );
        assert!(history.exists(id).unwrap());
    }

    #[test]
    fn duplicate_detection_ignores_expired_and_damaged_entries() {
        let db = TempDb::new();
        let history = db.open();
        let save = || save_search_text(&history, None, "same");
        let expired = save();
        let raw = db.raw();
        raw.execute("UPDATE entries SET created_at = 0", [])
            .unwrap();
        let damaged = save();
        assert!(damaged > expired);
        assert_eq!(history.usage().unwrap().0, 1);
        raw.execute(
            "UPDATE representations SET data = zeroblob(length(data))",
            [],
        )
        .unwrap();
        let next = save();
        assert!(next > damaged);
        assert!(matches!(history.load(damaged), Err(Error::Decryption)));
        raw.execute(
            "UPDATE entries SET summary_header = X'00' WHERE id = ?1",
            [next],
        )
        .unwrap();
        let good = save();
        assert!(good > next);
        assert_eq!(
            history.load(good).unwrap().unwrap().representations[0].data,
            b"same"
        );
    }

    #[test]
    fn corrupted_records_do_not_hide_readable_pages_or_search_hits() {
        let db = TempDb::new();
        let history = db.open();
        let first = save_search_text(&history, None, "first match");
        let middle = save_search_text(&history, None, "second match");
        let body = save_search_text(&history, None, &"x".repeat(1000));
        let last = save_search_text(&history, None, "last match");
        drop(history);
        let raw = db.raw();
        raw.execute(
            "UPDATE entries SET summary = X'00' WHERE id IN (?1, ?2)",
            [last, middle],
        )
        .unwrap();
        raw.execute(
            "UPDATE representations SET header = X'00' WHERE entry_id = ?1",
            [body],
        )
        .unwrap();
        assert!(matches!(
            History::open(&db.path, [1; 32]),
            Err(Error::Decryption)
        ));
        let history = db.open();
        assert_eq!(history.existing_ids().unwrap(), [last, body, middle, first]);
        let policy = Retention {
            max_entries: 1,
            ..Retention::default()
        };
        assert_eq!(history.prune_count(&policy).unwrap(), 3);
        assert_eq!(history.summaries(1, 0).unwrap()[0].id, body);
        assert_eq!(history.summaries(1, 1).unwrap()[0].id, first);
        let found = history.search("match", 2, || true).unwrap().unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, first);
        raw.execute("UPDATE entries SET summary = X'00'", [])
            .unwrap();
        assert!(matches!(
            History::open(&db.path, [0x5a; 32]),
            Err(Error::Decryption)
        ));
    }

    #[test]
    fn reuses_independent_read_only_connections_without_pinning_snapshots() {
        let db = TempDb::new();
        let history = db.open();
        let first = history.reader().unwrap();
        assert!(first.is_readonly("main").unwrap());
        assert!(first.execute("DELETE FROM entries", []).is_err());
        first.execute_batch("PRAGMA cache_size = 1234").unwrap();
        let second = history.reader().unwrap();
        assert!(history.readers.lock().unwrap().is_empty());
        drop(first);
        let reused = history.reader().unwrap();
        assert_eq!(
            reused
                .query_row("PRAGMA cache_size", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1234
        );
        drop((second, reused));
        assert_eq!(history.readers.lock().unwrap().len(), 2);
        let id = save_search_text(&history, None, "first");
        let results = history
            .search_hits("first", 1, |s| history.exists(s.id).unwrap(), || true)
            .unwrap()
            .unwrap();
        assert_eq!(results[0].summary.id, id);
        history.delete(id).unwrap();
        assert!(!history.exists(id).unwrap());
    }

    #[test]
    fn uncheckpointed_copies_with_identical_summaries_survive_reopen() {
        let db = TempDb::new();
        let history = db.open();
        let prefix = "x".repeat(constants::SUMMARY_MAX_CHARS);
        let first = format!("{prefix}a");
        let second = format!("{prefix}b");
        let first_id = save_search_text(&history, None, &first);
        let second_id = save_search_text(&history, None, &second);

        // Preserve the on-disk state before SQLite checkpoints on last close.
        let copy = TempDb::new();
        fs::copy(&db.path, &copy.path).unwrap();
        fs::copy(
            db.dir.join("history.db-wal"),
            copy.dir.join("history.db-wal"),
        )
        .unwrap();
        let recovered = copy.open();
        for (id, text) in [(first_id, first), (second_id, second)] {
            let entry = recovered.load(id).unwrap().unwrap();
            assert_eq!(entry.representations[0].data, text.as_bytes());
        }
    }

    #[test]
    fn checkpoint_retries_after_a_reader_releases_its_snapshot() {
        let db = TempDb::new();
        let history = db.open();
        let first = save_search_text(&history, None, "first");
        let mut reader = history.reader().unwrap();
        let tx = reader.transaction().unwrap();
        assert!(entry_exists(&tx, first).unwrap());
        for n in 1..64 {
            save_search_text(&history, None, &n.to_string());
        }
        history.checkpoint_if_needed();
        assert_ne!(history.pending_checkpoint_bytes.load(Ordering::Relaxed), 0);
        tx.commit().unwrap();
        history.checkpoint_if_needed();
        assert_eq!(history.pending_checkpoint_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(history.usage().unwrap().0, 64);
    }

    #[test]
    fn privacy_deletions_truncate_wal_and_tolerate_a_busy_reader() {
        let db = TempDb::new();
        let history = db.open();
        {
            let writer = history.lock_writer().unwrap();
            for pragma in ["PRAGMA synchronous", "PRAGMA secure_delete"] {
                assert_eq!(
                    writer
                        .query_row(pragma, [], |row| row.get::<_, i64>(0))
                        .unwrap(),
                    1
                );
            }
            writer.busy_timeout(Duration::ZERO).unwrap();
        }
        let wal_len = || fs::metadata(db.dir.join("history.db-wal")).unwrap().len();
        save_search_text(&history, Some("one"), "a");
        let keep = save_search_text(&history, Some("two"), "b");
        assert!(wal_len() > 0);
        history.delete_source("one").unwrap();
        assert_eq!(wal_len(), 0);
        assert!(history.exists(keep).unwrap());
        save_search_text(&history, Some("two"), "c");
        let mut reader = history.reader().unwrap();
        let tx = reader.transaction().unwrap();
        assert!(entry_exists(&tx, keep).unwrap());
        history.clear().unwrap();
        assert!(!history.exists(keep).unwrap());
        assert!(entry_exists(&tx, keep).unwrap());
        tx.commit().unwrap();
        save_search_text(&history, None, "d");
        history.clear().unwrap();
        assert_eq!(wal_len(), 0);
    }

    #[test]
    fn confirmed_deletions_and_explicit_pruning_truncate_only_after_removing_rows() {
        let db = TempDb::new();
        let history = db.open();
        let wal_len = || fs::metadata(db.dir.join("history.db-wal")).unwrap().len();
        let remove = save_search_text(&history, None, "remove");
        let keep = save_search_text(&history, None, "keep");
        history.delete_ids(&[remove], 0, 0).unwrap();
        history.prune(&Retention::default()).unwrap();
        assert!(wal_len() > 0);
        assert_eq!(
            history.delete_ids(&[remove], 0, i64::MAX).unwrap(),
            [remove]
        );
        assert_eq!(wal_len(), 0);
        let latest = save_search_text(&history, None, "latest");
        assert!(wal_len() > 0);
        history
            .prune(&Retention {
                max_entries: 1,
                ..Retention::default()
            })
            .unwrap();
        assert_eq!(wal_len(), 0);
        assert!(!history.exists(keep).unwrap());
        assert!(history.exists(latest).unwrap());
        save_search_text(&history, None, "clear all");
        history
            .prune(&Retention {
                max_bytes: Some(0),
                ..Retention::default()
            })
            .unwrap();
        assert_eq!(wal_len(), 0);
        assert_eq!(history.usage().unwrap(), (0, 0));
    }

    #[test]
    fn unsupported_signed_wal_version_is_rejected_before_opening_the_original() {
        let live = TempDb::new();
        let writer = live.raw();
        writer
            .execute_batch(
                "PRAGMA journal_mode = WAL;
             PRAGMA user_version = 2;
             PRAGMA wal_checkpoint(TRUNCATE);
             PRAGMA user_version = -1;",
            )
            .unwrap();
        let copy = TempDb::new();
        for name in ["history.db", "history.db-wal"] {
            fs::copy(live.dir.join(name), copy.dir.join(name)).unwrap();
        }
        let wal = copy.dir.join("history.db-wal");
        let before = fs::read(&wal).unwrap();
        let main = fs::read(&copy.path).unwrap();
        assert!(matches!(
            History::open(&copy.path, [0x5a; 32]),
            Err(Error::UnsupportedSchemaVersion { found: -1 })
        ));
        assert!(fs::read(wal).unwrap() == before);
        assert!(fs::read(&copy.path).unwrap() == main);
        assert!(!copy.dir.join("history.db-shm").exists());
    }

    #[test]
    fn refuses_future_wal_without_changing_live_or_orphaned_sidecars() {
        let live = TempDb::new();
        let conn = live.raw();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE future (data BLOB);
             INSERT INTO future VALUES (zeroblob(131072));
             PRAGMA user_version = 2;
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        let orphan = TempDb::new();
        for name in ["history.db", "history.db-wal"] {
            fs::copy(live.dir.join(name), orphan.dir.join(name)).unwrap();
        }
        for db in [&live, &orphan] {
            let snapshot = || {
                ["history.db", "history.db-wal", "history.db-shm"].map(|name| {
                    let path = db.dir.join(name);
                    path.exists().then(|| fs::read(path).unwrap())
                })
            };
            let before = snapshot();
            assert_eq!(&before[0].as_ref().unwrap()[60..64], &2u32.to_be_bytes());
            let error = History::open(&db.path, [0x5a; 32]).unwrap_err();
            assert!(
                matches!(error, Error::UnsupportedSchemaVersion { found } if found == SCHEMA_VERSION + 1),
                "{error}"
            );
            assert_eq!(snapshot(), before);
        }
    }

    #[test]
    fn refuses_foreign_and_future_databases_without_writing() {
        let future = TempDb::new();
        {
            let conn = Connection::open(&future.path).expect("open raw");
            conn.execute_batch(
                "CREATE TABLE foreign_data (value TEXT NOT NULL);
                 INSERT INTO foreign_data VALUES ('keep');",
            )
            .expect("create future database");
            conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
                .unwrap();
        }
        let before = fs::read(&future.path).expect("read future db");
        let error = History::open(&future.path, [0x5A; 32]).expect_err("future refused");
        assert!(matches!(
            error,
            Error::UnsupportedSchemaVersion { found } if found == SCHEMA_VERSION + 1
        ));
        assert_eq!(fs::read(&future.path).expect("read future db"), before);
        {
            let conn = Connection::open(&future.path).expect("reopen raw");
            let value: String = conn
                .query_row("SELECT value FROM foreign_data", [], |row| row.get(0))
                .expect("foreign row survives");
            assert_eq!(value, "keep");
        }

        let garbage = TempDb::new();
        fs::write(&garbage.path, vec![b'x'; 128]).expect("write garbage");
        let before = fs::read(&garbage.path).expect("read garbage");
        let error = History::open(&garbage.path, [0x5A; 32]).expect_err("garbage refused");
        assert!(matches!(error, Error::ForeignDatabase));
        assert_eq!(fs::read(&garbage.path).expect("read garbage"), before);

        let unversioned = TempDb::new();
        {
            let conn = Connection::open(&unversioned.path).expect("open raw");
            conn.execute_batch(
                "CREATE TABLE foreign_empty (value TEXT);
                 PRAGMA user_version = 0;",
            )
            .expect("create unversioned database");
        }
        let before = fs::read(&unversioned.path).expect("read unversioned");
        let error = History::open(&unversioned.path, [0x5A; 32]).expect_err("unversioned refused");
        assert!(matches!(error, Error::ForeignDatabase));
        assert_eq!(
            fs::read(&unversioned.path).expect("read unversioned"),
            before
        );

        let wrong_schema = TempDb::new();
        {
            let conn = Connection::open(&wrong_schema.path).expect("open raw");
            conn.execute_batch(
                "CREATE TABLE wrong_table (value TEXT);
                 PRAGMA user_version = 1;",
            )
            .expect("create wrong schema");
        }
        let before = fs::read(&wrong_schema.path).expect("read wrong schema");
        let error =
            History::open(&wrong_schema.path, [0x5A; 32]).expect_err("wrong schema refused");
        assert!(matches!(error, Error::Corrupt(_)));
        assert_eq!(
            fs::read(&wrong_schema.path).expect("read wrong schema"),
            before
        );
    }

    #[test]
    fn rejects_wrong_keys_and_corrupt_bodies_while_listing_stays_metadata_only() {
        let db = TempDb::new();
        let key = [0x11; 32];
        let other_key = [0x22; 32];
        let epoch = std::sync::atomic::AtomicU64::new(1);
        let now = crate::model::now_millis();

        let history = History::open(&db.path, key).expect("open history");
        let id = history
            .save(
                capture(
                    now,
                    None,
                    SaveMode::Standard,
                    vec![
                        rep(UTI_UTF8_PLAIN_TEXT, b"body".to_vec()),
                        rep(UTI_HTML, b"<b>body</b>".to_vec()),
                    ],
                ),
                &Retention::default(),
                1,
                &epoch,
            )
            .expect("save")
            .expect("id");
        drop(history);

        let error = History::open(&db.path, other_key).expect_err("wrong key refused");
        assert!(matches!(error, Error::Decryption));

        let history = History::open(&db.path, key).expect("open with original key");
        assert!(history.load(id).expect("load").is_some());
        drop(history);

        {
            let conn = Connection::open(&db.path).expect("open raw");
            let mut data: Vec<u8> = conn
                .query_row(
                    "SELECT data FROM representations WHERE entry_id = ?1 AND ord = 0",
                    [id],
                    |row| row.get(0),
                )
                .expect("read ciphertext");
            data[0] ^= 0x01;
            conn.execute(
                "UPDATE representations SET data = ?1 WHERE entry_id = ?2 AND ord = 0",
                params![data, id],
            )
            .expect("corrupt ciphertext");
        }

        let history = History::open(&db.path, key).expect("summary still authentic");
        let summaries = history.summaries(10, 0).expect("summaries");
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].summary, "body");
        let error = history.load(id).expect_err("corrupt body refused");
        assert!(matches!(error, Error::Decryption));
    }

    #[test]
    fn database_files_contain_no_plaintext_body_or_summary() {
        let db = TempDb::new();
        let key = [0x33; 32];
        let history = History::open(&db.path, key).expect("open history");
        let epoch = std::sync::atomic::AtomicU64::new(1);
        let summary_canary = "summary-canary-4c9b";
        let body_canary = "body-canary-7e1d";
        let mut body = summary_canary.as_bytes().to_vec();
        body.extend(std::iter::repeat_n(b'a', 1_024));
        body.extend_from_slice(body_canary.as_bytes());

        let id = history
            .save(
                Capture {
                    created_at: crate::model::now_millis(),
                    source_app: Some("com.clipmini.test".to_owned()),
                    mode: SaveMode::TextOnly,
                    representations: vec![Representation {
                        uti: UTI_UTF8_PLAIN_TEXT.to_owned(),
                        data: body,
                    }],
                },
                &Retention::default(),
                1,
                &epoch,
            )
            .expect("save")
            .expect("id");

        let summaries = history.summaries(1, 0).expect("summaries");
        assert!(summaries[0].summary.starts_with(summary_canary));
        let loaded = history.load(id).expect("load").expect("stored");
        assert!(loaded.representations[0]
            .data
            .starts_with(summary_canary.as_bytes()));
        assert!(loaded.representations[0]
            .data
            .ends_with(body_canary.as_bytes()));

        let mut files = vec![fs::read(&db.path).expect("read history db")];
        let wal = PathBuf::from(format!("{}-wal", db.path.display()));
        if wal.exists() {
            files.push(fs::read(&wal).expect("read history wal"));
        }
        for bytes in files {
            assert!(!contains_subslice(&bytes, summary_canary.as_bytes()));
            assert!(!contains_subslice(&bytes, body_canary.as_bytes()));
        }
    }

    #[test]
    fn search_matches_body_encodings_metadata_order_and_limit() {
        let db = TempDb::new();
        let history = db.open();
        let retention = Retention::default();
        let epoch = std::sync::atomic::AtomicU64::new(1);
        let now = crate::model::now_millis();

        let long_text = format!("{}正文关键字😀", "a".repeat(6_000));
        let long_id = history
            .save(
                capture(
                    now,
                    None,
                    SaveMode::TextOnly,
                    vec![rep(UTI_UTF8_PLAIN_TEXT, long_text.into_bytes())],
                ),
                &retention,
                1,
                &epoch,
            )
            .expect("save long text")
            .expect("long id");

        let case_id = history
            .save(
                capture(
                    now + 1,
                    Some("com.apple.TextEdit"),
                    SaveMode::Standard,
                    vec![rep(UTI_UTF8_PLAIN_TEXT, b"The Quick Brown Fox".to_vec())],
                ),
                &retention,
                1,
                &epoch,
            )
            .expect("save case text")
            .expect("case id");

        let native_text = "原生搜索😀";
        let mut native_data = Vec::new();
        let native_big_endian = cfg!(target_endian = "big");
        for unit in native_text.encode_utf16() {
            native_data.extend_from_slice(&if native_big_endian {
                unit.to_be_bytes()
            } else {
                unit.to_le_bytes()
            });
        }
        let native_id = history
            .save(
                capture(
                    now + 2,
                    None,
                    SaveMode::TextOnly,
                    vec![rep(UTI_UTF16_PLAIN_TEXT, native_data)],
                ),
                &retention,
                1,
                &epoch,
            )
            .expect("save native utf16")
            .expect("native id");

        let external_text = "外部检索😀";
        let mut external_data = vec![0xFF, 0xFE];
        for unit in external_text.encode_utf16() {
            external_data.extend_from_slice(&unit.to_le_bytes());
        }
        let external_id = history
            .save(
                capture(
                    now + 3,
                    None,
                    SaveMode::TextOnly,
                    vec![rep(UTI_UTF16_EXTERNAL_PLAIN_TEXT, external_data)],
                ),
                &retention,
                1,
                &epoch,
            )
            .expect("save external utf16")
            .expect("external id");

        let source_id = history
            .save(
                capture(
                    now + 4,
                    Some("com.example.SecretNotes"),
                    SaveMode::Standard,
                    vec![rep(UTI_PNG, vec![0x89, b'P', b'N', b'G', 1, 2, 3])],
                ),
                &retention,
                1,
                &epoch,
            )
            .expect("save image")
            .expect("source id");

        history
            .save(
                capture(
                    now + 5,
                    None,
                    SaveMode::Standard,
                    vec![rep(UTI_HTML, b"<p>rendered-token</p>".to_vec())],
                ),
                &retention,
                1,
                &epoch,
            )
            .expect("save html")
            .expect("html id");

        let search = |query: &str, limit: usize| {
            history
                .search(query, limit, || true)
                .expect("search completed")
        };

        let rows = search("关键字", 10).expect("body match");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, long_id);
        assert!(!rows[0].summary.contains("关键字"));

        let rows = search("qUiCk", 10).expect("case-insensitive match");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, case_id);

        let rows = search("搜索", 10).expect("native utf16 match");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, native_id);

        let rows = search("检索", 10).expect("external utf16 match");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, external_id);

        let rows = search("😀", 10).expect("emoji ordering");
        assert_eq!(
            rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![external_id, native_id, long_id]
        );
        let rows = search("😀", 2).expect("limited ordering");
        assert_eq!(
            rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![external_id, native_id]
        );

        let rows = search("secretnotes", 10).expect("source metadata match");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, source_id);

        assert!(search("rendered-token", 10)
            .expect("html-only completed")
            .is_empty());
        assert!(search("😀", 0).expect("zero limit").is_empty());
        assert_eq!(
            search("", 3).expect("empty query"),
            history.summaries(3, 0).expect("summaries")
        );
    }

    #[test]
    fn search_stops_when_canceled_during_scan() {
        let db = TempDb::new();
        let history = db.open();
        let retention = Retention::default();
        let epoch = std::sync::atomic::AtomicU64::new(1);
        let now = crate::model::now_millis();

        history
            .save(
                capture(
                    now,
                    None,
                    SaveMode::TextOnly,
                    vec![rep(
                        UTI_UTF8_PLAIN_TEXT,
                        "x".repeat(256 * 1024).into_bytes(),
                    )],
                ),
                &retention,
                1,
                &epoch,
            )
            .expect("save large text")
            .expect("large id");

        let mut checks = 0;
        let result = history
            .search("missing-token", 10, || {
                checks += 1;
                checks < 8
            })
            .expect("search completed");
        assert_eq!(result, None);

        assert_eq!(
            history.search("", 10, || false).expect("empty search"),
            None
        );
    }

    pub(super) fn save_search_text(history: &History, source: Option<&str>, text: &str) -> i64 {
        history
            .save(
                capture(
                    model::now_millis(),
                    source,
                    SaveMode::TextOnly,
                    vec![rep(UTI_UTF8_PLAIN_TEXT, text.as_bytes().to_vec())],
                ),
                &Retention::default(),
                0,
                &Default::default(),
            )
            .unwrap()
            .unwrap()
    }

    #[test]
    fn exclusion_during_save_rolls_back_insert_and_duplicate_refresh() {
        let db = TempDb::new();
        let h = db.open();
        let id = save_search_text(&h, Some("editor"), "original");
        let before = h.clear_candidates().unwrap();
        for text in ["new", "original"] {
            let mut item = capture(
                before[0].created_at + 1,
                Some("editor"),
                SaveMode::TextOnly,
                vec![rep(UTI_UTF8_PLAIN_TEXT, text.as_bytes().to_vec())],
            );
            let excluded = std::cell::Cell::new(false);
            let result = h
                .save_with_policy(
                    &mut item,
                    &Retention::default(),
                    0,
                    &AtomicU64::new(0),
                    || true,
                    || !excluded.replace(true),
                )
                .unwrap();
            assert_eq!(result, SaveOutcome::Cancelled);
            assert_eq!(h.existing_ids().unwrap(), [id]);
            assert_eq!(h.clear_candidates().unwrap(), before);
        }
    }

    #[test]
    fn stale_policy_precedes_rejection_and_preserves_payload_for_retry() {
        let db = TempDb::new();
        let h = db.open();
        let epoch = AtomicU64::new(3);
        let mut c = capture(
            model::now_millis(),
            None,
            SaveMode::TextOnly,
            vec![rep(UTI_UTF8_PLAIN_TEXT, b"payload".to_vec())],
        );
        let tight = Retention {
            max_bytes: Some(1),
            max_age_days: 1,
            ..Default::default()
        };
        h.set_max_age_days(0);
        assert_eq!(
            h.save_with_policy(&mut c, &tight, 2, &epoch, || true, || true)
                .unwrap(),
            SaveOutcome::Cancelled
        );
        assert_eq!(
            h.save_with_policy(&mut c, &tight, 3, &epoch, || false, || true)
                .unwrap(),
            SaveOutcome::PolicyStale
        );
        assert_eq!(
            h.save_with_policy(&mut c, &tight, 3, &epoch, || true, || true)
                .unwrap(),
            SaveOutcome::PolicyRejected
        );
        assert_eq!(
            h.prune_with_policy(&tight, || false, |_| panic!()).unwrap(),
            PruneOutcome::PolicyStale
        );
        assert_eq!(h.max_age_days.load(Ordering::Relaxed), 0);
        let SaveOutcome::Inserted(id) = h
            .save_with_policy(&mut c, &Retention::default(), 3, &epoch, || true, || true)
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(
            h.load(id).unwrap().unwrap().representations[0].data,
            b"payload"
        );
    }

    #[test]
    fn confirmed_policy_classifies_rechecks_and_only_publishes_after_commit() {
        let db = TempDb::new();
        let h = db.open();
        let expired = save_search_text(&h, None, "old");
        let excess = save_search_text(&h, None, "ab");
        let kept = save_search_text(&h, None, "cd");
        let oversize = save_search_text(&h, None, "too large");
        db.raw()
            .execute("UPDATE entries SET created_at=0 WHERE id=?1", [expired])
            .unwrap();
        let tight = Retention {
            max_bytes: Some(8),
            max_entries: 1,
            max_age_days: 1,
        };
        let plan = h.prune_estimate(&tight).unwrap();
        assert_eq!(
            plan,
            PruneEstimate {
                ids: vec![oversize, excess, expired],
                oversize_count: 1,
                expired_count: 1,
                excess_count: 1
            }
        );
        let last = save_search_text(&h, None, "ef");
        let PruneOutcome::NeedsConfirmation(actual) = h
            .prune_confirmed_plan(&tight, &plan.ids, || true, || panic!(), |_| panic!())
            .unwrap()
        else {
            panic!()
        };
        assert!(actual.ids.contains(&kept));
        assert!(h
            .prune_confirmed_plan(
                &tight,
                &actual.ids,
                || true,
                || Err(Error::Corrupt("persist failed")),
                |_| panic!()
            )
            .is_err());
        assert_eq!(h.usage().unwrap().0, 4); // The intervening save already pruned the expired row.
        let result = h
            .prune_confirmed_plan(
                &tight,
                &actual.ids,
                || true,
                || Ok(()),
                |deleted| {
                    assert_eq!(deleted, actual.ids);
                    assert!(fs::metadata(db.dir.join("history.db-wal")).unwrap().len() > 0);
                    assert_eq!(h.existing_ids().unwrap(), [last]);
                },
            )
            .unwrap();
        assert_eq!(result, PruneOutcome::Applied(actual));
    }

    #[test]
    fn snapshots_include_deleted_high_water_and_pin_sources_and_results() {
        let db = TempDb::new();
        let h = db.open();
        let first = save_search_text(&h, Some("Éditeur Pro"), "first");
        let bad = save_search_text(&h, Some("broken"), "second");
        let wrong_type = save_search_text(&h, Some("broken"), "wrong type");
        db.raw()
            .execute(
                "UPDATE entries SET summary='oops' WHERE id=?1",
                [wrong_type],
            )
            .unwrap();
        let deleted = save_search_text(&h, None, "third");
        h.delete_with_undo_checked(deleted).unwrap();
        db.raw()
            .execute("UPDATE entries SET summary=x'00' WHERE id=?1", [bad])
            .unwrap();
        let snap = h.summaries_snapshot(1, None).unwrap();
        assert_eq!(snap.bound, deleted);
        assert_eq!(h.current_high_water_id().unwrap(), deleted);
        assert_eq!(snap.rows[0].id, first);
        let before = h
            .search_in_snapshot(
                10,
                Some(snap.bound),
                true,
                |sources| {
                    assert!(sources.unwrap().contains(&"Éditeur Pro".to_owned()));
                    assert!(h.undo_delete(&Retention::default()).unwrap());
                    save_search_text(&h, Some("new"), "first");
                    (String::new(), |_| true)
                },
                None,
                || true,
            )
            .unwrap()
            .unwrap();
        assert_eq!(before.rows.len(), 1);
        assert_eq!(before.rows[0].summary.id, first);
        assert!(!before.sources.unwrap().contains(&"new".to_owned()));
        let after = h
            .search_in_snapshot(
                10,
                Some(snap.bound),
                false,
                |sources| {
                    assert!(sources.is_none());
                    (String::new(), |_| true)
                },
                None,
                || true,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            after.rows.iter().map(|r| r.summary.id).collect::<Vec<_>>(),
            [deleted, first]
        );
        assert!(h
            .search_in_snapshot(
                10,
                None,
                false,
                |_| (String::new(), |_| true),
                None,
                || false
            )
            .unwrap()
            .is_none());
    }

    #[test]
    fn snapshot_search_uses_body_matches_and_resolved_sources_below_the_bound() {
        let db = TempDb::new();
        let h = db.open();
        let body = "x".repeat(5000) + "needle";
        let oldest = save_search_text(&h, Some("editor"), &body);
        let bound = save_search_text(&h, Some("app"), "other");
        save_search_text(&h, Some("newer"), "needle");
        let snapshot = h
            .search_in_snapshot(
                2,
                Some(bound),
                true,
                |sources| {
                    assert_eq!(sources.unwrap(), ["app", "editor"]);
                    ("needle".into(), |_| true)
                },
                Some(&mut |id| (id == "app").then(|| "Needle App".to_owned())),
                || true,
            )
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.rows.len(), 2);
        assert_eq!(snapshot.rows[0].summary.id, bound);
        assert!(snapshot.rows[0].hit.as_ref().unwrap().source);
        assert_eq!(snapshot.rows[1].summary.id, oldest);
        assert!(!snapshot.rows[1].hit.as_ref().unwrap().source);
    }

    #[test]
    fn checked_cleanup_protects_same_millisecond_refresh_and_new_copy() {
        for clear in [true, false] {
            let db = TempDb::new();
            let h = db.open();
            let old = save_search_text(&h, None, "old");
            let latest = save_search_text(&h, Some("app"), "dup");
            let mut duplicate = h.load(latest).unwrap().unwrap();
            let at = duplicate.created_at;
            let snapshot = h.clear_candidates().unwrap();
            assert!(h
                .cleanup_candidates_between(at, at)
                .unwrap()
                .iter()
                .any(|row| row.id == latest));
            assert_eq!(
                h.save_with_policy(
                    &mut duplicate,
                    &Retention::default(),
                    0,
                    &Default::default(),
                    || true,
                    || true
                )
                .unwrap(),
                SaveOutcome::Refreshed(latest)
            );
            let new = save_search_text(&h, None, "new");
            let wal_len = || fs::metadata(db.dir.join("history.db-wal")).unwrap().len();
            let committed = |ids: &[i64]| {
                assert_eq!(ids, [old]);
                assert!(!h.exists(old).unwrap());
                assert!(wal_len() > 0);
            };
            let deleted = if clear {
                h.clear_checked(&snapshot, || true, 0, committed)
            } else {
                h.delete_ids_checked(&snapshot, || true, 0, committed)
            };
            assert_eq!(wal_len(), 0);
            assert_eq!(deleted.unwrap().unwrap(), [old]);
            assert_eq!(h.existing_ids().unwrap(), [new, latest]);
            assert_eq!(
                h.clear_checked(&h.clear_candidates().unwrap(), || true, 0, |_| {})
                    .unwrap()
                    .unwrap()
                    .len(),
                2
            );
            assert_eq!(h.usage().unwrap().0, 0);
        }
    }

    #[test]
    fn full_scan_cancellation_rolls_back_and_cleanup_respects_newer_undo() {
        let db = TempDb::new();
        let h = db.open();
        let target = save_search_text(&h, Some("oldest app"), "seed");
        let undo = save_search_text(&h, None, "undo");
        let generation = h.undo_gen();
        h.delete_with_undo_checked(undo).unwrap();
        db.raw().execute_batch("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<9999)
            INSERT INTO entries(created_at,kind,source_app,mode,summary_header,summary,size_bytes,has_text)
            SELECT 9223372036854775807,kind,'future',mode,summary_header,summary,size_bytes,has_text FROM entries,n;").unwrap();
        let snapshot = h.source_cleanup_candidates().unwrap();
        assert_eq!(snapshot.len(), 10000);
        assert_eq!(
            snapshot
                .iter()
                .filter(|c| c.source_app.as_deref() == Some("future"))
                .count(),
            9999
        );
        assert_eq!(
            h.cleanup_candidates_between(0, model::now_millis())
                .unwrap()[0]
                .id,
            target
        );
        assert_eq!(
            h.summaries_snapshot(2000, None)
                .unwrap()
                .sources
                .unwrap()
                .len(),
            2
        );
        for clear in [true, false] {
            let mut checks = 0;
            let proceed = || {
                checks += 1;
                checks < 4
            };
            let result = if clear {
                h.clear_checked(&snapshot, proceed, h.undo_gen(), |_| {})
            } else {
                h.delete_ids_checked(&snapshot, proceed, h.undo_gen(), |_| {})
            };
            assert_eq!(result.unwrap(), None);
            assert!(h.can_undo());
            assert_eq!(h.usage().unwrap().0, 10000);
            assert!(h.load(target).unwrap().is_some());
        }
        assert_eq!(
            h.clear_checked(&snapshot, || true, generation, |_| {})
                .unwrap()
                .unwrap()
                .len(),
            10000
        );
        assert!(h.can_undo());
        h.delete_ids_checked(&[], || true, h.undo_gen(), |_| {})
            .unwrap();
        assert!(!h.can_undo());
    }

    #[test]
    fn search_filters_raw_ids_and_uses_only_resolved_names_when_requested() {
        let db = TempDb::new();
        let history = db.open();
        let notes = save_search_text(&history, Some("com.apple.Notes"), "first");
        let chat = save_search_text(&history, Some("com.tencent.xin"), "second");
        let excluded = save_search_text(&history, Some("excluded"), "third");
        // Decoding this column would raise a SQLite type error before decryption.
        db.raw()
            .execute(
                "UPDATE entries SET summary = 'wrong type' WHERE id = ?1",
                [excluded],
            )
            .unwrap();
        let mut seen = Vec::new();
        let mut resolve = |id: &str| match id {
            "com.apple.Notes" => Some("备忘录".into()),
            "com.tencent.xin" => Some("微信".into()),
            _ => panic!("excluded source"),
        };
        let results = history
            .search_hits_filtered(
                "忘录",
                1,
                |id| {
                    seen.push(id);
                    id != excluded
                },
                Some(&mut resolve),
                || true,
            )
            .unwrap()
            .unwrap();
        assert_eq!(seen, [excluded, chat, notes]);
        assert_eq!(
            results[0].summary.source_app.as_deref(),
            Some("com.apple.Notes")
        );
        let hit = results[0].hit.as_ref().unwrap();
        assert!(hit.source);
        assert_eq!(hit.snippet, "备忘录");
        assert_eq!(&hit.snippet[hit.range.clone()], "忘录");
        let include = |id| id != excluded;
        for query in ["com", "apple"] {
            assert!(history
                .search_hits_filtered(query, 2, include, Some(&mut resolve), || true)
                .unwrap()
                .unwrap()
                .is_empty());
        }
        let raw = history
            .search_hits_filtered("apple", 1, include, None, || true)
            .unwrap()
            .unwrap();
        assert_eq!(raw[0].summary.id, notes);
        assert!(history
            .search_hits_filtered("apple", 1, include, Some(&mut |_| None), || true)
            .unwrap()
            .unwrap()
            .is_empty());
        let newest = history
            .search_hits_filtered("", 1, include, Some(&mut |_| panic!()), || true)
            .unwrap()
            .unwrap();
        assert_eq!(newest[0].summary.id, chat);
        assert_eq!(newest[0].hit, None);
        assert_eq!(
            history
                .search_hits_filtered("x", 1, |_| panic!(), None, || false)
                .unwrap(),
            None
        );
    }

    #[test]
    fn short_misses_do_not_execute_representation_queries() {
        let db = TempDb::new();
        let history = db.open();
        for (mode, text) in [
            (SaveMode::TextOnly, "short text"),
            (SaveMode::TableText, "a\tb"),
            (SaveMode::Standard, "abc😀"),
        ] {
            history
                .save(
                    capture(
                        model::now_millis(),
                        Some("notes"),
                        mode,
                        vec![rep(UTI_UTF8_PLAIN_TEXT, text.as_bytes().to_vec())],
                    ),
                    &Retention::default(),
                    0,
                    &Default::default(),
                )
                .unwrap();
        }
        let boundary = save_search_text(&history, None, &"x".repeat(constants::SUMMARY_MAX_CHARS));
        // SQLite evaluates the overflowing expression only if it reads a body.
        db.raw()
            .execute_batch(
                "ALTER TABLE representations RENAME TO bodies;
             CREATE VIEW representations AS
             SELECT entry_id, ord, uti, header, abs(-9223372036854775808) AS data FROM bodies;",
            )
            .unwrap();
        let search = |query: &str, at_boundary| {
            history.search_hits_filtered(
                query,
                10,
                |id| (id == boundary) == at_boundary,
                None,
                || true,
            )
        };
        assert!(search("absent", false).unwrap().unwrap().is_empty());
        assert_eq!(search("notes", false).unwrap().unwrap().len(), 3);
        assert!(matches!(search("absent", true), Err(Error::Sqlite(_))));
    }

    #[test]
    fn search_checks_other_formats_and_legacy_truncated_summaries() {
        let db = TempDb::new();
        let history = db.open();
        let save = |mode, reps| {
            history
                .save(
                    capture(model::now_millis(), None, mode, reps),
                    &Retention::default(),
                    0,
                    &Default::default(),
                )
                .unwrap()
                .unwrap()
        };
        let plain = |text: &str| rep(UTI_UTF8_PLAIN_TEXT, text.as_bytes().to_vec());
        let utf16 = |text: &str| {
            rep(
                UTI_UTF16_EXTERNAL_PLAIN_TEXT,
                text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
            )
        };
        let multiple = save(SaveMode::TextOnly, vec![plain("a"), utf16("needle")]);
        let rich = save(
            SaveMode::Standard,
            vec![
                rep(model::UTI_RTF, b"{rtf}".to_vec()),
                plain("b"),
                rep(UTI_HTML, b"<b>b</b>".to_vec()),
                plain("needle"),
            ],
        );
        // '中' costs two bytes in UTF-16 and three in UTF-8. A second one-byte
        // payload makes the charge exactly twice the summary length.
        let ambiguous = save(SaveMode::TableText, vec![utf16("中"), plain("z")]);
        let malformed = save(
            SaveMode::TextOnly,
            vec![rep(UTI_UTF8_PLAIN_TEXT, vec![0xff]), plain("zz")],
        );
        let legacy = save(
            SaveMode::TextOnly,
            vec![rep(UTI_UTF8_PLAIN_TEXT, b"before\xffneedle".to_vec())],
        );
        let odd = save(
            SaveMode::TextOnly,
            vec![rep(UTI_UTF16_EXTERNAL_PLAIN_TEXT, vec![0, b'c', 1])],
        );
        let raw = db.raw();
        for (id, old) in [(legacy, "before"), (odd, "c")] {
            let sealed = history
                .cipher
                .seal(SUMMARY_AAD, old.as_bytes().to_vec())
                .unwrap();
            raw.execute(
                "UPDATE entries SET size_bytes = size_bytes - length(summary) + length(?2),
                    summary_header = ?1, summary = ?2, summary_complete = 0 WHERE id = ?3",
                params![sealed.header, sealed.ciphertext, id],
            )
            .unwrap();
        }
        let ids = |query| {
            history
                .search(query, 20, || true)
                .unwrap()
                .unwrap()
                .into_iter()
                .map(|summary| summary.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("needle"), [legacy, rich, multiple]);
        assert_eq!(ids("z"), [malformed, ambiguous]);
        assert_eq!(ids("c�"), [odd]);
        assert_eq!(ids("before�needle"), [legacy]);
        assert!(ids("rtf").is_empty());
    }

    #[test]
    fn search_hits_filters_before_matching_and_limiting() {
        let db = TempDb::new();
        let history = db.open();
        let older = save_search_text(&history, Some("included"), "first match");
        let middle = save_search_text(&history, Some("included"), "unrelated");
        let excluded = save_search_text(
            &history,
            Some("excluded"),
            &format!("{}match", "x".repeat(1024)),
        );
        db.raw()
            .execute(
                "UPDATE representations SET data = X'00' WHERE entry_id = ?1",
                [excluded],
            )
            .unwrap();
        let include = |summary: &EntrySummary| summary.source_app.as_deref() == Some("included");

        let results = history
            .search_hits("match", 1, include, || true)
            .unwrap()
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].summary.id, older);
        assert!(results[0].hit.is_some());

        db.raw()
            .execute(
                "UPDATE representations SET data = X'00' WHERE entry_id = ?1",
                [middle],
            )
            .unwrap();
        let results = history
            .search_hits("", 2, include, || true)
            .unwrap()
            .unwrap();
        assert_eq!(
            results
                .iter()
                .map(|result| result.summary.id)
                .collect::<Vec<_>>(),
            [middle, older]
        );
        assert!(results.iter().all(|result| result.hit.is_none()));
        let limited = history
            .search_hits("", 1, include, || true)
            .unwrap()
            .unwrap();
        assert_eq!(limited, results[..1]);
        assert!(history
            .search_hits(
                "",
                0,
                |_| panic!("zero limit should skip the filter"),
                || true
            )
            .unwrap()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn search_hits_keeps_context_past_the_end_of_the_summary() {
        let db = TempDb::new();
        let history = db.open();
        let prefix = "前".repeat(constants::SUMMARY_MAX_CHARS - 2);
        let id = save_search_text(&history, None, &format!("{prefix}命中后文"));

        let mut results = history
            .search_hits("命中", 1, |_| true, || true)
            .unwrap()
            .unwrap();
        let result = results.pop().unwrap();
        assert_eq!(result.summary.id, id);
        assert!(result.summary.summary.ends_with("命中"));
        let hit = result.hit.unwrap();
        assert!(hit.snippet.ends_with("命中后文"));
        assert_eq!(hit.snippet.get(hit.range), Some("命中"));
    }

    #[test]
    fn search_hits_returns_original_utf8_snippets_for_utf8_and_utf16() {
        let db = TempDb::new();
        let history = db.open();
        let matched = "😀Cafe\u{301}\nTAIL";
        let prefix = "前".repeat(4094);
        let suffix = "后".repeat(64);
        let text = format!("{prefix}{matched}{suffix}{matched}");
        let utf8_id = save_search_text(&history, None, &text);
        let mut utf16_data = vec![0xff, 0xfe];
        for unit in text.encode_utf16() {
            utf16_data.extend_from_slice(&unit.to_le_bytes());
        }
        let utf16_id = history
            .save(
                capture(
                    model::now_millis(),
                    None,
                    SaveMode::TextOnly,
                    vec![rep(UTI_UTF16_EXTERNAL_PLAIN_TEXT, utf16_data)],
                ),
                &Retention::default(),
                0,
                &Default::default(),
            )
            .unwrap()
            .unwrap();

        let results = history
            .search_hits("😀cafe\u{301}\ntail", 2, |_| true, || true)
            .unwrap()
            .unwrap();
        assert_eq!(
            results
                .iter()
                .map(|result| result.summary.id)
                .collect::<Vec<_>>(),
            [utf16_id, utf8_id]
        );
        for result in results {
            assert!(!result.summary.summary.contains(matched));
            let hit = result.hit.unwrap();
            assert!(!hit.source);
            assert_eq!(
                hit.snippet,
                format!("{}{matched}{}", "前".repeat(32), "后".repeat(32))
            );
            assert_eq!(hit.range, 96..96 + matched.len());
            assert_eq!(hit.snippet.get(hit.range), Some(matched));
        }
    }

    #[test]
    fn search_hits_prefers_body_and_highlights_the_original_source_or_text() {
        let db = TempDb::new();
        let history = db.open();
        let source = "com.example.Notes";
        let source_only = save_search_text(&history, Some(source), "unrelated");
        let body = save_search_text(&history, Some(source), &format!("{}NOTES", "x".repeat(600)));
        let expanded = save_search_text(&history, None, "left İ right");

        let results = history
            .search_hits("notes", 10, |_| true, || true)
            .unwrap()
            .unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].summary.id, body);
        let hit = results[0].hit.as_ref().unwrap();
        assert!(!hit.source);
        assert_eq!(hit.snippet.get(hit.range.clone()), Some("NOTES"));
        assert_eq!(results[1].summary.id, source_only);
        let hit = results[1].hit.as_ref().unwrap();
        assert!(hit.source);
        assert_eq!(hit.snippet, source);
        assert_eq!(hit.snippet.get(hit.range.clone()), Some("Notes"));

        let results = history
            .search_hits("\u{307}", 1, |summary| summary.id == expanded, || true)
            .unwrap()
            .unwrap();
        let hit = results[0].hit.as_ref().unwrap();
        assert_eq!(hit.snippet.get(hit.range.clone()), Some("İ"));
    }

    #[test]
    fn search_hits_cancels_a_long_utf16_scan_and_discards_earlier_matches() {
        let db = TempDb::new();
        let history = db.open();
        let large = history
            .save(
                capture(
                    model::now_millis(),
                    None,
                    SaveMode::TextOnly,
                    vec![rep(
                        UTI_UTF16_EXTERNAL_PLAIN_TEXT,
                        [0, b'x'].repeat(128 * 1024),
                    )],
                ),
                &Retention::default(),
                0,
                &Default::default(),
            )
            .unwrap()
            .unwrap();
        save_search_text(&history, None, "match");

        let reached_large_entry = std::cell::Cell::new(false);
        let mut checks = 0;
        let results = history
            .search_hits(
                "match",
                2,
                |summary| {
                    reached_large_entry.set(summary.id == large);
                    true
                },
                || {
                    if reached_large_entry.get() {
                        checks += 1;
                    }
                    checks < 16
                },
            )
            .unwrap();
        assert_eq!(results, None);
        assert_eq!(checks, 16);
    }

    #[test]
    fn delete_ids_deletes_only_confirmed_ids_and_rolls_back_on_failure() {
        let db = TempDb::new();
        let history = db.open();
        let first = save_search_text(&history, None, "first");
        let kept = save_search_text(&history, None, "kept");
        let second = save_search_text(&history, None, "second");
        let confirmed = [first, second];
        let new = save_search_text(&history, None, "new");

        history
            .lock_writer()
            .unwrap()
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER fail_delete BEFORE DELETE ON entries
                 WHEN OLD.id = {second} BEGIN SELECT RAISE(ABORT, 'test rollback'); END;"
            ))
            .unwrap();
        assert!(matches!(
            history.delete_ids(&confirmed, i64::MIN, i64::MAX),
            Err(Error::Sqlite(_))
        ));
        for (id, text) in [
            (first, "first"),
            (kept, "kept"),
            (second, "second"),
            (new, "new"),
        ] {
            let capture = history.load(id).unwrap().unwrap();
            assert_eq!(capture.representations[0].data, text.as_bytes());
        }

        history
            .lock_writer()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_delete")
            .unwrap();
        assert_eq!(
            history.delete_ids(&confirmed, i64::MIN, i64::MAX).unwrap(),
            confirmed
        );
        assert!(history
            .delete_ids(&[first, first, second], i64::MIN, i64::MAX)
            .unwrap()
            .is_empty());
        assert!(history
            .delete_ids(&[], i64::MIN, i64::MAX)
            .unwrap()
            .is_empty());
        let ids = history
            .summaries(10, 0)
            .unwrap()
            .into_iter()
            .map(|summary| summary.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, [new, kept]);
        let connection = db.raw();
        let mut stmt = connection
            .prepare("SELECT entry_id FROM representations ORDER BY entry_id")
            .unwrap();
        let ids = stmt
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(ids, [kept, new]);
    }

    #[test]
    fn delete_ids_rechecks_copy_time_and_includes_both_boundaries() {
        let db = TempDb::new();
        let history = db.open();
        let end = model::now_millis() - 1000;
        let start = end - 1000;
        let save = |created_at, text: &str| {
            history
                .save(
                    capture(
                        created_at,
                        None,
                        SaveMode::TextOnly,
                        vec![rep(UTI_UTF8_PLAIN_TEXT, text.as_bytes().to_vec())],
                    ),
                    &Retention::default(),
                    0,
                    &Default::default(),
                )
                .unwrap()
        };
        let before = save(start - 1, "before").unwrap();
        let at_start = save(start, "start").unwrap();
        let at_end = save(end, "end").unwrap();
        let copied_again = save(start + 1, "copied again").unwrap();
        let confirmed = [at_end, copied_again, before, at_start, at_end, i64::MAX];

        assert_eq!(save(end + 1, "copied again"), None);
        let unconfirmed = save(start + 1, "unconfirmed").unwrap();
        assert!(history
            .delete_ids(&confirmed, end, start)
            .unwrap()
            .is_empty());
        assert_eq!(
            history.delete_ids(&confirmed, start, end).unwrap(),
            [at_end, at_start]
        );

        assert!(history.load(at_start).unwrap().is_none());
        assert!(history.load(at_end).unwrap().is_none());
        for (id, created_at, text) in [
            (before, start - 1, "before"),
            (copied_again, end + 1, "copied again"),
            (unconfirmed, start + 1, "unconfirmed"),
        ] {
            let kept = history.load(id).unwrap().unwrap();
            assert_eq!(kept.created_at, created_at);
            assert_eq!(kept.representations[0].data, text.as_bytes());
        }
    }

    #[test]
    fn prune_removes_excess_corrupt_size_and_skips_when_unlimited() {
        let db = TempDb::new();
        let history = History::open(&db.path, [9; 32]).unwrap();
        let now = model::now_millis();
        let unlimited = Retention {
            max_entries: 0,
            max_age_days: 0,
            max_bytes: None,
        };
        let old = history
            .save(
                capture(
                    now - 10,
                    None,
                    SaveMode::TextOnly,
                    vec![rep(UTI_UTF8_PLAIN_TEXT, b"old".to_vec())],
                ),
                &unlimited,
                0,
                &Default::default(),
            )
            .unwrap()
            .unwrap();
        let newest = history
            .save(
                capture(
                    now,
                    None,
                    SaveMode::TextOnly,
                    vec![rep(UTI_UTF8_PLAIN_TEXT, b"new".to_vec())],
                ),
                &unlimited,
                0,
                &Default::default(),
            )
            .unwrap()
            .unwrap();
        Connection::open(&db.path)
            .unwrap()
            .execute("UPDATE entries SET size_bytes = -1 WHERE id = ?1", [old])
            .unwrap();
        assert_eq!(history.prune_estimate(&unlimited).unwrap().total(), 0);
        let strict = Retention {
            max_entries: 1,
            max_age_days: 7,
            max_bytes: Some(256 * crate::constants::MIB),
        };
        history.prune(&strict).unwrap();
        assert!(history.load(old).unwrap().is_none());
        assert!(history.load(newest).unwrap().is_some());
    }

    #[test]
    fn cjk_and_short_rich_text_skip_representation_queries_on_search_miss() {
        let db = TempDb::new();
        let history = db.open();
        let now = model::now_millis();
        let save = |mode, reps| {
            history
                .save(
                    capture(now, Some("notes"), mode, reps),
                    &Retention::default(),
                    0,
                    &Default::default(),
                )
                .unwrap()
                .unwrap()
        };
        let cjk = save(
            SaveMode::TextOnly,
            vec![rep(UTI_UTF8_PLAIN_TEXT, "你好世界测试中文".as_bytes().to_vec())],
        );
        let cjk_bom = save(
            SaveMode::TextOnly,
            vec![rep(
                UTI_UTF8_PLAIN_TEXT,
                [b"\xef\xbb\xbf".as_slice(), "中文摘要".as_bytes()].concat(),
            )],
        );
        let rich = save(
            SaveMode::Standard,
            vec![
                rep(UTI_HTML, b"<b>hello</b>".repeat(1024)),
                rep(UTI_UTF8_PLAIN_TEXT, "短富文本你好".as_bytes().to_vec()),
            ],
        );
        let utf16_bom = save(
            SaveMode::TextOnly,
            vec![rep(
                UTI_UTF16_EXTERNAL_PLAIN_TEXT,
                [0xfe, 0xff]
                    .into_iter()
                    .chain("日本語".encode_utf16().flat_map(u16::to_be_bytes))
                    .collect(),
            )],
        );
        // Multiple plain-text reps must still scan bodies even when CJK.
        let multi = save(
            SaveMode::TableText,
            vec![
                rep(
                    UTI_UTF16_EXTERNAL_PLAIN_TEXT,
                    "中".encode_utf16().flat_map(u16::to_be_bytes).collect(),
                ),
                rep(UTI_UTF8_PLAIN_TEXT, b"z".to_vec()),
            ],
        );
        // Overflowing expression triggers only if SQLite reads representations.
        db.raw()
            .execute_batch(
                "ALTER TABLE representations RENAME TO bodies;
                 CREATE VIEW representations AS
                 SELECT entry_id, ord, uti, header, abs(-9223372036854775808) AS data FROM bodies;",
            )
            .unwrap();
        let search = |query: &str, allowed: &[i64]| {
            history.search_hits_filtered(
                query,
                10,
                |id| allowed.contains(&id),
                None,
                || true,
            )
        };
        let fast = [cjk, cjk_bom, rich, utf16_bom];
        assert!(search("absent", &fast).unwrap().unwrap().is_empty());
        assert_eq!(search("你好", &fast).unwrap().unwrap().len(), 2);
        assert_eq!(search("notes", &fast).unwrap().unwrap().len(), 4);
        assert!(matches!(search("z", &[multi]), Err(Error::Sqlite(_))));
    }

    #[test]
    fn upgrade_from_v2_adds_summary_complete_defaulting_to_zero() {
        let db = TempDb::new();
        let v2 = db.raw();
        v2.execute_batch(
            "CREATE TABLE entries (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                created_at INTEGER NOT NULL,
                kind INTEGER NOT NULL,
                source_app TEXT,
                mode INTEGER NOT NULL,
                summary_header BLOB NOT NULL,
                summary BLOB NOT NULL,
                size_bytes INTEGER NOT NULL,
                has_text INTEGER NOT NULL
            );",
        )
        .unwrap();
        v2.execute_batch(REPRESENTATIONS_SQL).unwrap();
        v2.pragma_update(None, "user_version", 2).unwrap();
        let cipher = Cipher::new(&[0x5A; 32]);
        let sealed_summary = cipher.seal(SUMMARY_AAD, "旧记录".as_bytes().to_vec()).unwrap();
        let sealed_body = cipher
            .seal(REPRESENTATION_AAD, "旧记录".as_bytes().to_vec())
            .unwrap();
        v2.execute(
            "INSERT INTO entries
                (created_at, kind, source_app, mode, summary_header, summary, size_bytes, has_text)
             VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, 1)",
            params![
                model::now_millis(),
                EntryKind::Text.code(),
                SaveMode::TextOnly.code(),
                sealed_summary.header.as_slice(),
                sealed_summary.ciphertext.as_slice(),
                18i64,
            ],
        )
        .unwrap();
        let old_id = v2.last_insert_rowid();
        v2.execute(
            "INSERT INTO representations (entry_id, ord, uti, header, data)
             VALUES (?1, 0, ?2, ?3, ?4)",
            params![
                old_id,
                UTI_UTF8_PLAIN_TEXT,
                sealed_body.header.as_slice(),
                sealed_body.ciphertext.as_slice(),
            ],
        )
        .unwrap();
        drop(v2);

        assert!(matches!(
            History::open(&db.path, [0; 32]),
            Err(Error::Decryption)
        ));
        let history = db.open();
        let new_id = save_search_text(&history, None, "新中文");
        let raw = db.raw();
        let version: i64 = raw
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let old_flag: i64 = raw
            .query_row(
                "SELECT summary_complete FROM entries WHERE id = ?1",
                [old_id],
                |row| row.get(0),
            )
            .unwrap();
        let new_flag: i64 = raw
            .query_row(
                "SELECT summary_complete FROM entries WHERE id = ?1",
                [new_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old_flag, 1);
        assert_eq!(new_flag, 1);
        assert_eq!(
            history.load(old_id).unwrap().unwrap().representations[0].data,
            "旧记录".as_bytes()
        );
    }

    #[test]
    fn v3_open_backfills_only_qualifying_rows_and_skips_legacy_truncated() {
        let db = TempDb::new();
        let history = db.open();
        let save = |mode, reps| {
            history
                .save(
                    capture(model::now_millis(), None, mode, reps),
                    &Retention::default(),
                    0,
                    &Default::default(),
                )
                .unwrap()
                .unwrap()
        };
        let valid_cjk = save(
            SaveMode::TextOnly,
            vec![rep(UTI_UTF8_PLAIN_TEXT, "中文回填".as_bytes().to_vec())],
        );
        let valid_rich = save(
            SaveMode::Standard,
            vec![
                rep(UTI_HTML, b"<b>hi</b>".to_vec()),
                rep(UTI_UTF8_PLAIN_TEXT, "富文本回填".as_bytes().to_vec()),
            ],
        );
        let truncated_legacy = save(
            SaveMode::TextOnly,
            vec![rep(UTI_UTF8_PLAIN_TEXT, b"before\xffneedle".to_vec())],
        );
        let utf16_row = save(
            SaveMode::TextOnly,
            vec![rep(
                UTI_UTF16_EXTERNAL_PLAIN_TEXT,
                "日本語".encode_utf16().flat_map(u16::to_be_bytes).collect(),
            )],
        );
        let multi_plain = save(
            SaveMode::TextOnly,
            vec![
                rep(UTI_UTF8_PLAIN_TEXT, b"a".to_vec()),
                rep(model::UTI_PLAIN_TEXT, b"b".to_vec()),
            ],
        );

        let raw = db.raw();
        let sealed = history
            .cipher
            .seal(SUMMARY_AAD, b"before".to_vec())
            .unwrap();
        raw.execute(
            "UPDATE entries SET summary_header = ?1, summary = ?2 WHERE id = ?3",
            params![sealed.header.as_slice(), sealed.ciphertext.as_slice(), truncated_legacy],
        )
        .unwrap();
        raw.execute("UPDATE entries SET summary_complete = 0", [])
            .unwrap();
        drop(raw);
        drop(history);

        let reopened = db.open();
        let flag = |id: i64| -> i64 {
            db.raw()
                .query_row(
                    "SELECT summary_complete FROM entries WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(flag(valid_cjk), 1);
        assert_eq!(flag(valid_rich), 1);
        assert_eq!(flag(truncated_legacy), 0);
        assert_eq!(flag(utf16_row), 0);
        assert_eq!(flag(multi_plain), 0);

        // Legacy truncated row still finds "needle" in representations.
        let hits = reopened.search("needle", 10, || true).unwrap().unwrap();
        assert_eq!(hits.iter().map(|s| s.id).collect::<Vec<_>>(), [truncated_legacy]);

        // Reopening again leaves non-qualifying rows untouched with 0 writes.
        drop(reopened);
        db.raw()
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        let before_wal = fs::metadata(db.dir.join("history.db-wal"))
            .map_or(0, |m| m.len());
        let _reopened2 = db.open();
        let after_wal = fs::metadata(db.dir.join("history.db-wal"))
            .map_or(0, |m| m.len());
        assert_eq!(before_wal, 0);
        assert_eq!(after_wal, 0);
    }

    #[test]
    fn wal_header_scan_and_signed_main_header_version() {
        fn build_wal(big_endian: bool, page_size: u32, salt: [u8; 8], frames: &[(u32, [u8; 8])]) -> Vec<u8> {
            let magic: u32 = if big_endian { 0x377f_0683 } else { 0x377f_0682 };
            let mut buf = Vec::with_capacity(32 + frames.len() * (24 + page_size as usize));
            buf.extend_from_slice(&magic.to_be_bytes());
            buf.extend_from_slice(&3_007_000u32.to_be_bytes());
            buf.extend_from_slice(&page_size.to_be_bytes());
            buf.extend_from_slice(&1u32.to_be_bytes());
            buf.extend_from_slice(&salt);
            let (s0, s1) = wal_checksum(&buf[..24], 0, 0, big_endian);
            buf.extend_from_slice(&s0.to_be_bytes());
            buf.extend_from_slice(&s1.to_be_bytes());
            for &(pgno, frame_salt) in frames {
                buf.extend_from_slice(&pgno.to_be_bytes());
                buf.extend_from_slice(&0u32.to_be_bytes());
                buf.extend_from_slice(&frame_salt);
                buf.extend_from_slice(&[0u8; 8]);
                buf.resize(buf.len() + page_size as usize, 0xaa);
            }
            buf
        }

        let dir = std::env::temp_dir().join(format!(
            "clipmini-wal-scan-test-{}",
            std::process::id()
        ));
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).unwrap();
        let wal_path = dir.join("test.db-wal");
        let active_salt = [1, 2, 3, 4, 5, 6, 7, 8];
        let old_salt = [9, 9, 9, 9, 9, 9, 9, 9];

        for big_endian in [false, true] {
            let wal = build_wal(big_endian, 4096, active_salt, &[(2, active_salt), (3, active_salt)]);
            fs::write(&wal_path, wal).unwrap();
            assert_eq!(scan_wal_for_page_one(&wal_path).unwrap(), WalPage1Scan::NoPage1);

            let wal = build_wal(big_endian, 4096, active_salt, &[(2, active_salt), (1, old_salt)]);
            fs::write(&wal_path, wal).unwrap();
            assert_eq!(scan_wal_for_page_one(&wal_path).unwrap(), WalPage1Scan::NoPage1);

            let wal = build_wal(big_endian, 4096, active_salt, &[(2, active_salt), (1, active_salt)]);
            fs::write(&wal_path, wal).unwrap();
            assert_eq!(
                scan_wal_for_page_one(&wal_path).unwrap(),
                WalPage1Scan::MayModifyPage1
            );

            let mut bad_cksum = build_wal(big_endian, 4096, active_salt, &[(2, active_salt)]);
            bad_cksum[30] ^= 1;
            fs::write(&wal_path, bad_cksum).unwrap();
            assert_eq!(scan_wal_for_page_one(&wal_path).unwrap(), WalPage1Scan::Unknown);

            let zero_pgno = build_wal(big_endian, 4096, active_salt, &[(0, active_salt)]);
            fs::write(&wal_path, zero_pgno).unwrap();
            assert_eq!(scan_wal_for_page_one(&wal_path).unwrap(), WalPage1Scan::Unknown);
        }

        fs::write(&wal_path, vec![0u8; 16]).unwrap();
        assert_eq!(scan_wal_for_page_one(&wal_path).unwrap(), WalPage1Scan::Unknown);

        let mut bad_magic = build_wal(false, 4096, active_salt, &[(2, active_salt)]);
        bad_magic[0] = 0xff;
        fs::write(&wal_path, bad_magic).unwrap();
        assert_eq!(scan_wal_for_page_one(&wal_path).unwrap(), WalPage1Scan::Unknown);
        fs::remove_dir_all(&dir).ok();

        // Signed negative user_version in main DB header (no WAL).
        let neg = TempDb::new();
        neg.raw()
            .execute_batch("PRAGMA user_version = -1;")
            .unwrap();
        assert!(matches!(
            History::open(&neg.path, [0x5a; 32]),
            Err(Error::UnsupportedSchemaVersion { found: -1 })
        ));

        // Main DB with future user_version overridden by valid version in WAL must open.
        let live = TempDb::new();
        let conn = live.raw();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE entries (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                created_at INTEGER NOT NULL,
                kind INTEGER NOT NULL,
                source_app TEXT,
                mode INTEGER NOT NULL,
                summary_header BLOB NOT NULL,
                summary BLOB NOT NULL,
                size_bytes INTEGER NOT NULL,
                has_text INTEGER NOT NULL,
                summary_complete INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE representations (
                entry_id INTEGER NOT NULL,
                ord INTEGER NOT NULL,
                uti TEXT NOT NULL,
                header BLOB NOT NULL,
                data BLOB NOT NULL,
                PRIMARY KEY (entry_id, ord)
             );
             PRAGMA user_version = 99;
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)
            .unwrap();
        let copy = TempDb::new();
        for name in ["history.db", "history.db-wal"] {
            fs::copy(live.dir.join(name), copy.dir.join(name)).unwrap();
        }
        assert_eq!(
            &fs::read(&copy.path).unwrap()[60..64],
            &99i32.to_be_bytes()
        );
        // Should inspect WAL before rejecting main DB header's version 99.
        inspect_existing_file(&copy.path).unwrap();
        assert!(!copy.dir.join("history.db-shm").exists());
    }

    #[test]
    fn load_first_matching_decrypts_only_first_matching_rep_by_ord() {
        let db = TempDb::new();
        let history = db.open();
        let now = model::now_millis();
        let id = history
            .save(
                capture(
                    now,
                    Some("app"),
                    SaveMode::Standard,
                    vec![
                        rep(UTI_HTML, b"<b>first</b>".to_vec()),
                        rep(UTI_UTF8_PLAIN_TEXT, b"second".to_vec()),
                        rep(UTI_UTF16_EXTERNAL_PLAIN_TEXT, b"\x00t\x00h\x00i\x00r\x00d".to_vec()),
                    ],
                ),
                &Retention::default(),
                0,
                &Default::default(),
            )
            .unwrap()
            .unwrap();

        // Corrupt non-matching reps (ord 0 and ord 2).
        let raw = db.raw();
        raw.execute(
            "UPDATE representations SET data = X'00' WHERE entry_id = ?1 AND ord IN (0, 2)",
            [id],
        )
        .unwrap();

        let matched = history
            .load_first_matching(id, &[UTI_UTF16_EXTERNAL_PLAIN_TEXT, UTI_UTF8_PLAIN_TEXT])
            .unwrap()
            .unwrap();
        assert_eq!(matched.created_at, now);
        assert_eq!(matched.source_app.as_deref(), Some("app"));
        assert_eq!(matched.mode, SaveMode::Standard);
        assert_eq!(matched.representations.len(), 1);
        assert_eq!(matched.representations[0].uti, UTI_UTF8_PLAIN_TEXT);
        assert_eq!(matched.representations[0].data, b"second");

        let empty_utis = history.load_first_matching(id, &[]).unwrap().unwrap();
        assert!(empty_utis.representations.is_empty());

        let no_match = history
            .load_first_matching(id, &[UTI_PNG])
            .unwrap()
            .unwrap();
        assert!(no_match.representations.is_empty());

        assert!(matches!(
            history.load_first_matching(id, &[UTI_HTML]),
            Err(Error::Decryption)
        ));

        assert!(history
            .load_first_matching(id + 99, &[UTI_UTF8_PLAIN_TEXT])
            .unwrap()
            .is_none());

        raw.execute("UPDATE entries SET created_at = 0 WHERE id = ?1", [id])
            .unwrap();
        assert!(history
            .load_first_matching(id, &[UTI_UTF8_PLAIN_TEXT])
            .unwrap()
            .is_none());
    }
}
