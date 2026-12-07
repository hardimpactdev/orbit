//! `database.import`: one caller's PostgreSQL dump loaded into one empty managed database, as the database's owner,
//! through sqlx. Ported from the old Orbit agent's `sql_load.rs` (`database.dump.load.start` and `.read`) on
//! `feat/gateway-rust-migration`, without MySQL.
//!
//! Two actions, so that a long load never holds an action request:
//!
//! - `database.import` (short): checks the input, logs in as the owner, proves the database is the one Orbit recorded
//!   and empty, opens the dump in the Gateway's JetStream object store, and only then answers `loading`. The load runs
//!   on its own thread, keyed by the import key. A refusal before the load answers at once as a finished result.
//! - `database.import_read`: answers `running`, `finished` with the result, or `lost` when no agent holds the load (the
//!   agent restarted mid-load).
//!
//! The dump streams from the object store through the statement splitter into the session: no copy is held in memory
//! or written to disk. Its size and SHA-256 must match what the Gateway admitted; a mismatch at the end fails the load
//! before the commit. The load is one transaction with a hard limit of 3600 seconds, its rollback and recount included,
//! so it always ends with a result. The result carries counts and an error code and line, never names, text or data.

use std::collections::HashMap;
use std::io::{BufReader, Read};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::postgres::PgConnection;
use sqlx::{AssertSqlSafe, Connection as _};
use tokio::io::AsyncReadExt as _;
use zeroize::Zeroize as _;

use super::super::{Context, Nats};
use super::dump::{Item, Refusal, Source, Splitter};
use super::{session, valid_name};

/// The largest dump the Gateway may store for one import, compressed or not.
pub const DUMP_MAX: u64 = 4 * 1024 * 1024 * 1024;
/// The load's hard limit from its start, rollback and recount included.
const LOAD_LIMIT: Duration = Duration::from_secs(3600);
/// The part of the limit kept for the rollback and the recount.
const RECOUNT: Duration = Duration::from_secs(60);
/// How long one check (the login, a count, the dump's open) may take.
const CHECK: Duration = Duration::from_secs(10);
/// How long the start waits for the checks before the load: below the Gateway's 30-second action timeout.
const START_WAIT: Duration = Duration::from_secs(20);
/// After the hard limit, a load without a result is lost.
const LOST_AFTER: Duration = Duration::from_secs(120);
/// How long a finished result stays.
const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);
/// PostgreSQL's statement cap (one protocol message is at most 1 GB).
const PG_CAP: usize = 256 * 1024 * 1024;
/// How many object chunks wait between the download and the load.
const CHUNKS: usize = 16;
const CHUNK: usize = 1 << 20;

/// Where the Gateway put the dump: an object in a JetStream object store, its size and its SHA-256 (hex).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DumpObject {
    bucket: String,
    name: String,
    size: u64,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartInput {
    import: String,
    /// The server's private address (`session::address`).
    address: String,
    database: String,
    username: String,
    password: String,
    dump: DumpObject,
}

