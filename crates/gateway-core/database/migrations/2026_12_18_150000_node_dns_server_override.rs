use laravel::db::Transaction;

/// A node's private resolver override (`nodes.dns_server_override`): an IPv4 address of the active `dns` role holder,
/// its WireGuard address or its recorded `lan_ip`. Null, the default, gives the node the `dns` holder's WireGuard
/// address.
///
/// Additive only: a Gateway rolled back to the previous release ignores the column.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE nodes ADD COLUMN dns_server_override TEXT")
        .statement()
        .await?;
    Ok(())
}
