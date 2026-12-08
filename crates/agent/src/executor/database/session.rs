//! What the database actions share: driver/port/address/password validation, PostgreSQL and MySQL
//! sqlx connect options, error classification, and a small runtime to drive one async session from
//! an action's blocking thread.
//!
//! Ported from Orbit's `sql_create.rs`, `sql_read.rs` (`pg_options`, `my_options`), and
//! `database_run.rs` (`validate_password`) on `feat/gateway-rust-migration`.

use std::future::Future;
use std::net::Ipv4Addr;
use std::time::Duration;

use orbit_proto::database_limits;
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlDatabaseError, MySqlSslMode};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgSslMode};
use sqlx::{ConnectOptions, Connection as _};
use zeroize::Zeroizing;

use super::super::Context;
use super::super::roles::database::Driver;

/// The longest password Orbit accepts for a login.
const PASSWORD_MAX: usize = 1024;
/// Random bytes for wrong-password refusal probes.
const PROBE_BYTES: usize = 24;

/// Error returned when a PostgreSQL password fails [`valid_pg_password`].
pub const PASSWORD_ERROR: &str = "params.password must be 1 to 1024 printable ASCII characters";

/// Error returned when a MySQL or Valkey password fails [`valid_general_password`].
pub const GENERAL_PASSWORD_ERROR: &str =
    "params.password must be 1 to 1024 characters without NUL or line breaks";

/// Error returned when the server admin password fails [`valid_pg_password`].
pub const ROOT_PASSWORD_ERROR: &str =
    "params.root_password must be 1 to 1024 printable ASCII characters";

/// A PostgreSQL password Orbit sends to the server: 1 to 1024 printable ASCII characters (`' '` through `'~'`).
pub fn valid_pg_password(password: &str) -> bool {
    (1..=PASSWORD_MAX).contains(&password.len())
        && password.bytes().all(|b| (b' '..=b'~').contains(&b))
}

/// Alias kept for existing PostgreSQL callers and tests.
pub fn valid_password(password: &str) -> bool {
    valid_pg_password(password)
}

/// A MySQL or Valkey password: 1 to 1024 bytes without NUL or line breaks.
pub fn valid_general_password(password: &str) -> bool {
    (1..=PASSWORD_MAX).contains(&password.len()) && !password.contains(['\0', '\r', '\n'])
}

/// Validates a user password for `driver`.
pub fn check_password(driver: Driver, password: &str) -> Result<(), String> {
    match driver {
        Driver::Pgsql => {
            if !valid_pg_password(password) {
                return Err(PASSWORD_ERROR.into());
            }
        }
        Driver::Mysql | Driver::Redis => {
            if !valid_general_password(password) {
                return Err(GENERAL_PASSWORD_ERROR.into());
            }
        }
    }
    Ok(())
}

/// Parses optional `params.driver`, defaulting to PostgreSQL when omitted.
pub fn driver(params: &serde_json::Value) -> Result<Driver, String> {
    match &params["driver"] {
        serde_json::Value::Null => Ok(Driver::Pgsql),
        serde_json::Value::String(s) => Driver::parse(s)
            .ok_or_else(|| format!("params.driver must be pgsql, mysql or redis, not {s}")),
        _ => Err("params.driver must be a string".into()),
    }
}

/// Parses optional `params.port`, defaulting to the node's PostgreSQL port for `pgsql` or the
/// driver's default container port otherwise.
pub fn port(ctx: &Context, driver: Driver, params: &serde_json::Value) -> Result<u16, String> {
    match &params["port"] {
        serde_json::Value::Null => Ok(match driver {
            Driver::Pgsql => ctx.roles.postgres_port,
            Driver::Mysql | Driver::Redis => driver.container_port(),
        }),
        v => v
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p > 0)
            .ok_or_else(|| "params.port must be between 1 and 65535".to_owned()),
    }
}

/// The server's admin password from `params.root_password`, validated under [`valid_pg_password`].
pub fn root_password(params: &serde_json::Value) -> Result<&str, String> {
    let password = params["root_password"]
        .as_str()
        .ok_or_else(|| "params.root_password is required".to_owned())?;
    if !valid_pg_password(password) {
        return Err(ROOT_PASSWORD_ERROR.into());
    }
    Ok(password)
}

/// The server's published address, port and admin password for one admin session.
pub struct Admin {
    pub address: Ipv4Addr,
    pub port: u16,
    password: Zeroizing<String>,
}

impl Admin {
    pub fn from_params(ctx: &Context, params: &serde_json::Value) -> Result<Self, String> {
        let driver = driver(params)?;
        let address = address(params)?;
        let port = port(ctx, driver, params)?;
        let password = Zeroizing::new(root_password(params)?.to_owned());
        Ok(Self {
            address,
            port,
            password,
        })
    }

