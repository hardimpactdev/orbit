use laravel::db::Transaction;

/// Who a restricted Instance is for (`db::instances::RestrictedGuestOwner`): the copy of a task, of the run of a workflow, or
/// one that a caller of `instance:create` named. Only the first two take `task_slots`.
///
/// The rows from before are told apart by what made them. A run names its Instance by id, or by the name it reserved while its
/// create has not ended, and that name starts with `sched-`, which no caller may use. The tasks extension generates
/// `task-<task id>-<32 hex digits>`. A caller may use any other name, one that starts with `task-` or `run-` included.
///
/// The default is for the previous release only, after a rollback that keeps the database: it names no owner, and it counts
/// every restricted Instance as a task's.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "ALTER TABLE instance_restricted_guests ADD COLUMN owner TEXT NOT NULL DEFAULT 'task'
            CHECK (owner IN ('task', 'schedule_run', 'caller'))",
        "UPDATE instance_restricted_guests SET owner = (
            SELECT CASE
                WHEN i.name LIKE 'sched-%'
                    OR EXISTS (SELECT 1 FROM project_schedule_runs r WHERE r.instance_id = i.id)
                    OR EXISTS (
                        SELECT 1 FROM project_schedule_runs r
                        JOIN project_schedules s ON s.id = r.project_schedule_id
                        WHERE r.instance_id IS NULL AND r.instance_name = i.name AND s.project_id = i.project_id
                    ) THEN 'schedule_run'
                WHEN length(i.name) >= 39
                    AND substr(i.name, 1, 5) = 'task-'
                    AND substr(i.name, 6, length(i.name) - 38) NOT GLOB '*[^0-9]*'
                    AND substr(i.name, -33, 1) = '-'
                    AND substr(i.name, -32) NOT GLOB '*[^0-9a-f]*' THEN 'task'
                ELSE 'caller'
            END
            FROM instances i WHERE i.id = instance_restricted_guests.instance_id
        )",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
