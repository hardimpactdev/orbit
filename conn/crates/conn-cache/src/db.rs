//! The device database: the server's rows for the kept threads, one line per thread with the
//! sequence its rows are current to, and the image cache. One connection per file, shared by
//! every environment; each environment reads and writes through its one task ([`crate::engine`]).

use std::collections::HashMap;
use std::path::Path;

use conn_contract::OrchestrationV2ThreadHistoryPage;
use serde_json::Value;
use sqlx::sqlite::{
    SqliteAutoVacuum, SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::{Executor as _, Row as _, SqlitePool};

use crate::rows::{self, Row};

/// Bumped when the tables change; an older file is dropped and refetched (`open`), except a
/// version [`open_file`] upgrades in place.
const SCHEMA_VERSION: i64 = 7;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS rows (
  env TEXT NOT NULL, thread TEXT NOT NULL, kind TEXT NOT NULL, id TEXT NOT NULL,
  ord REAL, run TEXT, live INTEGER NOT NULL DEFAULT 0, seq INTEGER NOT NULL DEFAULT 0,
  body TEXT NOT NULL,
  UNIQUE (env, thread, kind, id));
CREATE INDEX IF NOT EXISTS rows_timeline ON rows(env, thread, ord) WHERE ord IS NOT NULL;
CREATE INDEX IF NOT EXISTS rows_by_run ON rows(env, thread, kind, run);
CREATE INDEX IF NOT EXISTS rows_control_run ON rows(env, thread, run) WHERE ord IS NULL;
CREATE INDEX IF NOT EXISTS rows_control_live ON rows(env, thread) WHERE ord IS NULL AND live = 1;
CREATE INDEX IF NOT EXISTS rows_remote_subagents ON rows(env, thread)
  WHERE kind = 'subagents'
    AND json_extract(body, '$.status') IN ('pending', 'running', 'waiting')
    AND json_extract(body, '$.remoteChild.environmentId') IS NOT NULL
    AND json_extract(body, '$.remoteChild.threadId') IS NOT NULL;
CREATE TABLE IF NOT EXISTS history_ranges (
  env TEXT NOT NULL, thread TEXT NOT NULL, lo REAL NOT NULL, hi REAL NOT NULL, older TEXT,
  PRIMARY KEY (env, thread, lo)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS rows_visible_id ON rows(env, thread, json_extract(body, '$.item.id')) WHERE kind = 'visible';
CREATE TABLE IF NOT EXISTS threads (
  env TEXT NOT NULL, thread TEXT NOT NULL,
  cursor INTEGER, older TEXT, record TEXT,
  opened_at INTEGER NOT NULL DEFAULT 0, active_at INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (env, thread)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS shells (
  env TEXT PRIMARY KEY, body BLOB NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS attachment_images (
  position INTEGER PRIMARY KEY, environment TEXT NOT NULL, thread TEXT NOT NULL,
  version TEXT NOT NULL, bytes BLOB NOT NULL, UNIQUE(environment,thread,version));
";

/// Secondary indexes on `rows`, rebuilt atomically inside [`convert_rows_to_rowid`] after swapping
/// a legacy `WITHOUT ROWID` table so a retry when `user_version` is already [`SCHEMA_VERSION`]
/// never leaves `rows` without its indexes.
const ROWS_INDEXES: [&str; 6] = [
    "CREATE INDEX IF NOT EXISTS rows_timeline ON rows(env, thread, ord) WHERE ord IS NOT NULL",
    "CREATE INDEX IF NOT EXISTS rows_by_run ON rows(env, thread, kind, run)",
    "CREATE INDEX IF NOT EXISTS rows_control_run ON rows(env, thread, run) WHERE ord IS NULL",
    "CREATE INDEX IF NOT EXISTS rows_control_live ON rows(env, thread) WHERE ord IS NULL AND live = 1",
    "CREATE INDEX IF NOT EXISTS rows_remote_subagents ON rows(env, thread)
      WHERE kind = 'subagents'
        AND json_extract(body, '$.status') IN ('pending', 'running', 'waiting')
        AND json_extract(body, '$.remoteChild.environmentId') IS NOT NULL
        AND json_extract(body, '$.remoteChild.threadId') IS NOT NULL",
    "CREATE INDEX IF NOT EXISTS rows_visible_id ON rows(env, thread, json_extract(body, '$.item.id')) WHERE kind = 'visible'",
];

/// The tables of version 3 (before the outbox and `ROWID` migration), to build an old file in tests.
#[cfg(test)]
pub(crate) const SCHEMA_V3_FOR_TEST: &str = "
CREATE TABLE IF NOT EXISTS rows (
  env TEXT NOT NULL, thread TEXT NOT NULL, kind TEXT NOT NULL, id TEXT NOT NULL,
  ord REAL, run TEXT, live INTEGER NOT NULL DEFAULT 0, seq INTEGER NOT NULL DEFAULT 0,
  body TEXT NOT NULL,
  PRIMARY KEY (env, thread, kind, id)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS rows_timeline ON rows(env, thread, ord) WHERE ord IS NOT NULL;
CREATE INDEX IF NOT EXISTS rows_by_run ON rows(env, thread, kind, run);
CREATE INDEX IF NOT EXISTS rows_control_run ON rows(env, thread, run) WHERE ord IS NULL;
CREATE INDEX IF NOT EXISTS rows_control_live ON rows(env, thread) WHERE ord IS NULL AND live = 1;
CREATE TABLE IF NOT EXISTS history_ranges (
  env TEXT NOT NULL, thread TEXT NOT NULL, lo REAL NOT NULL, hi REAL NOT NULL, older TEXT,
  PRIMARY KEY (env, thread, lo)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS rows_visible_id ON rows(env, thread, json_extract(body, '$.item.id')) WHERE kind = 'visible';
CREATE TABLE IF NOT EXISTS threads (
  env TEXT NOT NULL, thread TEXT NOT NULL,
  cursor INTEGER, older TEXT, record TEXT,
  opened_at INTEGER NOT NULL DEFAULT 0, active_at INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (env, thread)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS shells (
  env TEXT PRIMARY KEY, body BLOB NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS attachment_images (
  position INTEGER PRIMARY KEY, environment TEXT NOT NULL, thread TEXT NOT NULL,
  version TEXT NOT NULL, bytes BLOB NOT NULL, UNIQUE(environment,thread,version));
";

/// Window bounds: whole turns, until 5 user turns or 40 rows, never past 75 rows or 1 MiB.
const MIN_ROWS: usize = 40;
const MIN_TURNS: usize = 5;
pub(crate) const MAX_ROWS: usize = 75;
const MAX_BYTES: usize = 1024 * 1024;

/// What the device holds for one thread.
#[derive(Clone, Debug, Default)]
pub struct ThreadIndex {
    /// The server sequence the stored rows are current to; `None` before the first window.
    pub cursor: Option<i64>,
    /// The server's cursor for rows older than the oldest stored one.
    pub older: Option<String>,
    pub record: Option<Value>,
    pub opened_at: i64,
    pub active_at: i64,
    /// The lowest timeline place stored: rows below it are not on the device, so an update
    /// of one is not written (it would sit above a gap).
    pub floor: Option<f64>,
}

/// A continuous stretch of the timeline. Only disconnected stretches before
/// the live tail need an index entry. Their bodies use the same rows table.
#[derive(Debug)]
pub(crate) struct Span {
    pub rows: Vec<Row>,
    pub lo: f64,
    pub hi: f64,
    pub older: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) enum Read {
    /// Build a complete projection, including live controls outside the timeline.
    Open,
    /// Jump to the same tail on an existing subscription.
    Latest,
    Before(f64),
    Older(String),
    TurnsBefore(u64),
    Newer(String),
    Around(String),
}

/// A window of stored rows, oldest first.
#[derive(Debug, Default)]
pub struct Window {
    pub(crate) request: u64,
    pub(crate) boundary: Option<f64>,
    pub(crate) newer: bool,
    pub(crate) latest: bool,
    /// The worker lost a write, so this window cannot establish continuity.
    pub(crate) incomplete: bool,
    pub(crate) record: Value,
    pub(crate) timeline: Vec<Row>,
    pub(crate) control: Vec<Row>,
    /// The device holds older timeline rows than these.
    pub(crate) more_local: bool,
    pub(crate) older: Option<String>,
    pub(crate) cursor: Option<i64>,
    /// Use the original typed reply for display and queue its rows only on acceptance.
    pub(crate) page: Option<OrchestrationV2ThreadHistoryPage>,
    pub(crate) store: Option<ThreadWrite>,
    /// Contiguous `turn_idx` page read from `turns.sqlite` (M2.4).
    pub(crate) turn_page: Option<crate::turns_db::TurnCachePage>,
}

/// One thread's pending write. Later changes of the same row replace earlier ones.
#[derive(Debug, Default)]
pub(crate) struct ThreadWrite {
    /// Drop the thread's rows first: a fresh window.
    pub reset: bool,
    pub spans: Vec<Span>,
    /// Late edits below the original stream floor can update an already
    /// paged-in row but must not insert a new row across a gap.
    pub edits: HashMap<String, Row>,
    /// Drop the thread from the device.
    pub forget: bool,
    pub rows: HashMap<(String, String), Option<Row>>,
    pub record: Option<Value>,
    pub record_fields: Option<Value>,
    /// The sequence these rows are current to, once committed.
    pub seq: Option<i64>,
    pub older: Option<Option<String>>,
    pub opened_at: Option<i64>,
}

impl ThreadWrite {
    pub(crate) fn put(&mut self, row: Row) {
        self.rows
            .insert((row.kind.clone(), row.id.clone()), Some(row));
    }

    /// Folds a later write of the same thread into this one.
    pub(crate) fn merge(&mut self, later: Self) {
        if later.reset || later.forget {
            *self = Self {
                opened_at: later.opened_at.or(self.opened_at),
                ..later
            };
            return;
        }
        self.edits.extend(later.edits);
        self.spans.extend(later.spans);
        self.rows.extend(later.rows);
        if later.record.is_some() {
            self.record = later.record;
            self.record_fields = None;
        }
        if let Some(fields) = later.record_fields {
            match &mut self.record {
                Some(record) => json_merge(record, fields),
                None => match &mut self.record_fields {
                    Some(earlier) => json_merge(earlier, fields),
                    None => self.record_fields = Some(fields),
                },
            }
        }
        self.seq = self.seq.max(later.seq);
        if later.older.is_some() {
            self.older = later.older;
        }
        if later.opened_at.is_some() {
            self.opened_at = later.opened_at;
        }
    }
}

fn json_merge(into: &mut Value, fields: Value) {
    if let (Value::Object(into), Value::Object(fields)) = (into, fields) {
        into.extend(fields);
    }
}

fn ms_of(record: &Value) -> i64 {
    record["updatedAt"]
        .as_str()
        .and_then(conn_state::parse_iso8601_epoch_ms)
        .unwrap_or(0)
}

/// Opens (or creates) the device database. A file from another schema version is emptied:
/// the first catch-up downloads the kept windows again.
/// The path [`open`] reads as "a database in memory".
pub(crate) const IN_MEMORY: &str = ":memory:";

/// One writer pool per file for the whole process: every environment's task shares its one
/// writer connection, so their writes queue in the pool instead of failing on `SQLITE_BUSY`.
static POOLS: std::sync::Mutex<Vec<(std::path::PathBuf, SqlitePool)>> =
    std::sync::Mutex::new(Vec::new());

/// Read-only WAL pools per file so concurrent thread opens, index loads, image fetches, and
/// remote-child queries never block behind writes, shell saves, or incremental vacuums.
static READ_POOLS: std::sync::Mutex<Vec<(std::path::PathBuf, SqlitePool)>> =
    std::sync::Mutex::new(Vec::new());

/// Concurrent WAL reader connections per device database file.
const READER_POOL_SIZE: u32 = 4;

/// Bound WAL growth on the device database (4 MiB).
const JOURNAL_SIZE_LIMIT_BYTES: &str = "4194304";
/// Most free pages one incremental vacuum pass reclaims (4 MiB of 4 KiB pages), so a large
/// eviction never holds the connection long; later passes take the rest.
pub(crate) const INCREMENTAL_VACUUM_PAGES: i64 = 1024;

pub(crate) async fn open(path: &Path) -> Result<SqlitePool, sqlx::Error> {
    if path == Path::new(IN_MEMORY) {
        // One connection, so every query sees the same in-memory database.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(
                SqliteConnectOptions::new()
                    .in_memory(true)
                    .auto_vacuum(SqliteAutoVacuum::Incremental)
                    .pragma("journal_size_limit", JOURNAL_SIZE_LIMIT_BYTES),
            )
            .await?;
        pool.execute(SCHEMA).await?;
        pool.execute(crate::outbox::SCHEMA).await?;
        return Ok(pool);
    }
    if let Some(pool) = shared(path) {
        return Ok(pool);
    }
    let pool = open_file(path).await?;
    // Another environment may have opened the file meanwhile: keep the first pool.
    let first = {
        let mut pools = POOLS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pools.retain(|(_, pool)| !pool.is_closed());
        let first = pools
            .iter()
            .find(|(p, _)| p == path)
            .map(|(_, pool)| pool.clone());
        if first.is_none() {
            pools.push((path.to_owned(), pool.clone()));
        }
        first
    };
    match first {
        Some(first) => {
            pool.close().await;
            Ok(first)
        }
        None => Ok(pool),
    }
}

fn shared(path: &Path) -> Option<SqlitePool> {
    POOLS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(p, pool)| p == path && !pool.is_closed())
        .map(|(_, pool)| pool.clone())
}

fn shared_read(path: &Path) -> Option<SqlitePool> {
    READ_POOLS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(p, pool)| p == path && !pool.is_closed())
        .map(|(_, pool)| pool.clone())
}

/// Opens (or reuses) a read-only WAL connection pool for `path`. In-memory databases share the
/// single writer `fallback` pool because SQLite `:memory:` is per-connection.
pub(crate) async fn open_read(
    path: &Path,
    fallback: &SqlitePool,
) -> Result<SqlitePool, sqlx::Error> {
    // The phone only reads one visible window. Serialize it with this scope's
    // cache writes, keeping the durable outbox on its own FULL-sync connection.
    if cfg!(target_os = "ios") || path == Path::new(IN_MEMORY) {
        return Ok(fallback.clone());
    }
    if let Some(pool) = shared_read(path) {
        return Ok(pool);
    }
    let pool = SqlitePoolOptions::new()
        .max_connections(READER_POOL_SIZE)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .read_only(true)
                .create_if_missing(false)
                .pragma("query_only", "ON")
                .busy_timeout(std::time::Duration::from_secs(5)),
        )
        .await?;
    let first = {
        let mut pools = READ_POOLS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pools.retain(|(_, pool)| !pool.is_closed());
        let first = pools
            .iter()
            .find(|(p, _)| p == path)
            .map(|(_, pool)| pool.clone());
        if first.is_none() {
            pools.push((path.to_owned(), pool.clone()));
        }
        first
    };
    match first {
        Some(first) => {
            pool.close().await;
            Ok(first)
        }
        None => Ok(pool),
    }
}

async fn open_file(path: &Path) -> Result<SqlitePool, sqlx::Error> {
    let mut file = std::fs::OpenOptions::new();
    file.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        file.mode(0o600);
    }
    file.open(path)?;
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .journal_mode(SqliteJournalMode::Wal)
                // A lost last batch is replayed by the next catch-up.
                .synchronous(SqliteSynchronous::Normal)
                .auto_vacuum(SqliteAutoVacuum::Incremental)
                .pragma("journal_size_limit", JOURNAL_SIZE_LIMIT_BYTES)
                .busy_timeout(std::time::Duration::from_secs(5)),
        )
        .await?;
    migrate_file(&pool).await?;
    Ok(pool)
}

fn is_without_rowid_ddl(sql: Option<&str>) -> bool {
    sql.is_some_and(|sql| sql.to_ascii_uppercase().contains("WITHOUT ROWID"))
}

async fn rows_is_without_rowid(pool: &SqlitePool) -> Result<bool, sqlx::Error> {
    let rows_sql: Option<String> =
        sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'rows'")
            .fetch_optional(pool)
            .await?;
    Ok(is_without_rowid_ddl(rows_sql.as_deref()))
}

async fn convert_rows_to_rowid_tx(tx: &mut sqlx::SqliteConnection) -> Result<bool, sqlx::Error> {
    let rows_sql: Option<String> =
        sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'rows'")
            .fetch_optional(&mut *tx)
            .await?;
    if !is_without_rowid_ddl(rows_sql.as_deref()) {
        return Ok(false);
    }
    sqlx::query("DROP TABLE IF EXISTS rows_v6")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "CREATE TABLE rows_v6 (
           env TEXT NOT NULL, thread TEXT NOT NULL, kind TEXT NOT NULL, id TEXT NOT NULL,
           ord REAL, run TEXT, live INTEGER NOT NULL DEFAULT 0, seq INTEGER NOT NULL DEFAULT 0,
           body TEXT NOT NULL,
           UNIQUE (env, thread, kind, id))",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO rows_v6 (env, thread, kind, id, ord, run, live, seq, body)
         SELECT env, thread, kind, id, ord, run, live, seq, body FROM rows",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("DROP TABLE rows").execute(&mut *tx).await?;
    sqlx::query("ALTER TABLE rows_v6 RENAME TO rows")
        .execute(&mut *tx)
        .await?;
    for index in ROWS_INDEXES {
        sqlx::query(index).execute(&mut *tx).await?;
    }
    Ok(true)
}

/// Converts a legacy `WITHOUT ROWID` `rows` table to a standard `ROWID` table and rebuilds its
/// secondary indexes inside one transaction so a failure (such as `SQLITE_FULL` on low disk) rolls
/// back cleanly and preserves the legacy table and indexes. Returns `Ok(true)` if converted.
///
/// Runs on an explicitly acquired pooled connection and marks it `close_on_drop()` on any error
/// (including `BEGIN`, `ROLLBACK`, or `COMMIT` failure) after the transaction ends: SQLite may
/// already have aborted the transaction on disk full, in which case SQLx 0.9.0 does not decrement
/// its tracked transaction depth when `ROLLBACK` fails and would otherwise poison the writer pool
/// with `InvalidSavePointStatement`.
async fn convert_rows_to_rowid(pool: &SqlitePool) -> Result<bool, sqlx::Error> {
    convert_rows_to_rowid_with(pool, |tx| Box::pin(convert_rows_to_rowid_tx(tx))).await
}

async fn convert_rows_to_rowid_with<F>(pool: &SqlitePool, work: F) -> Result<bool, sqlx::Error>
where
    F: for<'c> FnOnce(
        &'c mut sqlx::SqliteConnection,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<bool, sqlx::Error>> + Send + 'c>,
    >,
{
    use sqlx::Connection as _;

    if !rows_is_without_rowid(pool).await? {
        return Ok(false);
    }
    let mut conn = pool.acquire().await?;
    let result: Result<bool, sqlx::Error> = async {
        let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
        match work(&mut tx).await {
            Ok(true) => {
                tx.commit().await?;
                Ok(true)
            }
            Ok(false) => {
                tx.rollback().await?;
                Ok(false)
            }
            Err(err) => {
                let _ = tx.rollback().await;
                Err(err)
            }
        }
    }
    .await;
    if result.is_err() {
        conn.close_on_drop();
    }
    result
}

async fn migrate_file(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(pool)
        .await?;
    if version != SCHEMA_VERSION {
        // Versions 1 through 6 upgrade in place. Keep existing rows and convert `rows` from
        // `WITHOUT ROWID` to a standard `ROWID` table so the six secondary indexes store 8-byte
        // rowids instead of duplicating the composite text key and cramming large JSON bodies
        // into the primary key B-tree. Conversion is best-effort because copying `rows` temporarily
        // requires extra disk space; a nearly full device or busy lock must keep legacy access
        // working, and later opens retry based on the actual table schema.
        if !matches!(version, 1..=6) {
            pool.execute(
                "DROP TABLE IF EXISTS history_ranges; DROP TABLE IF EXISTS rows; DROP TABLE IF EXISTS threads;
             DROP TABLE IF EXISTS messages; DROP TABLE IF EXISTS thread_views;
             DROP TABLE IF EXISTS thread_task_links; DROP TABLE IF EXISTS thread_outlines;",
            )
            .await?;
        } else {
            let _ = convert_rows_to_rowid(pool).await;
        }
        pool.execute(SCHEMA).await?;
        // 7: history stored before Conn's names is not fetched again, so it is renamed here. A full
        // device still opens with the rows as they are, and the file keeps its version, so the
        // next open renames them.
        if sqlx::query(sqlx::AssertSqlSafe(
            conn_contract::stored_names::rename_sql("rows", "body"),
        ))
        .execute(pool)
        .await
        .is_ok()
        {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "PRAGMA user_version = {SCHEMA_VERSION}"
            )))
            .execute(pool)
            .await?;
        }
        let _ = incremental_vacuum(pool).await;
    } else if convert_rows_to_rowid(pool).await.unwrap_or(false) {
        // Retry a deferred `ROWID` conversion based on the actual schema, not `user_version`.
        let _ = incremental_vacuum(pool).await;
    }
    // Every version keeps the outbox: an older file gains it here, untouched rows and all.
    pool.execute(crate::outbox::SCHEMA).await?;
    // Switching an existing database from `auto_vacuum = NONE` to `INCREMENTAL` only takes
    // effect after a one-time `VACUUM`; brand-new files are already in mode 2 (`INCREMENTAL`).
    // Best-effort: a nearly full device or busy lock must never prevent the cache from opening.
    if let Ok(auto_vacuum) = sqlx::query_scalar::<_, i64>("PRAGMA auto_vacuum")
        .fetch_one(pool)
        .await
        && auto_vacuum != 2
    {
        let _ = pool
            .execute("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")
            .await;
    }
    Ok(())
}

