//! `database.import` on the executor: one caller's dump loaded into one managed PostgreSQL or MySQL database, as the
//! database's owner, through sqlx (docs/cli/database/import.mdx).
//!
//! Two actions, so that a long load never holds the executor's target lock:
//!
//! - `database.dump.load.start` (at most once, short): checks the order, opens the dump as the Node's SSH user, and
//!   starts the load on its own thread, keyed by the order's load key. The thread attaches to the exact container run
//!   (id, start and the published port, read from Docker), logs in as the owner over TCP, proves the database is the
//!   one Orbit recorded and empty, and only then reports `loading`. A refusal before the load answers at once.
//! - `database.dump.load.read` (a read): answers `running`, the final result, or `lost` when no executor holds the load
//!   (it restarted mid-load).
//!
//! The load has a hard limit of 3600 seconds, its rollback and recount included, so it always ends with a result. The
//! result carries counts and an error code and line, never names, text or data.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use orbit_executor_core::order::VerifiedOrder;
use rustix::fs::{openat2, Mode, OFlags, ResolveFlags, CWD};
use rustix::thread::{set_thread_gid, set_thread_groups, set_thread_uid};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlDatabaseError, MySqlSslMode};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgSslMode};
use sqlx::{AssertSqlSafe, ConnectOptions as _, Connection as _};
use zeroize::Zeroize as _;

use crate::sql_create::{self, Driver, Endpoint};
use crate::sql_dump::{Dialect, Escapes, Item, Refusal, Source, Splitter};
use crate::{database_run, invalid, Failure, NodeSystem};

/// The load's hard limit from its start, rollback and recount included.
const LOAD_LIMIT: Duration = Duration::from_secs(3600);
/// The part of the limit kept for the rollback and the recount.
const RECOUNT: Duration = Duration::from_secs(60);
/// How long one check (the run, the login, a count) may take.
const CHECK: Duration = Duration::from_secs(10);
/// How long the start waits for the checks before the load.
const START_WAIT: Duration = Duration::from_secs(30);
/// After the hard limit, a load without a result is lost.
const LOST_AFTER: Duration = Duration::from_secs(120);
/// Where each finished load's result stays, so a read answers it after an executor restart.
const STATE_DIR: &str = "/var/lib/orbit/executor/database-loads";
/// How long a finished result stays.
const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);
/// PostgreSQL's statement cap (one protocol message is at most 1 GB).
const PG_CAP: usize = 256 * 1024 * 1024;
const PATH_MAX: usize = 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartInput {
    run: Endpoint,
    driver: Driver,
    database: String,
    path: String,
    file_account: String,
    load: String,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {
    load: String,
}

/// The owner's sealed password.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    password: String,
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

/// The load's public result, as PHP's import line had it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct Answer {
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

/// One running or finished load in this executor.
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

fn file_refused() -> Answer {
    Answer::refused("file_refused")
}

fn login_failed() -> Answer {
    Answer::refused("login_failed")
}

/// A load key: the 32 hex digits the Gateway gave the import.
fn valid_key(key: &str) -> bool {
    key.len() == 32 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The Gateway's path rule, again on the Node.
pub(crate) fn valid_path(path: &str) -> bool {
    path.len() <= PATH_MAX
        && path.strip_prefix('/').is_some_and(|relative| {
            relative.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            }) && relative.rsplit('/').next().is_some_and(|file| {
                file.strip_suffix(".sql")
                    .or_else(|| file.strip_suffix(".sql.gz"))
                    .is_some_and(|stem| !stem.is_empty())
            })
        })
}

fn valid_account(account: &str) -> bool {
    (1..=32).contains(&account.len())
        && account
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
        && account
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
}

fn state_file(key: &str) -> PathBuf {
    Path::new(STATE_DIR).join(format!("{key}.json"))
}

