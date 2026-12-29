use laravel::db::Transaction;

/// What the agents call a node on the replica stages they keep (`db::replicas::labelled`): the name it had when this ran, which
/// is on the stages there are by then, or without a row its identity. A stage outlives the node at its other end, so a label
/// does too, and nothing references `nodes`.
///
/// Additive only: a Hub rolled back to the previous release ignores it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "CREATE TABLE replica_node_labels (node TEXT NOT NULL PRIMARY KEY, label TEXT NOT NULL)",
        "INSERT INTO replica_node_labels (node, label) SELECT id, name FROM node_names",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
