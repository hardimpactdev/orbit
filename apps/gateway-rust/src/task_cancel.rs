//! The ordinary public Task cancel admitted by PHP and settled on the same Gateway SQLite file.

use std::{
    ffi::CStr,
    fs::File,
    io,
    net::IpAddr,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use laravel::{
    Application,
    db::sqlx::{self, Connection, Sqlite, SqliteConnection, pool::PoolConnection},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::Mutex,
};

use crate::writable_gateway::{
    Identity, StorePin, canonical_file, matches_open_writer, unqualified, verify_lock,
};
use crate::{firewall_ingress, firewall_notices, unix_descriptor};

const QUALIFICATION: &str =
    include_str!("../../../apps/gateway/resources/tasks/cancel-qualification.sql");
const MESSAGE_LIMIT: usize = 4096;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    group_id: i64,
    project_id: i64,
    node_id: i64,
    version: i64,
    caller: String,
    request_id: String,
    peer: IpAddr,
    key: String,
    fingerprint: String,
    store: StorePin,
}

impl Request {
    fn valid(&self) -> bool {
        self.group_id > 0
            && self.project_id > 0
            && self.node_id > 0
            && self.version == 1
            && !self.caller.is_empty()
            && self.caller.len() <= 512
            && uuid::Uuid::parse_str(&self.request_id).is_ok()
            && (1..=128).contains(&self.key.len())
            && self
                .key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
            && self.fingerprint.len() == 64
            && self.fingerprint.bytes().all(|b| b.is_ascii_hexdigit())
    }
}

#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Answer {
    Created { id: i64 },
    Replay { id: i64 },
    IdempotencyConflict,
    VersionDeprecated,
    ScopeChanged,
    StoreMismatch,
    InvalidRequest,
    WriteFailed,
}

struct Writer {
    main: PathBuf,
    identity: Identity,
    pool: laravel::db::Connection<Sqlite>,
    connection: Mutex<Option<PoolConnection<Sqlite>>>,
}

impl Writer {
    async fn open(main: &Path) -> laravel::Result<Self> {
        let metadata = canonical_file(main)?;
        let identity = Identity::from(&metadata);
        let pool = laravel::db::connection_for::<Sqlite>("gateway")?;
        let connection = Self::connect(&pool, main, identity).await?;
        Ok(Self {
            main: main.to_path_buf(),
            identity,
            pool,
            connection: Mutex::new(Some(connection)),
        })
    }

    /// One connection of the writer's pool, proven to be the open writable `main` before any SQL runs on it.
    async fn connect(
        pool: &laravel::db::Connection<Sqlite>,
        main: &Path,
        identity: Identity,
    ) -> laravel::Result<PoolConnection<Sqlite>> {
        let mut connection = pool.acquire().await?;
        if !matches_open_writer(&mut connection, main, identity).await? {
            return Err(unqualified().into());
        }
        if trace_enabled() {
            install_trace(&mut connection).await?;
        }
        Ok(connection)
    }

    async fn record(&self, request: &Request) -> Answer {
        if request.store.identity() != Some(self.identity) {
            return Answer::StoreMismatch;
        }
        let mut retained = self.connection.lock().await;
        // A failed write closed the last connection: open another, proven the same writer, instead of failing every later cancel.
        if retained.is_none() {
            match Self::connect(&self.pool, &self.main, self.identity).await {
                Ok(connection) => *retained = Some(connection),
                Err(error) => {
                    tracing::error!(
                        request_id = request.request_id,
                        "Task cancel writer could not reopen: {error}"
                    );
                    return Answer::WriteFailed;
                }
            }
        }
        let Some(connection) = retained.as_mut() else {
            return Answer::WriteFailed;
        };
        match matches_open_writer(connection, &self.main, self.identity).await {
            Ok(true) => {}
            _ => return Answer::StoreMismatch,
        }
        match transaction(connection, request).await {
            Ok(answer) => answer,
            Err(error) => {
                tracing::error!(
                    request_id = request.request_id,
                    "Task cancel writer failed: {error}"
                );
                // A failed commit or rollback must leave no queued SQLite work behind the shared flock.
                if let Some(connection) = retained.take() {
                    let _ = connection.close().await;
                }
                Answer::WriteFailed
            }
        }
    }
}

async fn transaction(connection: &mut SqliteConnection, request: &Request) -> sqlx::Result<Answer> {
    let mut tx = connection.begin_with("BEGIN IMMEDIATE").await?;
    match record(&mut tx, request).await {
        Ok(answer @ Answer::Created { .. }) => {
            tx.commit().await?;
            Ok(answer)
        }
        result => {
            tx.rollback().await?;
            match result {
                Err(sqlx::Error::Database(ref error))
                    if error.message() == "operation.version_deprecated" =>
                {
                    Ok(Answer::VersionDeprecated)
                }
                other => other,
            }
        }
    }
}