/// Starts one load. A refusal before the load (the file, the login, the database's identity, a database with tables)
/// answers here with `database_state: unchanged`; otherwise the answer is `{"state": "loading"}`.
///
/// # Errors
///
/// The order's input or sealed password is invalid, or the checks did not end in time.
pub fn database_dump_load_start(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: StartInput = database_run::input(order)?;
    if !valid_key(&input.load)
        || !valid_path(&input.path)
        || !valid_account(&input.file_account)
        || !sql_create::identifier(&input.database, 64)
        || !sql_create::identifier(&input.run.user, 63)
        || input.run.container_port != input.driver.container_port()
    {
        return Err(invalid("invalid database load input"));
    }
    let address = sql_create::endpoint(&input.run.host, input.run.port)
        .ok_or_else(|| invalid("the database endpoint is not an IPv4 address and port"))?;
    let owner: Owner = database_run::secret(order, key)?;
    database_run::validate_password(&owner.password)?;
    if LOADS.lock().map_err(|_| busy())?.contains_key(&input.load)
        || state_file(&input.load).exists()
    {
        return Ok(json!({"state": "loading"}));
    }
    prune();
    let Ok(file) = open_dump(&input.path, &input.file_account) else {
        return Ok(file_refused().json());
    };
    let started = Instant::now();
    let load = Arc::new(Load {
        result: Mutex::new(None),
        hard: started + LOAD_LIMIT,
        abandoned: AtomicBool::new(false),
    });
    LOADS
        .lock()
        .map_err(|_| busy())?
        .insert(input.load.clone(), Arc::clone(&load));
    let (sender, receiver) = mpsc::channel();
    let mut password = owner.password.clone();
    let worker = Arc::clone(&load);
    let key = input.load.clone();
    let registered = key.clone();
    let spawned = std::thread::Builder::new()
        .name("orbit-dump-load".to_owned())
        .spawn(move || {
            let answer = run_load(&input, address, &password, file, &sender, &worker);
            password.zeroize();
            record(&key, &worker, &answer);
        });
    if spawned.is_err() {
        LOADS.lock().map_err(|_| busy())?.remove(&registered);
        return Err(Failure::new(
            "database.load_start_failed",
            "the load thread could not start",
        ));
    }
    match receiver.recv_timeout(START_WAIT) {
        Ok(Begin::Loading) => Ok(json!({"state": "loading"})),
        Ok(Begin::Refused(answer)) => Ok(answer.json()),
        Err(_) => {
            load.abandoned.store(true, Ordering::SeqCst);
            Err(Failure::new(
                "database.load_start_timeout",
                "the load's checks did not end in time",
            ))
        }
    }
}

/// Reads one load: `running`, `finished` with its result, or `lost`.
///
/// # Errors
///
/// The input is not one load key.
pub fn database_dump_load_read(_: &NodeSystem, input: &Value) -> Result<Value, Failure> {
    let input: ReadInput = serde_json::from_value(input.clone())
        .map_err(|_| invalid("invalid database load read input"))?;
    if !valid_key(&input.load) {
        return Err(invalid("invalid database load key"));
    }
    let held = LOADS.lock().map_err(|_| busy())?.get(&input.load).cloned();
    if let Some(load) = held {
        if let Some(result) = load.result.lock().map_err(|_| busy())?.clone() {
            return Ok(json!({"state": "finished", "result": result}));
        }
        if Instant::now() < load.hard + LOST_AFTER {
            return Ok(json!({"state": "running"}));
        }
        return Ok(json!({"state": "lost"}));
    }
    match std::fs::read(state_file(&input.load))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    {
        Some(result) if result.is_object() => Ok(json!({"state": "finished", "result": result})),
        _ => Ok(json!({"state": "lost"})),
    }
}

fn busy() -> Failure {
    Failure::new(
        "database.load_state_unavailable",
        "the load registry is unavailable",
    )
}

/// Keeps the result in memory and on disk (root only), for a read after an executor restart.
fn record(key: &str, load: &Load, answer: &Answer) {
    let value = answer.json();
    if let Ok(mut slot) = load.result.lock() {
        *slot = Some(value.clone());
    }
    let dir = Path::new(STATE_DIR);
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
        .and_then(|()| std::fs::rename(&temporary, state_file(key)));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
}

