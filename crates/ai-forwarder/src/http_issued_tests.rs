//! A Linux forwarder that admits Hub-issued per-Instance credentials, end to end over loopback against a fake Hub with
//! the Hub's record semantics (`crates/ext-ai-router/src/credentials.rs`) and a fake relay:
//! - `default` and two siblings each reach models with their own credential;
//! - a sibling presenting another's credential is refused by the live peer binding (`403 model_key_mismatch`);
//! - a revoked sibling stays refused after the forwarder restarts and after a wake's fetch, while the other sibling and
//!   `default` keep working; only an explicit reissue restores access, with a new credential;
//! - a seed placeholder no longer admits anything on Linux;
//! - a guarded container without its policy is refused, while an unrestricted one without a policy keeps every model.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use http_body_util::Full;
use hyper::{Response, body::Bytes, service::service_fn};
use sha2::{Digest as _, Sha256};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinHandle,
};

use super::{Authentication, Forwarder, PeerIdentity};
use crate::{
    CredentialDecision, CredentialVerifier, Guards, InstanceCredential, Pending, Snapshot,
    TaskGuardDecision, TaskGuards,
};

const DEFAULT: i64 = 1;
const SIBLING_A: i64 = 2;
const SIBLING_B: i64 = 3;

#[derive(Default)]
struct Record {
    credential: Option<String>,
    revoked: bool,
    guarded: bool,
}

/// The Hub's credential record and task guards, in memory.
#[derive(Default)]
struct Hub {
    records: Mutex<BTreeMap<i64, Record>>,
    policies: Mutex<BTreeMap<i64, BTreeSet<String>>>,
    issued: Mutex<u64>,
}

impl Hub {
    fn random(&self, id: i64) -> String {
        let mut count = self.issued.lock().unwrap();
        *count += 1;
        let bytes = Sha256::digest(format!("fake-hub:{id}:{count}"));
        format!("instance-{id}.{}", URL_SAFE_NO_PAD.encode(bytes))
    }

    /// As `InstanceCredentials::fetch`: issued once, then the same; a revoked Instance stays revoked.
    fn fetch(&self, id: i64) -> CredentialDecision {
        let mut records = self.records.lock().unwrap();
        let record = records.entry(id).or_default();
        if record.revoked {
            return CredentialDecision::Revoked;
        }
        let credential = record
            .credential
            .get_or_insert_with(|| self.random(id))
            .clone();
        CredentialDecision::Issued {
            instance_id: id,
            credential: InstanceCredential::new(credential),
            guarded: record.guarded,
        }
    }

    fn key(&self, id: i64) -> String {
        match self.fetch(id) {
            CredentialDecision::Issued { credential, .. } => credential.expose().to_owned(),
            other => panic!("Instance {id}: {other:?}"),
        }
    }

    fn revoke(&self, id: i64) {
        let mut records = self.records.lock().unwrap();
        let record = records.entry(id).or_default();
        record.revoked = true;
        record.credential = None;
    }

    fn reissue(&self, id: i64) -> String {
        let credential = self.random(id);
        let mut records = self.records.lock().unwrap();
        let record = records.entry(id).or_default();
        record.revoked = false;
        record.credential = Some(credential.clone());
        credential
    }

    fn tag(&self, id: i64, policy: Option<&[&str]>) {
        self.records.lock().unwrap().entry(id).or_default().guarded = true;
        if let Some(models) = policy {
            self.policies
                .lock()
                .unwrap()
                .insert(id, models.iter().map(|m| (*m).to_owned()).collect());
        }
    }
}

impl CredentialVerifier for Hub {
    fn verify<'a>(&'a self, credential: &'a InstanceCredential) -> Pending<'a, CredentialDecision> {
        let decision = (|| {
            let id = credential.instance_id()?;
            let records = self.records.lock().unwrap();
            let record = records.get(&id)?;
            Some(if record.revoked {
                CredentialDecision::Revoked
            } else if record.credential.as_deref() == Some(credential.expose()) {
                CredentialDecision::Verified {
                    instance_id: id,
                    guarded: record.guarded,
                }
            } else {
                CredentialDecision::Unknown
            })
        })()
        .unwrap_or(CredentialDecision::Unknown);
        Box::pin(async move { decision })
    }
}

