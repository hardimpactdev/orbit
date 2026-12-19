use laravel::db::Transaction;

/// The base commit where a finished repair's check was first seen green again. Until then, repairs of the check count
/// toward the cap on repair tasks opened in a row for a base branch that stays red.
///
/// Legacy and read-only: Tasks copied these rows into `task_main_repairs.resolved_base_sha` at the switchover and owns them since. Nothing writes
/// here; the columns and tables stay for a rollback until a later migration drops them.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE factory_main_repairs ADD COLUMN resolved_base_sha TEXT")
        .statement()
        .await?;
    Ok(())
}
