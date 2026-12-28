//! `database.import`: one caller's PostgreSQL or MySQL dump loaded into one empty managed database, as the database's
//! owner, through sqlx. Ported from the old Orbit agent's `sql_load.rs` on the Rust migration branch.
//!
//! One long order: the action checks the input, logs in as the owner, proves the database is the one Orbit recorded and
//! empty, opens the dump the Hub keeps for this node, loads it and answers the result as the order's receipt. It
//! runs on its own order task, which keeps the order alive with progress acknowledgements, so a load of up to an hour
//! never holds up another order on the node. A refusal before the load answers with `database_state: unchanged`.
//!
//! The dump streams over the bulk lane, or from the object store through the Hub's object relay when the order names no
//! carrier, through the statement splitter into the session: no copy is held in memory or written to disk. A bulk
//! connection that breaks resumes at the last block the load took. Its size and SHA-256 must match what the Hub admitted; a mismatch at the end fails the load
//! before the commit. The load is one transaction with a hard limit of [`LOAD_LIMIT`], its rollback and recount
//! included, so it always ends with a result. The result carries counts and an error code and line, never names, text
//! or data.

use std::io::{BufReader, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use orbit_bulk::Error;
use orbit_bulk::session::{Block, Sink};
use orbit_bulk::staging::Stored;
use orbit_proto::bulk::Carrier;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::mysql::{MySqlConnection, MySqlDatabaseError};
use sqlx::postgres::PgConnection;
use sqlx::{AssertSqlSafe, Connection as _};
use zeroize::Zeroize as _;

use crate::server::Driver;

use super::dump::{Dialect, Escapes, Item, Refusal, Source, Splitter};
use super::{privilege, session, valid_name_max};

/// The largest dump the Hub may store for one import, compressed or not.
pub const DUMP_MAX: u64 = 4 * 1024 * 1024 * 1024;
/// The load's hard limit from its start, rollback and recount included.
const LOAD_LIMIT: Duration = orbit_proto::database_limits::IMPORT_LOAD;
/// The part of the limit kept for the rollback and the recount.
const RECOUNT: Duration = Duration::from_secs(60);
/// How long one check (the login, a count, the dump's open) may take.
const CHECK: Duration = Duration::from_secs(10);
/// PostgreSQL's statement cap (one protocol message is at most 1 GB).
const PG_CAP: usize = 256 * 1024 * 1024;
/// How many object chunks wait between the download and the load.
const CHUNKS: usize = 16;
/// How long the object stream may send no chunk before the load stops: the load reads it on its own thread, where the
/// load's deadline cannot interrupt a wait.
const STALL: Duration = Duration::from_secs(60);
/// The same waits on the bulk lane, whose blocks are larger and whose transfer outlasts a Hub restart: for the first
/// block, ticket and connection included, for each later one, and how many wait for the load.
const BULK_OPEN: Duration = Duration::from_secs(60);
const BULK_STALL: Duration = Duration::from_secs(150);
const BULK_BLOCKS: usize = 1;

/// Where the Hub put the dump, its size and its SHA-256 (hex): an artifact the Hub keeps for this node, or an object in
/// this node's in-bucket (`bucket`), which the agent reads only through the Hub's object relay.
#[derive(Deserialize)]
struct DumpObject {
    #[serde(default)]
    carrier: Carrier,
    /// Only for [`Carrier::Nats`].
    #[serde(default)]
    bucket: String,
    name: String,
    size: u64,
    sha256: String,
}

#[derive(Deserialize)]
struct StartInput {
    import: String,
    #[serde(default)]
    driver: Option<String>,
    /// The server's private address (`session::address`).
    address: String,
    #[serde(default)]
    port: Option<u16>,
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

/// Why no first block of the dump came.
#[derive(Debug, PartialEq, Eq)]
enum Unopened {
    /// The dump is not there, or did not arrive.
    File,
    /// The Hub's ticket for it was refused, as `<code>: <why>` without the ticket.
    Ticket(String),
}

impl Unopened {
    fn of(error: &Error) -> Self {
        if error.refuses_ticket() {
            Self::Ticket(error.to_string())
        } else {
            Self::File
        }
    }

    fn answer(self) -> Answer {
        match self {
            Self::File => file_refused(),
            Self::Ticket(error) => Answer {
                error: Some(error),
                ..Answer::refused("ticket_refused")
            },
        }
    }
}

/// An import key: the 32 lowercase hex digits the Hub gave the import.
fn valid_key(key: &str) -> bool {
    key.len() == 32 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A JetStream bucket name.
fn valid_bucket(bucket: &str) -> bool {
    (1..=127).contains(&bucket.len())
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

fn parse_driver(input: &StartInput) -> Result<Driver, String> {
    match input.driver.as_deref() {
        None => Ok(Driver::Pgsql),
        Some("pgsql") => Ok(Driver::Pgsql),
        Some("mysql") => Ok(Driver::Mysql),
        Some("redis") => Err(
            "database.import_unsupported: Valkey connections do not support SQL dump imports."
                .into(),
        ),
        Some(other) => Err(format!("params.driver must be pgsql or mysql, not {other}")),
    }
}

fn check(input: &StartInput) -> Result<Driver, String> {
    let driver = parse_driver(input)?;
    let dump = &input.dump;
    if !valid_key(&input.import) {
        return Err("params.import must be 32 lowercase hex digits".into());
    }
    session::address(&json!({"address": input.address}))?;
    if input.port == Some(0) {
        return Err("params.port must be between 1 and 65535".into());
    }
    if !valid_name_max(&input.database, driver.database_name_max()) {
        return Err("params.database is not a valid name".into());
    }
    let admin = match driver {
        Driver::Pgsql => "postgres",
        Driver::Mysql => "root",
        Driver::Redis => "default",
    };
    if !valid_name_max(&input.username, driver.login_name_max())
        || input.username.eq_ignore_ascii_case(admin)
    {
        return Err("params.username is not a valid login".into());
    }
    session::check_password(driver, &input.password)?;
    let placed = dump.carrier == Carrier::Bulk || valid_bucket(&dump.bucket);
    if !placed || !valid_object(&dump.name) || !valid_sha256(&dump.sha256) {
        return Err("params.dump is not one object with its SHA-256".into());
    }
    if dump.size == 0 || dump.size > DUMP_MAX {
        return Err(format!(
            "database.import_too_large: a dump holds 1 to {DUMP_MAX} bytes"
        ));
    }
    Ok(driver)
}

/// Downloads the artifact of a name, size and digest over the bulk lane into a sink. It blocks until the sink holds it all.
pub type Download = Arc<dyn Fn(&str, &Stored, DumpSink) -> Result<(), Error> + Send + Sync>;

/// Node settings for a database import.
pub struct ImportNode<'a> {
    /// This node's end of the bulk lane; none on an agent without one.
    pub download: Option<Download>,
    pub nats: Option<(&'a async_nats::Client, &'a tokio::runtime::Handle)>,
    pub subject_prefix: &'a str,
    pub node: &'a str,
    pub postgres_port: u16,
}

/// Loads one dump and answers its result. A refusal before the load (the login, the database's identity, a database
/// with tables, the dump) answers with `database_state: unchanged`.
pub fn import(node: &ImportNode<'_>, params: &Value) -> Result<Value, String> {
    let input: StartInput = serde_json::from_value(params.clone()).map_err(|_| {
        "params must hold import, address, database, username, password and dump".to_string()
    })?;
    let driver = check(&input)?;
    let source = match input.dump.carrier {
        Carrier::Bulk => DumpSource::Bulk(
            node.download
                .clone()
                .ok_or("the agent has no bulk lane for the dump")?,
        ),
        Carrier::Nats => {
            let (client, runtime) = node
                .nats
                .ok_or("the agent has no NATS connection for the dump")?;
            DumpSource::Relay {
                client: client.clone(),
                runtime: runtime.clone(),
                prefix: node.subject_prefix.to_owned(),
                node: node.node.to_owned(),
            }
        }
    };
    let address = session::address(&json!({"address": input.address}))?;
    let port = input.port.unwrap_or(match driver {
        Driver::Pgsql => node.postgres_port,
        Driver::Mysql | Driver::Redis => driver.container_port(),
    });
    let target = Target {
        driver,
        address,
        port,
    };
    Ok(run_load(&input, target, &source, Instant::now() + LOAD_LIMIT).json())
}

/// The dump as its carrier streams it: chunks from a download thread, checked against the admitted size and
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
    /// No chunk is waited for past this point, and none longer than `stall`.
    deadline: Instant,
    stall: Duration,
}

impl Read for ObjectReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.at >= self.current.len() {
            let wait = self
                .deadline
                .saturating_duration_since(Instant::now())
                .min(self.stall);
            match self.chunks.recv_timeout(wait) {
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
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "the dump download stalled",
                    ));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) if self.done => return Ok(0),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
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

/// Where the dump comes from.
enum DumpSource {
    /// This node's in-bucket, read through the Hub's object relay as this node.
    Relay {
        client: async_nats::Client,
        runtime: tokio::runtime::Handle,
        prefix: String,
        node: String,
    },
    /// What the Hub keeps for this node in its artifact store.
    Bulk(Download),
}

/// The chunks of a dump that downloads on a thread of its own, and whether the first one came.
struct Opened {
    chunks: mpsc::Receiver<Result<Vec<u8>, ()>>,
    first: mpsc::Receiver<Result<(), Unopened>>,
}

/// Hands each verified block of the dump to the load. The load stops reading when it ends.
pub struct DumpSink {
    blocks: mpsc::SyncSender<Result<Vec<u8>, ()>>,
    opened: Option<mpsc::Sender<Result<(), Unopened>>>,
    taken: u64,
}

impl Sink for DumpSink {
    fn offset(&self) -> u64 {
        self.taken
    }

    fn accept(&mut self, block: Block) -> Result<(), Error> {
        if let Some(opened) = self.opened.take() {
            let _ = opened.send(Ok(()));
        }
        let length = block.bytes.len() as u64;
        self.blocks
            .send(Ok(block.bytes))
            .map_err(|_| Error::Local("the load ended".into()))?;
        self.taken += length;
        Ok(())
    }

    fn finish(&mut self) -> Result<(), Error> {
        // The reader checks the whole dump's size and digest before the load commits.
        Ok(())
    }
}

/// Downloads the dump over the bulk lane on a thread of its own.
fn open_bulk(download: &Download, dump: &DumpObject) -> Result<Opened, Unopened> {
    let (opened, first) = mpsc::channel();
    let (blocks, chunks) = mpsc::sync_channel(BULK_BLOCKS);
    let sink = DumpSink {
        blocks: blocks.clone(),
        opened: Some(opened.clone()),
        taken: 0,
    };
    let (download, name) = (Arc::clone(download), dump.name.clone());
    let stored = Stored {
        sha256: dump.sha256.clone(),
        bytes: dump.size,
    };
    std::thread::Builder::new()
        .name("database-dump".to_owned())
        .spawn(move || {
            if let Err(error) = download(&name, &stored, sink) {
                tracing::warn!(%error, "the database dump download failed");
                // Only the first word counts: after a block arrived, the failed read ends the load.
                let _ = opened.send(Err(Unopened::of(&error)));
                let _ = blocks.send(Err(()));
            }
        })
        .map_err(|_| Unopened::File)?;
    Ok(Opened { chunks, first })
}

/// Opens the dump at `source` and answers once its first chunk arrived. The reader checks the admitted size and SHA-256
/// and waits for no chunk past `deadline`.
fn open_object(
    source: &DumpSource,
    dump: &DumpObject,
    deadline: Instant,
) -> Result<(ObjectReader, Arc<AtomicU64>), Unopened> {
    let (Opened { chunks, first }, open, stall) = match source {
        DumpSource::Bulk(download) => (open_bulk(download, dump)?, BULK_OPEN, BULK_STALL),
        DumpSource::Relay {
            client,
            runtime,
            prefix,
            node,
        } => (
            open_relayed(client, runtime, prefix, node, dump)?,
            CHECK + Duration::from_secs(1),
            STALL,
        ),
    };
    first.recv_timeout(open).unwrap_or(Err(Unopened::File))?;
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
            deadline,
            stall,
        },
        read,
    ))
}

