//! The capacity a running production deploy reserved on its node (Orbit's `.capacity/instance-<id>.json`). Only adds.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE capacity_reservations (
            operation_id TEXT PRIMARY KEY,
            node TEXT NOT NULL,
            instance_id INTEGER NOT NULL,
            ram INTEGER NOT NULL,
            pool INTEGER NOT NULL,
            created_at TEXT NOT NULL
        )",
        "CREATE INDEX capacity_reservations_node ON capacity_reservations (node)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
