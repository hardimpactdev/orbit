//! What the node that runs the message bus gets from the Hub: the build to run and the server's certificate and key.
//!
//! The Hub sends both in the holder's `role.add` and `node.converge` orders ([`params`]). A bus that runs beside the Hub
//! before any node holds the role reads the same config from a file `orbit-hub bus-config` writes ([`server`]).

use std::net::{IpAddr, SocketAddr};

use chrono::{DateTime, TimeDelta, Utc};
use orbit_bus_proto::{PORT, Principal};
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus_link;

    /// A holder without an address in the network, or with another one, is no place for the bus: neither is its `host`.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_bus_is_only_at_an_address_in_the_wireguard_network(app: laravel::Application) {
        let state = crate::testing::state(&app).await;
        db::insert_node("holder", "10.44.0.5", &[], Utc::now())
            .await
            .unwrap();
        db::set_role("holder", "bus", "active", Utc::now())
            .await
            .unwrap();
        for address in [None, Some("192.168.6.5"), Some("127.0.0.1"), Some("holder")] {
            db::access::set_address("holder", address).await.unwrap();
            let node = db::get_node("holder").await.unwrap().unwrap();
            assert!(bus_link::endpoint(&state).await.is_err(), "{address:?}");
            assert!(params(&state, &node).await.is_err(), "{address:?}");
        }
        db::access::set_address("holder", Some("10.44.0.6"))
            .await
            .unwrap();
        let node = db::get_node("holder").await.unwrap().unwrap();
        let endpoint = bus_link::endpoint(&state).await.unwrap().unwrap();
        assert_eq!(endpoint.to_string(), "quic://10.44.0.6:4470");
        let order = params(&state, &node).await.unwrap();
        assert_eq!(order["server"]["listen"], "10.44.0.6:4470");
    }
}
