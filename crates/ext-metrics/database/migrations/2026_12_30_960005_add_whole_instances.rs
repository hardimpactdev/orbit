use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    // The address at which Prometheus keeps the node's Instances as a whole. None until the node's exporter is asked for.
    tx.query("ALTER TABLE metrics_exporters ADD COLUMN whole_instances TEXT")
        .statement()
        .await?;
    // Whether cAdvisor runs as a unit of the node, which has Instances and no Docker.
    tx.query(
        "ALTER TABLE metrics_exporters ADD COLUMN cadvisor_unit INTEGER NOT NULL DEFAULT 0
         CHECK (cadvisor_unit IN (0, 1))",
    )
    .statement()
    .await?;
    Ok(())
}
