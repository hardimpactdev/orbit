//! The ordinary public Task cancel admitted by PHP and settled on the same Gateway SQLite file.

use std::{
    ffi::CStr,
    fs::{self, File, Metadata},
    io,
    net::IpAddr,
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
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

use crate::{firewall_ingress, firewall_notices, unix_descriptor};

const QUALIFICATION: &str =
    include_str!("../../../apps/gateway/resources/tasks/cancel-qualification.sql");
const MESSAGE_LIMIT: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Identity {
    device: u64,
    inode: u64,
}

impl From<&Metadata> for Identity {
    fn from(file: &Metadata) -> Self {
        Self {
            device: file.dev(),
            inode: file.ino(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StorePin {
    device: String,
    inode: String,
}

impl StorePin {
    fn identity(&self) -> Option<Identity> {
        fn decimal(value: &str) -> Option<u64> {
            value
                .bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| value.parse().ok())
                .flatten()
        }
        let inode = decimal(&self.inode)?;
        (inode != 0).then_some(Identity {
            device: decimal(&self.device)?,
            inode,
        })
    }
}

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
    connection: Mutex<Option<PoolConnection<Sqlite>>>,
}

impl Writer {
    async fn open(main: &Path) -> laravel::Result<Self> {
        let metadata = canonical_file(main)?;
        let identity = Identity::from(&metadata);
        let mut connection = laravel::db::connection_for::<Sqlite>("gateway")?
            .acquire()
            .await?;
        if !matches_open_writer(&mut connection, main, identity).await? {
            return Err(unqualified().into());
        }
        if trace_enabled() {
            install_trace(&mut connection).await?;
        }
        Ok(Self {
            main: main.to_path_buf(),
            identity,
            connection: Mutex::new(Some(connection)),
        })
    }

    async fn record(&self, request: &Request) -> Answer {
        if request.store.identity() != Some(self.identity) {
            return Answer::StoreMismatch;
        }
        let mut retained = self.connection.lock().await;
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

async fn matches_open_writer(
    connection: &mut SqliteConnection,
    main: &Path,
    identity: Identity,
) -> sqlx::Result<bool> {
    let mut handle = connection.lock_handle().await?;
    let db = handle.as_raw_handle().as_ptr();
    let mut moved = 1;
    // The VFS checks whether this SQLite handle's opened main file still has the configured identity.
    let filename = unsafe {
        let filename = libsqlite3_sys::sqlite3_db_filename(db, c"main".as_ptr());
        if filename.is_null()
            || libsqlite3_sys::sqlite3_db_readonly(db, c"main".as_ptr()) != 0
            || libsqlite3_sys::sqlite3_file_control(
                db,
                c"main".as_ptr(),
                libsqlite3_sys::SQLITE_FCNTL_HAS_MOVED,
                (&raw mut moved).cast(),
            ) != libsqlite3_sys::SQLITE_OK
            || moved != 0
        {
            return Ok(false);
        }
        CStr::from_ptr(filename)
    };
    let same_file = filename.to_bytes() == main.as_os_str().as_bytes()
        && canonical_file(main).is_ok_and(|file| Identity::from(&file) == identity);
    if !same_file {
        return Ok(false);
    }
    Ok(fs::read_dir("/proc/self/fd").is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let path = entry.path();
            fs::read_link(&path).is_ok_and(|opened| opened == main)
                && fs::metadata(path).is_ok_and(|opened| Identity::from(&opened) == identity)
        })
    }))
}

fn canonical_file(path: &Path) -> io::Result<Metadata> {
    let file = fs::symlink_metadata(path)?;
    if path.is_absolute() && file.is_file() && fs::canonicalize(path)? == path {
        Ok(file)
    } else {
        Err(unqualified())
    }
}

fn unqualified() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "incompatible Task cancel lock or Gateway store",
    )
}

