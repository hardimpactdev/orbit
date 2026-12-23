use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    // Removing the switch must not activate policies that were dormant while Factory was off.
    tx.query(
        "UPDATE factory_project_settings SET auto_merge = 'off', maintenance = 'off'
         WHERE NOT EXISTS (SELECT 1 FROM extension_switches WHERE slug = 'factory')",
    )
    .statement()
    .await?;
    tx.query("DELETE FROM extension_switches WHERE slug = 'factory'")
        .statement()
        .await?;
    Ok(())
}
