//! The production deploy pipeline: each production Instance's deploy steps (commands are secrets, `Encrypted`), the
//! deployment history of deploys and rollbacks, and an Instance's deployment settings (branch override, shared paths)
//! and automatic deployment (on or off, its `merge_check` gate, the history row it resumed after, the last tick's
//! result). Only adds.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE instance_deploy_steps (
        instance_id     INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
        position        INTEGER NOT NULL,
        name            TEXT NOT NULL,
        phase           TEXT NOT NULL,
        command         TEXT NOT NULL,
        timeout_seconds INTEGER NOT NULL,
        required        INTEGER NOT NULL,
        PRIMARY KEY (instance_id, name)
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE deployments (
        id                INTEGER PRIMARY KEY AUTOINCREMENT,
        instance_id       INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
        operation         TEXT NOT NULL UNIQUE,
        kind              TEXT NOT NULL,
        origin            TEXT NOT NULL,
        branch            TEXT,
        target_commit     TEXT,
        from_commit       TEXT,
        status            TEXT NOT NULL,
        failed_step       TEXT,
        error_code        TEXT,
        selected_release  TEXT,
        events            TEXT NOT NULL DEFAULT '[]',
        best_effort_steps TEXT,
        started_at        TEXT NOT NULL,
        finished_at       TEXT
    )",
    )
    .statement()
    .await?;
    for statement in [
        "CREATE INDEX deployments_instance ON deployments (instance_id, id)",
        "ALTER TABLE instances ADD COLUMN deployment_branch TEXT",
        "ALTER TABLE instances ADD COLUMN shared_paths TEXT",
        "ALTER TABLE instances ADD COLUMN auto_deploy INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE instances ADD COLUMN auto_deploy_merge_check TEXT",
        "ALTER TABLE instances ADD COLUMN auto_deploy_resumed_after INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE instances ADD COLUMN auto_deploy_state TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
