use laravel::db::Transaction;

/// Honest task insights (`GET /api/v1/task-insights`). Additive.
///
/// - `task_attention_events`: each `needs_attention` flag of a top-level task, from when it was raised (`flagged_at`)
///   to when it was cleared, replaced by another reason, or ended with the task (`cleared_at`). At most one row of a
///   task is open, and a task flagged now gets its open row. Triggers on `tasks` keep the rows in the same statement
///   as the flag itself, whichever write changes it (`store::flag`, `store::clear`, `store::end`): a new reason
///   closes the open row and opens one, the same reason again only updates its message, and no reason closes it.
/// - `tasks.track_touchless`: whether the task counts toward the touchless share. A task created before this migration
///   has no recorded operator Activity target, so it cannot be judged and stays out (`0`); every later task counts.
/// - `tasks.external_commit`: `1` when the head of its merged pull request was not a commit Orbit published or an agent
///   delivered, so someone pushed to the task branch outside Orbit.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_attention_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            reason TEXT NOT NULL,
            message TEXT,
            flagged_at TEXT NOT NULL,
            cleared_at TEXT
        )",
        "CREATE INDEX task_attention_events_task ON task_attention_events (task_id, id)",
        "CREATE INDEX task_attention_events_flagged ON task_attention_events (flagged_at)",
        "CREATE INDEX task_attention_events_open ON task_attention_events (task_id) WHERE cleared_at IS NULL",
        "INSERT INTO task_attention_events (task_id, reason, message, flagged_at)
         SELECT id, attention_reason, attention_message, coalesce(attention_since, updated_at, created_at)
         FROM tasks WHERE attention_reason IS NOT NULL ORDER BY id",
        "CREATE TRIGGER tasks_attention_inserted AFTER INSERT ON tasks
         WHEN NEW.parent_id IS NULL AND NEW.attention_reason IS NOT NULL
         BEGIN
             INSERT INTO task_attention_events (task_id, reason, message, flagged_at)
             VALUES (NEW.id, NEW.attention_reason, NEW.attention_message,
                     coalesce(NEW.attention_since, NEW.updated_at));
         END",
        "CREATE TRIGGER tasks_attention_changed AFTER UPDATE OF attention_reason ON tasks
         WHEN NEW.parent_id IS NULL AND OLD.attention_reason IS NOT NEW.attention_reason
         BEGIN
             UPDATE task_attention_events SET cleared_at = NEW.updated_at
             WHERE task_id = NEW.id AND cleared_at IS NULL;
             INSERT INTO task_attention_events (task_id, reason, message, flagged_at)
             SELECT NEW.id, NEW.attention_reason, NEW.attention_message, NEW.updated_at
             WHERE NEW.attention_reason IS NOT NULL;
         END",
        "CREATE TRIGGER tasks_attention_message AFTER UPDATE OF attention_message ON tasks
         WHEN NEW.parent_id IS NULL AND NEW.attention_reason IS NOT NULL
             AND OLD.attention_reason IS NEW.attention_reason AND OLD.attention_message IS NOT NEW.attention_message
         BEGIN
             UPDATE task_attention_events SET message = NEW.attention_message
             WHERE task_id = NEW.id AND cleared_at IS NULL;
         END",
        "ALTER TABLE tasks ADD COLUMN track_touchless INTEGER NOT NULL DEFAULT 1",
        "UPDATE tasks SET track_touchless = 0",
        "ALTER TABLE tasks ADD COLUMN external_commit INTEGER NOT NULL DEFAULT 0",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
