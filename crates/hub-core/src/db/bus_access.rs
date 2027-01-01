//! Who may use the message bus, from the records: see [`crate::bus_access`].

use std::collections::BTreeMap;

use chrono::{DateTime, SecondsFormat, Utc};
use data_encoding::HEXLOWER;
use orbit_bus_proto::Endpoint;
use orbit_bus_proto::directory::Generation;
use orbit_bus_proto::ticket::CLOCK_SKEW;
use sha2::{Digest as _, Sha256};

use super::{Result, sql};
use crate::node_id::NodeId;

/// Has the Hub give the bus the records again once they are committed, whatever becomes of whoever changed them. Every event
/// of a node does the same ([`crate::realtime`]); a change of who may use the bus without one calls this.
pub(crate) async fn changed() -> Result<()> {
    laravel::db::after_commit(|| async {
        if let Ok(state) = laravel::container::resolve::<crate::AppState>().await {
            state.bus_access.unconfirmed();
        }
        Ok(())
    })
    .await
}

/// Which credentials of a node count: those it got with `nats_key`. A new key ends the ones before it.
#[must_use]
pub fn node_generation(nats_key: &str) -> Generation {
    generation(b"orbit-bus-node:v1\0", &[Some(nats_key)])
}

/// Which machine has a node's identity: the one with this WireGuard key, address and place in the records.
#[must_use]
pub fn machine_generation(key: Option<&str>, address: Option<&str>, created: &str) -> Generation {
    generation(b"orbit-bus-user:v1\0", &[key, address, Some(created)])
}

/// A person whose app may hear the Hub's notices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    /// The machine that has the node's identity.
    pub machine: Generation,
    /// When the node got its grant to the Hub. The Hub's own host has none.
    granted: Option<String>,
}

