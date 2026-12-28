//! A real message bus for tests, in the test's own process, at the address of a node in the records. Used by the tests of
//! `orbit-hub-core` and `orbit-hub`.

use std::net::{Ipv4Addr, SocketAddr};

use chrono::{TimeDelta, Utc};
use orbit_bus::{Bus, Config, Limits};
use orbit_bus_client::{Client, Credentials, link::Tuning};
use orbit_bus_proto::{Endpoint, Principal};

use crate::{AppState, pki};

/// A bus that can be down, always at the same port. Dropped, it stops.
pub struct LiveBus {
    bus: Option<Bus>,
    config: Config,
}

impl LiveBus {
    /// A bus that did not start yet, at `address` of the records.
    pub async fn down(state: &AppState, address: &str) -> Self {
        let root = pki::root().await.unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let certificate = pki::issue_bus(
            &root,
            &Principal::Bus("one".into()),
            &["127.0.0.1"],
            &key.public_key_pem(),
            TimeDelta::days(1),
            Utc::now(),
        )
        .unwrap();
        let free = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let live = Self {
            bus: None,
            config: Config {
                certificate,
                key: key.serialize_pem(),
                root: root.certificate,
                listen: free.local_addr().unwrap(),
            },
        };
        state.bus_link.listens(address, live.endpoint());
        live
    }

    pub async fn start(&mut self) {
        // The socket of the one before goes a moment after that one stopped.
        for _ in 0..500 {
            if let Ok(bus) = Bus::start(&self.config, Limits::default()) {
                self.bus = Some(bus);
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the port {} stays taken", self.config.listen);
    }

    pub async fn stop(&mut self) {
        self.bus.take().unwrap().stop().await;
    }

    fn endpoint(&self) -> Endpoint {
        let listen: SocketAddr = self.config.listen;
        Endpoint {
            host: listen.ip().to_string(),
            port: listen.port(),
        }
    }

    pub fn dial(&self, credentials: Credentials) -> Client {
        Client::start(orbit_bus_client::Config {
            endpoints: vec![self.endpoint()],
            root: self.config.root.clone(),
            credentials,
            tuning: Tuning::default(),
        })
        .unwrap()
    }
}
