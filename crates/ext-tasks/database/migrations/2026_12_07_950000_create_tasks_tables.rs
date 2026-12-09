//! The tasks extension's tables. A task and its subtasks share `tasks`: a subtask has a `parent_id` and a `position`.
//! A task's own `deliverables` are null while it has none of its own (it has subtasks, or no work yet). `attention_*`
//! store a task’s attention state. `task_project_settings` stores Project overrides to `task_orchestration`.
//! Deleting a Project cascades to its tasks and settings.

use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE tasks (
        id                INTEGER PRIMARY KEY,
        project_id        INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        parent_id         INTEGER REFERENCES tasks (id) ON DELETE CASCADE,
        position          INTEGER,
        title             TEXT NOT NULL,
        brief             TEXT NOT NULL,
        status            TEXT NOT NULL,
        deliverables      TEXT,
        issue             INTEGER,
        attention_reason  TEXT,
        attention_message TEXT,
        attention_since   TEXT,
        ready_at          TEXT,
        started_at        TEXT,
        ended_at          TEXT,
        created_at        TEXT NOT NULL,
        updated_at        TEXT NOT NULL,
        CHECK ((parent_id IS NULL) = (position IS NULL))
    )",
    )
    .statement()
    .await?;
    tx.query("CREATE INDEX tasks_project ON tasks (project_id, id)")
        .statement()
        .await?;
    tx.query("CREATE INDEX tasks_parent ON tasks (parent_id, position)")
        .statement()
        .await?;
    tx.query(
        "CREATE TABLE task_project_settings (
        project_id        INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
        implementer_agent TEXT NOT NULL,
        reviewer_agent    TEXT NOT NULL,
        updated_at        TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    Ok(())
}