/// Removes finished results older than a week.
fn prune() {
    let Ok(entries) = std::fs::read_dir(STATE_DIR) else {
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

/// Opens the dump as the Node's SSH user, on a disposable thread with that user's ids and no extra groups: no symbolic
/// link anywhere in the path, no blocking open (a named pipe), and the open file must be a regular file that user owns.
fn open_dump(path: &str, account: &str) -> Result<File, ()> {
    let entry = crate::account::passwd_entry(&NodeSystem::new(""), account)
        .ok()
        .flatten()
        .filter(|entry| entry.user == account && entry.uid != 0 && entry.gid != 0)
        .ok_or(())?;
    let (uid, gid) = (entry.uid, entry.gid);
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .spawn_scoped(scope, || {
                set_thread_groups(&[]).map_err(drop)?;
                set_thread_gid(rustix::process::Gid::from_raw(gid)).map_err(drop)?;
                set_thread_uid(rustix::process::Uid::from_raw(uid)).map_err(drop)?;
                let file = File::from(
                    openat2(
                        CWD,
                        path,
                        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY,
                        Mode::empty(),
                        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
                    )
                    .map_err(drop)?,
                );
                let meta = file.metadata().map_err(drop)?;
                if !meta.is_file() || meta.uid() != uid {
                    return Err(());
                }
                Ok(file)
            })
            .map_err(drop)?
            .join()
            .map_err(drop)?
    })
}

/// Counts the bytes read from the dump file itself (before any decompression).
struct Counted {
    file: File,
    read: Arc<AtomicU64>,
}

impl Read for Counted {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.file.read(buf)?;
        self.read
            .fetch_add(u64::try_from(read).unwrap_or(u64::MAX), Ordering::Relaxed);
        Ok(read)
    }
}

/// The exact run: Docker's container id and start, and the TCP port it publishes at the order's host and port.
struct Exact<'a> {
    run: &'a Endpoint,
    address: SocketAddr,
    pid: u32,
}

impl<'a> Exact<'a> {
    fn attach(run: &'a Endpoint, address: SocketAddr) -> Option<Self> {
        let pid = sql_create::published(run, address, Instant::now() + CHECK).ok()?;
        Some(Self { run, address, pid })
    }

    fn holds(&self) -> bool {
        sql_create::published(self.run, self.address, Instant::now() + CHECK)
            .is_ok_and(|pid| pid == self.pid)
    }
}

/// One owner session for the load, without the short timeouts of the create's sessions.
enum Session {
    Pg(PgConnection),
    My(MySqlConnection),
}

/// What the owner's session proved about the database.
struct Identity {
    /// PostgreSQL: the database OID and the postmaster start; MySQL: the server UUID.
    binding: String,
    /// MySQL: `max_allowed_packet`.
    packet: usize,
    /// MySQL: the literal escapes of the session's `sql_mode`.
    escapes: Escapes,
}

impl Session {
    async fn open(
        driver: Driver,
        address: SocketAddr,
        user: &str,
        password: &str,
        database: &str,
    ) -> Result<Self, sqlx::Error> {
        let host = address.ip().to_string();
        Ok(match driver {
            Driver::Pgsql => Self::Pg(
                PgConnectOptions::new()
                    .host(&host)
                    .port(address.port())
                    .username(user)
                    .password(password)
                    .database(database)
                    .ssl_mode(PgSslMode::Prefer)
                    .application_name("orbit-import")
                    .disable_statement_logging()
                    .connect()
                    .await?,
            ),
            Driver::Mysql => Self::My(
                MySqlConnectOptions::new()
                    .host(&host)
                    .port(address.port())
                    .username(user)
                    .password(password)
                    .database(database)
                    .ssl_mode(MySqlSslMode::Required)
                    .disable_statement_logging()
                    .connect()
                    .await?,
            ),
        })
    }

