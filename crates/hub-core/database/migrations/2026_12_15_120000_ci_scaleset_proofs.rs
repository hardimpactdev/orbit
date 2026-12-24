use laravel::db::Transaction;

/// Durable, strictly non-secret ownership, intent, and quarantine state for bounded single-job
/// GitHub Actions Scale Set proofs (`ci.scaleset_proof`).
///
/// The partial unique index on `slot` where `phase != 'cleaned'` enforces single-proof admission
/// in SQLite across restarts until verified cleanup succeeds on both Hub and Technician.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE ci_scaleset_proofs (
            operation_id TEXT PRIMARY KEY REFERENCES operations(id) ON DELETE CASCADE,
            run_id TEXT NOT NULL UNIQUE,
            slot INTEGER NOT NULL DEFAULT 1 CHECK (slot = 1),
            node TEXT NOT NULL,
            organization TEXT NOT NULL,
            installation_id INTEGER NOT NULL,
            repository TEXT NOT NULL,
            repository_id INTEGER NOT NULL,
            scale_set_name TEXT NOT NULL,
            runner_group_id INTEGER NOT NULL,
            owner_name TEXT NOT NULL,
            scale_set_id INTEGER,
            session_id TEXT,
            runner_request_id INTEGER,
            runner_name TEXT,
            container_name TEXT,
            image_alias TEXT NOT NULL,
            image_fingerprint TEXT NOT NULL,
            runner_id INTEGER,
            order_id TEXT,
            phase TEXT NOT NULL,
            hub_cleanup_verified INTEGER NOT NULL DEFAULT 0 CHECK (hub_cleanup_verified IN (0, 1)),
            technician_cleanup_verified INTEGER NOT NULL DEFAULT 0 CHECK (technician_cleanup_verified IN (0, 1)),
            quarantine_reason TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
        "CREATE UNIQUE INDEX idx_ci_scaleset_proofs_single_active
         ON ci_scaleset_proofs (slot)
         WHERE phase != 'cleaned'",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
