//! Messages the user sent that the server has not shown back yet, kept on the device.
//!
//! Send writes the message here first and only then clears the composer and dispatches it, so
//! a crash, a restart or a lost connection never loses it. Each entry keeps the ids it goes with
//! (`commandId`, `messageId`), its thread, its account and environment, its files and how it
//! should reach a running turn (queue or steer). Both native apps share this table and this state
//! machine; each app only says when a thread can take a message and does the network call.
//!
//! ## States
//!
//! - [`OutboxState::Pending`]: written, never dispatched. Edits and cancels apply in place.
//! - [`OutboxState::Sending`]: claimed for a dispatch. The request may reach the server from here
//!   on, so the entry keeps its ids and accepts no edit or cancel until the server answers.
//! - [`OutboxState::Retrying`]: a dispatch ended without an answer (connection lost, timeout,
//!   process death). It goes again with the same ids: the server answers a repeat from its
//!   receipt for the `commandId`, so the message lands once. An entry the server put off for a
//!   voice call waits here too: the server has nothing of it, so it can still change.
//! - [`OutboxState::Accepted`]: the server took it. It shows as queued on the server until the
//!   thread's own row for `messageId` arrives, which removes the entry ([`Outbox::reconcile`]).
//!   Acceptance does not mean a turn started.
//! - [`OutboxState::Rejected`]: a terminal failure. Either the server refused it (its receipt
//!   keeps the refusal, so these ids never go again) or the device cannot send it (a file is
//!   gone). It stays until the user edits it (as a new message when it was dispatched) or
//!   discards it, and holds the messages after it in the same thread.
//!
//! Within a thread, entries go one at a time in the order they were written. A thread waits
//! while its first unsettled entry is sending, waiting to retry or rejected. Threads never wait
//! on each other.
//!
//! The entry's text is the user's private message. Nothing here logs it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::sqlite::{
    SqliteAutoVacuum, SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::{Executor as _, Row as _, SqlitePool};

/// The table, created with the rest of the schema ([`crate::db`]).
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS outbox (
  position INTEGER PRIMARY KEY AUTOINCREMENT,
  account TEXT NOT NULL, env TEXT NOT NULL, thread TEXT NOT NULL,
  command_id TEXT NOT NULL, message_id TEXT NOT NULL UNIQUE,
  text TEXT NOT NULL, files TEXT NOT NULL, intent TEXT NOT NULL,
  state TEXT NOT NULL, dispatched INTEGER NOT NULL DEFAULT 0,
  attempts INTEGER NOT NULL DEFAULT 0, error TEXT,
  retry_at INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS outbox_scope ON outbox(account, env, thread, position);
";

/// Durable record of legacy `threads.sqlite3` outbox rows already imported into a dedicated
/// `outbox.sqlite3` database, inserted atomically with the copied rows so failed or racing legacy
/// cleanup can never reimport a delivered or cancelled row on reopen.
const LEGACY_IMPORTS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS legacy_outbox_imports (
  message_id TEXT PRIMARY KEY) WITHOUT ROWID;
";

/// The first retry waits this long; each later one doubles it, up to [`RETRY_MAX_MS`].
pub const RETRY_BASE_MS: i64 = 1_000;
/// The longest wait between retries.
pub const RETRY_MAX_MS: i64 = 60_000;
/// The longest wait of a message that a voice call holds back: the server frees the thread within
/// seconds of the hang-up.
pub const HELD_RETRY_MAX_MS: i64 = 5_000;
/// How long an accepted entry waits for its thread's row before a restart drops it.
pub const ACCEPTED_KEEP_MS: i64 = 10 * 60_000;

/// Whose messages these are: the signed-in account and the environment (server) they go to.
/// An entry is only ever listed, dispatched or changed under the scope it was written in, so a
/// message is never sent on another account or to another server.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OutboxScope {
    pub account: String,
    pub environment: String,
}

impl OutboxScope {
    #[must_use]
    pub fn new(account: impl Into<String>, environment: impl Into<String>) -> Self {
        Self {
            account: account.into(),
            environment: environment.into(),
        }
    }
}

/// How the message should meet a turn that is running when it goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SendIntent {
    /// Start a turn when idle, else queue after the running one.
    #[default]
    Auto,
    /// Queue after the running turn.
    Queue,
    /// Steer the running turn; start one when idle.
    Steer,
}

impl SendIntent {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Queue => "queue",
            Self::Steer => "steer",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "queue" => Self::Queue,
            "steer" => Self::Steer,
            _ => Self::Auto,
        }
    }
}

/// One file of an entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum OutboxFile {
    /// Already on the server: the `ChatAttachment` as JSON.
    Uploaded { attachment: Value },
    /// A copy in the app's own storage that is uploaded when the entry goes.
    #[serde(rename_all = "camelCase")]
    Local {
        path: String,
        name: String,
        mime_type: String,
        size_bytes: i64,
    },
}

/// Where an entry is on its way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutboxState {
    Pending,
    Sending,
    Retrying,
    Accepted,
    Rejected,
}

impl OutboxState {
    /// The stored name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Sending => "sending",
            Self::Retrying => "retrying",
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "sending" => Self::Sending,
            "retrying" => Self::Retrying,
            "accepted" => Self::Accepted,
            "rejected" => Self::Rejected,
            _ => Self::Pending,
        }
    }
}

