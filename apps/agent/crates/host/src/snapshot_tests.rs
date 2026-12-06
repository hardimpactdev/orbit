//! `mysql.dump`, `mysql.restore`, `postgres.dump` and `postgres.restore` over sqlx.
//!
//! The offline tests prove what is refused before a session opens: the restore identity checks (digest, artifact, engine,
//! server, connection, source), an unreadable password file and a name that is not one identifier. Their session points
//! at a closed port, so a check that let the order through would answer `*_restore_failed` instead.
//!
//! The live tests run against real servers, the proof fixtures proof-mysql and proof-pgsql in a migration clone. Each
//! reads `ORBIT_SNAPSHOT_MYSQL` or `ORBIT_SNAPSHOT_PGSQL` as `host:port:user:password_file` (an administrative login) and
//! is skipped when it is unset. They make their own databases with unique names and drop them afterwards.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use serde_json::{json, Value};

use crate::mysql::escape_grant_database;
use crate::snapshot::{encode_snapshot, mysql_type, postgres_type, Origin, Shot, ShotColumn, ShotTable};
use crate::{mysql_dump, mysql_restore, postgres_dump, postgres_restore, NodeSystem};

fn system() -> NodeSystem {
    NodeSystem::new(std::env::temp_dir())
}

fn scratch() -> tempfile::TempDir {
    tempfile::tempdir().expect("a scratch folder")
}

fn secret(dir: &Path, name: &str, text: &str) -> String {
    let path = dir.join(name);
    fs::write(&path, text).expect("secret");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("chmod");
    path.display().to_string()
}

fn fifo(dir: &Path) -> String {
    let path = dir.join("fifo");
    rustix::fs::mknodat(rustix::fs::CWD, &path, rustix::fs::FileType::Fifo, rustix::fs::Mode::from_raw_mode(0o600), 0)
        .expect("fifo");
    path.display().to_string()
}

/// The engine's name in a snapshot and its error codes.
#[derive(Clone, Copy)]
enum Kind {
    Mysql,
    Postgres,
}

impl Kind {
    fn engine(self) -> &'static str {
        match self {
            Self::Mysql => "mysql",
            Self::Postgres => "postgres",
        }
    }

    fn catalog(self) -> &'static str {
        match self {
            Self::Mysql => "mysql",
            Self::Postgres => "postgres",
        }
    }

    fn dump(self, input: &Value) -> Result<crate::snapshot::Dumped, crate::Failure> {
        match self {
            Self::Mysql => mysql_dump(&system(), input),
            Self::Postgres => postgres_dump(&system(), input),
        }
    }

    fn restore(self, input: &Value) -> Result<u32, crate::Failure> {
        match self {
            Self::Mysql => mysql_restore(&system(), input),
            Self::Postgres => postgres_restore(&system(), input),
        }
    }

    fn code(self, what: &str) -> String {
        format!("{}.{what}", self.engine())
    }
}

/// A small valid snapshot of database `app` from server `db`, connection `db-app`.
fn snapshot_bytes(kind: Kind) -> Vec<u8> {
    let (int, text, collation, type_ok): (&str, &str, &str, fn(&str) -> bool) = match kind {
        Kind::Mysql => ("int", "text", "utf8mb4_0900_ai_ci", mysql_type),
        Kind::Postgres => ("integer", "text", "", postgres_type),
    };
    let shot = Shot {
        tables: vec![ShotTable {
            name: "widgets".to_owned(),
            collation: collation.to_owned(),
            columns: vec![
                ShotColumn { name: "id".to_owned(), kind: int.to_owned(), collation: String::new() },
                ShotColumn { name: "name".to_owned(), kind: text.to_owned(), collation: collation.to_owned() },
            ],
            rows: vec![vec![Some("1".to_owned()), Some("a".to_owned())]],
        }],
    };
    let origin = Origin { engine: kind.engine(), server: "db", connection: "db-app", database: "app" };
    encode_snapshot(&origin, &shot, 63, type_ok).expect("a valid snapshot")
}

