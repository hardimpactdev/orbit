use laravel::db::Transaction;

/// Durable, strictly non-secret ownership, host-wide 2-slot reservation, per-label exclusivity,
/// and quarantine tables for opt-in private native macOS GitHub Actions Scale Set workloads
/// (`ci.scaleset_macos_native`).
///
/// Enforces at the SQLite level across restarts:
/// - At most 1 active or quarantined Hub-owned Scale Set per `scale_set_name`.
/// - At most 1 active or quarantined assignment per `scale_set_name` (preventing live same-label
///   collisions because real GitHub JIT configs bind to a Scale Set rather than a `runnerRequestId`).
/// - At most 1 active or quarantined assignment per `(node, host_slot)` for `host_slot IN (0, 1)`,
///   implementing the host-wide hard cap of 2 concurrent slots across all projects without VM
///   dependencies.
/// - No duplicate concurrent active assignments for the same `(repository_id, workflow_run_id,
///   run_attempt, job_id)` or `(repository_id, workflow_run_id, run_attempt, job_name)`.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE ci_scaleset_macos_sets (
            id TEXT PRIMARY KEY,
            node TEXT NOT NULL,
            organization TEXT NOT NULL,
            organization_id INTEGER NOT NULL,
            installation_id INTEGER NOT NULL,
            repository TEXT NOT NULL,
            repository_id INTEGER NOT NULL,
            scale_set_name TEXT NOT NULL,
            runner_group_id INTEGER NOT NULL,
            owner_name TEXT NOT NULL,
            scale_set_id INTEGER,
            session_id TEXT,
            phase TEXT NOT NULL,
            quarantine_reason TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
        "CREATE UNIQUE INDEX idx_ci_scaleset_macos_sets_active
         ON ci_scaleset_macos_sets (scale_set_name)
         WHERE phase != 'cleaned'",
        "CREATE TABLE ci_scaleset_macos_assignments (
            operation_id TEXT PRIMARY KEY REFERENCES operations(id) ON DELETE CASCADE,
            run_id TEXT NOT NULL UNIQUE,
            node TEXT NOT NULL,
            host_slot INTEGER CHECK (host_slot IS NULL OR host_slot IN (0, 1)),
            set_record_id TEXT REFERENCES ci_scaleset_macos_sets(id),
            organization TEXT NOT NULL,
            organization_id INTEGER NOT NULL,
            installation_id INTEGER NOT NULL,
            repository TEXT NOT NULL,
            repository_id INTEGER NOT NULL,
            scale_set_name TEXT NOT NULL,
            runner_group_id INTEGER NOT NULL,
            workflow_path TEXT NOT NULL,
            git_ref TEXT NOT NULL,
            head_sha TEXT NOT NULL,
            workflow_run_id INTEGER NOT NULL,
            run_attempt INTEGER NOT NULL,
            job_name TEXT NOT NULL,
            job_id INTEGER NOT NULL,
            scale_set_id INTEGER,
            runner_request_id INTEGER,
            queue_job_id TEXT,
            runner_name TEXT,
            runner_id INTEGER,
            order_id TEXT,
            technician_slot TEXT,
            phase TEXT NOT NULL,
            hub_cleanup_verified INTEGER NOT NULL DEFAULT 0 CHECK (hub_cleanup_verified IN (0, 1)),
            technician_cleanup_verified INTEGER NOT NULL DEFAULT 0 CHECK (technician_cleanup_verified IN (0, 1)),
            quarantine_reason TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
        "CREATE UNIQUE INDEX idx_ci_scaleset_macos_active_slot
         ON ci_scaleset_macos_assignments (node, host_slot)
         WHERE host_slot IS NOT NULL AND phase != 'cleaned'",
        "CREATE UNIQUE INDEX idx_ci_scaleset_macos_active_label
         ON ci_scaleset_macos_assignments (scale_set_name)
         WHERE phase != 'cleaned'",
        "CREATE UNIQUE INDEX idx_ci_scaleset_macos_active_job
         ON ci_scaleset_macos_assignments (repository_id, workflow_run_id, run_attempt, job_id)
         WHERE phase != 'cleaned'",
        "CREATE UNIQUE INDEX idx_ci_scaleset_macos_active_job_name
         ON ci_scaleset_macos_assignments (repository_id, workflow_run_id, run_attempt, job_name)
         WHERE phase != 'cleaned'",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
