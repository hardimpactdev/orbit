//! The records `orbit-hub hub-rename` reads and writes: what stands in the way of the Hub's serving node taking another
//! name, the rename itself, and what holds while it can still be undone.
//!
//! `node:update` refuses the serving node (`node.serving_host`): the Hub's own environment names it. This is the one way to
//! rename it, and only while the Hub is stopped. What claims a name ([`name_claims`]) and what a rename has to wait for
//! ([`open_operations`]) are the same for both.
//!
//! From [`begin`] to [`finish`] one row of `hub_rename` reserves the name the node does not have: a rollback needs it
//! back, and the broker may still keep state under it. While the row says so, no Operation that involves the node is
//! admitted. Triggers enforce both ([`SCHEMA`]); the API answers `node.name_reserved` and `hub_rename.in_progress`.
//!
//! The WireGuard hub is out of bounds: a serving node that holds the `vpn` role or is `vpn.hub_node` is not renamed.

use orbit_proto::{HUB_ROLE, LEGACY_HUB_ROLE};

use super::{
    Result,
    nats_user::{self, Phase},
    node_ids, node_settings, sql,
};
use crate::vpn_zone::HUB_NAMES;

/// The code of a refused node name, as the trigger raises it.
pub const NAME_RESERVED: &str = "node.name_reserved";
/// What a refused node name is answered with.
pub const NAME_RESERVED_MESSAGE: &str =
    "This name is reserved while the Hub's own node changes its name.";
/// The code of an Operation that has to wait for the rename, as the trigger raises it.
pub const IN_PROGRESS: &str = "hub_rename.in_progress";

/// The table the `node_ids` migration drops.
pub(crate) const HISTORY: &str = "CREATE TABLE hub_rename_history (
        source TEXT NOT NULL,
        record TEXT NOT NULL,
        PRIMARY KEY (source, record)
    )";

/// The tables and triggers, as the `hub_rename` migration makes them. [`OPERATIONS_TRIGGER`] has since replaced the last.
pub const SCHEMA: [&str; 5] = [
    "CREATE TABLE hub_rename (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        current_name TEXT NOT NULL,
        reserved_name TEXT NOT NULL,
        paused INTEGER NOT NULL CHECK (paused IN (0, 1))
    )",
    // The records a former node of the new name left. Gone since records hold node identities ([`HISTORY`]).
    HISTORY,
    "CREATE TRIGGER nodes_insert_reserved_name BEFORE INSERT ON nodes
     WHEN EXISTS (SELECT 1 FROM hub_rename WHERE lower(reserved_name) = lower(NEW.name))
     BEGIN SELECT RAISE(ABORT, 'node.name_reserved'); END",
    "CREATE TRIGGER nodes_update_reserved_name BEFORE UPDATE OF name ON nodes
     WHEN EXISTS (SELECT 1 FROM hub_rename WHERE lower(reserved_name) = lower(NEW.name))
     BEGIN SELECT RAISE(ABORT, 'node.name_reserved'); END",
    "CREATE TRIGGER operations_insert_hub_rename BEFORE INSERT ON operations
     WHEN NEW.status IN ('queued', 'running') AND EXISTS (
         SELECT 1 FROM hub_rename WHERE paused = 1 AND (
             NEW.node = current_name OR NEW.kind IN ('node.role_relocate', 'gateway.release')
             OR EXISTS (SELECT 1 FROM json_tree(CASE WHEN json_valid(NEW.params) THEN NEW.params ELSE '{}' END)
                        WHERE atom = current_name)))
     BEGIN SELECT RAISE(ABORT, 'hub_rename.in_progress'); END",
];

/// What refused Operations while they held node names. The `hub_release_names` migration puts it in place.
pub(crate) const FORMER_OPERATIONS_TRIGGER: &str =
    "CREATE TRIGGER operations_insert_hub_rename BEFORE INSERT ON operations
     WHEN NEW.status IN ('queued', 'running') AND EXISTS (
         SELECT 1 FROM hub_rename WHERE paused = 1 AND (
             NEW.node = current_name OR NEW.kind IN ('node.role_relocate', 'hub.release')
             OR EXISTS (SELECT 1 FROM json_tree(CASE WHEN json_valid(NEW.params) THEN NEW.params ELSE '{}' END)
                        WHERE atom = current_name)))
     BEGIN SELECT RAISE(ABORT, 'hub_rename.in_progress'); END";

/// Refuses the same Operations as [`open_operations`] finds. The `node_ids` migration puts it in place.
pub(crate) const OPERATIONS_TRIGGER: &str =
    "CREATE TRIGGER operations_insert_hub_rename BEFORE INSERT ON operations
     WHEN NEW.status IN ('queued', 'running') AND EXISTS (
         SELECT 1 FROM hub_rename h LEFT JOIN nodes n ON n.name = h.current_name WHERE h.paused = 1 AND (
             NEW.node = n.id OR NEW.kind IN ('node.role_relocate', 'hub.release')
             OR EXISTS (SELECT 1 FROM json_tree(CASE WHEN json_valid(NEW.params) THEN NEW.params ELSE '{}' END)
                        WHERE atom IN (n.id, n.name))))
     BEGIN SELECT RAISE(ABORT, 'hub_rename.in_progress'); END";

