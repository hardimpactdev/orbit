//! A small fleet: a root CA, certificates and tickets as the Hub issues them, and running bus servers.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use ed25519_dalek::SigningKey;
use orbit_bus::{Bus, Config, Limits, Quota};
use orbit_bus_client::client::{Connected, Synced};
use orbit_bus_client::link::Tuning;
use orbit_bus_client::{Client, Credentials, Error};
use orbit_bus_proto::directory::{Acl, Directory, Generation, Update};
use orbit_bus_proto::principal::generation_name;
use orbit_bus_proto::ticket::Claims;
use orbit_bus_proto::{Endpoint, Id, Principal};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use rustls::pki_types::CertificateDer;

pub const SOON: Duration = Duration::from_secs(10);

pub struct Fleet {
    pub root: String,
    pub root_der: CertificateDer<'static>,
    issuer: Issuer<'static, KeyPair>,
    pub hub_key: SigningKey,
}

/// A certificate with its key, PEM.
#[derive(Clone)]
pub struct Leaf {
    pub certificate: String,
    pub key: String,
}

impl Leaf {
    pub fn der(&self) -> CertificateDer<'static> {
        use rustls::pki_types::pem::PemObject as _;
        CertificateDer::from_pem_slice(self.certificate.as_bytes()).unwrap()
    }
}

pub fn node(name: &str) -> Principal {
    Principal::Node(name.into())
}

pub fn user(name: &str) -> Principal {
    Principal::ConnUser(name.into())
}

pub fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    since.as_secs().try_into().unwrap()
}

fn params(names: Vec<String>) -> CertificateParams {
    let mut params = CertificateParams::new(names).unwrap();
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    params
}

/// The names in a principal's certificate. Every one also holds this host's addresses, so that nothing but the principal
/// tells a bus server from a node.
fn names(principal: &Principal) -> Vec<String> {
    vec![
        principal.certificate_name().unwrap(),
        "127.0.0.1".into(),
        "localhost".into(),
    ]
}