/// Opens the object through the Hub's object relay on the agent's runtime and streams it from a thread of its own.
fn open_relayed(
    client: &async_nats::Client,
    runtime: &tokio::runtime::Handle,
    prefix: &str,
    node: &str,
    dump: &DumpObject,
) -> Result<Opened, Unopened> {
    let (opened, first) = mpsc::channel();
    let (sender, chunks) = mpsc::sync_channel(CHUNKS);
    let (client, runtime) = (client.clone(), runtime.clone());
    let (prefix, node, name) = (prefix.to_owned(), node.to_owned(), dump.name.clone());
    std::thread::Builder::new()
        .name("database-dump".to_owned())
        .spawn(move || {
            runtime.block_on(async move {
                let mut reader = orbit_proto::object::Reader::new(client, &prefix, &node, &name);
                let Ok(Ok(first)) = tokio::time::timeout(CHECK, reader.next()).await else {
                    let _ = opened.send(Err(Unopened::File));
                    return;
                };
                if opened.send(Ok(())).is_err() {
                    return;
                }
                let mut next = first;
                loop {
                    let Some(chunk) = next else { return };
                    // A blocking send on this thread of its own; the load stops reading when it ends.
                    if sender.send(Ok(chunk.to_vec())).is_err() {
                        return;
                    }
                    next = match tokio::time::timeout(STALL, reader.next()).await {
                        Ok(Ok(chunk)) => chunk,
                        Ok(Err(_)) | Err(_) => {
                            let _ = sender.send(Err(()));
                            return;
                        }
                    };
                }
            });
        })
        .map_err(|_| Unopened::File)?;
    Ok(Opened { chunks, first })
}

