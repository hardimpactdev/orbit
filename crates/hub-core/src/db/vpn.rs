//! The vpn records: the hub settings (one row), each node's WireGuard address, the hub peers that are no node yet,
//! imported private DNS answers and the Cluster Router answers.

use std::net::Ipv4Addr;

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::{Result, opt_time, sql, ts};
use crate::vpn_zone::{ClusterAnswer, DirectAnswer, Imported};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Settings {
    /// The hub's address with the VPN prefix, such as `10.44.0.1/24`.
    pub address: String,
    pub listen_port: u16,
    /// `host:port` peers reach the hub at; null: the hub node's host with the port.
    pub endpoint: Option<String>,
    /// The VPN domain: nodes answer as `<node>.<domain>`.
    pub domain: String,
    /// The vpn node.
    pub hub_node: Option<String>,
    /// Split DNS domains the old Hub gave its peers.
    pub imported_domains: Vec<String>,
    /// SHA-256 of the zone the hub saved last.
    pub zone_digest: Option<String>,
    pub applied_input: Option<String>,
    pub peer_policy: Option<String>,
    pub converged_at: Option<DateTime<Utc>>,
}

pub async fn settings() -> Result<Option<Settings>> {
    sql("SELECT address, listen_port, endpoint, domain, COALESCE((SELECT name FROM node_names WHERE id = hub_node), hub_node), imported_domains, zone_digest, converged_at, applied_input, peer_policy
         FROM vpn WHERE id = 1")?
        .select_one()
        .await?
        .map(|r| {
            let port = u16::try_from(r.try_get::<i64>(1)?)
                .map_err(|_| laravel::Error::msg("invalid stored VPN port"))?;
            Ok(Settings {
                address: r.try_get(0)?,
                listen_port: port,
                endpoint: r.try_get(2)?,
                domain: r.try_get(3)?,
                hub_node: r.try_get(4)?,
                imported_domains: super::json(&r, 5)?,
                zone_digest: r.try_get(6)?,
                converged_at: opt_time(&r, 7)?,
                applied_input: r.try_get(8)?,
                peer_policy: r.try_get(9)?,
            })
        })
        .transpose()
}

pub async fn set_settings(settings: &Settings, now: DateTime<Utc>) -> Result<()> {
    // Cluster members admit each other on this port.
    if self::settings()
        .await?
        .is_none_or(|current| current.listen_port != settings.listen_port)
    {
        super::firewall::lan_changed(super::firewall::Lan::All).await?;
    }
    sql("INSERT INTO vpn (id, address, listen_port, endpoint, domain, hub_node, imported_domains, updated_at)
         VALUES (1, ?1, ?2, ?3, ?4, COALESCE((SELECT id FROM nodes WHERE name = ?5), ?5), ?6, ?7)
         ON CONFLICT (id) DO UPDATE SET address = excluded.address, listen_port = excluded.listen_port,
             endpoint = excluded.endpoint, domain = excluded.domain, hub_node = excluded.hub_node,
             imported_domains = excluded.imported_domains, updated_at = excluded.updated_at")?
        .bind(&settings.address)
        .bind(i64::from(settings.listen_port))
        .bind(&settings.endpoint)
        .bind(&settings.domain)
        .bind(&settings.hub_node)
        .bind(serde_json::to_string(&settings.imported_domains).expect("strings serialize"))
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

pub async fn active_hub() -> Result<Option<String>> {
    sql("SELECT (SELECT name FROM nodes WHERE id = node) FROM node_roles WHERE role = 'vpn' AND status = 'active' ORDER BY (SELECT name FROM nodes WHERE id = node) LIMIT 1")?
        .scalar::<String>()
        .await
}

/// The node that serves private DNS: the only `active` holder of the singleton `dns` role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsOwner {
    pub node: String,
    pub wireguard_ip: Option<Ipv4Addr>,
    pub lan_ip: Option<Ipv4Addr>,
}

impl DnsOwner {
    /// Whether `address` is one this owner serves private DNS at: its WireGuard address or its recorded `lan_ip`.
    pub fn serves(&self, address: Ipv4Addr) -> bool {
        self.wireguard_ip == Some(address) || self.lan_ip == Some(address)
    }
}

/// Why no single node serves private DNS. Neither falls back to the VPN hub's address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DnsOwnerError {
    /// No node holds an `active` `dns` role.
    Missing,
    /// More than one node holds an `active` `dns` role.
    Ambiguous(Vec<String>),
}

impl DnsOwnerError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Missing => "dns.owner_missing",
            Self::Ambiguous(_) => "dns.owner_ambiguous",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Missing => "No node holds an active dns role.".into(),
            Self::Ambiguous(nodes) => format!(
                "More than one node holds an active dns role: {}.",
                nodes.join(", ")
            ),
        }
    }
}

