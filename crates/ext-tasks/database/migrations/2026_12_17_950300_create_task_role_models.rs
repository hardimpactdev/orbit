use laravel::db::Transaction;

/// Role model selections (`task:model-set` and the `task_models` Project setting) and the selection each relay
/// request froze. Additive only: an existing task, Project and agent keeps its rows, and an agent with no recorded
/// turn keeps the selection it launched with.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_role_models (
            task_id    INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            role       TEXT NOT NULL,
            provider   TEXT NOT NULL,
            model      TEXT NOT NULL,
            effort     TEXT,
            revision   INTEGER NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (task_id, role)
        )",
        "CREATE TABLE task_project_role_models (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            role       TEXT NOT NULL,
            provider   TEXT NOT NULL,
            model      TEXT NOT NULL,
            effort     TEXT,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (project_id, role)
        )",
        "CREATE TABLE task_agent_turns (
            id         INTEGER PRIMARY KEY,
            agent_id   INTEGER NOT NULL REFERENCES task_agents (id) ON DELETE CASCADE,
            request_id TEXT NOT NULL UNIQUE,
            provider   TEXT NOT NULL,
            model      TEXT NOT NULL,
            effort     TEXT,
            accepted   INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL
        )",
        "CREATE INDEX task_agent_turns_agent ON task_agent_turns (agent_id, id)",
        // The requested start policy the task Instance's model guard was written from; NULL is the default policy.
        "ALTER TABLE task_instances ADD COLUMN applied_policy TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
