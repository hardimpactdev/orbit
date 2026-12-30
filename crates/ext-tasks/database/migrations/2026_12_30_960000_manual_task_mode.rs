use laravel::db::Transaction;

/// `tasks.task_mode` says whether a task is `manual` or `autopilot`. It is read from `tasks.mode`, the one place the mode
/// is stored: `interactive` reads as `manual`, and `automated`, or the null that stands for it, as `autopilot`. So a task
/// that the previous Hub creates while a release is switched back has its own mode here too.
///
/// - `tasks.owner_environment_id` and `owner_thread_id` name the Conn thread that steers a task, both or neither.
/// - `task_project_settings.task_mode` is the mode of a Project's new tasks; null means `manual`.
/// - `task_interventions` records each change a caller made to the course a manual task would have taken. A review
///   override keeps the digest of the objectives it was given for.
///
/// Additive: the previous Hub still reads its tasks when a release switches back.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in STATEMENTS {
        tx.query(statement).statement().await?;
    }
    Ok(())
}

pub(crate) const STATEMENTS: [&str; 8] = [
    "ALTER TABLE tasks ADD COLUMN task_mode TEXT
         GENERATED ALWAYS AS (CASE WHEN mode IS 'interactive' THEN 'manual' ELSE 'autopilot' END) VIRTUAL",
    "ALTER TABLE tasks ADD COLUMN owner_environment_id TEXT",
    "ALTER TABLE tasks ADD COLUMN owner_thread_id TEXT
         CHECK ((owner_thread_id IS NULL) = (owner_environment_id IS NULL))",
    "CREATE INDEX tasks_owner ON tasks (owner_environment_id, owner_thread_id)
         WHERE owner_thread_id IS NOT NULL",
    "ALTER TABLE task_project_settings ADD COLUMN task_mode TEXT
         CHECK (task_mode IN ('manual', 'autopilot'))",
    "CREATE TABLE task_interventions (
         id         INTEGER PRIMARY KEY AUTOINCREMENT,
         task_id    INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
         kind       TEXT NOT NULL,
         gate       TEXT,
         reason     TEXT,
         commit_sha TEXT,
         handoff_id INTEGER REFERENCES task_handoffs (id) ON DELETE CASCADE,
         objectives_sha256 TEXT,
         created_at TEXT NOT NULL
     )",
    "CREATE INDEX task_interventions_task ON task_interventions (task_id, id)",
    "CREATE INDEX task_interventions_created ON task_interventions (created_at)",
];