/// The serving node as the rename finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Serving {
    pub agent: bool,
    pub nats_key: Option<String>,
    pub wireguard_ip: Option<String>,
    /// The name the node holds the Hub's role under, when it holds it.
    pub role: Option<String>,
}

/// The serving node `name`, or `None` when there is no such node.
pub async fn serving(name: &str) -> Result<Option<Serving>> {
    sql("SELECT n.agent, n.nats_key, n.wireguard_ip,
                (SELECT r.role FROM node_roles r WHERE r.node = n.id AND r.role IN (?2, ?3)
                 ORDER BY r.status = 'active' DESC LIMIT 1)
         FROM nodes n WHERE n.name = ?1")?
    .bind(name)
    .bind(HUB_ROLE)
    .bind(LEGACY_HUB_ROLE)
    .select_one()
    .await?
    .map(|r| {
        Ok(Serving {
            agent: r.try_get(0)?,
            nats_key: r.try_get(1)?,
            wireguard_ip: r.try_get(2)?,
            role: r.try_get(3)?,
        })
    })
    .transpose()
}

/// The name of the node at the serving address. The address identifies the serving node whatever its name is: the Hub
/// refuses to change it.
pub async fn name_at(address: &str) -> Result<Option<String>> {
    sql("SELECT name FROM nodes WHERE wireguard_ip = ?1")?
        .bind(address)
        .scalar::<String>()
        .await
}

/// Whether `name` is one the Hub's serving node has or takes, whatever node asks for it: `<name>.orbit` answers the Hub alone.
#[must_use]
pub fn is_hub_name(name: &str) -> bool {
    [HUB_ROLE, LEGACY_HUB_ROLE]
        .iter()
        .any(|hub| hub.eq_ignore_ascii_case(name))
}

/// The VPN peers, Routes and private DNS records that already claim the node name `to`: as it is, under the VPN's domain, or
/// as one of the domains in `also`. A private DNS record that answers with `address`, where the node is, is no claim.
pub async fn name_claims(to: &str, also: &[&str], address: Option<&str>) -> Result<Vec<String>> {
    sql("WITH names (name) AS (
             SELECT lower(?1) UNION SELECT lower(?1 || '.' || domain) FROM vpn
             UNION SELECT lower(value) FROM json_each(?2))
         SELECT 'the VPN peer ' || name FROM vpn_peers WHERE lower(name) = lower(?1)
         UNION ALL
         SELECT 'the Route ' || domain FROM routes WHERE lower(domain) IN (SELECT name FROM names)
         UNION ALL
         SELECT 'the private DNS ' || kind || ' ' || name FROM private_dns_records
         WHERE lower(rtrim(name, '.')) IN (SELECT name FROM names) AND address IS NOT ?3")?
    .bind(to)
    .bind(super::json_list(also)?)
    .bind(address)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

/// Everything that already claims the name `to`, or holds the Hub's role beside `from`. The Hub's own private names are
/// no claim where they answer with `address`, the serving host.
pub async fn conflicts(from: &str, to: &str, address: &str) -> Result<Vec<String>> {
    let mut found: Vec<String> =
        sql("SELECT 'node ' || name FROM nodes WHERE lower(name) = lower(?1)")?
            .bind(to)
            .select()
            .await?
            .iter()
            .map(|r| r.try_get(0))
            .collect::<Result<_>>()?;
    found.extend(name_claims(to, &HUB_NAMES, Some(address)).await?);
    let roles: Vec<String> = sql("SELECT 'the ' || role || ' role of node ' || (SELECT name FROM nodes WHERE id = node) FROM node_roles
         WHERE role IN (?2, ?3) AND node IS NOT (SELECT id FROM nodes WHERE name = ?1)
         UNION ALL
         SELECT 'the unfinished rename of the role on node ' || ?1
         WHERE (SELECT COUNT(*) FROM node_roles WHERE role IN (?2, ?3) AND node = (SELECT id FROM nodes WHERE name = ?1)) > 1
         UNION ALL
         SELECT 'the pending removal of node ' || ?1 FROM node_removals WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
    .bind(from)
    .bind(HUB_ROLE)
    .bind(LEGACY_HUB_ROLE)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect::<Result<_>>()?;
    found.extend(roles);
    Ok(found)
}

/// Whether `node` is the WireGuard hub, by its role in any status or by the VPN settings.
pub async fn is_vpn_hub(node: &str) -> Result<bool> {
    Ok(sql(
        "SELECT EXISTS (SELECT 1 FROM node_roles WHERE role = 'vpn' AND node = (SELECT id FROM nodes WHERE name = ?1))
                 OR EXISTS (SELECT 1 FROM vpn WHERE hub_node = (SELECT id FROM nodes WHERE name = ?1))",
    )?
    .bind(node)
    .scalar::<bool>()
    .await?
    .unwrap_or(false))
}

/// The queued and running Operations that would not survive the rename: each one on `node` or naming it in its input,
/// and any that moves a role or releases the Hub.
pub async fn open_operations(node: &str) -> Result<Vec<String>> {
    sql(
        "SELECT kind || ' ' || id FROM operations
         WHERE status IN ('queued', 'running')
           AND (node = (SELECT id FROM nodes WHERE name = ?1) OR kind IN ('node.role_relocate', ?2)
                OR EXISTS (SELECT 1 FROM json_tree(CASE WHEN json_valid(params) THEN params ELSE '{}' END)
                           WHERE atom IN (?1, (SELECT id FROM nodes WHERE name = ?1))))
         ORDER BY created_at, id",
    )?
    .bind(node)
    .bind(crate::operations::kinds::HUB_RELEASE)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

async fn hold(current: &str, reserved: &str, paused: bool) -> Result<()> {
    sql(
        "INSERT INTO hub_rename (id, current_name, reserved_name, paused) VALUES (1, ?1, ?2, ?3)
         ON CONFLICT (id) DO UPDATE SET current_name = excluded.current_name,
             reserved_name = excluded.reserved_name, paused = excluded.paused",
    )?
    .bind(current)
    .bind(reserved)
    .bind(paused)
    .statement()
    .await?;
    Ok(())
}

/// Reserves `to` for the serving node `from`, and admits no more Operations that involve it.
pub async fn begin(from: &str, to: &str) -> Result<()> {
    crate::db::transaction(async |_| {
        if super::get_node(to).await?.is_some() {
            return Err(laravel::Error::msg(format!("node {to} exists")));
        }
        hold(from, to, true).await
    })
    .await
}

/// Admits Operations again. The name stays reserved.
pub async fn resume() -> Result<()> {
    sql("UPDATE hub_rename SET paused = 0")?.statement().await?;
    Ok(())
}

/// The name reserved for the serving node, while its rename is open.
pub async fn reserved() -> Result<Option<String>> {
    sql("SELECT reserved_name FROM hub_rename WHERE id = 1")?
        .scalar::<String>()
        .await
}

/// Whether `name` is reserved for the serving node, as the triggers compare it. Ask before a change with effects that a
/// refusal by the trigger cannot undo.
pub async fn reserves(name: &str) -> Result<bool> {
    Ok(
        sql("SELECT EXISTS (SELECT 1 FROM hub_rename WHERE lower(reserved_name) = lower(?1))")?
            .bind(name)
            .scalar::<bool>()
            .await?
            .unwrap_or(false),
    )
}

/// Ends the reservation: nothing needs the name any more, and the broker keeps nothing under it.
pub async fn finish() -> Result<()> {
    sql("DELETE FROM hub_rename")?.statement().await?;
    Ok(())
}

/// Gives the serving node `from`, at `address`, the name `to`, its Hub role the name `role`, and the Hub its NATS user,
/// in one transaction that keeps the other name reserved and Operations on the node waiting, until its agent is back
/// and [`resume`] admits them.
pub async fn apply(
    from: &str,
    to: &str,
    address: &str,
    role: Option<&str>,
    phase: Phase,
) -> Result<()> {
    crate::db::transaction(async |_| {
        let refuse = |why: String| {
            Err(laravel::Error::msg(format!(
                "node {from} cannot take the name {to}: {why}"
            )))
        };
        match name_at(address).await? {
            Some(name) if name == from => {}
            other => {
                return refuse(format!(
                    "{} is at {address}",
                    other.as_deref().unwrap_or("no node")
                ));
            }
        }
        if super::get_node(to).await?.is_some() {
            return refuse(format!("{to} exists"));
        }
        if is_vpn_hub(from).await? {
            return refuse(format!("{from} is the WireGuard hub"));
        }
        // The reservation gives way to the node it was made for, and turns to the name the node leaves.
        sql("DELETE FROM hub_rename")?.statement().await?;
        node_settings::rename(node_ids::require(from).await?, to).await?;
        // An agent that still knows itself by its node's name takes the new one from `ORBIT_NODE`. One that moved to its
        // identity has no name on NATS, and gets none back (`db::node_wire`).
        sql("UPDATE nodes SET legacy_wire_name = ?1 WHERE name = ?1 AND legacy_wire_name IS NOT NULL")?
            .bind(to)
            .statement()
            .await?;
        hold(to, from, true).await?;
        if let Some(role) = role {
            sql("UPDATE node_roles SET role = ?2 WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND role IN (?3, ?4)")?
                .bind(to)
                .bind(role)
                .bind(HUB_ROLE)
                .bind(LEGACY_HUB_ROLE)
                .statement()
                .await?;
        }
        nats_user::set(phase).await
    })
    .await
}
