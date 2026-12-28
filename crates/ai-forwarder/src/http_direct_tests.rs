//! The forwarder's last hop, end to end over loopback, with the node's real [`Access`] state, a stand-in AI router and a
//! stand-in Hub relay:
//! - a node with a router key sends a request straight to the router, with its key in place of the Instance's;
//! - a node without one still goes through the Hub's relay, once the Hub verified the credential;
//! - a revoked or destroyed Instance is refused at once and reaches neither;
//! - a denied guard and a filtered model list work the same on both ways;
//! - a reply of a fixed length keeps its `Content-Length`.

use std::{
    collections::BTreeSet,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    sync::watch,
};

use super::{Authentication, Forwarder, PeerIdentity};
use crate::{
    Access, CredentialDecision, CredentialVerifier, Guards, InstanceCredential, Pending, Snapshot,
    TaskGuardDecision, TaskGuards,
    access::tests::{key, open, sealed, state},
};

const NODE_KEY: &str = "orbit-node-synthetic-key";
const LIST: &str = r#"{"data":[{"id":"grok"},{"id":"claude-x"}]}"#;
const INFERENCE: &str = r#"{"model":"claude-x"}"#;

/// The Hub's guard decision for a model, or for discovery.
type Guard = fn(Option<&str>) -> TaskGuardDecision;

/// A server that answers each request with the same raw reply and keeps what it received.
#[derive(Clone)]
struct Server {
    address: SocketAddr,
    received: Arc<Mutex<Vec<String>>>,
}

impl Server {
    async fn start(reply: impl Into<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = Self {
            address: listener.local_addr().unwrap(),
            received: Arc::default(),
        };
        let (received, reply) = (Arc::clone(&server.received), reply.into());
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_request(&mut stream).await;
                received.lock().unwrap().push(request);
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        server
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.received.lock().unwrap())
    }
}

async fn read_request(stream: &mut TcpStream) -> String {
    let mut bytes = Vec::new();
    loop {
        let text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .map_or(0, |length| length.parse().unwrap());
            if body.len() >= length {
                return String::from_utf8(bytes).unwrap();
            }
        }
        bytes.push(stream.read_u8().await.unwrap());
    }
}

/// A reply of a known length.
fn fixed(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nX-Request-Id: upstream-1\r\nX-Echoed: {NODE_KEY}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// The Hub: whom it verifies, how it guards, and how often it was asked for a credential.
struct Hub {
    decision: fn(i64) -> CredentialDecision,
    guard: Mutex<Guard>,
    verified: Mutex<usize>,
    /// Runs while the guard is asked, after the credential was admitted.
    meanwhile: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl CredentialVerifier for Arc<Hub> {
    fn verify<'a>(&'a self, credential: &'a InstanceCredential) -> Pending<'a, CredentialDecision> {
        *self.verified.lock().unwrap() += 1;
        let decision = (self.decision)(credential.instance_id().unwrap());
        Box::pin(std::future::ready(decision))
    }
}

impl TaskGuards for Arc<Hub> {
    fn check<'a>(
        &'a self,
        container: &'a str,
        model: Option<&'a str>,
    ) -> Pending<'a, TaskGuardDecision> {
        assert_eq!(container, "instance-7");
        if let Some(meanwhile) = self.meanwhile.lock().unwrap().take() {
            meanwhile();
        }
        let decision = (self.guard.lock().unwrap())(model);
        Box::pin(std::future::ready(decision))
    }
}

struct Node {
    access: Arc<Access>,
    hub: Arc<Hub>,
    guards: watch::Sender<Option<Snapshot>>,
    router: Server,
    relay: Server,
    address: SocketAddr,
}

