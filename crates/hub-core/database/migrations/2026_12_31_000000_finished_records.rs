use laravel::db::Transaction;

/// Leads to the Operations and deployments that finished in a span with one result, for the Dashboard and `operation:list`:
/// all of them, or those of one node.
///
/// Additive only: a Hub rolled back to the previous release keeps them up to date and does not need them.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE INDEX operations_finished ON operations (status, finished_at, id)",
        "CREATE INDEX operations_node_finished ON operations (node, status, finished_at, id)",
        "CREATE INDEX deployments_finished ON deployments (status, finished_at, id)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
