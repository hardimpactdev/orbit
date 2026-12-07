//! The Gateway's one GitHub App and its pending registration, as Orbit's `GitHubAppStore` keeps them in the
//! `github.app*` Gateway settings: the App's public identity, its private key and webhook secret (encrypted with
//! `APP_KEY`), the last installation list read from GitHub, and the registration a browser redirect must match.
//! The registration keeps only a SHA-256 of its random state, so the database never holds a usable state.
//!
//! Only additions, so the previous Gateway still runs on the file.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE github_app (
        id              INTEGER PRIMARY KEY CHECK (id = 1),
        app_id          INTEGER NOT NULL CHECK (app_id > 0),
        slug            TEXT NOT NULL,
        name            TEXT NOT NULL,
        owner           TEXT NOT NULL,
        owner_type      TEXT NOT NULL CHECK (owner_type IN ('user', 'organization')),
        url             TEXT NOT NULL,
        private_key     TEXT NOT NULL,
        webhook_secret  TEXT,
        installations   TEXT,
        observed_at     TEXT,
        created_at      TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE github_app_registration (
        id           INTEGER PRIMARY KEY CHECK (id = 1),
        state_hash   TEXT NOT NULL,
        name         TEXT NOT NULL,
        owner        TEXT,
        gateway_url  TEXT NOT NULL,
        webhook_url  TEXT,
        expires_at   TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    Ok(())
}
