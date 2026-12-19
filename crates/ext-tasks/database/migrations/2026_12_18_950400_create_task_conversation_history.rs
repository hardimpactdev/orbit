use laravel::db::Transaction;

/// A trigger that refuses an export write once the conversation's task is archived.
macro_rules! archived_guard {
    ($name:literal, $event:literal, $table:literal) => {
        concat!(
            "CREATE TRIGGER ",
            $name,
            " BEFORE ",
            $event,
            " ON ",
            $table,
            " WHEN EXISTS (SELECT 1 FROM task_agent_conversations c
                JOIN task_agents a ON a.id = c.agent_id
                JOIN tasks t ON t.id = a.task_id
                WHERE c.id = NEW.conversation_id AND t.archived_at IS NOT NULL)
             BEGIN SELECT RAISE(ABORT, 'tasks.archived'); END"
        )
    };
}

/// Temporary conversation history and explicit task archival (`task:archive`, ADR 0279).
///
/// `tasks.archived_at` records when a task was archived; Orbit never sets it by itself. `task_conversation_exports`
/// holds the one temporary, redacted export Station hands over for each recorded conversation, and
/// `task_conversation_child_exports` the child threads captured under it. Both keep their message content and tool
/// activity apart from the durable conversation metadata, usage and line diffs in `task_agent_conversations`, cascade
/// from its rows, and do not depend on `task_instances`, so a destroyed task instance leaves them in place.
///
/// The triggers refuse every export write once the conversation's task is archived, inside the write's own
/// transaction: an export racing `task:archive` either commits first and is purged with the rest, or is refused.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE tasks ADD COLUMN archived_at TEXT",
        "CREATE TABLE task_conversation_exports (
            conversation_id INTEGER PRIMARY KEY REFERENCES task_agent_conversations (id) ON DELETE CASCADE,
            messages TEXT NOT NULL,
            tool_activity TEXT NOT NULL,
            exported_at TEXT NOT NULL
        )",
        "CREATE TABLE task_conversation_child_exports (
            conversation_id INTEGER NOT NULL REFERENCES task_agent_conversations (id) ON DELETE CASCADE,
            environment_id TEXT NOT NULL,
            child_thread_id TEXT NOT NULL,
            messages TEXT NOT NULL,
            tool_activity TEXT NOT NULL,
            exported_at TEXT NOT NULL,
            PRIMARY KEY (conversation_id, environment_id, child_thread_id)
        )",
        archived_guard!(
            "task_conversation_exports_archived_insert",
            "INSERT",
            "task_conversation_exports"
        ),
        archived_guard!(
            "task_conversation_exports_archived_update",
            "UPDATE",
            "task_conversation_exports"
        ),
        archived_guard!(
            "task_conversation_child_exports_archived_insert",
            "INSERT",
            "task_conversation_child_exports"
        ),
        archived_guard!(
            "task_conversation_child_exports_archived_update",
            "UPDATE",
            "task_conversation_child_exports"
        ),
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
