use laravel::db::Transaction;

/// An interactive Linux task's recorded placement on its reservation: the Linux node its copy runs on and the source
/// default's Instance ID. Null on every other reservation, which clones the Project's current default on its node.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE task_instances ADD COLUMN destination_node TEXT",
        "ALTER TABLE task_instances ADD COLUMN source_instance_id INTEGER",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
