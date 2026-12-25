use laravel::db::Transaction;

/// What `orbit-hub hub-rename` holds while the Hub's serving node moves to another name (`db::hub_rename`): the name it
/// does not have at the moment, so that no other node takes it, and whether Operations on it wait. Triggers keep both,
/// whichever way a node or an Operation is recorded.
///
/// Additive only: without a row nothing changes, and a Hub rolled back to the previous release leaves it so.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in crate::db::hub_rename::SCHEMA {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