/// One message on its way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboxEntry {
    /// Write order across the device; a thread's entries go in this order.
    pub position: i64,
    pub scope: OutboxScope,
    pub thread_id: String,
    pub command_id: String,
    pub message_id: String,
    pub text: String,
    pub files: Vec<OutboxFile>,
    pub intent: SendIntent,
    pub state: OutboxState,
    /// A dispatch of these ids was started, and the server may have them.
    pub dispatched: bool,
    pub attempts: i64,
    /// Why the last dispatch failed, for the row. Never the message text.
    pub error: Option<String>,
    /// Unix ms before which a [`OutboxState::Retrying`] entry does not go again.
    pub retry_at: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

impl OutboxEntry {
    /// The user can still change or withdraw it: nothing of it reached the server, or the server
    /// refused it.
    #[must_use]
    pub fn editable(&self) -> bool {
        match self.state {
            OutboxState::Pending | OutboxState::Rejected => true,
            OutboxState::Retrying => !self.dispatched,
            OutboxState::Sending | OutboxState::Accepted => false,
        }
    }

    /// The `turn-item` id the server gives the message's row.
    #[must_use]
    pub fn item_id(&self) -> String {
        format!("turn-item:{}", self.message_id)
    }
}

/// A new message for [`Outbox::enqueue`].
#[derive(Clone, Debug)]
pub struct NewMessage {
    pub thread_id: String,
    pub text: String,
    pub files: Vec<OutboxFile>,
    pub intent: SendIntent,
    /// The ids, when the caller already has them (a retry of a message that came back unsent);
    /// else new ones.
    pub ids: Option<(String, String)>,
}

/// How a dispatch ended, for [`Outbox::settle`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// The server took the message.
    Accepted,
    /// The server refused it. Terminal for these ids.
    Rejected(String),
    /// The device cannot send it (a file is gone or unreadable). Terminal until edited.
    Unsendable(String),
    /// No answer: it may have landed. Goes again with the same ids.
    NoAnswer(String),
    /// A voice call still holds the thread. The server took and recorded nothing: it goes again
    /// with the same ids.
    Held(String),
}

/// Why a change was refused.
#[derive(Debug)]
pub enum OutboxError {
    /// The entry is gone: sent, discarded, or on another scope.
    Missing,
    /// The server may already have it: it cannot change until the server answers.
    InFlight,
    Database(sqlx::Error),
}

impl std::fmt::Display for OutboxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("This message is no longer waiting to send."),
            Self::InFlight => f.write_str(
                "This message may already have reached the server. Wait for its answer.",
            ),
            Self::Database(err) => write!(f, "Could not save the message on this device: {err}"),
        }
    }
}

impl std::error::Error for OutboxError {}

impl From<sqlx::Error> for OutboxError {
    fn from(err: sqlx::Error) -> Self {
        Self::Database(err)
    }
}

/// A fresh id of `kind` that no earlier process on this device has used: time, a per-process
/// counter and per-process randomness. A reused `commandId` would be answered from an old receipt.
#[must_use]
pub fn new_id(kind: &str) -> String {
    use std::hash::{BuildHasher as _, Hasher as _};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    static SALT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let salt = *SALT.get_or_init(|| {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        hasher.write_u32(std::process::id());
        hasher.finish()
    });
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("conn-{kind}-{}-{salt:016x}-{n}", now_ms())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// The wait before retry `attempt` (1-based).
#[must_use]
pub fn retry_delay_ms(attempt: i64) -> i64 {
    let shift = u32::try_from(attempt.saturating_sub(1).clamp(0, 16)).unwrap_or(16);
    RETRY_BASE_MS
        .saturating_mul(1_i64 << shift)
        .min(RETRY_MAX_MS)
}

const COLUMNS: &str = "position, account, env, thread, command_id, message_id, text, files, intent,
  state, dispatched, attempts, error, retry_at, created_at, updated_at";

fn entry(row: &sqlx::sqlite::SqliteRow) -> OutboxEntry {
    let files: String = row.get(7);
    let intent: String = row.get(8);
    let state: String = row.get(9);
    OutboxEntry {
        position: row.get(0),
        scope: OutboxScope::new(row.get::<String, _>(1), row.get::<String, _>(2)),
        thread_id: row.get(3),
        command_id: row.get(4),
        message_id: row.get(5),
        text: row.get(6),
        // An unreadable file list is kept as written by the next edit; it shows as no files
        // rather than dropping the entry.
        files: serde_json::from_str(&files).unwrap_or_default(),
        intent: SendIntent::parse(&intent),
        state: OutboxState::parse(&state),
        dispatched: row.get::<i64, _>(10) != 0,
        attempts: row.get(11),
        error: row.get(12),
        retry_at: row.get(13),
        created_at: row.get(14),
        updated_at: row.get(15),
    }
}

/// One writer pool per dedicated outbox database file so sends never queue behind thread cache
/// commits, shell saves, or incremental vacuums.
static OUTBOX_POOLS: std::sync::Mutex<Vec<(PathBuf, SqlitePool)>> =
    std::sync::Mutex::new(Vec::new());

/// The dedicated outbox database path alongside `cache_path` (e.g. `outbox.sqlite3` next to
/// `threads.sqlite3`). Preserves `:memory:` as-is for tests.
#[must_use]
pub fn outbox_path(cache_path: &Path) -> PathBuf {
    if cache_path == Path::new(crate::db::IN_MEMORY) {
        return PathBuf::from(crate::db::IN_MEMORY);
    }
    if cache_path.file_name().and_then(|n| n.to_str()) == Some("outbox.sqlite3") {
        return cache_path.to_owned();
    }
    match cache_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join("outbox.sqlite3"),
        _ => PathBuf::from("outbox.sqlite3"),
    }
}

