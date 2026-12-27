use laravel::db::Transaction;

use crate::{access::HubHosts, release_assets::AssetOrigin};

/// What an earlier release does not find any more, each with the statement that puts it back and keeps every row:
///
/// - the slot an Orbit Agent reports for a native macOS Scale Set assignment is `agent_slot`;
/// - the latest fleet rollout holds the Hub commit as `hub_sha`.
///
/// A Hub that a release starts runs this once the updater has verified it, and puts both back when it then does not
/// start (`hub_release::candidate`). A later release refuses to go back to one without this migration.
pub const RENAMES: [(&str, &str); 2] = [
    (
        "ALTER TABLE ci_scaleset_macos_assignments RENAME COLUMN technician_slot TO agent_slot",
        "ALTER TABLE ci_scaleset_macos_assignments RENAME COLUMN agent_slot TO technician_slot",
    ),
    (
        "UPDATE hub_fleet_rollout
         SET latest = json_remove(json_set(latest, '$.hub_sha', latest ->> '$.gateway_sha'), '$.gateway_sha')
         WHERE json_type(latest, '$.gateway_sha') IS NOT NULL",
        "UPDATE hub_fleet_rollout
         SET latest = json_remove(json_set(latest, '$.gateway_sha', latest ->> '$.hub_sha'), '$.hub_sha')
         WHERE json_type(latest, '$.hub_sha') IS NOT NULL",
    ),
];

const FORMER_PATH: &str = "/api/v1/gateway/agent-assets/";
const PATH: &str = "/api/v1/hub/agent-assets/";

/// Applies [`RENAMES`] and gives two values their present names, which earlier releases read as well: the target type of
/// release activities, and the path of this Hub's own downloads in Agent pins.
pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for (rename, _) in RENAMES {
        tx.query(rename).statement().await?;
    }
    tx.query(
        "UPDATE activities SET target_type = 'hub_release' WHERE target_type = 'gateway_release'",
    )
    .statement()
    .await?;
    move_own_pins(
        tx,
        "SELECT id, release ->> '$.url' FROM tools
         WHERE manager IN ('agent', 'orbit') AND package = 'orbit-agent' AND release ->> '$.url' IS NOT NULL",
        "UPDATE tools SET release = json_set(release, '$.url', ?2) WHERE id = ?1",
    )
    .await?;
    // The start adds this column after the migrations, so a database from before it has nothing to move there.
    let confirmed = tx
        .query("SELECT 1 FROM pragma_table_info('tools') WHERE name = 'confirmed_intent'")
        .scalar::<i64>()
        .await?;
    if confirmed.is_some() {
        move_own_pins(
            tx,
            "SELECT id, confirmed_intent ->> '$.release.url' FROM tools
             WHERE manager IN ('agent', 'orbit') AND package = 'orbit-agent'
               AND confirmed_intent ->> '$.release.url' IS NOT NULL",
            "UPDATE tools SET confirmed_intent = json_set(confirmed_intent, '$.release.url', ?2) WHERE id = ?1",
        )
        .await?;
    }
    Ok(())
}

/// Moves the Agent pins among `urls` that name a download of this Hub. Any other URL is the operator's and stays.
async fn move_own_pins(
    tx: &mut Transaction<'_>,
    urls: &'static str,
    save: &'static str,
) -> laravel::Result<()> {
    for row in tx.query(urls).select().await? {
        let (id, url) = (row.try_get::<i64>(0)?, row.try_get::<String>(1)?);
        // The first match is the URL's path when the result is one of this Hub's own pins, which is checked whole.
        let moved = url.replacen(FORMER_PATH, PATH, 1);
        if moved != url && origin_of(&moved).is_some_and(|origin| origin.owns_pin(&moved)) {
            tx.query(save).bind(id).bind(moved).statement().await?;
        }
    }
    Ok(())
}

/// This Hub's release origin. Without a configured one it is the HTTPS origin of `url`, when that names this Hub: a pin
/// stays the Hub's own while the setting is missing, and nothing moves it later.
fn origin_of(url: &str) -> Option<AssetOrigin> {
    AssetOrigin::configured().or_else(|| {
        let url = reqwest::Url::parse(url).ok()?;
        let name = url.domain()?;
        HubHosts::configured()
            .allows(name)
            .then(|| AssetOrigin::parse(&format!("https://{name}")).ok())?
    })
}
