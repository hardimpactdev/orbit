use laravel::db::Transaction;

/// The products automatic macOS signing recorded under a former name, each with its present one.
const PRODUCTS: [(&str, &str); 3] = [
    ("agent-station", "conn-server"),
    ("darwin-technician", "darwin-agent"),
    ("commander", "conn"),
];

/// Gives the audit of automatic macOS signing the products' present names. Signing reads it for the newest settled run of
/// each product and for the provenance of the Orbit Agent that signs. Without this it would sign settled commits again,
/// and refuse a signing Mac whose Orbit Agent is older than the recent history of main.
///
/// The recorded replay keys stay: the retained outputs are bound to them. An earlier release that takes over again also
/// finds the commits it signed by those keys.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for (former, present) in PRODUCTS {
        tx.query(
            "UPDATE activities
             SET properties = json_set(properties, '$.product', ?2),
                 target_id = CASE WHEN target_id GLOB ?1 || ':*' THEN ?2 || substr(target_id, length(?1) + 1)
                             ELSE target_id END
             WHERE command = 'hub:auto-signing:reconcile' AND target_type = 'macos_signing'
               AND json_extract(properties, '$.product') = ?1",
        )
        .bind(former)
        .bind(present)
        .statement()
        .await?;
    }
    Ok(())
}