    /// The owner is the recorded owner, logged in to the recorded database; it holds no wider right.
    ///
    /// PostgreSQL: the database's owner (`datdba`) is this role, which has no superuser, create, role, replication or
    /// row-security bypass right and is a member of no role (so no `SET ROLE` reaches `pg_execute_server_program` or
    /// `pg_read_server_files`). MySQL: `owner@%`, no active role, no role granted and no global privilege but `USAGE`.
    async fn identity(&mut self, owner: &str, database: &str) -> Option<Identity> {
        match self {
            Self::Pg(connection) => {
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
                (user == owner && name == database && owns && plain && alone && oid >= 16384).then(
                    || Identity {
                        binding: format!("{oid}:{started}"),
                        packet: PG_CAP,
                        escapes: Escapes::Plain,
                    },
                )
            }
            Self::My(connection) => {
                let row = sqlx::query_as::<_, (String, Option<String>, String, i64, String, String)>(
                    "SELECT CAST(CURRENT_USER() AS CHAR), CAST(DATABASE() AS CHAR), CAST(@@server_uuid AS CHAR),
                            CAST(@@max_allowed_packet AS SIGNED), CAST(@@SESSION.sql_mode AS CHAR), CAST(CURRENT_ROLE() AS CHAR)",
                )
                .fetch_one(&mut *connection)
                .await
                .ok()?;
                let (user, name, uuid, packet, mode, role) = row;
                let wide = sqlx::query_scalar::<_, i64>(
                    "SELECT (SELECT COUNT(*) FROM information_schema.USER_PRIVILEGES WHERE PRIVILEGE_TYPE <> 'USAGE')
                          + (SELECT COUNT(*) FROM information_schema.APPLICABLE_ROLES)",
                )
                .fetch_one(&mut *connection)
                .await
                .ok()?;
                (user == format!("{owner}@%")
                    && name.as_deref() == Some(database)
                    && role == "NONE"
                    && wide == 0)
                    .then(|| Identity {
                        binding: format!("mysql:{uuid}"),
                        packet: usize::try_from(packet)
                            .unwrap_or(0)
                            .saturating_sub(1024)
                            .max(1024),
                        escapes: mysql_escapes(&mode),
                    })
            }
        }
    }

    /// The table count Orbit's "empty" means: PostgreSQL relations of kinds r, p, v, m and f outside the system
    /// schemas; MySQL tables and views in the recorded schema.
    async fn tables(&mut self, database: &str) -> Option<i64> {
        match self {
            Self::Pg(connection) => sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                 WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND n.nspname <> 'information_schema'
                 AND n.nspname NOT LIKE 'pg\\_%'",
            )
            .fetch_one(connection)
            .await
            .ok(),
            Self::My(connection) => {
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = ?")
                    .bind(database)
                    .fetch_one(connection)
                    .await
                    .ok()
            }
        }
    }

    /// PostgreSQL: the binding before the commit (the same database OID and postmaster start).
    async fn binding(&mut self) -> Option<String> {
        let Self::Pg(connection) = self else {
            return None;
        };
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT d.oid::int8, (extract(epoch FROM pg_catalog.pg_postmaster_start_time()) * 1000000)::int8
             FROM pg_catalog.pg_database d WHERE d.datname = current_database()",
        )
        .fetch_one(connection)
        .await
        .ok()
        .map(|(oid, started)| format!("{oid}:{started}"))
    }

    async fn raw(&mut self, sql: &str) -> Result<(), sqlx::Error> {
        let statement = sqlx::raw_sql(AssertSqlSafe(sql.to_owned()));
        match self {
            Self::Pg(connection) => statement.execute(connection).await.map(drop),
            Self::My(connection) => statement.execute(connection).await.map(drop),
        }
    }

    async fn close(self) {
        let _ = match self {
            Self::Pg(connection) => connection.close().await,
            Self::My(connection) => connection.close().await,
        };
    }
}