#[derive(Clone, Copy)]
struct Target {
    driver: Driver,
    address: std::net::Ipv4Addr,
    port: u16,
}

/// The PostgreSQL owner's identity from its own session: user, database, database OID, ownership, Orbit's privilege
/// rule (over `pg_roles`; an owner is no replication login either) and postmaster start.
const PG_IDENTITY_SQL: &str = concat!(
    "SELECT current_user::text, current_database()::text, d.oid::int8, d.datdba = r.oid, \
            NOT (r.rolreplication OR ",
    privilege::pg_elevated!(),
    "), (extract(epoch FROM pg_catalog.pg_postmaster_start_time()) * 1000000)::int8 \
     FROM pg_catalog.pg_database d JOIN pg_catalog.pg_roles r ON r.rolname = current_user \
     WHERE d.datname = current_database()",
);

/// Whether the owner's own session proves the import's identity check, as `database.import` runs it before a load.
#[cfg(test)]
pub(super) async fn owner_proven(
    driver: Driver,
    address: std::net::Ipv4Addr,
    port: u16,
    owner: &str,
    password: &str,
    database: &str,
) -> bool {
    let target = Target {
        driver,
        address,
        port,
    };
    let Ok(mut session) = Session::open(target, owner, password, database).await else {
        return false;
    };
    let proven = session.identity(owner, database).await.is_some();
    session.close().await;
    proven
}

