//! Publicly trusted certificates of private Routes: what was issued (`issued_certificates`), who issues what clients get and which
//! node proved that (`route_certificates`), the DNS zones in which the Hub proves their names (`acme_zones`) and its account with
//! the authority (`acme_accounts`). Tokens, account and keys are encrypted with `APP_KEY`.
//!
//! A Route's row says what its clients are to get. `served_by` is the node that proved exactly that, and none from every change of
//! the row until the next proof. So whatever ends an attempt, a row without it is work left to do, for a return to the node's own
//! authority as well. An issued certificate stays until a later one is proved.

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

/// What a Route shows of its public certificate, or of the way back from one until that is proved.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Shown {
    /// [`LETS_ENCRYPT`], or [`ORBIT`] while no node proved yet that clients get its own certificate again.
    pub issuer: &'static str,
    /// The dates of the public certificate. None with [`ORBIT`].
    pub not_after: Option<DateTime<Utc>>,
    pub renews_at: Option<DateTime<Utc>>,
    /// The node that proved to clients what this says. None until it did.
    pub served_by: Option<String>,
    /// Why the last attempt to renew, send or prove it failed.
    pub error_code: Option<String>,
    pub retry_at: Option<DateTime<Utc>>,
}

/// The issuer of public certificates.
pub const LETS_ENCRYPT: &str = "lets_encrypt";

/// The issuer of every other private certificate: the node's own authority.
pub const ORBIT: &str = "orbit";

/// A certificate as the authority issued it for a Route.
#[derive(Clone)]
pub struct Certificate {
    pub leaf_sha256: String,
    /// The one name it is for.
    pub hostname: String,
    pub chain: String,
    pub key: Encrypted<String>,
    pub not_before: DateTime<Utc>,
    pub not_after: DateTime<Utc>,
}

/// When a certificate with these dates is due: with a third of its lifetime left, whatever lifetime the authority gives.
pub fn renews_at(not_before: DateTime<Utc>, not_after: DateTime<Utc>) -> DateTime<Utc> {
    not_after - (not_after - not_before) / 3
}