/// A snapshot of `app` whose one column is `bigint`, a type both engines admit, so only the engine line tells them apart.
fn bigint_snapshot(kind: Kind) -> Vec<u8> {
    let (collation, type_ok): (&str, fn(&str) -> bool) = match kind {
        Kind::Mysql => ("utf8mb4_0900_ai_ci", mysql_type),
        Kind::Postgres => ("", postgres_type),
    };
    let shot = Shot {
        tables: vec![ShotTable {
            name: "widgets".to_owned(),
            collation: collation.to_owned(),
            columns: vec![ShotColumn { name: "id".to_owned(), kind: "bigint".to_owned(), collation: String::new() }],
            rows: vec![vec![Some("1".to_owned())]],
        }],
    };
    let origin = Origin { engine: kind.engine(), server: "db", connection: "db-app", database: "app" };
    encode_snapshot(&origin, &shot, 63, type_ok).expect("a valid snapshot")
}

/// A restore of `app` (from `db`/`db-app`) into `copy`, through a closed port.
fn offline_restore(dir: &Path, kind: Kind, bytes: &[u8]) -> Value {
    let path = dir.join("app.snap");
    fs::write(&path, bytes).expect("snapshot");
    json!({
        "host": "127.0.0.1", "port": 1, "user": "admin", "password_file": secret(dir, "password", "s3cret-value"),
        "catalog": kind.catalog(), "server": "db", "connection": "db-app", "database": "copy", "source": "app",
        "path": path.display().to_string(), "sha256": crate::sha256(bytes)
    })
}

#[test]
fn a_restore_refuses_every_identity_mismatch_before_a_session_opens() {
    for kind in [Kind::Mysql, Kind::Postgres] {
        let dir = scratch();
        let bytes = snapshot_bytes(kind);
        let order = offline_restore(dir.path(), kind, &bytes);
        let cases: [(&str, Value, String); 5] = [
            ("sha256", json!("0".repeat(64)), kind.code("digest_mismatch")),
            ("source", json!("other"), kind.code("source_mismatch")),
            ("server", json!("db2"), kind.code("source_mismatch")),
            ("connection", json!("db-other"), kind.code("source_mismatch")),
            ("path", json!(dir.path().join("missing.snap").display().to_string()), kind.code("artifact_corrupt")),
        ];
        for (field, value, code) in cases {
            let mut changed = order.clone();
            changed[field] = value;
            let error = kind.restore(&changed).expect_err(field);
            assert_eq!(error.code, code, "{} {field}", kind.engine());
        }
        // The other engine's snapshot, of a type both engines read, with its own digest.
        let other = match kind {
            Kind::Mysql => bigint_snapshot(Kind::Postgres),
            Kind::Postgres => bigint_snapshot(Kind::Mysql),
        };
        let crossed = offline_restore(dir.path(), kind, &other);
        let error = kind.restore(&crossed).expect_err("engine");
        assert_eq!(error.code, kind.code("engine_mismatch"));
        // Bytes that are not a snapshot, with their own digest.
        let corrupt = offline_restore(dir.path(), kind, b"not a snapshot\n");
        assert_eq!(kind.restore(&corrupt).expect_err("corrupt").code, kind.code("artifact_corrupt"));
        // A snapshot path that is a link.
        let link = dir.path().join("link.snap");
        std::os::unix::fs::symlink(dir.path().join("app.snap"), &link).expect("link");
        let restored = offline_restore(dir.path(), kind, &bytes);
        let mut linked = restored.clone();
        linked["path"] = json!(link.display().to_string());
        assert_eq!(kind.restore(&linked).expect_err("link").code, kind.code("artifact_corrupt"));
        // Every check passed: only now does the session try, and the closed port fails it.
        let error = kind.restore(&restored).expect_err("closed port");
        assert_eq!(error.code, kind.code("restore_failed"));
        assert!(!error.detail.contains("s3cret-value"), "{}", error.detail);
    }
}

