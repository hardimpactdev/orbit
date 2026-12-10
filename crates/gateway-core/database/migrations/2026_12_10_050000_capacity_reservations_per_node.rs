use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE capacity_reservations_new (
            operation_id TEXT NOT NULL,
            node TEXT NOT NULL,
            instance_id INTEGER NOT NULL,
            ram INTEGER NOT NULL,
            pool INTEGER NOT NULL,
            created_at TEXT NOT NULL,
            PRIMARY KEY (operation_id, node)
        )",
    )
    .statement()
    .await?;
    tx.query(
        "INSERT INTO capacity_reservations_new (operation_id, node, instance_id, ram, pool, created_at)
         SELECT operation_id, node, instance_id, ram, pool, created_at
         FROM capacity_reservations",
    )
    .statement()
    .await?;
    tx.query("DROP TABLE capacity_reservations")
        .statement()
        .await?;
    tx.query("ALTER TABLE capacity_reservations_new RENAME TO capacity_reservations")
        .statement()
        .await?;
    tx.query("CREATE INDEX capacity_reservations_node ON capacity_reservations (node)")
        .statement()
        .await?;
    Ok(())
}
