use laravel::db::Transaction;

/// Who owns the run of a `workflow` Project schedule, its restricted Instance and its deadlines. Every column is `NULL`
/// for a run of another target.
///
/// `lifecycle_phase` has one owner at a time: each step out of `queued` or `running` is one conditional update, so a
/// publication, a repair and a cleanup never work on the same Instance. `head_commit`, `publish_state`,
/// `publish_attempts` and `pr_*` belong to the publication of the run's branch.
///
/// The ids have no foreign keys, as those of every run: a run outlives its Instance.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "ALTER TABLE project_schedule_runs ADD COLUMN lifecycle_phase TEXT
            CHECK (lifecycle_phase IN ('queued', 'running', 'publishing', 'cleaning_up', 'handed_off', 'terminal'))",
        // How its workflow said it ended.
        "ALTER TABLE project_schedule_runs ADD COLUMN outcome TEXT
            CHECK (outcome IN ('noop', 'ineligible', 'upgrade_failed', 'cancelled'))",
        "ALTER TABLE project_schedule_runs ADD COLUMN instance_name TEXT",
        "ALTER TABLE project_schedule_runs ADD COLUMN instance_id INTEGER",
        "ALTER TABLE project_schedule_runs ADD COLUMN base_commit TEXT",
        "ALTER TABLE project_schedule_runs ADD COLUMN head_commit TEXT",
        "ALTER TABLE project_schedule_runs ADD COLUMN publish_branch TEXT",
        "ALTER TABLE project_schedule_runs ADD COLUMN publish_state TEXT",
        "ALTER TABLE project_schedule_runs ADD COLUMN publish_attempts INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE project_schedule_runs ADD COLUMN pr_title TEXT",
        "ALTER TABLE project_schedule_runs ADD COLUMN pr_body TEXT",
        "ALTER TABLE project_schedule_runs ADD COLUMN pr_number INTEGER",
        "ALTER TABLE project_schedule_runs ADD COLUMN pr_url TEXT",
        "ALTER TABLE project_schedule_runs ADD COLUMN queue_expires_at TEXT",
        "ALTER TABLE project_schedule_runs ADD COLUMN timeout_at TEXT",
        // An Instance belongs to one run. Its id is never used again.
        "CREATE UNIQUE INDEX project_schedule_runs_instance
            ON project_schedule_runs (instance_id) WHERE instance_id IS NOT NULL",
        "CREATE INDEX project_schedule_runs_lifecycle
            ON project_schedule_runs (lifecycle_phase)
            WHERE lifecycle_phase IS NOT NULL AND lifecycle_phase != 'terminal'",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