impl User {
    /// Which of the user's tickets count on `bus`: those for this machine, this grant and that bus. So one from before the
    /// grant was given again stays worthless, and a bus the fleet left takes none that is for the next.
    #[must_use]
    pub fn tickets(&self, bus: &Endpoint) -> Generation {
        let machine = HEXLOWER.encode(&self.machine);
        let bus = bus.to_string();
        generation(
            b"orbit-bus-ticket:v1\0",
            &[Some(&machine), self.granted.as_deref(), Some(&bus)],
        )
    }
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
pub async fn nodes() -> Result<BTreeMap<NodeId, Generation>> {
    let rows = sql("SELECT id, nats_key FROM nodes WHERE nats_key IS NOT NULL")?
        .select()
        .await?;
    rows.iter()
        .map(|row| {
            let key: String = row.try_get(1)?;
            Ok((NodeId::read(row, 0)?, node_generation(&key)))
        })
        .collect()
}

/// The name of `node`, if `generation` is the one of the key that the records have for it now.
pub async fn holds(node: NodeId, generation: &Generation) -> Result<Option<String>> {
    let row = sql("SELECT name, nats_key FROM nodes WHERE id = ?1 AND nats_key IS NOT NULL")?
        .bind(node.to_string())
        .select_one()
        .await?;
    let Some(row) = row else { return Ok(None) };
    let (name, key): (String, String) = (row.try_get(0)?, row.try_get(1)?);
    Ok((node_generation(&key) == *generation).then_some(name))
}

/// The nodes whose person's app may hear the Hub's notices: the serving host and those with a grant to it.
pub async fn users(serving: Option<&str>) -> Result<BTreeMap<NodeId, User>> {
    // A node that is being removed keeps its agent until the end, and its person's app nothing.
    let rows = sql(
        "SELECT n.id, n.wireguard_public_key, coalesce(n.wireguard_ip, n.host), n.created_at, a.created_at
         FROM nodes n LEFT JOIN node_access a ON a.consumer = n.id AND a.serving = (SELECT id FROM nodes WHERE name = ?1)
         WHERE (n.name = ?1 OR a.consumer IS NOT NULL)
           AND n.id NOT IN (SELECT node FROM node_removals)",
    )?
    .bind(serving)
    .select()
    .await?;
    rows.iter()
        .map(|row| {
            let [key, address] = [1, 2].map(|column| row.try_get::<Option<String>>(column));
            let created: String = row.try_get(3)?;
            let user = User {
                machine: machine_generation(key?.as_deref(), address?.as_deref(), &created),
                granted: row.try_get(4)?,
            };
            Ok((NodeId::read(row, 0)?, user))
        })
        .collect()
}

/// Notes that `node` gets a certificate for `nats_key`, if that is still its key and it is still at `address`, and nothing is left
/// of a name that its agent had on NATS ([`super::node_wire`]): the agent finishes its move to the identity first. The certificate
/// is worth nothing without this: the node changed while it was made.
pub async fn certified(
    node: &str,
    nats_key: &str,
    address: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let noted = sql("UPDATE nodes SET bus_certified_at = ?4
         WHERE name = ?1 AND nats_key = ?2 AND wireguard_ip IS ?3 AND legacy_wire_name IS NULL")?
    .bind(node)
    .bind(nats_key)
    .bind(address)
    .bind(now.to_rfc3339_opts(SecondsFormat::Micros, true))
    .update()
    .await?;
    Ok(noted > 0)
}

/// Notes that the app of `node` gets a ticket of `generation` for `bus` that counts until `until`, in Unix seconds.
pub async fn ticketed(
    node: &str,
    bus: &Endpoint,
    generation: &Generation,
    until: i64,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("DELETE FROM bus_tickets WHERE until <= ?1")?
        .bind(now.timestamp() - CLOCK_SKEW)
        .delete()
        .await?;
    sql(
        "INSERT INTO bus_tickets (node, bus, generation, until) VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, ?3, ?4)
         ON CONFLICT (node, bus, generation) DO UPDATE SET until = max(until, excluded.until), void = 0",
    )?
    .bind(node)
    .bind(bus.to_string())
    .bind(HEXLOWER.encode(generation))
    .bind(until)
    .statement()
    .await?;
    Ok(())
}

/// The buses that may let the app of `node` in with a ticket it got. A bus ends the app's connection with the ticket, and its
/// clock may run behind.
pub async fn ticketed_at(node: &str, now: DateTime<Utc>) -> Result<Vec<String>> {
    let rows =
        sql("SELECT DISTINCT bus FROM bus_tickets WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND until > ?2 AND void = 0")?
            .bind(node)
            .bind(now.timestamp() - CLOCK_SKEW)
            .select()
            .await?;
    rows.iter().map(|row| row.try_get(0)).collect()
}

/// Notes that `bus` confirmed a list on which only the tickets count that `admits` names, by node and generation.
pub async fn confirmed(bus: &Endpoint, admits: impl Fn(NodeId, &str) -> bool) -> Result<()> {
    let bus = bus.to_string();
    let rows = sql("SELECT node, generation FROM bus_tickets WHERE bus = ?1")?
        .bind(&bus)
        .select()
        .await?;
    for row in rows {
        let (node, generation): (NodeId, String) = (NodeId::read(&row, 0)?, row.try_get(1)?);
        if !admits(node, &generation) {
            sql("DELETE FROM bus_tickets WHERE node = ?1 AND bus = ?2 AND generation = ?3")?
                .bind(node.to_string())
                .bind(&bus)
                .bind(&generation)
                .delete()
                .await?;
        }
    }
    Ok(())
}

/// Notes that `bus` stopped, and nobody is on it. Its tickets count again only once the Hub gives a bus there its list.
pub async fn stopped(bus: &Endpoint) -> Result<()> {
    void(bus, true).await
}

/// Notes that the Hub is about to give `bus` its list.
pub async fn listed(bus: &Endpoint) -> Result<()> {
    void(bus, false).await
}

async fn void(bus: &Endpoint, void: bool) -> Result<()> {
    sql("UPDATE bus_tickets SET void = ?2 WHERE bus = ?1 AND void <> ?2")?
        .bind(bus.to_string())
        .bind(void)
        .statement()
        .await?;
    Ok(())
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

    /// The column joins a database that has everything of NATS, and changes nothing of it.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_migration_only_adds_what_a_node_got_for_the_bus(_app: laravel::Application) {
        let run = async |statement: &'static str| {
            db::sql(statement).unwrap().statement().await.unwrap();
        };
        let schema = async || {
            db::sql("SELECT group_concat(name || coalesce(sql, ''), ';') FROM (SELECT name, sql FROM sqlite_schema ORDER BY name)")
                .unwrap()
                .scalar::<String>()
                .await
                .unwrap()
        };
        let upgraded = schema().await;
        db::insert_node("mini", "10.0.0.5", &[], Utc::now())
            .await
            .unwrap();
        db::set_nats_key("mini", "its key").await.unwrap();
        // The later columns of the same tables, so that all come back in their order.
        run("DROP TRIGGER operations_ended_insert").await;
        run("DROP TRIGGER operations_ended_update").await;
        run("DROP INDEX operations_end_recorded").await;
        run("DROP INDEX operations_node_end_recorded").await;
        run("ALTER TABLE operations DROP COLUMN end_recorded").await;
        run("DELETE FROM migrations WHERE migration = '2027_01_01_160000_operation_end_order'")
            .await;
        run("DROP INDEX operations_duration").await;
        run("DROP INDEX operations_target").await;
        run("DROP INDEX operations_error").await;
        run("DROP INDEX operations_node_accepted").await;
        run("ALTER TABLE operations DROP COLUMN duration_ms").await;
        run("ALTER TABLE operations DROP COLUMN target_id").await;
        run("ALTER TABLE operations DROP COLUMN target_type").await;
        run("DELETE FROM migrations WHERE migration = '2027_01_01_000000_operation_list'").await;
        run("ALTER TABLE nodes DROP COLUMN firewall_highest").await;
        run("ALTER TABLE nodes DROP COLUMN firewall_switch").await;
        run("ALTER TABLE firewall_revisions DROP COLUMN access").await;
        run("DELETE FROM migrations WHERE migration = '2026_12_30_140000_firewall_switches'").await;
        run("ALTER TABLE nodes DROP COLUMN login_user").await;
        run("DELETE FROM migrations WHERE migration = '2026_12_30_110000_node_login_user'").await;
        run("ALTER TABLE nodes DROP COLUMN firewall_ahead").await;
        run("ALTER TABLE nodes DROP COLUMN firewall_recorded").await;
        run("ALTER TABLE nodes DROP COLUMN firewall_sources").await;
        run("ALTER TABLE nodes DROP COLUMN firewall_exposures").await;
        run("ALTER TABLE nodes DROP COLUMN firewall_access").await;
        run("ALTER TABLE operations DROP COLUMN listeners_kept").await;
        run("DROP TABLE websocket_unresolved_listeners").await;
        run("DROP TABLE websocket_unattached_listeners").await;
        run("ALTER TABLE websocket_app_targets DROP COLUMN worker_listener_node").await;
        run("ALTER TABLE websocket_app_targets DROP COLUMN listener_node").await;
        run("DROP TABLE node_roles_served").await;
        run("DROP TABLE wireguard_address_waits").await;
        run("DELETE FROM migrations WHERE migration IN ('2026_12_29_100000_firewall_exposures', '2026_12_29_110000_wireguard_address_waits')")
            .await;
        run("DROP TABLE firewall_held_paths").await;
        run("DROP TABLE instance_unfinished_environments").await;
        run("DELETE FROM migrations WHERE migration = '2026_12_30_100000_unresolved_listener_paths'")
            .await;
        run("DELETE FROM migrations WHERE migration = '2026_12_29_130000_unfinished_environments'")
            .await;
        run("DELETE FROM migrations WHERE migration = '2026_12_29_120000_firewall_held_paths'")
            .await;
        crate::testing::before_node_ids().await;
        // A later column of the same table, so that both come back in their order.
        run("ALTER TABLE nodes DROP COLUMN firewall_peer_addresses").await;
        run("DELETE FROM migrations WHERE migration = '2026_12_28_990000_firewall_peer_addresses'")
            .await;
        run("ALTER TABLE nodes DROP COLUMN bus_certified_at").await;
        run("DROP TABLE bus_tickets").await;
        run("DELETE FROM migrations WHERE migration = '2026_12_28_970000_node_bus_certificates'")
            .await;
        laravel::db::migrate().await.unwrap();
        assert_eq!(schema().await, upgraded);
        let node = db::get_node("mini").await.unwrap().unwrap();
        assert_eq!(node.nats_key.as_deref(), Some("its key"));
        assert_eq!(certified_at("mini").await.unwrap(), None);
    }