/// The active `dns` role holder, from [`super::node_settings::role_holders`]. Zero or several active holders are refused.
pub async fn active_dns_owner() -> Result<std::result::Result<DnsOwner, DnsOwnerError>> {
    let active: Vec<String> = super::node_settings::role_holders("dns")
        .await?
        .into_iter()
        .filter(|(_, status)| status == "active")
        .map(|(node, _)| node)
        .collect();
    let node = match <[String; 1]>::try_from(active) {
        Ok([node]) => node,
        Err(active) if active.is_empty() => return Ok(Err(DnsOwnerError::Missing)),
        Err(active) => return Ok(Err(DnsOwnerError::Ambiguous(active))),
    };
    let Some(row) = sql("SELECT wireguard_ip, lan_ip FROM nodes WHERE name = ?1")?
        .bind(&node)
        .select_one()
        .await?
    else {
        return Ok(Err(DnsOwnerError::Missing));
    };
    let ip = |i: usize| -> Result<Option<Ipv4Addr>> {
        Ok(row
            .try_get::<Option<String>>(i)?
            .and_then(|raw| raw.parse().ok()))
    };
    Ok(Ok(DnsOwner {
        wireguard_ip: ip(0)?,
        lan_ip: ip(1)?,
        node,
    }))
}

/// How many nodes hold `vpn` `active`. A hub relocation keeps it at one or fewer at every commit.
pub async fn active_hubs() -> Result<i64> {
    Ok(
        sql("SELECT COUNT(*) FROM node_roles WHERE role = 'vpn' AND status = 'active'")?
            .scalar::<i64>()
            .await?
            .unwrap_or(0),
    )
}

/// Forgets what the hub, the `dns` holder and the peers last applied, so the next push sends the hub input, the zone
/// and the peer policy again. The zone digest and the first explicit converge stay.
pub async fn reset_convergence() -> Result<()> {
    sql(
        "UPDATE vpn SET applied_input = NULL, peer_policy = NULL, dns_applied = NULL WHERE id = 1",
    )?
    .statement()
    .await?;
    Ok(())
}

