use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_agents (
            id INTEGER PRIMARY KEY,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            scope_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            role TEXT NOT NULL,
            scope TEXT NOT NULL,
            provider TEXT NOT NULL,
            model TEXT NOT NULL,
            effort TEXT NOT NULL,
            state TEXT NOT NULL,
            environment_id TEXT,
            conversation_id TEXT,
            created_at TEXT NOT NULL,
            UNIQUE (task_id, scope_id, role)
        )",
        "CREATE TABLE task_handoffs (
            id INTEGER PRIMARY KEY,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            work_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            agent_id INTEGER NOT NULL REFERENCES task_agents (id) ON DELETE CASCADE,
            run_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            commit_sha TEXT NOT NULL,
            receipt TEXT NOT NULL,
            created_at TEXT NOT NULL,
            UNIQUE (agent_id, run_id)
        )",
        "CREATE INDEX task_handoffs_work ON task_handoffs (task_id, work_id, kind, id)",
        "CREATE TABLE task_workflows (
            task_id INTEGER PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
            state TEXT NOT NULL
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
