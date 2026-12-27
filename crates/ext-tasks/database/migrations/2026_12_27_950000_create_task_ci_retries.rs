use laravel::db::Transaction;

/// The one automatic rerun a pull request head gets for hosted CI failures its change did not cause
/// (`pulls/retry.rs`). A row is written before GitHub is asked, so no restart or duplicate event asks twice.
///
/// - `claimed`: the rerun was about to be requested; its outcome is not known.
/// - `pending`: GitHub accepted it.
/// - `cleared`: the checks turned green, or the failure did not repeat.
/// - `held`: a newer completed attempt repeated a claimed failure. The row outlives its head: it holds the pull request
///   until a newer approved head is green and a delivery made after the repeat documents its repair. `repeat_handoff_id`
///   is the task's last receipt when the failure last came back.
///
/// `signatures` are the claimed failures and `repeated` those that came back, both as JSON. A pull request without a
/// row, as every one from before, has its rerun left.
///
/// `task_main_repairs.signatures` are the failures a shared repair was opened for, as JSON; null for one opened before
/// they were kept or from a merge group.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE task_ci_retries (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            pull_request INTEGER NOT NULL,
            head_sha TEXT NOT NULL,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            run_id INTEGER NOT NULL,
            attempt INTEGER NOT NULL,
            state TEXT NOT NULL CHECK (state IN ('claimed', 'pending', 'cleared', 'held')),
            signatures TEXT NOT NULL,
            evidence TEXT NOT NULL,
            repeat_head_sha TEXT,
            repeat_run_id INTEGER,
            repeat_attempt INTEGER,
            repeated TEXT,
            repeat_evidence TEXT,
            repeat_handoff_id INTEGER,
            claimed_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (project_id, pull_request, head_sha)
        )",
    )
    .statement()
    .await?;
    tx.query("CREATE INDEX task_ci_retries_held ON task_ci_retries (project_id) WHERE state = 'held'")
        .statement()
        .await?;
    tx.query("ALTER TABLE task_main_repairs ADD COLUMN signatures TEXT")
        .statement()
        .await?;
    Ok(())
}
