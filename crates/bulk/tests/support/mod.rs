//! A small fleet for tests: a root CA, an identity per principal, signed tickets and staged artifacts.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ed25519_dalek::SigningKey;
use orbit_bulk::Error;
use orbit_bulk::identity::{Identity, NodeKey, Principal};
use orbit_bulk::lane::Server;
use orbit_bulk::session::{Block, Depot, Sink};
use orbit_bulk::staging::{Shelf, Stored};
use orbit_bulk::ticket::{Kind, Mode, Ticket, Verified};
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};
use tokio::net::{TcpListener, TcpStream};

pub struct Fleet {
    root: String,
    issuer: Issuer<'static, KeyPair>,
    pub hub: SigningKey,
}

impl Fleet {
    pub fn new() -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        let root = params.self_signed(&key).unwrap().pem();
        Self {
            root,
            issuer: Issuer::new(params, key),
            hub: SigningKey::from_bytes(&[3; 32]),
        }
    }

    pub fn hub_key(&self) -> [u8; 32] {
        self.hub.verifying_key().to_bytes()
    }

    /// The certificate for the public key in `pem`, the way the Hub issues it.
    pub fn certify(&self, principal: &Principal, pem: &str) -> String {
        let mut params = CertificateParams::new(vec![principal.dns_name()]).unwrap();
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let public = rcgen::SubjectPublicKeyInfo::from_pem(pem).unwrap();
        params.signed_by(&public, &self.issuer).unwrap().pem()
    }

    pub fn identity(&self, principal: &Principal) -> Identity {
        let key = NodeKey::generate().unwrap();
        key.certified(&self.certify(principal, &key.public_pem()), &self.root)
            .unwrap()
    }

    /// A ticket from node `a` to node `b` for `stored`.
    pub fn ticket(&self, artifact: &str, stored: &Stored) -> Ticket {
        let now = orbit_bulk::now();
        Ticket {
            v: Ticket::version(),
            ticket_id: format!("ticket-{artifact}"),
            artifact_id: artifact.into(),
            kind: Kind::InstanceExport,
            mode: Mode::PeerPull,
            write_once: false,
            source: node("a"),
            dest: node("b"),
            sha256: Some(stored.sha256.clone()),
            max_bytes: stored.bytes,
            issued_at: now,
            expires_at: now + 600,
            peer_endpoints: Vec::new(),
            relay_endpoints: Vec::new(),
        }
    }

    pub fn verified(&self, ticket: &Ticket) -> Verified {
        Verified::check(&ticket.sign(&self.hub), &self.hub_key(), orbit_bulk::now()).unwrap()
    }
}

pub fn node(name: &str) -> Principal {
    Principal::Node(name.into())
}

pub fn content(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 / 7 % 251) as u8).collect()
}

/// Stages `bytes` as artifact `name`.
pub fn stage(shelf: &Shelf, name: &str, bytes: &[u8]) -> Stored {
    let draft = shelf.draft(name).unwrap();
    std::fs::write(draft.path(), bytes).unwrap();
    draft.commit(bytes.len() as u64).unwrap()
}

/// Serves and takes artifacts under one folder.
pub struct Folder(pub Shelf);

impl Folder {
    pub fn new(path: &Path) -> Arc<Self> {
        Arc::new(Self(Shelf::new(path.to_owned())))
    }
}

impl Depot for Folder {
    fn source(&self, ticket: &Verified) -> Result<(std::fs::File, Stored), Error> {
        self.0.open(&ticket.artifact_id)
    }
    fn sink(&self, ticket: &Verified, stored: &Stored) -> Result<Box<dyn Sink>, Error> {
        Ok(Box::new(
            self.0.incoming(&ticket.artifact_id, stored.clone())?,
        ))
    }
}

/// Runs a listener for `me` and answers its address.
pub async fn listen(fleet: &Fleet, me: Principal, depot: Arc<dyn Depot>) -> SocketAddr {
    let identity = fleet.identity(&me);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = Server::new(me, fleet.hub_key(), depot);
    tokio::spawn(server.listen(listener, move || std::future::ready(Ok(identity.clone()))));
    address
}

/// A TCP path to `to` that breaks each of its first connections after `budgets` bytes toward the client.
pub async fn flaky(to: SocketAddr, budgets: Vec<u64>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut budgets = budgets.into_iter();
        while let Ok((mut near, _)) = listener.accept().await {
            let budget = budgets.next().unwrap_or(u64::MAX);
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt as _;
                let mut far = TcpStream::connect(to).await.unwrap();
                let (mut far_read, mut far_write) = far.split();
                let (mut near_read, mut near_write) = near.split();
                let mut limited = (&mut far_read).take(budget);
                tokio::select! {
                    _ = tokio::io::copy(&mut limited, &mut near_write) => {}
                    _ = tokio::io::copy(&mut near_read, &mut far_write) => {}
                }
            });
        }
    });
    address
}

/// Counts what a sink takes, to see how far a source ran ahead.
pub struct Slow {
    pub taken: Arc<AtomicU64>,
    pub delay: std::time::Duration,
}

impl Sink for Slow {
    fn offset(&self) -> u64 {
        self.taken.load(Ordering::SeqCst)
    }
    fn accept(&mut self, block: Block) -> Result<(), Error> {
        std::thread::sleep(self.delay);
        self.taken
            .fetch_add(block.bytes.len() as u64, Ordering::SeqCst);
        Ok(())
    }
    fn finish(&mut self) -> Result<(), Error> {
        Ok(())
    }
}