fn mysql_escapes(mode: &str) -> Escapes {
    if mode
        .split(',')
        .any(|part| part.eq_ignore_ascii_case("NO_BACKSLASH_ESCAPES"))
    {
        Escapes::Plain
    } else {
        Escapes::Backslash
    }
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

/// The server's error as code and line, never its message: `ERROR <number> (<SQLSTATE>) at line N` for MySQL, as
/// its client prints it, and `ERROR <SQLSTATE> at line N` for PostgreSQL.
fn sql_error(error: &sqlx::Error, line: u64) -> Stop {
    let Some(database) = error.as_database_error() else {
        return Stop::Sql(format!("connection lost at line {line}"));
    };
    let state = database
        .code()
        .map(std::borrow::Cow::into_owned)
        .filter(|code| code.len() == 5 && code.bytes().all(|b| b.is_ascii_alphanumeric()));
    let text = match (database.try_downcast_ref::<MySqlDatabaseError>(), state) {
        (Some(mysql), Some(state)) => format!("ERROR {} ({state}) at line {line}", mysql.number()),
        (Some(mysql), None) => format!("ERROR {} at line {line}", mysql.number()),
        (None, Some(state)) => format!("ERROR {state} at line {line}"),
        (None, None) => format!("ERROR at line {line}"),
    };
    Stop::Sql(text)
}

type Dump = Splitter<BufReader<Box<dyn Read + Send>>>;

/// Runs every statement; PostgreSQL inside the caller's transaction. Each item's own error stops the load.
async fn load_items(session: &mut Session, dump: &mut Dump) -> Result<(), Stop> {
    while let Some(item) = dump.next_item()? {
        let line = item.line();
        match (&mut *session, item) {
            (Session::Pg(connection), Item::Copy { sql, .. }) => {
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
                            let _ = copy.abort("orbit import refused the dump").await;
                            return Err(Stop::Refused(refusal));
                        }
                    }
                }
                copy.finish()
                    .await
                    .map_err(|error| sql_error(&error, line))?;
            }
            (Session::My(_), Item::Copy { .. }) => {
                return Err(Stop::Sql(format!("copy at line {line}")))
            }
            (session, Item::Statement { sql, .. }) => {
                session
                    .raw(&sql)
                    .await
                    .map_err(|error| sql_error(&error, line))?;
                if let (Session::My(connection), true) =
                    (session, sql.to_ascii_uppercase().contains("SQL_MODE"))
                {
                    let mode =
                        sqlx::query_scalar::<_, String>("SELECT CAST(@@SESSION.sql_mode AS CHAR)")
                            .fetch_one(connection)
                            .await
                            .map_err(|error| sql_error(&error, line))?;
                    dump.set_mysql_escapes(mysql_escapes(&mode));
                }
            }
        }
    }
    Ok(())
}

/// The load on its own thread and runtime. Answers the final result; `sender` gets the refusal or `Loading` first.
fn run_load(
    input: &StartInput,
    address: SocketAddr,
    password: &str,
    file: File,
    sender: &mpsc::Sender<Begin>,
    load: &Load,
) -> Answer {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        let answer = login_failed();
        let _ = sender.send(Begin::Refused(answer.clone()));
        return answer;
    };
    runtime.block_on(async {
        let refuse = |answer: Answer| {
            let _ = sender.send(Begin::Refused(answer.clone()));
            answer
        };
        let Some(exact) = Exact::attach(&input.run, address) else {
            return refuse(login_failed());
        };
        let owner = input.run.user.as_str();
        let database = input.database.as_str();
        let opened = tokio::time::timeout(
            CHECK,
            Session::open(input.driver, address, owner, password, database),
        )
        .await;
        let Ok(Ok(mut session)) = opened else {
            return refuse(login_failed());
        };
        let Ok(Some(identity)) =
            tokio::time::timeout(CHECK, session.identity(owner, database)).await
        else {
            session.close().await;
            return refuse(login_failed());
        };
        let Ok(Some(before)) = tokio::time::timeout(CHECK, session.tables(database)).await else {
            session.close().await;
            return refuse(login_failed());
        };
        if before != 0 {
            session.close().await;
            return refuse(Answer::not_empty(before));
        }
        if load.abandoned.load(Ordering::SeqCst) || !exact.holds() {
            session.close().await;
            return refuse(login_failed());
        }
        let _ = sender.send(Begin::Loading);
        let login = Login {
            input,
            address,
            password,
        };
        load_and_count(&login, file, session, &exact, &identity, load).await
    })
}

