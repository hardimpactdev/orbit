use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE instance_deploy_steps ADD COLUMN inputs TEXT NOT NULL DEFAULT '[]'")
        .statement()
        .await?;
    Ok(())
}
