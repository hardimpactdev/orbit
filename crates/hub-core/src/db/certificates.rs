//! Publicly trusted certificates of private Routes (`route_certificates`), the DNS zones in which the Hub proves their names
//! (`acme_zones`) and its account with the authority (`acme_accounts`). Tokens, account and keys are encrypted with `APP_KEY`.

use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use laravel::db::Row;
use orbit_proto::pki::PublicCertificate;
use serde::Serialize;
use tokio::sync::watch;
use zeroize::Zeroizing;

use super::{Encrypted, Result, opt_time, sql, time, ts};
use crate::acme::Issued;
use crate::realtime::{self, Record};

// ---- zones ----

/// A public DNS zone that the Hub may write challenge records in.
#[derive(Clone)]
pub struct Zone {
    pub zone: String,
    pub provider: String,
    /// The provider's ID of the zone.
    pub zone_id: String,
    /// A token for this one zone.
    pub token: Encrypted<String>,
    pub updated_at: DateTime<Utc>,
}

impl Zone {
    /// Whether `domain` is the zone's own name or below it.
    pub fn covers(&self, domain: &str) -> bool {
        domain
            .strip_suffix(&self.zone)
            .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('.'))
    }
}

pub async fn zones() -> Result<Vec<Zone>> {
    sql("SELECT zone, provider, zone_id, token, updated_at FROM acme_zones ORDER BY zone")?
        .select()
        .await?
        .iter()
        .map(|r| {
            Ok(Zone {
                zone: r.try_get(0)?,
                provider: r.try_get(1)?,
                zone_id: r.try_get(2)?,
                token: r.try_get(3)?,
                updated_at: time(r, 4)?,
            })
        })
        .collect()
}

/// The closest zone that covers `domain`.
pub async fn zone_of(domain: &str) -> Result<Option<Zone>> {
    let zones = zones().await?.into_iter();
    Ok(zones
        .filter(|zone| zone.covers(domain))
        .max_by_key(|zone| zone.zone.len()))
}

pub async fn put_zone(zone: &Zone) -> Result<()> {
    sql(
        "INSERT INTO acme_zones (zone, provider, zone_id, token, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (zone) DO UPDATE SET provider = excluded.provider, zone_id = excluded.zone_id,
             token = excluded.token, updated_at = excluded.updated_at",
    )?
    .bind(&zone.zone)
    .bind(&zone.provider)
    .bind(&zone.zone_id)
    .bind(&zone.token)
    .bind(ts(zone.updated_at))
    .statement()
    .await?;
    Ok(())
}

/// Forgets the zone and its token. Answers whether it was stored.
pub async fn remove_zone(zone: &str) -> Result<bool> {
    let removed = sql("DELETE FROM acme_zones WHERE zone = ?1")?
        .bind(zone)
        .delete()
        .await?;
    Ok(removed > 0)
}

// ---- account ----

/// The stored credentials of the Hub's account at the authority `directory`, as its client wrote them.
pub async fn account(directory: &str) -> Result<Option<Encrypted<String>>> {
    sql("SELECT credentials FROM acme_accounts WHERE directory = ?1")?
        .bind(directory)
        .select_one()
        .await?
        .map(|r| r.try_get(0))
        .transpose()
}

pub async fn put_account(directory: &str, credentials: &Encrypted<String>) -> Result<()> {
    sql(
        "INSERT INTO acme_accounts (directory, credentials) VALUES (?1, ?2)
         ON CONFLICT (directory) DO NOTHING",
    )?
    .bind(directory)
    .bind(credentials)
    .statement()
    .await?;
    Ok(())
}

// ---- certificates ----

/// What a Route with a public certificate shows of it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Shown {
    pub issuer: &'static str,
    pub not_after: DateTime<Utc>,
    pub renews_at: DateTime<Utc>,
    /// The node that proved it last. None until the first proof, and while it is on its way to another node.
    pub served_by: Option<String>,
    /// Why the last attempt to renew or send it failed.
    pub error_code: Option<String>,
    pub retry_at: Option<DateTime<Utc>>,
}

/// The issuer of public certificates.
pub const LETS_ENCRYPT: &str = "lets_encrypt";

