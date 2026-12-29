//! A real message bus for tests, in the test's own process, at the address of a node in the records. Used by the tests of
//! `orbit-hub-core` and `orbit-hub`.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use orbit_bus::{Bus, Config, Limits};
use orbit_bus_client::{Client, Credentials, link::Tuning};
use orbit_bus_proto::{Endpoint, Principal};
use tokio::net::UdpSocket;

use orbit_proto::node_key::{Certify, NodeKey};

use crate::{AppState, bus_link, db, pki};

fn endpoint(address: SocketAddr) -> Endpoint {
    Endpoint {
        host: address.ip().to_string(),
        port: address.port(),
    }
}

/// What the Hub sends a node that runs the bus: a certificate under the fleet's root of this moment.
async fn config(listen: SocketAddr, lifetime: TimeDelta) -> Config {
    let root = pki::root().await.unwrap();
    let key = rcgen::KeyPair::generate().unwrap();
    let certificate = pki::issue_bus(
        &root,
        &Principal::Bus("one".into()),
        &["127.0.0.1"],
        &key.public_key_pem(),
        lifetime,
        Utc::now(),
    )
    .unwrap();
    Config {
        certificate,
        key: key.serialize_pem(),
        root: root.certificate,
        listen,
    }
}

/// A bus that can be down, always at the same port. Dropped, it stops.
pub struct LiveBus {
    bus: Option<Bus>,
    config: Config,
    /// The Hub reaches the bus only while this is true. Everybody else reaches it always.
    hub: Arc<AtomicBool>,
}

impl LiveBus {
    /// A bus that did not start yet, at `address` of the records.
    pub async fn down(state: &AppState, address: &str) -> Self {
        let free = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let listen = free.local_addr().unwrap();
        let live = Self {
            bus: None,
            config: config(listen, TimeDelta::days(1)).await,
            hub: Arc::new(AtomicBool::new(true)),
        };
        let cable = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        state
            .bus_link
            .listens(address, endpoint(cable.local_addr().unwrap()));
        tokio::spawn(carry(Arc::new(cable), listen, Arc::clone(&live.hub)));
        live
    }

    /// The fleet's bus, on a node of its own, once the Hub is on it.
    pub async fn serving(state: &AppState) -> Self {
        let (node, address, now) = ("bus-holder", "10.44.0.200", Utc::now());
        db::insert_node(node, node, &[], now).await.unwrap();
        db::access::set_address(node, Some(address)).await.unwrap();
        let mut live = Self::down(state, address).await;
        db::set_role(node, orbit_proto::BUS_ROLE, "active", now)
            .await
            .unwrap();
        live.start().await;
        laravel::task::spawn(bus_link::follow(state.clone()));
        eventually(async || bus_link::usable(state).await.is_some()).await;
        live
    }

    /// Gives the bus a new certificate that ends after `lifetime`, for its next start.
    pub async fn lasts(&mut self, lifetime: TimeDelta) {
        self.config = config(self.config.listen, lifetime).await;
    }

    pub async fn start(&mut self) {
        // The socket of the one before goes a moment after that one stopped.
        for _ in 0..500 {
            if let Ok(bus) = Bus::start(&self.config, Limits::default()) {
                self.bus = Some(bus);
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the port {} stays taken", self.config.listen);
    }

    pub async fn stop(&mut self) {
        self.bus.take().unwrap().stop().await;
    }

    /// The node's converge: the bus runs again with a new certificate, under the fleet's root of now.
    pub async fn converge(&mut self) {
        self.stop().await;
        self.lasts(TimeDelta::days(1)).await;
        self.start().await;
    }

    /// Cuts the network between the Hub and the bus, or mends it. The bus runs on, with everybody else on it.
    pub fn reachable(&self, hub: bool) {
        self.hub.store(hub, Ordering::SeqCst);
    }

    /// The agent of `node`, on the bus with a new key and a certificate from the Hub. It comes back by itself, and serves nothing
    /// yet.
    pub async fn enroll(&self, state: &AppState, node: &str) -> Client {
        let (key, own) = (
            NodeKey::generate().unwrap(),
            rcgen::KeyPair::generate().unwrap(),
        );
        // A new key takes the seal key along, and the agent's next report brings it back.
        let sealed = db::node_seal_key(node).await.unwrap().flatten();
        db::set_nats_key(node, &key.public()).await.unwrap();
        if let Some(sealed) = sealed {
            db::record_seal_key(node, &sealed).await.unwrap();
        }
        let now = Utc::now();
        let id = identity(node).await;
        let request = Certify::sign(&key, &id, &own.public_key_pem(), now.timestamp());
        let record = db::get_node(node).await.unwrap().unwrap();
        let peer = record.wireguard_ip.unwrap().parse().unwrap();
        let certified = bus_link::certify(state, &request, peer, now).await.unwrap();
        bus_link::sync(state).await.unwrap();
        self.dial(Credentials::Certificate {
            certificate: certified.certificate,
            key: own.serialize_pem(),
        })
    }

    /// [`Self::enroll`], once the bus is what reaches the node. It serves nothing yet.
    pub async fn join(&self, state: &AppState, node: &str) -> Client {
        let agent = self.enroll(state, node).await;
        let on_bus = Some(crate::presence::Transport::Bus);
        eventually(async || state.presence.transport(node) == on_bus).await;
        agent
    }

    /// A client that reaches the bus without the Hub's network.
    pub fn dial(&self, credentials: Credentials) -> Client {
        Client::start(orbit_bus_client::Config {
            endpoints: vec![endpoint(self.config.listen)],
            root: self.config.root.clone(),
            credentials,
            tuning: Tuning::default(),
        })
        .unwrap()
    }
}

/// Who the node called `node` is on the bus.
pub async fn identity(node: &str) -> String {
    db::node_ids::require(node).await.unwrap().to_string()
}

/// Waits until `reached`, for at most 20 seconds.
pub async fn eventually(mut reached: impl AsyncFnMut() -> bool) {
    let wait = async {
        while !reached().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let ended = tokio::time::timeout(Duration::from_secs(20), wait).await;
    ended.expect("it is never reached");
}

/// Carries datagrams between whoever sends to `cable` and `bus`, and loses them while `open` is false.
async fn carry(cable: Arc<UdpSocket>, bus: SocketAddr, open: Arc<AtomicBool>) {
    let mut lines: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
    let mut packet = vec![0; 65536];
    loop {
        let Ok((size, from)) = cable.recv_from(&mut packet).await else {
            continue;
        };
        let line = match lines.get(&from) {
            Some(line) => Arc::clone(line),
            None => {
                let line = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
                lines.insert(from, Arc::clone(&line));
                let (up, down) = (Arc::clone(&line), Arc::clone(&cable));
                tokio::spawn(answer(up, down, from, Arc::clone(&open)));
                line
            }
        };
        if open.load(Ordering::SeqCst) {
            let _ = line.send_to(&packet[..size], bus).await;
        }
    }
}

async fn answer(
    line: Arc<UdpSocket>,
    cable: Arc<UdpSocket>,
    to: SocketAddr,
    open: Arc<AtomicBool>,
) {
    let mut packet = vec![0; 65536];
    loop {
        // A bus that is down refuses the datagram before, which says nothing about the next.
        if let Ok((size, _)) = line.recv_from(&mut packet).await
            && open.load(Ordering::SeqCst)
        {
            let _ = cable.send_to(&packet[..size], to).await;
        }
    }
}
