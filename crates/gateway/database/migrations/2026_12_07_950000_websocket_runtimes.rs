//! Reverb runtime reports per websocket node (Orbit's `websocket_runtimes`): the boot, applied registry epoch and
//! revision, sequence, serving state and Gateway-clock report time from `<prefix>.agent.<node>.websocket_runtime`.
//! Only adds.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE websocket_runtimes (
            node             TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
            boot_id          TEXT,
            epoch            TEXT,
            applied_revision INTEGER,
            report_sequence  INTEGER NOT NULL DEFAULT 0,
            state            TEXT,
            error            TEXT,
            app_count        INTEGER,
            reported_at      TEXT
        )",
    )
    .statement()
    .await?;
    Ok(())
}