enum Session {
    Pg(PgConnection),
    My(MySqlConnection),
}

/// What the owner's session proved about the database: binding, statement packet limit and initial
/// MySQL escape mode.
struct Identity {
    binding: String,
    packet: usize,
    escapes: Escapes,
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

impl Session {
    async fn open(
        target: Target,
        user: &str,
        password: &str,
        database: &str,
    ) -> Result<Self, String> {
        match target.driver {
            Driver::Pgsql => {
                let opts = session::pg_options(
                    target.address,
                    target.port,
                    user,
                    password,
                    database,
                    None,
                );
                Ok(Self::Pg(session::pg_connect(&opts).await?))
            }
            Driver::Mysql => {
                let opts =
                    session::my_options(target.address, target.port, user, password, database);
                Ok(Self::My(session::my_connect(&opts).await?))
            }
            Driver::Redis => {
                Err("database.import_unsupported: Valkey does not support SQL imports".into())
            }
        }
    }

    /// Proves the owner login is scoped to the recorded database with no elevated or wider privileges.
    async fn identity(&mut self, owner: &str, database: &str) -> Option<Identity> {
        match self {
            Self::Pg(connection) => {
                let row =
                    sqlx::query_as::<_, (String, String, i64, bool, bool, i64)>(PG_IDENTITY_SQL)
                        .fetch_optional(connection)
                        .await
                        .ok()??;
                let (user, name, oid, owns, plain, started) = row;
                (user == owner && name == database && owns && plain && oid >= 16384).then(|| {
                    Identity {
                        binding: format!("{oid}:{started}"),
                        packet: PG_CAP,
                        escapes: Escapes::Plain,
                    }
                })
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
                let elevated = privilege::my_session_elevated(connection).await?;
                (user == format!("{owner}@%")
                    && name.as_deref() == Some(database)
                    && role == "NONE"
                    && !elevated)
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

    /// The table count Orbit's "empty" means: PostgreSQL relations outside system schemas; MySQL
    /// tables and views in `database`.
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
            Self::My(connection) => sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = ?",
            )
            .bind(database)
            .fetch_one(connection)
            .await
            .ok(),
        }
    }

