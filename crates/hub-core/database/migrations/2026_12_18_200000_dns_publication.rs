use laravel::db::Transaction;

/// What the `dns` role holder last applied through `dns.converge` (`vpn.dns_applied`): a digest of the destination node,
/// its listen addresses, the canonical zone and the agent release, kept apart from the hub's `applied_input` so DNS and
/// WireGuard publish on their own.
///
/// The schema's VPN setup applies the same idempotent change, so a `vpn` table it creates later gets it too. Additive
/// only: a Gateway rolled back to the previous release ignores the column.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    crate::app::schema_migration::ensure_dns_applied(tx).await
}