    pub fn new(address: Ipv4Addr, port: u16, password: &str) -> Self {
        Self {
            address,
            port,
            password: Zeroizing::new(password.to_owned()),
        }
    }

    pub fn password(&self) -> &str {
        &self.password
    }

    pub fn pg_options(&self, database: &str, statement_timeout: Option<&str>) -> PgConnectOptions {
        pg_options(
            self.address,
            self.port,
            "postgres",
            &self.password,
            database,
            statement_timeout,
        )
    }

    pub async fn pg_connect(
        &self,
        database: &str,
        statement_timeout: Option<&str>,
    ) -> Result<PgConnection, String> {
        pg_connect(&self.pg_options(database, statement_timeout)).await
    }

    pub fn my_options(&self, database: &str) -> MySqlConnectOptions {
        my_options(self.address, self.port, "root", &self.password, database)
    }

    pub async fn my_connect(&self, database: &str) -> Result<MySqlConnection, String> {
        let mut conn = my_connect(&self.my_options(database)).await?;
        if sqlx::raw_sql(sqlx::AssertSqlSafe(my_admin_limits_sql()))
            .execute(&mut conn)
            .await
            .is_err()
        {
            let _ = conn.close().await;
            return Err("database.query_failed: failed to bound the MySQL session".into());
        }
        Ok(conn)
    }
}

/// The server's address from `params.address`: the node's private IPv4 address the server publishes
/// on, as the Gateway recorded it at `database_server.create`. The server never publishes on 127.0.0.1.
pub fn address(params: &serde_json::Value) -> Result<Ipv4Addr, String> {
    private_address(params["address"].as_str().unwrap_or_default())
}

/// `address` as the server's private IPv4 address ([`address`]).
pub fn private_address(address: &str) -> Result<Ipv4Addr, String> {
    address
        .parse()
        .ok()
        .filter(Ipv4Addr::is_private)
        .ok_or_else(|| "params.address must be the server's private IPv4 address".into())
}

/// The login of `user` to PostgreSQL `database` at `address:port`. The server publishes only on
/// private addresses, so the session needs no TLS. `statement_timeout` is in milliseconds.
pub fn pg_options(
    address: Ipv4Addr,
    port: u16,
    user: &str,
    password: &str,
    database: &str,
    statement_timeout: Option<&str>,
) -> PgConnectOptions {
    let mut options = PgConnectOptions::new()
        .host(&address.to_string())
        .port(port)
        .username(user)
        .password(password)
        .database(database)
        .ssl_mode(PgSslMode::Disable)
        .application_name("orbit-agent")
        .disable_statement_logging();
    if let Some(timeout) = statement_timeout {
        options = options.options([
            ("statement_timeout", timeout),
            ("idle_in_transaction_session_timeout", "30000"),
        ]);
    }
    options
}

/// One sqlx login, bounded at [`database_limits::CONNECT`]: a server that takes the TCP connection
/// but never answers ends as an I/O timeout.
pub async fn connect_within<O>(options: &O) -> Result<O::Connection, sqlx::Error>
where
    O: ConnectOptions,
    O::Connection: Sized,
{
    connect_limited(options, database_limits::CONNECT).await
}

async fn connect_limited<O>(options: &O, limit: Duration) -> Result<O::Connection, sqlx::Error>
where
    O: ConnectOptions,
    O::Connection: Sized,
{
    tokio::time::timeout(limit, options.connect())
        .await
        .unwrap_or_else(|_| {
            Err(sqlx::Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the database login timed out",
            )))
        })
}

pub async fn pg_connect(options: &PgConnectOptions) -> Result<PgConnection, String> {
    connect_within(options)
        .await
        .map_err(|_| "database.connect_failed: the database login failed".to_string())
}

/// The login of `user` to MySQL `database` at `address:port`. MySQL 8.4 requires TLS for a first
/// `caching_sha2_password` login; the server's own self-signed certificate is not verified
/// (`MySqlSslMode::Required`), matching Orbit's `sql_read.rs::my_options`.
pub fn my_options(
    address: Ipv4Addr,
    port: u16,
    user: &str,
    password: &str,
    database: &str,
) -> MySqlConnectOptions {
    MySqlConnectOptions::new()
        .host(&address.to_string())
        .port(port)
        .username(user)
        .password(password)
        .database(database)
        .ssl_mode(MySqlSslMode::Required)
        .pipes_as_concat(false)
        .timezone(None)
        .disable_statement_logging()
}

pub async fn my_connect(options: &MySqlConnectOptions) -> Result<MySqlConnection, String> {
    connect_within(options)
        .await
        .map_err(|_| "database.connect_failed: the database login failed".to_string())
}

/// Bounds an admin session's lock waits at [`database_limits::ADMIN_STATEMENT`], as PostgreSQL's
/// `statement_timeout` bounds the admin's statements there.
fn my_admin_limits_sql() -> String {
    let secs = database_limits::ADMIN_STATEMENT.as_secs();
    format!("SET SESSION lock_wait_timeout = {secs}, SESSION innodb_lock_wait_timeout = {secs}")
}

