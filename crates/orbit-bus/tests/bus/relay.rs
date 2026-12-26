//! The bulk relay inside the bus server.

#[path = "../../../bulk/tests/support/mod.rs"]
mod support;

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use orbit_bulk::code;
use orbit_bulk::identity::{Identity, NodeKey, Principal as BulkPrincipal};
use orbit_bulk::lane::{self, Path, Server};
use orbit_bulk::net::BoxIo;
use orbit_bulk::rendezvous::{Side, join};
use orbit_bulk::session::BLOCK;
use orbit_bulk::staging::Shelf;
use orbit_bulk::ticket::Verified;
use orbit_bus::{Bus, Config, RelayConfig};
use orbit_bus_client::Client;
use orbit_bus_proto::Principal;
use orbit_bus_proto::directory::{CertificateDigest, Directory};
use rustls::pki_types::PrivatePkcs8KeyDer;
use sha2::{Digest as _, Sha256};
use support::{Folder, content, stage};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::fleet::{Fleet, SOON, all, eventually, limits, node, sync};

/// A bus server with a relay, and its Hub. Both fleets' Hubs sign with one key.
struct Relayed {
    fleet: Fleet,
    bulk: support::Fleet,
    dir: tempfile::TempDir,
    bus: Bus,
    hub: Client,
}

impl Relayed {
    async fn start(directory: impl FnOnce(&Fleet) -> Directory) -> Self {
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
            // The directory's keys count, not this one.
            hub_public_key: URL_SAFE_NO_PAD.encode([1; 32]),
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
        let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
        sync(&hub, &directory(&fleet)).await;
        Self {
            fleet,
            bulk,
            dir,
            bus,
            hub,
        }
    }

    /// Node `name` as the relay sees it, and its certificate's digest.
    fn end(&self, name: &str) -> (Identity, CertificateDigest) {
        use rustls::pki_types::{CertificateDer, pem::PemObject as _};
        let key = NodeKey::generate().unwrap();
        let certificate = self.bulk.certify(&support::node(name), &key.public_pem());
        let der = CertificateDer::from_pem_slice(certificate.as_bytes()).unwrap();
        let identity = key.certified(&certificate, &self.bulk.root).unwrap();
        (identity, Sha256::digest(&der).into())
    }

    fn ticket(&self, id: &str) -> Verified {
        let stored = orbit_bulk::staging::Stored {
            sha256: "a".repeat(64),
            bytes: 1 << 20,
        };
        self.bulk.verified(&self.bulk.ticket(id, &stored))
    }

    /// A transfer from a to b that both ends joined and that has begun.
    async fn transfer(&self, ticket: &Verified, a: &Identity, b: &Identity) -> [BoxIo; 2] {
        let relay = self.bus.relay.unwrap();
        let (source, dest) = tokio::join!(
            join(relay, ticket, Side::Source, a, SOON),
            join(relay, ticket, Side::Dest, b, SOON),
        );
        let (mut source, mut dest) = (source.unwrap(), dest.unwrap());
        source.write_all(b"begun").await.unwrap();
        source.flush().await.unwrap();
        let mut begun = [0; 5];
        dest.read_exact(&mut begun).await.unwrap();
        assert_eq!(&begun, b"begun", "the relay copies");
        [source, dest]
    }

    async fn at_the_relay(&self) -> (u32, u32) {
        let relay = self.hub.inspect().await.unwrap().relay.unwrap();
        (relay.waiting, relay.active)
    }
}

/// Reads until the end of `io`, which must come soon and bring nothing.
async fn ends(io: &mut BoxIo) {
    let read = tokio::time::timeout(SOON, io.read_u8()).await;
    let read = read.expect("the connection ends");
    assert!(read.is_err(), "a byte arrived");
}

