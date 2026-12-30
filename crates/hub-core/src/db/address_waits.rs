//! Freed WireGuard addresses that a strict node may still admit (`wireguard_address_waits`).
//!
//! A strict node admits its peers by address, so a freed one goes to another node only when no strict node can take that
//! one for the former. A row waits for one of them: first for a snapshot that leaves the address out ([`numbered`]), then
//! for the node to say that it applied that one or a later one ([`confirmed`]).
//!
//! A node's last snapshot can name an address that nobody has without a row: it was under way when the address was freed, or
//! an earlier release freed it. Such an address waits too ([`unowned`]).

use orbit_proto::firewall::Applied;

use super::{Result, sql};

/// A node that admits its peers by address, or will once it confirms the strict snapshot of a running switch
/// ([`super::firewall::Switch`]).
macro_rules! strict {
    () => {
        "(firewall_access = 'strict' OR json_extract(firewall_switch, '$.access') = 'strict')"
    };
}

/// Drops every wait of `node`, which no longer admits anybody by address.
pub(super) async fn forget(node: &str) -> Result<()> {
    sql("DELETE FROM wireguard_address_waits WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
        .bind(node)
        .delete()
        .await?;
    Ok(())
}

/// Records, in the transaction that takes `address` from its node, every strict node that may still admit it.
/// `former` is that node while it stays: it can take the address back at once.
pub(super) async fn freed(address: &str, former: Option<&str>) -> Result<()> {
    sql(concat!(
        "INSERT INTO wireguard_address_waits (address, node, revision, former_node)
         SELECT ?1, id,
                CASE WHEN json_extract(firewall_sources, '$.revision') = firewall_revision
                          AND NOT EXISTS (SELECT 1 FROM json_each(firewall_sources, '$.addresses') WHERE value = ?1)
                          AND NOT EXISTS (SELECT 1 FROM json_each(firewall_switch, '$.candidate.sources') WHERE value = ?1)
                     THEN firewall_revision END,
                (SELECT id FROM nodes WHERE name = ?2)
         FROM nodes WHERE ",
        strict!(),
        " AND name IS NOT ?2
         ON CONFLICT (address, node) DO UPDATE SET revision = excluded.revision, former_node = excluded.former_node"
    ))?
    .bind(address)
    .bind(former)
    .statement()
    .await?;
    Ok(())
}

/// Records, in the transaction that gives `node` the address `next`, that its own one is free from now on.
pub(super) async fn moves(node: &str, next: Option<&str>) -> Result<()> {
    let current: Option<String> = sql("SELECT wireguard_ip FROM nodes WHERE name = ?1")?
        .bind(node)
        .scalar::<Option<String>>()
        .await?
        .flatten();
    if let Some(current) = current.filter(|current| Some(current.as_str()) != next) {
        freed(&current, Some(node)).await?;
    }
    if let Some(next) = next {
        sql("DELETE FROM wireguard_address_waits WHERE address = ?1 AND former_node = (SELECT id FROM nodes WHERE name = ?2)")?
            .bind(next)
            .bind(node)
            .delete()
            .await?;
    }
    Ok(())
}

/// Records a wait of the strict `node` for each address that its last snapshot names and nobody has.
pub(super) async fn unowned(node: &str) -> Result<()> {
    sql(
        "INSERT INTO wireguard_address_waits (address, node)
         SELECT named.value, n.id FROM nodes n JOIN json_each(n.firewall_sources, '$.addresses') named
         WHERE n.name = ?1 AND n.firewall_access = 'strict'
           AND NOT EXISTS (SELECT 1 FROM nodes WHERE wireguard_ip = named.value)
         ON CONFLICT (address, node) DO NOTHING",
    )?
    .bind(node)
    .statement()
    .await?;
    Ok(())
}

/// Takes the snapshot that the row of `node` has now: it is the first one without each address that it leaves out. One that
/// was built before an address was freed can still name it, and then an earlier one without it counts for nothing.
pub(super) async fn numbered(node: &str) -> Result<()> {
    unowned(node).await?;
    sql(
        "UPDATE wireguard_address_waits AS w
         SET revision = CASE WHEN EXISTS (SELECT 1 FROM json_each(n.firewall_sources, '$.addresses') WHERE value = w.address)
                             THEN NULL ELSE coalesce(w.revision, n.firewall_revision) END
         FROM nodes n WHERE n.name = ?1 AND w.node = n.id AND n.firewall_sources IS NOT NULL",
    )?
    .bind(node)
    .update()
    .await?;
    Ok(())
}

/// Takes what `node` says it applied: it admits no address any more that this snapshot, or an earlier one, left out. A
/// snapshot this Hub never gave out says nothing.
pub async fn confirmed(node: &str, applied: Applied) -> Result<()> {
    if !super::firewall::issued(node, applied).await? {
        return Ok(());
    }
    let revision = i64::try_from(applied.revision)
        .map_err(|_| laravel::Error::msg("the firewall revision is out of range"))?;
    sql("DELETE FROM wireguard_address_waits WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND revision <= ?2")?
        .bind(node)
        .bind(revision)
        .delete()
        .await?;
    Ok(())
}

/// The strict nodes that may still admit `address`, by name, when it goes to `node`: those that wait, and those whose last
/// snapshot names it. For an address that no other node has. A node that has it, or had it, may.
pub async fn waiting(address: &str, node: &str) -> Result<Vec<String>> {
    sql(concat!(
        "SELECT n.name FROM nodes n LEFT JOIN wireguard_address_waits w ON w.node = n.id AND w.address = ?1
         WHERE ",
        strict!(),
        " AND w.former_node IS NOT coalesce((SELECT id FROM nodes WHERE name = ?2), '')
           AND (w.address IS NOT NULL
                OR EXISTS (SELECT 1 FROM json_each(n.firewall_sources, '$.addresses') WHERE value = ?1)
                OR EXISTS (SELECT 1 FROM json_each(n.firewall_switch, '$.candidate.sources') WHERE value = ?1))
           AND NOT EXISTS (SELECT 1 FROM nodes WHERE name = ?2 AND wireguard_ip = ?1)
         ORDER BY n.name"
    ))?
    .bind(address)
    .bind(node)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

/// Refuses `address` for `node` while a strict node may still admit it as another one's, where no request asked for it.
///
/// # Errors
///
/// The nodes that [wait](waiting).
pub async fn refuse_held(address: &str, node: &str) -> Result<()> {
    let waiting = waiting(address, node).await?;
    if waiting.is_empty() {
        return Ok(());
    }
    Err(laravel::Error::msg(held(address, &waiting)))
}

/// Why nobody gets `address` while the nodes `waiting` may still admit it.
#[must_use]
pub fn held(address: &str, waiting: &[String]) -> String {
    format!(
        "WireGuard address {address} was another node's, and the firewall of {} may still admit it as that one. Wait until each confirms its new firewall, or choose another address.",
        waiting.join(", ")
    )
}