impl Drop for StartInput {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {
    import: String,
}

/// The load's public result, as Orbit's import line had it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct Answer {
    outcome: &'static str,
    database_state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes_read: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tables: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl Answer {
    fn refused(outcome: &'static str) -> Self {
        Self {
            outcome,
            database_state: "unchanged",
            exit_code: None,
            bytes_read: None,
            tables: None,
            error: None,
        }
    }

    fn not_empty(tables: i64) -> Self {
        Self {
            tables: Some(tables),
            ..Self::refused("not_empty")
        }
    }

    fn json(&self) -> Value {
        json!(self)
    }
}

fn file_refused() -> Answer {
    Answer::refused("file_refused")
}

fn login_failed() -> Answer {
    Answer::refused("login_failed")
}

/// One running or finished load in this agent.
struct Load {
    result: Mutex<Option<Value>>,
    hard: Instant,
    abandoned: AtomicBool,
}

static LOADS: LazyLock<Mutex<HashMap<String, Arc<Load>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

enum Begin {
    Loading,
    Refused(Answer),
}

/// An import key: the 32 lowercase hex digits the Gateway gave the import.
fn valid_key(key: &str) -> bool {
    key.len() == 32 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A JetStream bucket name (`<prefix>-database-dumps-<node>`); its stream `OBJ_<bucket>` stays within the server's
/// 255-byte name limit.
fn valid_bucket(bucket: &str) -> bool {
    (1..=251).contains(&bucket.len())
        && bucket
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Orbit's dump file name rule (`DatabaseImport::PATH`, one path part): letters, digits, `_`, `.` and `-`, ending in
/// `.sql` or `.sql.gz`.
fn valid_object(name: &str) -> bool {
    (1..=255).contains(&name.len())
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        && name
            .strip_suffix(".sql")
            .or_else(|| name.strip_suffix(".sql.gz"))
            .is_some_and(|stem| !stem.is_empty())
}

fn valid_sha256(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn check(input: &StartInput) -> Result<(), String> {
    let dump = &input.dump;
    if !valid_key(&input.import) {
        return Err("params.import must be 32 lowercase hex digits".into());
    }
    session::address(&json!({"address": input.address}))?;
    if !valid_name(&input.database) {
        return Err("params.database is not a valid name".into());
    }
    if !valid_name(&input.username) || input.username == "postgres" {
        return Err("params.username is not a valid login".into());
    }
    if !session::valid_password(&input.password) {
        return Err("params.password must be one line of at most 1024 bytes".into());
    }
    if !valid_bucket(&dump.bucket) || !valid_object(&dump.name) || !valid_sha256(&dump.sha256) {
        return Err("params.dump is not one object with its SHA-256".into());
    }
    if dump.size == 0 || dump.size > DUMP_MAX {
        return Err(format!(
            "database.import_too_large: a dump holds 1 to {DUMP_MAX} bytes"
        ));
    }
    Ok(())
}

fn state_dir(ctx: &Context) -> PathBuf {
    Path::new(&ctx.roles.state).join("database-imports")
}

fn state_file(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.json"))
}

/// Starts one load. A refusal before the load (the login, the database's identity, a database with tables, the dump)
/// answers here as a finished result with `database_state: unchanged`; otherwise the answer is `{"state": "loading"}`.
pub fn start(ctx: &Context, params: &Value) -> Result<Value, String> {
    let input: StartInput = serde_json::from_value(params.clone()).map_err(|_| {
        "params must hold import, address, database, username, password and dump".to_string()
    })?;
    check(&input)?;
    let nats = ctx
        .nats
        .clone()
        .ok_or("the agent has no NATS connection for the dump")?;
    let dir = state_dir(ctx);
    if LOADS
        .lock()
        .map_err(|_| busy())?
        .contains_key(&input.import)
        || state_file(&dir, &input.import).exists()
    {
        return Ok(json!({"state": "loading"}));
    }
    prune(&dir);
    let load = Arc::new(Load {
        result: Mutex::new(None),
        hard: Instant::now() + LOAD_LIMIT,
        abandoned: AtomicBool::new(false),
    });
    let key = input.import.clone();
    LOADS
        .lock()
        .map_err(|_| busy())?
        .insert(key.clone(), Arc::clone(&load));
    let (sender, receiver) = mpsc::channel();
    let worker = Arc::clone(&load);
    let address = session::address(&json!({"address": input.address}))?;
    let options = session::options(
        ctx,
        address,
        &input.username,
        &input.password,
        &input.database,
        None,
    );
    let thread_key = key.clone();
    let spawned = std::thread::Builder::new()
        .name("database-import".to_owned())
        .spawn(move || {
            let answer = run_load(&input, &options, &nats, &sender, &worker);
            drop(options);
            record(&dir, &thread_key, &worker, &answer);
        });
    if spawned.is_err() {
        LOADS.lock().map_err(|_| busy())?.remove(&key);
        return Err("database.import_start_failed: the load thread could not start".into());
    }
    match receiver.recv_timeout(START_WAIT) {
        Ok(Begin::Loading) => Ok(json!({"state": "loading"})),
        Ok(Begin::Refused(answer)) => Ok(json!({"state": "finished", "result": answer.json()})),
        Err(_) => {
            load.abandoned.store(true, Ordering::SeqCst);
            Err("database.import_login_failed: the load's checks did not end in time".into())
        }
    }
}

/// Reads one load: `running`, `finished` with its result, or `lost`.
pub fn read(ctx: &Context, params: &Value) -> Result<Value, String> {
    let input: ReadInput = serde_json::from_value(params.clone())
        .map_err(|_| "params must hold only the import key".to_string())?;
    if !valid_key(&input.import) {
        return Err("params.import must be 32 lowercase hex digits".into());
    }
    let held = LOADS
        .lock()
        .map_err(|_| busy())?
        .get(&input.import)
        .cloned();
    if let Some(load) = held {
        if let Some(result) = load.result.lock().map_err(|_| busy())?.clone() {
            return Ok(json!({"state": "finished", "result": result}));
        }
        if Instant::now() < load.hard + LOST_AFTER {
            return Ok(json!({"state": "running"}));
        }
        return Ok(json!({"state": "lost"}));
    }
    match std::fs::read(state_file(&state_dir(ctx), &input.import))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    {
        Some(result) if result.is_object() => Ok(json!({"state": "finished", "result": result})),
        _ => Ok(json!({"state": "lost"})),
    }
}

fn busy() -> String {
    "database.import_state_unavailable: the load registry is unavailable".into()
}

/// Keeps the result in memory and on disk (root only), for a read after an agent restart.
fn record(dir: &Path, key: &str, load: &Load, answer: &Answer) {
    let value = answer.json();
    if let Ok(mut slot) = load.result.lock() {
        *slot = Some(value.clone());
    }
    let _ = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir);
    let temporary = dir.join(format!("{key}.json.tmp"));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut file| std::io::Write::write_all(&mut file, value.to_string().as_bytes()))
        .and_then(|()| std::fs::rename(&temporary, state_file(dir, key)));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
}

/// Removes finished results older than a week.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > KEEP);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The dump as the object store streams it: chunks from a download thread, checked against the admitted size and
/// SHA-256. A mismatch is a read error at the end, before the load commits.
struct ObjectReader {
    chunks: mpsc::Receiver<Result<Vec<u8>, ()>>,
    current: Vec<u8>,
    at: usize,
    size: u64,
    sha256: String,
    seen: u64,
    digest: Sha256,
    /// The end was reached and checked.
    done: bool,
    read: Arc<AtomicU64>,
}

impl Read for ObjectReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.at >= self.current.len() {
            match self.chunks.recv() {
                Ok(Ok(chunk)) => {
                    self.seen += chunk.len() as u64;
                    if self.seen > self.size {
                        return Err(std::io::Error::other("the dump is larger than admitted"));
                    }
                    self.digest.update(&chunk);
                    self.current = chunk;
                    self.at = 0;
                }
                Ok(Err(())) => return Err(std::io::Error::other("the dump download failed")),
                Err(_) if self.done => return Ok(0),
                Err(_) => {
                    let digest: String = std::mem::take(&mut self.digest)
                        .finalize()
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect();
                    if self.seen != self.size || digest != self.sha256 {
                        return Err(std::io::Error::other("the dump does not match its digest"));
                    }
                    self.done = true;
                    return Ok(0);
                }
            }
        }
        let n = buf.len().min(self.current.len() - self.at);
        buf[..n].copy_from_slice(&self.current[self.at..self.at + n]);
        self.at += n;
        self.read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// Opens the object on the agent's runtime and streams it from a thread of its own. Answers once the object is open
/// and its size is the admitted one.
fn open_object(nats: &Nats, dump: &DumpObject) -> Result<(ObjectReader, Arc<AtomicU64>), ()> {
    let (opened, open_result) = mpsc::channel();
    let (sender, chunks) = mpsc::sync_channel(CHUNKS);
    let client = nats.client.clone();
    let runtime = nats.runtime.clone();
    let (bucket, name, size) = (dump.bucket.clone(), dump.name.clone(), dump.size);
    std::thread::Builder::new()
        .name("database-dump".to_owned())
        .spawn(move || {
            runtime.block_on(async move {
                let open = async {
                    let store = async_nats::jetstream::new(client)
                        .get_object_store(&bucket)
                        .await
                        .ok()?;
                    let object = store.get(&name).await.ok()?;
                    (object.info.size as u64 == size).then_some(object)
                };
                let Ok(Some(mut object)) = tokio::time::timeout(CHECK, open).await else {
                    let _ = opened.send(false);
                    return;
                };
                if opened.send(true).is_err() {
                    return;
                }
                loop {
                    let mut chunk = vec![0u8; CHUNK];
                    match object.read(&mut chunk).await {
                        Ok(0) => return,
                        Ok(n) => {
                            chunk.truncate(n);
                            // A blocking send on this thread of its own; the load stops reading when it ends.
                            if sender.send(Ok(chunk)).is_err() {
                                return;
                            }
                        }
                        Err(_) => {
                            let _ = sender.send(Err(()));
                            return;
                        }
                    }
                }
            });
        })
        .map_err(drop)?;
    if open_result.recv_timeout(CHECK + Duration::from_secs(1)) != Ok(true) {
        return Err(());
    }
    let read = Arc::new(AtomicU64::new(0));
    Ok((
        ObjectReader {
            chunks,
            current: Vec::new(),
            at: 0,
            size: dump.size,
            sha256: dump.sha256.clone(),
            seen: 0,
            digest: Sha256::new(),
            done: false,
            read: Arc::clone(&read),
        },
        read,
    ))
}

/// What the owner's session proved about the database: the database OID and the postmaster start.
struct Identity {
    binding: String,
}

/// The owner is the recorded owner, logged in to the recorded database; it holds no wider right: the database's owner
/// (`datdba`) is this role, which has no superuser, create, role, replication or row-security bypass right and is a
/// member of no role (so no `SET ROLE` reaches `pg_execute_server_program` or `pg_read_server_files`).
async fn identity(connection: &mut PgConnection, owner: &str, database: &str) -> Option<Identity> {
    let row = sqlx::query_as::<_, (String, String, i64, bool, bool, bool, i64)>(
        "SELECT current_user::text, current_database()::text, d.oid::int8, d.datdba = r.oid,
                NOT (r.rolsuper OR r.rolcreatedb OR r.rolcreaterole OR r.rolreplication OR r.rolbypassrls),
                NOT EXISTS (SELECT FROM pg_catalog.pg_auth_members m WHERE m.member = r.oid),
                (extract(epoch FROM pg_catalog.pg_postmaster_start_time()) * 1000000)::int8
         FROM pg_catalog.pg_database d JOIN pg_catalog.pg_roles r ON r.rolname = current_user
         WHERE d.datname = current_database()",
    )
    .fetch_optional(connection)
    .await
    .ok()??;
    let (user, name, oid, owns, plain, alone, started) = row;
    (user == owner && name == database && owns && plain && alone && oid >= 16384).then(|| {
        Identity {
            binding: format!("{oid}:{started}"),
        }
    })
}

/// The table count Orbit's "empty" means: relations of kinds r, p, v, m and f outside the system schemas.
async fn tables(connection: &mut PgConnection) -> Option<i64> {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND n.nspname <> 'information_schema'
         AND n.nspname NOT LIKE 'pg\\_%'",
    )
    .fetch_one(connection)
    .await
    .ok()
}

/// The binding before the commit: the same database OID and postmaster start.
async fn binding(connection: &mut PgConnection) -> Option<String> {
    sqlx::query_as::<_, (i64, i64)>(
        "SELECT d.oid::int8, (extract(epoch FROM pg_catalog.pg_postmaster_start_time()) * 1000000)::int8
         FROM pg_catalog.pg_database d WHERE d.datname = current_database()",
    )
    .fetch_one(connection)
    .await
    .ok()
    .map(|(oid, started)| format!("{oid}:{started}"))
}

async fn raw(connection: &mut PgConnection, sql: &str) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(connection)
        .await
        .map(drop)
}

