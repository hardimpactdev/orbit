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

use crate::{AppState, db, pki};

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

/// The `bus` params of an order that installs or converges the role on `node`.
///
/// # Errors
/// The node has no address the bus can listen on, or the certificate could not be made.
pub async fn params(state: &AppState, node: &db::Node) -> Result<Value, String> {
    let address = node
        .wireguard_ip
        .as_deref()
        .unwrap_or(&node.host)
        .parse()
        .map_err(|_| {
            format!(
                "{} has no IP address the message bus can listen on",
                node.name
            )
        })?;
    let release = match state.hooks.server_pin {
        Some(pin) => pin(state, server_binary::Server::Bus, &node.name).await,
        None => None,
    };
    let server = server(&node.name, address, Utc::now())
        .await
        .map_err(|error| error.to_string())?;
    serde_json::to_value(BusRole { release, server }).map_err(|error| error.to_string())
}
