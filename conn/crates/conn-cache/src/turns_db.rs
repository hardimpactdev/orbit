//! Client-side turn-blob SQLite cache (`turns.sqlite`, M2.4).
//!
//! Stores immutable settled [`conn_proto::Turn`] records as one `postcard` + transparent
//! `lz4_flex` (> 4 KiB) blob per `(env_id, thread_id, turn_idx)` in a clustered `WITHOUT ROWID`
//! B-tree.
//!
//! Key guarantees:
//! - **Zero writes while streaming:** [`TurnBlobCache::put_settled_turn`] and
//!   [`TurnBlobCache::put_settled_turns`] strictly ignore any `TurnStatus::Running` turn, and live
//!   streaming deltas never touch `turns.sqlite`.
//! - **Isolated outbox:** `turns.sqlite` lives alongside `outbox.sqlite3` with its own WAL pool
//!   (`synchronous = NORMAL`), never contending with `outbox.sqlite3` (`synchronous = FULL`).
//! - **Sub-millisecond cold open:** One reverse clustered range scan (`ORDER BY turn_idx DESC
//!   LIMIT ?`) + zero-JSON `postcard` decode.
//! - **Contiguous `turn_idx` pagination:** Uses `FetchTurns { before_turn_idx, limit }` instead of
//!   opaque sequence cursors, detecting multi-device holes and handling sparse/interrupted turns
//!   deterministically.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use conn_proto::{
    DEFAULT_MAX_DECODED_BYTES, Turn, TurnStatus, decode_frame_with_limit, encode_frame,
};
use sqlx::sqlite::{
    SqliteAutoVacuum, SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::{Executor as _, Row as _, SqlitePool};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS turn_blobs (
  env_id          TEXT NOT NULL,
  thread_id       TEXT NOT NULL,
  turn_idx        INTEGER NOT NULL,
  turn_id         TEXT NOT NULL,
  status          INTEGER NOT NULL,
  created_at_ms   INTEGER NOT NULL,
  completed_at_ms INTEGER,
  blob            BLOB NOT NULL,
  PRIMARY KEY (env_id, thread_id, turn_idx)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS thread_meta (
  env_id           TEXT NOT NULL,
  thread_id        TEXT NOT NULL,
  highest_turn_idx INTEGER,
  lowest_turn_idx  INTEGER,
  total_turns      INTEGER NOT NULL DEFAULT 0,
  has_more_older   INTEGER NOT NULL DEFAULT 0,
  updated_at_ms    INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (env_id, thread_id)
) WITHOUT ROWID;
";

/// 1: turns stored before Conn's names (`conn_contract::stored_names`) are dropped. The server
/// renamed its copies, and the cache fetches them again. A full device keeps them, and the version,
/// for the next open.
const SCHEMA_VERSION: i64 = 1;

async fn prepare(conn: &mut sqlx::SqliteConnection) -> Result<(), sqlx::Error> {
    conn.execute(SCHEMA).await?;
    let version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&mut *conn)
        .await?;
    if version < SCHEMA_VERSION {
        let dropped = conn
            .execute(sqlx::AssertSqlSafe(format!(
                "BEGIN IMMEDIATE; DELETE FROM turn_blobs; DELETE FROM thread_meta;
                 PRAGMA user_version = {SCHEMA_VERSION}; COMMIT;"
            )))
            .await;
        if dropped.is_err() {
            let _ = conn.execute("ROLLBACK").await;
        }
    }
    Ok(())
}

/// Bound WAL size on `turns.sqlite` (4 MiB).
const JOURNAL_SIZE_LIMIT_BYTES: &str = "4194304";
/// Dedicated reader pool size for non-blocking cold opens.
const READER_POOL_SIZE: u32 = 4;

/// Default page size for contiguous `turn_idx` pagination.
pub const DEFAULT_TURN_PAGE_LIMIT: u32 = 20;

/// One server range needed to fill a missing or deeper slice of turns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchTurnsRange {
    pub thread_id: String,
    pub before_turn_idx: Option<u64>,
    pub limit: u32,
}

