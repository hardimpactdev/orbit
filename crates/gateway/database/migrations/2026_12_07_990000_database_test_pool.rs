//! Adds test database pool metadata (`test_database`, `test_processes`) to `database_connections`
//! and the `database_test_leases` table that tracks per-slot leases Instances draw from a pool.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE database_connections ADD COLUMN test_database TEXT",
        "ALTER TABLE database_connections ADD COLUMN test_processes INTEGER",
        "CREATE TABLE database_test_leases (
            id            INTEGER PRIMARY KEY,
            connection_id INTEGER NOT NULL REFERENCES database_connections (id) ON DELETE CASCADE,
            slot          INTEGER NOT NULL,
            database_name TEXT NOT NULL,
            instance_id   INTEGER REFERENCES instances (id) ON DELETE SET NULL,
            holder        TEXT NOT NULL,
            leased_at     TEXT NOT NULL,
            expires_at    TEXT NOT NULL,
            UNIQUE (connection_id, slot)
        )",
        "CREATE INDEX database_test_leases_instance ON database_test_leases (instance_id)",
        "CREATE INDEX database_test_leases_expires ON database_test_leases (expires_at)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
