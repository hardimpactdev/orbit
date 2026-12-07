//! Allow an in-flight deploy's newly reserved `creating` Project-process copy to carry a name that
//! an existing `active` Project-process copy still holds until the deploy succeeds and applies its
//! renames (`apply_instance_plan`). Own Processes (`project_copy = 0`) and all non-`creating`
//! Processes remain strictly unique per Instance.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("DROP INDEX IF EXISTS processes_instance_name")
        .statement()
        .await?;
    tx.query(
        "CREATE UNIQUE INDEX processes_instance_name ON processes (instance_id, name)
         WHERE instance_id IS NOT NULL AND NOT (status = 'creating' AND project_copy = 1)",
    )
    .statement()
    .await?;
    Ok(())
}
