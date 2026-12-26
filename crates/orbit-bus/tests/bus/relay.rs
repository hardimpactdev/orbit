//! The bulk relay inside the bus server.

#[path = "../../../bulk/tests/support/mod.rs"]
mod support;

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use orbit_bulk::code;
use orbit_bulk::identity::Principal as BulkPrincipal;
use orbit_bulk::lane::{self, Path, Server};
use orbit_bulk::rendezvous::{Side, join};
use orbit_bulk::session::BLOCK;
use orbit_bulk::staging::Shelf;
use orbit_bus::{Bus, Config, RelayConfig};
use orbit_bus_proto::Principal;
use rustls::pki_types::PrivatePkcs8KeyDer;
use support::{Folder, content, stage};

use crate::fleet::{Fleet, all, limits};

#[tokio::test(flavor = "multi_thread")]
async fn the_bus_server_relays_a_transfer_between_the_tickets_ends() {
    let (fleet, bulk, dir) = (
        Fleet::new(),
        support::Fleet::new(),
        tempfile::tempdir().unwrap(),
    );
    let any = "127.0.0.1:0".parse().unwrap();
    let key = rcgen::KeyPair::generate().unwrap();
    let relay = orbit_bulk_relay::Config {
        certificate: bulk.certify(&BulkPrincipal::Relay, &key.public_key_pem()),
        key: key.serialize_pem(),
        root: bulk.root.clone(),
        hub_public_key: URL_SAFE_NO_PAD.encode(bulk.hub_key()),
    };
    let leaf = fleet.leaf(&Principal::Bus("one".into()));
    let config = Config {
        certificate: leaf.certificate,
        key: leaf.key,
        root: fleet.root.clone(),
        quic: any,
        wss: any,
        state_dir: dir.path().join("bus"),
        relay: Some(RelayConfig {
            listen: any,
            identity: relay,
        }),
    };
    // The config survives its file.
    let file = dir.path().join("config.json");
    std::fs::write(&file, serde_json::to_vec(&config).unwrap()).unwrap();
    let bus = Bus::start(orbit_bus::read_config(&file).unwrap(), limits())
        .await
        .unwrap();
    let relay = bus.relay.unwrap();

    let source = Folder::new(&dir.path().join("a"));
    let bytes = content(BLOCK * 2 + 3);
    let stored = stage(&source.0, "export-01", &bytes);
    let mut ticket = bulk.ticket("export-01", &stored);
    ticket.relay_endpoints = vec![relay];
    let ticket = bulk.verified(&ticket);

    // Another node, and one that made itself node b's certificate with its own intermediate CA.
    let stranger = bulk.identity(&support::node("c"));
    let error = join(
        relay,
        &ticket,
        Side::Dest,
        &stranger,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(error.map(drop).unwrap_err().code(), Some(code::WRONG_PEER));
    assert!(!forged_handshake(&bulk, relay).await);

    let identity = bulk.identity(&support::node("a"));
    let server = Server::new(support::node("a"), bulk.hub_key(), source);
    tokio::spawn(server.wait_at_relay(relay, ticket.clone(), move || {
        std::future::ready(Ok(identity.clone()))
    }));
    let target = Shelf::new(dir.path().join("b"));
    let (sink, report) = lane::pull(
        &ticket,
        &support::node("b"),
        &stored,
        &bulk.identity(&support::node("b")),
        target.incoming("export-01", stored.clone()).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(report.path, Path::Relay(relay));
    assert_eq!(std::fs::read(sink.path()).unwrap(), bytes);

    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    let shown = hub.inspect().await.unwrap().relay.unwrap();
    assert_eq!(shown.transfers, 1);
    assert!(shown.bytes >= stored.bytes);
    // Nothing but the bus's own folder could hold a byte of it, and that has no file yet.
    assert!(!dir.path().join("bus").exists());
}

/// Whether the relay goes on with a client whose certificate a node's intermediate CA signed.
async fn forged_handshake(bulk: &support::Fleet, relay: std::net::SocketAddr) -> bool {
    use tokio::io::AsyncReadExt as _;
    let (chain, key) = bulk.forge(&support::node("b"));
    let mut roots = rustls::RootCertStore::empty();
    roots.add(bulk.root_der.clone()).unwrap();
    #[expect(deprecated, reason = "the ring provider, as everywhere else")]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_client_auth_cert(chain, PrivatePkcs8KeyDer::from(key).into())
        .unwrap();
    let tcp = tokio::net::TcpStream::connect(relay).await.unwrap();
    let name = BulkPrincipal::Relay.dns_name().try_into().unwrap();
    let connected = tokio_rustls::TlsConnector::from(Arc::new(tls))
        .connect(name, tcp)
        .await;
    let Ok(mut io) = connected else {
        return false;
    };
    // A relay that takes the client waits for its first frame.
    tokio::time::timeout(Duration::from_secs(2), io.read_u8())
        .await
        .is_err()
}
