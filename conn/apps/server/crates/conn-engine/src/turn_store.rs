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
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use conn_proto::{
    DEFAULT_MAX_DECODED_BYTES, FLAG_LZ4, FLAG_RAW, STORAGE_BLOB_FORMAT_V1, Turn, TurnItem,
    TurnItemKind, TurnItemStatus, TurnSegment, TurnStatus, decode_frame_with_limit,
    decode_versioned_blob, encode_versioned_blob,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::Value;

use crate::{
    cold_pack::{ColdPackLoc, ColdPackStore, ColdReadOutcome},
    lock,
    tool_tiering::{
        ColdFieldPayload, EMBEDDED_CARD_INLINE_CAP_BYTES, hydrate_turn_item_field,
        tier_turn_item_payload,
    },
};

/// Per-connection prepared statement cache capacity.
const STMT_CACHE_CAPACITY: usize = 32;

/// Number of read-only WAL connections kept open for file-backed `TurnStore` instances so
/// concurrent history/sync reads never stall behind the writer mutex or incremental vacuum.
const READ_POOL_SIZE: usize = 4;

/// Maximum WAL size kept after passive checkpoints (64 MiB).
const WAL_JOURNAL_SIZE_LIMIT_BYTES: i64 = 64 * 1024 * 1024;

/// Maximum items packed into a single bounded [`TurnSegment`] row.
pub const MAX_ITEMS_PER_SEGMENT: usize = 64;

/// Maximum uncompressed UTF-8 text bytes packed into a single [`TurnSegment`] row (256 KiB).
pub const MAX_TEXT_BYTES_PER_SEGMENT: usize = 256 * 1024;

/// Canonical v3 turn-blob + segmented storage + cold pack index schema.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS threads (
  thread_id     TEXT PRIMARY KEY,
  project_id    TEXT NOT NULL DEFAULT '',
  title         TEXT NOT NULL DEFAULT '',
  status        TEXT NOT NULL DEFAULT 'idle',
  next_turn_idx INTEGER NOT NULL DEFAULT 0,
  created_at_ms INTEGER NOT NULL DEFAULT 0,
  updated_at_ms INTEGER NOT NULL DEFAULT 0,
  meta_blob     BLOB NOT NULL DEFAULT X'',
  generation    INTEGER NOT NULL DEFAULT 1,
  pruned_at_ms  INTEGER
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS turns (
  thread_id       TEXT NOT NULL,
  turn_idx        INTEGER NOT NULL,
  turn_id         TEXT NOT NULL,
  status          TEXT NOT NULL,
  created_at_ms   INTEGER NOT NULL,
  completed_at_ms INTEGER,
  blob            BLOB NOT NULL,
  format_version  INTEGER NOT NULL DEFAULT 1,
  generation      INTEGER NOT NULL DEFAULT 1,
  revision        INTEGER NOT NULL DEFAULT 1,
  PRIMARY KEY (thread_id, turn_idx)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS turn_segments (
  thread_id       TEXT NOT NULL,
  generation      INTEGER NOT NULL DEFAULT 1,
  turn_idx        INTEGER NOT NULL,
  seg_idx         INTEGER NOT NULL,
  revision        INTEGER NOT NULL DEFAULT 1,
  turn_id         TEXT NOT NULL,
  status          TEXT NOT NULL,
  created_at_ms   INTEGER NOT NULL,
  completed_at_ms INTEGER,
  format_version  INTEGER NOT NULL DEFAULT 1,
  blob            BLOB NOT NULL,
  PRIMARY KEY (thread_id, generation, turn_idx, seg_idx)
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

CREATE TABLE IF NOT EXISTS cold_output_refs (
  thread_id      TEXT NOT NULL,
  item_id        TEXT NOT NULL,
  field          TEXT NOT NULL,
  pack_day       TEXT NOT NULL,
  offset         INTEGER NOT NULL,
  compressed_len INTEGER NOT NULL,
  raw_len        INTEGER NOT NULL,
  sha256         TEXT NOT NULL,
  created_at_ms  INTEGER NOT NULL,
  PRIMARY KEY (thread_id, item_id, field)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS cold_output_refs_by_day ON cold_output_refs (pack_day);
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

/// Outcome of attempting to hydrate a turn item's tiered fields from [`ColdPackStore`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HydrateStatus {
    /// Item had no cold-stored fields.
    InlineOnly,
    /// All cold-stored fields were hydrated losslessly.
    Hydrated { fields: usize },
    /// One or more cold fields expired (> retention window) and retain inline previews only.
    Expired { hydrated: usize, expired: usize },
}

/// Turn-blob SQLite sink (`threads`, `turns`, `turn_segments`, `active_draft`, `receipts`,
/// `cold_output_refs`) with read-only WAL pool and daily compressed [`ColdPackStore`].
pub struct TurnStore {
    conn: Mutex<Connection>,
    readers: Vec<Mutex<Connection>>,
    read_rr: AtomicUsize,
    path: Option<PathBuf>,
    cold: Option<Arc<ColdPackStore>>,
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

fn encode_turn_blob(turn: &Turn) -> Result<Vec<u8>, String> {
    encode_versioned_blob(turn, DEFAULT_MAX_DECODED_BYTES)
        .map_err(|e| store_err("encode_turn_blob", e))
}

fn decode_turn_blob(blob: &[u8]) -> Result<Turn, String> {
    if blob.len() >= 2
        && blob[0] == STORAGE_BLOB_FORMAT_V1
        && matches!(blob[1], FLAG_RAW | FLAG_LZ4)
        && let Ok((_, turn)) = decode_versioned_blob::<Turn>(blob, DEFAULT_MAX_DECODED_BYTES)
    {
        return Ok(turn);
    }
    decode_frame_with_limit::<Turn>(blob, DEFAULT_MAX_DECODED_BYTES)
        .map_err(|e| store_err("decode_turn_blob", e))
}

fn ensure_column(
    conn: &Connection,
    table: &str,
    column: &str,
    alter_sql: &str,
) -> Result<(), String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| store_err("table_info", e))?;
    let exists = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| store_err("table_info", e))?
        .filter_map(Result::ok)
        .any(|name| name == column);
    if !exists {
        conn.execute_batch(alter_sql)
            .map_err(|e| store_err("alter_column", e))?;
    }
    Ok(())
}

fn configure_connection(conn: &Connection) -> Result<(), String> {
    conn.set_prepared_statement_cache_capacity(STMT_CACHE_CAPACITY);
    // Must run BEFORE schema creation so brand-new databases enable incremental auto_vacuum!
    let _ = conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;");
    conn.execute_batch(&format!(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA cache_size = -4096;
         PRAGMA journal_size_limit = {WAL_JOURNAL_SIZE_LIMIT_BYTES};
         PRAGMA temp_store = MEMORY;
         PRAGMA foreign_keys = OFF;"
    ))
    .map_err(|e| store_err("pragmas", e))?;
    conn.execute_batch(SCHEMA)
        .map_err(|e| store_err("schema", e))?;
    // Idempotent upgrades for existing turns-v3.sqlite files created before M2.5.
    ensure_column(
        conn,
        "threads",
        "generation",
        "ALTER TABLE threads ADD COLUMN generation INTEGER NOT NULL DEFAULT 1;",
    )?;
    ensure_column(
        conn,
        "threads",
        "pruned_at_ms",
        "ALTER TABLE threads ADD COLUMN pruned_at_ms INTEGER;",
    )?;
    // The expiry boundary a stub keeps: the turn index a later import starts at, and whether
    // the legacy store holds no history from before it (cleaned, or an empty shell).
    ensure_column(
        conn,
        "threads",
        "expired_turn_idx",
        "ALTER TABLE threads ADD COLUMN expired_turn_idx INTEGER;",
    )?;
    ensure_column(
        conn,
        "threads",
        "expiry_confirmed",
        "ALTER TABLE threads ADD COLUMN expiry_confirmed INTEGER NOT NULL DEFAULT 0;",
    )?;
    ensure_column(
        conn,
        "turns",
        "format_version",
        "ALTER TABLE turns ADD COLUMN format_version INTEGER NOT NULL DEFAULT 1;",
    )?;
    ensure_column(
        conn,
        "turns",
        "generation",
        "ALTER TABLE turns ADD COLUMN generation INTEGER NOT NULL DEFAULT 1;",
    )?;
    ensure_column(
        conn,
        "turns",
        "revision",
        "ALTER TABLE turns ADD COLUMN revision INTEGER NOT NULL DEFAULT 1;",
    )?;
    Ok(())
}

/// Gives the stored turns Conn's names once ([`conn_contract::stored_names`]), one blob at a time.
/// A blob that does not decode stays as it is, for its reader to report.
fn rename_stored_turns(conn: &Connection) -> Result<(), String> {
    const CONTEXT: &str = "rename_stored_turns";
    const VERSION: i64 = 1;
    let failed = |e: rusqlite::Error| store_err(CONTEXT, e);
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(failed)?;
    if version >= VERSION {
        return Ok(());
    }
    let turn = |blob: &[u8]| {
        let mut turn = decode_turn_blob(blob).ok()?;
        rename_items(&mut turn.items).then(|| encode_turn_blob(&turn))
    };
    let segment = |blob: &[u8]| {
        let (_, mut segment) =
            decode_versioned_blob::<TurnSegment>(blob, DEFAULT_MAX_DECODED_BYTES).ok()?;
        rename_items(&mut segment.items).then(|| {
            encode_versioned_blob(&segment, DEFAULT_MAX_DECODED_BYTES)
                .map_err(|e| store_err(CONTEXT, e))
        })
    };
    type Renamed<'a> = &'a dyn Fn(&[u8]) -> Option<Result<Vec<u8>, String>>;
    let tables: [(&str, &str, Renamed<'_>); 3] = [
        ("turns", "thread_id, turn_idx, 0, 0", &turn),
        (
            "turn_segments",
            "thread_id, turn_idx, generation, seg_idx",
            &segment,
        ),
        ("active_draft", "thread_id, 0, 0, 0", &turn),
    ];
    let tx = conn.unchecked_transaction().map_err(failed)?;
    for (table, key, rename) in tables {
        let keys = tx
            .prepare(&format!("SELECT {key} FROM {table}"))
            .and_then(|mut stmt| {
                stmt.query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?
                .collect::<rusqlite::Result<Vec<(String, i64, i64, i64)>>>()
            })
            .map_err(failed)?;
        let row = format!("({key}) = (?1, ?2, ?3, ?4)");
        let mut read = tx
            .prepare(&format!("SELECT blob FROM {table} WHERE {row}"))
            .map_err(failed)?;
        let mut write = tx
            .prepare(&format!("UPDATE {table} SET blob = ?5 WHERE {row}"))
            .map_err(failed)?;
        for (thread, a, b, c) in keys {
            let blob: Vec<u8> = read
                .query_row(params![thread, a, b, c], |row| row.get(0))
                .map_err(failed)?;
            if let Some(renamed) = rename(&blob) {
                write
                    .execute(params![thread, a, b, c, renamed?])
                    .map_err(failed)?;
            }
        }
    }
    tx.execute_batch(&format!("PRAGMA user_version = {VERSION}"))
        .map_err(failed)?;
    tx.commit().map_err(failed)
}

/// Does the same to the outputs that were moved to the cold packs, once. A pack is only appended
/// to, so a renamed output is a new frame in the pack of its own day, which its retention goes by,
/// and its index row then points there. The version moves only when every output was looked at.
fn rename_cold_outputs(conn: &Connection, cold: &ColdPackStore) -> Result<(), String> {
    const CONTEXT: &str = "rename_cold_outputs";
    const VERSION: i64 = 2;
    let failed = |e: rusqlite::Error| store_err(CONTEXT, e);
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(failed)?;
    if version >= VERSION {
        return Ok(());
    }
    // Only an app's output has a key to rename, and it stays inline up to this size.
    let outputs = conn
        .prepare(
            "SELECT thread_id, item_id, pack_day, offset, compressed_len, raw_len, sha256
             FROM cold_output_refs WHERE field = 'output' AND raw_len > ?1",
        )
        .and_then(|mut stmt| {
            stmt.query_map([EMBEDDED_CARD_INLINE_CAP_BYTES as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    ColdPackLoc {
                        pack_day: row.get(2)?,
                        offset: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                        compressed_len: u32::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
                        raw_len: u32::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
                        sha256: row.get(6)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(failed)?;
    for (thread, item, loc) in outputs {
        let ColdReadOutcome::Found(raw) = cold.read(&loc)? else {
            continue;
        };
        let Some(renamed) = std::str::from_utf8(&raw)
            .ok()
            .and_then(conn_contract::stored_names::rename)
        else {
            continue;
        };
        let loc = cold.append(&loc.pack_day, renamed.as_bytes())?;
        conn.execute(
            "UPDATE cold_output_refs SET offset = ?3, compressed_len = ?4, raw_len = ?5, sha256 = ?6
             WHERE thread_id = ?1 AND item_id = ?2 AND field = 'output'",
            params![
                thread,
                item,
                i64::try_from(loc.offset).unwrap_or(i64::MAX),
                i64::from(loc.compressed_len),
                i64::from(loc.raw_len),
                loc.sha256,
            ],
        )
        .map_err(failed)?;
    }
    conn.execute_batch(&format!("PRAGMA user_version = {VERSION}"))
        .map_err(failed)
}

/// Whether any of `items` held a former name.
fn rename_items(items: &mut [TurnItem]) -> bool {
    let mut renamed = false;
    for item in items {
        if let Some(text) = conn_contract::stored_names::rename(&item.text) {
            item.text = text;
            renamed = true;
        }
        if let Some(json) = item
            .metadata_json
            .as_deref()
            .and_then(|json| std::str::from_utf8(json).ok())
            .and_then(conn_contract::stored_names::rename)
        {
            item.metadata_json = Some(json.into_bytes());
            renamed = true;
        }
    }
    renamed
}

/// Whether `item` still holds the tiered preview of `field` that its cold copy replaces. A newer
/// inline value (a small update, or the 128 KiB output kept after a failed cold write) is read as
/// it is, never replaced by an older cold copy of the same item.
fn holds_tiered_preview(item: &Value, field: &str) -> bool {
    let preview = match item.get(field) {
        Some(Value::String(text)) => text.contains("...[truncated "),
        Some(Value::Object(map)) => map.get("_connTiered").and_then(Value::as_bool) == Some(true),
        Some(Value::Array(entries)) => {
            field == "changes"
                && !entries.is_empty()
                && entries
                    .iter()
                    .all(|entry| entry.get("diffOmitted").and_then(Value::as_bool) == Some(true))
        }
        _ => false,
    };
    preview
        && (field == "input" || item.get("outputOmitted").and_then(Value::as_bool) == Some(true))
}

fn open_read_pool(path: &Path) -> Vec<Mutex<Connection>> {
    let mut readers = Vec::with_capacity(READ_POOL_SIZE);
    for _ in 0..READ_POOL_SIZE {
        let Ok(conn) = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            continue;
        };
        conn.set_prepared_statement_cache_capacity(STMT_CACHE_CAPACITY);
        let _ = conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA cache_size = -4096;
             PRAGMA temp_store = MEMORY;",
        );
        readers.push(Mutex::new(conn));
    }
    readers
}

impl TurnStore {
    /// Opens or creates the v3 turn-blob SQLite database at `path` (alongside a 4-reader WAL
    /// pool and daily compressed [`ColdPackStore`] at `<parent>/cold/`).
    pub fn open(path: &Path) -> Result<Self, String> {
        let cold_dir = if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| store_err("mkdir", e))?;
            Some(parent.join("cold"))
        } else {
            None
        };
        let conn = Connection::open(path).map_err(|e| store_err("open", e))?;
        configure_connection(&conn)?;
        rename_stored_turns(&conn)?;
        let readers = open_read_pool(path);
        let cold = match cold_dir {
            Some(dir) => Some(Arc::new(ColdPackStore::open(dir)?)),
            None => None,
        };
        // Kept for the next open when it fails: a full disk must not keep the store shut.
        if let Some(cold) = &cold
            && let Err(error) = rename_cold_outputs(&conn, cold)
        {
            eprintln!("conn-engine: cold tool outputs keep their former names for now: {error}");
        }
        Ok(Self {
            conn: Mutex::new(conn),
            readers,
            read_rr: AtomicUsize::new(0),
            path: Some(path.to_path_buf()),
            cold,
            counters: WriteCounters::default(),
        })
    }

    /// Opens an in-memory v3 turn-blob SQLite store for unit tests.
    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| store_err("open_in_memory", e))?;
        configure_connection(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            readers: Vec::new(),
            read_rr: AtomicUsize::new(0),
            path: None,
            cold: None,
            counters: WriteCounters::default(),
        })
    }

    /// Runs a read-only closure against the WAL read pool (or writer connection for `:memory:`).
    fn with_reader<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, String>,
    ) -> Result<T, String> {
        if self.readers.is_empty() {
            let conn = lock(&self.conn);
            return f(&conn);
        }
        let idx = self.read_rr.fetch_add(1, Ordering::Relaxed) % self.readers.len();
        let conn = lock(&self.readers[idx]);
        f(&conn)
    }

    /// Returns the attached [`ColdPackStore`], if file-backed.
    #[must_use]
    pub fn cold_store(&self) -> Option<&Arc<ColdPackStore>> {
        self.cold.as_ref()
    }

    /// Returns the current SQLite `auto_vacuum` mode (`2` == `INCREMENTAL`).
    pub fn auto_vacuum_mode(&self) -> Result<i64, String> {
        self.with_reader(|conn| {
            conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
                .map_err(|e| store_err("auto_vacuum", e))
        })
    }

    /// Steps `PRAGMA incremental_vacuum(pages)` completely to EOF so SQLite actually releases
    /// up to `pages` freelist pages (stepping only once reclaims at most one page).
    pub fn incremental_vacuum(&self, pages: u32) -> Result<usize, String> {
        let pages = pages.max(1);
        let conn = lock(&self.conn);
        let mut stmt = conn
            .prepare(&format!("PRAGMA incremental_vacuum({pages})"))
            .map_err(|e| store_err("incremental_vacuum", e))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| store_err("incremental_vacuum", e))?;
        let mut steps = 0usize;
        while rows
            .next()
            .map_err(|e| store_err("incremental_vacuum_step", e))?
            .is_some()
        {
            steps += 1;
        }
        Ok(steps)
    }

    /// Appends extracted [`ColdFieldPayload`] entries to the daily compressed pack store and
    /// records their server-only `cold_output_refs` index rows.
    pub fn store_cold_fields(
        &self,
        thread_id: &str,
        item_id: &str,
        pack_day: &str,
        now_ms: i64,
        fields: &[ColdFieldPayload],
    ) -> Result<usize, String> {
        if fields.is_empty() {
            return Ok(0);
        }
        let Some(cold) = self.cold.as_ref() else {
            return Ok(0);
        };
        let mut locs = Vec::with_capacity(fields.len());
        for f in fields {
            let loc = cold.append(pack_day, &f.raw_json_bytes)?;
            locs.push((f.field.as_str(), loc));
        }
        let mut conn = lock(&self.conn);
        let tx = conn
            .transaction()
            .map_err(|e| store_err("cold_refs_tx", e))?;
        for (field, loc) in &locs {
            tx.prepare_cached(
                "INSERT OR REPLACE INTO cold_output_refs
                   (thread_id, item_id, field, pack_day, offset, compressed_len, raw_len, sha256, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .map_err(|e| store_err("insert_cold_ref", e))?
            .execute(params![
                thread_id,
                item_id,
                *field,
                loc.pack_day,
                i64::try_from(loc.offset).unwrap_or(i64::MAX),
                i64::from(loc.compressed_len),
                i64::from(loc.raw_len),
                loc.sha256,
                now_ms,
            ])
            .map_err(|e| store_err("insert_cold_ref", e))?;
        }
        tx.commit().map_err(|e| store_err("commit_cold_refs", e))?;
        Ok(locs.len())
    }

    /// Hydrates any cold-tiered fields on `item` via `O(1)` positioned reads from [`ColdPackStore`].
    /// If a referenced daily pack was unlinked (> retention window), marks `item["outputExpired"] = true`
    /// while preserving the inline preview cleanly.
    pub fn hydrate_turn_item(
        &self,
        thread_id: &str,
        item_id: &str,
        item: &mut Value,
    ) -> Result<HydrateStatus, String> {
        let Some(cold) = self.cold.as_ref() else {
            return Ok(HydrateStatus::InlineOnly);
        };
        let refs: Vec<(String, ColdPackLoc)> = self.with_reader(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT field, pack_day, offset, compressed_len, raw_len, sha256
                     FROM cold_output_refs
                     WHERE thread_id = ?1 AND item_id = ?2",
                )
                .map_err(|e| store_err("select_cold_refs", e))?;
            let rows = stmt
                .query_map(params![thread_id, item_id], |r| {
                    let offset_raw: i64 = r.get(2)?;
                    let comp_raw: i64 = r.get(3)?;
                    let raw_len_raw: i64 = r.get(4)?;
                    Ok((
                        r.get::<_, String>(0)?,
                        ColdPackLoc {
                            pack_day: r.get(1)?,
                            offset: u64::try_from(offset_raw).unwrap_or(0),
                            compressed_len: u32::try_from(comp_raw).unwrap_or(0),
                            raw_len: u32::try_from(raw_len_raw).unwrap_or(0),
                            sha256: r.get(5)?,
                        },
                    ))
                })
                .map_err(|e| store_err("select_cold_refs", e))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| store_err("select_cold_refs", e))
        })?;
        // Decide every field against the item as stored: hydrating one field clears
        // `outputOmitted`, which the next field's check reads.
        let refs: Vec<_> = refs
            .into_iter()
            .filter(|(field, _)| holds_tiered_preview(item, field))
            .collect();
        if refs.is_empty() {
            return Ok(HydrateStatus::InlineOnly);
        }
        let mut hydrated = 0usize;
        let mut expired = 0usize;
        for (field, loc) in refs {
            match cold.read(&loc)? {
                ColdReadOutcome::Found(raw_json_bytes) => {
                    if hydrate_turn_item_field(item, &field, &raw_json_bytes) {
                        hydrated += 1;
                    } else {
                        expired += 1;
                    }
                }
                ColdReadOutcome::Expired => {
                    expired += 1;
                }
            }
        }
        if expired > 0 {
            if let Some(obj) = item.as_object_mut() {
                obj.insert("outputExpired".to_owned(), Value::Bool(true));
            }
            Ok(HydrateStatus::Expired { hydrated, expired })
        } else if hydrated == 0 {
            Ok(HydrateStatus::InlineOnly)
        } else {
            Ok(HydrateStatus::Hydrated { fields: hydrated })
        }
    }

    /// Removes `cold_output_refs` rows for unlinked daily packs.
    pub fn delete_cold_refs_for_days(&self, days: &[String]) -> Result<usize, String> {
        if days.is_empty() {
            return Ok(0);
        }
        let mut conn = lock(&self.conn);
        let tx = conn
            .transaction()
            .map_err(|e| store_err("delete_cold_refs_tx", e))?;
        let mut deleted = 0usize;
        for day in days {
            deleted += tx
                .prepare_cached("DELETE FROM cold_output_refs WHERE pack_day = ?1")
                .map_err(|e| store_err("delete_cold_refs", e))?
                .execute([day])
                .map_err(|e| store_err("delete_cold_refs", e))?;
        }
        tx.commit()
            .map_err(|e| store_err("commit_delete_cold_refs", e))?;
        Ok(deleted)
    }

    /// Returns the monotonic `generation` of `thread_id` (`1` if unset).
    pub fn thread_generation(&self, thread_id: &str) -> Result<u64, String> {
        self.with_reader(|conn| {
            let gen_raw: Option<i64> = conn
                .prepare_cached("SELECT generation FROM threads WHERE thread_id = ?1")
                .map_err(|e| store_err("thread_generation", e))?
                .query_row([thread_id], |r| r.get(0))
                .optional()
                .map_err(|e| store_err("thread_generation", e))?;
            Ok(gen_raw
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(1)
                .max(1))
        })
    }

    /// Atomically commits one bounded immutable [`TurnSegment`] row (versioned + LZ4 compressed).
    pub fn commit_turn_segment(&self, segment: &TurnSegment) -> Result<usize, String> {
        let blob = encode_versioned_blob(segment, DEFAULT_MAX_DECODED_BYTES)
            .map_err(|e| store_err("encode_turn_segment", e))?;
        let blob_len = blob.len();
        let conn = lock(&self.conn);
        conn.prepare_cached(
            "INSERT OR REPLACE INTO turn_segments
               (thread_id, generation, turn_idx, seg_idx, revision, turn_id, status, created_at_ms, completed_at_ms, format_version, blob)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )
        .map_err(|e| store_err("commit_turn_segment", e))?
        .execute(params![
            segment.thread_id,
            i64::try_from(segment.generation.max(1)).unwrap_or(i64::MAX),
            i64::try_from(segment.turn_idx).unwrap_or(i64::MAX),
            i64::from(segment.seg_idx),
            i64::try_from(segment.revision.max(1)).unwrap_or(i64::MAX),
            segment.turn_id,
            turn_status_str(segment.status),
            segment.created_at_ms,
            segment.completed_at_ms,
            i64::from(STORAGE_BLOB_FORMAT_V1),
            blob,
        ])
        .map_err(|e| store_err("commit_turn_segment", e))?;
        self.counters.transactions.fetch_add(1, Ordering::Relaxed);
        self.counters.statements.fetch_add(1, Ordering::Relaxed);
        self.counters
            .blob_bytes_written
            .fetch_add(blob_len as u64, Ordering::Relaxed);
        Ok(blob_len)
    }

    /// Reads all bounded [`TurnSegment`]s for `(thread_id, turn_idx)` in the thread's active generation.
    pub fn read_turn_segments(
        &self,
        thread_id: &str,
        turn_idx: u64,
    ) -> Result<Vec<TurnSegment>, String> {
        let generation = self.thread_generation(thread_id)?;
        self.with_reader(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT blob FROM turn_segments
                     WHERE thread_id = ?1 AND generation = ?2 AND turn_idx = ?3
                     ORDER BY seg_idx ASC",
                )
                .map_err(|e| store_err("read_turn_segments", e))?;
            let rows = stmt
                .query_map(
                    params![
                        thread_id,
                        i64::try_from(generation).unwrap_or(i64::MAX),
                        i64::try_from(turn_idx).unwrap_or(i64::MAX)
                    ],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .map_err(|e| store_err("read_turn_segments", e))?;
            let blobs = rows
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| store_err("read_turn_segments", e))?;
            blobs
                .into_iter()
                .map(|blob| {
                    decode_versioned_blob::<TurnSegment>(&blob, DEFAULT_MAX_DECODED_BYTES)
                        .map(|(_, seg)| seg)
                        .map_err(|e| store_err("decode_turn_segment", e))
                })
                .collect()
        })
    }

    /// Atomically transitions a settled thread to a durable ~500-byte stub: bumps `generation`,
    /// records `pruned_at_ms` and the expiry boundary (`expired_turn_idx`, the next turn index, so
    /// a turn imported later lands after every expired one), preserves thread metadata &
    /// `next_turn_idx` (and terminal receipts), and deletes all heavy `turns`, `turn_segments`,
    /// `active_draft`, and `cold_output_refs`. `legacy_confirmed`: the legacy `engine.sqlite`
    /// holds none of the thread's history from before now (it was cleaned, or the thread is an
    /// empty shell), so an import may take everything it holds later.
    /// Returns the new `generation` if stubbed, or `None` if the thread was not present.
    pub fn stub_settled_thread(
        &self,
        thread_id: &str,
        now_ms: i64,
        legacy_confirmed: bool,
    ) -> Result<Option<u64>, String> {
        let mut conn = lock(&self.conn);
        let tx = conn
            .transaction()
            .map_err(|e| store_err("stub_thread_tx", e))?;
        let current_gen: Option<i64> = tx
            .prepare_cached("SELECT generation FROM threads WHERE thread_id = ?1")
            .map_err(|e| store_err("stub_select_gen", e))?
            .query_row([thread_id], |r| r.get(0))
            .optional()
            .map_err(|e| store_err("stub_select_gen", e))?;
        let Some(gen_raw) = current_gen else {
            return Ok(None);
        };
        let next_gen = u64::try_from(gen_raw).unwrap_or(1).saturating_add(1);
        tx.prepare_cached(
            "UPDATE threads
             SET status = 'pruned_stub',
                 generation = ?2,
                 pruned_at_ms = ?3,
                 expired_turn_idx = MAX(next_turn_idx,
                   COALESCE((SELECT MAX(turn_idx) + 1 FROM turns WHERE thread_id = ?1), 0)),
                 expiry_confirmed = ?4
             WHERE thread_id = ?1",
        )
        .map_err(|e| store_err("stub_update_thread", e))?
        .execute(params![
            thread_id,
            i64::try_from(next_gen).unwrap_or(i64::MAX),
            now_ms,
            legacy_confirmed,
        ])
        .map_err(|e| store_err("stub_update_thread", e))?;
        tx.prepare_cached("DELETE FROM turns WHERE thread_id = ?1")
            .map_err(|e| store_err("stub_delete_turns", e))?
            .execute([thread_id])
            .map_err(|e| store_err("stub_delete_turns", e))?;
        tx.prepare_cached("DELETE FROM turn_segments WHERE thread_id = ?1")
            .map_err(|e| store_err("stub_delete_segments", e))?
            .execute([thread_id])
            .map_err(|e| store_err("stub_delete_segments", e))?;
        tx.prepare_cached("DELETE FROM active_draft WHERE thread_id = ?1")
            .map_err(|e| store_err("stub_delete_draft", e))?
            .execute([thread_id])
            .map_err(|e| store_err("stub_delete_draft", e))?;
        tx.prepare_cached("DELETE FROM cold_output_refs WHERE thread_id = ?1")
            .map_err(|e| store_err("stub_delete_cold_refs", e))?
            .execute([thread_id])
            .map_err(|e| store_err("stub_delete_cold_refs", e))?;
        tx.commit().map_err(|e| store_err("stub_commit", e))?;
        Ok(Some(next_gen))
    }

    /// Prunes expired `receipts` older than `cutoff_ms` in bounded batches, keeping recent
    /// receipts, receipts with no time (`created_at_ms == 0`), and those of a thread with a
    /// turn still running (`active_draft`), whose retry must find its answer.
    pub fn prune_expired_receipts(&self, cutoff_ms: i64, limit: usize) -> Result<usize, String> {
        let conn = lock(&self.conn);
        let limit_i64 = i64::try_from(limit.max(1)).unwrap_or(1000);
        let deleted = conn
            .prepare_cached(
                "DELETE FROM receipts
                 WHERE command_id IN (
                   SELECT command_id FROM receipts
                   WHERE created_at_ms > 0 AND created_at_ms < ?1
                     AND thread_id NOT IN (SELECT thread_id FROM active_draft)
                   LIMIT ?2
                 )",
            )
            .map_err(|e| store_err("prune_receipts", e))?
            .execute(params![cutoff_ms, limit_i64])
            .map_err(|e| store_err("prune_receipts", e))?;
        Ok(deleted)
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
        self.with_reader(|conn| {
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
        })
    }

    /// Lists all stored threads ordered by `updated_at_ms DESC`.
    pub fn list_threads(&self) -> Result<Vec<StoredThread>, String> {
        self.with_reader(|conn| {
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
        })
    }

    /// The threads with a turn still running (`active_draft`).
    pub(crate) fn draft_threads(&self) -> Result<HashSet<String>, String> {
        self.with_reader(|conn| {
            conn.prepare_cached("SELECT thread_id FROM active_draft")
                .map_err(|e| store_err("draft_threads", e))?
                .query_map([], |row| row.get(0))
                .map_err(|e| store_err("draft_threads", e))?
                .collect::<rusqlite::Result<_>>()
                .map_err(|e| store_err("draft_threads", e))
        })
    }

    /// Every stored thread's `generation`, and when it was last stubbed.
    pub(crate) fn thread_prunes(&self) -> Result<HashMap<String, (u64, Option<i64>)>, String> {
        self.with_reader(|conn| {
            conn.prepare_cached("SELECT thread_id, generation, pruned_at_ms FROM threads")
                .map_err(|e| store_err("thread_prunes", e))?
                .query_map([], |row| {
                    let generation = u64::try_from(row.get::<_, i64>(1)?).unwrap_or(1).max(1);
                    Ok((row.get(0)?, (generation, row.get(2)?)))
                })
                .map_err(|e| store_err("thread_prunes", e))?
                .collect::<rusqlite::Result<_>>()
                .map_err(|e| store_err("thread_prunes", e))
        })
    }

    /// Returns the next monotonic `turn_idx` for `thread_id` (0 when no turns exist).
    pub fn next_turn_idx(&self, thread_id: &str) -> Result<u64, String> {
        self.with_reader(|conn| {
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
        })
    }

    /// Looks up a command idempotency receipt in `receipts`.
    pub fn get_receipt(&self, command_id: &str) -> Result<Option<TurnReceipt>, String> {
        self.with_reader(|conn| {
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
        })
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
        let blob = encode_turn_blob(&draft.turn)?;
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
        self.with_reader(|conn| {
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
            let turn = decode_turn_blob(&blob)?;
            Ok(Some(ActiveDraft {
                thread_id,
                turn_idx: u64::try_from(turn_idx).unwrap_or(0),
                turn_id,
                epoch: u64::try_from(epoch).unwrap_or(0),
                updated_at_ms,
                turn,
            }))
        })
    }

    /// Atomically commits one immutable settled [`Turn`] blob into `turns` (versioned + encode-checked),
    /// advances `threads.next_turn_idx`, clears `active_draft` for the thread, and records any receipt.
    pub fn commit_settled_turn(
        &self,
        turn: &Turn,
        receipt: Option<&TurnReceipt>,
    ) -> Result<usize, String> {
        let blob = encode_turn_blob(turn)?;
        let blob_len = blob.len();
        let mut conn = lock(&self.conn);
        let tx = conn
            .transaction()
            .map_err(|e| store_err("commit_settled_turn_tx", e))?;
        let turn_idx = i64::try_from(turn.turn_idx).unwrap_or(i64::MAX);
        let next_turn_idx = i64::try_from(turn.turn_idx.saturating_add(1)).unwrap_or(i64::MAX);
        let updated_at = turn.completed_at_ms.unwrap_or(turn.created_at_ms);

        let generation: i64 = tx
            .prepare_cached("SELECT generation FROM threads WHERE thread_id = ?1")
            .map_err(|e| store_err("select_thread_gen", e))?
            .query_row([&turn.thread_id], |r| r.get(0))
            .optional()
            .map_err(|e| store_err("select_thread_gen", e))?
            .unwrap_or(1)
            .max(1);

        tx.prepare_cached(
            "INSERT INTO turns
               (thread_id, turn_idx, turn_id, status, created_at_ms, completed_at_ms, blob, format_version, generation, revision)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1)
             ON CONFLICT(thread_id, turn_idx) DO UPDATE SET
               turn_id         = excluded.turn_id,
               status          = excluded.status,
               completed_at_ms = excluded.completed_at_ms,
               blob            = excluded.blob,
               format_version  = excluded.format_version,
               generation      = excluded.generation,
               revision        = turns.revision + 1",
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
            i64::from(STORAGE_BLOB_FORMAT_V1),
            generation,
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
        self.with_reader(|conn| {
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
                .map(|blob| decode_turn_blob(&blob))
                .collect()
        })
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
        self.with_reader(|conn| {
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
                .map(|blob| decode_turn_blob(&blob))
                .collect::<Result<Vec<_>, _>>()?;

            Ok(TurnPageResult {
                turns,
                total_turns,
                has_more,
            })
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
            let mut turn: Turn = decode_turn_blob(&blob)?;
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
            let encoded = encode_turn_blob(&turn)?;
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

    /// Streaming, bounded-memory migration from a legacy v2 `engine.sqlite` database (opened
    /// read-only) into this v3 turn-blob store. Streams one thread at a time (never holds all
    /// threads in memory), tiers `>= 8 KiB` tool outputs into [`ColdPackStore`] when attached,
    /// writes versioned turn blobs, and keeps the source database completely untouched.
    pub fn migrate_from_v2_sqlite(&self, v2_db_path: &Path) -> Result<MigrationReport, String> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        self.migrate_from_v2_sqlite_with_options(v2_db_path, None, now_ms)
    }

    /// The expiry state of a stored thread, if it is stored.
    fn expiry_of(&self, thread_id: &str) -> Result<Option<Expiry>, String> {
        let conn = lock(&self.conn);
        conn.prepare_cached(
            "SELECT status, COALESCE(pruned_at_ms, 0), expired_turn_idx, expiry_confirmed, generation,
                    next_turn_idx
             FROM threads WHERE thread_id = ?1",
        )
        .map_err(|e| store_err("expiry_of", e))?
        .query_row([thread_id], |row| {
            let stubbed = row.get::<_, String>(0)? == "pruned_stub";
            let next_turn_idx = u64::try_from(row.get::<_, i64>(5)?).unwrap_or(0);
            Ok(Expiry {
                stubbed,
                pruned_at_ms: row.get(1)?,
                // A stub written before stubs kept a boundary starts after its last turn.
                offset: row
                    .get::<_, Option<i64>>(2)?
                    .and_then(|v| u64::try_from(v).ok())
                    .or(stubbed.then_some(next_turn_idx)),
                confirmed: row.get(3)?,
                generation: row.get::<_, i64>(4)?.max(1),
            })
        })
        .optional()
        .map_err(|e| store_err("expiry_of", e))
    }

    /// Streaming per-thread v2 → v3 migration with optional 14-day retention stubbing
    /// (`retention_cutoff_ms`: threads with `updated_at_ms < cutoff` and no protected lineage are
    /// written as durable stubs with zero heavy turns/cold packs).
    pub fn migrate_from_v2_sqlite_with_options(
        &self,
        v2_db_path: &Path,
        retention_cutoff_ms: Option<i64>,
        now_ms: i64,
    ) -> Result<MigrationReport, String> {
        let src = Connection::open_with_flags(
            v2_db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| store_err("open_v2_source", e))?;
        let source_bytes = file_and_wal_bytes(v2_db_path);

        // 1. Read lightweight thread list (`id, project_id, activity_at, thread`).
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

        // With retention, the threads that may be stubbed are the ones the engine's own sweep
        // would expire (`store::expiring_threads`: pinned, working, held-queue and lineage
        // threads stay), read before anything is deleted.
        let expiring: std::collections::HashSet<String> = match retention_cutoff_ms {
            Some(cutoff_ms) => {
                crate::store::expiring_threads(&src, u64::try_from(cutoff_ms).unwrap_or(0))?
                    .into_iter()
                    .collect()
            }
            None => std::collections::HashSet::new(),
        };

        let mut report = MigrationReport {
            source_bytes,
            ..MigrationReport::default()
        };

        // 2. Stream ONE thread at a time to keep RSS bounded (< 64 MiB even on 9+ GiB DBs).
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

            // A turn still running here is never stubbed.
            let should_stub =
                expiring.contains(&thread_id) && self.read_active_draft(&thread_id)?.is_none();

            let existing = self.expiry_of(&thread_id)?;
            if should_stub {
                // A stub stays as it is: stubbing it again would move its boundary and bump its
                // generation on every run.
                match &existing {
                    Some(expiry) if expiry.stubbed => {}
                    Some(_) => {
                        let confirmed = legacy_history_empty(&src, &thread_id)?;
                        self.stub_settled_thread(&thread_id, now_ms, confirmed)?;
                    }
                    None => {
                        let confirmed = legacy_history_empty(&src, &thread_id)?;
                        let conn = lock(&self.conn);
                        conn.prepare_cached(
                            "INSERT INTO threads
                               (thread_id, project_id, title, status, next_turn_idx, created_at_ms, updated_at_ms, meta_blob, generation, pruned_at_ms, expired_turn_idx, expiry_confirmed)
                             VALUES (?1, ?2, ?3, 'pruned_stub', 0, ?4, ?5, ?6, 2, ?7, 0, ?8)",
                        )
                        .map_err(|e| store_err("migrate_insert_stub", e))?
                        .execute(params![
                            thread_id,
                            project_id,
                            title,
                            created_at_ms,
                            updated_at_ms,
                            thread_json.as_bytes(),
                            now_ms,
                            confirmed,
                        ])
                        .map_err(|e| store_err("migrate_insert_stub", e))?;
                    }
                }
                report.threads_migrated += 1;
                continue;
            }

            let pack_day = ColdPackStore::utc_day_from_ms(if updated_at_ms > 0 {
                updated_at_ms
            } else {
                now_ms
            });
            let (mut turns, mut extracted_cold) =
                extract_v2_thread_turns(&src, &thread_id, self.cold.is_some())?;
            // A thread that expired here imports only what came after its boundary, numbered
            // from it, in its current generation. The legacy rows postdate the stub when the
            // stub confirmed it (cleaned or empty) or a cleanup ran since; otherwise only turns
            // that started after the stub do, and nothing from before it comes back.
            let mut first_idx = 0u64;
            let mut boundary: Option<i64> = None;
            let mut generation = 1i64;
            let mut confirmed_now = false;
            if let Some(expiry) = &existing
                && let Some(offset) = expiry.offset
            {
                let confirmed = expiry.confirmed
                    || legacy_cleaned_since(&src, &thread_id, expiry.pruned_at_ms)?;
                confirmed_now = confirmed && !expiry.confirmed;
                if !confirmed {
                    turns.retain(|turn| turn.created_at_ms > expiry.pruned_at_ms);
                }
                for (i, turn) in turns.iter_mut().enumerate() {
                    turn.turn_idx = offset.saturating_add(i as u64);
                }
                let kept: std::collections::HashSet<&str> = turns
                    .iter()
                    .flat_map(|turn| turn.items.iter().map(|item| item.id.as_str()))
                    .collect();
                extracted_cold.retain(|(item_id, _)| kept.contains(item_id.as_str()));
                first_idx = offset;
                boundary = i64::try_from(offset).ok();
                generation = expiry.generation;
                if turns.is_empty() && expiry.stubbed {
                    if confirmed_now {
                        lock(&self.conn)
                            .prepare_cached(
                                "UPDATE threads SET expiry_confirmed = 1 WHERE thread_id = ?1",
                            )
                            .map_err(|e| store_err("migrate_confirm_expiry", e))?
                            .execute([&thread_id])
                            .map_err(|e| store_err("migrate_confirm_expiry", e))?;
                    }
                    report.threads_migrated += 1;
                    continue;
                }
            }
            for (item_id, fields) in &extracted_cold {
                self.store_cold_fields(&thread_id, item_id, &pack_day, updated_at_ms, fields)?;
            }

            let item_count: u64 = turns.iter().map(|t| t.items.len() as u64).sum();
            report.threads_migrated += 1;
            report.turns_migrated += turns.len() as u64;
            report.items_migrated += item_count;

            let next_idx =
                i64::try_from(first_idx.saturating_add(turns.len() as u64)).unwrap_or(i64::MAX);
            let mut dst = lock(&self.conn);
            let tx = dst
                .transaction()
                .map_err(|e| store_err("migrate_thread_tx", e))?;
            let mut stmts: u64 = 0;
            let mut blob_bytes: u64 = 0;

            tx.prepare_cached(
                "INSERT INTO threads
                   (thread_id, project_id, title, status, next_turn_idx, created_at_ms, updated_at_ms, meta_blob, generation, pruned_at_ms)
                 VALUES (?1, ?2, ?3, 'idle', ?4, ?5, ?6, ?7, 1, NULL)
                 ON CONFLICT(thread_id) DO UPDATE SET
                   project_id    = excluded.project_id,
                   title         = excluded.title,
                   status        = excluded.status,
                   next_turn_idx = MAX(threads.next_turn_idx, excluded.next_turn_idx),
                   updated_at_ms = MAX(threads.updated_at_ms, excluded.updated_at_ms),
                   meta_blob     = excluded.meta_blob,
                   expiry_confirmed = MAX(threads.expiry_confirmed, ?8),
                   expired_turn_idx = COALESCE(threads.expired_turn_idx, ?9)",
            )
            .map_err(|e| store_err("migrate_insert_thread", e))?
            .execute(params![
                thread_id,
                project_id,
                title,
                next_idx,
                created_at_ms,
                updated_at_ms,
                thread_json.as_bytes(),
                confirmed_now,
                boundary,
            ])
            .map_err(|e| store_err("migrate_insert_thread", e))?;
            stmts += 1;

            for turn in &turns {
                let blob = encode_turn_blob(turn)?;
                blob_bytes = blob_bytes.saturating_add(blob.len() as u64);
                let turn_idx = i64::try_from(turn.turn_idx).unwrap_or(i64::MAX);
                tx.prepare_cached(
                    "INSERT OR REPLACE INTO turns
                       (thread_id, turn_idx, turn_id, status, created_at_ms, completed_at_ms, blob, format_version, generation, revision)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1)",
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
                    i64::from(STORAGE_BLOB_FORMAT_V1),
                    generation,
                ])
                .map_err(|e| store_err("migrate_insert_turn", e))?;
                stmts += 1;
            }
            tx.commit()
                .map_err(|e| store_err("migrate_thread_commit", e))?;
            self.counters.transactions.fetch_add(1, Ordering::Relaxed);
            self.counters.statements.fetch_add(stmts, Ordering::Relaxed);
            self.counters
                .settled_turns
                .fetch_add(turns.len() as u64, Ordering::Relaxed);
            self.counters
                .blob_bytes_written
                .fetch_add(blob_bytes, Ordering::Relaxed);
        }

        // 3. Stream receipts in bounded chunks (10,000 rows per transaction).
        let has_receipts: bool = src
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='receipts')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if has_receipts {
            // A receipt keeps its own time (`created_ms`), so it expires when it would have;
            // the sequence it answers says nothing of its age. A store from before receipts
            // kept a time counts from the import.
            let has_time: bool = src
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('receipts') WHERE name = 'created_ms')",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| store_err("v2_receipt_columns", e))?;
            let mut stmt = src
                .prepare(if has_time {
                    "SELECT command_id, command_type, sequence, created_ms FROM receipts"
                } else {
                    "SELECT command_id, command_type, sequence, NULL FROM receipts"
                })
                .map_err(|e| store_err("v2_select_receipts", e))?;
            let mut rows = stmt
                .query([])
                .map_err(|e| store_err("v2_select_receipts", e))?;
            let mut batch: Vec<(String, String, i64, i64)> = Vec::with_capacity(4096);
            while let Some(r) = rows.next().map_err(|e| store_err("v2_receipt_row", e))? {
                let created: Option<i64> = r.get(3).map_err(|e| store_err("v2_receipt_col", e))?;
                batch.push((
                    r.get(0).map_err(|e| store_err("v2_receipt_col", e))?,
                    r.get(1).map_err(|e| store_err("v2_receipt_col", e))?,
                    r.get(2).map_err(|e| store_err("v2_receipt_col", e))?,
                    created.filter(|at| *at > 0).unwrap_or(now_ms),
                ));
                if batch.len() >= 4096 {
                    report.receipts_migrated += self.insert_receipt_batch(&batch)?;
                    batch.clear();
                }
            }
            if !batch.is_empty() {
                report.receipts_migrated += self.insert_receipt_batch(&batch)?;
            }
        }

        if let Some(dst_path) = &self.path {
            let _ = self.checkpoint_wal();
            report.target_bytes = file_and_wal_bytes(dst_path);
        }

        Ok(report)
    }

    fn insert_receipt_batch(&self, batch: &[(String, String, i64, i64)]) -> Result<u64, String> {
        let mut dst = lock(&self.conn);
        let tx = dst
            .transaction()
            .map_err(|e| store_err("migrate_receipts_tx", e))?;
        let mut count = 0u64;
        for (command_id, command_type, sequence, created_at_ms) in batch {
            let result_blob = sequence.to_le_bytes().to_vec();
            tx.prepare_cached(
                "INSERT OR IGNORE INTO receipts
                   (command_id, thread_id, command_type, turn_idx, created_at_ms, result_blob)
                 VALUES (?1, '', ?2, NULL, ?3, ?4)",
            )
            .map_err(|e| store_err("migrate_insert_receipt", e))?
            .execute(params![
                command_id,
                command_type,
                created_at_ms,
                result_blob
            ])
            .map_err(|e| store_err("migrate_insert_receipt", e))?;
            count += 1;
        }
        tx.commit()
            .map_err(|e| store_err("migrate_receipts_commit", e))?;
        self.counters.transactions.fetch_add(1, Ordering::Relaxed);
        self.counters.statements.fetch_add(count, Ordering::Relaxed);
        Ok(count)
    }
}

