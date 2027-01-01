//! A real message bus for tests, in the test's own process, at the address of a node in the records. Used by the tests of
//! `orbit-hub-core` and `orbit-hub`.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use orbit_bus::{Bus, Config, Limits};
use orbit_bus_client::{Client, Credentials, link::Tuning};
use orbit_bus_proto::{Endpoint, Principal};
use tokio::net::UdpSocket;
use tokio::task::JoinSet;

use orbit_proto::node_key::{Certify, NodeKey};

use crate::{AppState, bus_link, db, pki};

fn endpoint(address: SocketAddr) -> Endpoint {
    Endpoint {
        host: address.ip().to_string(),
        port: address.port(),
    }
}

/// What the Hub sends a node that runs the bus: a certificate under the fleet's root of this moment. It listens at a
/// port that the system picks at each start.
async fn config(lifetime: TimeDelta) -> Config {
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
        listen: (Ipv4Addr::LOCALHOST, 0).into(),
    }
}

/// A bus that can be down, always reached at the same two addresses: the Hub's and everybody else's. Both stay bound for as long
/// as this lives and carry to wherever the bus listens now, so no other test can get a port that this one counts on. Dropped, it
/// stops and frees them.
pub struct LiveBus {
    bus: Option<Bus>,
    config: Config,
    /// Its address in the records, and where the Hub dials for that.
    recorded: (String, Endpoint),
    /// Where everybody but the Hub reaches the bus.
    pub direct: SocketAddr,
    /// The port where the bus itself listens, another one after each start. 0 while it is down.
    pub port: Arc<AtomicU16>,
    /// The Hub reaches the bus only while this is true. Everybody else reaches it always.
    hub: Arc<AtomicBool>,
    /// What carries to the bus. It ends with this.
    _cables: JoinSet<()>,
}

impl LiveBus {
    /// A bus that did not start yet, at `address` of the records.
    pub async fn down(state: &AppState, address: &str) -> Self {
        let (port, hub) = (Arc::new(AtomicU16::new(0)), Arc::new(AtomicBool::new(true)));
        let mut cables = JoinSet::new();
        let mut cable = async |open: &Arc<AtomicBool>| {
            let cable = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let address = cable.local_addr().unwrap();
            cables.spawn(carry(Arc::new(cable), Arc::clone(&port), Arc::clone(open)));
            address
        };
        let for_hub = cable(&hub).await;
        let direct = cable(&Arc::new(AtomicBool::new(true))).await;
        let recorded = (address.to_owned(), endpoint(for_hub));
        state.bus_link.listens(&recorded.0, recorded.1.clone());
        Self {
            bus: None,
            recorded,
            config: config(TimeDelta::days(1)).await,
            direct,
            port,
            hub,
            _cables: cables,
        }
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

    /// The Hub of `state` finds it too, as one that started again does.
    #[allow(
        dead_code,
        reason = "orbit-hub-core alone starts a second Hub beside a bus"
    )]
    pub fn found_by(&self, state: &AppState) {
        let (address, endpoint) = &self.recorded;
        state.bus_link.listens(address, endpoint.clone());
    }

    /// Gives the bus a new certificate that ends after `lifetime`, for its next start.
    pub async fn lasts(&mut self, lifetime: TimeDelta) {
        self.config = config(lifetime).await;
    }

    pub async fn start(&mut self) {
        assert!(self.bus.is_none(), "it runs already");
        let bus = Bus::start(&self.config, Limits::default()).unwrap();
        self.port.store(bus.address.port(), Ordering::SeqCst);
        self.bus = Some(bus);
    }

    pub async fn stop(&mut self) {
        // Its clients still hear over the cables that it stops.
        self.bus.take().unwrap().stop().await;
        self.port.store(0, Ordering::SeqCst);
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
            endpoints: vec![endpoint(self.direct)],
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

/// Carries datagrams between whoever sends to `cable` and the bus at `port`. It loses them while `open` is false or the bus is
/// down.
async fn carry(cable: Arc<UdpSocket>, port: Arc<AtomicU16>, open: Arc<AtomicBool>) {
    let mut lines: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
    let mut answers = JoinSet::new();
    let mut packet = vec![0; 65536];
    loop {
        let Ok((size, from)) = cable.recv_from(&mut packet).await else {
            continue;
        };
        let bus = port.load(Ordering::SeqCst);
        if bus == 0 || !open.load(Ordering::SeqCst) {
            continue;
        }
        let line = match lines.get(&from) {
            Some(line) => Arc::clone(line),
            None => {
                let line = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
                lines.insert(from, Arc::clone(&line));
                let (up, down) = (Arc::clone(&line), Arc::clone(&cable));
                answers.spawn(answer(up, down, from, Arc::clone(&port), Arc::clone(&open)));
                line
            }
        };
        let _ = line
            .send_to(&packet[..size], (Ipv4Addr::LOCALHOST, bus))
            .await;
    }
}

async fn answer(
    line: Arc<UdpSocket>,
    cable: Arc<UdpSocket>,
    to: SocketAddr,
    port: Arc<AtomicU16>,
    open: Arc<AtomicBool>,
) {
    let mut packet = vec![0; 65536];
    loop {
        // A bus that is down refuses the datagram before, which says nothing about the next. What a former bus still sent is
        // not from the one that runs now.
        if let Ok((size, from)) = line.recv_from(&mut packet).await
            && from.port() == port.load(Ordering::SeqCst)
            && open.load(Ordering::SeqCst)
        {
            let _ = cable.send_to(&packet[..size], to).await;
        }
    }
}