impl Fleet {
    pub fn new() -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
        let root = params.self_signed(&key).unwrap();
        Self {
            root: root.pem(),
            root_der: root.into(),
            issuer: Issuer::new(params, key),
            hub_key: SigningKey::from_bytes(&[3; 32]),
        }
    }

    pub fn leaf(&self, principal: &Principal) -> Leaf {
        self.leaf_of(principal, &Generation::default())
    }

    pub fn leaf_of(&self, principal: &Principal, generation: &Generation) -> Leaf {
        let key = KeyPair::generate().unwrap();
        let mut names = names(principal);
        names.push(generation_name(generation));
        let certificate = params(names).signed_by(&key, &self.issuer).unwrap();
        Leaf {
            certificate: certificate.pem(),
            key: key.serialize_pem(),
        }
    }

    /// What a node makes with its site's intermediate CA: a leaf for `principal`, and the intermediate that the root
    /// signed.
    pub fn forge(&self, principal: &Principal) -> (Leaf, CertificateDer<'static>) {
        let site_key = KeyPair::generate().unwrap();
        let mut site = CertificateParams::default();
        site.distinguished_name
            .push(DnType::CommonName, "Orbit Node CA c");
        site.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        site.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let intermediate = site.signed_by(&site_key, &self.issuer).unwrap();
        let key = KeyPair::generate().unwrap();
        let leaf = params(names(principal))
            .signed_by(&key, &Issuer::new(site, site_key))
            .unwrap();
        let leaf = Leaf {
            certificate: leaf.pem(),
            key: key.serialize_pem(),
        };
        (leaf, intermediate.into())
    }

    pub fn ticket(&self, user: &str, seconds: i64) -> Vec<u8> {
        ticket_by(&self.hub_key, user, seconds)
    }

    /// A directory that lets each of `principals` do everything.
    pub fn directory(&self, version: u64, principals: &[Principal]) -> Directory {
        let all = Acl {
            publish: vec![">".into()],
            subscribe: vec![">".into()],
            ..Acl::default()
        };
        Directory {
            version,
            principals: principals
                .iter()
                .map(|principal| (principal.clone(), all.clone()))
                .collect::<BTreeMap<_, _>>(),
            hub_keys: BTreeSet::from([self.hub_key.verifying_key().to_bytes()]),
        }
    }

    pub fn bus(&self, limits: Limits) -> Bus {
        let any = "127.0.0.1:0".parse().unwrap();
        Bus::start(&self.config(any), limits).unwrap()
    }

    pub fn config(&self, listen: SocketAddr) -> Config {
        let leaf = self.leaf(&Principal::Bus("one".into()));
        Config {
            certificate: leaf.certificate,
            key: leaf.key,
            root: self.root.clone(),
            listen,
        }
    }

    /// A server at `address`, where another one was until now.
    pub async fn bus_again(&self, address: SocketAddr) -> Bus {
        let started = async {
            loop {
                // The old server's socket may take a moment to go within this process.
                match Bus::start(&self.config(address), limits()) {
                    Ok(bus) => return bus,
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        };
        tokio::time::timeout(SOON, started).await.unwrap()
    }

    pub fn client(&self, credentials: Credentials, endpoints: Vec<Endpoint>) -> Client {
        Client::start(orbit_bus_client::Config {
            endpoints,
            root: self.root.clone(),
            credentials,
            tuning: tuning(),
        })
        .unwrap()
    }

    pub fn start(&self, principal: &Principal, endpoints: Vec<Endpoint>) -> Client {
        self.client(credentials(self.leaf(principal)), endpoints)
    }

    /// A connected client with a certificate.
    pub async fn connect(&self, principal: &Principal, endpoints: Vec<Endpoint>) -> Client {
        let client = self.start(principal, endpoints);
        connected(&client).await;
        client
    }
}

/// A ticket that `key` signs, the Hub's or a stranger's.
pub fn ticket_by(key: &SigningKey, user: &str, seconds: i64) -> Vec<u8> {
    let claims = Claims {
        id: Id([1; 16]),
        user: user.into(),
        generation: [0; 16],
        issued_at: now() - 30,
        expires_at: now() + seconds,
    };
    claims.sign(key)
}

pub fn credentials(leaf: Leaf) -> Credentials {
    Credentials::Certificate {
        certificate: leaf.certificate,
        key: leaf.key,
    }
}

pub fn tuning() -> Tuning {
    Tuning {
        keep_alive: Duration::from_millis(500),
        idle: Duration::from_secs(3),
        ..Tuning::default()
    }
}

/// Short times, so that no test waits for long.
pub fn limits() -> Limits {
    Limits {
        node_grace: Duration::from_millis(400),
        conn_offline_grace: Duration::from_millis(400),
        quota: Quota::CLIENT,
        tuning: tuning(),
        ..Limits::default()
    }
}

/// The addresses of `bus`.
pub fn all(bus: &Bus) -> Vec<Endpoint> {
    vec![Endpoint {
        host: bus.address.ip().to_string(),
        port: bus.address.port(),
    }]
}

pub async fn connected(client: &Client) -> Connected {
    let connected = tokio::time::timeout(SOON, client.connected()).await;
    connected.unwrap_or_else(|_| {
        let status = client.status();
        panic!("not connected: {:?}", status.borrow().last_error)
    })
}

/// Waits until the bus refused the client with `code`.
pub async fn refused(client: &Client, code: &str) {
    let mut status = client.status();
    let refused = status.wait_for(|status| {
        let error = status.last_error.as_ref();
        status.connected.is_none() && error.and_then(Error::code) == Some(code)
    });
    let refused = tokio::time::timeout(SOON, refused).await.is_ok();
    let status = client.status();
    assert!(refused, "not refused with {code}: {:?}", status.borrow());
}

pub async fn sync(hub: &Client, directory: &Directory) {
    let stamp = directory.stamp();
    let update = Update::Snapshot(directory.clone());
    let synced = hub.sync_directory(stamp, &update).await.unwrap();
    assert_eq!(synced, Synced::Holds(stamp), "the bus took the directory");
}

/// Waits until `check` holds.
pub async fn eventually(what: &str, check: impl AsyncFn() -> bool) {
    let held = async {
        while !check().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let waited = tokio::time::timeout(SOON, held).await;
    assert!(waited.is_ok(), "never happened: {what}");
}

pub fn bytes(text: &str) -> Bytes {
    Bytes::copy_from_slice(text.as_bytes())
}

pub fn code_of<T: std::fmt::Debug>(result: Result<T, Error>) -> String {
    let error = result.unwrap_err();
    error
        .code()
        .map_or_else(|| error.to_string(), str::to_owned)
}