/// One pass of `auto_vacuum = INCREMENTAL`: reclaims the free pages, at most
/// [`INCREMENTAL_VACUUM_PAGES`]. True when free pages remain that another pass can reclaim.
pub(crate) async fn incremental_vacuum(pool: &SqlitePool) -> Result<bool, sqlx::Error> {
    let free = freelist_count(pool).await?;
    // `incremental_vacuum(0)` would empty the whole freelist in one pass.
    if free <= 0 {
        return Ok(false);
    }
    let pages = free.min(INCREMENTAL_VACUUM_PAGES);
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "PRAGMA incremental_vacuum({pages})"
    )))
    .execute(pool)
    .await?;
    // A file whose switch to `INCREMENTAL` failed frees nothing: no pass after this one.
    let left = freelist_count(pool).await?;
    Ok(left > 0 && left < free)
}

async fn freelist_count(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(pool)
        .await
}

/// Opens an existing database of this schema to read, without creating or migrating it. True
/// when it has range tracking. Older files use [`CONTROL_ROWS_SCAN`].
pub(crate) async fn open_existing(path: &Path) -> Result<(SqlitePool, bool), sqlx::Error> {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(false)
                .busy_timeout(std::time::Duration::from_secs(1)),
        )
        .await?;
    let version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&pool)
        .await?;
    // Versions 1 and 2 have a single continuous tail; 3+ track ranges and partial indexes.
    if !(1..=SCHEMA_VERSION).contains(&version) {
        pool.close().await;
        return Err(sqlx::Error::RowNotFound);
    }
    Ok((pool, version >= 3))
}

