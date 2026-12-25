//! The records `orbit-hub hub-rename` reads and writes: what stands in the way of the Hub's serving node taking another
//! name, and the rename itself.
//!
//! The node's name is a NATS subject and the agent's identity, so `node:update` refuses it for a node whose agent has
//! connected (`node.rename_managed`). This is the one way around that, for the serving node alone and only while the Hub
//! is stopped. The WireGuard hub is another matter: whichever node holds the `vpn` role keeps it, with its address and
//! keys. Only when the serving node is that same machine do `node_roles` and `vpn.hub_node` name it by its new name.

use orbit_proto::{HUB_ROLE, LEGACY_HUB_ROLE};

use super::{
    Result,
    nats_user::{self, Phase},
    node_settings, sql,
};
use crate::vpn_zone::HUB_NAMES;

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
        // A record a former node of that name left would become the serving node's, and could not be told apart again.
        found = node_settings::tables_naming(to)
            .await?
            .into_iter()
            .map(|table| format!("a record in {table}"))
            .collect();
    }
    Ok(found)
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
    .bind(crate::operations::kinds::GATEWAY_RELEASE)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

/// Gives the serving node `from` the name `to`, its Hub role the name `role`, and the Hub its NATS user, in one
/// transaction. The same call with the names exchanged undoes it. With one name for both only the user changes.
pub async fn apply(from: &str, to: &str, role: Option<&str>, phase: Phase) -> Result<()> {
    crate::db::transaction(async |_| {
        if from != to {
            if super::get_node(from).await?.is_none() || super::get_node(to).await?.is_some() {
                return Err(laravel::Error::msg(format!(
                    "node {from} cannot take the name {to}: {from} is gone or {to} exists"
                )));
            }
            node_settings::rename(from, to).await?;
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
