//! What the sqlx actions share: the login to the database role's server at the private address it publishes on, the input
//! rules, and a small runtime to drive one async session from an action's blocking thread.
//!
//! From the old Orbit agent's `sql_read.rs` (`pg_options`) and `database_run.rs` (`validate_password`) on
//! `feat/gateway-rust-migration`. The old actions first attached to the exact Docker run through its published port;
//! here the agent owns the server container, so the server's binding (database OID and postmaster start) guards a
//! long load instead.

use std::future::Future;
use std::net::Ipv4Addr;

use sqlx::ConnectOptions as _;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgSslMode};
use zeroize::Zeroizing;

use super::super::Context;

/// The longest password Orbit accepts for a login.
const PASSWORD_MAX: usize = 1024;

/// Error returned when a database password fails [`valid_password`].
pub const PASSWORD_ERROR: &str = "params.password must be 1 to 1024 printable ASCII characters";

/// Error returned when the server admin password fails [`valid_password`].
pub const ROOT_PASSWORD_ERROR: &str =
    "params.root_password must be 1 to 1024 printable ASCII characters";

/// A PostgreSQL password Orbit sends to the server: 1 to 1024 printable ASCII characters (`' '` through `'~'`).
pub fn valid_password(password: &str) -> bool {
    (1..=PASSWORD_MAX).contains(&password.len())
        && password.bytes().all(|b| (b' '..=b'~').contains(&b))
}

/// The server's admin password from `params.root_password`, validated under [`valid_password`].
pub fn root_password(params: &serde_json::Value) -> Result<&str, String> {
    let password = params["root_password"]
        .as_str()
        .ok_or_else(|| "params.root_password is required".to_owned())?;
    if !valid_password(password) {
        return Err(ROOT_PASSWORD_ERROR.into());
    }
    Ok(password)
}

/// The server's published address and `postgres` admin password for one admin sqlx session.
pub struct Admin {
    pub address: Ipv4Addr,
    password: Zeroizing<String>,
}

impl Admin {
    pub fn from_params(params: &serde_json::Value) -> Result<Self, String> {
        let address = address(params)?;
        let password = Zeroizing::new(root_password(params)?.to_owned());
        Ok(Self { address, password })
    }

    pub fn new(address: Ipv4Addr, password: &str) -> Self {
        Self {
            address,
            password: Zeroizing::new(password.to_owned()),
        }
    }

    pub fn options(
        &self,
        ctx: &Context,
        database: &str,
        statement_timeout: Option<&str>,
    ) -> PgConnectOptions {
        options(
            ctx,
            self.address,
            "postgres",
            &self.password,
            database,
            statement_timeout,
        )
    }

    pub async fn connect(
        &self,
        ctx: &Context,
        database: &str,
        statement_timeout: Option<&str>,
    ) -> Result<PgConnection, String> {
        connect(&self.options(ctx, database, statement_timeout)).await
    }
}

/// The server's address from `params.address`: the node's private IPv4 address the server publishes on, as the Gateway
/// recorded it at `database_server.create`. The server never publishes on 127.0.0.1.
pub fn address(params: &serde_json::Value) -> Result<Ipv4Addr, String> {
    params["address"]
        .as_str()
        .and_then(|a| a.parse().ok())
        .filter(Ipv4Addr::is_private)
        .ok_or_else(|| "params.address must be the server's private IPv4 address".into())
}

/// The login of `user` to `database` on the node's server at `address`. The server publishes only on the node's private
/// address and the Instance bridge, so the session needs no TLS. `statement_timeout` is in milliseconds; `None` keeps
/// the server's default.
pub fn options(
    ctx: &Context,
    address: Ipv4Addr,
    user: &str,
    password: &str,
    database: &str,
    statement_timeout: Option<&str>,
) -> PgConnectOptions {
    let mut options = PgConnectOptions::new()
        .host(&address.to_string())
        .port(ctx.roles.postgres_port)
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

pub async fn connect(options: &PgConnectOptions) -> Result<PgConnection, String> {
    options
        .connect()
        .await
        .map_err(|_| "database.connect_failed: the database login failed".to_string())
}

/// Whether a PostgreSQL sqlx error reports object-in-use (`55006`) or dependent objects (`2BP01`).
pub fn in_use_error(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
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
    fn passwords_are_bounded_printable_ascii() {
        assert!(valid_password("s3cret"));
        assert!(valid_password(" secret "));
        for bad in [
            "",
            "a\nb",
            "a\rb",
            "a\0b",
            "a\tb",
            "caf\u{e9}",
            &"x".repeat(PASSWORD_MAX + 1),
        ] {
            assert!(!valid_password(bad), "{bad:?}");
        }
    }
}
