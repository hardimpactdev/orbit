//! The Hub's end of the bulk lane for tests: it certifies the Mac, signs its tickets and keeps an artifact store on a free
//! loopback port.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ed25519_dalek::SigningKey;
use orbit_agent::lane::{Ask, HubKey, Lane};
use orbit_bulk::Error;
use orbit_bulk::identity::{Identity, NodeKey, Principal};
use orbit_bulk::session::{Depot, Sink};
use orbit_bulk::staging::{Shelf, Stored};
use orbit_bulk::ticket::{Kind, Mode, Ticket, Verified};
use orbit_proto::bulk::{Direction, Reply, Request, SignedTicket};
use rcgen::{
    BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    SubjectPublicKeyInfo,
};

struct Store(Shelf);

impl Depot for Store {
    fn source(&self, ticket: &Verified) -> Result<(File, Stored), Error> {
        self.0.open(&ticket.artifact_id)
    }

    fn sink(&self, ticket: &Verified, stored: &Stored) -> Result<Box<dyn Sink>, Error> {
        let incoming = self.0.incoming(&ticket.artifact_id, stored.clone())?;
        Ok(Box::new(incoming))
    }
}

struct Authority {
    root: String,
    issuer: Issuer<'static, KeyPair>,
    signing: SigningKey,
}

impl Authority {
    /// Certifies `public_key` for `principal`, and answers the certificate and its root.
    fn certify(&self, principal: &Principal, public_key: &str) -> (String, String) {
        let mut leaf = CertificateParams::new(vec![principal.dns_name()]).unwrap();
        leaf.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let public = SubjectPublicKeyInfo::from_pem(public_key).unwrap();
        let certificate = leaf.signed_by(&public, &self.issuer).unwrap().pem();
        (certificate, self.root.clone())
    }
}

pub(super) struct TestHub {
    authority: Arc<Authority>,
    store: Shelf,
    address: std::net::SocketAddr,
    asked: Arc<AtomicUsize>,
}

impl TestHub {
    /// A Hub that serves the store in `dir`.
    pub(super) fn serve(dir: &Path) -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let authority = Arc::new(Authority {
            root: params.self_signed(&key).unwrap().pem(),
            issuer: Issuer::new(params, key),
            signing: SigningKey::from_bytes(&[4; 32]),
        });
        let key = NodeKey::generate().unwrap();
        let (certificate, root) = authority.certify(&Principal::Hub, &key.public_pem());
        let identity: Identity = key.certified(&certificate, &root).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let store = Shelf::new(dir.join("artifacts"));
        let server = orbit_bulk::lane::Server::new(
            Principal::Hub,
            authority.signing.verifying_key().to_bytes(),
            Arc::new(Store(store.clone())),
        );
        orbit_bulk::runtime().spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let identity = move || std::future::ready(Ok(identity.clone()));
            server.listen(listener, identity).await;
        });
        Self {
            authority,
            store,
            address,
            asked: Arc::default(),
        }
    }

    pub(super) fn key(&self) -> [u8; 32] {
        self.authority.signing.verifying_key().to_bytes()
    }

    /// How often a Mac asked for a certificate or a ticket.
    pub(super) fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }

    /// Keeps `bytes` as artifact `name`.
    pub(super) fn keep(&self, name: &str, bytes: &[u8]) -> Stored {
        let draft = self.store.draft(name).unwrap();
        std::fs::write(draft.path(), bytes).unwrap();
        draft.commit(bytes.len() as u64).unwrap()
    }

    /// The content of artifact `name`, once the store holds all of it.
    pub(super) fn kept(&self, name: &str) -> Option<Vec<u8>> {
        let (mut file, _) = self.store.open(name).ok()?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut bytes).unwrap();
        Some(bytes)
    }

    /// The end of the Mac `node`, which pinned `hub_key`, with its files under `state`.
    pub(super) fn lane(&self, node: &str, hub_key: HubKey, state: &Path) -> Arc<Lane> {
        let desk = self.desk(node);
        let ask: Ask = Box::new(move |request| Box::pin(std::future::ready(Ok(desk(request)))));
        Lane::new(node, ask, hub_key, state)
    }

    /// Answers what the Mac `node` asks about the bulk lane, whatever brings it.
    pub(super) fn desk(&self, node: &str) -> impl Fn(Request) -> Reply + Send + Sync + 'static {
        let (authority, store) = (Arc::clone(&self.authority), self.store.clone());
        let (address, asked) = (self.address, Arc::clone(&self.asked));
        let me = Principal::Node(node.to_owned());
        move |request| {
            asked.fetch_add(1, Ordering::SeqCst);
            match request {
                Request::Certify { public_key } => {
                    let (certificate, root) = authority.certify(&me, &public_key);
                    Reply::Certificate { certificate, root }
                }
                Request::Ticket {
                    artifact,
                    direction,
                } => {
                    let (mode, source, dest) = match direction {
                        Direction::Download => (Mode::HubDownload, Principal::Hub, me.clone()),
                        Direction::Upload => (Mode::HubUpload, me.clone(), Principal::Hub),
                    };
                    let kept = store.open(&artifact).ok().map(|(_, stored)| stored);
                    let now = orbit_bulk::now();
                    let ticket = Ticket {
                        v: Ticket::version(),
                        ticket_id: uuid::Uuid::new_v4().simple().to_string(),
                        artifact_id: artifact,
                        kind: Kind::MacosSigning,
                        mode,
                        write_once: false,
                        source,
                        dest,
                        max_bytes: kept.as_ref().map_or(1 << 20, |stored| stored.bytes),
                        sha256: kept.map(|stored| stored.sha256),
                        issued_at: now,
                        expires_at: now + 600,
                        peer_endpoints: vec![address],
                    };
                    Reply::Ticket {
                        ticket: SignedTicket(ticket.sign(&authority.signing)),
                    }
                }
            }
        }
    }
}
