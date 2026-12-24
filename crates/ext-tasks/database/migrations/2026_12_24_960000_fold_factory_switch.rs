use laravel::db::Transaction;

/// Tasks owns `auto_merge` and `maintenance` since the `factory` switch is gone. A Gateway whose Factory was off ran
/// neither, whatever its Projects had saved, so they turn off here and start only when someone turns them on again. A
/// Gateway whose Factory was on keeps them. CI places stay as they are: turning Factory off never removed a runner.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "UPDATE factory_project_settings SET auto_merge = 'off', maintenance = 'off'
         WHERE NOT EXISTS (SELECT 1 FROM extension_switches WHERE slug = 'factory')",
        "DELETE FROM extension_switches WHERE slug = 'factory'",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