impl TaskGuards for Hub {
    /// As the Hub's task guard check: a guarded Instance is admitted by its policy, and one whose policy is missing is
    /// unavailable, never open; an untagged Instance keeps every model.
    fn check<'a>(
        &'a self,
        container: &'a str,
        model: Option<&'a str>,
    ) -> Pending<'a, TaskGuardDecision> {
        let id: i64 = container
            .strip_prefix("instance-")
            .unwrap()
            .parse()
            .unwrap();
        let guarded = self
            .records
            .lock()
            .unwrap()
            .get(&id)
            .is_some_and(|r| r.guarded);
        let policy = self.policies.lock().unwrap().get(&id).cloned();
        let decision = if guarded {
            match (policy, model) {
                (None, _) => TaskGuardDecision::Unavailable,
                (Some(models), None) => TaskGuardDecision::Filter { models },
                (Some(models), Some(model)) if models.contains(model) => TaskGuardDecision::Allow,
                (Some(_), Some(_)) => TaskGuardDecision::ModelDenied,
            }
        } else {
            TaskGuardDecision::Allow
        };
        Box::pin(async move { decision })
    }
}

/// The relay: answers inference with `ok` and discovery with two models.
async fn relay() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(orbit_http1_server::serve(
        listener,
        orbit_http1_server::Limits::new(16, Duration::from_secs(5)),
        |_: &TcpStream, _: &_| Some(()),
        |()| {
            service_fn(
                |request: hyper::Request<hyper::body::Incoming>| async move {
                    let body = if request.uri().path().ends_with("/v1/models") {
                        r#"{"data":[{"id":"grok"},{"id":"claude-x"}]}"#
                    } else {
                        r#"{"ok":true}"#
                    };
                    let mut response = Response::new(Full::new(Bytes::from(body)));
                    response
                        .headers_mut()
                        .insert("content-type", "application/json".parse().unwrap());
                    Ok::<_, std::convert::Infallible>(response)
                },
            )
        },
        std::future::pending(),
    ));
    address
}

/// Containers send from loopback; the peer resolver answers whichever container the test says is sending.
struct Bridge {
    hub: Arc<Hub>,
    sender: Arc<Mutex<String>>,
    snapshot: watch::Sender<Option<Snapshot>>,
    address: SocketAddr,
    serving: JoinHandle<std::io::Result<()>>,
}

impl Bridge {
    async fn start(hub: Arc<Hub>, guards: Guards) -> Self {
        Self::at_origin(hub, guards, relay().await).await
    }

    async fn at_origin(hub: Arc<Hub>, guards: Guards, origin: SocketAddr) -> Self {
        let (snapshot, current) = watch::channel(Some(Snapshot {
            hub_credentials: true,
            origin: Some(origin),
            guards,
        }));
        let sender = Arc::new(Mutex::new(String::new()));
        let (address, serving) = serve(&hub, &sender, current).await;
        Self {
            hub,
            sender,
            snapshot,
            address,
            serving,
        }
    }

    /// Stops the forwarder and starts a new one with nothing remembered: only the Hub's record carries over.
    async fn restart(&mut self) {
        self.serving.abort();
        let (address, serving) = serve(&self.hub, &self.sender, self.snapshot.subscribe()).await;
        self.address = address;
        self.serving = serving;
    }

    /// `from` sends `key` to `path` (`POST` with a model, or model discovery); answers the status and body.
    async fn send(&self, from: i64, key: &str, path: &str) -> (u16, String) {
        *self.sender.lock().unwrap() = format!("instance-{from}");
        let mut stream = TcpStream::connect(self.address).await.unwrap();
        let body = r#"{"model":"claude-x"}"#;
        let request = if path == "/v1/models" {
            format!(
                "GET {path} HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n"
            )
        } else {
            format!(
                "POST {path} HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        };
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut answer))
            .await
            .expect("answer")
            .unwrap();
        let status = answer[9..12].parse().unwrap();
        let body = answer
            .split_once("\r\n\r\n")
            .map_or("", |(_, b)| b)
            .to_owned();
        (status, body)
    }

    async fn infer(&self, from: i64, key: &str) -> (u16, String) {
        self.send(from, key, "/v1/messages").await
    }
}