/// The stored certificate of a Route. It stays when the Route goes back to the node's authority, for the next time.
#[derive(Clone)]
pub struct Stored {
    pub route_id: i64,
    /// The one name it is for.
    pub hostname: String,
    /// Whether clients of the Route get it.
    pub enabled: bool,
    pub chain: String,
    pub key: Encrypted<String>,
    pub leaf_sha256: String,
    pub not_before: DateTime<Utc>,
    pub not_after: DateTime<Utc>,
    pub served_by: Option<String>,
    pub error_code: Option<String>,
    pub retry_at: Option<DateTime<Utc>>,
}

/// When a certificate with these dates is due: with a third of its lifetime left, whatever lifetime the authority gives.
pub fn renews_at(not_before: DateTime<Utc>, not_after: DateTime<Utc>) -> DateTime<Utc> {
    not_after - (not_after - not_before) / 3
}

impl Stored {
    pub fn renews_at(&self) -> DateTime<Utc> {
        renews_at(self.not_before, self.not_after)
    }

    /// The certificate and key that the answering node gets.
    pub fn public(&self) -> PublicCertificate {
        PublicCertificate {
            chain: self.chain.clone(),
            key: Zeroizing::new(self.key.as_ref().to_owned()),
        }
    }
}

/// The columns of [`Shown`] in a query that joins `route_certificates` as `rc`, from column `at` on.
pub(super) fn shown(r: &Row, at: usize) -> Result<Option<Shown>> {
    let (Some(not_before), Some(not_after)) = (opt_time(r, at)?, opt_time(r, at + 1)?) else {
        return Ok(None);
    };
    Ok(Some(Shown {
        issuer: LETS_ENCRYPT,
        not_after,
        renews_at: renews_at(not_before, not_after),
        served_by: r.try_get(at + 2)?,
        error_code: r.try_get(at + 3)?,
        retry_at: opt_time(r, at + 4)?,
    }))
}

macro_rules! select_certificates {
    ($tail:literal) => {
        concat!(
            "SELECT c.route_id, c.hostname, c.enabled, c.chain, c.private_key, c.leaf_sha256, c.not_before, c.not_after,
                    (SELECT name FROM nodes WHERE id = c.served_by), c.error_code, c.retry_at
             FROM route_certificates c ",
            $tail
        )
    };
}

fn stored(r: &Row) -> Result<Stored> {
    Ok(Stored {
        route_id: r.try_get(0)?,
        hostname: r.try_get(1)?,
        enabled: r.try_get::<i64>(2)? != 0,
        chain: r.try_get(3)?,
        key: r.try_get(4)?,
        leaf_sha256: r.try_get(5)?,
        not_before: time(r, 6)?,
        not_after: time(r, 7)?,
        served_by: r.try_get(8)?,
        error_code: r.try_get(9)?,
        retry_at: opt_time(r, 10)?,
    })
}

pub async fn get(route_id: i64) -> Result<Option<Stored>> {
    sql(select_certificates!("WHERE c.route_id = ?1"))?
        .bind(route_id)
        .select_one()
        .await?
        .as_ref()
        .map(stored)
        .transpose()
}

/// The certificates that clients of active Routes get.
pub async fn enabled() -> Result<Vec<Stored>> {
    sql(select_certificates!(
        "JOIN routes r ON r.id = c.route_id WHERE c.enabled = 1 AND r.status = 'active' ORDER BY c.route_id"
    ))?
    .select()
    .await?
    .iter()
    .map(stored)
    .collect()
}

/// The Routes of [`enabled`] and the nodes that serve them.
pub async fn owners() -> Result<Vec<(i64, String)>> {
    sql(
        "SELECT r.id, n.name FROM route_certificates c JOIN routes r ON r.id = c.route_id JOIN nodes n ON n.id = r.node
         WHERE c.enabled = 1 AND r.status = 'active' ORDER BY r.id",
    )?
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

/// Counts changes of what the timer that renews certificates goes by.
static CHANGES: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::Sender::new(0));