/// Contiguous slice of decoded [`Turn`] blobs returned by [`TurnBlobCache::read_latest`] or
/// [`TurnBlobCache::read_before`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnCachePage {
    /// Decoded turns in strictly ascending `turn_idx` order.
    pub turns: Vec<Turn>,
    /// Smallest `turn_idx` present in `turns`.
    pub lowest_turn_idx: Option<u64>,
    /// Largest `turn_idx` present in `turns`.
    pub highest_turn_idx: Option<u64>,
    /// Total settled turns known for this thread.
    pub total_turns: u64,
    /// More turns exist locally in `turns.sqlite` strictly below `lowest_turn_idx`.
    pub has_more_local: bool,
    /// More turns may exist on the server strictly below the local floor (or inside a gap).
    pub has_more_remote: bool,
    /// Exclusive `before_turn_idx` cursor for the next upward page, if any.
    pub next_before_turn_idx: Option<u64>,
    /// Populated when a local miss or multi-device gap requires a server `FetchTurns` call.
    pub missing_remote: Option<FetchTurnsRange>,
}

/// Returns the `turns.sqlite` file path alongside `cache_path` (e.g., `turns.sqlite` next to
/// `threads.sqlite3` and `outbox.sqlite3`). Preserves `:memory:` as-is for tests.
#[must_use]
pub fn turns_db_path(cache_path: &Path) -> PathBuf {
    if cache_path == Path::new(crate::db::IN_MEMORY) {
        return PathBuf::from(crate::db::IN_MEMORY);
    }
    if cache_path.file_name().and_then(|n| n.to_str()) == Some("turns.sqlite") {
        return cache_path.to_owned();
    }
    match cache_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join("turns.sqlite"),
        _ => PathBuf::from("turns.sqlite"),
    }
}

fn status_code(status: TurnStatus) -> i64 {
    match status {
        TurnStatus::Running => 0,
        TurnStatus::Completed => 1,
        TurnStatus::Interrupted => 2,
        TurnStatus::Failed => 3,
    }
}

/// Client-side turn-blob SQLite cache (`turns.sqlite`).
#[derive(Clone)]
pub struct TurnBlobCache {
    writer: SqlitePool,
    reader: SqlitePool,
    path: PathBuf,
    write_ops: Arc<AtomicU64>,
}

impl std::fmt::Debug for TurnBlobCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnBlobCache")
            .field("path", &self.path)
            .field("write_ops", &self.write_count())
            .finish_non_exhaustive()
    }
}

impl TurnBlobCache {
    /// Opens (or creates) `turns.sqlite` at `path` with WAL mode and `synchronous = NORMAL`.
    ///
    /// # Errors
    /// Returns the filesystem or SQLite error.
    pub async fn open(path: &Path) -> Result<Self, sqlx::Error> {
        let resolved = turns_db_path(path);
        if resolved == Path::new(crate::db::IN_MEMORY) {
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .min_connections(1)
                .idle_timeout(None)
                .max_lifetime(None)
                .connect_with(
                    SqliteConnectOptions::new()
                        .in_memory(true)
                        .synchronous(SqliteSynchronous::Normal)
                        .auto_vacuum(SqliteAutoVacuum::Incremental),
                )
                .await?;
            pool.execute(SCHEMA).await?;
            return Ok(Self {
                writer: pool.clone(),
                reader: pool,
                path: resolved,
                write_ops: Arc::new(AtomicU64::new(0)),
            });
        }

        if let Some(parent) = resolved.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(sqlx::Error::Io)?;
        }

        let writer_opts = SqliteConnectOptions::new()
            .filename(&resolved)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .auto_vacuum(SqliteAutoVacuum::Incremental)
            .pragma("busy_timeout", "5000")
            .pragma("cache_size", "-8192")
            .pragma("temp_store", "MEMORY")
            .pragma("journal_size_limit", JOURNAL_SIZE_LIMIT_BYTES)
            .pragma("mmap_size", "0");

        // Most phone scopes only use the shell. Do not start a turns worker until
        // a turn page is read or saved. The same worker can serve both directions.
        if cfg!(target_os = "ios") {
            let writer = SqlitePoolOptions::new()
                .max_connections(1)
                .after_connect(|conn, _| Box::pin(prepare(conn)))
                .connect_lazy_with(writer_opts);
            return Ok(Self {
                reader: writer.clone(),
                writer,
                path: resolved,
                write_ops: Arc::new(AtomicU64::new(0)),
            });
        }

        let writer = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(writer_opts)
            .await?;
        prepare(&mut *writer.acquire().await?).await?;

        let reader_opts = SqliteConnectOptions::new()
            .filename(&resolved)
            .read_only(true)
            .pragma("busy_timeout", "5000")
            .pragma("cache_size", "-8192")
            .pragma("temp_store", "MEMORY")
            .pragma("mmap_size", "0");

        let reader = SqlitePoolOptions::new()
            .max_connections(READER_POOL_SIZE)
            .min_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(reader_opts)
            .await?;

