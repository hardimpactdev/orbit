//! 4-table turn-blob SQLite sink for the v3 [`crate::ThreadActor`] storage engine (M2.3).
//!
//! Replaces the multi-table event-sourced hot path (`events` + `entities` + `history_rows` +
//! `shell_changes`) with exactly four lean `WITHOUT ROWID` tables:
//!
//! 1. `threads` — thread metadata and monotonic `next_turn_idx`.
//! 2. `turns` — immutable settled turns encoded as `postcard` + transparent `lz4_flex` (> 4 KiB)
//!    blobs keyed by `(thread_id, turn_idx)`.
//! 3. `active_draft` — at most one row per running thread, overwritten every ~3 seconds mid-turn
//!    for `SIGKILL` crash recovery.
//! 4. `receipts` — `command_id` idempotency table.
//!
//! Also provides [`TurnStore::migrate_from_v2_sqlite`] for lossless, idempotent migration from a
//! legacy v2 `engine.sqlite` database without mutating the source file.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use conn_proto::{
    DEFAULT_MAX_DECODED_BYTES, Turn, TurnItem, TurnItemKind, TurnItemStatus, TurnStatus,
    decode_frame_with_limit, encode_frame,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::Value;

use crate::lock;

/// Per-connection prepared statement cache capacity.
const STMT_CACHE_CAPACITY: usize = 32;

/// Exactly four lean tables backing M2.3 turn-blob storage.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS threads (
  thread_id     TEXT PRIMARY KEY,
  project_id    TEXT NOT NULL DEFAULT '',
  title         TEXT NOT NULL DEFAULT '',
  status        TEXT NOT NULL DEFAULT 'idle',
  next_turn_idx INTEGER NOT NULL DEFAULT 0,
  created_at_ms INTEGER NOT NULL DEFAULT 0,
  updated_at_ms INTEGER NOT NULL DEFAULT 0,
  meta_blob     BLOB NOT NULL DEFAULT X''
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS turns (
  thread_id       TEXT NOT NULL,
  turn_idx        INTEGER NOT NULL,
  turn_id         TEXT NOT NULL,
  status          TEXT NOT NULL,
  created_at_ms   INTEGER NOT NULL,
  completed_at_ms INTEGER,
  blob            BLOB NOT NULL,
  PRIMARY KEY (thread_id, turn_idx)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS active_draft (
  thread_id     TEXT PRIMARY KEY,
  turn_idx      INTEGER NOT NULL,
  turn_id       TEXT NOT NULL,
  epoch         INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL,
  blob          BLOB NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS receipts (
  command_id    TEXT PRIMARY KEY,
  thread_id     TEXT NOT NULL,
  command_type  TEXT NOT NULL,
  turn_idx      INTEGER,
  created_at_ms INTEGER NOT NULL,
  result_blob   BLOB NOT NULL DEFAULT X''
) WITHOUT ROWID;
";

/// Stored metadata row in the `threads` table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredThread {
    pub thread_id: String,
    pub project_id: String,
    pub title: String,
    pub status: String,
    pub next_turn_idx: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub meta_blob: Vec<u8>,
}

impl StoredThread {
    /// Creates a minimal thread metadata row ready for insertion.
    #[must_use]
    pub fn new(thread_id: impl Into<String>, project_id: impl Into<String>, now_ms: i64) -> Self {
        Self {
            thread_id: thread_id.into(),
            project_id: project_id.into(),
            title: String::new(),
            status: "idle".to_owned(),
            next_turn_idx: 0,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            meta_blob: Vec::new(),
        }
    }
}

/// One mid-turn crash-recovery draft stored in `active_draft`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveDraft {
    pub thread_id: String,
    pub turn_idx: u64,
    pub turn_id: String,
    pub epoch: u64,
    pub updated_at_ms: i64,
    pub turn: Turn,
}

/// One command idempotency receipt stored in `receipts`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnReceipt {
    pub command_id: String,
    pub thread_id: String,
    pub command_type: String,
    pub turn_idx: Option<u64>,
    pub created_at_ms: i64,
    pub result_blob: Vec<u8>,
}

/// Result of recovering one uncommitted `active_draft` row after a crash (`SIGKILL`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveredDraft {
    pub thread_id: String,
    pub turn_idx: u64,
    pub turn_id: String,
    pub epoch: u64,
    pub recovered_turn: Turn,
}

/// Contiguous slice of turns returned by [`TurnStore::read_turns_before`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnPageResult {
    pub turns: Vec<Turn>,
    pub total_turns: u64,
    pub has_more: bool,
}

/// Summary returned by [`TurnStore::migrate_from_v2_sqlite`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MigrationReport {
    pub threads_migrated: u64,
    pub turns_migrated: u64,
    pub items_migrated: u64,
    pub receipts_migrated: u64,
    pub source_bytes: u64,
    pub target_bytes: u64,
}

/// Point-in-time snapshot of SQLite write counters for benchmarks and verification.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TurnStoreWriteStats {
    pub transactions: u64,
    pub statements: u64,
    pub draft_flushes: u64,
    pub settled_turns: u64,
    pub blob_bytes_written: u64,
}

#[derive(Default)]
struct WriteCounters {
    transactions: AtomicU64,
    statements: AtomicU64,
    draft_flushes: AtomicU64,
    settled_turns: AtomicU64,
    blob_bytes_written: AtomicU64,
}

impl WriteCounters {
    fn snapshot(&self) -> TurnStoreWriteStats {
        TurnStoreWriteStats {
            transactions: self.transactions.load(Ordering::Relaxed),
            statements: self.statements.load(Ordering::Relaxed),
            draft_flushes: self.draft_flushes.load(Ordering::Relaxed),
            settled_turns: self.settled_turns.load(Ordering::Relaxed),
            blob_bytes_written: self.blob_bytes_written.load(Ordering::Relaxed),
        }
    }
}

/// 4-table turn-blob SQLite sink (`threads`, `turns`, `active_draft`, `receipts`).
pub struct TurnStore {
    conn: Mutex<Connection>,
    path: Option<PathBuf>,
    counters: WriteCounters,
}

