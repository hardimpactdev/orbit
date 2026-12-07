//! Clusters, their member nodes, the Orbit root CA, and the node certificates the Gateway signed with it.

use chrono::{DateTime, Utc};
use laravel::db::AnyRow;
use serde::Serialize;

use super::{Encrypted, Result, sql, time, ts};

/// Cluster states.
pub mod state {
    pub const INACTIVE: &str = "inactive";
    pub const ACTIVE: &str = "active";
}

/// A Cluster as the Gateway stores it, with its member nodes by name.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Cluster {
    pub id: i64,
    pub name: String,
    /// The development TLD, one lowercase DNS label.
    pub tld: Option<String>,
    /// `inactive` or `active`.
    pub state: String,
    /// The Router node.
    pub router: Option<String>,
    /// `pending` (being set), `active`, `retiring` (being cleared) or `failed`.
    pub router_status: Option<String>,
    /// A replaced Router whose withdrawal has not finished.
    pub retiring_router: Option<String>,
    /// `host:port` of the old Orbit's Caddy, which `*.old.<tld>` forwards to.
    pub old_orbit_upstream: Option<String>,
    /// The change an earlier Operation left unfinished: `activate`, `deactivate`, `node_add:<node>`,
    /// `node_remove:<node>` or `update`.
    pub transition: Option<String>,
    pub nodes: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Cluster {
    pub fn is_active(&self) -> bool {
        self.state == state::ACTIVE
    }

    /// The Router that serves: set and not failed or being set.
    pub fn serving_router(&self) -> Option<&str> {
        self.router
            .as_deref()
            .filter(|_| self.router_status.as_deref() == Some("active"))
    }
}

const COLUMNS: &str = "id, name, tld, state, router, router_status, retiring_router, old_orbit_upstream, transition, created_at, updated_at";

async fn row(r: &AnyRow) -> Result<Cluster> {
    let id: i64 = r.try_get(0)?;
    Ok(Cluster {
        id,
        name: r.try_get(1)?,
        tld: r.try_get(2)?,
        state: r.try_get(3)?,
        router: r.try_get(4)?,
        router_status: r.try_get(5)?,
        retiring_router: r.try_get(6)?,
        old_orbit_upstream: r.try_get(7)?,
        transition: r.try_get(8)?,
        created_at: time(r, 9)?,
        updated_at: time(r, 10)?,
        nodes: members(id).await?,
    })
}

/// Every Cluster, by name.
pub async fn list() -> Result<Vec<Cluster>> {
    let rows = laravel::db::default_connection()?
        .query(laravel::db::sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM clusters ORDER BY name, id"
        )))
        .select()
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        out.push(row(r).await?);
    }
    Ok(out)
}

pub async fn get(id: i64) -> Result<Option<Cluster>> {
    let r = laravel::db::default_connection()?
        .query(laravel::db::sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM clusters WHERE id = ?1"
        )))
        .bind(id)
        .select_one()
        .await?;
    match r {
        Some(r) => Ok(Some(row(&r).await?)),
        None => Ok(None),
    }
}

/// The member nodes of a Cluster, by name.
pub async fn members(id: i64) -> Result<Vec<String>> {
    sql("SELECT node FROM cluster_nodes WHERE cluster_id = ?1 ORDER BY node")?
        .bind(id)
        .select()
        .await?
        .iter()
        .map(|r| r.try_get(0))
        .collect()
}

/// The Cluster a node belongs to.
pub async fn cluster_of(node: &str) -> Result<Option<i64>> {
    sql("SELECT cluster_id FROM cluster_nodes WHERE node = ?1")?
        .bind(node)
        .scalar::<i64>()
        .await
}

/// Whether another Cluster than `except` has this name.
pub async fn name_taken(name: &str, except: Option<i64>) -> Result<bool> {
    Ok(
        sql("SELECT 1 FROM clusters WHERE name = ?1 AND (?2 IS NULL OR id != ?2)")?
            .bind(name)
            .bind(except)
            .scalar::<i64>()
            .await?
            .is_some(),
    )
}