        Ok(Self {
            writer,
            reader,
            path: resolved,
            write_ops: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Opens an in-memory `turns.sqlite` instance for tests.
    ///
    /// # Errors
    /// Returns the SQLite error.
    pub async fn open_in_memory() -> Result<Self, sqlx::Error> {
        Self::open(Path::new(crate::db::IN_MEMORY)).await
    }

    /// Path of the underlying `turns.sqlite` file (`:memory:` in tests).
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Cumulative number of SQLite write transactions executed on `turns.sqlite`.
    #[must_use]
    pub fn write_count(&self) -> u64 {
        self.write_ops.load(Ordering::Relaxed)
    }

    /// Resets the in-memory write counter (used by benchmarks and streaming zero-write proofs).
    pub fn reset_write_count(&self) {
        self.write_ops.store(0, Ordering::Relaxed);
    }

    /// Persists one immutable settled [`Turn`] into `turns.sqlite`.
    ///
    /// Returns `Ok(false)` with **zero SQLite writes** if `turn.status == TurnStatus::Running`.
    ///
    /// # Errors
    /// Returns the encoding or SQLite error.
    pub async fn put_settled_turn(
        &self,
        env_id: &str,
        turn: &Turn,
        has_more_older: Option<bool>,
    ) -> Result<bool, sqlx::Error> {
        if turn.status == TurnStatus::Running {
            return Ok(false);
        }
        let count = self
            .put_settled_turns(
                env_id,
                &turn.thread_id,
                std::slice::from_ref(turn),
                has_more_older,
            )
            .await?;
        Ok(count > 0)
    }

    /// Persists a batch of immutable settled [`Turn`] blobs for `(env_id, thread_id)` in a single
    /// atomic SQLite transaction. Any `TurnStatus::Running` items are ignored without writing.
    ///
    /// Returns the number of settled turns persisted (0 => 0 SQLite writes).
    ///
    /// # Errors
    /// Returns the encoding or SQLite error.
    pub async fn put_settled_turns(
        &self,
        env_id: &str,
        thread_id: &str,
        turns: &[Turn],
        has_more_older: Option<bool>,
    ) -> Result<usize, sqlx::Error> {
        let settled: Vec<(&Turn, Vec<u8>)> = turns
            .iter()
            .filter(|t| t.status != TurnStatus::Running)
            .map(|t| {
                encode_frame(t)
                    .map(|blob| (t, blob))
                    .map_err(|err| sqlx::Error::Protocol(format!("conn-proto encode turn: {err}")))
            })
            .collect::<Result<Vec<_>, _>>()?;

        if settled.is_empty() && has_more_older.is_none() {
            return Ok(0);
        }

        let mut tx = self.writer.begin().await?;
        let mut min_idx: Option<i64> = None;
        let mut max_idx: Option<i64> = None;
        let mut latest_ts: i64 = 0;

        for (turn, blob) in &settled {
            let idx = i64::try_from(turn.turn_idx).unwrap_or(i64::MAX);
            min_idx = Some(min_idx.map_or(idx, |m| m.min(idx)));
            max_idx = Some(max_idx.map_or(idx, |m| m.max(idx)));
            let ts = turn.completed_at_ms.unwrap_or(turn.created_at_ms);
            latest_ts = latest_ts.max(ts);

            sqlx::query(
                "INSERT OR REPLACE INTO turn_blobs
                   (env_id, thread_id, turn_idx, turn_id, status, created_at_ms, completed_at_ms, blob)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )
            .bind(env_id)
            .bind(thread_id)
            .bind(idx)
            .bind(&turn.turn_id)
            .bind(status_code(turn.status))
            .bind(turn.created_at_ms)
            .bind(turn.completed_at_ms)
            .bind(blob.as_slice())
            .execute(&mut *tx)
            .await?;
        }

        let (stored_count, stored_lo, stored_hi): (i64, Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT COUNT(*), MIN(turn_idx), MAX(turn_idx)
             FROM turn_blobs WHERE env_id = ?1 AND thread_id = ?2",
        )
        .bind(env_id)
        .bind(thread_id)
        .fetch_one(&mut *tx)
        .await?;

        let existing_meta: Option<(Option<i64>, i64)> = sqlx::query_as(
            "SELECT highest_turn_idx, has_more_older FROM thread_meta
             WHERE env_id = ?1 AND thread_id = ?2",
        )
        .bind(env_id)
        .bind(thread_id)
        .fetch_optional(&mut *tx)
        .await?;
        let (prev_hi, existing_more) = match existing_meta {
            Some((hi, more)) => (hi, Some(more)),
            None => (None, None),
        };

        let merged_lo = stored_lo.or(min_idx);
        let merged_hi = stored_hi.or(max_idx);
        let contiguous_from_zero = merged_lo == Some(0)
            && merged_hi.is_some_and(|hi| stored_count >= hi.saturating_add(1));
        let jumped_tail =
            prev_hi.is_some_and(|hi| min_idx.is_some_and(|lo| lo > hi.saturating_add(1)));

        let resolved_more = match has_more_older {
            Some(flag) => {
                if contiguous_from_zero {
                    0
                } else {
                    i64::from(flag)
                }
            }
            None => {
                if contiguous_from_zero {
                    0
                } else if jumped_tail {
                    1
                } else {
                    existing_more.unwrap_or(0)
                }
            }
        };
        let total_turns = stored_count.max(merged_hi.map_or(0, |h| h.saturating_add(1)));

        sqlx::query(
            "INSERT INTO thread_meta
               (env_id, thread_id, highest_turn_idx, lowest_turn_idx, total_turns, has_more_older, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(env_id, thread_id) DO UPDATE SET
               highest_turn_idx = excluded.highest_turn_idx,
               lowest_turn_idx  = excluded.lowest_turn_idx,
               total_turns      = MAX(thread_meta.total_turns, excluded.total_turns),
               has_more_older   = excluded.has_more_older,
               updated_at_ms    = MAX(thread_meta.updated_at_ms, excluded.updated_at_ms)",
        )
        .bind(env_id)
        .bind(thread_id)
        .bind(merged_hi)
        .bind(merged_lo)
        .bind(total_turns)
        .bind(resolved_more)
        .bind(latest_ts)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        self.write_ops.fetch_add(1, Ordering::Relaxed);
        Ok(settled.len())
    }

    /// Cold-reads the newest `limit` settled turns for `(env_id, thread_id)` in a single reverse
    /// clustered B-tree scan + zero-JSON `postcard` decode.
    ///
    /// # Errors
    /// Returns the SQLite or decode error.
    pub async fn read_latest(
        &self,
        env_id: &str,
        thread_id: &str,
        limit: u32,
    ) -> Result<TurnCachePage, sqlx::Error> {
        let fetch_limit = if limit == 0 {
            i64::MAX
        } else {
            i64::from(limit).saturating_add(1)
        };

        // Single SQLite query fetching newest limit+1 blobs plus thread_meta from the clustered
        // WITHOUT ROWID B-tree (eliminates a second async pool round-trip on cold open).
        let rows = sqlx::query(
            "SELECT b.blob, m.total_turns, m.has_more_older
             FROM turn_blobs b
             LEFT JOIN thread_meta m
               ON m.env_id = b.env_id AND m.thread_id = b.thread_id
             WHERE b.env_id = ?1 AND b.thread_id = ?2
             ORDER BY b.turn_idx DESC
             LIMIT ?3",
        )
        .bind(env_id)
        .bind(thread_id)
        .bind(fetch_limit)
        .fetch_all(&self.reader)
        .await?;

        let (meta_total, meta_has_more_remote) = match rows.first() {
            Some(first) => {
                let total: Option<i64> = first.try_get(1)?;
                let more: Option<i64> = first.try_get(2)?;
                (
                    total.and_then(|v| u64::try_from(v).ok()).unwrap_or(0),
                    more.unwrap_or(0) != 0,
                )
            }
            None => (0, false),
        };

        let has_more_local = limit > 0 && rows.len() > limit as usize;
        let keep = if limit > 0 {
            rows.len().min(limit as usize)
        } else {
            rows.len()
        };

        let mut turns = Vec::with_capacity(keep);
        for row in rows.into_iter().take(keep).rev() {
            let blob: &[u8] = row.try_get(0)?;
            let turn: Turn = decode_frame_with_limit(blob, DEFAULT_MAX_DECODED_BYTES)
                .map_err(|err| sqlx::Error::Protocol(format!("conn-proto decode turn: {err}")))?;
            turns.push(turn);
        }

        let mut missing_remote: Option<FetchTurnsRange> = None;
        if meta_has_more_remote && let Some(hole_cut) = find_interior_gap_cut(&turns) {
            let contiguous = turns.split_off(hole_cut);
            let hole_before = contiguous.first().map(|t| t.turn_idx);
            turns = contiguous;
            if let Some(before) = hole_before {
                missing_remote = Some(FetchTurnsRange {
                    thread_id: thread_id.to_owned(),
                    before_turn_idx: Some(before),
                    limit: limit.max(1),
                });
            }
        }

        let lowest_turn_idx = turns.first().map(|t| t.turn_idx);
        let highest_turn_idx = turns.last().map(|t| t.turn_idx);
        let has_more_remote = (meta_has_more_remote && lowest_turn_idx.is_none_or(|lo| lo > 0))
            || missing_remote.is_some();
        let next_before_turn_idx = if has_more_local || has_more_remote {
            lowest_turn_idx.filter(|&lo| lo > 0)
        } else {
            None
        };
        let total_turns = meta_total.max(turns.len() as u64);

        Ok(TurnCachePage {
            turns,
            lowest_turn_idx,
            highest_turn_idx,
            total_turns,
            has_more_local,
            has_more_remote,
            next_before_turn_idx,
            missing_remote,
        })
    }

    /// Reads up to `limit` contiguous settled turns strictly before `before_turn_idx`, returning
    /// them in ascending `turn_idx` order.
    ///
    /// Automatically detects missing local history and multi-device gaps (when local rows stop
    /// short of `limit` or skip indices while `has_more_older` is true), populating
    /// [`TurnCachePage::missing_remote`] with the exact `FetchTurns { before_turn_idx, limit }`
    /// range to request from the server.
    ///
    /// # Errors
    /// Returns the SQLite or decode error.
    pub async fn read_before(
        &self,
        env_id: &str,
        thread_id: &str,
        before_turn_idx: u64,
        limit: u32,
    ) -> Result<TurnCachePage, sqlx::Error> {
        if before_turn_idx == 0 {
            return Ok(TurnCachePage {
                turns: Vec::new(),
                lowest_turn_idx: Some(0),
                highest_turn_idx: None,
                total_turns: 0,
                has_more_local: false,
                has_more_remote: false,
                next_before_turn_idx: None,
                missing_remote: None,
            });
        }

        let before_i64 = i64::try_from(before_turn_idx).unwrap_or(i64::MAX);
        let fetch_limit = if limit == 0 {
            i64::MAX
        } else {
            i64::from(limit).saturating_add(1)
        };

        let rows = sqlx::query(
            "SELECT b.blob, m.total_turns, m.has_more_older
             FROM turn_blobs b
             LEFT JOIN thread_meta m
               ON m.env_id = b.env_id AND m.thread_id = b.thread_id
             WHERE b.env_id = ?1 AND b.thread_id = ?2 AND b.turn_idx < ?3
             ORDER BY b.turn_idx DESC
             LIMIT ?4",
        )
        .bind(env_id)
        .bind(thread_id)
        .bind(before_i64)
        .bind(fetch_limit)
        .fetch_all(&self.reader)
        .await?;

        let (meta_total, meta_has_more_remote) = match rows.first() {
            Some(first) => {
                let total: Option<i64> = first.try_get(1)?;
                let more: Option<i64> = first.try_get(2)?;
                (
                    total.and_then(|v| u64::try_from(v).ok()).unwrap_or(0),
                    more.unwrap_or(0) != 0,
                )
            }
            None => {
                let meta: Option<(i64, i64)> = sqlx::query_as(
                    "SELECT total_turns, has_more_older FROM thread_meta
                     WHERE env_id = ?1 AND thread_id = ?2",
                )
                .bind(env_id)
                .bind(thread_id)
                .fetch_optional(&self.reader)
                .await?;
                match meta {
                    Some((total, more)) => (u64::try_from(total).unwrap_or(0), more != 0),
                    None => (0, true),
                }
            }
        };

        let has_more_local = limit > 0 && rows.len() > limit as usize;
        let keep = if limit > 0 {
            rows.len().min(limit as usize)
        } else {
            rows.len()
        };

        let mut turns = Vec::with_capacity(keep);
        for row in rows.into_iter().take(keep).rev() {
            let blob: &[u8] = row.try_get(0)?;
            let turn: Turn = decode_frame_with_limit(blob, DEFAULT_MAX_DECODED_BYTES)
                .map_err(|err| sqlx::Error::Protocol(format!("conn-proto decode turn: {err}")))?;
            turns.push(turn);
        }

        // Detect leading multi-device gap right below `before_turn_idx` or an interior hole when
        // the cache still has unverified remote history.
        let mut missing_remote: Option<FetchTurnsRange> = None;
        if turns.is_empty() {
            if meta_has_more_remote {
                missing_remote = Some(FetchTurnsRange {
                    thread_id: thread_id.to_owned(),
                    before_turn_idx: Some(before_turn_idx),
                    limit: limit.max(1),
                });
            }
        } else if meta_has_more_remote {
            // Check whether there is a gap between `before_turn_idx - 1` and our newest local turn.
            let expected_top = before_turn_idx - 1;
            let actual_top = turns.last().map(|t| t.turn_idx).unwrap_or(0);
            if actual_top < expected_top {
                // Multi-device hole immediately below `before_turn_idx`: ask server to fill it
                // before returning stale deeper turns across the hole!
                let gap_len = expected_top - actual_top;
                let ask_limit = u32::try_from(gap_len)
                    .unwrap_or(limit.max(1))
                    .min(limit.max(1));
                return Ok(TurnCachePage {
                    turns: Vec::new(),
                    lowest_turn_idx: None,
                    highest_turn_idx: None,
                    total_turns: meta_total,
                    has_more_local: true,
                    has_more_remote: true,
                    next_before_turn_idx: Some(before_turn_idx),
                    missing_remote: Some(FetchTurnsRange {
                        thread_id: thread_id.to_owned(),
                        before_turn_idx: Some(before_turn_idx),
                        limit: ask_limit,
                    }),
                });
            }

            // Check interior contiguity from newest downward; if a multi-device hole exists
            // mid-page, trim below the hole so only the contiguous suffix is returned now and
            // flag `missing_remote` right at the hole boundary.
            if let Some(hole_cut) = find_interior_gap_cut(&turns) {
                let contiguous = turns.split_off(hole_cut);
                let hole_before = contiguous
                    .first()
                    .map(|t| t.turn_idx)
                    .unwrap_or(before_turn_idx);
                turns = contiguous;
                missing_remote = Some(FetchTurnsRange {
                    thread_id: thread_id.to_owned(),
                    before_turn_idx: Some(hole_before),
                    limit: limit.max(1),
                });
            } else if limit > 0
                && turns.len() < limit as usize
                && turns.first().is_some_and(|t| t.turn_idx > 0)
            {
                let floor = turns.first().map(|t| t.turn_idx).unwrap_or(0);
                missing_remote = Some(FetchTurnsRange {
                    thread_id: thread_id.to_owned(),
                    before_turn_idx: Some(floor),
                    limit: (limit as usize - turns.len()) as u32,
                });
            }
        }

        let lowest_turn_idx = turns.first().map(|t| t.turn_idx);
        let highest_turn_idx = turns.last().map(|t| t.turn_idx);
        let has_more_remote = (meta_has_more_remote && lowest_turn_idx.is_none_or(|lo| lo > 0))
            || missing_remote.is_some();
        let next_before_turn_idx = if has_more_local || has_more_remote {
            lowest_turn_idx.filter(|&lo| lo > 0)
        } else {
            None
        };

        let total_turns = meta_total.max(turns.len() as u64);
        Ok(TurnCachePage {
            turns,
            lowest_turn_idx,
            highest_turn_idx,
            total_turns,
            has_more_local: has_more_local && lowest_turn_idx.is_none_or(|lo| lo > 0),
            has_more_remote,
            next_before_turn_idx,
            missing_remote,
        })
    }

    /// Removes all cached turn blobs and metadata for `(env_id, thread_id)`.
    ///
    /// # Errors
    /// Returns the SQLite error.
    pub async fn forget_thread(&self, env_id: &str, thread_id: &str) -> Result<(), sqlx::Error> {
        let mut tx = self.writer.begin().await?;
        sqlx::query("DELETE FROM turn_blobs WHERE env_id = ?1 AND thread_id = ?2")
            .bind(env_id)
            .bind(thread_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM thread_meta WHERE env_id = ?1 AND thread_id = ?2")
            .bind(env_id)
            .bind(thread_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.write_ops.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Closes the SQLite pools cleanly.
    pub async fn close(&self) {
        self.reader.close().await;
        self.writer.close().await;
    }
}

/// Scans an ascending `turns` slice from newest to oldest; returns the index of the first element
/// after the highest interior gap (where `turns[i].turn_idx != turns[i - 1].turn_idx + 1`), if any.
fn find_interior_gap_cut(turns: &[Turn]) -> Option<usize> {
    if turns.len() < 2 {
        return None;
    }
    (1..turns.len())
        .rev()
        .find(|&i| turns[i - 1].turn_idx.saturating_add(1) != turns[i].turn_idx)
}