pub(crate) async fn read_index(
    pool: &SqlitePool,
    env: &str,
) -> Result<HashMap<String, ThreadIndex>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT thread, cursor, older, record, opened_at, active_at,
           (SELECT MIN(ord) FROM rows r WHERE r.env = t.env AND r.thread = t.thread AND r.ord IS NOT NULL
            AND r.ord > COALESCE((SELECT MAX(hi) FROM history_ranges h WHERE h.env = t.env AND h.thread = t.thread), -1e300))
         FROM threads t WHERE env = ?",
    )
    .bind(env)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let record: Option<String> = row.get(3);
            (
                row.get(0),
                ThreadIndex {
                    cursor: row.get(1),
                    older: row.get(2),
                    record: record.and_then(|text| serde_json::from_str(&text).ok()),
                    opened_at: row.get(4),
                    active_at: row.get(5),
                    floor: row.get(6),
                },
            )
        })
        .collect())
}

/// A page is adjacent only to the edge used to request it. Intersecting
/// spans coalesce. A direct seek must never bridge unseen rows to the tail.
async fn merge_span(
    tx: &mut sqlx::SqliteConnection,
    env: &str,
    thread: &str,
    mut span: Span,
) -> Result<Option<Option<String>>, sqlx::Error> {
    let tail: Option<f64> = sqlx::query_scalar(
        "SELECT MIN(ord) FROM rows WHERE env = ?1 AND thread = ?2 AND ord IS NOT NULL
         AND ord > COALESCE((SELECT MAX(hi) FROM history_ranges WHERE env = ?1 AND thread = ?2), -1e300)"
    ).bind(env).bind(thread).fetch_one(&mut *tx).await?;
    if tail.is_some_and(|floor| span.lo >= floor) {
        return Ok(None);
    }
    let overlapping = sqlx::query(
        "DELETE FROM history_ranges WHERE env = ? AND thread = ? AND lo <= ? AND hi >= ?
         RETURNING lo, hi, older",
    )
    .bind(env)
    .bind(thread)
    .bind(span.hi)
    .bind(span.lo)
    .fetch_all(&mut *tx)
    .await?;
    for old in overlapping {
        if old.get::<f64, _>(0) <= span.lo {
            span.lo = old.get(0);
            span.older = old.get(2);
        }
        span.hi = span.hi.max(old.get(1));
    }
    if tail.is_some_and(|floor| span.hi >= floor) {
        return Ok(Some(span.older));
    }
    sqlx::query("INSERT INTO history_ranges(env, thread, lo, hi, older) VALUES (?, ?, ?, ?, ?)")
        .bind(env)
        .bind(thread)
        .bind(span.lo)
        .bind(span.hi)
        .bind(span.older)
        .execute(tx)
        .await?;
    Ok(None)
}