fn shared_outbox_pool(path: &Path) -> Option<SqlitePool> {
    OUTBOX_POOLS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(p, pool)| p == path && !pool.is_closed())
        .map(|(_, pool)| pool.clone())
}

/// Opens (or reuses) a dedicated SQLite pool for the outbox file with permanent `FULL` sync so
/// sends never touch `threads.sqlite3` or toggle sync pragmas. When `legacy_cache_path` points to
/// an existing thread database that still holds outbox rows, migrates them once into the
/// dedicated file.
pub(crate) async fn open_dedicated_pool(
    path: &Path,
    legacy_cache_path: Option<&Path>,
) -> Result<SqlitePool, sqlx::Error> {
    if path == Path::new(crate::db::IN_MEMORY) {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(
                SqliteConnectOptions::new()
                    .in_memory(true)
                    .synchronous(SqliteSynchronous::Full)
                    .auto_vacuum(SqliteAutoVacuum::Incremental),
            )
            .await?;
        pool.execute(SCHEMA).await?;
        pool.execute(LEGACY_IMPORTS_SCHEMA).await?;
        return Ok(pool);
    }
    if let Some(pool) = shared_outbox_pool(path) {
        return Ok(pool);
    }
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
                .synchronous(SqliteSynchronous::Full)
                .auto_vacuum(SqliteAutoVacuum::Incremental)
                .pragma("journal_size_limit", "1048576")
                .busy_timeout(std::time::Duration::from_secs(5)),
        )
        .await?;
    pool.execute(SCHEMA).await?;
    pool.execute(LEGACY_IMPORTS_SCHEMA).await?;
    if let Some(legacy) = legacy_cache_path
        && legacy != path
        && legacy != Path::new(crate::db::IN_MEMORY)
        && legacy.exists()
    {
        let _ = migrate_legacy_outbox(legacy, &pool).await;
    }
    let first = {
        let mut pools = OUTBOX_POOLS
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

/// Copies any not-yet-imported rows out of a legacy shared `threads.sqlite3` database into the
/// dedicated outbox database, recording each imported `message_id` atomically with its `outbox`
/// insert before attempting to remove the migrated rows from the legacy file.
async fn migrate_legacy_outbox(legacy: &Path, dst: &SqlitePool) -> Result<(), sqlx::Error> {
    let src = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(legacy)
                .create_if_missing(false)
                .busy_timeout(std::time::Duration::from_secs(2)),
        )
        .await?;
    let result = migrate_legacy_outbox_from(&src, dst).await;
    src.close().await;
    result
}

