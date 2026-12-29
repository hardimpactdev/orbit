//! Freed WireGuard addresses that a strict node may still admit (`wireguard_address_waits`).
//!
//! A strict node admits its peers by address, so a freed one goes to another node only when no strict node can take that
//! one for the former. A row waits for one of them: first for a snapshot that leaves the address out ([`numbered`]), then
//! for the node to say that it applied that one or a later one ([`confirmed`]).

use orbit_proto::firewall::Applied;

use super::{Result, sql};

/// Records, in the transaction that takes `address` from its node, every strict node that may still admit it.
/// `former` is that node while it stays: it can take the address back at once.
pub(super) async fn freed(address: &str, former: Option<&str>) -> Result<()> {
    sql(
        "INSERT INTO wireguard_address_waits (address, node, revision, former_node)
         SELECT ?1, id,
                CASE WHEN firewall_sources IS NOT NULL
                          AND NOT EXISTS (SELECT 1 FROM json_each(firewall_sources) WHERE value = ?1)
                     THEN firewall_revision END,
                (SELECT id FROM nodes WHERE name = ?2)
         FROM nodes WHERE firewall_access = 'strict' AND name IS NOT ?2
         ON CONFLICT (address, node) DO UPDATE SET revision = excluded.revision, former_node = excluded.former_node",
    )?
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

/// Takes the snapshot `revision` of `node`, whose source sets hold `sources` (a JSON list): it is the first one without
/// each address that is not among them. One that was built before an address was freed can still name it, and then an
/// earlier one without it counts for nothing.
pub(super) async fn numbered(node: &str, revision: i64, sources: &str) -> Result<()> {
    sql(
        "UPDATE wireguard_address_waits
         SET revision = CASE WHEN EXISTS (SELECT 1 FROM json_each(?3) WHERE value = address) THEN NULL
                             ELSE coalesce(revision, ?2) END
         WHERE node = (SELECT id FROM nodes WHERE name = ?1)",
    )?
    .bind(node)
    .bind(revision)
    .bind(sources)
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
/// snapshot names it although nobody has it. A node that has the address, or had it, may.
pub async fn waiting(address: &str, node: &str) -> Result<Vec<String>> {
    sql(
        "SELECT n.name FROM nodes n LEFT JOIN wireguard_address_waits w ON w.node = n.id AND w.address = ?1
         WHERE n.firewall_access = 'strict' AND w.former_node IS NOT coalesce((SELECT id FROM nodes WHERE name = ?2), '')
           AND (w.address IS NOT NULL OR EXISTS (SELECT 1 FROM json_each(n.firewall_sources) WHERE value = ?1))
           AND NOT EXISTS (SELECT 1 FROM nodes WHERE name = ?2 AND wireguard_ip = ?1)
         ORDER BY n.name",
    )?
    .bind(address)
    .bind(node)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}
