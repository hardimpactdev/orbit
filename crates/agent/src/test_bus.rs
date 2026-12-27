//! A small fleet for tests: a root CA, a running bus, and a Hub that certifies one node over HTTP and answers its asks. The
//! agent under test connects as it does in production.
#![allow(
    dead_code,
    reason = "the library, the binary and the integration tests each use a part"
)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use bytes::Bytes;
use ed25519_dalek::SigningKey;
use orbit_bus_client::client::{LogReader, Serving};
use orbit_bus_client::link::Tuning;
use orbit_bus_client::{Client, Config, Credentials, Error};
use orbit_bus_proto::directory::{Directory, Update};
use orbit_bus_proto::fleet::{self, Notice};
use orbit_bus_proto::{Principal, Refusal};
use orbit_proto::node_key::{CERTIFY_PATH, Certified, Certify, NodeKey};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, PublicKeyData};
use serde_json::{Value, json};

use crate::bus::{Bus, Settings};
use crate::lane::HubKey;

pub const SOON: Duration = Duration::from_secs(15);

/// Waits until `done` holds.
pub async fn within(mut done: impl FnMut() -> bool) {
    let wait = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(SOON, wait)
        .await
        .expect("it happens soon");
}

type Answers = Arc<Mutex<HashMap<String, Box<dyn FnMut(Value) -> Result<Value, Refusal> + Send>>>>;

struct Authority {
    root: String,
    issuer: Issuer<'static, KeyPair>,
    node: String,
    node_key: String,
    hub_key: SigningKey,
    endpoints: Mutex<Vec<String>>,
    certified: AtomicUsize,
}

impl Authority {
    fn certify(&self, principal: &Principal, key: &impl PublicKeyData) -> String {
        let names = vec![
            principal.certificate_name().unwrap(),
            "127.0.0.1".to_owned(),
        ];
        let mut params = CertificateParams::new(names).unwrap();
        params.extended_key_usages = vec![
            rcgen::ExtendedKeyUsagePurpose::ServerAuth,
            rcgen::ExtendedKeyUsagePurpose::ClientAuth,
        ];
        params.signed_by(key, &self.issuer).unwrap().pem()
    }

    fn leaf(&self, principal: &Principal) -> (String, String) {
        let key = KeyPair::generate().unwrap();
        (self.certify(principal, &key), key.serialize_pem())
    }
}

async fn certify(
    State(authority): State<Arc<Authority>>,
    Json(request): Json<Certify>,
) -> Result<Json<Value>, StatusCode> {
    let now = chrono::Utc::now().timestamp();
    if request.node != authority.node || !request.verify(&authority.node_key, now) {
        return Err(StatusCode::FORBIDDEN);
    }
    authority.certified.fetch_add(1, Ordering::SeqCst);
    let key = rcgen::SubjectPublicKeyInfo::from_pem(&request.public_key).unwrap();
    let certified = Certified {
        certificate: authority.certify(&Principal::Node(request.node.clone()), &key),
        root: authority.root.clone(),
        endpoints: authority.endpoints.lock().unwrap().clone(),
        expires_at: now + 600,
        signature: String::new(),
    }
    .sign(&authority.hub_key, &request);
    Ok(Json(json!({"data": certified})))
}

/// The Hub's end of a bus.
struct Hub {
    client: Client,
    _serving: Serving,
}

pub struct Fleet {
    authority: Arc<Authority>,
    key: Arc<NodeKey>,
    pub hub_key: SigningKey,
    bus: Option<orbit_bus::Bus>,
    hub: Mutex<Option<Hub>>,
    answers: Answers,
    /// Every ask the Hub got, by its name.
    asked: Arc<Mutex<Vec<(String, Value)>>>,
    dir: tempfile::TempDir,
    url: String,
    http: tokio::task::JoinHandle<()>,
}

