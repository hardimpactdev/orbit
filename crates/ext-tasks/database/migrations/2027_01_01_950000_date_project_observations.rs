use laravel::db::Transaction;

/// The revision of each advisory feed that an observation was last confirmed with, as a JSON object by ecosystem. `NULL` after
/// a failed observation, and for one from before this migration: no maintenance starts from it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE task_project_observations ADD COLUMN evidence TEXT")
        .statement()
        .await?;
    Ok(())
}