async fn migrate_legacy_outbox_from(src: &SqlitePool, dst: &SqlitePool) -> Result<(), sqlx::Error> {
    let has_table: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'outbox'",
    )
    .fetch_optional(src)
    .await?;
    if has_table.is_none() {
        return Ok(());
    }
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM outbox ORDER BY position"
    )))
    .fetch_all(src)
    .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let mut tx = dst.begin_with("BEGIN IMMEDIATE").await?;
    let mut migrated_ids = Vec::with_capacity(rows.len());
    for row in &rows {
        let message_id: String = row.get(5);
        let recorded =
            sqlx::query("INSERT OR IGNORE INTO legacy_outbox_imports (message_id) VALUES (?)")
                .bind(&message_id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        if recorded > 0 {
            sqlx::query(
                "INSERT OR IGNORE INTO outbox
                 (account, env, thread, command_id, message_id, text, files, intent,
                  state, dispatched, attempts, error, retry_at, created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(row.get::<String, _>(1))
            .bind(row.get::<String, _>(2))
            .bind(row.get::<String, _>(3))
            .bind(row.get::<String, _>(4))
            .bind(&message_id)
            .bind(row.get::<String, _>(6))
            .bind(row.get::<String, _>(7))
            .bind(row.get::<String, _>(8))
            .bind(row.get::<String, _>(9))
            .bind(row.get::<i64, _>(10))
            .bind(row.get::<i64, _>(11))
            .bind(row.get::<Option<String>, _>(12))
            .bind(row.get::<i64, _>(13))
            .bind(row.get::<i64, _>(14))
            .bind(row.get::<i64, _>(15))
            .execute(&mut *tx)
            .await?;
        }
        migrated_ids.push(message_id);
    }
    tx.commit().await?;
    let mut src_tx = src.begin_with("BEGIN IMMEDIATE").await?;
    for id in &migrated_ids {
        sqlx::query("DELETE FROM outbox WHERE message_id = ?")
            .bind(id)
            .execute(&mut *src_tx)
            .await?;
    }
    src_tx.commit().await?;
    Ok(())
}

/// The device's outbox for one scope. Cheap to clone; every clone shares the outbox database's
/// one connection, so changes from any task apply in order.
#[derive(Clone, Debug)]
pub struct Outbox {
    pool: SqlitePool,
    scope: OutboxScope,
    always_full_sync: bool,
}

impl Outbox {
    /// Opens the outbox in the device database at `path` (creating or upgrading it).
    ///
    /// # Errors
    /// Returns the filesystem or database error.
    pub async fn open(path: &Path, scope: OutboxScope) -> Result<Self, sqlx::Error> {
        Ok(Self {
            pool: crate::db::open(path).await?,
            scope,
            always_full_sync: false,
        })
    }

    /// Opens the outbox in its own dedicated SQLite database at `path` (typically
    /// [`outbox_path`] alongside `threads.sqlite3`) so sends never contend with cache commits or
    /// incremental vacuums. When `legacy_cache_path` is provided, any unsent entries still sitting
    /// in that database's `outbox` table are migrated once into `path`.
    ///
    /// # Errors
    /// Returns the filesystem or database error.
    pub async fn open_dedicated(
        path: &Path,
        legacy_cache_path: Option<&Path>,
        scope: OutboxScope,
    ) -> Result<Self, sqlx::Error> {
        Ok(Self {
            pool: open_dedicated_pool(path, legacy_cache_path).await?,
            scope,
            always_full_sync: true,
        })
    }

    pub(crate) fn with_dedicated_pool(pool: SqlitePool, scope: OutboxScope) -> Self {
        Self {
            pool,
            scope,
            always_full_sync: true,
        }
    }

    /// The same database under another scope.
    #[must_use]
    pub fn for_scope(&self, scope: OutboxScope) -> Self {
        Self {
            pool: self.pool.clone(),
            scope,
            always_full_sync: self.always_full_sync,
        }
    }

    /// Closes the database connection, as the process ending would. Later calls on any clone
    /// fail; [`Self::open`] or [`Self::open_dedicated`] opens it afresh.
    pub async fn close(&self) {
        self.pool.close().await;
    }

    #[must_use]
    pub fn scope(&self) -> &OutboxScope {
        &self.scope
    }

    /// Runs `write` in one transaction with full sync, so a returned `Ok` survives power loss as
    /// well as process death. On a dedicated outbox pool `FULL` sync is already enabled, avoiding
    /// per-write pragma round-trips; on a shared cache pool we toggle `FULL` around the commit.
    async fn durably<T, F>(&self, write: F) -> Result<T, sqlx::Error>
    where
        F: for<'c> FnOnce(
            &'c mut sqlx::SqliteConnection,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<T, sqlx::Error>> + Send + 'c>,
        >,
    {
        use sqlx::Connection as _;
        let mut conn = self.pool.acquire().await?;
        if !self.always_full_sync {
            sqlx::query("PRAGMA synchronous = FULL")
                .execute(&mut *conn)
                .await?;
        }
        let result = async {
            let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
            let value = write(&mut tx).await?;
            tx.commit().await?;
            Ok(value)
        }
        .await;
        if !self.always_full_sync {
            let _ = sqlx::query("PRAGMA synchronous = NORMAL")
                .execute(&mut *conn)
                .await;
        }
        result
    }

    /// Saves a new message at the end of its thread's queue. Only once this returns `Ok` may the
    /// caller clear the composer; on an error the draft must stay.
    ///
    /// # Errors
    /// Returns the database error; nothing was saved.
    pub async fn enqueue(&self, message: NewMessage) -> Result<OutboxEntry, sqlx::Error> {
        let (command_id, message_id) = message
            .ids
            .unwrap_or_else(|| (new_id("cmd"), new_id("msg")));
        let files = serde_json::to_string(&message.files).unwrap_or_else(|_| "[]".to_owned());
        let scope = self.scope.clone();
        let now = now_ms();
        self.durably(move |tx| {
            Box::pin(async move {
                let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO outbox (account, env, thread, command_id, message_id, text, files,
                       intent, state, created_at, updated_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?) RETURNING {COLUMNS}"
                )))
                .bind(&scope.account)
                .bind(&scope.environment)
                .bind(&message.thread_id)
                .bind(&command_id)
                .bind(&message_id)
                .bind(&message.text)
                .bind(&files)
                .bind(message.intent.as_str())
                .bind(now)
                .bind(now)
                .fetch_one(&mut *tx)
                .await?;
                Ok(entry(&row))
            })
        })
        .await
    }

    /// Every entry of this scope, in send order.
    ///
    /// # Errors
    /// Returns the database error.
    pub async fn list(&self) -> Result<Vec<OutboxEntry>, sqlx::Error> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM outbox WHERE account = ? AND env = ? ORDER BY position"
        )))
        .bind(&self.scope.account)
        .bind(&self.scope.environment)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(entry).collect())
    }

    /// Every entry of this scope's account, on any environment, in send order. Each keeps its own
    /// scope: deliver one only through [`Self::for_scope`] of that scope.
    ///
    /// # Errors
    /// Returns the database error.
    pub async fn list_account(&self) -> Result<Vec<OutboxEntry>, sqlx::Error> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM outbox WHERE account = ? ORDER BY position"
        )))
        .bind(&self.scope.account)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(entry).collect())
    }

    /// `thread_id`'s entries, in send order.
    ///
    /// # Errors
    /// Returns the database error.
    pub async fn list_thread(&self, thread_id: &str) -> Result<Vec<OutboxEntry>, sqlx::Error> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM outbox WHERE account = ? AND env = ? AND thread = ?
             ORDER BY position"
        )))
        .bind(&self.scope.account)
        .bind(&self.scope.environment)
        .bind(thread_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(entry).collect())
    }

    /// After a start: an entry of this account left `Sending` by an earlier process may have
    /// reached the server, so it goes again with its ids, at once. Accepted entries whose row
    /// never came within [`ACCEPTED_KEEP_MS`] are dropped: the server has them. Returns how many
    /// entries go again.
    ///
    /// # Errors
    /// Returns the database error.
    pub async fn recover(&self) -> Result<u64, sqlx::Error> {
        let account = self.scope.account.clone();
        let stale = now_ms() - ACCEPTED_KEEP_MS;
        self.durably(move |tx| {
            Box::pin(async move {
                sqlx::query(
                    "DELETE FROM outbox WHERE account = ? AND state = 'accepted' AND updated_at < ?",
                )
                .bind(&account)
                .bind(stale)
                .execute(&mut *tx)
                .await?;
                Ok(sqlx::query(
                    "UPDATE outbox SET state = 'retrying', retry_at = 0,
                       error = 'The app closed before the server answered.'
                     WHERE account = ? AND state = 'sending'",
                )
                .bind(&account)
                .execute(&mut *tx)
                .await?
                .rows_affected())
            })
        })
        .await
    }

    /// The entries that may go now, at most one per thread: each thread's first entry that is not
    /// yet accepted, when it is pending or its retry is due. `runnable` says whether a thread can
    /// take a message now (its server is connected and the thread is known).
    ///
    /// # Errors
    /// Returns the database error.
    pub async fn ready(
        &self,
        now: i64,
        runnable: impl Fn(&str) -> bool,
    ) -> Result<Vec<OutboxEntry>, sqlx::Error> {
        Ok(heads(&self.list().await?)
            .into_iter()
            .filter(|head| match head.state {
                OutboxState::Pending => true,
                OutboxState::Retrying => head.retry_at <= now,
                _ => false,
            })
            .filter(|head| runnable(&head.thread_id))
            .collect())
    }

    /// The earliest time a waiting retry becomes due, if any.
    ///
    /// # Errors
    /// Returns the database error.
    pub async fn next_retry_at(&self) -> Result<Option<i64>, sqlx::Error> {
        Ok(heads(&self.list().await?)
            .into_iter()
            .filter(|head| head.state == OutboxState::Retrying)
            .map(|head| head.retry_at)
            .min())
    }

    /// Claims `message_id` for one dispatch: from here the server may receive it. `None` when it
    /// was cancelled, edited away, already sending or settled meanwhile: then it must not go.
    ///
    /// # Errors
    /// Returns the database error.
    pub async fn claim(&self, message_id: &str) -> Result<Option<OutboxEntry>, sqlx::Error> {
        let scope = self.scope.clone();
        let message_id = message_id.to_owned();
        let now = now_ms();
        self.durably(move |tx| {
            Box::pin(async move {
                let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE outbox SET state = 'sending', dispatched = 1, attempts = attempts + 1,
                       updated_at = ?
                     WHERE account = ? AND env = ? AND message_id = ?
                       AND state IN ('pending', 'retrying')
                       AND position = (SELECT MIN(position) FROM outbox o
                         WHERE o.account = outbox.account AND o.env = outbox.env
                           AND o.thread = outbox.thread AND o.state <> 'accepted')
                     RETURNING {COLUMNS}"
                )))
                .bind(now)
                .bind(&scope.account)
                .bind(&scope.environment)
                .bind(&message_id)
                .fetch_optional(&mut *tx)
                .await?;
                Ok(row.as_ref().map(entry))
            })
        })
        .await
    }

    /// Replaces a claimed entry's files once they are uploaded, so a retry sends the same ones.
    ///
    /// # Errors
    /// Returns [`OutboxError::Missing`] unless the entry is sending.
    pub async fn set_uploaded(
        &self,
        message_id: &str,
        files: &[OutboxFile],
    ) -> Result<(), OutboxError> {
        let files = serde_json::to_string(files).unwrap_or_else(|_| "[]".to_owned());
        let changed = self
            .update(
                "UPDATE outbox SET files = ?1 WHERE account = ?2 AND env = ?3 AND message_id = ?4
                   AND state = 'sending'",
                message_id,
                Some(files),
            )
            .await?;
        if changed {
            Ok(())
        } else {
            Err(OutboxError::Missing)
        }
    }

    async fn update(
        &self,
        sql: &'static str,
        message_id: &str,
        value: Option<String>,
    ) -> Result<bool, sqlx::Error> {
        let scope = self.scope.clone();
        let message_id = message_id.to_owned();
        self.durably(move |tx| {
            Box::pin(async move {
                Ok(sqlx::query(sql)
                    .bind(value)
                    .bind(&scope.account)
                    .bind(&scope.environment)
                    .bind(&message_id)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected()
                    > 0)
            })
        })
        .await
    }

    /// Records how the dispatch of a claimed entry ended. Returns the entry as it is now, or
    /// `None` when its row already arrived and removed it.
    ///
    /// # Errors
    /// Returns the database error.
    pub async fn settle(
        &self,
        message_id: &str,
        delivery: Delivery,
    ) -> Result<Option<OutboxEntry>, sqlx::Error> {
        let scope = self.scope.clone();
        let message_id = message_id.to_owned();
        let now = now_ms();
        self.durably(move |tx| {
            Box::pin(async move {
                let attempts: Option<i64> = sqlx::query_scalar(
                    "SELECT attempts FROM outbox WHERE account = ? AND env = ? AND message_id = ?
                       AND state = 'sending'",
                )
                .bind(&scope.account)
                .bind(&scope.environment)
                .bind(&message_id)
                .fetch_optional(&mut *tx)
                .await?;
                let Some(attempts) = attempts else {
                    return Ok(None);
                };
                let nothing_there = matches!(delivery, Delivery::Held(_));
                let (state, error, retry_at) = match delivery {
                    Delivery::Accepted => ("accepted", None, 0),
                    Delivery::Held(error) => (
                        "retrying",
                        Some(error),
                        now + retry_delay_ms(attempts).min(HELD_RETRY_MAX_MS),
                    ),
                    Delivery::Rejected(error) | Delivery::Unsendable(error) => {
                        ("rejected", Some(error), 0)
                    }
                    Delivery::NoAnswer(error) => {
                        ("retrying", Some(error), now + retry_delay_ms(attempts))
                    }
                };
                let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE outbox SET state = ?, error = ?, retry_at = ?, updated_at = ?,
                       dispatched = CASE WHEN ? THEN 0 ELSE dispatched END
                     WHERE account = ? AND env = ? AND message_id = ? RETURNING {COLUMNS}"
                )))
                .bind(state)
                .bind(error)
                .bind(retry_at)
                .bind(now)
                .bind(nothing_there)
                .bind(&scope.account)
                .bind(&scope.environment)
                .bind(&message_id)
                .fetch_optional(&mut *tx)
                .await?;
                Ok(row.as_ref().map(entry))
            })
        })
        .await
    }

    /// Marks an `Unsendable` entry that was claimed but never left the device: its ids stay
    /// unused, so an edit keeps them.
    async fn undispatch(&self, message_id: &str) -> Result<(), sqlx::Error> {
        self.update(
            "UPDATE outbox SET dispatched = 0, error = COALESCE(?1, error)
             WHERE account = ?2 AND env = ?3 AND message_id = ?4",
            message_id,
            None,
        )
        .await
        .map(|_| ())
    }

    /// [`Self::settle`] with [`Delivery::Unsendable`] for a claimed entry whose request was never
    /// sent (a file could not be read or uploaded): nothing reached the server.
    ///
    /// # Errors
    /// Returns the database error.
    pub async fn unsendable(
        &self,
        message_id: &str,
        reason: String,
    ) -> Result<Option<OutboxEntry>, sqlx::Error> {
        let settled = self
            .settle(message_id, Delivery::Unsendable(reason))
            .await?;
        if settled.is_some() {
            self.undispatch(message_id).await?;
        }
        Ok(self
            .list()
            .await?
            .into_iter()
            .find(|entry| entry.message_id == message_id))
    }

    /// Changes the text (and files, when given) of an entry the server has not got. A pending
    /// entry keeps its ids and place. A refused entry becomes a new message in the same place: new
    /// ids, pending again.
    ///
    /// # Errors
    /// [`OutboxError::InFlight`] while the server may have it, [`OutboxError::Missing`] when it
    /// is gone, or the database error.
    pub async fn edit(
        &self,
        message_id: &str,
        text: &str,
        files: Option<&[OutboxFile]>,
    ) -> Result<OutboxEntry, OutboxError> {
        let scope = self.scope.clone();
        let message_id = message_id.to_owned();
        let text = text.to_owned();
        let files = files.map(|f| serde_json::to_string(f).unwrap_or_else(|_| "[]".to_owned()));
        let fresh = (new_id("cmd"), new_id("msg"));
        let now = now_ms();
        self.durably(move |tx| {
            Box::pin(async move {
                let current = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "SELECT {COLUMNS} FROM outbox WHERE account = ? AND env = ? AND message_id = ?"
                )))
                .bind(&scope.account)
                .bind(&scope.environment)
                .bind(&message_id)
                .fetch_optional(&mut *tx)
                .await?
                .as_ref()
                .map(entry);
                let Some(current) = current else {
                    return Ok(Err(OutboxError::Missing));
                };
                if !current.editable() {
                    return Ok(Err(OutboxError::InFlight));
                }
                // Ids the server refused stay refused, and a waiting retry's ids are the old text's:
                // an edit of one is a new message.
                let retrying = current.state == OutboxState::Retrying;
                let (command_id, new_message_id) = if current.dispatched || retrying {
                    fresh
                } else {
                    (current.command_id.clone(), current.message_id.clone())
                };
                let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE outbox SET text = ?, files = COALESCE(?, files), command_id = ?,
                           message_id = ?, state = 'pending', dispatched = 0, attempts = 0,
                           error = NULL, retry_at = 0, updated_at = ?
                         WHERE position = ? RETURNING {COLUMNS}"
                )))
                .bind(&text)
                .bind(files)
                .bind(command_id)
                .bind(new_message_id)
                .bind(now)
                .bind(current.position)
                .fetch_one(&mut *tx)
                .await?;
                Ok(Ok(entry(&row)))
            })
        })
        .await?
    }

    /// Withdraws an entry the server has not got. After this it can never go.
    ///
    /// # Errors
    /// [`OutboxError::InFlight`] while the server may have it, [`OutboxError::Missing`] when it
    /// is gone, or the database error.
    pub async fn cancel(&self, message_id: &str) -> Result<OutboxEntry, OutboxError> {
        let scope = self.scope.clone();
        let message_id = message_id.to_owned();
        self.durably(move |tx| {
            Box::pin(async move {
                let removed = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DELETE FROM outbox WHERE account = ? AND env = ? AND message_id = ?
                           AND (state IN ('pending', 'rejected')
                             OR (state = 'retrying' AND dispatched = 0)) RETURNING {COLUMNS}"
                )))
                .bind(&scope.account)
                .bind(&scope.environment)
                .bind(&message_id)
                .fetch_optional(&mut *tx)
                .await?;
                if let Some(row) = removed {
                    return Ok(Ok(entry(&row)));
                }
                let exists: Option<i64> = sqlx::query_scalar(
                    "SELECT position FROM outbox WHERE account = ? AND env = ? AND message_id = ?",
                )
                .bind(&scope.account)
                .bind(&scope.environment)
                .bind(&message_id)
                .fetch_optional(&mut *tx)
                .await?;
                Ok(Err(if exists.is_some() {
                    OutboxError::InFlight
                } else {
                    OutboxError::Missing
                }))
            })
        })
        .await?
    }

    /// The server's thread shows these message ids: their entries are done, whatever state they
    /// were in (the thread's row can arrive before the dispatch's answer). Returns the removed
    /// entries.
    ///
    /// # Errors
    /// Returns the database error.
    pub async fn reconcile<'a>(
        &self,
        thread_id: &str,
        seen: impl IntoIterator<Item = &'a str>,
    ) -> Result<Vec<OutboxEntry>, sqlx::Error> {
        let seen: Vec<&str> = seen.into_iter().collect();
        if seen.is_empty() {
            return Ok(Vec::new());
        }
        let seen = serde_json::to_string(&seen).unwrap_or_else(|_| "[]".to_owned());
        let scope = self.scope.clone();
        let thread_id = thread_id.to_owned();
        self.durably(move |tx| {
            Box::pin(async move {
                let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DELETE FROM outbox WHERE account = ? AND env = ? AND thread = ?
                       AND message_id IN (SELECT value FROM json_each(?)) RETURNING {COLUMNS}"
                )))
                .bind(&scope.account)
                .bind(&scope.environment)
                .bind(&thread_id)
                .bind(seen)
                .fetch_all(&mut *tx)
                .await?;
                Ok(rows.iter().map(entry).collect())
            })
        })
        .await
    }

    /// The thread's current full history lacks these accepted entries: the server took them and
    /// they are no longer queued (a run already consumed or removed them). Removes accepted
    /// entries of `thread_id` not in `present`.
    ///
    /// # Errors
    /// Returns the database error.
    pub async fn drop_accepted_missing<'a>(
        &self,
        thread_id: &str,
        present: impl IntoIterator<Item = &'a str>,
    ) -> Result<u64, sqlx::Error> {
        let present: Vec<&str> = present.into_iter().collect();
        let present = serde_json::to_string(&present).unwrap_or_else(|_| "[]".to_owned());
        let scope = self.scope.clone();
        let thread_id = thread_id.to_owned();
        self.durably(move |tx| {
            Box::pin(async move {
                Ok(sqlx::query(
                    "DELETE FROM outbox WHERE account = ? AND env = ? AND thread = ?
                       AND state = 'accepted'
                       AND message_id NOT IN (SELECT value FROM json_each(?))",
                )
                .bind(&scope.account)
                .bind(&scope.environment)
                .bind(&thread_id)
                .bind(present)
                .execute(&mut *tx)
                .await?
                .rows_affected())
            })
        })
        .await
    }
}

