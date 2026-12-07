//! Schedules on Instances, Project schedules, and a Project's dev deploy steps and teardown steps. Commands and specs are
//! secrets: each is an `Encrypted` column. Only adds.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE project_schedules (
        id           TEXT PRIMARY KEY,
        project_id   INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        name         TEXT NOT NULL,
        environments TEXT NOT NULL,
        spec         TEXT NOT NULL,
        created_at   TEXT NOT NULL,
        updated_at   TEXT NOT NULL,
        UNIQUE (project_id, name)
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE schedules (
        id                  TEXT PRIMARY KEY,
        instance_id         INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
        project_schedule_id TEXT REFERENCES project_schedules (id) ON DELETE SET NULL,
        name                TEXT NOT NULL,
        calendar            TEXT NOT NULL,
        command             TEXT NOT NULL,
        timeout_seconds     INTEGER NOT NULL,
        desired_timer_state TEXT NOT NULL,
        status              TEXT NOT NULL,
        failed_step         TEXT,
        error_code          TEXT,
        created_at          TEXT NOT NULL,
        updated_at          TEXT NOT NULL,
        UNIQUE (instance_id, name)
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE project_dev_deploy_steps (
        project_id      INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        position        INTEGER NOT NULL,
        name            TEXT NOT NULL,
        command         TEXT NOT NULL,
        timeout_seconds INTEGER NOT NULL,
        required        INTEGER NOT NULL,
        inputs          TEXT NOT NULL,
        PRIMARY KEY (project_id, name)
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE project_teardown_steps (
        project_id      INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        position        INTEGER NOT NULL,
        name            TEXT NOT NULL,
        command         TEXT NOT NULL,
        timeout_seconds INTEGER NOT NULL,
        PRIMARY KEY (project_id, name)
    )",
    )
    .statement()
    .await?;
    Ok(())
}
