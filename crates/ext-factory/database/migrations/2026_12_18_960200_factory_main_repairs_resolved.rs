use laravel::db::Transaction;

/// The base commit where a finished repair's check was first seen green again. Until then, repairs of the check count
/// toward the cap on repair tasks opened in a row for a base branch that stays red.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE factory_main_repairs ADD COLUMN resolved_base_sha TEXT")
        .statement()
        .await?;
    Ok(())
}
