//! Adopted Caddy servers: the node's own Caddy that Orbit took over in place (`caddy_adoptions`), with the sites and
//! certificates it serves, and the backups each adoption made (`caddy_backups`). Only adds.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE caddy_adoptions (
            node          TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
            status        TEXT NOT NULL,
            unit          TEXT NOT NULL,
            caddyfile     TEXT NOT NULL,
            sha256        TEXT NOT NULL,
            backup        TEXT,
            storage       TEXT NOT NULL,
            https_port    INTEGER NOT NULL,
            preamble      TEXT NOT NULL,
            sites         TEXT NOT NULL,
            certificates  TEXT NOT NULL,
            error_code    TEXT,
            created_at    TEXT NOT NULL,
            updated_at    TEXT NOT NULL
        )",
        "CREATE TABLE caddy_backups (
            id           INTEGER PRIMARY KEY,
            node         TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
            backup       TEXT NOT NULL,
            path         TEXT NOT NULL,
            caddyfile    TEXT NOT NULL,
            sha256       TEXT NOT NULL,
            created_at   TEXT NOT NULL,
            restored_at  TEXT,
            UNIQUE (node, backup)
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
