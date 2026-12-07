//! The vpn records: the hub settings (one row), each node's WireGuard address, the hub peers that are no node yet,
//! imported private DNS answers and the Cluster Router answers.

use std::net::Ipv4Addr;

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::{Result, opt_time, sql, ts};
use crate::vpn::zone::{ClusterAnswer, Imported};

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
    /// Split DNS domains the old Gateway gave its peers.
    pub imported_domains: Vec<String>,
    /// SHA-256 of the zone the hub saved last.
    pub zone_digest: Option<String>,
    pub converged_at: Option<DateTime<Utc>>,
}

pub async fn settings() -> Result<Settings> {
    let r = sql("SELECT address, listen_port, endpoint, domain, hub_node, imported_domains, zone_digest, converged_at
                 FROM vpn WHERE id = 1")?
    .select_one()
    .await?
    .ok_or_else(|| laravel::Error::msg("the vpn row is missing"))?;
    Ok(Settings {
        address: r.try_get(0)?,
        listen_port: u16::try_from(r.try_get::<i64>(1)?).unwrap_or_default(),
        endpoint: r.try_get(2)?,
        domain: r.try_get(3)?,
        hub_node: r.try_get(4)?,
        imported_domains: super::json(&r, 5)?,
        zone_digest: r.try_get(6)?,
        converged_at: opt_time(&r, 7)?,
    })
}

/// Writes the settings a caller may change.
pub async fn set_settings(
    address: &str,
    listen_port: u16,
    endpoint: Option<&str>,
    domain: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE vpn SET address = ?1, listen_port = ?2, endpoint = ?3, domain = ?4, updated_at = ?5 WHERE id = 1")?
        .bind(address)
        .bind(i64::from(listen_port))
        .bind(endpoint)
        .bind(domain)
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

pub async fn set_hub_node(node: Option<&str>, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE vpn SET hub_node = ?1, updated_at = ?2 WHERE id = 1")?
        .bind(node)
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

pub async fn set_imported_domains(domains: &[String]) -> Result<()> {
    sql("UPDATE vpn SET imported_domains = ?1 WHERE id = 1")?
        .bind(serde_json::to_string(domains).expect("strings serialize"))
        .statement()
        .await?;
    Ok(())
}

/// Records what the hub answered to `vpn.converge`.
pub async fn set_converged(digest: Option<&str>, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE vpn SET zone_digest = ?1, converged_at = ?2 WHERE id = 1")?
        .bind(digest)
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

pub async fn set_wireguard_ip(node: &str, address: Option<Ipv4Addr>) -> Result<()> {
    sql("UPDATE nodes SET wireguard_ip = ?2 WHERE name = ?1")?
        .bind(node)
        .bind(address.map(|a| a.to_string()))
        .statement()
        .await?;
    Ok(())
}

/// The node that has this WireGuard address, if any.
pub async fn node_by_wireguard_ip(address: Ipv4Addr) -> Result<Option<String>> {
    sql("SELECT name FROM nodes WHERE wireguard_ip = ?1")?
        .bind(address.to_string())
        .scalar::<String>()
        .await
}

/// Every address a node or hub peer has.
pub async fn used_addresses() -> Result<Vec<Ipv4Addr>> {
    let rows = sql(
        "SELECT wireguard_ip FROM nodes WHERE wireguard_ip IS NOT NULL
                    UNION SELECT address FROM vpn_peers",
    )?
    .select()
    .await?;
    Ok(rows
        .iter()
        .filter_map(|r| r.try_get::<String>(0).ok()?.parse().ok())
        .collect())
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
        .map(|r| {
            Ok(Peer {
                name: r.try_get(0)?,
                address: r
                    .try_get::<String>(1)?
                    .parse()
                    .map_err(|_| laravel::Error::msg("stored peer address"))?,
                public_key: r.try_get(2)?,
            })
        })
        .collect()
}

pub async fn peer(name: &str) -> Result<Option<Peer>> {
    Ok(peers().await?.into_iter().find(|p| p.name == name))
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

pub async fn delete_peer(name: &str) -> Result<()> {
    sql("DELETE FROM vpn_peers WHERE name = ?1")?
        .bind(name)
        .statement()
        .await?;
    Ok(())
}

pub async fn delete_peers() -> Result<()> {
    sql("DELETE FROM vpn_peers")?.statement().await?;
    Ok(())
}

pub async fn imported() -> Result<Vec<Imported>> {
    sql("SELECT kind, name, address, requester FROM private_dns_records ORDER BY id")?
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

/// Replaces every imported answer.
pub async fn replace_imported(records: &[Imported]) -> Result<()> {
    sql("DELETE FROM private_dns_records")?.statement().await?;
    for i in records {
        sql("INSERT INTO private_dns_records (kind, name, address, requester) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (kind, name, requester) DO UPDATE SET address = excluded.address")?
        .bind(&i.kind)
        .bind(&i.name)
        .bind(i.address.to_string())
        .bind(&i.requester)
        .statement()
        .await?;
    }
    Ok(())
}

pub async fn cluster_answers() -> Result<Vec<ClusterAnswer>> {
    sql("SELECT cluster_id, tld, names, router_address, router_lan, lan_members FROM vpn_cluster_answers
         ORDER BY cluster_id")?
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
            router_lan: r.try_get::<Option<String>>(4)?.map(ip).transpose()?,
            lan_members: super::json(r, 5)?,
        })
    })
    .collect()
}

#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "crate::vpn::cluster_dns_switch, which the cluster family calls"
    )
)]
pub async fn set_cluster_answer(a: &ClusterAnswer, now: DateTime<Utc>) -> Result<()> {
    sql("INSERT INTO vpn_cluster_answers (cluster_id, tld, names, router_address, router_lan, lan_members, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (cluster_id) DO UPDATE SET tld = excluded.tld, names = excluded.names,
             router_address = excluded.router_address, router_lan = excluded.router_lan,
             lan_members = excluded.lan_members, updated_at = excluded.updated_at")?
    .bind(a.cluster_id)
    .bind(&a.tld)
    .bind(serde_json::to_string(&a.names).expect("strings serialize"))
    .bind(a.router_address.to_string())
    .bind(a.router_lan.map(|l| l.to_string()))
    .bind(serde_json::to_string(&a.lan_members).expect("strings serialize"))
    .bind(ts(now))
    .statement()
    .await?;
    Ok(())
}

/// Deletes a Cluster's answers. Returns false when it had none.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "crate::vpn::cluster_dns_switch, which the cluster family calls"
    )
)]
pub async fn delete_cluster_answer(cluster_id: i64) -> Result<bool> {
    Ok(
        sql("DELETE FROM vpn_cluster_answers WHERE cluster_id = ?1")?
            .bind(cluster_id)
            .delete()
            .await?
            > 0,
    )
}

/// The domains of the Routes nodes serve (pending or active) with their node, and whether each is private.
pub async fn served_routes() -> Result<Vec<(String, String, bool)>> {
    sql("SELECT domain, node, publication FROM routes WHERE status IN ('pending', 'active') ORDER BY id")?
        .select()
        .await?
        .iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?, r.try_get::<String>(2)? == "private")))
        .collect()
}

/// A node other than `except` that holds `role` in any status.
pub async fn role_holder(role: &str, except: &str) -> Result<Option<String>> {
    sql("SELECT node FROM node_roles WHERE role = ?1 AND node <> ?2 ORDER BY node LIMIT 1")?
        .bind(role)
        .bind(except)
        .scalar::<String>()
        .await
}