fn verify_lock(file: &File, lock_root: &Path, group: i64) -> io::Result<()> {
    let directory = fs::symlink_metadata(lock_root)?;
    let owner = unix_descriptor::owner();
    if !lock_root.is_absolute()
        || !directory.is_dir()
        || directory.uid() != owner
        || directory.mode() & 0o777 != 0o700
        || fs::canonicalize(lock_root)? != lock_root
    {
        return Err(unqualified());
    }
    let written = file.metadata()?;
    let canonical = canonical_file(&lock_root.join(format!("task-{group}.lock")))?;
    if !written.is_file()
        || written.uid() != owner
        || written.mode() & 0o777 != 0o600
        || written.nlink() != 1
        || Identity::from(&written) != Identity::from(&canonical)
    {
        return Err(unqualified());
    }
    // fdinfo lists flocks attached to this open file description, including after descriptor transfer.
    // Probing flock with LOCK_EX would also accept a caller's unlocked descriptor by acquiring a new lock.
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    let locked = info
        .lines()
        .filter_map(|line| line.strip_prefix("lock:"))
        .any(|line| {
            let parts: Vec<_> = line.split_whitespace().collect();
            matches!(
                parts.as_slice(),
                [_, "FLOCK", "ADVISORY", "WRITE", _, _, "0", "EOF"]
            )
        });
    if locked { Ok(()) } else { Err(unqualified()) }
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
    let node: Option<i64> = sqlx::query_scalar(
        "SELECT node_id FROM node_roles WHERE role = 'swamp'
        AND status IN ('active', 'provisioning') LIMIT 1",
    )
    .fetch_optional(&mut *db)
    .await?;
    if node != Some(request.node_id) {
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
    let created_notice = firewall_notices::operation_snapshot(db, id, true).await?;
    let state = json!({"swamp_start": {"key": format!("operation:{id}"), "workflow": "operation-task-cancel"},
        "task_cancel_writer": "rust"}).to_string();
    sqlx::query("UPDATE operations SET status = 'succeeded', sequence = 2, state = ?, result = ?, lock_key = NULL,
        started_at = datetime('now'), finished_at = datetime('now'), updated_at = datetime('now') WHERE id = ?")
        .bind(state).bind(result).bind(id).execute(&mut *db).await?;
    let updated_notice = firewall_notices::operation_snapshot(db, id, false).await?;
    sqlx::query("UPDATE tasks SET taskable_type = NULL, taskable_id = NULL, status = 'cancelled',
        ended_at = COALESCE(ended_at, datetime('now')), settled_at = datetime('now'), reserved_at = NULL,
        capacity_wait_reason = NULL, updated_at = datetime('now') WHERE id = ?")
        .bind(group).execute(&mut *db).await?;
    sqlx::query("UPDATE tasks SET status = 'cancelled', settled_at = datetime('now'), updated_at = datetime('now')
        WHERE parent_id = ? AND status NOT IN ('completed', 'failed', 'cancelled')")
        .bind(group).execute(&mut *db).await?;
    sqlx::query("INSERT INTO rust_task_cancel_effects (operation_id, group_id, created_notice_id, updated_notice_id)
        VALUES (?, ?, ?, ?)").bind(id).bind(group).bind(created_notice).bind(updated_notice).execute(&mut *db).await?;
    Ok(Answer::Created { id })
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
    verify_lock(&lock, lock_root, request.group_id)?;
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
                let writer = Arc::new(
                    app.scope(async || Writer::open(main).await)
                        .await
                        .map_err(io::Error::other)?,
                );
                let (listener, _guard) = firewall_ingress::bind_private(socket)?;
                let lock_root = Arc::new(lock_root);
                loop {
                    let (stream, _) = listener.accept().await?;
                    tokio::spawn(serve_one(stream, writer.clone(), lock_root.clone()));
                }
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

fn trace_enabled() -> bool {
    std::env::var_os("SPIKE_TRACE_TASK_CANCEL").is_some()
}

async fn install_trace(connection: &mut SqliteConnection) -> sqlx::Result<()> {
    let mut handle = connection.lock_handle().await?;
    // Only the unexpanded, server-owned SQL is printed. Bound input, keys and results stay in SQLite.
    unsafe {
        libsqlite3_sys::sqlite3_trace_v2(
            handle.as_raw_handle().as_ptr(),
            libsqlite3_sys::SQLITE_TRACE_STMT as u32,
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