impl std::fmt::Debug for TurnStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnStore")
            .field("path", &self.path)
            .field("stats", &self.write_stats())
            .finish_non_exhaustive()
    }
}

fn store_err(context: &str, err: impl std::fmt::Display) -> String {
    format!("turn_store ({context}): {err}")
}

fn turn_status_str(status: TurnStatus) -> &'static str {
    match status {
        TurnStatus::Running => "running",
        TurnStatus::Completed => "completed",
        TurnStatus::Interrupted => "interrupted",
        TurnStatus::Failed => "failed",
    }
}

fn configure_connection(conn: &Connection) -> Result<(), String> {
    conn.set_prepared_statement_cache_capacity(STMT_CACHE_CAPACITY);
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA cache_size = -4096;
         PRAGMA temp_store = MEMORY;
         PRAGMA foreign_keys = OFF;",
    )
    .map_err(|e| store_err("pragmas", e))?;
    conn.execute_batch(SCHEMA)
        .map_err(|e| store_err("schema", e))?;
    Ok(())
}

impl TurnStore {
    /// Opens or creates the 4-table turn-blob SQLite database at `path`.
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| store_err("mkdir", e))?;
        }
        let conn = Connection::open(path).map_err(|e| store_err("open", e))?;
        configure_connection(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            path: Some(path.to_path_buf()),
            counters: WriteCounters::default(),
        })
    }

    /// Opens an in-memory 4-table turn-blob SQLite store for unit tests.
    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| store_err("open_in_memory", e))?;
        configure_connection(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            path: None,
            counters: WriteCounters::default(),
        })
    }

    /// Returns the filesystem path of the SQLite database, if file-backed.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Returns cumulative SQLite write counters for this store instance.
    #[must_use]
    pub fn write_stats(&self) -> TurnStoreWriteStats {
        self.counters.snapshot()
    }

    /// Lists all user tables in this SQLite database (always the 4 canonical tables).
    pub fn table_names(&self) -> Result<Vec<String>, String> {
        let conn = lock(&self.conn);
        let mut stmt = conn
            .prepare_cached(
                "SELECT name FROM sqlite_schema
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
                 ORDER BY name",
            )
            .map_err(|e| store_err("table_names", e))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| store_err("table_names", e))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| store_err("table_names", e))
    }

    /// Upserts a thread metadata row while preserving any higher `next_turn_idx`.
    pub fn upsert_thread(&self, thread: &StoredThread) -> Result<(), String> {
        let conn = lock(&self.conn);
        let next_idx = i64::try_from(thread.next_turn_idx).unwrap_or(i64::MAX);
        conn.prepare_cached(
            "INSERT INTO threads
               (thread_id, project_id, title, status, next_turn_idx, created_at_ms, updated_at_ms, meta_blob)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(thread_id) DO UPDATE SET
               project_id    = CASE WHEN excluded.project_id != '' THEN excluded.project_id ELSE threads.project_id END,
               title         = CASE WHEN excluded.title != '' THEN excluded.title ELSE threads.title END,
               status        = excluded.status,
               next_turn_idx = MAX(threads.next_turn_idx, excluded.next_turn_idx),
               updated_at_ms = MAX(threads.updated_at_ms, excluded.updated_at_ms),
               meta_blob     = CASE WHEN length(excluded.meta_blob) > 0 THEN excluded.meta_blob ELSE threads.meta_blob END",
        )
        .map_err(|e| store_err("upsert_thread", e))?
        .execute(params![
            thread.thread_id,
            thread.project_id,
            thread.title,
            thread.status,
            next_idx,
            thread.created_at_ms,
            thread.updated_at_ms,
            thread.meta_blob,
        ])
        .map_err(|e| store_err("upsert_thread", e))?;
        self.counters.transactions.fetch_add(1, Ordering::Relaxed);
        self.counters.statements.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Fetches a thread row by `thread_id`.
    pub fn get_thread(&self, thread_id: &str) -> Result<Option<StoredThread>, String> {
        let conn = lock(&self.conn);
        conn.prepare_cached(
            "SELECT thread_id, project_id, title, status, next_turn_idx, created_at_ms, updated_at_ms, meta_blob
             FROM threads WHERE thread_id = ?1",
        )
        .map_err(|e| store_err("get_thread", e))?
        .query_row([thread_id], |row| {
            let next_raw: i64 = row.get(4)?;
            Ok(StoredThread {
                thread_id: row.get(0)?,
                project_id: row.get(1)?,
                title: row.get(2)?,
                status: row.get(3)?,
                next_turn_idx: u64::try_from(next_raw).unwrap_or(0),
                created_at_ms: row.get(5)?,
                updated_at_ms: row.get(6)?,
                meta_blob: row.get(7)?,
            })
        })
        .optional()
        .map_err(|e| store_err("get_thread", e))
    }

    /// Lists all stored threads ordered by `updated_at_ms DESC`.
    pub fn list_threads(&self) -> Result<Vec<StoredThread>, String> {
        let conn = lock(&self.conn);
        let mut stmt = conn
            .prepare_cached(
                "SELECT thread_id, project_id, title, status, next_turn_idx, created_at_ms, updated_at_ms, meta_blob
                 FROM threads ORDER BY updated_at_ms DESC, thread_id ASC",
            )
            .map_err(|e| store_err("list_threads", e))?;
        let rows = stmt
            .query_map([], |row| {
                let next_raw: i64 = row.get(4)?;
                Ok(StoredThread {
                    thread_id: row.get(0)?,
                    project_id: row.get(1)?,
                    title: row.get(2)?,
                    status: row.get(3)?,
                    next_turn_idx: u64::try_from(next_raw).unwrap_or(0),
                    created_at_ms: row.get(5)?,
                    updated_at_ms: row.get(6)?,
                    meta_blob: row.get(7)?,
                })
            })
            .map_err(|e| store_err("list_threads", e))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| store_err("list_threads", e))
    }

    /// Returns the next monotonic `turn_idx` for `thread_id` (0 when no turns exist).
    pub fn next_turn_idx(&self, thread_id: &str) -> Result<u64, String> {
        let conn = lock(&self.conn);
        let from_thread: Option<i64> = conn
            .prepare_cached("SELECT next_turn_idx FROM threads WHERE thread_id = ?1")
            .map_err(|e| store_err("next_turn_idx", e))?
            .query_row([thread_id], |row| row.get(0))
            .optional()
            .map_err(|e| store_err("next_turn_idx", e))?;
        let from_turns: Option<i64> = conn
            .prepare_cached("SELECT MAX(turn_idx) FROM turns WHERE thread_id = ?1")
            .map_err(|e| store_err("next_turn_idx", e))?
            .query_row([thread_id], |row| row.get(0))
            .optional()
            .map_err(|e| store_err("next_turn_idx", e))?
            .flatten();
        let t_next = from_thread.and_then(|v| u64::try_from(v).ok()).unwrap_or(0);
        let max_next = from_turns
            .and_then(|v| u64::try_from(v).ok())
            .map_or(0, |v| v.saturating_add(1));
        Ok(t_next.max(max_next))
    }

    /// Looks up a command idempotency receipt in `receipts`.
    pub fn get_receipt(&self, command_id: &str) -> Result<Option<TurnReceipt>, String> {
        let conn = lock(&self.conn);
        conn.prepare_cached(
            "SELECT command_id, thread_id, command_type, turn_idx, created_at_ms, result_blob
             FROM receipts WHERE command_id = ?1",
        )
        .map_err(|e| store_err("get_receipt", e))?
        .query_row([command_id], |row| {
            let turn_idx_raw: Option<i64> = row.get(3)?;
            Ok(TurnReceipt {
                command_id: row.get(0)?,
                thread_id: row.get(1)?,
                command_type: row.get(2)?,
                turn_idx: turn_idx_raw.and_then(|v| u64::try_from(v).ok()),
                created_at_ms: row.get(4)?,
                result_blob: row.get(5)?,
            })
        })
        .optional()
        .map_err(|e| store_err("get_receipt", e))
    }

    /// Inserts a receipt if not already present (returns `true` if inserted, `false` if duplicate).
    pub fn put_receipt(&self, receipt: &TurnReceipt) -> Result<bool, String> {
        let conn = lock(&self.conn);
        let turn_idx = receipt
            .turn_idx
            .map(|v| i64::try_from(v).unwrap_or(i64::MAX));
        let changed = conn
            .prepare_cached(
                "INSERT OR IGNORE INTO receipts
                   (command_id, thread_id, command_type, turn_idx, created_at_ms, result_blob)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .map_err(|e| store_err("put_receipt", e))?
            .execute(params![
                receipt.command_id,
                receipt.thread_id,
                receipt.command_type,
                turn_idx,
                receipt.created_at_ms,
                receipt.result_blob,
            ])
            .map_err(|e| store_err("put_receipt", e))?;
        self.counters.transactions.fetch_add(1, Ordering::Relaxed);
        self.counters.statements.fetch_add(1, Ordering::Relaxed);
        Ok(changed > 0)
    }

    /// Overwrites the single crash-recovery row in `active_draft` for a running thread (~3s cadence).
    pub fn write_active_draft(&self, draft: &ActiveDraft) -> Result<usize, String> {
        let blob = encode_frame(&draft.turn).map_err(|e| store_err("encode_active_draft", e))?;
        let blob_len = blob.len();
        let conn = lock(&self.conn);
        let turn_idx = i64::try_from(draft.turn_idx).unwrap_or(i64::MAX);
        let epoch = i64::try_from(draft.epoch).unwrap_or(i64::MAX);
        conn.prepare_cached(
            "INSERT OR REPLACE INTO active_draft
               (thread_id, turn_idx, turn_id, epoch, updated_at_ms, blob)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .map_err(|e| store_err("write_active_draft", e))?
        .execute(params![
            draft.thread_id,
            turn_idx,
            draft.turn_id,
            epoch,
            draft.updated_at_ms,
            blob,
        ])
        .map_err(|e| store_err("write_active_draft", e))?;
        self.counters.transactions.fetch_add(1, Ordering::Relaxed);
        self.counters.statements.fetch_add(1, Ordering::Relaxed);
        self.counters.draft_flushes.fetch_add(1, Ordering::Relaxed);
        self.counters
            .blob_bytes_written
            .fetch_add(blob_len as u64, Ordering::Relaxed);
        Ok(blob_len)
    }

    /// Reads the current `active_draft` row for `thread_id`, if any.
    pub fn read_active_draft(&self, thread_id: &str) -> Result<Option<ActiveDraft>, String> {
        let conn = lock(&self.conn);
        let row: Option<(String, i64, String, i64, i64, Vec<u8>)> = conn
            .prepare_cached(
                "SELECT thread_id, turn_idx, turn_id, epoch, updated_at_ms, blob
                 FROM active_draft WHERE thread_id = ?1",
            )
            .map_err(|e| store_err("read_active_draft", e))?
            .query_row([thread_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .optional()
            .map_err(|e| store_err("read_active_draft", e))?;
        let Some((thread_id, turn_idx, turn_id, epoch, updated_at_ms, blob)) = row else {
            return Ok(None);
        };
        let turn: Turn = decode_frame_with_limit(&blob, DEFAULT_MAX_DECODED_BYTES)
            .map_err(|e| store_err("decode_active_draft", e))?;
        Ok(Some(ActiveDraft {
            thread_id,
            turn_idx: u64::try_from(turn_idx).unwrap_or(0),
            turn_id,
            epoch: u64::try_from(epoch).unwrap_or(0),
            updated_at_ms,
            turn,
        }))
    }

    /// Atomically commits one immutable settled [`Turn`] blob into `turns`, advances
    /// `threads.next_turn_idx`, clears `active_draft` for the thread, and records any receipt.
    pub fn commit_settled_turn(
        &self,
        turn: &Turn,
        receipt: Option<&TurnReceipt>,
    ) -> Result<usize, String> {
        let blob = encode_frame(turn).map_err(|e| store_err("encode_turn", e))?;
        let blob_len = blob.len();
        let mut conn = lock(&self.conn);
        let tx = conn
            .transaction()
            .map_err(|e| store_err("commit_settled_turn_tx", e))?;
        let turn_idx = i64::try_from(turn.turn_idx).unwrap_or(i64::MAX);
        let next_turn_idx = i64::try_from(turn.turn_idx.saturating_add(1)).unwrap_or(i64::MAX);
        let updated_at = turn.completed_at_ms.unwrap_or(turn.created_at_ms);

        tx.prepare_cached(
            "INSERT OR REPLACE INTO turns
               (thread_id, turn_idx, turn_id, status, created_at_ms, completed_at_ms, blob)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .map_err(|e| store_err("insert_turn", e))?
        .execute(params![
            turn.thread_id,
            turn_idx,
            turn.turn_id,
            turn_status_str(turn.status),
            turn.created_at_ms,
            turn.completed_at_ms,
            blob,
        ])
        .map_err(|e| store_err("insert_turn", e))?;

        tx.prepare_cached(
            "INSERT INTO threads
               (thread_id, project_id, title, status, next_turn_idx, created_at_ms, updated_at_ms, meta_blob)
             VALUES (?1, '', '', 'idle', ?2, ?3, ?4, X'')
             ON CONFLICT(thread_id) DO UPDATE SET
               status        = 'idle',
               next_turn_idx = MAX(threads.next_turn_idx, excluded.next_turn_idx),
               updated_at_ms = MAX(threads.updated_at_ms, excluded.updated_at_ms)",
        )
        .map_err(|e| store_err("update_thread_next", e))?
        .execute(params![
            turn.thread_id,
            next_turn_idx,
            turn.created_at_ms,
            updated_at,
        ])
        .map_err(|e| store_err("update_thread_next", e))?;

        tx.prepare_cached("DELETE FROM active_draft WHERE thread_id = ?1")
            .map_err(|e| store_err("clear_active_draft", e))?
            .execute([&turn.thread_id])
            .map_err(|e| store_err("clear_active_draft", e))?;

        let mut stmts: u64 = 3;
        if let Some(receipt) = receipt {
            let r_turn_idx = receipt
                .turn_idx
                .map(|v| i64::try_from(v).unwrap_or(i64::MAX));
            tx.prepare_cached(
                "INSERT OR REPLACE INTO receipts
                   (command_id, thread_id, command_type, turn_idx, created_at_ms, result_blob)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .map_err(|e| store_err("insert_receipt", e))?
            .execute(params![
                receipt.command_id,
                receipt.thread_id,
                receipt.command_type,
                r_turn_idx,
                receipt.created_at_ms,
                receipt.result_blob,
            ])
            .map_err(|e| store_err("insert_receipt", e))?;
            stmts += 1;
        }

        tx.commit()
            .map_err(|e| store_err("commit_settled_turn", e))?;
        self.counters.transactions.fetch_add(1, Ordering::Relaxed);
        self.counters.statements.fetch_add(stmts, Ordering::Relaxed);
        self.counters.settled_turns.fetch_add(1, Ordering::Relaxed);
        self.counters
            .blob_bytes_written
            .fetch_add(blob_len as u64, Ordering::Relaxed);
        Ok(blob_len)
    }

    /// Reads all settled turns for `thread_id` with `turn_idx > have_turn_idx` (or all turns if
    /// `have_turn_idx` is `None`), ordered ascending by `turn_idx`.
    pub fn read_turns_after(
        &self,
        thread_id: &str,
        have_turn_idx: Option<u64>,
    ) -> Result<Vec<Turn>, String> {
        let conn = lock(&self.conn);
        let blobs: Vec<Vec<u8>> = match have_turn_idx {
            Some(after) => {
                let after_i64 = i64::try_from(after).unwrap_or(i64::MAX);
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT blob FROM turns
                         WHERE thread_id = ?1 AND turn_idx > ?2
                         ORDER BY turn_idx ASC",
                    )
                    .map_err(|e| store_err("read_turns_after", e))?;
                let rows = stmt
                    .query_map(params![thread_id, after_i64], |r| r.get::<_, Vec<u8>>(0))
                    .map_err(|e| store_err("read_turns_after", e))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| store_err("read_turns_after", e))?
            }
            None => {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT blob FROM turns
                         WHERE thread_id = ?1
                         ORDER BY turn_idx ASC",
                    )
                    .map_err(|e| store_err("read_turns_after", e))?;
                let rows = stmt
                    .query_map([thread_id], |r| r.get::<_, Vec<u8>>(0))
                    .map_err(|e| store_err("read_turns_after", e))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| store_err("read_turns_after", e))?
            }
        };
        blobs
            .into_iter()
            .map(|blob| {
                decode_frame_with_limit::<Turn>(&blob, DEFAULT_MAX_DECODED_BYTES)
                    .map_err(|e| store_err("decode_turn", e))
            })
            .collect()
    }

    /// Reads up to `limit` contiguous settled turns strictly before `before_turn_idx` (or the
    /// newest `limit` turns when `before_turn_idx` is `None`), returned in ascending `turn_idx`
    /// order. When `limit == 0`, returns all matching turns.
    pub fn read_turns_before(
        &self,
        thread_id: &str,
        before_turn_idx: Option<u64>,
        limit: u32,
    ) -> Result<TurnPageResult, String> {
        let conn = lock(&self.conn);
        let total_raw: i64 = conn
            .prepare_cached("SELECT COUNT(*) FROM turns WHERE thread_id = ?1")
            .map_err(|e| store_err("count_turns", e))?
            .query_row([thread_id], |r| r.get(0))
            .map_err(|e| store_err("count_turns", e))?;
        let total_turns = u64::try_from(total_raw).unwrap_or(0);

        let fetch_limit: i64 = if limit == 0 {
            i64::MAX
        } else {
            i64::from(limit).saturating_add(1)
        };

        let mut blobs: Vec<Vec<u8>> = match before_turn_idx {
            Some(before) => {
                let before_i64 = i64::try_from(before).unwrap_or(i64::MAX);
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT blob FROM turns
                         WHERE thread_id = ?1 AND turn_idx < ?2
                         ORDER BY turn_idx DESC
                         LIMIT ?3",
                    )
                    .map_err(|e| store_err("read_turns_before", e))?;
                let rows = stmt
                    .query_map(params![thread_id, before_i64, fetch_limit], |r| {
                        r.get::<_, Vec<u8>>(0)
                    })
                    .map_err(|e| store_err("read_turns_before", e))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| store_err("read_turns_before", e))?
            }
            None => {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT blob FROM turns
                         WHERE thread_id = ?1
                         ORDER BY turn_idx DESC
                         LIMIT ?2",
                    )
                    .map_err(|e| store_err("read_turns_before", e))?;
                let rows = stmt
                    .query_map(params![thread_id, fetch_limit], |r| r.get::<_, Vec<u8>>(0))
                    .map_err(|e| store_err("read_turns_before", e))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| store_err("read_turns_before", e))?
            }
        };

        let has_more = if limit > 0 && blobs.len() > limit as usize {
            blobs.truncate(limit as usize);
            true
        } else {
            false
        };
        blobs.reverse();

        let turns = blobs
            .into_iter()
            .map(|blob| {
                decode_frame_with_limit::<Turn>(&blob, DEFAULT_MAX_DECODED_BYTES)
                    .map_err(|e| store_err("decode_turn", e))
            })
            .collect::<Result<Vec<_>, _>>()?;

        Ok(TurnPageResult {
            turns,
            total_turns,
            has_more,
        })
    }

    /// Startup crash recovery (`SIGKILL`): converts every row left in `active_draft` into a
    /// durable `TurnStatus::Interrupted` row in `turns`, advances `threads.next_turn_idx`, and
    /// clears `active_draft` in one atomic transaction.
    pub fn recover_active_drafts(&self, now_ms: i64) -> Result<Vec<RecoveredDraft>, String> {
        let mut conn = lock(&self.conn);
        let tx = conn
            .transaction()
            .map_err(|e| store_err("recover_drafts_tx", e))?;
        let pending: Vec<(String, i64, String, i64, Vec<u8>)> = {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT thread_id, turn_idx, turn_id, epoch, blob
                     FROM active_draft ORDER BY thread_id ASC",
                )
                .map_err(|e| store_err("select_active_drafts", e))?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .map_err(|e| store_err("select_active_drafts", e))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| store_err("select_active_drafts", e))?
        };
        if pending.is_empty() {
            return Ok(Vec::new());
        }

        let mut recovered = Vec::with_capacity(pending.len());
        let mut stmts: u64 = 0;
        let mut bytes_written: u64 = 0;

        for (thread_id, turn_idx_raw, turn_id, epoch_raw, blob) in pending {
            let turn_idx = u64::try_from(turn_idx_raw).unwrap_or(0);
            let epoch = u64::try_from(epoch_raw).unwrap_or(0);
            let mut turn: Turn = decode_frame_with_limit(&blob, DEFAULT_MAX_DECODED_BYTES)
                .map_err(|e| store_err("decode_recovery_draft", e))?;
            turn.thread_id.clone_from(&thread_id);
            turn.turn_idx = turn_idx;
            turn.turn_id.clone_from(&turn_id);
            turn.status = TurnStatus::Interrupted;
            turn.completed_at_ms = Some(now_ms);
            for item in &mut turn.items {
                if item.status == TurnItemStatus::Streaming {
                    item.status = TurnItemStatus::Cancelled;
                    item.updated_at_ms = now_ms;
                }
            }
            let encoded = encode_frame(&turn).map_err(|e| store_err("encode_recovered_turn", e))?;
            bytes_written = bytes_written.saturating_add(encoded.len() as u64);

            let next_turn_idx = i64::try_from(turn_idx.saturating_add(1)).unwrap_or(i64::MAX);
            tx.prepare_cached(
                "INSERT OR REPLACE INTO turns
                   (thread_id, turn_idx, turn_id, status, created_at_ms, completed_at_ms, blob)
                 VALUES (?1, ?2, ?3, 'interrupted', ?4, ?5, ?6)",
            )
            .map_err(|e| store_err("insert_recovered_turn", e))?
            .execute(params![
                thread_id,
                turn_idx_raw,
                turn_id,
                turn.created_at_ms,
                now_ms,
                encoded,
            ])
            .map_err(|e| store_err("insert_recovered_turn", e))?;

            tx.prepare_cached(
                "INSERT INTO threads
                   (thread_id, project_id, title, status, next_turn_idx, created_at_ms, updated_at_ms, meta_blob)
                 VALUES (?1, '', '', 'idle', ?2, ?3, ?4, X'')
                 ON CONFLICT(thread_id) DO UPDATE SET
                   status        = 'idle',
                   next_turn_idx = MAX(threads.next_turn_idx, excluded.next_turn_idx),
                   updated_at_ms = MAX(threads.updated_at_ms, excluded.updated_at_ms)",
            )
            .map_err(|e| store_err("update_recovered_thread", e))?
            .execute(params![thread_id, next_turn_idx, turn.created_at_ms, now_ms])
            .map_err(|e| store_err("update_recovered_thread", e))?;

            tx.prepare_cached("DELETE FROM active_draft WHERE thread_id = ?1")
                .map_err(|e| store_err("delete_recovered_draft", e))?
                .execute([&thread_id])
                .map_err(|e| store_err("delete_recovered_draft", e))?;

            stmts += 3;
            recovered.push(RecoveredDraft {
                thread_id,
                turn_idx,
                turn_id,
                epoch,
                recovered_turn: turn,
            });
        }

        tx.commit().map_err(|e| store_err("commit_recovery", e))?;
        self.counters.transactions.fetch_add(1, Ordering::Relaxed);
        self.counters.statements.fetch_add(stmts, Ordering::Relaxed);
        self.counters
            .settled_turns
            .fetch_add(recovered.len() as u64, Ordering::Relaxed);
        self.counters
            .blob_bytes_written
            .fetch_add(bytes_written, Ordering::Relaxed);
        Ok(recovered)
    }

    /// Flushes the WAL into the main SQLite file (useful for clean shutdown and DB size checks).
    pub fn checkpoint_wal(&self) -> Result<(), String> {
        let conn = lock(&self.conn);
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(|e| store_err("wal_checkpoint", e))
    }

    /// Losslessly migrates every live thread, turn/item/message, and receipt from a legacy v2
    /// `engine.sqlite` database (opened read-only) into this 4-table turn-blob store.
    ///
    /// Safe and idempotent: the source v2 database is never modified, and re-running migration on
    /// an already-migrated destination overwrites identically without duplicating turns or losing
    /// receipts.
    pub fn migrate_from_v2_sqlite(&self, v2_db_path: &Path) -> Result<MigrationReport, String> {
        let src = Connection::open_with_flags(
            v2_db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| store_err("open_v2_source", e))?;
        let source_bytes = file_and_wal_bytes(v2_db_path);

        // 1. Read non-deleted threads from v2 `threads`.
        let v2_threads: Vec<(String, String, String, String)> = {
            let mut stmt = src
                .prepare(
                    "SELECT id, project_id, activity_at, thread
                     FROM threads
                     WHERE deleted = 0
                     ORDER BY activity_at ASC, id ASC",
                )
                .map_err(|e| store_err("v2_select_threads", e))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .map_err(|e| store_err("v2_select_threads", e))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| store_err("v2_select_threads", e))?
        };

        // 2. Read receipts from v2 `receipts` (if table exists).
        let has_receipts: bool = src
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='receipts')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(false);
        let v2_receipts: Vec<(String, String, i64)> = if has_receipts {
            let mut stmt = src
                .prepare("SELECT command_id, command_type, sequence FROM receipts")
                .map_err(|e| store_err("v2_select_receipts", e))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(|e| store_err("v2_select_receipts", e))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| store_err("v2_select_receipts", e))?
        } else {
            Vec::new()
        };

        let mut report = MigrationReport {
            source_bytes,
            ..MigrationReport::default()
        };

        // Collect all migrated thread payloads before taking the writer lock.
        let mut migrated_threads: Vec<(StoredThread, Vec<Turn>)> =
            Vec::with_capacity(v2_threads.len());
        for (thread_id, project_id, activity_at, thread_json) in v2_threads {
            let thread_val: Value =
                serde_json::from_str(&thread_json).unwrap_or(Value::Object(Default::default()));
            let title = thread_val["title"].as_str().unwrap_or_default().to_owned();
            let created_at_ms = thread_val["createdAt"]
                .as_str()
                .and_then(parse_iso_ms)
                .unwrap_or(0);
            let updated_at_ms = thread_val["updatedAt"]
                .as_str()
                .and_then(parse_iso_ms)
                .or_else(|| parse_iso_ms(&activity_at))
                .unwrap_or(created_at_ms);

            let turns = extract_v2_thread_turns(&src, &thread_id)?;
            let item_count: u64 = turns.iter().map(|t| t.items.len() as u64).sum();
            report.threads_migrated += 1;
            report.turns_migrated += turns.len() as u64;
            report.items_migrated += item_count;

            let stored_thread = StoredThread {
                thread_id,
                project_id,
                title,
                status: "idle".to_owned(),
                next_turn_idx: turns.len() as u64,
                created_at_ms,
                updated_at_ms,
                meta_blob: thread_json.into_bytes(),
            };
            migrated_threads.push((stored_thread, turns));
        }

        // Write everything in one atomic destination transaction.
        {
            let mut dst = lock(&self.conn);
            let tx = dst
                .transaction()
                .map_err(|e| store_err("migrate_dst_tx", e))?;
            let mut stmts: u64 = 0;
            let mut blob_bytes: u64 = 0;

            for (thread, turns) in &migrated_threads {
                let next_idx = i64::try_from(thread.next_turn_idx).unwrap_or(i64::MAX);
                tx.prepare_cached(
                    "INSERT INTO threads
                       (thread_id, project_id, title, status, next_turn_idx, created_at_ms, updated_at_ms, meta_blob)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(thread_id) DO UPDATE SET
                       project_id    = excluded.project_id,
                       title         = excluded.title,
                       status        = excluded.status,
                       next_turn_idx = MAX(threads.next_turn_idx, excluded.next_turn_idx),
                       updated_at_ms = MAX(threads.updated_at_ms, excluded.updated_at_ms),
                       meta_blob     = excluded.meta_blob",
                )
                .map_err(|e| store_err("migrate_insert_thread", e))?
                .execute(params![
                    thread.thread_id,
                    thread.project_id,
                    thread.title,
                    thread.status,
                    next_idx,
                    thread.created_at_ms,
                    thread.updated_at_ms,
                    thread.meta_blob,
                ])
                .map_err(|e| store_err("migrate_insert_thread", e))?;
                stmts += 1;

                for turn in turns {
                    let blob = encode_frame(turn).map_err(|e| store_err("migrate_encode", e))?;
                    blob_bytes = blob_bytes.saturating_add(blob.len() as u64);
                    let turn_idx = i64::try_from(turn.turn_idx).unwrap_or(i64::MAX);
                    tx.prepare_cached(
                        "INSERT OR REPLACE INTO turns
                           (thread_id, turn_idx, turn_id, status, created_at_ms, completed_at_ms, blob)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    )
                    .map_err(|e| store_err("migrate_insert_turn", e))?
                    .execute(params![
                        turn.thread_id,
                        turn_idx,
                        turn.turn_id,
                        turn_status_str(turn.status),
                        turn.created_at_ms,
                        turn.completed_at_ms,
                        blob,
                    ])
                    .map_err(|e| store_err("migrate_insert_turn", e))?;
                    stmts += 1;
                }
            }

            for (command_id, command_type, sequence) in &v2_receipts {
                let result_blob = sequence.to_le_bytes().to_vec();
                tx.prepare_cached(
                    "INSERT OR IGNORE INTO receipts
                       (command_id, thread_id, command_type, turn_idx, created_at_ms, result_blob)
                     VALUES (?1, '', ?2, NULL, 0, ?3)",
                )
                .map_err(|e| store_err("migrate_insert_receipt", e))?
                .execute(params![command_id, command_type, result_blob])
                .map_err(|e| store_err("migrate_insert_receipt", e))?;
                stmts += 1;
                report.receipts_migrated += 1;
            }

            tx.commit().map_err(|e| store_err("migrate_commit", e))?;
            self.counters.transactions.fetch_add(1, Ordering::Relaxed);
            self.counters.statements.fetch_add(stmts, Ordering::Relaxed);
            self.counters
                .settled_turns
                .fetch_add(report.turns_migrated, Ordering::Relaxed);
            self.counters
                .blob_bytes_written
                .fetch_add(blob_bytes, Ordering::Relaxed);
        }

        if let Some(dst_path) = &self.path {
            let _ = self.checkpoint_wal();
            report.target_bytes = file_and_wal_bytes(dst_path);
        }

        Ok(report)
    }
}

