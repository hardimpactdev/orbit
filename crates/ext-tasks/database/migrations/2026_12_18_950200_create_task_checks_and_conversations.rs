use laravel::db::Transaction;

/// Durable task evidence. `task_checks` keeps each Gateway check settlement after its workflow ends: one row per
/// check Operation, and one per handoff, kind and commit for a settlement with no recorded Operation, so a replay never
/// adds a second row. `task_agent_conversations` keeps each Conn conversation an agent ran in, with that
/// conversation's own latest metrics, so a new conversation never erases an earlier one. Only the conversations the
/// agents hold now are seeded: an earlier conversation the old schema overwrote cannot be recovered.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_checks (
            id INTEGER PRIMARY KEY,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            work_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            handoff_id INTEGER NOT NULL,
            operation_id TEXT,
            kind TEXT NOT NULL,
            commit_sha TEXT NOT NULL,
            status TEXT NOT NULL,
            exit_code INTEGER,
            safe_summary TEXT NOT NULL,
            created_at TEXT NOT NULL
        )",
        "CREATE UNIQUE INDEX task_checks_operation ON task_checks (operation_id)
            WHERE operation_id IS NOT NULL",
        "CREATE UNIQUE INDEX task_checks_unkeyed ON task_checks (task_id, handoff_id, kind, commit_sha)
            WHERE operation_id IS NULL",
        "CREATE INDEX task_checks_work ON task_checks (task_id, work_id, id)",
        "CREATE TABLE task_agent_conversations (
            id INTEGER PRIMARY KEY,
            agent_id INTEGER NOT NULL REFERENCES task_agents (id) ON DELETE CASCADE,
            environment_id TEXT NOT NULL,
            conversation_id TEXT NOT NULL,
            provider TEXT NOT NULL,
            model TEXT NOT NULL,
            effort TEXT,
            accepted_at TEXT,
            usage TEXT,
            line_diff TEXT,
            metrics_updated_at TEXT,
            UNIQUE (agent_id, environment_id, conversation_id)
        )",
        "INSERT INTO task_agent_conversations
            (agent_id, environment_id, conversation_id, provider, model, effort, usage, line_diff)
         SELECT id, environment_id, conversation_id, provider, model, NULLIF(effort, ''), usage, line_diff
         FROM task_agents WHERE environment_id IS NOT NULL AND conversation_id IS NOT NULL
         ORDER BY id",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
