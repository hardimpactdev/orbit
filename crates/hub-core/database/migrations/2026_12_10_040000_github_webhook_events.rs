use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    // An explicit Gateway database restore can carry this observation into an older snapshot.
    if tx
        .query("SELECT name FROM pragma_table_info('github_app') WHERE name = 'webhook_events'")
        .select_one()
        .await?
        .is_none()
    {
        tx.query(crate::app::ADD_WEBHOOK_EVENTS).statement().await?;
    }
    Ok(())
}