/// The bus answers a directory that revokes an end of a transfer only once the relay carries none of it, whether it runs
/// or its source still waits. Nothing of the kind begins again, and other nodes go on.
#[tokio::test(flavor = "multi_thread")]
async fn the_relay_follows_the_directory() {
    type Change = fn(&mut Directory, CertificateDigest);
    let changes: [(Change, &str); 3] = [
        (
            |directory, _| drop(directory.principals.remove(&node("b"))),
            code::WRONG_PEER,
        ),
        (
            |directory, own| directory.revoked_certificates = [own].into(),
            code::WRONG_PEER,
        ),
        (
            |directory, _| directory.hub_keys = [[1; 32]].into(),
            code::TICKET_INVALID,
        ),
    ];
    for (n, (change, expected)) in changes.into_iter().enumerate() {
        let names = ["a", "b", "c"].map(node);
        let at = Relayed::start(|fleet| fleet.directory(1, &names)).await;
        let relay = at.bus.relay.unwrap();
        let ((a, revoked), (b, _), (other, _)) = (at.end("a"), at.end("b"), at.end("a"));
        let ticket = at.ticket("runs");
        let [mut source, mut dest] = at.transfer(&ticket, &a, &b).await;
        let kept = at.ticket("kept");
        let [mut other_source, mut other_dest] = at.transfer(&kept, &other, &b).await;
        let (parked, parked_as) = (at.ticket("waits"), a.clone());
        let waits = tokio::spawn(async move {
            let joined = join(relay, &parked, Side::Source, &parked_as, SOON).await;
            joined.map(drop)
        });
        eventually("the source waits", async || {
            at.at_the_relay().await == (1, 2)
        })
        .await;

        let mut directory = at.fleet.directory(2, &names);
        change(&mut directory, revoked);
        sync(&at.hub, &directory).await;
        // A revoked certificate is one node's alone; the other two changes concern every transfer here.
        let left = u32::from(n == 1);
        assert_eq!(at.at_the_relay().await, (0, left), "change {n}");
        ends(&mut source).await;
        ends(&mut dest).await;
        waits.await.unwrap().unwrap_err();
        if left == 1 {
            other_source.write_all(b"!").await.unwrap();
            other_source.flush().await.unwrap();
            assert_eq!(other_dest.read_u8().await.unwrap(), b'!');
        }
        let again = join(relay, &at.ticket("again"), Side::Source, &a, SOON).await;
        assert_eq!(again.map(drop).unwrap_err().code(), Some(expected));
    }
}

/// The server's end is the end of every transfer, also of one that only waits, and of handshakes.
#[tokio::test(flavor = "multi_thread")]
async fn no_transfer_outlives_the_server() {
    for stopped in [true, false] {
        let at = Relayed::start(|fleet| fleet.directory(1, &["a", "b"].map(node))).await;
        let relay = at.bus.relay.unwrap();
        let ((a, _), (b, _)) = (at.end("a"), at.end("b"));
        let [mut source, mut dest] = at.transfer(&at.ticket("runs"), &a, &b).await;
        let parked = at.ticket("waits");
        let waits = tokio::spawn(async move {
            let joined = join(relay, &parked, Side::Source, &a, SOON).await;
            joined.map(drop)
        });
        eventually("the source waits", async || {
            at.at_the_relay().await == (1, 1)
        })
        .await;
        let mut silent = tokio::net::TcpStream::connect(relay).await.unwrap();
        if stopped {
            tokio::time::timeout(SOON, at.bus.stop()).await.unwrap();
        } else {
            drop(at.bus);
        }
        let soon = Duration::from_secs(2);
        let ended = tokio::time::timeout(soon, async {
            ends(&mut source).await;
            ends(&mut dest).await;
            waits.await.unwrap().unwrap_err();
            silent.read_u8().await.unwrap_err();
        });
        ended.await.unwrap();
        eventually("the port is closed", async || {
            tokio::net::TcpStream::connect(relay).await.is_err()
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_bus_server_relays_a_transfer_between_the_tickets_ends() {
    let Relayed {
        bulk,
        dir,
        bus,
        hub,
        fleet: _fleet,
    } = Relayed::start(|fleet| fleet.directory(1, &["a", "b"].map(node))).await;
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

    let shown = hub.inspect().await.unwrap().relay.unwrap();
    assert_eq!(shown.transfers, 1);
    assert!(shown.bytes >= stored.bytes);
    // The server writes nothing but its directory.
    let written = std::fs::read_dir(dir.path().join("bus")).unwrap();
    let written: Vec<_> = written.map(|file| file.unwrap().file_name()).collect();
    assert_eq!(written, ["directory"]);
}

/// Whether the relay goes on with a client whose certificate a node's intermediate CA signed.
async fn forged_handshake(bulk: &support::Fleet, relay: std::net::SocketAddr) -> bool {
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
