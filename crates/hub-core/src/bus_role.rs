//! What the node that runs the message bus gets from the Hub: the build to run and the server's certificate and key.
//!
//! The Hub sends both in the holder's `role.add` and `node.converge` orders ([`params`]). A Hub whose own node has no Orbit
//! Agent can run the bus beside it: that one reads the same config from what `orbit-hub bus-config` prints ([`server`],
//! [`hold_beside_hub`]).

use std::net::{IpAddr, SocketAddr};

use chrono::{DateTime, TimeDelta, Utc};
use orbit_bus_proto::{PORT, Principal};
use orbit_proto::BUS_ROLE;
use orbit_proto::bus_role::{BusRole, Key, Server};
use orbit_proto::server_binary;
use serde_json::Value;

use crate::{AppState, access::WireGuardNetwork, db, pki};

/// How long a bus server's certificate lasts. Every converge brings a new one, and the node takes it once its own has less
/// than 30 days left.
const LIFETIME: TimeDelta = TimeDelta::days(825);

/// A new config for the bus server `id` at `address`: a new key and its certificate under the Fleet Root CA.
///
/// # Errors
/// The root could not be read, or the certificate not be made.
pub async fn server(id: &str, address: IpAddr, now: DateTime<Utc>) -> Result<Server, pki::Error> {
    let root = pki::root().await?;
    let key = rcgen::KeyPair::generate().map_err(|error| pki::Error::Failed(error.to_string()))?;
    let certificate = pki::issue_bus(
        &root,
        &Principal::Bus(id.to_owned()),
        &[&address.to_string()],
        &key.public_key_pem(),
        LIFETIME,
        now,
    )?;
    Ok(Server {
        certificate,
        key: Key(key.serialize_pem()),
        root: root.certificate,
        listen: SocketAddr::new(address, PORT),
    })
}

/// The address of `node` in the fleet's `WireGuard` network, `wireguard_ip` in its record. The bus is served at no other.
///
/// # Errors
/// It has none, or one outside the network.
pub fn address(node: &str, wireguard_ip: Option<&str>) -> Result<IpAddr, String> {
    wireguard_ip
        .and_then(|ip| WireGuardNetwork::configured().address(ip))
        .ok_or_else(|| {
            format!("Node [{node}] has no address in the WireGuard network, the only one the message bus runs in.")
        })
}

/// The `bus` params of an order that installs or converges the role on `node`.
///
/// # Errors
/// The node has no address the bus can listen on, or the certificate could not be made.
pub async fn params(state: &AppState, node: &db::Node) -> Result<Value, String> {
    let address = address(&node.name, node.wireguard_ip.as_deref())?;
    let release = match state.hooks.server_pin {
        Some(pin) => pin(state, server_binary::Server::Bus, &node.name).await,
        None => None,
    };
    let server = server(&node.name, address, Utc::now())
        .await
        .map_err(|error| error.to_string())?;
    serde_json::to_value(BusRole { release, server }).map_err(|error| error.to_string())
}

/// Whether the Hub that upgraded the database at `db_path` knows the `bus` role. Reads the file only, and makes none.
pub fn knows_role(db_path: &std::path::Path) -> bool {
    rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .and_then(|conn| {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = 'node_roles_single_bus')",
            [],
            |row| row.get(0),
        )
    })
    .unwrap_or(false)
}