async fn serve(
    hub: &Arc<Hub>,
    sender: &Arc<Mutex<String>>,
    snapshot: watch::Receiver<Option<Snapshot>>,
) -> (SocketAddr, JoinHandle<std::io::Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let sender = Arc::clone(sender);
    let verifier: Arc<dyn CredentialVerifier> = Arc::<Hub>::clone(hub);
    let guards: Arc<dyn TaskGuards> = Arc::<Hub>::clone(hub);
    let forwarder = Forwarder::with(Authentication::Issued(verifier), "proof", snapshot, guards)
        .unwrap()
        .with_peer_identity(move |_| {
            let owner = sender.lock().unwrap().clone();
            Box::pin(async move { PeerIdentity::Container(owner) })
        });
    (address, tokio::spawn(forwarder.serve(listener, |_| true)))
}

fn code(answer: &(u16, String)) -> &str {
    answer.1.split('"').nth(5).unwrap_or("")
}

fn ok(answer: &(u16, String)) {
    assert_eq!(answer.0, 200, "{}", answer.1);
}

fn refused(answer: &(u16, String), status: u16, expected: &str) {
    assert_eq!((answer.0, code(answer)), (status, expected), "{}", answer.1);
}

#[tokio::test]
async fn a_revoked_sibling_stays_refused_across_restart_and_wake_while_default_and_its_sibling_work()
 {
    let hub = Arc::new(Hub::default());
    let mut bridge = Bridge::start(Arc::clone(&hub), Guards::default()).await;
    let default = hub.key(DEFAULT);
    let a = hub.key(SIBLING_A);
    let b = hub.key(SIBLING_B);
    assert!(
        default != a && a != b && default != b,
        "each Instance holds its own credential"
    );
    for (id, key) in [(DEFAULT, &default), (SIBLING_A, &a), (SIBLING_B, &b)] {
        ok(&bridge.infer(id, key).await);
    }

    // A borrowed credential names another container than the sender's: refused before the Hub is asked.
    refused(
        &bridge.infer(SIBLING_A, &b).await,
        403,
        "model_key_mismatch",
    );
    refused(
        &bridge.infer(SIBLING_B, &default).await,
        403,
        "model_key_mismatch",
    );

    hub.revoke(SIBLING_B);
    refused(&bridge.infer(SIBLING_B, &b).await, 401, "model_key_revoked");
    ok(&bridge.infer(SIBLING_A, &a).await);
    ok(&bridge.infer(DEFAULT, &default).await);

    // The forwarder service restarts: nothing it remembered admits the revoked credential.
    bridge.restart().await;
    refused(&bridge.infer(SIBLING_B, &b).await, 401, "model_key_revoked");
    ok(&bridge.infer(SIBLING_A, &a).await);
    ok(&bridge.infer(DEFAULT, &default).await);

    // A wake or reconciliation fetches again: the Hub never reissues a revoked Instance.
    assert_eq!(hub.fetch(SIBLING_B), CredentialDecision::Revoked);
    refused(&bridge.infer(SIBLING_B, &b).await, 401, "model_key_revoked");

    // A seed placeholder of the right shape is no Hub credential.
    let seeded = crate::placeholder("node-seed", "instance-1");
    refused(
        &bridge.infer(DEFAULT, &seeded).await,
        401,
        "invalid_model_key",
    );

    // Only an explicit reissue restores access, with a new credential; the old one stays dead.
    let reissued = hub.reissue(SIBLING_B);
    assert_ne!(reissued, b);
    refused(&bridge.infer(SIBLING_B, &b).await, 401, "invalid_model_key");
    ok(&bridge.infer(SIBLING_B, &reissued).await);
    ok(&bridge.infer(DEFAULT, &default).await);
}

