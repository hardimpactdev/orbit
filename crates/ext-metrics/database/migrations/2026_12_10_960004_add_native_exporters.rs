use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE metrics_exporters_next (
            node TEXT NOT NULL PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
            deployment TEXT NOT NULL,
            address TEXT NOT NULL,
            enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
            mode TEXT NOT NULL DEFAULT 'docker' CHECK (mode IN ('host', 'docker', 'external')),
            port INTEGER NOT NULL DEFAULT 19100 CHECK (port BETWEEN 1 AND 65535),
            docker_available INTEGER NOT NULL DEFAULT 0 CHECK (docker_available IN (0, 1)),
            caddy_metrics_port INTEGER CHECK (caddy_metrics_port BETWEEN 1 AND 65535)
        )",
    )
    .statement()
    .await?;
    tx.query(
        "INSERT INTO metrics_exporters_next (node, deployment, address, enabled, mode, port)
         SELECT node, deployment, address, enabled, mode, port FROM metrics_exporters",
    )
    .statement()
    .await?;
    tx.query("DROP TABLE metrics_exporters").statement().await?;
    tx.query("ALTER TABLE metrics_exporters_next RENAME TO metrics_exporters")
        .statement()
        .await?;
    Ok(())
}
