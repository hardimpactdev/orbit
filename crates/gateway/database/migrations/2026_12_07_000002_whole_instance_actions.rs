//! Whole Instance actions: a setup step's `inputs` (the workspace paths whose Git object IDs decide whether a deploy
//! runs it again) and each Operation's phase progress as the agent reports it. Only adds.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE project_setup_steps ADD COLUMN inputs TEXT NOT NULL DEFAULT '[]'")
        .statement()
        .await?;
    tx.query(
        "CREATE TABLE operation_progress (
        operation_id TEXT NOT NULL,
        position     INTEGER NOT NULL,
        phase        TEXT NOT NULL,
        state        TEXT NOT NULL,
        seconds      REAL,
        updated_at   TEXT NOT NULL,
        PRIMARY KEY (operation_id, phase)
    )",
    )
    .statement()
    .await?;
    Ok(())
}
