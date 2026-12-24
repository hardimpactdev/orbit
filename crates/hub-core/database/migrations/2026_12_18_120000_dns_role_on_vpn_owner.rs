use laravel::db::Transaction;

/// The singleton `dns` role runs next to the `vpn` hub. A fleet enrolled before `dns` existed serves private DNS from
/// its `vpn` owner, so that node adopts `dns` as `active`: only when exactly one node holds an `active` `vpn` role and
/// no node holds `dns` in any status. Any other fleet is left as it is, and no `pending` row is ever written.
pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "INSERT INTO node_roles (node, role, status, created_at)
         SELECT node, 'dns', 'active', created_at FROM node_roles
         WHERE role = 'vpn' AND status = 'active'
           AND (SELECT COUNT(*) FROM node_roles WHERE role = 'vpn' AND status = 'active') = 1
           AND NOT EXISTS (SELECT 1 FROM node_roles WHERE role = 'dns')",
    )
    .statement()
    .await?;
    Ok(())
}