/// A stored thread's expiry state ([`TurnStore::stub_settled_thread`]).
struct Expiry {
    stubbed: bool,
    pruned_at_ms: i64,
    /// `expired_turn_idx`: where turns imported after the expiry start.
    offset: Option<u64>,
    /// `expiry_confirmed`.
    confirmed: bool,
    generation: i64,
}

/// Whether the legacy store holds no history of `thread_id`: no run, item or message. A thread
/// the sweep cleaned, or one created and never used.
pub(crate) fn legacy_history_empty(src: &Connection, thread_id: &str) -> Result<bool, String> {
    src.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM entities WHERE thread_id = ?1
           AND kind IN ('runs', 'turnItems', 'messages'))",
        [thread_id],
        |row| row.get(0),
    )
    .map_err(|e| store_err("v2_history_empty", e))
}

/// Whether the legacy store's sweep cleaned `thread_id` at or after `since_ms`, so every legacy
/// row it holds now came later.
fn legacy_cleaned_since(src: &Connection, thread_id: &str, since_ms: i64) -> Result<bool, String> {
    let has_table: bool = src
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'legacy_cleanup')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| store_err("v2_legacy_cleanup", e))?;
    if !has_table {
        return Ok(false);
    }
    src.query_row(
        "SELECT EXISTS(SELECT 1 FROM legacy_cleanup WHERE thread_id = ?1 AND cleaned_ms >= ?2)",
        params![thread_id, since_ms],
        |row| row.get(0),
    )
    .map_err(|e| store_err("v2_legacy_cleanup", e))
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

