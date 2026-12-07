//! Each development Instance's Conn Server and the held sessions callers read for it, as Orbit keeps them in
//! `conn_environments` and `conn_pairings` (`held = 1`).
//!
//! - `conn_environments`: one row per development Instance, made with it: the node port reserved for the server's proxy
//!   (unique on its node), the URL callers reach it at, and the environment id the server reported once it ran.
//! - `conn_held_sessions`: one session a consumer node holds on an Instance's server, which lasts until revoked. Its token
//!   is encrypted with `APP_KEY`. `issuing` while the issue runs, `held` once it is there, `revoking` once the consumer's
//!   access to the serving node ended and until the server revoked it.
//!
//! Only additions, so the previous Gateway still runs on the file.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE conn_environments (
            instance_id    INTEGER PRIMARY KEY REFERENCES instances (id) ON DELETE CASCADE,
            node           TEXT NOT NULL,
            port           INTEGER NOT NULL,
            url            TEXT NOT NULL,
            environment_id TEXT UNIQUE,
            created_at     TEXT NOT NULL,
            updated_at     TEXT NOT NULL,
            UNIQUE (node, port)
        )",
        "CREATE TABLE conn_held_sessions (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
            consumer    TEXT NOT NULL,
            subject     TEXT NOT NULL UNIQUE,
            status      TEXT NOT NULL,
            session_id  TEXT,
            token       TEXT,
            created_at  TEXT NOT NULL,
            updated_at  TEXT NOT NULL
        )",
        "CREATE UNIQUE INDEX conn_held_sessions_open ON conn_held_sessions (instance_id, consumer)
            WHERE status IN ('issuing', 'held')",
        "CREATE INDEX conn_held_sessions_consumer ON conn_held_sessions (consumer)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