/// Generates a random hex password for proving that a server refuses wrong credentials.
pub fn probe_password() -> Result<Zeroizing<String>, String> {
    use std::io::Read;
    let mut buf = [0u8; PROBE_BYTES];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    let hex: String = buf.iter().map(|b| format!("{b:02x}")).collect();
    Ok(Zeroizing::new(hex))
}

/// Whether a sqlx error is an authentication refusal (PostgreSQL `28P01`, MySQL `28000` / 1045).
pub fn auth_refused(error: &sqlx::Error) -> bool {
    let Some(db) = error.as_database_error() else {
        return false;
    };
    if let Some(my) = db.try_downcast_ref::<MySqlDatabaseError>()
        && my.number() == 1045
    {
        return true;
    }
    db.code()
        .is_some_and(|code| matches!(code.as_ref(), "28P01" | "28000"))
}

/// Whether a sqlx error reports object-in-use or dependent objects: PostgreSQL `55006`/`2BP01`,
/// MySQL `1205` (lock wait timeout) or `3730` (foreign key references a table).
pub fn in_use_error(error: &sqlx::Error) -> bool {
    let Some(db) = error.as_database_error() else {
        return false;
    };
    if let Some(my) = db.try_downcast_ref::<MySqlDatabaseError>() {
        return matches!(my.number(), 1205 | 3730);
    }
    db.code()
        .is_some_and(|code| matches!(code.as_ref(), "55006" | "2BP01"))
}

/// Whether a PostgreSQL sqlx error reports a duplicate database (`42P04`).
pub fn duplicate_database_error(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .is_some_and(|code| code.as_ref() == "42P04")
}

/// Runs one future to its end on a runtime of its own; actions run on blocking threads.
pub fn block_on<F: Future>(future: F) -> Result<F::Output, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("database session runtime: {e}"))?;
    Ok(runtime.block_on(future))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_login_that_never_answers_ends_at_its_limit() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // Take the TCP connection and never answer the protocol.
        let _held = std::thread::spawn(move || listener.accept());
        let options = pg_options(Ipv4Addr::LOCALHOST, port, "u", "p", "d", None);
        let started = std::time::Instant::now();
        let res = block_on(connect_limited(&options, Duration::from_millis(200))).unwrap();
        assert!(
            matches!(&res, Err(sqlx::Error::Io(e)) if e.kind() == std::io::ErrorKind::TimedOut)
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn the_agent_limits_are_the_shared_limits() {
        assert_eq!(
            super::super::ADMIN_TIMEOUT,
            database_limits::ADMIN_STATEMENT.as_millis().to_string()
        );
        assert_eq!(
            my_admin_limits_sql(),
            "SET SESSION lock_wait_timeout = 30, SESSION innodb_lock_wait_timeout = 30"
        );
    }

    #[test]
    fn passwords_follow_each_drivers_rule() {
        assert!(valid_pg_password("s3cret"));
        assert!(valid_pg_password(" secret "));
        for bad in [
            "",
            "a\nb",
            "a\rb",
            "a\0b",
            "a\tb",
            "caf\u{e9}",
            &"x".repeat(PASSWORD_MAX + 1),
        ] {
            assert!(!valid_pg_password(bad), "{bad:?}");
        }
        assert!(valid_general_password("caf\u{e9}"));
        assert!(valid_general_password("tab\there"));
        for bad in ["", "a\nb", "a\rb", "a\0b", &"x".repeat(PASSWORD_MAX + 1)] {
            assert!(!valid_general_password(bad), "{bad:?}");
        }
    }

    #[test]
    fn driver_and_port_defaults_match_orbit() {
        let ctx = crate::executor::tests::ctx();
        assert_eq!(driver(&serde_json::json!({})), Ok(Driver::Pgsql));
        assert_eq!(
            driver(&serde_json::json!({"driver": "mysql"})),
            Ok(Driver::Mysql)
        );
        assert_eq!(
            driver(&serde_json::json!({"driver": "redis"})),
            Ok(Driver::Redis)
        );
        assert!(driver(&serde_json::json!({"driver": "oracle"})).is_err());

        assert_eq!(port(&ctx, Driver::Pgsql, &serde_json::json!({})), Ok(5432));
        assert_eq!(port(&ctx, Driver::Mysql, &serde_json::json!({})), Ok(3306));
        assert_eq!(port(&ctx, Driver::Redis, &serde_json::json!({})), Ok(6379));
        assert_eq!(
            port(&ctx, Driver::Mysql, &serde_json::json!({"port": 23306})),
            Ok(23306)
        );
        assert!(port(&ctx, Driver::Mysql, &serde_json::json!({"port": 0})).is_err());
    }
}
