use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE task_checks ADD COLUMN objective_results TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(objective_results))")
        .statement()
        .await?;
    Ok(())
}
