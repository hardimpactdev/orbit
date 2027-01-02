//! A small fleet in the test's own process: a root CA, the Hub's key and route, and real message buses.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use axum::{Json, Router, routing::post};
use ed25519_dalek::SigningKey;
use orbit_ai_forwarder::Uplink;
use orbit_bus::{Bus, Config, Limits};
use orbit_bus_client::client::Serving;
use orbit_bus_client::proto::directory::{Directory, Update};
use orbit_bus_client::proto::{Endpoint, Principal, Refusal, fleet};
use orbit_bus_client::{Client, Credentials, link::Tuning};
use orbit_proto::ask;
use orbit_proto::node_key::{CERTIFY_PATH, Certified, Certify};
use orbit_proto::object::{BUS_MISSING, BusChunk, ReadRequest};
use rcgen::{
    BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    PublicKeyData, SubjectPublicKeyInfo,
};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

pub const SOON: Duration = Duration::from_secs(20);
/// The node's identity, and another one's.
pub const NODE: &str = "3b0f6a52-6f0e-4c1b-9d3a-000000000001";
pub const OTHER: &str = "3b0f6a52-6f0e-4c1b-9d3a-000000000002";

pub struct Fleet {
    root: String,
    issuer: Issuer<'static, KeyPair>,
    pub hub_key: SigningKey,
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The public half of the Hub's `key`, as a node pins it.
pub fn public(key: &SigningKey) -> [u8; 32] {
    key.verifying_key().to_bytes()
}

impl Fleet {
    pub fn new() -> Arc<Self> {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
        let root = params.self_signed(&key).unwrap().pem();
        Arc::new(Self {
            root,
            issuer: Issuer::new(params, key),
            hub_key: SigningKey::from_bytes(&[7; 32]),
        })
    }

    /// A certificate for `principal` over `key` that ends at Unix time `ends`.
    fn certify(&self, principal: &Principal, key: &impl PublicKeyData, ends: i64) -> String {
        let names = vec![principal.certificate_name().unwrap(), "127.0.0.1".into()];
        let mut params = CertificateParams::new(names).unwrap();
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let epoch = rcgen::date_time_ymd(1970, 1, 1);
        params.not_before = epoch + Duration::from_secs((now() - 3600).try_into().unwrap());
        params.not_after = epoch + Duration::from_secs(ends.try_into().unwrap());
        params.signed_by(key, &self.issuer).unwrap().pem()
    }

    fn own(&self, principal: &Principal) -> (String, String) {
        let key = KeyPair::generate().unwrap();
        let certificate = self.certify(principal, &key, now() + 3600);
        (certificate, key.serialize_pem())
    }