/// How deep the device's continuous copy of a thread reaches: the turns it holds, counted from
/// the newest row down, and what the server pages next.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Depth {
    /// Turn starts in the continuous tail, up to the number asked for.
    pub turns: usize,
    /// The server's cursor for the rows before the tail; `None` when the thread starts there.
    pub older: Option<String>,
    /// The lowest place in the tail, where the next older page attaches.
    pub floor: Option<f64>,
}

/// Whether a stored timeline item starts a turn: a prompt from the user or from the parent
/// that delegated it, never a steer, an activity or an assistant update (the server's
/// `isThreadHistoryTurnStart`).
fn starts_turn(kind: Option<&str>, intent: Option<&str>) -> bool {
    kind == Some("user_message") && matches!(intent, Some("turn_start" | "queued_turn"))
}

/// Counts the turns in the tail the stream keeps current (rows above every disconnected
/// history range), newest first in small index-ordered chunks, stopping at `want`. Reads no
/// row bodies beyond two JSON fields and never scans past the turns it needs.
pub(crate) async fn depth(
    pool: &SqlitePool,
    env: &str,
    thread: &str,
    want: usize,
) -> Result<Option<Depth>, sqlx::Error> {
    const CHUNK: i64 = 256;
    let head = sqlx::query(
        "SELECT older, (SELECT MAX(hi) FROM history_ranges WHERE env = ?1 AND thread = ?2)
         FROM threads WHERE env = ?1 AND thread = ?2 AND cursor IS NOT NULL",
    )
    .bind(env)
    .bind(thread)
    .fetch_optional(pool)
    .await?;
    let Some(head) = head else {
        return Ok(None);
    };
    let older: Option<String> = head.get(0);
    let ranges: Option<f64> = head.get(1);
    let bottom = ranges.unwrap_or(f64::MIN);
    let mut turns = 0;
    let mut floor = None;
    let mut below = f64::MAX;
    loop {
        let found = sqlx::query(
            "SELECT ord,
               CASE kind WHEN 'visible' THEN json_extract(body, '$.item.type')
                 ELSE json_extract(body, '$.type') END,
               CASE kind WHEN 'visible' THEN json_extract(body, '$.item.inputIntent')
                 ELSE json_extract(body, '$.inputIntent') END
             FROM rows WHERE env = ? AND thread = ? AND ord IS NOT NULL AND ord < ? AND ord > ?
             ORDER BY ord DESC LIMIT ?",
        )
        .bind(env)
        .bind(thread)
        .bind(below)
        .bind(bottom)
        .bind(CHUNK)
        .fetch_all(pool)
        .await?;
        let complete = found.len() < usize::try_from(CHUNK).unwrap_or(usize::MAX);
        for row in &found {
            let ord: f64 = row.get(0);
            floor = Some(ord);
            below = ord;
            let kind: Option<String> = row.get(1);
            let intent: Option<String> = row.get(2);
            if starts_turn(kind.as_deref(), intent.as_deref()) {
                turns += 1;
                if turns >= want {
                    return Ok(Some(Depth {
                        turns,
                        older,
                        floor,
                    }));
                }
            }
        }
        if complete {
            break;
        }
    }
    // A tail that stops at a disconnected range has not reached the thread's start: page on
    // from the tail's own cursor only, never across the range.
    Ok(Some(Depth {
        turns,
        older,
        floor,
    }))
}

/// Commits an older page beneath the tail when the tail still ends at `older`: a reply that
/// a fresh window, a reader's page or a reset overtook is dropped, and the caller measures
/// again. Returns whether the rows were written.
pub(crate) async fn extend(
    pool: &SqlitePool,
    env: &str,
    thread: &str,
    older: &str,
    write: ThreadWrite,
) -> Result<bool, sqlx::Error> {
    let current: Option<Option<String>> =
        sqlx::query_scalar("SELECT older FROM threads WHERE env = ? AND thread = ?")
            .bind(env)
            .bind(thread)
            .fetch_optional(pool)
            .await?;
    if current.flatten().as_deref() != Some(older) {
        return Ok(false);
    }
    commit(pool, env, HashMap::from([(thread.to_owned(), write)])).await?;
    Ok(true)
}