/// Whether another Cluster than `except` has this TLD.
pub async fn tld_taken(tld: &str, except: Option<i64>) -> Result<bool> {
    Ok(
        sql("SELECT 1 FROM clusters WHERE tld = ?1 AND (?2 IS NULL OR id != ?2)")?
            .bind(tld)
            .bind(except)
            .scalar::<i64>()
            .await?
            .is_some(),
    )
}

/// What a create or an update records.
#[derive(Debug, Clone, PartialEq)]
pub struct Fields {
    pub name: String,
    pub tld: Option<String>,
    pub old_orbit_upstream: Option<String>,
}

/// Records a new inactive Cluster.
pub async fn insert(f: &Fields, now: DateTime<Utc>) -> Result<i64> {
    sql(
        "INSERT INTO clusters (name, tld, old_orbit_upstream, state, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'inactive', ?4, ?4) RETURNING id",
    )?
    .bind(&f.name)
    .bind(&f.tld)
    .bind(&f.old_orbit_upstream)
    .bind(ts(now))
    .insert_returning_id()
    .await?
    .ok_or_else(|| laravel::Error::msg("insert cluster returned no id"))
}

pub async fn update(id: i64, f: &Fields, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE clusters SET name = ?2, tld = ?3, old_orbit_upstream = ?4, updated_at = ?5 WHERE id = ?1")?
        .bind(id)
        .bind(&f.name)
        .bind(&f.tld)
        .bind(&f.old_orbit_upstream)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

pub async fn delete(id: i64) -> Result<()> {
    sql("DELETE FROM clusters WHERE id = ?1")?
        .bind(id)
        .update()
        .await?;
    Ok(())
}

pub async fn add_member(id: i64, node: &str, now: DateTime<Utc>) -> Result<()> {
    sql("INSERT INTO cluster_nodes (node, cluster_id, created_at) VALUES (?1, ?2, ?3) ON CONFLICT (node) DO NOTHING")?
        .bind(node)
        .bind(id)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

pub async fn remove_member(id: i64, node: &str) -> Result<()> {
    sql("DELETE FROM cluster_nodes WHERE cluster_id = ?1 AND node = ?2")?
        .bind(id)
        .bind(node)
        .update()
        .await?;
    Ok(())
}

pub async fn set_state(id: i64, state: &str, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE clusters SET state = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(state)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

pub async fn set_router(
    id: i64,
    router: Option<&str>,
    status: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE clusters SET router = ?2, router_status = ?3, updated_at = ?4 WHERE id = ?1")?
        .bind(id)
        .bind(router)
        .bind(status)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

pub async fn set_retiring_router(id: i64, node: Option<&str>) -> Result<()> {
    sql("UPDATE clusters SET retiring_router = ?2 WHERE id = ?1")?
        .bind(id)
        .bind(node)
        .update()
        .await?;
    Ok(())
}

pub async fn set_transition(id: i64, transition: Option<&str>) -> Result<()> {
    sql("UPDATE clusters SET transition = ?2 WHERE id = ?1")?
        .bind(id)
        .bind(transition)
        .update()
        .await?;
    Ok(())
}

/// The kind of a cluster Operation that still runs for this Cluster.
pub async fn running_operation(id: i64) -> Result<Option<String>> {
    sql(
        "SELECT kind FROM operations WHERE status = 'running' AND kind LIKE 'cluster.%'
         AND json_extract(params, '$.cluster_id') = ?1 LIMIT 1",
    )?
    .bind(id)
    .scalar::<String>()
    .await
}

// ---- node addresses ----

pub async fn set_lan_ip(node: &str, ip: Option<&str>) -> Result<()> {
    sql("UPDATE nodes SET lan_ip = ?2 WHERE name = ?1")?
        .bind(node)
        .bind(ip)
        .statement()
        .await?;
    Ok(())
}

pub async fn set_wireguard_ip(node: &str, ip: Option<&str>) -> Result<()> {
    sql("UPDATE nodes SET wireguard_ip = ?2 WHERE name = ?1")?
        .bind(node)
        .bind(ip)
        .statement()
        .await?;
    Ok(())
}

/// The node, other than `except`, that holds this LAN address among `among` (a Cluster's members), or among the
/// nodes outside every Cluster when `among` is None.
pub async fn lan_ip_holder(ip: &str, except: &str, among: Option<i64>) -> Result<Option<String>> {
    sql("SELECT n.name FROM nodes n LEFT JOIN cluster_nodes c ON c.node = n.name
         WHERE n.lan_ip = ?1 AND n.name != ?2 AND ((?3 IS NULL AND c.cluster_id IS NULL) OR c.cluster_id = ?3)
         LIMIT 1")?
    .bind(ip)
    .bind(except)
    .bind(among)
    .scalar::<String>()
    .await
}

/// The node, other than `except`, that holds this WireGuard address.
pub async fn wireguard_ip_holder(ip: &str, except: &str) -> Result<Option<String>> {
    sql("SELECT name FROM nodes WHERE wireguard_ip = ?1 AND name != ?2")?
        .bind(ip)
        .bind(except)
        .scalar::<String>()
        .await
}

/// A node's addresses: its LAN and WireGuard addresses and its public WireGuard key.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Addresses {
    pub lan_ip: Option<String>,
    pub wireguard_ip: Option<String>,
    pub wireguard_public_key: Option<String>,
}

pub async fn addresses(node: &str) -> Result<Addresses> {
    let r = sql("SELECT lan_ip, wireguard_ip, wireguard_public_key FROM nodes WHERE name = ?1")?
        .bind(node)
        .select_one()
        .await?;
    match r {
        Some(r) => Ok(Addresses {
            lan_ip: r.try_get(0)?,
            wireguard_ip: r.try_get(1)?,
            wireguard_public_key: r.try_get(2)?,
        }),
        None => Ok(Addresses::default()),
    }
}

/// What private DNS needs to know of a node.
#[derive(Debug, Clone, PartialEq)]
pub struct DnsNode {
    pub name: String,
    pub lan_ip: Option<String>,
    pub wireguard_ip: Option<String>,
    pub wireguard_public_key: Option<String>,
    /// Roles that are active.
    pub roles: Vec<String>,
}

/// Every node with its addresses and active roles, by name.
pub async fn dns_nodes() -> Result<Vec<DnsNode>> {
    let rows = sql(
        "SELECT n.name, n.lan_ip, n.wireguard_ip, n.wireguard_public_key,
                coalesce((SELECT group_concat(r.role, ',') FROM node_roles r WHERE r.node = n.name AND r.status = 'active'), '')
         FROM nodes n ORDER BY n.name",
    )?
    .select()
    .await?;
    rows.iter()
        .map(|r| {
            let roles: String = r.try_get(4)?;
            Ok(DnsNode {
                name: r.try_get(0)?,
                lan_ip: r.try_get(1)?,
                wireguard_ip: r.try_get(2)?,
                wireguard_public_key: r.try_get(3)?,
                roles: roles
                    .split(',')
                    .filter(|r| !r.is_empty())
                    .map(str::to_owned)
                    .collect(),
            })
        })
        .collect()
}

/// A private Route that serves: its domain and its node.
#[derive(Debug, Clone, PartialEq)]
pub struct PrivateRoute {
    pub id: i64,
    pub domain: String,
    pub node: String,
}

/// Every private Route that is not being removed and did not fail, by domain.
pub async fn private_routes() -> Result<Vec<PrivateRoute>> {
    sql("SELECT id, domain, node FROM routes
         WHERE publication = 'private' AND status IN ('pending', 'active') ORDER BY domain")?
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(PrivateRoute {
            id: r.try_get(0)?,
            domain: r.try_get(1)?,
            node: r.try_get(2)?,
        })
    })
    .collect()
}

// ---- the Orbit root CA ----

/// The stored root certificate and its encrypted key.
pub async fn authority() -> Result<Option<(String, Encrypted<String>)>> {
    sql("SELECT certificate, private_key FROM certificate_authority WHERE id = 1")?
        .select_one()
        .await?
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
        .transpose()
}

pub async fn authority_sha256() -> Result<Option<String>> {
    sql("SELECT sha256 FROM certificate_authority WHERE id = 1")?
        .scalar::<String>()
        .await
}

pub async fn set_authority(
    certificate: &str,
    key: &Encrypted<String>,
    sha256: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("INSERT INTO certificate_authority (id, certificate, private_key, sha256, created_at) VALUES (1, ?1, ?2, ?3, ?4)
         ON CONFLICT (id) DO UPDATE SET certificate = ?1, private_key = ?2, sha256 = ?3, created_at = ?4")?
    .bind(certificate)
    .bind(key)
    .bind(sha256)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

// ---- node certificates ----

/// The certificate the Gateway signed for `node` and `domain`, when it is still valid after `until`.
pub async fn certificate(node: &str, domain: &str, until: DateTime<Utc>) -> Result<Option<String>> {
    sql("SELECT certificate FROM node_certificates WHERE node = ?1 AND domain = ?2 AND not_after > ?3")?
        .bind(node)
        .bind(domain)
        .bind(ts(until))
        .scalar::<String>()
        .await
}

pub async fn store_certificate(
    node: &str,
    domain: &str,
    certificate: &str,
    not_after: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("INSERT INTO node_certificates (node, domain, certificate, not_after, created_at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (node, domain) DO UPDATE SET certificate = ?3, not_after = ?4, created_at = ?5")?
    .bind(node)
    .bind(domain)
    .bind(certificate)
    .bind(ts(not_after))
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Forgets the certificate signed for one domain of a node, whose key the node deleted.
pub async fn forget_certificate(node: &str, domain: &str) -> Result<()> {
    sql("DELETE FROM node_certificates WHERE node = ?1 AND domain = ?2")?
        .bind(node)
        .bind(domain)
        .update()
        .await?;
    Ok(())
}

/// Forgets every certificate signed for a node, so the next publication asks it for new requests.
pub async fn forget_certificates(node: &str) -> Result<()> {
    sql("DELETE FROM node_certificates WHERE node = ?1")?
        .bind(node)
        .update()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use chrono::TimeDelta;
    use laravel::Application;

    #[laravel::test(app = crate::app::testing)]
    async fn clusters_keep_members_and_certificates_expire(_app: Application) {
        let now = Utc::now();
        db::insert_node("a", "h", &[], now).await.unwrap();
        db::insert_node("b", "h", &[], now).await.unwrap();
        let f = Fields {
            name: "lab".into(),
            tld: Some("test".into()),
            old_orbit_upstream: None,
        };
        let id = insert(&f, now).await.unwrap();
        assert!(name_taken("lab", None).await.unwrap());
        assert!(!name_taken("lab", Some(id)).await.unwrap());
        assert!(tld_taken("test", None).await.unwrap());
        add_member(id, "b", now).await.unwrap();
        add_member(id, "a", now).await.unwrap();
        let c = get(id).await.unwrap().unwrap();
        assert_eq!(c.nodes, ["a", "b"]);
        assert_eq!(c.state, state::INACTIVE);
        assert_eq!(cluster_of("a").await.unwrap(), Some(id));
        // A removed node leaves its Cluster.
        db::delete_node("a").await.unwrap();
        assert_eq!(members(id).await.unwrap(), ["b"]);

        store_certificate("b", "shop.test", "PEM", now + TimeDelta::days(10), now)
            .await
            .unwrap();
        assert!(certificate("b", "shop.test", now).await.unwrap().is_some());
        assert!(
            certificate("b", "shop.test", now + TimeDelta::days(11))
                .await
                .unwrap()
                .is_none()
        );
        store_certificate("b", "*.old.test", "PEM", now + TimeDelta::days(10), now)
            .await
            .unwrap();
        forget_certificate("b", "shop.test").await.unwrap();
        assert!(certificate("b", "shop.test", now).await.unwrap().is_none());
        assert!(certificate("b", "*.old.test", now).await.unwrap().is_some());
        forget_certificates("b").await.unwrap();
        assert!(certificate("b", "shop.test", now).await.unwrap().is_none());
    }
}