impl Node {
    /// A node of Instance 7 that has not heard of a router yet.
    async fn start(reply: impl Into<String>) -> Self {
        let reply = reply.into();
        let (router, relay) = (
            Server::start(reply.clone()).await,
            Server::start(reply).await,
        );
        let hub = Arc::new(Hub {
            decision: |instance_id| CredentialDecision::Verified {
                instance_id,
                guarded: false,
            },
            guard: Mutex::new(|_| TaskGuardDecision::Allow),
            verified: Mutex::default(),
            meanwhile: Mutex::default(),
        });
        let (guards, snapshot) = watch::channel(Some(Snapshot {
            hub_credentials: true,
            origin: Some(relay.address),
            guards: Guards::default(),
        }));
        let access = Arc::<Access>::default();
        let forwarder = Forwarder::with(
            Authentication::Issued(Arc::new(Arc::clone(&hub))),
            "proof",
            snapshot,
            Arc::new(Arc::clone(&hub)),
        )
        .unwrap()
        .with_direct(Arc::clone(&access))
        .unwrap()
        .with_peer_identity(|_| {
            Box::pin(async { PeerIdentity::Container("instance-7".to_owned()) })
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(forwarder.serve(listener, |_| true));
        Self {
            access,
            hub,
            guards,
            router,
            relay,
            address,
        }
    }

    /// A node that holds a router key and Instance 7's credential `A`.
    async fn with_router(reply: impl Into<String>) -> Self {
        let node = Self::start(reply).await;
        node.load(1);
        node
    }

    fn load(&self, revision: u64) {
        let mut next = state(revision, &[&key(7, 'A')]);
        next.router = Some(sealed(
            &format!("http://{}/proxy", self.router.address),
            NODE_KEY,
        ));
        assert!(self.access.replace(next, &open));
    }

    fn guard(&self, guard: Guard) {
        *self.hub.guard.lock().unwrap() = guard;
    }

    async fn send(&self, method: &str, path: &str, headers: &str, body: &str) -> String {
        let mut guest = TcpStream::connect(self.address).await.unwrap();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: bridge\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
            body.len()
        );
        guest.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        tokio::time::timeout(Duration::from_secs(5), guest.read_to_string(&mut answer))
            .await
            .expect("answer")
            .unwrap();
        answer
    }

    async fn infer(&self, key: &InstanceCredential) -> String {
        self.send("POST", "/v1/responses", &bearer(key), INFERENCE)
            .await
    }

    async fn list(&self) -> String {
        self.send("GET", "/v1/models", &bearer(&key(7, 'A')), "")
            .await
    }

    #[track_caller]
    fn no_router(&self) {
        assert_eq!(self.router.take().len(), 0, "the router was reached");
    }

    #[track_caller]
    fn no_relay(&self) {
        assert_eq!(self.relay.take().len(), 0, "the Hub's relay was reached");
    }

    #[track_caller]
    fn reached_nothing(&self) {
        self.no_router();
        self.no_relay();
    }
}

fn bearer(key: &InstanceCredential) -> String {
    format!("Authorization: Bearer {}\r\n", key.expose())
}

#[track_caller]
fn refused(answer: &str, status: u16, code: &str) {
    assert!(
        answer.starts_with(&format!("HTTP/1.1 {status} ")),
        "{answer}"
    );
    assert!(answer.contains(&format!(r#""code":"{code}""#)), "{answer}");
}

#[tokio::test]
async fn a_node_with_a_router_key_sends_it_in_place_of_the_instances_credential() {
    let node = Node::with_router(fixed("200 OK", "{}")).await;
    let own = key(7, 'A');
    // Every way a client presents its key, with the header the router reads for that protocol.
    for (path, presented, own_header) in [
        (
            "/v1/messages?beta=true",
            format!("X-Api-Key: {}\r\n", own.expose()),
            Some("x-api-key"),
        ),
        ("/v1/responses", bearer(&own), None),
        (
            "/v1beta/models/any-model:streamGenerateContent?alt=sse",
            format!("X-Goog-Api-Key: {}\r\n", own.expose()),
            Some("x-goog-api-key"),
        ),
    ] {
        let headers = format!("{presented}Anthropic-Version: 2023-06-01\r\nCookie: private\r\n");
        let answer = node.send("POST", path, &headers, INFERENCE).await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.contains("upstream-1") && !answer.contains(NODE_KEY));
        let [request] = node.router.take().try_into().unwrap();
        assert!(request.starts_with(&format!("POST /proxy{path} HTTP/1.1\r\n")));
        assert!(request.ends_with(&format!("\r\n\r\n{INFERENCE}")));
        let lower = request.to_ascii_lowercase();
        assert!(lower.contains(&format!("authorization: bearer {NODE_KEY}\r\n")));
        assert!(lower.contains("anthropic-version: 2023-06-01\r\n"));
        for name in ["x-api-key", "x-goog-api-key"] {
            let sent = lower.contains(&format!("\r\n{name}: {NODE_KEY}\r\n"));
            assert_eq!(sent, own_header == Some(name), "{path} {name}");
        }
        assert!(!request.contains(own.expose()));
        assert!(!lower.contains("cookie") && !lower.contains(crate::NODE_PROOF));
    }
    node.no_relay();
    assert_eq!(*node.hub.verified.lock().unwrap(), 0, "the node decided");
}

/// Hyper sends a body of unknown length in chunks. A client that counts on the length then reads the framing as content.
#[tokio::test]
async fn a_fixed_length_reply_of_the_router_is_not_sent_in_chunks() {
    let node = Node::with_router(fixed("200 OK", "firstlast")).await;
    let answer = node.infer(&key(7, 'A')).await.to_ascii_lowercase();
    assert!(answer.contains("\r\ncontent-length: 9\r\n"), "{answer}");
    assert!(!answer.contains("transfer-encoding"), "{answer}");
    assert!(answer.ends_with("\r\n\r\nfirstlast"), "{answer}");
    assert_eq!(node.router.take().len(), 1);
}

#[tokio::test]
async fn only_a_node_without_a_router_key_uses_the_hubs_relay() {
    let node = Node::start(fixed("200 OK", "{}")).await;
    let own = key(7, 'A');
    assert!(node.infer(&own).await.starts_with("HTTP/1.1 200"));
    let [request] = node.relay.take().try_into().unwrap();
    assert!(request.starts_with("POST /__orbit/ai-router/v1/responses "));
    assert!(request.contains("proof") && !request.contains(own.expose()));
    node.no_router();
    assert_eq!(*node.hub.verified.lock().unwrap(), 1, "the Hub decided");

    // The key arrives.
    node.load(1);
    assert!(node.infer(&own).await.starts_with("HTTP/1.1 200"));
    assert_eq!(node.router.take().len(), 1);
    node.no_relay();
}

/// The Hub would verify every credential here, so a refusal is the node's own.
#[tokio::test]
async fn a_revoked_or_destroyed_instance_reaches_neither_the_router_nor_the_relay() {
    let node = Node::with_router(fixed("200 OK", "{}")).await;
    let own = key(7, 'A');
    refused(&node.infer(&key(7, 'B')).await, 401, "invalid_model_key");

    // The Hub revoked it: the node's list no longer holds it.
    let mut revoked = state(2, &[]);
    revoked.instances.insert(7);
    node.access.replace(revoked, &open);
    refused(&node.infer(&own).await, 401, "model_key_revoked");

    // Its destroy started on the node, also on one that has no router key.
    node.load(3);
    node.access.evict(7);
    refused(&node.infer(&own).await, 401, "model_key_revoked");
    node.access.forget();
    refused(&node.infer(&own).await, 401, "model_key_revoked");
    node.reached_nothing();
    assert_eq!(*node.hub.verified.lock().unwrap(), 0);
}

/// Reading the body and asking the guard take a while, and the Instance can be gone by then.
#[tokio::test]
async fn a_credential_that_ends_during_the_request_is_refused_before_the_last_hop() {
    let node = Node::with_router(fixed("200 OK", "{}")).await;
    let own = key(7, 'A');
    let during = |change: fn(&Access)| {
        let access = Arc::clone(&node.access);
        *node.hub.meanwhile.lock().unwrap() = Some(Box::new(move || change(&access)));
    };
    during(|access| access.evict(7));
    refused(&node.infer(&own).await, 401, "model_key_revoked");
    node.access.readmit(7);
    during(Access::forget);
    let answer = node.infer(&own).await;
    refused(&answer, 503, "model_credentials_unavailable");
    node.reached_nothing();
}

/// The same denials and the same filtered list, whichever way the request takes.
#[tokio::test]
async fn guards_hold_on_the_direct_way_as_on_the_relay() {
    for direct in [false, true] {
        let node = Node::start(fixed("200 OK", LIST)).await;
        if direct {
            node.load(1);
        }
        let own = key(7, 'A');
        let denials: [(Guard, u16, &str); 4] = [
            (|_| TaskGuardDecision::ModelDenied, 403, "model_not_allowed"),
            (
                |_| TaskGuardDecision::QuotaExceeded,
                429,
                "model_quota_exceeded",
            ),
            (
                |_| TaskGuardDecision::InstanceDenied,
                403,
                "model_instance_refused",
            ),
            (
                |_| TaskGuardDecision::Unavailable,
                503,
                "model_guards_unavailable",
            ),
        ];
        for (guard, status, code) in denials {
            node.guard(guard);
            refused(&node.infer(&own).await, status, code);
            node.reached_nothing();
        }

        node.guard(|model| {
            assert_eq!(model, None);
            TaskGuardDecision::Filter {
                models: BTreeSet::from(["grok".to_owned()]),
            }
        });
        let answer = node.list().await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.ends_with(r#"{"data":[{"id":"grok"}]}"#), "{answer}");
        assert_eq!(node.router.take().len(), usize::from(direct));
        assert_eq!(node.relay.take().len(), usize::from(!direct));

        // The node's own policy applies too, and without any policy nothing is known.
        node.guard(|_| TaskGuardDecision::Allow);
        node.guards.send_modify(|snapshot| {
            let guards = &mut snapshot.as_mut().unwrap().guards;
            guards.models = [("instance-7".to_owned(), BTreeSet::from(["grok".to_owned()]))].into();
        });
        refused(&node.infer(&own).await, 403, "model_not_allowed");
        node.guards.send_replace(None);
        refused(&node.infer(&own).await, 503, "model_guards_unavailable");
        node.reached_nothing();
    }
}

/// The tag comes with the node's own copy of the credential, so a guard that answers as if there was none opens nothing.
#[tokio::test]
async fn a_guarded_instance_never_gets_an_unfiltered_list_from_the_router() {
    let node = Node::with_router(fixed("200 OK", LIST)).await;
    let mut tagged = state(2, &[&key(7, 'A')]);
    tagged.credentials.get_mut(&7).unwrap().guarded = true;
    tagged.router = Some(sealed(&format!("http://{}", node.router.address), NODE_KEY));
    node.access.replace(tagged, &open);
    refused(&node.list().await, 503, "model_guards_unavailable");
    node.reached_nothing();
    assert!(node.infer(&key(7, 'A')).await.starts_with("HTTP/1.1 200"));
}

/// The guest cannot act on the node's key, so a router that refuses it never answers as if the guest's key were wrong,
/// and the request does not go out again through the Hub.
#[tokio::test]
async fn a_router_that_refuses_the_node_or_is_away_answers_unavailable() {
    for status in ["401 Unauthorized", "403 Forbidden", "302 Found"] {
        let node = Node::with_router(fixed(status, "{}")).await;
        let answer = node.infer(&key(7, 'A')).await;
        refused(&answer, 502, "model_router_unavailable");
        assert!(!answer.contains(NODE_KEY));
        assert_eq!(node.router.take().len(), 1);
        node.no_relay();
    }
    let node = Node::with_router(fixed("200 OK", "{}")).await;
    let gone = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut away = state(2, &[&key(7, 'A')]);
    let url = format!("http://{}", gone.local_addr().unwrap());
    drop(gone);
    away.router = Some(sealed(&url, NODE_KEY));
    node.access.replace(away, &open);
    refused(
        &node.infer(&key(7, 'A')).await,
        502,
        "model_router_unavailable",
    );
    node.reached_nothing();
}