#[test]
fn an_unreadable_password_file_or_a_bad_name_is_refused_before_a_session_opens() {
    for kind in [Kind::Mysql, Kind::Postgres] {
        let dir = scratch();
        let bytes = snapshot_bytes(kind);
        let order = offline_restore(dir.path(), kind, &bytes);
        let mut piped = order.clone();
        piped["password_file"] = json!(fifo(dir.path()));
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(kind.restore(&piped));
        });
        let error = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("a FIFO never holds the open")
            .expect_err("a FIFO password file is refused");
        assert_eq!(error.code, kind.code("password_unreadable"));
        let mut linked = order.clone();
        let link = dir.path().join("password-link");
        std::os::unix::fs::symlink(dir.path().join("password"), &link).expect("link");
        linked["password_file"] = json!(link.display().to_string());
        assert_eq!(kind.restore(&linked).expect_err("link").code, kind.code("password_unreadable"));
        for (field, value) in [("database", "copy;drop"), ("user", "-root"), ("host", "-h")] {
            let mut bad = order.clone();
            bad[field] = json!(value);
            assert_eq!(kind.restore(&bad).expect_err(field).code, "host.input_invalid", "{field}");
        }
        let dump = json!({
            "host": "127.0.0.1", "port": 1, "user": "admin", "password_file": dir.path().join("password").display().to_string(),
            "catalog": kind.catalog(), "server": "db", "connection": "db-app", "database": "app",
            "path": dir.path().join("dump.snap").display().to_string()
        });
        let error = kind.dump(&dump).expect_err("closed port");
        assert_eq!(error.code, kind.code("dump_failed"));
        assert!(!dir.path().join("dump.snap").exists());
    }
}

#[test]
fn mysql_escape_grant_database_escapes_underscore_and_percent() {
    assert_eq!(escape_grant_database("my_app"), "my\\_app");
    assert_eq!(escape_grant_database("100%"), "100\\%");
    assert_eq!(escape_grant_database("plain"), "plain");
}

/// One administrative login read from the environment, and a session to set up and read back the test databases.
struct Live {
    kind: Kind,
    host: String,
    port: u16,
    user: String,
    password_file: String,
    password: String,
    runtime: tokio::runtime::Runtime,
    made: Vec<String>,
}

impl Live {
    fn from_env(kind: Kind) -> Option<Self> {
        let name = match kind {
            Kind::Mysql => "ORBIT_SNAPSHOT_MYSQL",
            Kind::Postgres => "ORBIT_SNAPSHOT_PGSQL",
        };
        let Ok(spec) = std::env::var(name) else {
            eprintln!("{name} is unset: the live {} snapshot test is skipped", kind.engine());
            return None;
        };
        let mut parts = spec.splitn(4, ':');
        let (Some(host), Some(port), Some(user), Some(password_file)) = (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            panic!("{name} is host:port:user:password_file");
        };
        let password = fs::read_to_string(password_file).expect("the password file").trim_end_matches('\n').to_owned();
        Some(Self {
            kind,
            host: host.to_owned(),
            port: port.parse().expect("a port"),
            user: user.to_owned(),
            password_file: password_file.to_owned(),
            password,
            runtime: tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime"),
            made: Vec::new(),
        })
    }

    /// Runs statements as the admin on `database` and answers the last one's rows as text.
    fn sql(&self, database: &str, statements: &[&str]) -> Vec<Vec<Option<String>>> {
        use sqlx::{ConnectOptions as _, Connection as _, Row as _};
        self.runtime.block_on(async {
            let mut rows = Vec::new();
            match self.kind {
                Kind::Mysql => {
                    let mut connection = sqlx::mysql::MySqlConnectOptions::new()
                        .host(&self.host)
                        .port(self.port)
                        .username(&self.user)
                        .password(&self.password)
                        .database(database)
                        .connect()
                        .await
                        .expect("an admin session");
                    for statement in statements {
                        let found = sqlx::raw_sql(sqlx::AssertSqlSafe((*statement).to_owned()))
                            .fetch_all(&mut connection)
                            .await
                            .expect(statement);
                        rows = found
                            .iter()
                            .map(|row| (0..row.len()).map(|i| row.try_get_unchecked::<Option<String>, _>(i).expect("text")).collect())
                            .collect();
                    }
                    let _ = connection.close().await;
                }
                Kind::Postgres => {
                    let mut connection = sqlx::postgres::PgConnectOptions::new()
                        .host(&self.host)
                        .port(self.port)
                        .username(&self.user)
                        .password(&self.password)
                        .database(database)
                        .connect()
                        .await
                        .expect("an admin session");
                    for statement in statements {
                        let found = sqlx::raw_sql(sqlx::AssertSqlSafe((*statement).to_owned()))
                            .fetch_all(&mut connection)
                            .await
                            .expect(statement);
                        rows = found
                            .iter()
                            .map(|row| (0..row.len()).map(|i| row.try_get_unchecked::<Option<String>, _>(i).expect("text")).collect())
                            .collect();
                    }
                    let _ = connection.close().await;
                }
            }
            rows
        })
    }