type ExtractedColdItems = Vec<(String, Vec<ColdFieldPayload>)>;

fn extract_v2_thread_turns(
    src: &Connection,
    thread_id: &str,
    tier_large_tools: bool,
) -> Result<(Vec<Turn>, ExtractedColdItems), String> {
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
    let mut extracted_cold: Vec<(String, Vec<ColdFieldPayload>)> = Vec::new();

    for (ordinal, first_seq, id, mut val) in turn_items {
        if tier_large_tools {
            let cold_fields = tier_turn_item_payload(&mut val);
            if !cold_fields.is_empty() {
                extracted_cold.push((id.clone(), cold_fields));
            }
        }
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
    Ok((turns, extracted_cold))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A settled turn and a crash draft from before Conn's names are renamed at the next open, once.
    #[test]
    fn a_store_from_before_version_1_has_its_turns_renamed() {
        let dir = std::env::temp_dir().join(format!(
            "conn-turn-names-{}-{}",
            std::process::id(),
            conn_support::uuid_v4()
        ));
        let path = dir.join("turns-v3.sqlite");
        let turn = Turn {
            turn_idx: 0,
            turn_id: "turn".to_owned(),
            thread_id: "t".to_owned(),
            status: TurnStatus::Completed,
            created_at_ms: 1,
            completed_at_ms: Some(2),
            items: vec![TurnItem {
                id: "item".to_owned(),
                turn_id: None,
                run_id: None,
                ordinal: None,
                kind: TurnItemKind::UserMessage,
                status: TurnItemStatus::Completed,
                text: "See [a](t3-context://v1/thread/thread_a)".to_owned(),
                created_at_ms: 1,
                updated_at_ms: 1,
                metadata_json: Some(br#"{"output":{"t3McpApp":{}}}"#.to_vec()),
            }],
        };
        {
            let store = TurnStore::open(&path).unwrap();
            let blob = encode_turn_blob(&turn).unwrap();
            let conn = lock(&store.conn);
            conn.execute(
                "INSERT INTO turns (thread_id, turn_idx, turn_id, status, created_at_ms, blob)
                 VALUES ('t', 0, 'turn', 'completed', 1, ?1)",
                [&blob],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO active_draft (thread_id, turn_idx, turn_id, epoch, updated_at_ms, blob)
                 VALUES ('t', 1, 'turn', 1, 1, ?1)",
                [&blob],
            )
            .unwrap();
            conn.execute_batch("PRAGMA user_version = 0").unwrap();
        }
        let store = TurnStore::open(&path).unwrap();
        let conn = lock(&store.conn);
        for table in ["turns", "active_draft"] {
            let blob: Vec<u8> = conn
                .query_row(&format!("SELECT blob FROM {table}"), [], |row| row.get(0))
                .unwrap();
            let item = decode_turn_blob(&blob).unwrap().items.remove(0);
            assert_eq!(
                item.text, "See [a](conn-context://v1/thread/thread_a)",
                "{table}"
            );
            assert_eq!(
                item.metadata_json.as_deref(),
                Some(br#"{"output":{"connMcpApp":{}}}"#.as_slice()),
                "{table}"
            );
        }
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 2);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