/// A receiver that changes whenever a certificate, or the node that answers for its Route, may have changed.
pub fn changes() -> watch::Receiver<u64> {
    CHANGES.subscribe()
}

/// Has the timer look again. Call it once what changed is committed.
pub fn changed() {
    CHANGES.send_modify(|n| *n = n.wrapping_add(1));
}

/// Has the timer look again once this is dropped. A Cluster change holds it until its outcome is stored: another node can answer
/// clients then, also after a failed or cancelled one.
pub struct Follow;

impl Drop for Follow {
    fn drop(&mut self) {
        changed();
    }
}

/// Stores a newly `issued` certificate beside the switch, which stays as it is.
pub async fn store(route_id: i64, hostname: &str, issued: &Issued) -> Result<()> {
    let key = super::encrypt(issued.key.as_str().to_owned()).await?;
    sql(
        "INSERT INTO route_certificates (route_id, hostname, chain, private_key, leaf_sha256, not_before, not_after)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7 WHERE EXISTS (SELECT 1 FROM routes WHERE id = ?1)
         ON CONFLICT (route_id) DO UPDATE SET hostname = excluded.hostname, chain = excluded.chain,
             private_key = excluded.private_key, leaf_sha256 = excluded.leaf_sha256,
             not_before = excluded.not_before, not_after = excluded.not_after, served_by = NULL",
    )?
    .bind(route_id)
    .bind(hostname)
    .bind(&issued.chain)
    .bind(&key)
    .bind(&issued.leaf_sha256)
    .bind(ts(issued.not_before))
    .bind(ts(issued.not_after))
    .statement()
    .await?;
    Ok(())
}

/// Puts `before` back in place of a certificate that its node did not take.
pub async fn restore(before: &Stored) -> Result<()> {
    sql(
        "UPDATE route_certificates SET hostname = ?2, enabled = ?3, chain = ?4, private_key = ?5, leaf_sha256 = ?6,
             not_before = ?7, not_after = ?8, served_by = (SELECT id FROM nodes WHERE name = ?9)
         WHERE route_id = ?1",
    )?
    .bind(before.route_id)
    .bind(&before.hostname)
    .bind(i64::from(before.enabled))
    .bind(&before.chain)
    .bind(&before.key)
    .bind(&before.leaf_sha256)
    .bind(ts(before.not_before))
    .bind(ts(before.not_after))
    .bind(&before.served_by)
    .update()
    .await?;
    touch(before.route_id).await
}

/// Turns the certificate on or off for the Route's clients. Nobody proved it then.
pub async fn enable(route_id: i64, enabled: bool) -> Result<()> {
    sql(
        "UPDATE route_certificates SET enabled = ?2, served_by = NULL, error_code = NULL, retry_at = NULL
         WHERE route_id = ?1",
    )?
    .bind(route_id)
    .bind(i64::from(enabled))
    .update()
    .await?;
    touch(route_id).await
}

/// Records that `node` proved the certificate `leaf_sha256`.
pub async fn served(route_id: i64, node: &str, leaf_sha256: &str) -> Result<()> {
    sql(
        "UPDATE route_certificates SET served_by = (SELECT id FROM nodes WHERE name = ?2), error_code = NULL, retry_at = NULL
         WHERE route_id = ?1 AND leaf_sha256 = ?3",
    )?
    .bind(route_id)
    .bind(node)
    .bind(leaf_sha256)
    .update()
    .await?;
    touch(route_id).await
}

/// Records why an attempt failed and when the next one is due.
pub async fn failed(route_id: i64, code: &str, retry_at: DateTime<Utc>) -> Result<()> {
    sql("UPDATE route_certificates SET error_code = ?2, retry_at = ?3 WHERE route_id = ?1")?
        .bind(route_id)
        .bind(code)
        .bind(ts(retry_at))
        .update()
        .await?;
    touch(route_id).await
}

/// Tells clients of the record events that the Route shows something else.
async fn touch(route_id: i64) -> Result<()> {
    sql("UPDATE routes SET updated_at = ?2 WHERE id = ?1")?
        .bind(route_id)
        .bind(ts(Utc::now()))
        .update()
        .await?;
    realtime::updated(Record::Route(route_id)).await
}