    /// A fresh database of a unique name, dropped when the test ends.
    fn database(&mut self, label: &str) -> String {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").subsec_nanos();
        let name = format!("snap_{label}_{}_{nanos:08x}", std::process::id());
        let catalog = self.kind.catalog();
        match self.kind {
            Kind::Mysql => self.sql(catalog, &[&format!("CREATE DATABASE `{name}` COLLATE utf8mb4_0900_ai_ci")]),
            Kind::Postgres => self.sql(catalog, &[&format!("CREATE DATABASE \"{name}\"")]),
        };
        self.made.push(name.clone());
        name
    }

    fn order(&self, database: &str, path: &Path) -> Value {
        json!({
            "host": self.host, "port": self.port, "user": self.user, "password_file": self.password_file,
            "catalog": self.kind.catalog(), "server": "proof", "connection": "proof-app", "database": database,
            "path": path.display().to_string()
        })
    }

    fn restore_order(&self, database: &str, source: &str, path: &Path, sha256: &str) -> Value {
        let mut order = self.order(database, path);
        order["source"] = json!(source);
        order["sha256"] = json!(sha256);
        order
    }

    fn widgets(&self, database: &str) -> Vec<Vec<Option<String>>> {
        match self.kind {
            Kind::Mysql => self.sql(database, &["SELECT CAST(id AS CHAR), name FROM widgets ORDER BY id, name"]),
            Kind::Postgres => self.sql(database, &["SELECT id::text, name FROM widgets ORDER BY id, name"]),
        }
    }

    fn tables(&self, database: &str) -> Vec<Vec<Option<String>>> {
        // MySQL's CAST(... AS CHAR) is text; PostgreSQL's would be char(1).
        let (schema, name) = match self.kind {
            Kind::Mysql => (database, "CAST(table_name AS CHAR)"),
            Kind::Postgres => ("public", "table_name::text"),
        };
        self.sql(
            database,
            &[&format!(
                "SELECT {name} FROM information_schema.tables WHERE table_schema = '{schema}' AND table_type = 'BASE TABLE' ORDER BY 1"
            )],
        )
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let catalog = self.kind.catalog();
        for name in std::mem::take(&mut self.made) {
            let statement = match self.kind {
                Kind::Mysql => format!("DROP DATABASE IF EXISTS `{name}`"),
                Kind::Postgres => format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"),
            };
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.sql(catalog, &[&statement])));
        }
    }
}

fn seed(live: &Live, database: &str) {
    let (int, text) = match live.kind {
        Kind::Mysql => ("int", "text"),
        Kind::Postgres => ("integer", "text"),
    };
    let escaped = match live.kind {
        Kind::Mysql => "'tab\\there\\nline \\\\ quote '''",
        Kind::Postgres => "E'tab\\there\\nline \\\\ quote '''",
    };
    live.sql(
        database,
        &[
            &format!("CREATE TABLE widgets (id {int} NULL, name {text} NULL)"),
            &format!("INSERT INTO widgets (id, name) VALUES (1, 'a'), (2, NULL), (3, ''), (4, {escaped})"),
        ],
    );
}

