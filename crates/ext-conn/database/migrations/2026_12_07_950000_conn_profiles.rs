//! Conn profiles and the node each binds to one.
//!
//! - `conn_profiles`: a named settings document (`settings`, JSON) with its document version and, in `section_meta`,
//!   each written section's `{version, updated_at, updated_by}`.
//! - `conn_profile_bindings`: the one profile a node shares settings through. It goes with its node or its profile.
//!
//! Only additions.

use laravel::db::AnyTransaction;

pub(crate) async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE conn_profiles (
            id               INTEGER PRIMARY KEY,
            name             TEXT NOT NULL UNIQUE,
            settings         TEXT NOT NULL,
            settings_version INTEGER NOT NULL,
            section_meta     TEXT NOT NULL,
            created_at       TEXT NOT NULL,
            updated_at       TEXT NOT NULL
        )",
        "CREATE TABLE conn_profile_bindings (
            node       TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
            profile_id INTEGER NOT NULL REFERENCES conn_profiles (id) ON DELETE CASCADE,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
        "CREATE INDEX conn_profile_bindings_profile ON conn_profile_bindings (profile_id)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