#[tokio::test]
async fn a_guarded_container_without_its_policy_is_refused_and_an_unrestricted_one_keeps_every_model()
 {
    let hub = Arc::new(Hub::default());
    let default = hub.key(DEFAULT);
    let a = hub.key(SIBLING_A);
    let b = hub.key(SIBLING_B);
    hub.tag(SIBLING_A, None);
    hub.tag(SIBLING_B, Some(&["grok"]));
    let bridge = Bridge::start(Arc::clone(&hub), Guards::default()).await;

    // Unrestricted `default` has no policy and keeps every model.
    ok(&bridge.infer(DEFAULT, &default).await);
    let listed = bridge.send(DEFAULT, &default, "/v1/models").await;
    ok(&listed);
    assert!(
        listed.1.contains("grok") && listed.1.contains("claude-x"),
        "{}",
        listed.1
    );

    // Guarded without a policy: nothing is known, so nothing is admitted.
    refused(
        &bridge.infer(SIBLING_A, &a).await,
        503,
        "model_guards_unavailable",
    );
    refused(
        &bridge.send(SIBLING_A, &a, "/v1/models").await,
        503,
        "model_guards_unavailable",
    );

    // Guarded with a policy: only its models.
    refused(&bridge.infer(SIBLING_B, &b).await, 403, "model_not_allowed");
    let listed = bridge.send(SIBLING_B, &b, "/v1/models").await;
    ok(&listed);
    assert!(
        listed.1.contains("grok") && !listed.1.contains("claude-x"),
        "{}",
        listed.1
    );

    // A guard tag the Hub publishes in the node's snapshot holds too: a tagged container never sees an unfiltered
    // list, even when its task guard answers as if it had none.
    let origin = bridge.snapshot.borrow().as_ref().unwrap().origin;
    bridge.snapshot.send_replace(Some(Snapshot {
        hub_credentials: true,
        origin,
        guards: Guards {
            revision: 2,
            guarded: BTreeSet::from(["instance-1".to_owned()]),
            ..Guards::default()
        },
    }));
    refused(
        &bridge.send(DEFAULT, &default, "/v1/models").await,
        503,
        "model_guards_unavailable",
    );
    ok(&bridge.send(SIBLING_B, &b, "/v1/models").await);
}

#[path = "annotation_door_tests.rs"]
mod annotation_door;

#[path = "devices_door_tests.rs"]
mod devices_door;

#[tokio::test]
async fn proxy_identity_refusal_logs_peer_claim_and_reason_without_credential() {
    use tracing_subscriber::fmt::writer::{MakeWriter as _, MakeWriterExt as _};

    // Callsite interest is cached process-wide. Only collect this runtime's events.
    static LOG: Mutex<Vec<u8>> = Mutex::new(Vec::new());
    let thread = std::thread::current().id();
    let writer = (|| LOG.make_writer()).with_filter(move |_| std::thread::current().id() == thread);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(writer)
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let cases = [
        (PeerIdentity::Unavailable, 503, "model_peer_unavailable"),
        (PeerIdentity::Unknown, 403, "model_peer_unknown"),
        (
            PeerIdentity::Container("instance-8".into()),
            403,
            "model_key_mismatch",
        ),
    ];
    let mut headers = hyper::HeaderMap::new();
    headers.insert(
        "authorization",
        "Bearer instance-7.synthetic-secret".parse().unwrap(),
    );
    // A parallel test can register the refusal callsite first.
    std::thread::spawn(|| {
        let peer = "10.1.0.5".parse().unwrap();
        assert!(super::bind_peer("instance-8", peer, &PeerIdentity::Unknown).is_some());
    })
    .join()
    .unwrap();
    for (identity, status, _) in &cases {
        let identity = identity.clone();
        let forwarder =
            Forwarder::bridge(Hub::default(), Hub::default(), || Box::pin(async { None }))
                .unwrap()
                .with_peer_identity(move |_| Box::pin(std::future::ready(identity.clone())));
        let refused = forwarder
            .authenticate(
                &headers,
                "10.1.0.4".parse().unwrap(),
                super::Purpose::Models,
            )
            .await
            .err()
            .unwrap();
        assert_eq!(refused.status(), *status);
    }
    let bytes = LOG.lock().unwrap();
    let log = std::str::from_utf8(&bytes).unwrap();
    assert_eq!(log.lines().count(), cases.len());
    for (line, (_, _, reason)) in log.lines().zip(cases) {
        assert!(line.contains("10.1.0.4"));
        assert!(line.contains("instance-7"));
        assert!(line.contains(reason));
    }
    assert!(!log.contains("synthetic-secret"));
}