    /// A certificate that was on its way while its node got another key or address is not handed out, and one from before
    /// carries a generation that no longer counts.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_certificate_counts_only_with_the_key_its_node_has(_app: laravel::Application) {
        let now = Utc::now();
        db::insert_node("mini", "10.0.0.5", &[], now).await.unwrap();
        db::set_nats_key("mini", "first").await.unwrap();
        let id = db::node_ids::require("mini").await.unwrap();
        let first = nodes().await.unwrap()[&id];
        assert_eq!(first, node_generation("first"));
        assert!(certified("mini", "first", None, now).await.unwrap());
        let noted = certified_at("mini").await.unwrap();
        assert!(noted.is_some());

        db::set_nats_key("mini", "second").await.unwrap();
        assert_ne!(nodes().await.unwrap()[&id], first);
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
        db::sql("INSERT INTO node_access (consumer, serving, created_at) VALUES ((SELECT id FROM nodes WHERE name = 'laptop'), (SELECT id FROM nodes WHERE name = 'serving'), ?1), ((SELECT id FROM nodes WHERE name = 'stranger'), (SELECT id FROM nodes WHERE name = 'laptop'), ?1)")
            .unwrap()
            .bind(crate::db::ts(now))
            .statement()
            .await
            .unwrap();
        let held = users(Some("serving")).await.unwrap();
        let laptop = db::node_ids::require("laptop").await.unwrap();
        let serving = db::node_ids::require("serving").await.unwrap();
        assert_eq!(
            held.keys()
                .copied()
                .collect::<std::collections::BTreeSet<_>>(),
            [laptop, serving].into()
        );
        assert!(users(None).await.unwrap().is_empty());

        // Each part of its identity ends the tickets it had.
        let mut seen = vec![held[&laptop].clone()];
        for change in [
            "UPDATE nodes SET wireguard_public_key = 'another' WHERE name = 'laptop'",
            "UPDATE nodes SET wireguard_ip = '10.44.0.9' WHERE name = 'laptop'",
            "UPDATE nodes SET created_at = '2030-01-01T00:00:00Z' WHERE name = 'laptop'",
            "UPDATE node_access SET created_at = '2030-01-01T00:00:00Z' WHERE consumer = (SELECT id FROM nodes WHERE name = 'laptop')",
        ] {
            db::sql(change).unwrap().statement().await.unwrap();
            let now = users(Some("serving")).await.unwrap()[&laptop].clone();
            assert!(!seen.contains(&now), "{change}");
            seen.push(now);
        }
        let [here, there] = ["quic://10.44.0.1:4470", "quic://10.44.0.2:4470"]
            .map(|bus| seen[0].tickets(&bus.parse().unwrap()));
        assert_ne!(here, there, "a ticket is for one bus");
    }
}
