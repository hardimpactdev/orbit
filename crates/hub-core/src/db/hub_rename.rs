//! The records `orbit-hub hub-rename` reads and writes: what stands in the way of the Hub's serving node taking another
//! name, the rename itself, and what holds while it can still be undone.
//!
//! The node's name is a NATS subject and the agent's identity, so `node:update` refuses it for a node whose agent has
//! connected (`node.rename_managed`). This is the one way around that, for the serving node alone and only while the Hub
//! is stopped.
//!
//! From [`begin`] to [`finish`] one row of `hub_rename` reserves the name the node does not have: a rollback needs it
//! back, and the broker may still keep state under it. While the row says so, no Operation that involves the node is
//! admitted. Triggers enforce both ([`SCHEMA`]); the API answers `node.name_reserved` and `hub_rename.in_progress`.
//!
//! The WireGuard hub is out of bounds: a serving node that holds the `vpn` role or is `vpn.hub_node` is not renamed,
//! because both records name their node.

use orbit_proto::{HUB_ROLE, LEGACY_HUB_ROLE};

use super::{
    Result,
    nats_user::{self, Phase},
    node_settings, sql,
};
use crate::vpn_zone::HUB_NAMES;

/// The code of a refused node name, as the trigger raises it.
pub const NAME_RESERVED: &str = "node.name_reserved";
/// What a refused node name is answered with.
pub const NAME_RESERVED_MESSAGE: &str =
    "This name is reserved while the Hub's own node changes its name.";
/// The code of an Operation that has to wait for the rename, as the trigger raises it.
pub const IN_PROGRESS: &str = "hub_rename.in_progress";

/// The tables and triggers, as the `hub_rename` migration makes them. [`OPERATIONS_TRIGGER`] has since replaced the last.
pub const SCHEMA: [&str; 5] = [
    "CREATE TABLE hub_rename (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        current_name TEXT NOT NULL,
        reserved_name TEXT NOT NULL,
        paused INTEGER NOT NULL CHECK (paused IN (0, 1))
    )",
    // The records a former node of the new name left, which a rollback must not take along.
    "CREATE TABLE hub_rename_history (
        source TEXT NOT NULL,
        record TEXT NOT NULL,
        PRIMARY KEY (source, record)
    )",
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

/// Refuses the same Operations as [`open_operations`] finds. The `hub_release_names` migration puts it in place.
pub(crate) const OPERATIONS_TRIGGER: &str =
    "CREATE TRIGGER operations_insert_hub_rename BEFORE INSERT ON operations
     WHEN NEW.status IN ('queued', 'running') AND EXISTS (
         SELECT 1 FROM hub_rename WHERE paused = 1 AND (
             NEW.node = current_name OR NEW.kind IN ('node.role_relocate', 'hub.release')
             OR EXISTS (SELECT 1 FROM json_tree(CASE WHEN json_valid(NEW.params) THEN NEW.params ELSE '{}' END)
                        WHERE atom = current_name)))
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
                (SELECT r.role FROM node_roles r WHERE r.node = n.name AND r.role IN (?2, ?3)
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

/// Everything that already claims the name `to`, or holds the Hub's role beside `from`. The Hub's own private names are
/// no claim where they answer with `address`, the serving host.
pub async fn conflicts(from: &str, to: &str, address: &str) -> Result<Vec<String>> {
    let mut found: Vec<String> = sql("WITH names (name) AS (
             SELECT lower(?2) UNION SELECT lower(?2 || '.' || domain) FROM vpn
             UNION SELECT ?4 UNION SELECT ?5)
         SELECT 'node ' || name FROM nodes WHERE lower(name) = lower(?2)
         UNION ALL
         SELECT 'the VPN peer ' || name FROM vpn_peers WHERE lower(name) = lower(?2)
         UNION ALL
         SELECT 'the Route ' || domain FROM routes WHERE lower(domain) IN (SELECT name FROM names)
         UNION ALL
         SELECT 'the private DNS ' || kind || ' ' || name FROM private_dns_records
         WHERE lower(rtrim(name, '.')) IN (SELECT name FROM names) AND address <> ?3
         UNION ALL
         SELECT 'the ' || role || ' role of node ' || node FROM node_roles
         WHERE role IN (?6, ?7) AND node <> ?1
         UNION ALL
         SELECT 'the unfinished rename of the role on node ' || ?1
         WHERE (SELECT COUNT(*) FROM node_roles WHERE role IN (?6, ?7) AND node = ?1) > 1
         UNION ALL
         SELECT 'the pending removal of node ' || node FROM node_removals WHERE node = ?1")?
    .bind(from)
    .bind(to)
    .bind(address)
    .bind(HUB_NAMES[0])
    .bind(HUB_NAMES[1])
    .bind(HUB_ROLE)
    .bind(LEGACY_HUB_ROLE)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect::<Result<_>>()?;
    if found.is_empty() {
        found = leftovers(to).await?;
    }
    Ok(found)
}

/// The records other than history that name a node `name` nobody has. They would become the serving node's, and could
/// not be told apart again.
pub async fn leftovers(name: &str) -> Result<Vec<String>> {
    Ok(node_settings::tables_naming(name)
        .await?
        .into_iter()
        .map(|table| format!("a record in {table}"))
        .collect())
}

/// Whether `node` is the WireGuard hub, by its role in any status or by the VPN settings.
pub async fn is_vpn_hub(node: &str) -> Result<bool> {
    Ok(sql(
        "SELECT EXISTS (SELECT 1 FROM node_roles WHERE role = 'vpn' AND node = ?1)
                 OR EXISTS (SELECT 1 FROM vpn WHERE hub_node = ?1)",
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
           AND (node = ?1 OR kind IN ('node.role_relocate', ?2)
                OR EXISTS (SELECT 1 FROM json_tree(CASE WHEN json_valid(params) THEN params ELSE '{}' END)
                           WHERE atom = ?1))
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
    crate::db::transaction(async |_| {
        for statement in ["DELETE FROM hub_rename", "DELETE FROM hub_rename_history"] {
            sql(statement)?.statement().await?;
        }
        Ok(())
    })
    .await
}

/// Which way [`apply`] renames the node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    Forth,
    Back,
}

/// Gives the serving node `from`, at `address`, the name `to`, its Hub role the name `role`, and the Hub its NATS user,
/// in one transaction that keeps the other name reserved and Operations on the node waiting, until its agent is back
/// and [`resume`] admits them. [`Way::Back`] leaves the history of a former node of the name
/// `from` under that name.
pub async fn apply(
    way: Way,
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
        let left = leftovers(to).await?;
        if !left.is_empty() {
            return refuse(left.join(", "));
        }
        if way == Way::Forth {
            node_settings::history_of(to, async |source, record| {
                sql("INSERT OR IGNORE INTO hub_rename_history (source, record) VALUES (?1, ?2)")?
                    .bind(source)
                    .bind(record)
                    .statement()
                    .await?;
                Ok(())
            })
            .await?;
        }
        // The reservation gives way to the node it was made for, and turns to the name the node leaves.
        sql("DELETE FROM hub_rename")?.statement().await?;
        node_settings::rename(from, to).await?;
        hold(to, from, true).await?;
        if way == Way::Back {
            node_settings::restore_history(from).await?;
        }
        if let Some(role) = role {
            sql("UPDATE node_roles SET role = ?2 WHERE node = ?1 AND role IN (?3, ?4)")?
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