    /// PostgreSQL: the binding before the commit (same database OID and postmaster start).
    async fn pg_binding(&mut self) -> Option<String> {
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

    /// Runs one dump statement. PostgreSQL gets it over the extended protocol: its Parse message
    /// holds exactly one statement, so a literal the splitter read differently from the server can
    /// never carry `; COMMIT; …` past the load's transaction.
    async fn statement(&mut self, sql: &str) -> Result<(), sqlx::Error> {
        match self {
            Self::Pg(connection) => sqlx::query(AssertSqlSafe(sql.to_owned()))
                .persistent(false)
                .execute(connection)
                .await
                .map(drop),
            Self::My(connection) => sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
                .execute(connection)
                .await
                .map(drop),
        }
    }

    async fn raw(&mut self, sql: &str) -> Result<(), sqlx::Error> {
        let stmt = sqlx::raw_sql(AssertSqlSafe(sql.to_owned()));
        match self {
            Self::Pg(connection) => stmt.execute(connection).await.map(drop),
            Self::My(connection) => stmt.execute(connection).await.map(drop),
        }
    }

    async fn close(self) {
        let _ = match self {
            Self::Pg(connection) => connection.close().await,
            Self::My(connection) => connection.close().await,
        };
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

/// The server's error as code and line, never its message: `ERROR <SQLSTATE> at line N` (or
/// `ERROR <num> (<SQLSTATE>) at line N` for MySQL).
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
                            let _ = copy.abort("the import refused the dump").await;
                            return Err(Stop::Refused(refusal));
                        }
                    }
                }
                copy.finish()
                    .await
                    .map_err(|error| sql_error(&error, line))?;
            }
            (Session::My(_), Item::Copy { .. }) => {
                return Err(Stop::Sql(format!("copy at line {line}")));
            }
            (session, Item::Statement { sql, .. }) => {
                session
                    .statement(&sql)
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

/// The load on the order's thread, on a runtime of its own; `hard` bounds it all. Answers the final result.
fn run_load(input: &StartInput, target: Target, source: &DumpSource, hard: Instant) -> Answer {
    let Ok(answer) = session::block_on(async {
        let opened = tokio::time::timeout(
            CHECK,
            Session::open(target, &input.username, &input.password, &input.database),
        )
        .await;
        let Ok(Ok(mut session)) = opened else {
            return login_failed();
        };
        let owner = input.username.as_str();
        let database = input.database.as_str();
        let Ok(Some(identity)) =
            tokio::time::timeout(CHECK, session.identity(owner, database)).await
        else {
            session.close().await;
            return login_failed();
        };
        let Ok(Some(before)) = tokio::time::timeout(CHECK, session.tables(database)).await else {
            session.close().await;
            return login_failed();
        };
        if before != 0 {
            session.close().await;
            return Answer::not_empty(before);
        }
        let deadline = hard.checked_sub(RECOUNT).unwrap_or(hard);
        let (object, read) = match open_object(source, &input.dump, deadline) {
            Ok(opened) => opened,
            Err(unopened) => {
                session.close().await;
                return unopened.answer();
            }
        };
        load_and_count(input, target, object, read, session, &identity, hard).await
    }) else {
        return login_failed();
    };
    answer
}

/// The dump's statement splitter over the object, gunzipped for `.sql.gz`.
fn splitter(input: &StartInput, driver: Driver, object: ObjectReader, identity: &Identity) -> Dump {
    let (reader, source): (Box<dyn Read + Send>, Source) = if input.dump.name.ends_with(".gz") {
        (
            Box::new(flate2::read::MultiGzDecoder::new(object)),
            Source::Gzip,
        )
    } else {
        (Box::new(object), Source::Plain)
    };
    let dialect = match driver {
        Driver::Mysql => Dialect::My,
        Driver::Pgsql | Driver::Redis => Dialect::Pg,
    };
    let mut dump = Splitter::new(
        BufReader::with_capacity(1 << 20, reader),
        dialect,
        identity.packet,
        &input.database,
        source,
    );
    if dialect == Dialect::My {
        dump.set_mysql_escapes(identity.escapes);
    }
    dump
}

/// The load itself, after its checks: every statement, then the commit (PostgreSQL) and final
/// table count. A failure rolls back (PostgreSQL) and recounts; the hard limit bounds it all.
async fn load_and_count(
    input: &StartInput,
    target: Target,
    object: ObjectReader,
    read: Arc<AtomicU64>,
    mut session: Session,
    identity: &Identity,
    hard: Instant,
) -> Answer {
    let mut dump = splitter(input, target.driver, object, identity);
    let deadline = tokio::time::Instant::from_std(hard.checked_sub(RECOUNT).unwrap_or(hard));
    let hard = tokio::time::Instant::from_std(hard);
    let is_pg = matches!(session, Session::Pg(_));
    let work = async {
        if is_pg {
            session
                .raw("BEGIN")
                .await
                .map_err(|error| sql_error(&error, 0))?;
        }
        load_items(&mut session, &mut dump).await?;
        if is_pg {
            if session.pg_binding().await.as_deref() != Some(identity.binding.as_str()) {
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
    drop(dump);
    let bytes = read.load(Ordering::Relaxed);
    let database = input.database.as_str();
    match outcome {
        Ok(Ok(())) => {
            let tables = tokio::time::timeout_at(hard, session.tables(database))
                .await
                .ok()
                .flatten();
            session.close().await;
            match tables {
                Some(tables) => Answer {
                    outcome: "ok",
                    database_state: "done",
                    exit_code: Some(0),
                    bytes_read: Some(bytes),
                    tables: Some(tables),
                    error: None,
                },
                None => failed(None, bytes, "count unknown".to_owned()),
            }
        }
        Ok(Err(stop)) => {
            let tables = tokio::time::timeout_at(hard, async {
                if is_pg && session.raw("ROLLBACK").await.is_err() {
                    session.close().await;
                    return recount(target, &input.username, &input.password, database).await;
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
            drop(session);
            let tables = tokio::time::timeout_at(
                hard,
                recount(target, &input.username, &input.password, database),
            )
            .await
            .ok()
            .flatten();
            failed(tables, bytes, "timed out".to_owned())
        }
    }
}

/// The table count on a new session, after the load's own session was lost.
async fn recount(target: Target, user: &str, password: &str, database: &str) -> Option<i64> {
    let mut session = Session::open(target, user, password, database).await.ok()?;
    let tables = session.tables(database).await;
    session.close().await;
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

    fn input(params: Value) -> Result<Driver, String> {
        let input: StartInput = serde_json::from_value(params).map_err(|e| e.to_string())?;
        check(&input)
    }

    fn params() -> Value {
        json!({"import": "0123456789abcdef0123456789abcdef", "address": "10.0.0.5", "database": "shop", "username": "shop",
            "password": "pw", "dump": {"bucket": "orbit-database-dumps", "name": "shop.sql.gz", "size": 10,
            "sha256": "ab".repeat(32)}})
    }

    #[test]
    fn the_owner_check_is_orbits_privilege_rule() {
        assert!(PG_IDENTITY_SQL.contains(privilege::pg_elevated!()));
        assert!(PG_IDENTITY_SQL.contains("NOT (r.rolreplication OR "));
        assert!(PG_IDENTITY_SQL.contains("JOIN pg_catalog.pg_roles r"));
    }

    #[test]
    fn the_input_is_checked_before_anything_runs() {
        assert_eq!(input(params()), Ok(Driver::Pgsql));
        let mut my = params();
        my["driver"] = json!("mysql");
        my["port"] = json!(3306);
        assert_eq!(input(my.clone()), Ok(Driver::Mysql));
        my["username"] = json!("root");
        assert!(input(my).is_err());
        let mut vk = params();
        vk["driver"] = json!("redis");
        assert!(
            input(vk)
                .unwrap_err()
                .starts_with("database.import_unsupported:")
        );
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
        // A field the agent does not know names nothing it reads: it is ignored.
        let mut extra = params();
        extra["path"] = json!("/etc/passwd");
        assert!(input(extra).is_ok());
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
        open_reader(receiver, size, sha256, Instant::now() + STALL)
    }

    fn open_reader(
        receiver: mpsc::Receiver<Result<Vec<u8>, ()>>,
        size: u64,
        sha256: String,
        deadline: Instant,
    ) -> ObjectReader {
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
            deadline,
            stall: STALL,
        }
    }

    /// The bulk lane's blocks reach the load in order and are checked at the end. A download that fails, before its first
    /// block or after it, never reads as a whole dump.
    #[test]
    fn a_dump_over_the_bulk_lane_reads_whole_or_fails() {
        let dump = |bytes: &[u8]| DumpObject {
            carrier: Carrier::Bulk,
            bucket: String::new(),
            name: "shop.sql".into(),
            size: bytes.len() as u64,
            sha256: hex(bytes),
        };
        let whole = b"SELECT 1;SELECT 2;";
        let failed = |code: &str| Err(Error::refused(code, "synthetic"));
        let open = |sent: &'static [&'static [u8]], ends: Result<(), Error>| {
            let download: Download = Arc::new(move |name, stored, mut sink| {
                assert_eq!((name, stored.bytes), ("shop.sql", 18));
                for block in sent {
                    sink.accept(Block::new(block.to_vec())).unwrap();
                }
                ends.clone()
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            open_object(&DumpSource::Bulk(download), &dump(whole), deadline)
        };
        let read = |opened: Result<(ObjectReader, Arc<AtomicU64>), Unopened>| {
            let mut bytes = Vec::new();
            opened.unwrap().0.read_to_end(&mut bytes).map(|_| bytes)
        };
        let halves: &[&[u8]] = &[b"SELECT 1;", b"SELECT 2;"];
        assert_eq!(read(open(halves, Ok(()))).unwrap(), whole);
        let gone = Err(Error::Transport("the source is gone".into()));
        assert!(read(open(&halves[..1], gone)).is_err());
        assert!(read(open(&[b"SELECT 1;", b"SELECT 3;"], Ok(()))).is_err());

        // Nothing arrived: a refused ticket is told from a dump that is not there, and the database was not touched.
        let answer = |code: &str| open(&[], failed(code)).err().unwrap().answer().json();
        for code in orbit_bulk::code::TICKET_REFUSALS {
            assert_eq!(
                answer(code),
                json!({"outcome": "ticket_refused", "database_state": "unchanged",
                    "error": format!("{code}: synthetic")})
            );
        }
        assert_eq!(answer(orbit_bulk::code::MISSING), file_refused().json());
    }

    /// The order names one of two places. Neither works as the other.
    #[test]
    fn a_dump_names_its_carrier() {
        let mut bulk = params();
        bulk["dump"].as_object_mut().unwrap().remove("bucket");
        let refused = "params.dump is not one object with its SHA-256";
        assert_eq!(import(&ctx(), &bulk), Err(refused.into()));
        bulk["dump"]["carrier"] = json!("bulk");
        assert_eq!(
            import(&ctx(), &bulk),
            Err("the agent has no bulk lane for the dump".into())
        );
    }

    /// A stream that stops sending fails the read at the load's deadline instead of blocking the load past it.
    #[test]
    fn a_stalled_object_stream_fails_the_read_at_the_deadline() {
        let (sender, receiver) = mpsc::sync_channel(1);
        sender.send(Ok(b"SELECT 1;".to_vec())).unwrap();
        let mut stalled = open_reader(
            receiver,
            10,
            hex(b"SELECT 1;\n"),
            Instant::now() + Duration::from_millis(200),
        );
        let started = Instant::now();
        let err = stalled.read_to_end(&mut Vec::new()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(sender);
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
            Dialect::Pg,
            PG_CAP,
            "shop",
            Source::Plain,
        );
        assert!(matches!(
            splitter.next_item(),
            Ok(Some(Item::Statement { .. }))
        ));
        assert_eq!(splitter.next_item().unwrap_err().message(), "read failed");
    }

    fn ctx() -> ImportNode<'static> {
        ImportNode {
            download: None,
            nats: None,
            subject_prefix: "orbit",
            node: "test",
            postgres_port: 5432,
        }
    }

    fn pg_dump(text: &str) -> Dump {
        let reader: Box<dyn Read + Send> = Box::new(std::io::Cursor::new(text.as_bytes().to_vec()));
        Splitter::new(
            BufReader::new(reader),
            Dialect::Pg,
            PG_CAP,
            "shop",
            Source::Plain,
        )
    }

    /// Loads dumps into a throwaway PostgreSQL server (see `users_on_a_real_server` in `lib.rs` for the container):
    /// a dump whose function quietly flips `standard_conforming_strings` back on, so the splitter and the server
    /// read a literal differently, cannot commit early or run the statements it hid in the literal.
    #[test]
    #[ignore = "needs a PostgreSQL container; see the doc comment"]
    fn a_misread_literal_cannot_commit_on_a_real_server() {
        let t = crate::pg_test::Target::from_env();
        t.admin_exec(
            "postgres",
            "DROP DATABASE IF EXISTS import_breakout WITH (FORCE)",
        );
        t.admin_exec("postgres", "CREATE DATABASE import_breakout");
        let options = t.admin().pg_options("import_breakout", None);
        let dump = "SET standard_conforming_strings = off;\n\
             CREATE TABLE kept (id int);\n\
             CREATE FUNCTION public.flip() RETURNS text LANGUAGE sql AS \
             $$ SELECT pg_catalog.set_config('standard_' || 'conforming_strings', 'on', false) $$;\n\
             SELECT public.flip();\n\
             SELECT 'a\\'; COMMIT; CREATE TABLE escaped (id int); -- '\n;\n";
        let good = "SET standard_conforming_strings = on;\n\
             SELECT pg_catalog.set_config('search_path', '', false);\n\
             CREATE TABLE public.items (id int, note text);\n\
             COPY public.items (id, note) FROM stdin;\n1\tsemi;colon\n\\.\n\
             INSERT INTO public.items VALUES (2, 'it''s');\n";
        let (breakout, loaded, left) = session::block_on(async {
            let connection = sqlx::ConnectOptions::connect(&options).await.expect("connect");
            let mut session = Session::Pg(connection);
            session.raw("BEGIN").await.expect("begin");
            let breakout = load_items(&mut session, &mut pg_dump(dump)).await.err().map(|stop| stop.message());
            session.raw("ROLLBACK").await.expect("rollback");
            // The real `pg_dump` 18 fixture loads statement by statement over the extended protocol.
            session.raw("BEGIN").await.expect("begin");
            let fixture = std::str::from_utf8(include_bytes!("testdata/pg18.sql")).expect("UTF-8");
            let fixture = load_items(&mut session, &mut pg_dump(fixture)).await.err().map(|stop| stop.message());
            session.raw("ROLLBACK").await.expect("rollback");
            assert_eq!(fixture, None, "the pg_dump fixture loads");
            session.raw("BEGIN").await.expect("begin");
            let loaded = load_items(&mut session, &mut pg_dump(good)).await.err().map(|stop| stop.message());
            session.raw("COMMIT").await.expect("commit");
            let Session::Pg(connection) = &mut session else {
                unreachable!()
            };
            let left: Vec<String> = sqlx::query_scalar(
                "SELECT c.relname::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = 'public' AND c.relkind = 'r' ORDER BY 1",
            )
            .fetch_all(connection)
            .await
            .expect("tables");
            session.close().await;
            (breakout, loaded, left)
        })
        .expect("runtime");
        t.admin_exec(
            "postgres",
            "DROP DATABASE IF EXISTS import_breakout WITH (FORCE)",
        );
        assert_eq!(breakout.as_deref(), Some("ERROR 42601 at line 5"));
        assert_eq!(loaded, None);
        assert_eq!(
            left,
            ["items"],
            "nothing from the refused dump was committed"
        );
    }

    #[test]
    fn an_import_needs_the_nats_connection() {
        let ctx = ctx();
        assert_eq!(
            import(&ctx, &params()),
            Err("the agent has no NATS connection for the dump".into())
        );
    }
}