fn file_and_wal_bytes(path: &Path) -> u64 {
    let main = std::fs::metadata(path).map_or(0, |m| m.len());
    let mut wal_os = path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal = std::fs::metadata(Path::new(&wal_os)).map_or(0, |m| m.len());
    main.saturating_add(wal)
}

fn parse_iso_ms(s: &str) -> Option<i64> {
    s.parse::<jiff::Timestamp>()
        .ok()
        .map(|t| t.as_millisecond())
}

fn extract_v2_thread_turns(src: &Connection, thread_id: &str) -> Result<Vec<Turn>, String> {
    // Load messages map (`message_id -> Value`) for resolving turnItem message bodies.
    let mut messages_by_id: HashMap<String, Value> = HashMap::new();
    let mut message_rows: Vec<(i64, String, Value)> = Vec::new();
    {
        let mut stmt = src
            .prepare(
                "SELECT first_seq, id, body FROM entities
                 WHERE thread_id = ?1 AND kind = 'messages'
                 ORDER BY first_seq ASC, id ASC",
            )
            .map_err(|e| store_err("v2_select_messages", e))?;
        let rows = stmt
            .query_map([thread_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| store_err("v2_select_messages", e))?;
        for row in rows {
            let (first_seq, id, body) = row.map_err(|e| store_err("v2_select_messages", e))?;
            if let Ok(val) = serde_json::from_str::<Value>(&body) {
                messages_by_id.insert(id.clone(), val.clone());
                message_rows.push((first_seq, id, val));
            }
        }
    }

    // Load runs ordered by `(ordinal, first_seq)`.
    let mut run_order: HashMap<String, (i64, Value)> = HashMap::new();
    {
        let mut stmt = src
            .prepare(
                "SELECT COALESCE(ordinal, first_seq), id, body FROM entities
                 WHERE thread_id = ?1 AND kind = 'runs'
                 ORDER BY COALESCE(ordinal, first_seq) ASC, first_seq ASC, id ASC",
            )
            .map_err(|e| store_err("v2_select_runs", e))?;
        let rows = stmt
            .query_map([thread_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| store_err("v2_select_runs", e))?;
        for (idx, row) in rows.enumerate() {
            let (ord, id, body) = row.map_err(|e| store_err("v2_select_runs", e))?;
            if let Ok(val) = serde_json::from_str::<Value>(&body) {
                run_order.insert(
                    id,
                    (ord.saturating_mul(1024).saturating_add(idx as i64), val),
                );
            }
        }
    }

    // Load turnItems ordered by `(ordinal, first_seq, id)`.
    let mut turn_items: Vec<(Option<i64>, i64, String, Value)> = Vec::new();
    {
        let mut stmt = src
            .prepare(
                "SELECT ordinal, first_seq, id, body FROM entities
                 WHERE thread_id = ?1 AND kind = 'turnItems'
                 ORDER BY COALESCE(ordinal, first_seq) ASC, first_seq ASC, id ASC",
            )
            .map_err(|e| store_err("v2_select_turn_items", e))?;
        let rows = stmt
            .query_map([thread_id], |r| {
                Ok((
                    r.get::<_, Option<i64>>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .map_err(|e| store_err("v2_select_turn_items", e))?;
        for row in rows {
            let (ordinal, first_seq, id, body) =
                row.map_err(|e| store_err("v2_select_turn_items", e))?;
            if let Ok(val) = serde_json::from_str::<Value>(&body) {
                turn_items.push((ordinal, first_seq, id, val));
            }
        }
    }

    // Group turnItems into logical turns keyed by run order (or fallback ordinal order).
    let mut grouped: BTreeMap<(i64, String), Vec<TurnItem>> = BTreeMap::new();
    let mut used_message_ids: HashMap<String, ()> = HashMap::new();

    for (ordinal, first_seq, id, val) in turn_items {
        let run_id = val["runId"].as_str().map(str::to_owned);
        let msg_id = val["messageId"].as_str();
        let linked_msg = msg_id.and_then(|mid| {
            used_message_ids.insert(mid.to_owned(), ());
            messages_by_id.get(mid)
        });
        let item_type = val["type"].as_str().unwrap_or("other");
        let kind = map_v2_item_kind(item_type, &val);
        let status = map_v2_item_status(val["status"].as_str());
        let text = val["text"]
            .as_str()
            .or_else(|| linked_msg.and_then(|m| m["text"].as_str()))
            .or_else(|| val["summary"].as_str())
            .or_else(|| val["title"].as_str())
            .unwrap_or_default()
            .to_owned();
        let created_at_ms = val["createdAt"]
            .as_str()
            .or_else(|| val["startedAt"].as_str())
            .or_else(|| linked_msg.and_then(|m| m["createdAt"].as_str()))
            .and_then(parse_iso_ms)
            .unwrap_or(0);
        let updated_at_ms = val["updatedAt"]
            .as_str()
            .or_else(|| val["completedAt"].as_str())
            .and_then(parse_iso_ms)
            .unwrap_or(created_at_ms);

        // Preserve complete raw v2 JSON inside metadata_json for 100% lossless round-trip.
        let metadata_json = serde_json::to_vec(&val).ok();

        let group_key = match &run_id {
            Some(rid) => {
                let rank = run_order.get(rid).map_or(first_seq, |(rank, _)| *rank);
                (rank, rid.clone())
            }
            None => (ordinal.unwrap_or(first_seq), format!("orphan-{id}")),
        };

        let turn_id = run_id.clone().unwrap_or_else(|| group_key.1.clone());
        grouped.entry(group_key).or_default().push(TurnItem {
            id,
            turn_id: Some(turn_id),
            run_id,
            ordinal: ordinal.or(Some(first_seq)),
            kind,
            status,
            text,
            created_at_ms,
            updated_at_ms,
            metadata_json,
        });
    }

    // Include any standalone messages not referenced by a turnItem (lossless!).
    for (first_seq, id, val) in message_rows {
        if used_message_ids.contains_key(&id) {
            continue;
        }
        let run_id = val["runId"].as_str().map(str::to_owned);
        let role = val["role"].as_str().unwrap_or("assistant");
        let kind = match role {
            "user" => TurnItemKind::UserMessage,
            "assistant" => TurnItemKind::AssistantMessage,
            "system" => TurnItemKind::SystemNotice,
            other => TurnItemKind::Other(other.to_owned()),
        };
        let status = if val["streaming"].as_bool().unwrap_or(false) {
            TurnItemStatus::Streaming
        } else {
            TurnItemStatus::Completed
        };
        let text = val["text"].as_str().unwrap_or_default().to_owned();
        let created_at_ms = val["createdAt"]
            .as_str()
            .and_then(parse_iso_ms)
            .unwrap_or(0);
        let updated_at_ms = val["updatedAt"]
            .as_str()
            .and_then(parse_iso_ms)
            .unwrap_or(created_at_ms);
        let group_key = match &run_id {
            Some(rid) => {
                let rank = run_order.get(rid).map_or(first_seq, |(rank, _)| *rank);
                (rank, rid.clone())
            }
            None => (first_seq, format!("msg-{id}")),
        };
        let turn_id = run_id.clone().unwrap_or_else(|| group_key.1.clone());
        grouped.entry(group_key).or_default().push(TurnItem {
            id,
            turn_id: Some(turn_id),
            run_id,
            ordinal: Some(first_seq),
            kind,
            status,
            text,
            created_at_ms,
            updated_at_ms,
            metadata_json: serde_json::to_vec(&val).ok(),
        });
    }

    // Materialize contiguous turn_idx = 0, 1, 2, ...
    let mut turns = Vec::with_capacity(grouped.len());
    for (idx, ((_rank, key_id), items)) in grouped.into_iter().enumerate() {
        let run_val = run_order.get(&key_id).map(|(_, v)| v);
        let status = run_val
            .and_then(|r| r["status"].as_str())
            .map(map_v2_turn_status)
            .unwrap_or(TurnStatus::Completed);
        let created_at_ms = run_val
            .and_then(|r| r["createdAt"].as_str().and_then(parse_iso_ms))
            .or_else(|| items.first().map(|i| i.created_at_ms))
            .unwrap_or(0);
        let completed_at_ms = run_val
            .and_then(|r| r["completedAt"].as_str().and_then(parse_iso_ms))
            .or_else(|| {
                (status != TurnStatus::Running)
                    .then(|| items.last().map_or(created_at_ms, |i| i.updated_at_ms))
            });
        turns.push(Turn {
            turn_idx: idx as u64,
            turn_id: key_id,
            thread_id: thread_id.to_owned(),
            status,
            created_at_ms,
            completed_at_ms,
            items,
        });
    }
    Ok(turns)
}

fn map_v2_item_kind(item_type: &str, val: &Value) -> TurnItemKind {
    match item_type {
        "user_message" | "userMessage" => TurnItemKind::UserMessage,
        "assistant_message" | "assistantMessage" => TurnItemKind::AssistantMessage,
        "reasoning" | "thinking" => TurnItemKind::Reasoning,
        "plan" => TurnItemKind::Plan,
        "command_execution" | "dynamic_tool" | "mcp_tool_call" | "file_change" => {
            let tool_name = val["toolName"]
                .as_str()
                .or_else(|| val["command"].as_str())
                .unwrap_or(item_type)
                .to_owned();
            let call_id = val["callId"]
                .as_str()
                .or_else(|| val["nativeItemRef"]["nativeId"].as_str())
                .map(str::to_owned);
            TurnItemKind::ToolCall { tool_name, call_id }
        }
        other => TurnItemKind::Other(other.to_owned()),
    }
}

fn map_v2_item_status(status: Option<&str>) -> TurnItemStatus {
    match status {
        Some("pending" | "running" | "streaming" | "waiting") => TurnItemStatus::Streaming,
        Some("failed" | "error") => TurnItemStatus::Failed,
        Some("cancelled" | "interrupted" | "rolled_back" | "superseded") => {
            TurnItemStatus::Cancelled
        }
        _ => TurnItemStatus::Completed,
    }
}

fn map_v2_turn_status(status: &str) -> TurnStatus {
    match status {
        "preparing" | "queued" | "starting" | "running" | "waiting" => TurnStatus::Running,
        "interrupted" | "cancelled" | "rolled_back" | "superseded" => TurnStatus::Interrupted,
        "failed" | "error" => TurnStatus::Failed,
        _ => TurnStatus::Completed,
    }
}
