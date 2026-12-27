//! A real message bus for tests, in the test's own process: the Hub under test connects to it as it does when it starts, and
//! nodes connect with the certificates the Hub gives them.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use chrono::Utc;
use orbit_bus::{Bus, Config, Limits};
use orbit_bus_client::{Client, Credentials, link::Tuning};
use orbit_bus_proto::{Endpoint, Principal};
use orbit_proto::node_key::{Certify, NodeKey};

use orbit_hub_core::bus_link;

use crate::{AppState, db, pki};

/// A running bus with the Hub on it. Dropped, the bus stops.
#[derive(Debug)]
pub struct LiveBus {
    bus: Bus,
    root: String,
}

impl LiveBus {
    /// Starts a bus under the test Hub's Fleet Root CA and connects `state` to it. The Hub answers what the test registered
    /// with `state.asks`.
    pub async fn start(state: &AppState) -> Self {
        let live = Self::alone().await;
        bus_link::test_connect(state, live.endpoint()).await;
        live
    }

    /// Starts a bus under the test Hub's Fleet Root CA that nobody is connected to.
    pub async fn alone() -> Self {
        let root = pki::root().await.unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let certificate = pki::issue_bus(
            &root,
            &Principal::Bus("one".into()),
            &["127.0.0.1"],
            &key.public_key_pem(),
            chrono::TimeDelta::days(1),
            Utc::now(),
        )
        .unwrap();
        let config = Config {
            certificate,
            key: key.serialize_pem(),
            root: root.certificate.clone(),
            listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        };
        let bus = Bus::start(&config, Limits::default()).unwrap();
        Self {
            bus,
            root: root.certificate,
        }
    }

    pub fn endpoint(&self) -> Endpoint {
        Endpoint {
            host: self.bus.address.ip().to_string(),
            port: self.bus.address.port(),
        }
    }

    /// `state` of a Hub whose own host runs this bus.
    pub fn serving(&self, state: &AppState) -> AppState {
        AppState {
            node_http_address: Some(self.bus.address),
            ..state.clone()
        }
    }

    /// Records `key` as the key of `node`, and connects its agent with a certificate it asks the Hub for.
    pub async fn enroll(&self, state: &AppState, node: &str, key: &NodeKey) -> Client {
        db::set_node_key(node, &key.public()).await.unwrap();
        bus_link::sync(state).await.unwrap();
        let client = self.node(state, node, key).await;
        client.connected().await;
        client
    }

    /// The agent of `node`, which asks the Hub for a certificate and dials the bus.
    pub async fn node(&self, state: &AppState, node: &str, key: &NodeKey) -> Client {
        let own = rcgen::KeyPair::generate().unwrap();
        let now = Utc::now();
        let request = Certify::sign(key, node, &own.public_key_pem(), now.timestamp());
        let record = db::get_node(node).await.unwrap().unwrap();
        let peer: IpAddr = record.wireguard_ip.unwrap_or(record.host).parse().unwrap();
        let certified = bus_link::certify(&self.serving(state), &request, peer, now)
            .await
            .unwrap();
        self.dial(Credentials::Certificate {
            certificate: certified.certificate,
            key: own.serialize_pem(),
        })
    }

    /// A client with other credentials, such as an app's ticket.
    pub fn dial(&self, credentials: Credentials) -> Client {
        Client::start(orbit_bus_client::Config {
            endpoints: vec![self.endpoint()],
            root: self.root.clone(),
            credentials,
            tuning: Tuning::default(),
        })
        .unwrap()
    }
}
