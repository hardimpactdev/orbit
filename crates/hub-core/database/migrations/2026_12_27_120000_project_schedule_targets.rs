use laravel::db::Transaction;

/// What a Project schedule starts, whether it does, and its runs. Rows from before are enabled `command` schedules.
///
/// `next_run_at` and `last_run_*` belong to the Hub's own scheduler: a `command` runs from systemd timers.
///
/// A run keeps the ids of its Schedule, Operation, task and workflow run without foreign keys. Clearing the
/// `schedule_id` of two runs of one fan-out would make them collide in the unique indexes, and so refuse to delete the
/// Instances they ran on.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "ALTER TABLE project_schedules ADD COLUMN target_kind TEXT NOT NULL DEFAULT 'command'
            CHECK (target_kind IN ('command', 'operation', 'task', 'workflow'))",
        "ALTER TABLE project_schedules ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1))",
        "ALTER TABLE project_schedules ADD COLUMN concurrency TEXT NOT NULL DEFAULT 'forbid'
            CHECK (concurrency IN ('forbid', 'allow'))",
        "ALTER TABLE project_schedules ADD COLUMN next_run_at TEXT",
        "ALTER TABLE project_schedules ADD COLUMN last_run_at TEXT",
        "ALTER TABLE project_schedules ADD COLUMN last_run_status TEXT",
        "CREATE TABLE project_schedule_runs (
            id TEXT PRIMARY KEY,
            project_schedule_id TEXT NOT NULL REFERENCES project_schedules (id) ON DELETE CASCADE,
            trigger TEXT NOT NULL CHECK (trigger IN ('scheduled', 'manual')),
            scheduled_for TEXT,
            idempotency_key TEXT,
            status TEXT NOT NULL,
            error_code TEXT,
            schedule_id TEXT,
            operation_id TEXT,
            task_id INTEGER,
            workflow_run_id TEXT,
            created_at TEXT NOT NULL,
            started_at TEXT,
            finished_at TEXT
        )",
        // One Hub-started run per calendar time.
        "CREATE UNIQUE INDEX project_schedule_runs_scheduled_for
            ON project_schedule_runs (project_schedule_id, scheduled_for)
            WHERE scheduled_for IS NOT NULL AND schedule_id IS NULL",
        // One run per request, and per Instance's Schedule when the request fans out.
        "CREATE UNIQUE INDEX project_schedule_runs_idempotency_key
            ON project_schedule_runs (project_schedule_id, COALESCE(schedule_id, ''), idempotency_key)
            WHERE idempotency_key IS NOT NULL",
        // One record of each timer run a node reports.
        "CREATE UNIQUE INDEX project_schedule_runs_reported
            ON project_schedule_runs (schedule_id, started_at)
            WHERE schedule_id IS NOT NULL AND trigger = 'scheduled'",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