/// The dump's statement splitter over the file, gunzipped for `.gz`, and the count of the file's own bytes read.
fn splitter(input: &StartInput, file: File, identity: &Identity) -> (Dump, Arc<AtomicU64>) {
    let read = Arc::new(AtomicU64::new(0));
    let source = if Path::new(&input.path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("gz"))
    {
        Source::Gzip
    } else {
        Source::Plain
    };
    let counted = Counted {
        file,
        read: Arc::clone(&read),
    };
    let reader: Box<dyn Read + Send> = match source {
        Source::Gzip => Box::new(flate2::read::MultiGzDecoder::new(counted)),
        Source::Plain => Box::new(counted),
    };
    let dialect = match input.driver {
        Driver::Pgsql => Dialect::Pg,
        Driver::Mysql => Dialect::My,
    };
    let mut dump = Splitter::new(
        BufReader::with_capacity(1 << 20, reader),
        dialect,
        identity.packet,
        &input.database,
        source,
    );
    dump.set_mysql_escapes(identity.escapes);
    (dump, read)
}

/// The load itself, after its checks: every statement, then the commit (PostgreSQL) and the final count. A failure is
/// rolled back where the server can (PostgreSQL) and recounted; the hard limit bounds it all.
async fn load_and_count(
    login: &Login<'_>,
    file: File,
    mut session: Session,
    exact: &Exact<'_>,
    identity: &Identity,
    load: &Load,
) -> Answer {
    let input = login.input;
    let database = input.database.as_str();
    let (mut dump, read) = splitter(input, file, identity);
    let deadline =
        tokio::time::Instant::from_std(load.hard.checked_sub(RECOUNT).unwrap_or(load.hard));
    let hard = tokio::time::Instant::from_std(load.hard);
    let work = async {
        if let Session::Pg(_) = session {
            session
                .raw("BEGIN")
                .await
                .map_err(|error| sql_error(&error, 0))?;
        }
        load_items(&mut session, &mut dump).await?;
        if let Session::Pg(_) = session {
            if session.binding().await.as_deref() != Some(identity.binding.as_str())
                || !exact.holds()
            {
                return Err(Stop::Sql("run changed".to_owned()));
            }
            session
                .raw("COMMIT")
                .await
                .map_err(|_| Stop::Sql("commit unknown".to_owned()))?;
        }
        Ok(())
    };
    let outcome = tokio::time::timeout_at(deadline, work).await;
    let bytes = read.load(Ordering::Relaxed);
    match outcome {
        Ok(Ok(())) => {
            let tables = tokio::time::timeout_at(hard, session.tables(database))
                .await
                .ok()
                .flatten();
            let held = exact.holds();
            session.close().await;
            match tables {
                Some(tables) if held => Answer {
                    outcome: "ok",
                    database_state: "done",
                    exit_code: Some(0),
                    bytes_read: Some(bytes),
                    tables: Some(tables),
                    error: None,
                },
                // The commit happened; the run or the count could not be confirmed after it.
                _ => failed(tables, bytes, "run changed".to_owned()),
            }
        }
        Ok(Err(stop)) => {
            // PostgreSQL: the failed transaction is rolled back before the recount.
            let tables = tokio::time::timeout_at(hard, async {
                if let Session::Pg(_) = session {
                    if session.raw("ROLLBACK").await.is_err() {
                        session.close().await;
                        return login.recount().await;
                    }
                }
                let tables = session.tables(database).await;
                session.close().await;
                tables
            })
            .await
            .ok()
            .flatten();
            failed(tables, bytes, stop.message())
        }
        Err(_) => {
            // The session may be mid-statement: drop it (PostgreSQL then never commits) and count on a new one.
            drop(session);
            let tables = tokio::time::timeout_at(hard, login.recount())
                .await
                .ok()
                .flatten();
            failed(tables, bytes, "timed out".to_owned())
        }
    }
}

/// The owner's login at the exact run's endpoint.
struct Login<'a> {
    input: &'a StartInput,
    address: SocketAddr,
    password: &'a str,
}

impl Login<'_> {
    /// The table count on a new session, after the load's own session was lost.
    async fn recount(&self) -> Option<i64> {
        let input = self.input;
        let mut session = Session::open(
            input.driver,
            self.address,
            &input.run.user,
            self.password,
            &input.database,
        )
        .await
        .ok()?;
        let tables = session.tables(&input.database).await;
        session.close().await;
        tables
    }
}

/// A failed load: `empty` with no tables, `partial` with some (MySQL commits as it goes), `unknown` without a count.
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
#[path = "sql_load_tests.rs"]
mod tests;
