//! What the sqlx actions share: the login to the database role's server at its published loopback port, the input
//! rules, and a small runtime to drive one async session from an action's blocking thread.
//!
//! From the old Orbit agent's `sql_read.rs` (`pg_options`) and `database_run.rs` (`validate_password`) on
//! `feat/gateway-rust-migration`. The old actions first attached to the exact Docker run through its published port;
//! here the agent owns the server container, so the server's binding (database OID and postmaster start) guards a
//! long load instead.

use std::future::Future;

use sqlx::ConnectOptions as _;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgSslMode};

use super::super::Context;

/// The longest password Orbit accepts for a login.
const PASSWORD_MAX: usize = 1024;

/// A password Orbit sends to the server: present, bounded and one line.
pub fn valid_password(password: &str) -> bool {
    !password.is_empty() && password.len() <= PASSWORD_MAX && !password.contains(['\0', '\n', '\r'])
}

/// The login of `user` to `database` on the node's server. The server publishes only on 127.0.0.1, so the session
/// needs no TLS. `statement_timeout` is in milliseconds; `None` keeps the server's default.
pub fn options(
    ctx: &Context,
    user: &str,
    password: &str,
    database: &str,
    statement_timeout: Option<&str>,
) -> PgConnectOptions {
    let mut options = PgConnectOptions::new()
        .host("127.0.0.1")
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
    fn passwords_are_one_bounded_line() {
        assert!(valid_password("s3cret"));
        for bad in ["", "a\nb", "a\rb", "a\0b", &"x".repeat(PASSWORD_MAX + 1)] {
            assert!(!valid_password(bad), "{bad:?}");
        }
    }
}