impl Fleet {
    /// A fleet of the Hub and `node`.
    pub async fn new(node: &str) -> Self {
        orbit_http::ensure_crypto_provider();
        let root_key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
        let root = params.self_signed(&root_key).unwrap().pem();
        let key = Arc::new(NodeKey::generate().unwrap());
        let authority = Arc::new(Authority {
            root,
            issuer: Issuer::new(params, root_key),
            node: node.to_owned(),
            node_key: key.public(),
            hub_key: SigningKey::from_bytes(&[3; 32]),
            endpoints: Mutex::default(),
            certified: AtomicUsize::new(0),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new()
            .route(CERTIFY_PATH, axum::routing::post(certify))
            .with_state(Arc::clone(&authority));
        let mut fleet = Self {
            authority,
            key,
            hub_key: SigningKey::from_bytes(&[3; 32]),
            bus: None,
            hub: Mutex::default(),
            answers: Arc::default(),
            asked: Arc::default(),
            dir: tempfile::tempdir().unwrap(),
            url,
            http: tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
        };
        fleet.on("echo", |question| Ok(json!(question.to_string())));
        fleet.on("denied", |_| Err(Refusal::new("test.denied", "no")));
        let mut first = true;
        fleet.on("later", move |_| {
            if std::mem::take(&mut first) {
                return Err(Refusal::new("hub.not_ready", "not yet"));
            }
            Ok(json!("ready"))
        });
        fleet.start_bus().await;
        fleet
    }

    /// What the Hub answers to `what` from now on.
    pub fn on(
        &self,
        what: &str,
        answer: impl FnMut(Value) -> Result<Value, Refusal> + Send + 'static,
    ) {
        let mut answers = self.answers.lock().unwrap();
        answers.insert(what.to_owned(), Box::new(answer));
    }

    /// The questions of the kind `what` the Hub got so far.
    pub fn asked(&self, what: &str) -> Vec<Value> {
        let asked = self.asked.lock().unwrap();
        let kind = asked.iter().filter(|(name, _)| name == what);
        kind.map(|(_, question)| question.clone()).collect()
    }

    async fn start_bus(&mut self) {
        let (certificate, key) = self.authority.leaf(&Principal::Bus("one".into()));
        let bus = orbit_bus::Bus::start(
            &orbit_bus::Config {
                certificate,
                key,
                root: self.authority.root.clone(),
                listen: "127.0.0.1:0".parse().unwrap(),
            },
            orbit_bus::Limits::default(),
        )
        .unwrap();
        *self.authority.endpoints.lock().unwrap() = vec![format!("quic://{}", bus.address)];
        self.bus = Some(bus);
        self.start_hub().await;
    }

    async fn start_hub(&self) {
        let (certificate, key) = self.authority.leaf(&Principal::Hub);
        let client = Client::start(Config {
            endpoints: vec![self.endpoints()[0].parse().unwrap()],
            root: self.authority.root.clone(),
            credentials: Credentials::Certificate { certificate, key },
            tuning: Tuning::default(),
        })
        .unwrap();
        let (answers, asked) = (Arc::clone(&self.answers), Arc::clone(&self.asked));
        let serving = client
            .serve_calls("hub.*.*", move |request| {
                let what = request.subject.split('.').nth(1).unwrap().to_owned();
                let question: Value = serde_json::from_slice(&request.payload).unwrap();
                asked.lock().unwrap().push((what.clone(), question.clone()));
                let answer = match answers.lock().unwrap().get_mut(&what) {
                    Some(answer) => answer(question),
                    None => Err(Refusal::new("hub.not_ready", "nobody answers this")),
                };
                std::future::ready(answer.map(|answer| Bytes::from(answer.to_string())))
            })
            .await
            .unwrap();
        let node = &self.authority.node;
        let directory = Directory {
            version: 1,
            principals: BTreeMap::from([(
                Principal::Node(node.clone()),
                fleet::node_acl(node).unwrap_or_default(),
            )]),
            hub_keys: BTreeSet::from([self.hub_key.verifying_key().to_bytes()]),
        };
        let update = Update::Snapshot(directory.clone());
        client
            .sync_directory(directory.stamp(), &update)
            .await
            .unwrap();
        *self.hub.lock().unwrap() = Some(Hub {
            client,
            _serving: serving,
        });
    }

    /// The Hub's connection.
    pub fn hub(&self) -> Client {
        self.hub.lock().unwrap().as_ref().unwrap().client.clone()
    }

    /// The Hub leaves the bus and comes back as another process.
    pub async fn restart_hub(&self) {
        self.stop_hub().await;
        self.start_hub().await;
    }

    /// The Hub leaves the bus.
    pub async fn stop_hub(&self) {
        let old = self.hub.lock().unwrap().take();
        if let Some(old) = old {
            old.client.close().await;
        }
    }

    /// The bus stops, and another one starts elsewhere with the Hub on it.
    pub async fn move_bus(&mut self) {
        self.stop_hub().await;
        if let Some(bus) = self.bus.take() {
            bus.stop().await;
        }
        self.start_bus().await;
    }

    pub fn stop_http(&self) {
        self.http.abort();
    }

    /// Where the bus is now.
    pub fn endpoints(&self) -> Vec<String> {
        self.authority.endpoints.lock().unwrap().clone()
    }

    /// How many certificates the Hub gave.
    pub fn certificates(&self) -> usize {
        self.authority.certified.load(Ordering::SeqCst)
    }

    pub fn settings(&self) -> Settings {
        Settings {
            hub_url: self.url.clone(),
            node: self.authority.node.clone(),
            key: Arc::clone(&self.key),
            hub_key: HubKey::new(Some(self.hub_key.verifying_key().to_bytes())),
            file: self.dir.path().join("state/bus.json"),
            fleet_root: None,
        }
    }

    /// The agent's connection of the node.
    pub fn agent(&self) -> Bus {
        Bus::start(self.settings()).unwrap()
    }

    /// Waits until `bus` reaches the Hub on the present bus.
    pub async fn reached(&self, bus: &Bus) {
        within(|| bus.endpoints() == self.endpoints() && *bus.hub().borrow()).await;
    }

    /// Calls the node, again while it does not serve yet.
    pub async fn call(&self, what: &str, payload: impl Into<Bytes>) -> Result<Bytes, Error> {
        let (payload, subject) = (payload.into(), fleet::to_node(&self.authority.node, what));
        let started = tokio::time::Instant::now();
        loop {
            let answer = self.hub().call(&subject, payload.clone(), SOON).await;
            let absent = matches!(&answer, Err(error)
                if error.code() == Some(orbit_bus_proto::code::NO_SERVICE));
            if !absent || started.elapsed() > SOON {
                return answer;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Opens a live log of the node, again while it does not serve yet, and reads the first frame.
    pub async fn log(&self, request: &Value) -> Result<(LogReader, Option<Bytes>), Error> {
        let subject = fleet::to_node(&self.authority.node, fleet::LOG);
        let started = tokio::time::Instant::now();
        loop {
            let payload = Bytes::from(request.to_string());
            let mut log = self.hub().open_log(&subject, payload).await?;
            match log.next().await {
                Err(error)
                    if error.code() == Some(orbit_bus_proto::code::NO_SERVICE)
                        && started.elapsed() < SOON =>
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                first => return first.map(|first| (log, first)),
            }
        }
    }

    /// Tells the node that something changed.
    pub async fn notify(&self, notice: Notice) {
        let subject = notice.subject(&self.authority.node);
        self.hub().publish(&subject, Bytes::new()).await.unwrap();
    }
}