/// Commits a batch in one transaction. Returns each thread's committed sequence.
pub(crate) async fn commit(
    pool: &SqlitePool,
    env: &str,
    batch: HashMap<String, ThreadWrite>,
) -> Result<Vec<(String, i64)>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let mut committed = vec![];
    for (thread, mut write) in batch {
        if write.forget || write.reset {
            sqlx::query("DELETE FROM history_ranges WHERE env = ? AND thread = ?")
                .bind(env)
                .bind(&thread)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM rows WHERE env = ? AND thread = ?")
                .bind(env)
                .bind(&thread)
                .execute(&mut *tx)
                .await?;
        }
        if write.forget {
            sqlx::query("DELETE FROM threads WHERE env = ? AND thread = ?")
                .bind(env)
                .bind(&thread)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM attachment_images WHERE environment = ? AND thread = ?")
                .bind(env)
                .bind(&thread)
                .execute(&mut *tx)
                .await?;
            continue;
        }
        for mut span in write.spans {
            let rows = std::mem::take(&mut span.rows);
            if let Some(cursor) = merge_span(&mut tx, env, &thread, span).await? {
                write.older = Some(cursor);
            }
            // The HTTP snapshot may predate an edit already on the device.
            // Live rows in this same transaction also win, below.
            for row in rows {
                sqlx::query("INSERT OR IGNORE INTO rows (env,thread,kind,id,ord,run,live,body) VALUES (?,?,?,?,?,?,?,?)")
                    .bind(env).bind(&thread).bind(row.kind).bind(row.id).bind(row.ord)
                    .bind(row.run).bind(row.live).bind(row.body.to_string()).execute(&mut *tx).await?;
            }
        }
        let seq = write.seq.unwrap_or(0);
        for ((kind, id), row) in &write.rows {
            match row {
                Some(row) => {
                    sqlx::query(
                        "INSERT INTO rows (env, thread, kind, id, ord, run, live, seq, body)
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                         ON CONFLICT (env, thread, kind, id) DO UPDATE SET
                           ord = excluded.ord,
                           run = excluded.run,
                           live = excluded.live,
                           seq = excluded.seq,
                           body = excluded.body",
                    )
                    .bind(env)
                    .bind(&thread)
                    .bind(kind)
                    .bind(id)
                    .bind(row.ord)
                    .bind(&row.run)
                    .bind(row.live)
                    .bind(seq)
                    .bind(row.body.to_string())
                    .execute(&mut *tx)
                    .await?;
                }
                None => {
                    sqlx::query(
                        "DELETE FROM rows WHERE env = ? AND thread = ? AND kind = ? AND id = ?",
                    )
                    .bind(env)
                    .bind(&thread)
                    .bind(kind)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        for (id, row) in write.edits {
            sqlx::query("UPDATE rows SET body=?, live=?, seq=? WHERE env=? AND thread=? AND kind='turnItems' AND id=?")
                .bind(row.body.to_string()).bind(row.live).bind(seq).bind(env).bind(&thread).bind(id)
                .execute(&mut *tx).await?;
        }
        // A whole record takes in fields that came with it; fields alone patch a stored record.
        let (record, fields) = match (write.record, write.record_fields) {
            (Some(mut record), Some(fields)) => {
                json_merge(&mut record, fields);
                (Some(record), None)
            }
            other => other,
        };
        // One statement for the thread's line; a fresh window sets the sequence, changes only
        // move it forward.
        sqlx::query(
            "INSERT INTO threads (env, thread, cursor, older, record, opened_at, active_at)
             VALUES (?1, ?2, ?3, ?4, ?5, COALESCE(?6, 0), COALESCE(?7, 0))
             ON CONFLICT (env, thread) DO UPDATE SET
               record = CASE WHEN ?5 IS NOT NULL THEN ?5
                 WHEN ?8 IS NOT NULL AND record IS NOT NULL THEN json_patch(record, ?8)
                 ELSE record END,
               active_at = CASE WHEN ?5 IS NOT NULL THEN MAX(active_at, ?7) ELSE active_at END,
               older = CASE WHEN ?9 THEN ?4 ELSE older END,
               opened_at = COALESCE(?6, opened_at),
               cursor = CASE WHEN ?3 IS NULL THEN cursor WHEN ?10 THEN ?3
                 ELSE MAX(COALESCE(cursor, 0), ?3) END",
        )
        .bind(env)
        .bind(&thread)
        .bind(write.seq)
        .bind(write.older.clone().flatten())
        .bind(record.as_ref().map(Value::to_string))
        .bind(write.opened_at)
        .bind(record.as_ref().map(ms_of))
        .bind(fields.as_ref().map(Value::to_string))
        .bind(write.older.is_some())
        .bind(write.reset)
        .execute(&mut *tx)
        .await?;
        if let Some(seq) = write.seq {
            committed.push((thread, seq));
        }
    }
    tx.commit().await?;
    Ok(committed)
}

/// The control rows a window needs, found through small indexes (the key, `rows_control_run`,
/// `rows_control_live`) so the thread's timeline rows and their bodies are never scanned.
/// Binds: env, thread, the kinds loaded whole, the runs in scope, the message ids in view.
const CONTROL_ROWS: &str = "
WITH wanted(kind, id) AS (
  SELECT kind, id FROM rows WHERE env = ?1 AND thread = ?2
    AND kind IN (SELECT value FROM json_each(?3))
  UNION SELECT kind, id FROM rows INDEXED BY rows_control_live
    WHERE env = ?1 AND thread = ?2 AND ord IS NULL AND live = 1
  UNION SELECT kind, id FROM rows INDEXED BY rows_control_run
    WHERE env = ?1 AND thread = ?2 AND ord IS NULL AND kind <> 'messages'
      AND run IN (SELECT value FROM json_each(?4))
  UNION SELECT 'runs', value FROM json_each(?4)
  -- A single long run can contain messages well outside this page.
  UNION SELECT 'messages', value FROM json_each(?5)
  -- A queued run has no row yet: its prompt and files live in its message.
  UNION SELECT 'messages', json_extract(body, '$.userMessageId') FROM rows INDEXED BY rows_control_live
    WHERE env = ?1 AND thread = ?2 AND ord IS NULL AND live = 1 AND kind = 'runs')
SELECT r.kind, r.id, r.ord, r.run, r.live, r.body FROM wanted w CROSS JOIN rows r
WHERE r.env = ?1 AND r.thread = ?2 AND r.kind = w.kind AND r.id = w.id AND r.ord IS NULL";

/// [`CONTROL_ROWS`] without its indexes: a scan of the thread, for a version 1 file read
/// without upgrading it.
pub(crate) const CONTROL_ROWS_SCAN: &str = "
SELECT kind, id, ord, run, live, body FROM rows
WHERE env = ?1 AND thread = ?2 AND ord IS NULL AND (
  kind IN (SELECT value FROM json_each(?3)) OR live = 1
  OR (kind <> 'messages' AND run IN (SELECT value FROM json_each(?4)))
  OR (kind = 'runs' AND id IN (SELECT value FROM json_each(?4)))
  OR (kind = 'messages' AND id IN (SELECT value FROM json_each(?5)))
  OR (kind = 'messages' AND id IN (SELECT json_extract(body, '$.userMessageId')
      FROM rows WHERE env = ?1 AND thread = ?2 AND kind = 'runs' AND live = 1)))";

/// The newest window of a thread's stored rows older than `before` (all when `None`), and the
/// control rows in scope or still live.
pub(crate) async fn read_window(
    pool: &SqlitePool,
    env: &str,
    thread: &str,
    before: Option<f64>,
    indexed: bool,
) -> Result<Option<Window>, sqlx::Error> {
    read_page(
        pool,
        env,
        thread,
        &before.map_or(Read::Open, Read::Before),
        indexed,
    )
    .await
}

pub(crate) async fn read_page(
    pool: &SqlitePool,
    env: &str,
    thread: &str,
    read: &Read,
    indexed: bool,
) -> Result<Option<Window>, sqlx::Error> {
    let head =
        sqlx::query("SELECT record, older, cursor FROM threads WHERE env = ? AND thread = ?")
            .bind(env)
            .bind(thread)
            .fetch_optional(pool)
            .await?;
    let Some(head) = head else {
        return Ok(None);
    };
    let record: Option<String> = head.get(0);
    let Some(record) = record.and_then(|text| serde_json::from_str::<Value>(&text).ok()) else {
        return Ok(None);
    };
    let boundary = match read {
        Read::Open | Read::Latest | Read::TurnsBefore(_) => None,
        Read::Before(ord) => Some(*ord),
        Read::Older(id) | Read::Newer(id) | Read::Around(id) => {
            let ord = sqlx::query_scalar::<_, f64>(
                "SELECT ord FROM rows WHERE env = ?1 AND thread = ?2 AND kind = 'turnItems' AND id = ?3
                 UNION ALL SELECT ord FROM rows WHERE env = ?1 AND thread = ?2 AND kind = 'visible'
                    AND json_extract(body, '$.item.id') = ?3 LIMIT 1"
            ).bind(env).bind(thread).bind(id).fetch_optional(pool).await?;
            if ord.is_none() {
                return Ok(None);
            }
            ord
        }
    };
    let mut older = head.get(1);
    let mut lo = f64::MIN;
    let mut hi = f64::MAX;
    if indexed {
        let span = sqlx::query(
            "SELECT lo,hi,older FROM history_ranges WHERE env = ? AND thread = ? AND lo <= ?
             ORDER BY lo DESC LIMIT 1",
        )
        .bind(env)
        .bind(thread)
        .bind(boundary.unwrap_or(f64::MAX))
        .fetch_optional(pool)
        .await?;
        if let Some(span) = span {
            let end: f64 = span.get(1);
            if boundary.is_some_and(|ord| ord <= end) {
                lo = span.get(0);
                hi = end;
                older = span.get(2);
            } else {
                lo = end.next_up();
            }
        }
    }
    let pivot = boundary.unwrap_or(f64::MAX);
    let around = matches!(read, Read::Around(_));
    let forward = matches!(read, Read::Newer(_));
    let mut timeline = vec![];
    let mut more_local = forward;
    let mut newer = hi < f64::MAX;
    for ascending in [false, true] {
        if !around && ascending != forward {
            continue;
        }
        let query = if ascending {
            "SELECT kind,id,ord,run,live,body FROM rows WHERE env=? AND thread=? AND ord > ? AND ord <= ?
             ORDER BY ord ASC LIMIT ?"
        } else {
            "SELECT kind,id,ord,run,live,body FROM rows WHERE env=? AND thread=? AND ord < ? AND ord >= ?
             ORDER BY ord DESC LIMIT ?"
        };
        let limit = if around { MAX_ROWS / 2 } else { MAX_ROWS };
        let edge = if around && !ascending {
            pivot.next_up()
        } else {
            pivot
        };
        let found = sqlx::query(query)
            .bind(env)
            .bind(thread)
            .bind(edge)
            .bind(if ascending { hi } else { lo })
            .bind((limit + 1) as i64)
            .fetch_all(pool)
            .await?;
        let rows: Vec<_> = found.iter().filter_map(stored_row).collect();
        let take = rows::window_len(&rows, MIN_ROWS, MIN_TURNS, limit, MAX_BYTES);
        if ascending {
            newer |= rows.len() > take;
        } else {
            more_local = rows.len() > take;
        }
        timeline.extend(rows.into_iter().take(take).map(|(row, _)| row));
        if !ascending {
            timeline.reverse();
        }
    }

    let control = read_controls(pool, env, thread, read, indexed, &timeline).await?;
    Ok(Some(Window {
        record,
        timeline,
        control,
        more_local,
        older,
        newer,
        boundary,
        latest: matches!(read, Read::Open | Read::Latest),
        incomplete: false,
        request: 0,
        cursor: head.get(2),
        page: None,
        store: None,
        turn_page: None,
    }))
}

/// Read just the control records needed by these rows. An HTTP page
/// that overlaps the device's timeline needs the same cached metadata.
pub(crate) async fn read_controls(
    pool: &SqlitePool,
    env: &str,
    thread: &str,
    read: &Read,
    indexed: bool,
    timeline: &[Row],
) -> Result<Vec<Row>, sqlx::Error> {
    let mut runs: Vec<String> = timeline
        .iter()
        .filter(|row| row.kind == rows::OWN)
        .filter_map(|row| row.run.clone())
        .collect();
    runs.sort();
    runs.dedup();
    let mut message_ids: Vec<_> = timeline
        .iter()
        .filter_map(|row| row.body["messageId"].as_str().map(str::to_owned))
        .collect();
    // Legacy delegated notifications carry a receipt. The full result is
    // keyed by the original turn-item id or by the run's user message.
    let mut receipts = Vec::new();
    for row in timeline {
        if row.body["source"]["kind"] == "delegated_task"
            && row.body["detail"]
                .as_str()
                .is_none_or(|text| text.trim().is_empty())
        {
            if let Some(id) = row.id.strip_prefix("turn-item:") {
                message_ids.push(id.to_owned());
            }
            if let Some(run) = &row.run {
                receipts.push(run);
            }
        }
    }
    if !receipts.is_empty() {
        let wakes = sqlx::query_scalar::<_, String>(
            "SELECT json_extract(body, '$.userMessageId') FROM rows
             WHERE env = ? AND thread = ? AND kind = 'runs'
             AND id IN (SELECT value FROM json_each(?))",
        )
        .bind(env)
        .bind(thread)
        .bind(serde_json::to_string(&receipts).unwrap_or_default())
        .fetch_all(pool)
        .await?;
        message_ids.extend(wakes);
    }
    let cohort = serde_json::to_string(&runs).unwrap_or_default();
    let control = if matches!(read, Read::Open) {
        let attempts: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM rows WHERE env = ? AND thread = ? AND kind = 'attempts'
             AND run IN (SELECT value FROM json_each(?))",
        )
        .bind(env)
        .bind(thread)
        .bind(&cohort)
        .fetch_all(pool)
        .await?;
        let mut scope = runs;
        scope.extend(attempts);
        let always = serde_json::to_string(&rows::ALWAYS).unwrap_or_default();
        sqlx::query(if indexed {
            CONTROL_ROWS
        } else {
            CONTROL_ROWS_SCAN
        })
        .bind(env)
        .bind(thread)
        .bind(always)
        .bind(serde_json::to_string(&scope).unwrap_or_default())
        .bind(serde_json::to_string(&message_ids).unwrap_or_default())
        .fetch_all(pool)
        .await?
    } else {
        // Follow only this page's dependencies. In particular, a long run
        // does not pull every message in the run into every page. Force
        // the run index to avoid walking all checkpoints by kind.
        sqlx::query(
            "SELECT kind, id, ord, run, live, body FROM rows INDEXED BY rows_by_run
             WHERE env = ?1 AND thread = ?2 AND kind IN ('checkpoints', 'subagents')
               AND run IN (SELECT value FROM json_each(?3))
             UNION ALL SELECT kind, id, ord, run, live, body FROM rows
             WHERE env = ?1 AND thread = ?2 AND kind = 'runs' AND id IN (SELECT value FROM json_each(?3))
             UNION ALL SELECT kind, id, ord, run, live, body FROM rows
             WHERE env = ?1 AND thread = ?2 AND kind = 'messages' AND id IN (SELECT value FROM json_each(?4))",
        )
        .bind(env)
        .bind(thread)
        .bind(&cohort)
        .bind(serde_json::to_string(&message_ids).unwrap_or_default())
        .fetch_all(pool)
        .await?
    };
    Ok(control
        .iter()
        .filter_map(stored_row)
        .map(|(row, _)| row)
        .collect())
}

fn stored_row(row: &sqlx::sqlite::SqliteRow) -> Option<(Row, usize)> {
    let body: String = row.get(5);
    let size = body.len();
    Some((
        Row {
            kind: row.get(0),
            id: row.get(1),
            ord: row.get(2),
            run: row.get(3),
            live: row.get(4),
            body: serde_json::from_str(&body).ok()?,
        },
        size,
    ))
}

/// The thread list saved for `env`, as `LinkedShellSnapshot` JSON.
/// A subagent of one of this device's threads that runs on another machine and is still at work
/// (pending, running or waiting), from the stored `subagents` rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteChildWork {
    /// The thread that delegated it, on this row's environment.
    pub parent_thread_id: String,
    /// The environment it runs in, as the parent's server named it.
    pub environment_id: String,
    /// Its thread there.
    pub thread_id: String,
}

