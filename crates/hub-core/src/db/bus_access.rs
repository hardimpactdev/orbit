//! Who may use the message bus, from the records: see [`crate::bus_access`].

use std::collections::BTreeMap;

use chrono::{DateTime, SecondsFormat, Utc};
use orbit_bus_proto::directory::Generation;
use sha2::{Digest as _, Sha256};

use super::{Result, sql};

/// The migration's name. A Hub binary that does not hold it needs the records of a broker, which are gone.
pub const MIGRATION: &str = "2026_12_27_100000_orbit_bus";

/// When the Hub last gave each node a certificate for the key it has now (`nodes.bus_certified_at`).
pub const ADD_COLUMN: &str = "ALTER TABLE nodes ADD COLUMN bus_certified_at TEXT";

/// Has the Hub give the bus the records again once they are committed, whatever becomes of whoever changed them. Every event
/// of a node does the same ([`crate::realtime`]); a change of who may use the bus without one calls this.
pub(crate) async fn changed() -> Result<()> {
    laravel::db::after_commit(|| async {
        if let Ok(state) = laravel::container::resolve::<crate::AppState>().await {
            state.access.unconfirmed();
        }
        Ok(())
    })
    .await
}

/// Which credentials of a node count: those it got with `node_key`. A new key ends the ones before it.
#[must_use]
pub fn node_generation(node_key: &str) -> Generation {
    generation(b"orbit-bus-node:v1\0", &[Some(node_key)])
}

/// Which tickets of the app of a node's person count: those the machine got that has this WireGuard key, address and place in
/// the records.
#[must_use]
pub fn user_generation(key: Option<&str>, address: Option<&str>, created: &str) -> Generation {
    generation(b"orbit-bus-user:v1\0", &[key, address, Some(created)])
}

/// The first half of a digest over `parts`, of which none can pass for a part of its neighbour.
fn generation(context: &[u8], parts: &[Option<&str>]) -> Generation {
    let mut digest = Sha256::new_with_prefix(context);
    for part in parts {
        let part = part.unwrap_or_default();
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part);
    }
    let mut generation = Generation::default();
    generation.copy_from_slice(&digest.finalize()[..16]);
    generation
}

/// The nodes that may connect, those that hold a key, and which of their certificates count.
pub async fn nodes() -> Result<BTreeMap<String, Generation>> {
    let rows = sql("SELECT name, node_key FROM nodes WHERE node_key IS NOT NULL")?
        .select()
        .await?;
    rows.iter()
        .map(|row| Ok((row.try_get(0)?, node_generation(&row.try_get::<String>(1)?))))
        .collect()
}

/// The nodes whose person's app may hear the Hub's notices, the serving host and those with a grant to it, and which of
/// their tickets count. One is bound to the machine: its WireGuard key, its address, and its place in the records.
pub async fn users(serving: Option<&str>) -> Result<BTreeMap<String, Generation>> {
    // A node that is being removed keeps its agent until the end, and its person's app nothing.
    let rows = sql(
        "SELECT name, wireguard_public_key, coalesce(wireguard_ip, host), created_at FROM nodes
         WHERE (name = ?1 OR name IN (SELECT consumer FROM node_access WHERE serving = ?1))
           AND name NOT IN (SELECT node FROM node_removals)",
    )?
    .bind(serving)
    .select()
    .await?;
    rows.iter()
        .map(|row| {
            let [key, address] = [1, 2].map(|column| row.try_get::<Option<String>>(column));
            let created: String = row.try_get(3)?;
            let generation = user_generation(key?.as_deref(), address?.as_deref(), &created);
            Ok((row.try_get(0)?, generation))
        })
        .collect()
}

/// Notes that `node` gets a certificate for `node_key`, if that is still its key and it is still at `address`. The
/// certificate is worth nothing without this: the node changed while it was made.
pub async fn certified(
    node: &str,
    node_key: &str,
    address: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let noted = sql(
        "UPDATE nodes SET bus_certified_at = ?4 WHERE name = ?1 AND node_key = ?2 AND wireguard_ip IS ?3",
    )?
    .bind(node)
    .bind(node_key)
    .bind(address)
    .bind(now.to_rfc3339_opts(SecondsFormat::Micros, true))
    .update()
    .await?;
    Ok(noted > 0)
}

/// When `node` last got a certificate.
pub async fn certified_at(node: &str) -> Result<Option<String>> {
    Ok(sql("SELECT bus_certified_at FROM nodes WHERE name = ?1")?
        .bind(node)
        .scalar::<Option<String>>()
        .await?
        .flatten())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    /// A certificate that was on its way while its node got another key or address is not handed out, and one from before
    /// carries a generation that no longer counts.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_certificate_counts_only_with_the_key_its_node_has(_app: laravel::Application) {
        let now = Utc::now();
        db::insert_node("mini", "10.0.0.5", &[], now).await.unwrap();
        db::set_node_key("mini", "first").await.unwrap();
        let first = nodes().await.unwrap()["mini"];
        assert_eq!(first, node_generation("first"));
        assert!(certified("mini", "first", None, now).await.unwrap());
        let noted = certified_at("mini").await.unwrap();
        assert!(noted.is_some());

        db::set_node_key("mini", "second").await.unwrap();
        assert_ne!(nodes().await.unwrap()["mini"], first);
        assert!(!certified("mini", "first", None, now).await.unwrap());
        db::access::set_address("mini", Some("10.44.0.5"))
            .await
            .unwrap();
        assert!(!certified("mini", "second", None, now).await.unwrap());
        assert_eq!(certified_at("mini").await.unwrap(), noted);
        assert!(
            certified("mini", "second", Some("10.44.0.5"), now)
                .await
                .unwrap()
        );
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
            .bind(crate::db::ts(now))
            .statement()
            .await
            .unwrap();
        let held = users(Some("serving")).await.unwrap();
        assert!(held.keys().eq(["laptop", "serving"]));
        assert!(users(None).await.unwrap().is_empty());

        // Each part of its identity ends the tickets it had.
        let mut seen = vec![held["laptop"]];
        for change in [
            "UPDATE nodes SET wireguard_public_key = 'another' WHERE name = 'laptop'",
            "UPDATE nodes SET wireguard_ip = '10.44.0.9' WHERE name = 'laptop'",
            "UPDATE nodes SET created_at = '2030-01-01T00:00:00Z' WHERE name = 'laptop'",
        ] {
            db::sql(change).unwrap().statement().await.unwrap();
            let now = users(Some("serving")).await.unwrap()["laptop"];
            assert!(!seen.contains(&now), "{change}");
            seen.push(now);
        }
    }
}