/// What a thread is doing when its entry goes, from the app's live thread state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnState {
    pub working: bool,
    pub active_run_id: Option<String>,
}

/// Why a local file could not be uploaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UploadFailure {
    /// The file is gone or unreadable, or the server refused it: the entry cannot go as written.
    Unavailable(String),
    /// The connection failed: try again later.
    Transient(String),
}

/// The network side of a delivery: the app's connection.
pub trait Transport: Sync {
    /// `orchestration.dispatchCommand`.
    fn dispatch(
        &self,
        command: conn_contract::OrchestrationV2Command,
    ) -> impl std::future::Future<Output = Result<Value, conn_client::ClientError>> + Send;

    /// Uploads a [`OutboxFile::Local`] and returns its `ChatAttachment`.
    fn upload(
        &self,
        file: &OutboxFile,
    ) -> impl std::future::Future<Output = Result<conn_contract::ChatAttachment, UploadFailure>> + Send;
}

/// Whether the server refused a message only because a voice call holds the thread. It records no
/// receipt for that, so the same command goes through later (`apps/server/docs/voice-calls.md`,
/// "Messages during a call").
fn held_by_call(cause: &Value) -> bool {
    let why = &cause[0]["error"]["cause"];
    why["_tag"] == "OrchestrationThreadInVoiceCallError" && why["retryable"] == true
}

