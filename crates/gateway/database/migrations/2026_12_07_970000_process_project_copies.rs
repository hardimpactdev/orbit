//! `processes.project_copy`: whether a Project process made the Process. `project_process_id` becomes `null` when its
//! Project process is deleted, and that alone cannot tell such a copy from a Process made by `process:create`. The
//! flag stays, so the Instance's next deploy removes the copy and keeps its own Processes. Existing copies are the
//! Processes that still name a Project process. Only adds.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE processes ADD COLUMN project_copy INTEGER NOT NULL DEFAULT 0")
        .statement()
        .await?;
    tx.query("UPDATE processes SET project_copy = 1 WHERE project_process_id IS NOT NULL")
        .statement()
        .await?;
    Ok(())
}
