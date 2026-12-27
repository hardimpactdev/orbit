//! Who may use the message bus, from the records: see [`crate::bus_access`].

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use orbit_bus_proto::directory::CertificateDigest;

use super::{Result, sql, ts};

/// The migration's name. A Hub binary that does not hold it needs the records of a broker, which are gone.
pub const MIGRATION: &str = "2026_12_27_100000_orbit_bus";

/// The bus certificates the Hub issued (`node_certificates`), with the node key that asked for each.
///
/// Nothing marks one as revoked. It counts while its node still has that key, so a new key, a removal, and another node
/// that later gets the name each end it by themselves ([`revoked`]).
pub const CREATE_TABLE: &str = "CREATE TABLE node_certificates (
    sha256 TEXT PRIMARY KEY,
    node TEXT NOT NULL,
    node_key TEXT NOT NULL,
    expires_at TEXT NOT NULL
)";

/// The nodes that may connect: those that hold a key.
pub async fn nodes() -> Result<BTreeSet<String>> {
    let rows = sql("SELECT name FROM nodes WHERE node_key IS NOT NULL")?
        .select()
        .await?;
    rows.iter().map(|row| row.try_get(0)).collect()
}

/// The nodes whose person's app may hear the Hub's notices: the serving host and those with a grant to it.
pub async fn users(serving: Option<&str>) -> Result<BTreeSet<String>> {
    // A node that is being removed keeps its agent until the end, and its person's app nothing.
    let rows = sql("SELECT name FROM (
             SELECT name FROM nodes WHERE name = ?1
             UNION SELECT consumer FROM node_access WHERE serving = ?1
         ) WHERE name NOT IN (SELECT node FROM node_removals)")?
    .bind(serving)
    .select()
    .await?;
    rows.iter().map(|row| row.try_get(0)).collect()
}

/// When the newest certificate ends that `node` got with the key it has now.
pub async fn newest(node: &str) -> Result<Option<String>> {
    Ok(sql(
        "SELECT max(c.expires_at) FROM node_certificates c JOIN nodes n ON n.name = c.node AND n.node_key = c.node_key
         WHERE n.name = ?1",
    )?
    .bind(node)
    .scalar::<Option<String>>()
    .await?
    .flatten())
}

/// Records a certificate the Hub issued to `node` for its `node_key`, and forgets those that expired.
pub async fn issued(
    digest: &CertificateDigest,
    node: &str,
    node_key: &str,
    expires_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("DELETE FROM node_certificates WHERE expires_at <= ?1")?
        .bind(ts(now))
        .delete()
        .await?;
    sql("INSERT INTO node_certificates (sha256, node, node_key, expires_at) VALUES (?1, ?2, ?3, ?4)")?
        .bind(data_encoding::HEXLOWER.encode(digest))
        .bind(node)
        .bind(node_key)
        .bind(ts(expires_at))
        .statement()
        .await?;
    Ok(())
}

/// The certificates that would still open a connection, and must not.
pub async fn revoked(now: DateTime<Utc>) -> Result<BTreeSet<CertificateDigest>> {
    let rows = sql("SELECT c.sha256 FROM node_certificates c
         WHERE c.expires_at > ?1 AND NOT EXISTS
             (SELECT 1 FROM nodes n WHERE n.name = c.node AND n.node_key = c.node_key)")?
    .bind(ts(now))
    .select()
    .await?;
    rows.iter()
        .map(|row| {
            let text: String = row.try_get(0)?;
            let digest = data_encoding::HEXLOWER.decode(text.as_bytes()).ok();
            digest
                .and_then(|digest| digest.try_into().ok())
                .ok_or_else(|| laravel::Error::msg("a stored certificate digest is malformed"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;

    use super::*;
    use crate::db;

    #[laravel::test(app = crate::testing::testing)]
    async fn a_certificate_counts_only_with_the_key_its_node_has(_app: laravel::Application) {
        let now = Utc::now();
        let day = now + TimeDelta::hours(24);
        db::insert_node("mini", "10.0.0.5", &[], now).await.unwrap();
        db::set_node_key("mini", "first").await.unwrap();
        issued(&[1; 32], "mini", "first", day, now).await.unwrap();
        assert!(nodes().await.unwrap().contains("mini"));
        assert_eq!(revoked(now).await.unwrap(), BTreeSet::new());

        db::set_node_key("mini", "second").await.unwrap();
        issued(&[2; 32], "mini", "second", day, now).await.unwrap();
        assert_eq!(revoked(now).await.unwrap(), BTreeSet::from([[1; 32]]));

        // The node goes, and another one gets its name.
        db::sql("DELETE FROM nodes WHERE name = 'mini'")
            .unwrap()
            .delete()
            .await
            .unwrap();
        let both = BTreeSet::from([[1; 32], [2; 32]]);
        assert_eq!(revoked(now).await.unwrap(), both);
        db::insert_node("mini", "10.0.0.6", &[], now).await.unwrap();
        db::set_node_key("mini", "third").await.unwrap();
        assert_eq!(revoked(now).await.unwrap(), both);

        // A renamed node leaves its certificate behind, which names the node it was.
        issued(&[4; 32], "mini", "third", day, now).await.unwrap();
        db::transaction(async |_| db::node_settings::rename("mini", "maxi").await)
            .await
            .unwrap();
        let three = BTreeSet::from([[1; 32], [2; 32], [4; 32]]);
        assert_eq!(revoked(now).await.unwrap(), three);
        assert_eq!(newest("maxi").await.unwrap(), None);
        db::transaction(async |_| db::node_settings::rename("maxi", "mini").await)
            .await
            .unwrap();
        assert_eq!(revoked(now).await.unwrap(), both);
        assert_eq!(newest("mini").await.unwrap(), Some(ts(day)));

        // One that expired opens nothing, so nobody needs to hear of it.
        assert_eq!(revoked(day).await.unwrap(), BTreeSet::new());
        issued(&[3; 32], "mini", "third", day + TimeDelta::hours(24), day)
            .await
            .unwrap();
        assert_eq!(revoked(now).await.unwrap(), BTreeSet::new());
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn an_app_hears_the_hub_only_from_the_serving_host_or_with_a_grant(
        _app: laravel::Application,
    ) {
        let now = Utc::now();
        for name in ["serving", "laptop", "stranger"] {
            db::insert_node(name, "10.0.0.5", &[], now).await.unwrap();
        }
        db::sql("INSERT INTO node_access (consumer, serving, created_at) VALUES ('laptop', 'serving', ?1), ('stranger', 'laptop', ?1)")
            .unwrap()
            .bind(ts(now))
            .statement()
            .await
            .unwrap();
        let allowed = BTreeSet::from(["laptop".to_owned(), "serving".to_owned()]);
        assert_eq!(users(Some("serving")).await.unwrap(), allowed);
        assert_eq!(users(None).await.unwrap(), BTreeSet::new());
    }
}
