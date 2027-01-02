use laravel::db::Transaction;

/// The events a task's owner thread is told (`crate::deliveries`). Additive.
///
/// - `task_deliveries` is the outbox, one row per event. `sequence` is its Hub-wide number: `AUTOINCREMENT` never gives
///   one again, also not after its row went or a later task took a deleted task's ID, so it rises for every task.
///   `task` is the event's own copy of the task, and there is no foreign key on purpose: the owner of a deleted task is
///   still told.
/// - `task_delivery_states` holds whom a task last told what (`seen`; null while nothing was told since the upgrade), and
///   whether its last event ended it for its owner.
/// - `task_stalled_runs` holds the run a task's last `turn_stalled` was about. It outlives a change of the owner.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in STATEMENTS {
        tx.query(statement).statement().await?;
    }
    Ok(())
}

pub(crate) const STATEMENTS: [&str; 6] = [
    "CREATE TABLE task_deliveries (
         sequence        INTEGER PRIMARY KEY AUTOINCREMENT,
         task_id         INTEGER NOT NULL,
         environment_id  TEXT NOT NULL,
         thread_id       TEXT NOT NULL,
         kind            TEXT NOT NULL,
         task            TEXT NOT NULL,
         state           TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'delivered', 'failed')),
         attempts        INTEGER NOT NULL DEFAULT 0,
         next_attempt_at TEXT NOT NULL,
         last_error      TEXT,
         created_at      TEXT NOT NULL,
         updated_at      TEXT NOT NULL
     )",
    "CREATE INDEX task_deliveries_pending ON task_deliveries (environment_id, thread_id, sequence)
         WHERE state = 'pending'",
    "CREATE INDEX task_deliveries_done ON task_deliveries (updated_at) WHERE state <> 'pending'",
    "CREATE TABLE task_delivery_states (
         task_id        INTEGER PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
         environment_id TEXT NOT NULL,
         thread_id      TEXT NOT NULL,
         seen           TEXT,
         ended          INTEGER NOT NULL DEFAULT 0
     )",
    "INSERT INTO task_delivery_states (task_id, environment_id, thread_id)
         SELECT id, owner_environment_id, owner_thread_id FROM tasks
         WHERE owner_thread_id IS NOT NULL AND parent_id IS NULL AND ended_at IS NULL",
    "CREATE TABLE task_stalled_runs (
         task_id INTEGER PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
         run_id  TEXT NOT NULL
     )",
];