fn live_round_trip(kind: Kind) {
    let Some(mut live) = Live::from_env(kind) else { return };
    let dir = scratch();
    let source = live.database("src");
    let copy = live.database("copy");
    let other = live.database("other");
    seed(&live, &source);
    seed(&live, &other);
    live.sql(&copy, &["CREATE TABLE stale (id bigint NULL)"]);
    let before = live.widgets(&source);
    assert_eq!(before.len(), 4);

    let path = dir.path().join("src.snap");
    let dumped = kind.dump(&live.order(&source, &path)).expect("dump");
    let bytes = fs::read(&path).expect("snapshot");
    assert_eq!(dumped.sha256, crate::sha256(&bytes));
    assert_eq!(dumped.bytes, u64::try_from(bytes.len()).expect("size"));
    assert_eq!(dumped.changes, 1);
    assert_eq!(fs::metadata(&path).expect("meta").permissions().mode() & 0o777, 0o600);
    let again = kind.dump(&live.order(&source, &path)).expect("repeat");
    assert_eq!((again.changes, again.sha256.as_str()), (0, dumped.sha256.as_str()), "a repeat dump is stable");
    assert_eq!(live.widgets(&source), before, "a dump only reads");

    // Digest mismatch: refused, the destination keeps its table.
    let wrong = live.restore_order(&copy, &source, &path, &"0".repeat(64));
    assert_eq!(kind.restore(&wrong).expect_err("digest").code, kind.code("digest_mismatch"));
    // Source mismatch: the snapshot names another database; refused, the destination keeps its table.
    let other_source = live.restore_order(&copy, &other, &path, &dumped.sha256);
    assert_eq!(kind.restore(&other_source).expect_err("source").code, kind.code("source_mismatch"));
    assert_eq!(live.tables(&copy), vec![vec![Some("stale".to_owned())]]);

    let restore = live.restore_order(&copy, &source, &path, &dumped.sha256);
    assert_eq!(kind.restore(&restore).expect("restore"), 1);
    assert_eq!(live.widgets(&copy), before, "the copy holds the snapshot, NULL and the empty string apart");
    assert_eq!(live.tables(&copy), vec![vec![Some("widgets".to_owned())]], "the old table is gone");
    assert_eq!(kind.restore(&restore).expect("retry"), 0, "a database that holds the snapshot answers 0");
    assert_eq!(live.widgets(&other), before, "a neighbor is untouched");
    assert_eq!(live.widgets(&source), before, "the source is untouched");
}

fn live_refusals(kind: Kind) {
    let Some(mut live) = Live::from_env(kind) else { return };
    let dir = scratch();
    let source = live.database("keyed");
    // A primary key is a schema a snapshot cannot restore.
    let key = match kind {
        Kind::Mysql => "CREATE TABLE keyed (id int NOT NULL PRIMARY KEY)",
        Kind::Postgres => "CREATE TABLE keyed (id integer PRIMARY KEY)",
    };
    live.sql(&source, &[key]);
    let path = dir.path().join("keyed.snap");
    let error = kind.dump(&live.order(&source, &path)).expect_err("schema");
    assert_eq!(error.code, kind.code("schema_unsupported"));
    assert!(!path.exists(), "nothing is written");

    // Wrong password: the login fails with the server's SQLSTATE and the detail never holds the password.
    let wrong = "not-the-password-7c1e";
    let password_file = secret(dir.path(), "wrong", wrong);
    let mut order = live.order(&source, &path);
    order["password_file"] = json!(password_file);
    let error = kind.dump(&order).expect_err("wrong password");
    assert_eq!(error.code, kind.code("dump_failed"));
    assert!(error.detail.contains("login failed"), "{}", error.detail);
    assert!(error.detail.contains("SQLSTATE 28"), "{}", error.detail);
    assert!(!error.detail.contains(wrong) && !error.detail.contains(&live.password), "{}", error.detail);
    assert!(!path.exists());
}

#[test]
fn mysql_live_round_trip_digest_and_source_mismatch() {
    live_round_trip(Kind::Mysql);
}

#[test]
fn postgres_live_round_trip_digest_and_source_mismatch() {
    live_round_trip(Kind::Postgres);
}

#[test]
fn mysql_live_wrong_password_and_unsupported_schema() {
    live_refusals(Kind::Mysql);
}

#[test]
fn postgres_live_wrong_password_and_unsupported_schema() {
    live_refusals(Kind::Postgres);
}


/// The session keeps the server's time zone, as the `mysql` client did: sqlx's own default (`+00:00`) would change how a
/// `TIMESTAMP` column reads in a dump and how a restore stores it.
#[test]
fn mysql_live_session_keeps_the_server_time_zone() {
    let Some(live) = Live::from_env(Kind::Mysql) else { return };
    let mut client = crate::snapshot::Client::open(
        crate::snapshot::Engine::Mysql,
        &live.host,
        live.port,
        &live.user,
        &live.password,
        "mysql",
        "mysql.dump_failed",
    )
    .expect("a session");
    let rows = client
        .exec("SELECT @@session.time_zone = @@global.time_zone, @@session.time_zone")
        .expect("time zone");
    client.close().expect("close");
    assert_eq!(rows[0][0], "1", "session time zone {} is not the server's", rows[0][1]);
}