/// Live subagent records stored for `env`, excluding runs that were rolled back.
/// Uses `rows_control_live` so startup seeds only currently live subagents without loading
/// transcripts.
pub(crate) async fn read_live_subagents(
    pool: &SqlitePool,
    env: &str,
) -> Result<HashMap<String, HashMap<String, conn_state::SubagentRecord>>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT s.thread, s.body
         FROM rows AS s INDEXED BY rows_control_live
         WHERE s.env = ?
           AND s.ord IS NULL
           AND s.live = 1
           AND s.kind = 'subagents'
           AND NOT EXISTS (
             SELECT 1 FROM rows r
             WHERE r.env = s.env
               AND r.thread = s.thread
               AND r.kind = 'runs'
               AND r.id = s.run
               AND json_extract(r.body, '$.status') = 'rolled_back'
           )",
    )
    .bind(env)
    .fetch_all(pool)
    .await?;
    let mut out: HashMap<String, HashMap<String, conn_state::SubagentRecord>> = HashMap::new();
    for row in rows {
        let thread: String = row.get(0);
        let body: String = row.get(1);
        let Ok(subagent) = serde_json::from_str::<conn_contract::OrchestrationV2Subagent>(&body)
        else {
            continue;
        };
        let record = conn_state::SubagentRecord::from_subagent(&subagent);
        if record.live() {
            out.entry(thread)
                .or_default()
                .insert(record.id.clone(), record);
        }
    }
    Ok(out)
}

/// The remote subagents still at work that the device holds, for every environment it stored
/// threads of: a parent whose own machine sleeps (its engine stopped) still counts. The rows
/// persist, so this answers across a relaunch and while the child's machine is not connected.
pub(crate) async fn active_remote_children(
    pool: &SqlitePool,
) -> Result<Vec<RemoteChildWork>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT thread,
                json_extract(body, '$.remoteChild.environmentId'),
                json_extract(body, '$.remoteChild.threadId')
         FROM rows
         WHERE kind = 'subagents'
           AND json_extract(body, '$.status') IN ('pending', 'running', 'waiting')
           AND json_extract(body, '$.remoteChild.environmentId') IS NOT NULL
           AND json_extract(body, '$.remoteChild.threadId') IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| RemoteChildWork {
            parent_thread_id: row.get(0),
            environment_id: row.get(1),
            thread_id: row.get(2),
        })
        .collect())
}

pub(crate) async fn read_shell(
    pool: &SqlitePool,
    env: &str,
) -> Result<Option<Vec<u8>>, sqlx::Error> {
    sqlx::query_scalar("SELECT body FROM shells WHERE env = ?")
        .bind(env)
        .fetch_optional(pool)
        .await
}

pub(crate) async fn write_shell(
    pool: &SqlitePool,
    env: &str,
    body: &[u8],
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT OR REPLACE INTO shells (env, body) VALUES (?, ?)")
        .bind(env)
        .bind(body)
        .execute(pool)
        .await
        .map(|_| ())
}

pub(crate) async fn image(
    pool: &SqlitePool,
    env: &str,
    thread: &str,
    version: &str,
) -> Result<Option<Vec<u8>>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT bytes FROM attachment_images WHERE environment=? AND thread=? AND version=?",
    )
    .bind(env)
    .bind(thread)
    .bind(version)
    .fetch_optional(pool)
    .await
}

pub(crate) async fn save_image(
    pool: &SqlitePool,
    env: &str,
    thread: &str,
    version: &str,
    bytes: &[u8],
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("INSERT OR REPLACE INTO attachment_images(environment,thread,version,bytes) VALUES(?,?,?,?)")
        .bind(env).bind(thread).bind(version).bind(bytes).execute(&mut *tx).await?;
    let evicted = sqlx::query("DELETE FROM attachment_images WHERE position IN (SELECT position FROM (
        SELECT position, SUM(length(bytes)) OVER (ORDER BY position DESC) AS total FROM attachment_images
        ) WHERE total > 134217728)").execute(&mut *tx).await?.rows_affected();
    tx.commit().await?;
    if evicted > 0 {
        let _ = incremental_vacuum(pool).await;
    }
    Ok(())
}