/// Why a load stopped.
enum Stop {
    Refused(Refusal),
    Sql(String),
}

impl From<Refusal> for Stop {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

impl Stop {
    fn message(&self) -> String {
        match self {
            Self::Refused(refusal) => refusal.message(),
            Self::Sql(error) => error.clone(),
        }
    }
}

/// The server's error as code and line, never its message: `ERROR <SQLSTATE> at line N`.
fn sql_error(error: &sqlx::Error, line: u64) -> Stop {
    let Some(database) = error.as_database_error() else {
        return Stop::Sql(format!("connection lost at line {line}"));
    };
    let state = database
        .code()
        .map(std::borrow::Cow::into_owned)
        .filter(|code| code.len() == 5 && code.bytes().all(|b| b.is_ascii_alphanumeric()));
    Stop::Sql(match state {
        Some(state) => format!("ERROR {state} at line {line}"),
        None => format!("ERROR at line {line}"),
    })
}

type Dump = Splitter<BufReader<Box<dyn Read + Send>>>;

/// Runs every statement inside the caller's transaction. Each item's own error stops the load.
async fn load_items(connection: &mut PgConnection, dump: &mut Dump) -> Result<(), Stop> {
    while let Some(item) = dump.next_item()? {
        let line = item.line();
        match item {
            Item::Copy { sql, .. } => {
                let mut copy = connection
                    .copy_in_raw(&sql)
                    .await
                    .map_err(|error| sql_error(&error, line))?;
                loop {
                    match dump.copy_data() {
                        Ok(Some(chunk)) => {
                            if let Err(error) = copy.send(chunk).await {
                                return Err(sql_error(&error, line));
                            }
                        }
                        Ok(None) => break,
                        Err(refusal) => {
                            let _ = copy.abort("the import refused the dump").await;
                            return Err(Stop::Refused(refusal));
                        }
                    }
                }
                copy.finish()
                    .await
                    .map_err(|error| sql_error(&error, line))?;
            }
            Item::Statement { sql, .. } => {
                raw(connection, &sql)
                    .await
                    .map_err(|error| sql_error(&error, line))?;
            }
        }
    }
    Ok(())
}

/// The load on its own thread and runtime. Answers the final result; `sender` gets the refusal or `Loading` first.
fn run_load(
    input: &StartInput,
    options: &sqlx::postgres::PgConnectOptions,
    nats: &Nats,
    sender: &mpsc::Sender<Begin>,
    load: &Load,
) -> Answer {
    let refuse = |answer: Answer| {
        let _ = sender.send(Begin::Refused(answer.clone()));
        answer
    };
    let Ok(answer) = session::block_on(async {
        let opened = tokio::time::timeout(CHECK, session::connect(options)).await;
        let Ok(Ok(mut connection)) = opened else {
            return refuse(login_failed());
        };
        let owner = input.username.as_str();
        let database = input.database.as_str();
        let Ok(Some(identity)) =
            tokio::time::timeout(CHECK, identity(&mut connection, owner, database)).await
        else {
            let _ = connection.close().await;
            return refuse(login_failed());
        };
        let Ok(Some(before)) = tokio::time::timeout(CHECK, tables(&mut connection)).await else {
            let _ = connection.close().await;
            return refuse(login_failed());
        };
        if before != 0 {
            let _ = connection.close().await;
            return refuse(Answer::not_empty(before));
        }
        let Ok((object, read)) = open_object(nats, &input.dump) else {
            let _ = connection.close().await;
            return refuse(file_refused());
        };
        if load.abandoned.load(Ordering::SeqCst) {
            let _ = connection.close().await;
            return refuse(login_failed());
        }
        let _ = sender.send(Begin::Loading);
        load_and_count(input, options, object, read, connection, &identity, load).await
    }) else {
        return refuse(login_failed());
    };
    answer
}

/// The dump's statement splitter over the object, gunzipped for `.sql.gz`.
fn splitter(input: &StartInput, object: ObjectReader) -> Dump {
    let (reader, source): (Box<dyn Read + Send>, Source) = if input.dump.name.ends_with(".gz") {
        (
            Box::new(flate2::read::MultiGzDecoder::new(object)),
            Source::Gzip,
        )
    } else {
        (Box::new(object), Source::Plain)
    };
    Splitter::new(BufReader::with_capacity(1 << 20, reader), PG_CAP, source)
}

/// The load itself, after its checks: every statement, then the commit and the final count. A failure is rolled back
/// and recounted; the hard limit bounds it all.
async fn load_and_count(
    input: &StartInput,
    options: &sqlx::postgres::PgConnectOptions,
    object: ObjectReader,
    read: Arc<AtomicU64>,
    mut connection: PgConnection,
    identity: &Identity,
    load: &Load,
) -> Answer {
    let mut dump = splitter(input, object);
    let deadline =
        tokio::time::Instant::from_std(load.hard.checked_sub(RECOUNT).unwrap_or(load.hard));
    let hard = tokio::time::Instant::from_std(load.hard);
    let work = async {
        raw(&mut connection, "BEGIN")
            .await
            .map_err(|error| sql_error(&error, 0))?;
        load_items(&mut connection, &mut dump).await?;
        if binding(&mut connection).await.as_deref() != Some(identity.binding.as_str()) {
            return Err(Stop::Sql("run changed".to_owned()));
        }
        raw(&mut connection, "COMMIT")
            .await
            .map_err(|_| Stop::Sql("commit unknown".to_owned()))?;
        Ok(())
    };
    let outcome = tokio::time::timeout_at(deadline, work).await;
    drop(dump);
    let bytes = read.load(Ordering::Relaxed);
    match outcome {
        Ok(Ok(())) => {
            let tables = tokio::time::timeout_at(hard, tables(&mut connection))
                .await
                .ok()
                .flatten();
            let _ = connection.close().await;
            match tables {
                Some(tables) => Answer {
                    outcome: "ok",
                    database_state: "done",
                    exit_code: Some(0),
                    bytes_read: Some(bytes),
                    tables: Some(tables),
                    error: None,
                },
                // The commit happened; the count could not be read after it.
                None => failed(None, bytes, "count unknown".to_owned()),
            }
        }
        Ok(Err(stop)) => {
            // The failed transaction is rolled back before the recount.
            let tables = tokio::time::timeout_at(hard, async {
                if raw(&mut connection, "ROLLBACK").await.is_err() {
                    let _ = connection.close().await;
                    return recount(options).await;
                }
                let tables = tables(&mut connection).await;
                let _ = connection.close().await;
                tables
            })
            .await
            .ok()
            .flatten();
            failed(tables, bytes, stop.message())
        }
        Err(_) => {
            // The session may be mid-statement: drop it (PostgreSQL then never commits) and count on a new one.
            drop(connection);
            let tables = tokio::time::timeout_at(hard, recount(options))
                .await
                .ok()
                .flatten();
            failed(tables, bytes, "timed out".to_owned())
        }
    }
}

/// The table count on a new session, after the load's own session was lost.
async fn recount(options: &sqlx::postgres::PgConnectOptions) -> Option<i64> {
    let mut connection = session::connect(options).await.ok()?;
    let tables = tables(&mut connection).await;
    let _ = connection.close().await;
    tables
}

/// A failed load: `empty` with no tables, `partial` with some, `unknown` without a count.
fn failed(tables: Option<i64>, bytes: u64, error: String) -> Answer {
    Answer {
        outcome: "failed",
        database_state: match tables {
            Some(0) => "empty",
            Some(_) => "partial",
            None => "unknown",
        },
        exit_code: Some(1),
        bytes_read: Some(bytes),
        tables,
        error: Some(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(params: Value) -> Result<(), String> {
        let input: StartInput = serde_json::from_value(params).map_err(|e| e.to_string())?;
        check(&input)
    }

    fn params() -> Value {
        json!({"import": "0123456789abcdef0123456789abcdef", "address": "10.0.0.5", "database": "shop", "username": "shop",
            "password": "pw", "dump": {"bucket": "orbit-database-dumps-node-with-a-long-name-of-sixty-three-characters-x", "name": "shop.sql.gz", "size": 10,
            "sha256": "ab".repeat(32)}})
    }

    #[test]
    fn the_input_is_checked_before_anything_runs() {
        assert_eq!(input(params()), Ok(()));
        let cases = [
            ("/import", json!("0123456789ABCDEF0123456789abcdef")),
            ("/address", json!("127.0.0.1")),
            ("/username", json!("postgres")),
            ("/database", json!("a-b")),
            ("/password", json!("a\nb")),
            ("/dump/name", json!("../shop.sql")),
            ("/dump/name", json!("shop.dump")),
            ("/dump/bucket", json!("a.b")),
            ("/dump/sha256", json!("AB".repeat(32))),
            ("/dump/size", json!(0)),
            ("/dump/size", json!(DUMP_MAX + 1)),
        ];
        for (pointer, value) in cases {
            let mut p = params();
            *p.pointer_mut(pointer).unwrap() = value.clone();
            assert!(input(p).is_err(), "{pointer} = {value}");
        }
        let mut extra = params();
        extra["path"] = json!("/etc/passwd");
        assert!(input(extra).is_err());
    }

    #[test]
    fn object_names_follow_orbits_dump_rule() {
        for name in ["dump-04.sql", "backup.sql.gz", ".backup.sql"] {
            assert!(valid_object(name), "{name}");
        }
        for name in [
            ".sql",
            "a/b.sql",
            "bad name.sql",
            "dump.SQL",
            "a.sql.gz.tmp",
            "..",
        ] {
            assert!(!valid_object(name), "{name}");
        }
    }

    #[test]
    fn a_failed_load_reports_the_recounted_state() {
        let empty = failed(Some(0), 10, "ERROR 42601 at line 3".to_owned());
        assert_eq!(
            empty.json(),
            json!({"outcome":"failed","database_state":"empty","exit_code":1,"bytes_read":10,"tables":0,"error":"ERROR 42601 at line 3"})
        );
        assert_eq!(
            failed(Some(2), 10, "x".to_owned()).database_state,
            "partial"
        );
        let unknown = failed(None, 0, "timed out".to_owned());
        assert_eq!(unknown.database_state, "unknown");
        assert!(unknown.json().get("tables").is_none());
        assert_eq!(
            Answer::not_empty(3).json(),
            json!({"outcome":"not_empty","database_state":"unchanged","tables":3})
        );
        assert_eq!(
            file_refused().json(),
            json!({"outcome":"file_refused","database_state":"unchanged"})
        );
    }

    fn reader(chunks: Vec<&[u8]>, size: u64, sha256: String) -> ObjectReader {
        let (sender, receiver) = mpsc::sync_channel(chunks.len() + 1);
        for chunk in chunks {
            sender.send(Ok(chunk.to_vec())).unwrap();
        }
        drop(sender);
        ObjectReader {
            chunks: receiver,
            current: Vec::new(),
            at: 0,
            size,
            sha256,
            seen: 0,
            digest: Sha256::new(),
            done: false,
            read: Arc::new(AtomicU64::new(0)),
        }
    }

    fn hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    #[test]
    fn the_object_must_match_its_size_and_digest() {
        let mut out = Vec::new();
        reader(vec![b"SELECT ", b"1;\n"], 10, hex(b"SELECT 1;\n"))
            .read_to_end(&mut out)
            .expect("matches");
        assert_eq!(out, b"SELECT 1;\n");
        let mut changed = reader(vec![b"SELECT 2;\n"], 10, hex(b"SELECT 1;\n"));
        assert!(changed.read_to_end(&mut Vec::new()).is_err());
        let mut short = reader(vec![b"SELECT 1;"], 10, hex(b"SELECT 1;"));
        assert!(short.read_to_end(&mut Vec::new()).is_err());
        let mut long = reader(vec![b"SELECT 1;\n--"], 10, hex(b"SELECT 1;\n--"));
        assert!(long.read_to_end(&mut Vec::new()).is_err());
    }

    #[test]
    fn a_digest_mismatch_stops_the_splitter_before_the_end() {
        let dump = b"CREATE TABLE t (a int);\n";
        let mut splitter = Splitter::new(
            BufReader::new(
                Box::new(reader(vec![dump], dump.len() as u64, "00".repeat(32)))
                    as Box<dyn Read + Send>,
            ),
            PG_CAP,
            Source::Plain,
        );
        assert!(matches!(
            splitter.next_item(),
            Ok(Some(Item::Statement { .. }))
        ));
        assert_eq!(splitter.next_item().unwrap_err().message(), "read failed");
    }

    fn ctx() -> Context {
        let mut ctx = crate::executor::tests::ctx();
        ctx.nats = None;
        ctx
    }

    #[test]
    fn an_unknown_import_reads_as_lost() {
        let ctx = ctx();
        assert_eq!(
            read(&ctx, &json!({"import": "ffffffffffffffffffffffffffffffff"})),
            Ok(json!({"state": "lost"}))
        );
        assert!(read(&ctx, &json!({"import": "../etc"})).is_err());
    }

    #[test]
    fn a_finished_result_survives_a_restart() {
        let ctx = ctx();
        let dir = state_dir(&ctx);
        let load = Load {
            result: Mutex::new(None),
            hard: Instant::now(),
            abandoned: AtomicBool::new(false),
        };
        let key = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        record(&dir, key, &load, &Answer::not_empty(1));
        assert_eq!(
            read(&ctx, &json!({"import": key})),
            Ok(
                json!({"state": "finished", "result": {"outcome":"not_empty","database_state":"unchanged","tables":1}})
            )
        );
        let _ = std::fs::remove_dir_all(&ctx.roles.state);
    }

    #[test]
    fn an_import_needs_the_nats_connection() {
        let ctx = ctx();
        assert_eq!(
            start(&ctx, &params()),
            Err("the agent has no NATS connection for the dump".into())
        );
    }
}