async fn record(db: &mut SqliteConnection, request: &Request) -> sqlx::Result<Answer> {
    let saved = sqlx::query_as::<_, (i64, Option<String>)>(
        "SELECT id, idempotency_fingerprint FROM operations WHERE kind = 'tasks.cancel' AND idempotency_key = ?",
    ).bind(&request.key).fetch_optional(&mut *db).await?;
    let saved = match saved {
        Some(_) => saved,
        None => {
            sqlx::query_as(
                "SELECT o.id, a.fingerprint FROM operation_idempotency_aliases a
            JOIN operations o ON o.id = a.operation_id WHERE a.kind = 'tasks.cancel' AND a.key = ?",
            )
            .bind(&request.key)
            .fetch_optional(&mut *db)
            .await?
        }
    };
    if let Some((id, fingerprint)) = saved {
        return Ok(
            if fingerprint.as_deref() == Some(request.fingerprint.as_str()) {
                Answer::Replay { id }
            } else {
                Answer::IdempotencyConflict
            },
        );
    }

    let qualified: bool = sqlx::query_scalar(QUALIFICATION)
        .bind(request.group_id)
        .bind(request.project_id)
        .fetch_one(&mut *db)
        .await?;
    if !qualified {
        return Ok(Answer::ScopeChanged);
    }
    let version_closed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM deprecated_operation_versions
        WHERE kind = 'tasks.cancel' AND version = ?)",
    )
    .bind(request.version)
    .fetch_one(&mut *db)
    .await?;
    if version_closed {
        return Ok(Answer::VersionDeprecated);
    }
    // The cancel records on the serving Gateway's Node: no Swamp Node takes part.
    let gateway: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM node_roles r JOIN nodes n ON n.id = r.node_id
        WHERE r.node_id = ? AND r.role = 'gateway' AND r.status = 'active' AND n.status = 'active')",
    )
    .bind(request.node_id)
    .fetch_one(&mut *db)
    .await?;
    if !gateway {
        return Ok(Answer::ScopeChanged);
    }

    let group = request.group_id;
    let input = json!({"group_id": group, "project_id": request.project_id, "instance_id": null})
        .to_string();
    let result = json!({"group_id": group, "instance_id": null, "released": true}).to_string();
    let id: i64 = sqlx::query_scalar("INSERT INTO operations (kind, target_type, target_id, node_id, lock_key,
        input, state, status, sequence, attempts, triggered_by, request_id, idempotency_key, idempotency_fingerprint,
        operation_version, child_versions, created_at, updated_at)
        VALUES ('tasks.cancel', 'task_group', ?, ?, ?, ?, '[]', 'queued', 1, 0, ?, ?, ?, ?, ?, '[]', datetime('now'), datetime('now'))
        RETURNING id")
        .bind(group).bind(request.node_id).bind(format!("task_group:{group}")).bind(input)
        .bind(&request.caller).bind(&request.request_id).bind(&request.key).bind(&request.fingerprint)
        .bind(request.version).fetch_one(&mut *db).await?;
    let created_notice = operation_snapshot(db, id, true).await?;
    let state = json!({"engine": {"owner": "rust", "local_plan": "tasks.cancel"},
        "task_cancel_writer": "rust"})
    .to_string();
    sqlx::query("UPDATE operations SET status = 'succeeded', sequence = 2, state = ?, result = ?, lock_key = NULL,
        started_at = datetime('now'), finished_at = datetime('now'), updated_at = datetime('now') WHERE id = ?")
        .bind(state).bind(result).bind(id).execute(&mut *db).await?;
    let updated_notice = operation_snapshot(db, id, false).await?;
    sqlx::query("UPDATE tasks SET taskable_type = NULL, taskable_id = NULL, status = 'cancelled',
        ended_at = COALESCE(ended_at, datetime('now')), settled_at = datetime('now'), reserved_at = NULL,
        capacity_wait_reason = NULL, auto_queued_at = NULL, updated_at = datetime('now') WHERE id = ?")
        .bind(group).execute(&mut *db).await?;
    sqlx::query("UPDATE tasks SET status = 'cancelled', settled_at = datetime('now'), updated_at = datetime('now')
        WHERE parent_id = ? AND status NOT IN ('completed', 'failed', 'cancelled')")
        .bind(group).execute(&mut *db).await?;
    sqlx::query("INSERT INTO rust_task_cancel_effects (operation_id, group_id, created_notice_id, updated_notice_id)
        VALUES (?, ?, ?, ?)").bind(id).bind(group).bind(created_notice).bind(updated_notice).execute(&mut *db).await?;
    Ok(Answer::Created { id })
}

async fn operation_snapshot(
    db: &mut SqliteConnection,
    id: i64,
    created: bool,
) -> sqlx::Result<i64> {
    let result = sqlx::query(firewall_notices::OPERATION_SNAPSHOT)
        .bind(if created {
            "operation.created"
        } else {
            "operation.updated"
        })
        .bind(true)
        .bind(id)
        .execute(db)
        .await?;
    Ok(result.last_insert_rowid())
}

async fn receive(stream: &mut UnixStream, lock_root: &Path) -> io::Result<(File, Request)> {
    let lock = File::from(unix_descriptor::receive(stream).await?);
    let mut frame = Vec::new();
    BufReader::new(stream)
        .take((MESSAGE_LIMIT + 1) as u64)
        .read_until(b'\n', &mut frame)
        .await?;
    if frame.last() != Some(&b'\n') || frame.len() > MESSAGE_LIMIT {
        return Err(unqualified());
    }
    let request: Request = serde_json::from_slice(&frame)?;
    if !request.valid() {
        return Err(unqualified());
    }
    verify_lock(&lock, lock_root, &format!("task-{}.lock", request.group_id))?;
    Ok((lock, request))
}

async fn serve_one(mut stream: UnixStream, writer: Arc<Writer>, lock_root: Arc<PathBuf>) {
    let reply = match tokio::time::timeout(Duration::from_secs(5), receive(&mut stream, &lock_root))
        .await
    {
        Ok(Ok((lock, request))) => {
            if trace_enabled() {
                eprintln!(
                    "task-cancel-private {} {}",
                    request.request_id, request.peer
                );
            }
            // This task finishes the transaction even if the request socket closes. Commit or rollback
            // (including closing a failed connection) has completed before this file description closes.
            let answer = writer.record(&request).await;
            drop(lock);
            answer
        }
        _ => Answer::InvalidRequest,
    };
    if let Ok(mut json) = serde_json::to_vec(&reply) {
        json.push(b'\n');
        let _ = tokio::time::timeout(Duration::from_secs(1), stream.write_all(&json)).await;
    }
}

pub(crate) fn serve(
    app: io::Result<Application>,
    socket: &Path,
    main: &Path,
    lock_root: PathBuf,
) -> ExitCode {
    let started = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .and_then(|runtime| {
            runtime.block_on(async {
                let app = app?;
                app.boot().await.map_err(io::Error::other)?;
                app.scope(async || listen(socket, main, lock_root).await)
                    .await
            })
        });
    match started {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("private Task cancellation listener: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Serves the private exchange on `socket` for the open writer of `main`, inside a booted app's scope, until the listener
/// fails. The engine worker runs it beside its own work (`ORBIT_RUST_TASK_CANCEL_SOCKET`); `serve` runs it alone.
pub(crate) async fn listen(socket: &Path, main: &Path, lock_root: PathBuf) -> io::Result<()> {
    let writer = Arc::new(Writer::open(main).await.map_err(io::Error::other)?);
    let (listener, _guard) = firewall_ingress::bind_private(socket)?;
    let lock_root = Arc::new(lock_root);
    loop {
        let (stream, _) = listener.accept().await?;
        tokio::spawn(serve_one(stream, writer.clone(), lock_root.clone()));
    }
}

fn trace_enabled() -> bool {
    std::env::var_os("SPIKE_TRACE_TASK_CANCEL").is_some()
}

async fn install_trace(connection: &mut SqliteConnection) -> sqlx::Result<()> {
    let mut handle = connection.lock_handle().await?;
    // Only the unexpanded, server-owned SQL is printed. Bound input, keys and results stay in SQLite.
    unsafe {
        libsqlite3_sys::sqlite3_trace_v2(
            handle.as_raw_handle().as_ptr(),
            libsqlite3_sys::SQLITE_TRACE_STMT,
            Some(trace_statement),
            std::ptr::null_mut(),
        );
    }
    Ok(())
}

unsafe extern "C" fn trace_statement(
    _: u32,
    _: *mut libc::c_void,
    statement: *mut libc::c_void,
    _: *mut libc::c_void,
) -> i32 {
    let sql = unsafe { libsqlite3_sys::sqlite3_sql(statement.cast()) };
    if !sql.is_null() {
        eprintln!(
            "task-cancel-sql {}",
            unsafe { CStr::from_ptr(sql) }
                .to_string_lossy()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
    0
}

#[cfg(test)]
mod tests;