/// How a `dispatchCommand` error settles an entry: only a server answer is terminal, and not the
/// one that a voice call holds the thread.
#[must_use]
pub fn delivery_of(result: &Result<Value, conn_client::ClientError>) -> Delivery {
    use conn_client::ClientError;
    match result {
        Ok(_) => Delivery::Accepted,
        Err(ClientError::Rpc(cause)) if held_by_call(cause) => Delivery::Held(
            "This thread is in a voice call. The message goes when the call has ended.".to_owned(),
        ),
        // The server answered with a refusal and keeps it in the receipt: these ids are spent.
        Err(err @ (ClientError::Rpc(_) | ClientError::Codec(_) | ClientError::InvalidUrl(_))) => {
            Delivery::Rejected(format!("The server refused this message: {err}"))
        }
        Err(err @ (ClientError::Connection(_) | ClientError::Closed | ClientError::Auth(_))) => {
            Delivery::NoAnswer(format!("No answer from the server: {err}"))
        }
    }
}

/// Builds the `message.dispatch` for `entry` as its thread is now.
///
/// # Errors
/// Returns the payload error.
pub fn command_for(
    entry: &OutboxEntry,
    attachments: &[conn_contract::ChatAttachment],
    turn: &TurnState,
) -> Result<conn_contract::OrchestrationV2Command, serde_json::Error> {
    let steer = match entry.intent {
        SendIntent::Steer => turn.active_run_id.as_deref(),
        SendIntent::Auto | SendIntent::Queue => None,
    };
    conn_client::commands::send_message_with_ids(
        &entry.thread_id,
        &entry.text,
        attachments,
        turn.working,
        steer,
        &conn_client::commands::MessageIds {
            command_id: entry.command_id.clone(),
            message_id: entry.message_id.clone(),
        },
    )
}