    /// A bus called `id` at `listen`, once that is free.
    pub async fn bus(&self, id: &str, listen: SocketAddr) -> Bus {
        let (certificate, key) = self.own(&Principal::Bus(id.into()));
        let config = Config {
            certificate,
            key,
            root: self.root.clone(),
            listen,
        };
        let started = async {
            loop {
                match Bus::start(&config, Limits::default()) {
                    Ok(bus) => return bus,
                    // The socket of the one before goes a moment after that one stopped.
                    Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        };
        tokio::time::timeout(SOON, started).await.unwrap()
    }

    pub async fn any_bus(&self, id: &str) -> Bus {
        self.bus(id, "127.0.0.1:0".parse().unwrap()).await
    }

    fn dial(&self, principal: &Principal, bus: &Bus) -> Client {
        self.dial_at(principal, endpoint(bus))
    }

    fn dial_at(&self, principal: &Principal, bus: Endpoint) -> Client {
        let (certificate, key) = self.own(principal);
        Client::start(orbit_bus_client::Config {
            endpoints: vec![bus],
            root: self.root.clone(),
            credentials: Credentials::Certificate { certificate, key },
            tuning: Tuning::default(),
        })
        .unwrap()
    }

    /// The Hub on `bus`, which lets both nodes in from then on.
    pub async fn hub(&self, bus: &Bus) -> Client {
        let hub = self.dial(&Principal::Hub, bus);
        self.admit(&hub).await;
        hub
    }

    /// Has the bus that `hub` is on let both nodes in. A bus that starts knows nobody.
    async fn admit(&self, hub: &Client) {
        let node = |id: &str| {
            let acl = fleet::node_acl(id).unwrap();
            (Principal::Node(id.into()), acl)
        };
        let directory = Directory {
            version: 1,
            principals: BTreeMap::from([node(NODE), node(OTHER)]),
            hub_keys: BTreeSet::new(),
        };
        let stamp = directory.stamp();
        hub.sync_directory(stamp, &Update::Snapshot(directory))
            .await
            .unwrap();
    }

    /// A connected node with a certificate of its own.
    pub async fn node(&self, bus: &Bus) -> Client {
        let node = self.dial(&Principal::Node(NODE.into()), bus);
        tokio::time::timeout(SOON, node.connected()).await.unwrap();
        node
    }
}

/// One bus with a Hub that a test plays, and one node.
pub struct Line {
    pub fleet: Arc<Fleet>,
    bus: Option<Bus>,
    address: SocketAddr,
    pub hub: Client,
    pub node: Client,
    /// What the Hub answers. Dropped, it answers nothing.
    serving: Vec<Serving>,
}

// The library's tests need less of it than the binary's.
#[allow(dead_code)]
impl Line {
    pub async fn start() -> Self {
        let fleet = Fleet::new();
        let bus = fleet.any_bus("one").await;
        let hub = fleet.hub(&bus).await;
        let node = fleet.node(&bus).await;
        Self {
            address: bus.address,
            bus: Some(bus),
            fleet,
            hub,
            node,
            serving: Vec::new(),
        }
    }

    pub fn uplink(&self) -> Uplink {
        Uplink::over_bus(self.node.clone(), NODE)
    }

    /// The node's connection, as the agent follows it.
    pub fn connection(&self) -> orbit_ai_forwarder::Connection {
        orbit_ai_forwarder::bus_connection(&self.node, |_| {})
    }

    /// As [`Self::connection`], with the Hub at its other end.
    pub fn reach(&self) -> orbit_ai_forwarder::Connection {
        orbit_ai_forwarder::bus_reach(&self.node)
    }

    /// Opens a connection of its own each time.
    pub fn dial(&self) -> orbit_ai_forwarder::Dial {
        let (fleet, bus) = (Arc::clone(&self.fleet), at(self.address));
        Arc::new(move || {
            let client = fleet.dial_at(&Principal::Node(NODE.into()), bus.clone());
            Box::pin(async move {
                client.connected().await;
                Ok(Uplink::over_bus(client, NODE))
            })
        })
    }

    /// The Hub answers `what` with `answer` from now on.
    pub async fn answer(
        &mut self,
        what: &str,
        answer: impl Fn(&[u8]) -> Result<Vec<u8>, Refusal> + Send + Sync + 'static,
    ) {
        let subject = fleet::to_hub(what, NODE);
        let serving = self.hub.serve_calls(&subject, move |request| {
            let answer = answer(&request.payload).map(Into::into);
            async move { answer }
        });
        self.serving.push(serving.await.unwrap());
    }

    /// The Hub keeps object `name` with `chunks` for the node. What it calls the place of a chunk is nobody else's business.
    pub async fn keeps(&mut self, name: &str, chunks: Vec<Vec<u8>>) {
        let name = name.to_owned();
        let place = |at: usize| u64::MAX - 7 * at as u64;
        let answer = move |request: &[u8]| {
            let request: ReadRequest = serde_json::from_slice(request).unwrap();
            if request.name != name {
                return Err(Refusal::new(BUS_MISSING, "synthetic"));
            }
            let at = match request.after {
                0 => 0,
                after => (0..chunks.len()).find(|at| place(*at) == after).unwrap() + 1,
            };
            let chunk = chunks.get(at).map(|bytes| BusChunk {
                seq: place(at),
                bytes: bytes.clone().into(),
            });
            Ok(BusChunk::encode(chunk.as_ref()).into())
        };
        self.answer(ask::OBJECT, answer).await;
    }

    /// The Hub answers nothing any more.
    pub fn silence(&mut self) {
        self.serving.clear();
    }

    /// The Hub says that something changed.
    pub async fn notify(&self, notice: fleet::Notice) {
        let subject = notice.subject(NODE);
        self.hub
            .publish(&subject, Default::default())
            .await
            .unwrap();
    }

    /// Another Hub process takes the place of the one before. The node's connection stays, and nothing is answered yet.
    pub async fn replace_hub(&mut self) {
        self.silence();
        let bus = self.bus.as_ref().unwrap();
        self.hub = self.fleet.hub(bus).await;
    }

    /// Nobody is connected any more.
    pub async fn cut(&mut self) {
        self.bus.take().unwrap().stop().await;
        let mut status = self.node.status();
        let gone = status.wait_for(|status| status.connected.is_none());
        tokio::time::timeout(SOON, gone).await.unwrap().unwrap();
    }

    /// The bus is there again, and both ends come back by themselves.
    pub async fn mend(&mut self) {
        self.bus = Some(self.fleet.bus("one", self.address).await);
        let back = async {
            self.hub.connected().await;
            self.fleet.admit(&self.hub).await;
            self.node.connected().await;
        };
        tokio::time::timeout(SOON, back).await.unwrap();
    }
}

fn at(address: SocketAddr) -> Endpoint {
    Endpoint {
        host: address.ip().to_string(),
        port: address.port(),
    }
}

pub fn endpoint(bus: &Bus) -> Endpoint {
    at(bus.address)
}

/// What the Hub's HTTP knows and does.
pub struct Desk {
    fleet: Arc<Fleet>,
    /// The public half of the node's key in the records.
    node_key: String,
    /// The key it signs with.
    pub signs: Mutex<SigningKey>,
    pub endpoints: Mutex<Vec<String>>,
    /// How long its certificates last, in seconds.
    pub lifetime: AtomicI64,
    /// The questions that counted, and all of them as they came.
    pub certified: AtomicUsize,
    pub asked: Mutex<Vec<String>>,
}

/// The Hub's route for certificates. It goes away with [`Self::stop`].
pub struct Http {
    pub desk: Arc<Desk>,
    pub url: String,
    server: JoinHandle<()>,
}

impl Http {
    pub async fn start(fleet: &Arc<Fleet>, node_key: String, buses: &[&Bus]) -> Self {
        let desk = Arc::new(Desk {
            fleet: Arc::clone(fleet),
            node_key,
            signs: Mutex::new(fleet.hub_key.clone()),
            endpoints: Mutex::new(buses.iter().map(|bus| endpoint(bus).to_string()).collect()),
            lifetime: AtomicI64::new(3600),
            certified: AtomicUsize::new(0),
            asked: Mutex::default(),
        });
        let answers = Arc::clone(&desk);
        let route = post(move |body: String| async move { answers.answer(&body) });
        let app = Router::new().route(CERTIFY_PATH, route);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { desk, url, server }
    }

    pub async fn stop(self) {
        self.server.abort();
        let _ = self.server.await;
    }
}

impl Desk {
    pub fn asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }

    pub fn certified(&self) -> usize {
        self.certified.load(Ordering::SeqCst)
    }

    /// As `node:bus-certificate` answers.
    fn answer(&self, body: &str) -> (StatusCode, Json<Value>) {
        self.asked.lock().unwrap().push(body.to_owned());
        let request: Certify = serde_json::from_str(body).unwrap();
        if request.node != NODE || !request.verify(&self.node_key, now()) {
            return (StatusCode::FORBIDDEN, Json(json!({"error": {}})));
        }
        let expires_at = now() + self.lifetime.load(Ordering::SeqCst);
        let key = SubjectPublicKeyInfo::from_pem(&request.public_key).unwrap();
        let principal = Principal::Node(request.node.clone());
        let certified = Certified {
            certificate: self.fleet.certify(&principal, &key, expires_at),
            root: self.fleet.root.clone(),
            endpoints: self.endpoints.lock().unwrap().clone(),
            expires_at,
            signature: String::new(),
        }
        .sign(&self.signs.lock().unwrap(), &request);
        self.certified.fetch_add(1, Ordering::SeqCst);
        (StatusCode::OK, Json(json!({"data": certified})))
    }
}

/// Waits until `check` holds.
pub async fn eventually(what: &str, check: impl Fn() -> bool) {
    let held = async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let waited = tokio::time::timeout(SOON, held).await;
    assert!(waited.is_ok(), "never happened: {what}");
}

/// Everything that is logged on this thread while the guard lives, at every level.
pub fn logs() -> (Arc<Mutex<Vec<u8>>>, tracing::subscriber::DefaultGuard) {
    #[derive(Clone)]
    struct Log(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, part: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(part);
            Ok(part.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    // While there is one subscriber alone, whatever another test's thread reaches first counts as logged by nobody.
    static SECOND: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    SECOND.get_or_init(|| tracing::Dispatch::new(tracing_subscriber::registry()));
    let log = Log(Arc::default());
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    (log.0, tracing::subscriber::set_default(subscriber))
}
