use laravel::db::AnyTransaction;

pub(super) async fn connection(
    tx: &mut AnyTransaction<'_>,
    event: &str,
    connection: i64,
) -> laravel::Result<()> {
    if crate::broadcast_stage::enabled() {
        let sql = if event == "database.deleted" {
            "INSERT INTO rust_broadcast_outbox(event, channel, snapshot)
             SELECT ?, 'orbit', json_array(id,slug) FROM database_connections WHERE id=?"
        } else {
            "INSERT INTO rust_broadcast_outbox(event, channel, snapshot)
             SELECT ?, 'orbit', json_array(c.id,c.slug,c.driver,c.node_id,c.host,c.port,c.\"database\",c.path,
                 c.username,json(iif(c.password IS NULL,'false','true')),s.slug,c.owner_instance_id,c.test_database,
                 CASE WHEN s.private_endpoints_managed AND s.status='active' THEN n.lan_ip END,
                 c.locale,c.test_processes,s.port,json_extract(p.runtime_config,'$.ports'))
             FROM database_connections c LEFT JOIN database_servers s ON s.id=c.database_server_id
             LEFT JOIN nodes n ON n.id=s.node_id LEFT JOIN processes p ON p.id=s.process_id WHERE c.id=?"
        };
        tx.query(sql)
            .bind(event)
            .bind(connection)
            .statement()
            .await?;
    } else if std::env::var_os("ORBIT_RUST_ENGINE_SOCKET").is_some_and(|path| !path.is_empty()) {
        tx.query(
            "INSERT INTO rust_firewall_notices(type, fleet, notice)
             SELECT ?, 1, json_object('id',id,'slug',slug) FROM database_connections WHERE id=?",
        )
        .bind(event)
        .bind(connection)
        .statement()
        .await?;
    }
    Ok(())
}