/// Records that the bus runs beside the Hub: its own `node`, which has no Orbit Agent, holds the role. `orbit-hub bus-config`
/// calls it, so a later relocation has its source.
///
/// # Errors
/// Another node holds the role, or this one is unknown, has an agent, which installs the role itself, or gives it up. Nothing
/// was written then.
pub async fn hold_beside_hub(node: &str, now: DateTime<Utc>) -> Result<(), String> {
    db::transaction(async |_| {
        let refuse = |why: String| Err(laravel::Error::msg(why));
        let Some(record) = db::get_node(node).await? else {
            return refuse(format!(
                "node [{node}] is not recorded yet: start the Hub once first"
            ));
        };
        if record.agent {
            return refuse(format!(
                "node [{node}] runs an Orbit Agent: give it the bus role with node:role:add instead"
            ));
        }
        if let Some(holder) = db::other_role_holder(BUS_ROLE, node).await? {
            return refuse(format!("node [{holder}] already holds the bus role"));
        }
        match record.roles.iter().find(|held| held.role == BUS_ROLE) {
            Some(held) if held.status == "active" => Ok(()),
            Some(held) => refuse(format!("the bus role of node [{node}] is {}", held.status)),
            None => db::set_role(node, BUS_ROLE, "active", now).await,
        }
    })
    .await
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn node(name: &str, address: Option<&str>) {
        db::insert_node(name, name, &[], Utc::now()).await.unwrap();
        db::access::set_address(name, address).await.unwrap();
    }

    async fn role(name: &str) -> Option<String> {
        db::get_role(name, BUS_ROLE)
            .await
            .unwrap()
            .map(|r| r.status)
    }

    /// A holder without an address in the network, or with another one, is no place for the bus: neither is its `host`.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_bus_is_only_at_an_address_in_the_wireguard_network(app: laravel::Application) {
        let state = crate::testing::state(&app).await;
        node("holder", None).await;
        for address in [None, Some("192.168.6.5"), Some("127.0.0.1"), Some("holder")] {
            db::access::set_address("holder", address).await.unwrap();
            let node = db::get_node("holder").await.unwrap().unwrap();
            assert!(params(&state, &node).await.is_err(), "{address:?}");
        }
        db::access::set_address("holder", Some("10.44.0.6"))
            .await
            .unwrap();
        let node = db::get_node("holder").await.unwrap().unwrap();
        let order = params(&state, &node).await.unwrap();
        assert_eq!(order["server"]["listen"], "10.44.0.6:4470");
        assert!(order.get("release").is_none(), "the Hub has no build here");
    }

    /// SQLite refuses a second holder in any status, also one the API's own check never saw.
    #[laravel::test(app = crate::testing::testing)]
    async fn sqlite_keeps_the_role_on_one_node(_app: laravel::Application) {
        node("a", Some("10.44.0.5")).await;
        node("b", Some("10.44.0.6")).await;
        for held in ["active", "pending", "removing", "failed"] {
            db::set_role("a", BUS_ROLE, held, Utc::now()).await.unwrap();
            for wanted in ["pending", "active"] {
                let error = db::set_role("b", BUS_ROLE, wanted, Utc::now())
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("UNIQUE"), "{error}");
            }
            // The API's check names the holder first, also a failed one that never checked in.
            let holder = db::other_role_holder(BUS_ROLE, "b").await.unwrap();
            assert_eq!(holder.as_deref(), Some("a"), "{held}");
            assert_eq!(role("a").await.as_deref(), Some(held));
            assert_eq!(role("b").await, None);
        }
        db::delete_role("a", BUS_ROLE).await.unwrap();
        db::set_role("b", BUS_ROLE, "active", Utc::now())
            .await
            .unwrap();
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn the_hubs_own_node_takes_the_role_only_when_nobody_holds_it(
        _app: laravel::Application,
    ) {
        let hold = async |name| hold_beside_hub(name, Utc::now()).await;
        assert!(hold("hub").await.unwrap_err().contains("not recorded"));
        node("hub", Some("10.44.0.1")).await;
        node("other", Some("10.44.0.6")).await;
        assert!(hold("hub").await.unwrap_err().contains("node:role:add"));
        assert!(db::return_node_to_agentless("hub").await.unwrap());

        db::set_role("other", BUS_ROLE, "active", Utc::now())
            .await
            .unwrap();
        assert!(hold("hub").await.unwrap_err().contains("[other]"));
        assert_eq!(role("hub").await, None);
        db::delete_role("other", BUS_ROLE).await.unwrap();

        for _ in 0..2 {
            hold("hub").await.unwrap();
            assert_eq!(role("hub").await.as_deref(), Some("active"));
        }
    }
}
