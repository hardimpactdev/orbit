use laravel::db::Transaction;

/// The Hub answers at `hub.orbit` ([`crate::vpn_zone::HUB_NAME`]). The zone gives that name to the serving host alone,
/// so a node, a Route or an imported DNS answer that already holds it would silently stop answering. The migration stops
/// and names what claims it instead. The serving host itself may be called `hub`, and an answer that already points at
/// it is no other claim.
///
/// It runs once: later claims meet the same rules as `gateway.orbit` (a reserved Route label, an answer only the serving
/// host gives).
///
/// `github_oauth_states.redirect_uri` is the callback URL a flow started with. Null marks a flow started before this
/// release, at the older name. Additive: an earlier release ignores the column.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let serving = laravel::config().get::<crate::state::Serving>().cloned();
    let (node, address) = serving.map_or_else(Default::default, |serving| {
        (serving.node, serving.address.to_string())
    });
    let hosts = crate::access::HubHosts::configured();
    let mut claims = Vec::new();
    for row in tx
        .query(
            "SELECT 'node', name FROM nodes WHERE lower(name) = 'hub' AND name <> ?1
             UNION ALL
             SELECT 'Route', domain FROM routes WHERE lower(domain) LIKE 'hub.%'
             UNION ALL
             SELECT 'private DNS ' || kind, name FROM private_dns_records
             WHERE lower(rtrim(name, '.')) IN ('hub', 'hub.orbit') AND address <> ?2",
        )
        .bind(node)
        .bind(address)
        .select()
        .await?
    {
        let (kind, name) = (row.try_get::<String>(0)?, row.try_get::<String>(1)?);
        // Only the Hub's own names are taken: `hub.example.com` stays an ordinary Route.
        if kind != "Route" || name.eq_ignore_ascii_case(crate::vpn_zone::HUB_NAME) || hosts.allows(&name)
        {
            claims.push(format!("{kind} {name}"));
        }
    }
    if !claims.is_empty() {
        return Err(laravel::Error::msg(format!(
            "{} now names the Hub's serving host, but {} already claims it; remove it or give it another name before \
             starting this release",
            crate::vpn_zone::HUB_NAME,
            claims.join(", ")
        )));
    }
    tx.query("ALTER TABLE github_oauth_states ADD COLUMN redirect_uri TEXT")
        .statement()
        .await?;
    Ok(())
}