impl Certificate {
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

/// The record of a Route that has, or had, a public certificate.
#[derive(Clone)]
pub struct Stored {
    pub route_id: i64,
    /// Whether clients are to get [`Self::certificate`]. Otherwise they are to get one of the node's own.
    pub enabled: bool,
    pub certificate: Certificate,
    /// The node that proved to clients what this record says.
    pub served_by: Option<String>,
    pub retry_at: Option<DateTime<Utc>>,
}

/// The columns of [`Shown`] in a query that joins `route_certificates` as `rc` and its certificate as `ci`, from column `at` on.
pub(super) fn shown(r: &Row, at: usize) -> Result<Option<Shown>> {
    let Some(enabled) = r.try_get::<Option<i64>>(at)? else {
        return Ok(None);
    };
    let dates = match enabled {
        0 => None,
        _ => Some((time(r, at + 1)?, time(r, at + 2)?)),
    };
    Ok(Some(Shown {
        issuer: if dates.is_some() { LETS_ENCRYPT } else { ORBIT },
        not_after: dates.map(|(_, not_after)| not_after),
        renews_at: dates.map(|(not_before, not_after)| renews_at(not_before, not_after)),
        served_by: r.try_get(at + 3)?,
        error_code: r.try_get(at + 4)?,
        retry_at: opt_time(r, at + 5)?,
    }))
}

fn certificate(r: &Row, at: usize) -> Result<Certificate> {
    Ok(Certificate {
        leaf_sha256: r.try_get(at)?,
        hostname: r.try_get(at + 1)?,
        chain: r.try_get(at + 2)?,
        key: r.try_get(at + 3)?,
        not_before: time(r, at + 4)?,
        not_after: time(r, at + 5)?,
    })
}

macro_rules! select_certificates {
    ($tail:literal) => {
        concat!(
            "SELECT c.route_id, c.enabled, (SELECT name FROM nodes WHERE id = c.served_by), c.retry_at,
                    i.leaf_sha256, i.hostname, i.chain, i.private_key, i.not_before, i.not_after
             FROM route_certificates c JOIN issued_certificates i ON i.leaf_sha256 = c.leaf_sha256
             JOIN routes r ON r.id = c.route_id ",
            $tail
        )
    };
}

fn stored(r: &Row) -> Result<Stored> {
    Ok(Stored {
        route_id: r.try_get(0)?,
        enabled: r.try_get::<i64>(1)? != 0,
        served_by: r.try_get(2)?,
        retry_at: opt_time(r, 3)?,
        certificate: certificate(r, 4)?,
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

/// The active Routes whose clients are to get a public certificate.
pub async fn enabled() -> Result<Vec<Stored>> {
    sql(select_certificates!(
        "WHERE c.enabled = 1 AND r.status = 'active' ORDER BY c.route_id"
    ))?
    .select()
    .await?
    .iter()
    .map(stored)
    .collect()
}

/// [`enabled`], and the active Routes that are on their way back to the node's own authority until a node proved that.
pub async fn tracked() -> Result<Vec<Stored>> {
    sql(select_certificates!(
        "WHERE (c.enabled = 1 OR c.served_by IS NULL) AND r.status = 'active' ORDER BY c.route_id"
    ))?
    .select()
    .await?
    .iter()
    .map(stored)
    .collect()
}

/// Every certificate that is kept for the Route, the one that ends last first.
pub async fn issued(route_id: i64) -> Result<Vec<Certificate>> {
    sql(
        "SELECT leaf_sha256, hostname, chain, private_key, not_before, not_after FROM issued_certificates
         WHERE route_id = ?1 ORDER BY not_after DESC, rowid DESC",
    )?
    .bind(route_id)
    .select()
    .await?
    .iter()
    .map(|r| certificate(r, 0))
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

/// Keeps a newly `issued` certificate beside the ones there are. Nobody gets it yet.
pub async fn keep(route_id: i64, hostname: &str, issued: &Issued) -> Result<()> {
    let key = super::encrypt(issued.key.as_str().to_owned()).await?;
    sql(
        "INSERT INTO issued_certificates (leaf_sha256, route_id, hostname, chain, private_key, not_before, not_after)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7 WHERE EXISTS (SELECT 1 FROM routes WHERE id = ?2)",
    )?
    .bind(&issued.leaf_sha256)
    .bind(route_id)
    .bind(hostname)
    .bind(&issued.chain)
    .bind(&key)
    .bind(ts(issued.not_before))
    .bind(ts(issued.not_after))
    .statement()
    .await?;
    Ok(())
}

/// Records what clients of the Route are to get from now on: the certificate `leaf_sha256`, or with `enabled` off one of the
/// node's own. Nobody proved it then, so the timer sees to it until [`proved`].
pub async fn record(route_id: i64, enabled: bool, leaf_sha256: &str) -> Result<()> {
    sql(
        "INSERT INTO route_certificates (route_id, enabled, leaf_sha256) VALUES (?1, ?2, ?3)
         ON CONFLICT (route_id) DO UPDATE SET enabled = excluded.enabled, leaf_sha256 = excluded.leaf_sha256,
             served_by = NULL, error_code = NULL, retry_at = NULL",
    )?
    .bind(route_id)
    .bind(i64::from(enabled))
    .bind(leaf_sha256)
    .statement()
    .await?;
    touch(route_id).await
}

/// Records that `node` proved what the record of the Route says. The certificates that end before a proved one have served their
/// time. A later one is a renewal that did not get to its node yet.
pub async fn proved(route_id: i64, node: &str) -> Result<()> {
    sql(
        "UPDATE route_certificates SET served_by = (SELECT id FROM nodes WHERE name = ?2), error_code = NULL, retry_at = NULL
         WHERE route_id = ?1",
    )?
    .bind(route_id)
    .bind(node)
    .update()
    .await?;
    sql(
        "DELETE FROM issued_certificates AS old WHERE route_id = ?1 AND EXISTS (
             SELECT 1 FROM route_certificates c JOIN issued_certificates i ON i.leaf_sha256 = c.leaf_sha256
             WHERE c.route_id = ?1 AND c.enabled = 1 AND i.leaf_sha256 != old.leaf_sha256 AND i.not_after >= old.not_after)",
    )?
    .bind(route_id)
    .delete()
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