pub(crate) async fn forget_image(
    pool: &SqlitePool,
    env: &str,
    thread: &str,
    version: &str,
) -> Result<(), sqlx::Error> {
    let removed =
        sqlx::query("DELETE FROM attachment_images WHERE environment=? AND thread=? AND version=?")
            .bind(env)
            .bind(thread)
            .bind(version)
            .execute(pool)
            .await?
            .rows_affected();
    if removed > 0 {
        let _ = incremental_vacuum(pool).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn free_pages(pool: &SqlitePool, rows: i64) {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TABLE IF NOT EXISTS junk (b BLOB);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {rows})
             INSERT INTO junk SELECT zeroblob(3000) FROM n;
             DELETE FROM junk;"
        )))
        .execute(pool)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    }

    /// A pass reclaims what the freelist holds, at most [`INCREMENTAL_VACUUM_PAGES`]; passes
    /// stop once it is empty, or when a file that is not `INCREMENTAL` frees nothing.
    #[tokio::test(flavor = "current_thread")]
    async fn incremental_vacuum_is_sized_from_the_freelist_and_bounded() {
        let pool = open(Path::new(IN_MEMORY))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let count = |pool: SqlitePool| async move {
            freelist_count(&pool)
                .await
                .unwrap_or_else(|e| panic!("{e}"))
        };
        free_pages(&pool, 1500).await;
        let free = count(pool.clone()).await;
        assert!(free > INCREMENTAL_VACUUM_PAGES, "{free} free pages");
        assert!(
            incremental_vacuum(&pool)
                .await
                .unwrap_or_else(|e| panic!("{e}"))
        );
        assert_eq!(
            count(pool.clone()).await,
            free - INCREMENTAL_VACUUM_PAGES,
            "bounded"
        );
        assert!(
            !incremental_vacuum(&pool)
                .await
                .unwrap_or_else(|e| panic!("{e}"))
        );
        assert_eq!(count(pool.clone()).await, 0, "the rest in the next pass");
        assert!(
            !incremental_vacuum(&pool)
                .await
                .unwrap_or_else(|e| panic!("{e}"))
        );

        let none = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().in_memory(true))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        free_pages(&none, 100).await;
        assert!(count(none.clone()).await > 0);
        assert!(
            !incremental_vacuum(&none)
                .await
                .unwrap_or_else(|e| panic!("{e}")),
            "no progress, no next pass"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn active_remote_children_lists_only_live_children_on_other_machines() {
        let pool = open(Path::new(IN_MEMORY))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let insert = |thread: &str, id: &str, body: serde_json::Value| {
            sqlx::query("INSERT INTO rows (env, thread, kind, id, body) VALUES ('agent', ?, 'subagents', ?, ?)")
                .bind(thread.to_owned())
                .bind(id.to_owned())
                .bind(body.to_string())
        };
        let remote =
            |env: &str, thread: &str| serde_json::json!({"environmentId": env, "threadId": thread});
        for (thread, id, body) in [
            (
                "parent-a",
                "s1",
                serde_json::json!({"status": "running", "remoteChild": remote("inst-dlf", "child-1")}),
            ),
            (
                "parent-b",
                "s2",
                serde_json::json!({"status": "waiting", "remoteChild": remote("inst-dlf", "child-2")}),
            ),
            (
                "parent-a",
                "s3",
                serde_json::json!({"status": "completed", "remoteChild": remote("inst-dlf", "child-3")}),
            ),
            ("parent-a", "s4", serde_json::json!({"status": "running"})),
        ] {
            insert(thread, id, body)
                .execute(&pool)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
        }
        let mut found = active_remote_children(&pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        found.sort_by(|a, b| a.thread_id.cmp(&b.thread_id));
        let ids: Vec<(&str, &str, &str)> = found
            .iter()
            .map(|w| {
                (
                    w.parent_thread_id.as_str(),
                    w.environment_id.as_str(),
                    w.thread_id.as_str(),
                )
            })
            .collect();
        assert_eq!(
            ids,
            [
                ("parent-a", "inst-dlf", "child-1"),
                ("parent-b", "inst-dlf", "child-2")
            ]
        );
        // Another environment's rows count too: its engine may be stopped while it sleeps.
        sqlx::query(
            "INSERT INTO rows (env, thread, kind, id, body) VALUES ('sleeping', 'parent-c', 'subagents', 's5', ?)",
        )
        .bind(
            serde_json::json!({"status": "running", "remoteChild": remote("inst-b", "child-5")})
                .to_string(),
        )
        .execute(&pool)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        let all = active_remote_children(&pool).await.unwrap_or_default();
        assert!(all.iter().any(|w| w.thread_id == "child-5"), "{all:?}");
    }

    #[tokio::test]
    async fn active_remote_children_uses_partial_index_and_reader_pool_does_not_block_on_writer() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("threads.sqlite3");
        let writer = open(&path).await.unwrap_or_else(|e| panic!("{e}"));
        let reader = open_read(&path, &writer)
            .await
            .unwrap_or_else(|e| panic!("{e}"));

        let plan_rows = sqlx::query(
            "EXPLAIN QUERY PLAN
             SELECT thread,
                    json_extract(body, '$.remoteChild.environmentId'),
                    json_extract(body, '$.remoteChild.threadId')
             FROM rows
             WHERE kind = 'subagents'
               AND json_extract(body, '$.status') IN ('pending', 'running', 'waiting')
               AND json_extract(body, '$.remoteChild.environmentId') IS NOT NULL
               AND json_extract(body, '$.remoteChild.threadId') IS NOT NULL",
        )
        .fetch_all(&reader)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        let plan = plan_rows
            .iter()
            .map(|row| row.get::<String, _>(3))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plan.contains("rows_remote_subagents"),
            "expected rows_remote_subagents index, got:\n{plan}"
        );

        // Hold an open write transaction on the single writer connection while reading concurrently.
        let mut tx = writer.begin().await.unwrap_or_else(|e| panic!("{e}"));
        sqlx::query("INSERT INTO shells (env, body) VALUES ('e1', X'0102')")
            .execute(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let found = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            active_remote_children(&reader),
        )
        .await
        .unwrap_or_else(|_| panic!("reader pool stalled behind open writer transaction"))
        .unwrap_or_else(|e| panic!("{e}"));
        assert!(found.is_empty());
        tx.rollback().await.unwrap_or_else(|e| panic!("{e}"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rowid_conversion_is_best_effort_on_low_disk_and_retries_from_schema() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("threads.sqlite3");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal)
                    .auto_vacuum(SqliteAutoVacuum::Incremental),
            )
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        pool.execute(SCHEMA_V3_FOR_TEST)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        sqlx::query(
            "INSERT INTO threads (env, thread, cursor, record) VALUES ('env', 't1', 7, '{\"id\":\"t1\"}')",
        )
        .execute(&pool)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        let pad = "a".repeat(3500);
        for i in 0_u32..60 {
            let body = serde_json::json!({
                "id": format!("i{i}"),
                "type": "assistant_message",
                "text": pad,
            })
            .to_string();
            sqlx::query(
                "INSERT INTO rows (env, thread, kind, id, ord, body)
                 VALUES ('env', 't1', 'turnItems', ?, ?, ?)",
            )
            .bind(format!("i{i}"))
            .bind(f64::from(i + 1))
            .bind(body)
            .execute(&pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        }
        sqlx::query("PRAGMA user_version = 3")
            .execute(&pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));

        // Leave enough room for small schema additions (`rows_remote_subagents`, `outbox`) while
        // denying the ~60 extra pages required to duplicate `rows` into `rows_v6`.
        let pages: i64 = sqlx::query_scalar("PRAGMA page_count")
            .fetch_one(&pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "PRAGMA max_page_count = {}",
            pages + 12
        )))
        .execute(&pool)
        .await
        .unwrap_or_else(|e| panic!("{e}"));

        migrate_file(&pool)
            .await
            .unwrap_or_else(|e| panic!("low-disk migration must not fail open: {e}"));
        assert!(
            rows_is_without_rowid(&pool)
                .await
                .unwrap_or_else(|e| panic!("{e}")),
            "rows should remain WITHOUT ROWID when the copy hits SQLITE_FULL"
        );
        let leftover: Option<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'rows_v6'",
        )
        .fetch_optional(&pool)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        assert!(
            leftover.is_none(),
            "failed conversion must roll back temporary rows_v6 table"
        );
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(version, SCHEMA_VERSION, "schema version should advance");
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rows")
            .fetch_one(&pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(count, 60, "legacy rows must stay intact");
        let index = read_index(&pool, "env")
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            index.get("t1").and_then(|t| t.cursor),
            Some(7),
            "legacy thread index must remain readable"
        );
        let window = read_window(&pool, "env", "t1", None, true)
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .unwrap_or_else(|| panic!("expected stored window on legacy table"));
        assert!(
            !window.timeline.is_empty(),
            "legacy window reads must continue working"
        );
        pool.close().await;

        // Reopen with normal page capacity while `user_version` is already 7: conversion retries
        // based on the actual `WITHOUT ROWID` table schema and rebuilds all secondary indexes.
        let reopened = open(&path).await.unwrap_or_else(|e| panic!("{e}"));
        assert!(
            !rows_is_without_rowid(&reopened)
                .await
                .unwrap_or_else(|e| panic!("{e}")),
            "reopen should convert deferred WITHOUT ROWID table based on actual schema"
        );
        let reopened_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rows")
            .fetch_one(&reopened)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(reopened_count, 60, "all rows preserved after retry");
        let indexes: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'index' AND tbl_name = 'rows' AND sql IS NOT NULL",
        )
        .fetch_one(&reopened)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            indexes, 6,
            "all six secondary indexes must be rebuilt after deferred conversion"
        );
        let reopened_window = read_window(&reopened, "env", "t1", None, true)
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .unwrap_or_else(|| panic!("expected stored window after conversion"));
        assert!(
            !reopened_window.timeline.is_empty(),
            "window reads must succeed after conversion"
        );
        reopened.close().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rowid_conversion_recovers_writer_pool_after_sqlite_transaction_rollback() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("rollback-recovery.sqlite3");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal)
                    .auto_vacuum(SqliteAutoVacuum::Incremental),
            )
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        pool.execute(SCHEMA_V3_FOR_TEST)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        pool.execute(
            "INSERT INTO threads (env, thread, cursor, record) VALUES ('env', 't1', 7, '{\"id\":\"t1\"}');
             INSERT INTO rows (env, thread, kind, id, ord, body)
               VALUES ('env', 't1', 'turnItems', 'i1', 1.0, '{\"id\":\"i1\",\"type\":\"assistant_message\",\"text\":\"one\"}'),
                      ('env', 't1', 'turnItems', 'i2', 2.0, '{\"id\":\"i2\",\"type\":\"assistant_message\",\"text\":\"two\"}');
             PRAGMA user_version = 7;",
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));

        // Force SQLite to roll back the entire transaction mid-copy via `RAISE(ROLLBACK, ...)`,
        // mirroring transaction loss on `SQLITE_FULL` where SQLx's explicit `ROLLBACK` fails and
        // leaves its tracked transaction depth at 1.
        let copy_err = convert_rows_to_rowid_with(&pool, |tx| {
            Box::pin(async move {
                sqlx::query("DROP TABLE IF EXISTS rows_v6")
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(
                    "CREATE TABLE rows_v6 (
                       env TEXT NOT NULL, thread TEXT NOT NULL, kind TEXT NOT NULL, id TEXT NOT NULL,
                       ord REAL, run TEXT, live INTEGER NOT NULL DEFAULT 0, seq INTEGER NOT NULL DEFAULT 0,
                       body TEXT NOT NULL,
                       UNIQUE (env, thread, kind, id))",
                )
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "CREATE TEMP TRIGGER fail_rows_v6_with_rollback
                     BEFORE INSERT ON rows_v6
                     BEGIN
                       SELECT RAISE(ROLLBACK, 'simulated transaction rollback');
                     END",
                )
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "INSERT INTO rows_v6 (env, thread, kind, id, ord, run, live, seq, body)
                     SELECT env, thread, kind, id, ord, run, live, seq, body FROM rows",
                )
                .execute(&mut *tx)
                .await?;
                Ok(true)
            })
        })
        .await;
        assert!(
            copy_err.is_err(),
            "RAISE(ROLLBACK) must fail the conversion attempt"
        );

        let write_row = |pool: SqlitePool, id: &'static str, ord: f64| async move {
            let mut tx = pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .unwrap_or_else(|e| {
                    panic!("BEGIN IMMEDIATE must succeed after discarding poisoned connection: {e}")
                });
            sqlx::query(
                "INSERT INTO rows (env, thread, kind, id, ord, body)
                 VALUES ('env', 't1', 'turnItems', ?, ?, ?)",
            )
            .bind(id)
            .bind(ord)
            .bind(format!(
                r#"{{"id":"{id}","type":"assistant_message","text":"{id}"}}"#
            ))
            .execute(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("write after recovery must succeed: {e}"));
            tx.commit()
                .await
                .unwrap_or_else(|e| panic!("commit after recovery must succeed: {e}"));
        };

        write_row(pool.clone(), "i3", 3.0).await;

        // Also cover `COMMIT` and `Ok(false)` `ROLLBACK` failures after SQLite already ended the
        // transaction underneath SQLx.
        let commit_err = convert_rows_to_rowid_with(&pool, |tx| {
            Box::pin(async move {
                sqlx::query("ROLLBACK").execute(&mut *tx).await?;
                Ok(true)
            })
        })
        .await;
        assert!(
            commit_err.is_err(),
            "COMMIT after raw ROLLBACK must fail the conversion attempt"
        );
        write_row(pool.clone(), "i4", 4.0).await;

        let rollback_err = convert_rows_to_rowid_with(&pool, |tx| {
            Box::pin(async move {
                sqlx::query("ROLLBACK").execute(&mut *tx).await?;
                Ok(false)
            })
        })
        .await;
        assert!(
            rollback_err.is_err(),
            "Ok(false) ROLLBACK after raw ROLLBACK must fail the conversion attempt"
        );
        write_row(pool.clone(), "i5", 5.0).await;

        assert!(
            rows_is_without_rowid(&pool)
                .await
                .unwrap_or_else(|e| panic!("{e}")),
            "rows should stay WITHOUT ROWID after failed conversions"
        );
        let leftover: Option<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'rows_v6'",
        )
        .fetch_optional(&pool)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        assert!(leftover.is_none(), "temporary rows_v6 must not remain");
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rows")
            .fetch_one(&pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(count, 5, "legacy and newly committed rows must be retained");
        pool.close().await;

        // Reopening still retries the v6 conversion from actual schema and keeps all 5 rows.
        let reopened = open(&path).await.unwrap_or_else(|e| panic!("{e}"));
        assert!(
            !rows_is_without_rowid(&reopened)
                .await
                .unwrap_or_else(|e| panic!("{e}")),
            "reopen should convert deferred WITHOUT ROWID table after earlier rollback loss"
        );
        let reopened_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rows")
            .fetch_one(&reopened)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(reopened_count, 5, "all 5 rows preserved after reopen retry");
        let indexes: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'index' AND tbl_name = 'rows' AND sql IS NOT NULL",
        )
        .fetch_one(&reopened)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(indexes, 6, "all six secondary indexes rebuilt on retry");
        reopened.close().await;
    }

    /// History is not fetched again, so rows stored before version 7 are renamed in place.
    #[tokio::test]
    async fn a_file_from_before_version_7_has_its_rows_renamed() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().in_memory(true))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        pool.execute(SCHEMA).await.unwrap_or_else(|e| panic!("{e}"));
        pool.execute(
            r#"INSERT INTO rows (env, thread, kind, id, ord, body) VALUES
                 ('env', 't1', 'turnItems', 'i1', 1.0,
                  '{"text":"[a](t3-context://v1/thread/thread_a)","output":{"t3McpApp":{}}}'),
                 ('env', 't1', 'turnItems', 'i2', 2.0, '{"text":"t3McpApp stays"}');
               PRAGMA user_version = 6;"#,
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        migrate_file(&pool).await.unwrap_or_else(|e| panic!("{e}"));
        let bodies: Vec<String> = sqlx::query_scalar("SELECT body FROM rows ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            bodies,
            [
                r#"{"text":"[a](conn-context://v1/thread/thread_a)","output":{"connMcpApp":{}}}"#,
                r#"{"text":"t3McpApp stays"}"#,
            ]
        );
    }

    /// The rename of a long history can fail on a full device while a small write still fits. The
    /// file must open and keep its version, so the next open with space renames it.
    #[tokio::test]
    async fn a_rename_that_failed_on_a_full_device_is_done_at_the_next_open() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("threads.sqlite3");
        let open = || async {
            SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(
                    SqliteConnectOptions::new()
                        .filename(&path)
                        .create_if_missing(true)
                        .auto_vacuum(SqliteAutoVacuum::Incremental),
                )
                .await
                .unwrap_or_else(|e| panic!("{e}"))
        };
        let state = |pool: SqlitePool| async move {
            let version: i64 = sqlx::query_scalar("PRAGMA user_version")
                .fetch_one(&pool)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            let former: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM rows WHERE instr(body, 't3-context://') > 0",
            )
            .fetch_one(&pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
            (version, former)
        };
        let pool = open().await;
        pool.execute(SCHEMA).await.unwrap_or_else(|e| panic!("{e}"));
        pool.execute(crate::outbox::SCHEMA)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        // One row fills a page, so each renamed row needs a page more.
        let link = "[a](t3-context://v1/thread/thread_a) ".repeat(105);
        for i in 0_u32..60 {
            sqlx::query(
                "INSERT INTO rows (env, thread, kind, id, ord, body)
                 VALUES ('env', 't1', 'turnItems', ?, ?, ?)",
            )
            .bind(format!("i{i}"))
            .bind(f64::from(i + 1))
            .bind(serde_json::json!({"id": format!("i{i}"), "text": link}).to_string())
            .execute(&pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        }
        pool.execute("PRAGMA user_version = 6")
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let pages: i64 = sqlx::query_scalar("PRAGMA page_count")
            .fetch_one(&pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "PRAGMA max_page_count = {pages}"
        )))
        .execute(&pool)
        .await
        .unwrap_or_else(|e| panic!("{e}"));

        migrate_file(&pool)
            .await
            .unwrap_or_else(|e| panic!("a full device must not keep the cache shut: {e}"));
        assert_eq!(state(pool.clone()).await, (6, 60));
        pool.close().await;

        let pool = open().await;
        migrate_file(&pool).await.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(state(pool.clone()).await, (SCHEMA_VERSION, 0));
        pool.close().await;
    }
}