/// Sends `message_id` once: claims it (so a cancel or edit can no longer win), uploads its local
/// files, dispatches it with its ids within `timeout`, and records the outcome. `None` when it
/// was not claimable (cancelled, edited, not its thread's turn yet, already settled).
///
/// # Errors
/// Returns the database error. The entry then stays `Sending` until [`Outbox::recover`].
pub async fn deliver<T: Transport>(
    outbox: &Outbox,
    message_id: &str,
    turn: &TurnState,
    transport: &T,
    timeout: std::time::Duration,
) -> Result<Option<OutboxEntry>, sqlx::Error> {
    let Some(entry) = outbox.claim(message_id).await? else {
        return Ok(None);
    };
    let mut files = Vec::with_capacity(entry.files.len());
    let mut attachments = Vec::with_capacity(entry.files.len());
    let mut uploaded_any = false;
    for file in &entry.files {
        match file {
            OutboxFile::Uploaded { attachment } => {
                match conn_contract::from_json::<conn_contract::ChatAttachment>(attachment.clone())
                {
                    Ok(parsed) => attachments.push(parsed),
                    Err(_) => {
                        return outbox
                            .unsendable(
                                message_id,
                                "An attachment of this message cannot be read.".to_owned(),
                            )
                            .await;
                    }
                }
                files.push(file.clone());
            }
            OutboxFile::Local { name, .. } => match transport.upload(file).await {
                Ok(attachment) => {
                    uploaded_any = true;
                    files.push(OutboxFile::Uploaded {
                        attachment: conn_contract::to_json(&attachment),
                    });
                    attachments.push(attachment);
                }
                Err(UploadFailure::Unavailable(reason)) => {
                    // Never sent without it: the message waits for an edit or a discard.
                    return outbox
                        .unsendable(
                            message_id,
                            format!("Attachment {name} is unavailable: {reason}"),
                        )
                        .await;
                }
                Err(UploadFailure::Transient(reason)) => {
                    return outbox
                        .settle(
                            message_id,
                            Delivery::NoAnswer(format!("Could not upload {name}: {reason}")),
                        )
                        .await;
                }
            },
        }
    }
    if uploaded_any && outbox.set_uploaded(message_id, &files).await.is_err() {
        return Ok(None);
    }
    let command = match command_for(&entry, &attachments, turn) {
        Ok(command) => command,
        Err(err) => {
            return outbox
                .unsendable(message_id, format!("Could not build the message: {err}"))
                .await;
        }
    };
    let result = match tokio::time::timeout(timeout, transport.dispatch(command)).await {
        Ok(result) => result,
        Err(_) => Err(conn_client::ClientError::Connection(format!(
            "no answer in {}s",
            timeout.as_secs()
        ))),
    };
    outbox.settle(message_id, delivery_of(&result)).await
}