/// Records what the hub answered to `vpn.converge`.
pub async fn set_converged(digest: &str, input: &str, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE vpn SET zone_digest = ?1, applied_input = ?2, converged_at = ?3 WHERE id = 1")?
        .bind(digest)
        .bind(input)
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

/// Records what the hub answered to a `vpn.converge` that carried no zone: the private DNS is published on its own.
pub async fn set_hub_converged(input: &str, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE vpn SET applied_input = ?1, converged_at = ?2 WHERE id = 1")?
        .bind(input)
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

/// The key of what the `dns` holder last applied through `dns.converge`: destination, listen addresses, zone and
/// agent release.
pub async fn dns_applied() -> Result<Option<String>> {
    Ok(sql("SELECT dns_applied FROM vpn WHERE id = 1")?
        .scalar::<Option<String>>()
        .await?
        .flatten())
}

/// Forgets what the hub or, with `zone`, the `dns` holder applied last, before another order goes out. Until its answer is in nobody
/// knows which of the two it holds: a lost answer is no refusal.
pub async fn forget_applied(zone: bool) -> Result<()> {
    let statement = if zone {
        "UPDATE vpn SET dns_applied = NULL WHERE id = 1"
    } else {
        "UPDATE vpn SET applied_input = NULL WHERE id = 1"
    };
    sql(statement)?.statement().await?;
    Ok(())
}

/// Records what the `dns` holder answered to `dns.converge`: the applied key and the zone digest it saved.
pub async fn set_dns_applied(key: &str, digest: &str) -> Result<()> {
    sql("UPDATE vpn SET dns_applied = ?1, zone_digest = ?2 WHERE id = 1")?
        .bind(key)
        .bind(digest)
        .statement()
        .await?;
    Ok(())
}

pub async fn set_peer_policy(digest: &str) -> Result<()> {
    sql("UPDATE vpn SET peer_policy = ?1 WHERE id = 1")?
        .bind(digest)
        .statement()
        .await?;
    Ok(())
}

pub async fn clear_peer_policy() -> Result<()> {
    sql("UPDATE vpn SET peer_policy = NULL WHERE id = 1")?
        .statement()
        .await?;
    Ok(())
}

pub async fn set_wireguard_ip(node: &str, address: Option<Ipv4Addr>) -> Result<()> {
    let address = address.map(|a| a.to_string());
    super::transaction(async |_| {
        super::address_waits::moves(node, address.as_deref()).await?;
        sql("UPDATE nodes SET wireguard_ip = ?2 WHERE name = ?1")?
            .bind(node)
            .bind(&address)
            .statement()
            .await?;
        super::firewall::lan_changed(super::firewall::Lan::Peers).await
    })
    .await
}

/// The node that has this WireGuard address, if any.
pub async fn node_by_wireguard_ip(address: Ipv4Addr) -> Result<Option<String>> {
    sql("SELECT name FROM nodes WHERE wireguard_ip = ?1")?
        .bind(address.to_string())
        .scalar::<String>()
        .await
}

/// A hub peer that is no node.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Peer {
    pub name: String,
    pub address: Ipv4Addr,
    pub public_key: String,
}

pub async fn peers() -> Result<Vec<Peer>> {
    sql("SELECT name, address, public_key FROM vpn_peers ORDER BY name")?
        .select()
        .await?
        .iter()
        .map(read_peer)
        .collect()
}

fn read_peer(r: &laravel::db::Row) -> Result<Peer> {
    Ok(Peer {
        name: r.try_get(0)?,
        address: r
            .try_get::<String>(1)?
            .parse()
            .map_err(|_| laravel::Error::msg("stored peer address"))?,
        public_key: r.try_get(2)?,
    })
}

pub async fn peer_at(address: &str) -> Result<Option<String>> {
    sql("SELECT name FROM vpn_peers WHERE address = ?1")?
        .bind(address)
        .scalar::<String>()
        .await
}

pub async fn peer(name: &str) -> Result<Option<Peer>> {
    sql("SELECT name, address, public_key FROM vpn_peers WHERE name = ?1")?
        .bind(name)
        .select_one()
        .await?
        .as_ref()
        .map(read_peer)
        .transpose()
}

/// The hub peer that holds this key, if any.
pub async fn peer_by_key(key: &str) -> Result<Option<String>> {
    sql("SELECT name FROM vpn_peers WHERE public_key = ?1")?
        .bind(key)
        .scalar::<String>()
        .await
}

pub async fn insert_peer(p: &Peer, now: DateTime<Utc>) -> Result<()> {
    sql("INSERT INTO vpn_peers (name, address, public_key, created_at) VALUES (?1, ?2, ?3, ?4)")?
        .bind(&p.name)
        .bind(p.address.to_string())
        .bind(&p.public_key)
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

/// Deletes imported private DNS overrides belonging to a node that is being removed.
pub async fn delete_node_overrides(node: &str) -> Result<()> {
    sql(
        "DELETE FROM private_dns_records WHERE requester = (SELECT id FROM nodes WHERE name = ?1)",
    )?
    .bind(node)
    .statement()
    .await?;
    Ok(())
}

/// Deletes a peer. The answers imported for it are its Node's from then on, when it has registered as one.
pub async fn delete_peer(name: &str) -> Result<()> {
    sql("UPDATE private_dns_records SET requester = n.id FROM nodes n WHERE requester = ?1 AND n.name = ?1")?
        .bind(name)
        .statement()
        .await?;
    sql("DELETE FROM vpn_peers WHERE name = ?1")?
        .bind(name)
        .statement()
        .await?;
    Ok(())
}

pub async fn imported() -> Result<Vec<Imported>> {
    sql("SELECT kind, name, address, COALESCE((SELECT n.name FROM nodes n WHERE n.id = requester), requester)
         FROM private_dns_records ORDER BY id")?
        .select()
        .await?
        .iter()
        .map(|r| {
            Ok(Imported {
                kind: r.try_get(0)?,
                name: r.try_get(1)?,
                address: r
                    .try_get::<String>(2)?
                    .parse()
                    .map_err(|_| laravel::Error::msg("stored DNS address"))?,
                requester: r.try_get(3)?,
            })
        })
        .collect()
}

/// A confirmed native Route takes ownership of its captured DNS answer.
pub async fn retire_route_answer(domain: &str) -> Result<()> {
    let (kind, name) = domain
        .strip_prefix("*.")
        .map_or(("record", domain), |name| ("suffix", name));
    sql("DELETE FROM private_dns_records WHERE name = ?1 AND kind = ?2")?
        .bind(name)
        .bind(kind)
        .statement()
        .await?;
    Ok(())
}

/// A role that served an answer takes ownership of that name's imported global entry.
pub(super) async fn retire_role_answer(node: &str, kind: &str, name: &str) -> Result<()> {
    sql(
        "DELETE FROM private_dns_records WHERE name = ?1 AND kind = ?2 AND requester = ''
         AND EXISTS (SELECT 1 FROM nodes WHERE name = ?3 AND wireguard_ip IS NOT NULL)",
    )?
    .bind(crate::vpn_zone::normalize(name))
    .bind(kind)
    .bind(node)
    .statement()
    .await?;
    Ok(())
}

pub async fn cluster_answers() -> Result<Vec<ClusterAnswer>> {
    sql(
        "SELECT cluster_id, tld, names, router_address FROM vpn_cluster_answers
         ORDER BY cluster_id",
    )?
    .select()
    .await?
    .iter()
    .map(|r| {
        let ip = |s: String| {
            s.parse::<Ipv4Addr>()
                .map_err(|_| laravel::Error::msg("stored Router address"))
        };
        Ok(ClusterAnswer {
            cluster_id: r.try_get(0)?,
            tld: r.try_get(1)?,
            names: super::json(r, 2)?,
            router_address: ip(r.try_get(3)?)?,
        })
    })
    .collect()
}

// Both answer tables require lan_members on insert. Leave legacy values untouched on update.
pub async fn set_cluster_answer(a: &ClusterAnswer, now: DateTime<Utc>) -> Result<()> {
    sql("INSERT INTO vpn_cluster_answers (cluster_id, tld, names, router_address, lan_members, updated_at)
         VALUES (?1, ?2, ?3, ?4, '[]', ?5)
         ON CONFLICT (cluster_id) DO UPDATE SET tld = excluded.tld, names = excluded.names,
             router_address = excluded.router_address, updated_at = excluded.updated_at")?
    .bind(a.cluster_id)
    .bind(&a.tld)
    .bind(serde_json::to_string(&a.names).expect("strings serialize"))
    .bind(a.router_address.to_string())
    .bind(ts(now))
    .statement()
    .await?;
    Ok(())
}

/// Deletes a Cluster's answers. Returns false when it had none.
pub async fn delete_cluster_answer(cluster_id: i64) -> Result<bool> {
    Ok(
        sql("DELETE FROM vpn_cluster_answers WHERE cluster_id = ?1")?
            .bind(cluster_id)
            .delete()
            .await?
            > 0,
    )
}

pub async fn direct_answers() -> Result<Vec<DirectAnswer>> {
    sql("SELECT cluster_id, names FROM vpn_cluster_direct_answers ORDER BY cluster_id")?
        .select()
        .await?
        .iter()
        .map(|r| {
            Ok(DirectAnswer {
                cluster_id: r.try_get(0)?,
                names: super::json(r, 1)?,
            })
        })
        .collect()
}

pub async fn set_direct_answer(a: &DirectAnswer, now: DateTime<Utc>) -> Result<()> {
    sql("INSERT INTO vpn_cluster_direct_answers (cluster_id, names, lan_members, updated_at)
         VALUES (?1, ?2, '[]', ?3)
         ON CONFLICT (cluster_id) DO UPDATE SET names = excluded.names, updated_at = excluded.updated_at")?
    .bind(a.cluster_id)
    .bind(serde_json::to_string(&a.names).expect("direct names serialize"))
    .bind(ts(now))
    .statement()
    .await?;
    Ok(())
}

/// Deletes a Cluster's proved direct answers. Returns false when it had none.
pub async fn delete_direct_answer(cluster_id: i64) -> Result<bool> {
    Ok(
        sql("DELETE FROM vpn_cluster_direct_answers WHERE cluster_id = ?1")?
            .bind(cluster_id)
            .delete()
            .await?
            > 0,
    )
}

/// A Route that currently serves private DNS.
pub struct PrivateRoute {
    pub domain: String,
    pub node: String,
    /// The fleet's Mailpit, whose exact name wins over every wildcard ([`crate::vpn_zone::Facts::managed`]).
    pub fleet_mailpit: bool,
}

pub async fn private_routes() -> Result<Vec<PrivateRoute>> {
    sql("SELECT domain, (SELECT name FROM nodes WHERE id = node), fleet_mailpit FROM routes WHERE status = 'active' AND publication = 'private' ORDER BY id")?
        .select()
        .await?
        .iter()
        .map(|r| Ok(PrivateRoute { domain: r.try_get(0)?, node: r.try_get(1)?, fleet_mailpit: r.try_get::<i64>(2)? != 0 }))
        .collect()
}

pub async fn removing_nodes() -> Result<std::collections::BTreeSet<String>> {
    sql("SELECT (SELECT name FROM nodes WHERE id = node) FROM node_removals")?
        .select()
        .await?
        .iter()
        .map(|r| r.try_get(0))
        .collect()
}
