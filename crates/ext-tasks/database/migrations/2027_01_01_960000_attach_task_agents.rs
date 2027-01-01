use laravel::db::Transaction;

/// Which agent turn an owner hears about from Conn itself (`crate::deliveries`). Additive.
///
/// - `task_delivery_states.attached_run` is the last agent run that the owner's Conn Server confirmed as a subagent of
///   the owner thread. Null after it refused one, after a change of owner and before this migration, so the Hub wakes.
/// - `task_deliveries.ended_run` is the run whose end the event reports. Null for an event that is no turn's end, as for
///   every event from before this migration.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE task_delivery_states ADD COLUMN attached_run TEXT",
        "ALTER TABLE task_deliveries ADD COLUMN ended_run TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