/// The message ids among `pending` that the thread's own rows already show: its sent or queued
/// user message (`turn-item:<messageId>`, or a queued row naming the message).
#[must_use]
pub fn seen_message_ids(
    entries: &[conn_state::TimelineEntry],
    pending: &[OutboxEntry],
) -> Vec<String> {
    if pending.is_empty() {
        return Vec::new();
    }
    let mut shown = std::collections::HashSet::new();
    for entry in entries.iter().rev() {
        match entry {
            conn_state::TimelineEntry::User { id, .. } => {
                if let Some(message) = id.strip_prefix("turn-item:") {
                    shown.insert(message);
                }
            }
            conn_state::TimelineEntry::QueuedUser { id, message_id, .. } => {
                shown.insert(message_id.as_str());
                if let Some(message) = id.strip_prefix("turn-item:") {
                    shown.insert(message);
                }
            }
            _ => {}
        }
    }
    pending
        .iter()
        .filter(|entry| shown.contains(entry.message_id.as_str()))
        .map(|entry| entry.message_id.clone())
        .collect()
}

/// Each thread's first entry that is not accepted, in send order.
fn heads(entries: &[OutboxEntry]) -> Vec<OutboxEntry> {
    let mut seen = std::collections::HashSet::new();
    entries
        .iter()
        .filter(|entry| entry.state != OutboxState::Accepted)
        .filter(|entry| seen.insert(entry.thread_id.clone()))
        .cloned()
        .collect()
}

#[cfg(test)]
#[path = "outbox/tests.rs"]
mod tests;
