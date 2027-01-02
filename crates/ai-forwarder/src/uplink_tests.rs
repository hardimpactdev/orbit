//! A node's way to a real message bus, with a Hub that the test plays at the other end.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::Mutex;

use orbit_bus::{Bus, Config, Limits};
use orbit_bus_client::client::Serving;
use orbit_bus_client::proto::directory::{Directory, Update};
use orbit_bus_client::proto::{Endpoint, Principal};
use orbit_bus_client::{Credentials, link::Tuning};
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};
use uuid::Uuid;

use super::*;
use crate::{
    Access, AccessState, AccessVersion, CredentialClient, CredentialDecision, CredentialRequest,
    HeldCredential, InstanceCredential, SealedRouter, Upstream, follow_access_over,
};

const SOON: Duration = Duration::from_secs(20);
const NODE: &str = "3b0f6a52-6f0e-4c1b-9d3a-000000000001";
const SECRET: &str = "synthetic-hunter2";

struct Line {
    root: String,
    issuer: Issuer<'static, KeyPair>,
    address: SocketAddr,
    bus: Option<Bus>,
    hub: Client,
    node: Client,
    serving: Vec<Serving>,
}

/// A certificate for `principal` and its key.
fn own(issuer: &Issuer<'static, KeyPair>, principal: &Principal) -> (String, String) {
    let key = KeyPair::generate().unwrap();
    let names = vec![principal.certificate_name().unwrap(), "127.0.0.1".into()];
    let mut params = CertificateParams::new(names).unwrap();
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    let certificate = params.signed_by(&key, issuer).unwrap().pem();
    (certificate, key.serialize_pem())
}

async fn bus(root: &str, issuer: &Issuer<'static, KeyPair>, listen: SocketAddr) -> Bus {
    let (certificate, key) = own(issuer, &Principal::Bus("one".into()));
    let config = Config {
        certificate,
        key,
        root: root.to_owned(),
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

/// Has the bus let the node in. One that starts knows nobody.
async fn admit(hub: &Client) {
    let node = (Principal::Node(NODE.into()), fleet::node_acl(NODE).unwrap());
    let directory = Directory {
        version: 1,
        principals: BTreeMap::from([node]),
        hub_keys: BTreeSet::new(),
    };
    let update = Update::Snapshot(directory.clone());
    hub.sync_directory(directory.stamp(), &update)
        .await
        .unwrap();
}

impl Line {
    async fn start() -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
        let root = params.self_signed(&key).unwrap().pem();
        let issuer = Issuer::new(params, key);
        let bus = bus(&root, &issuer, "127.0.0.1:0".parse().unwrap()).await;
        let address = bus.address;
        let hub = dial(&root, &issuer, address, &Principal::Hub);
        admit(&hub).await;
        let node = dial(&root, &issuer, address, &Principal::Node(NODE.into()));
        tokio::time::timeout(SOON, node.connected()).await.unwrap();
        Self {
            root,
            issuer,
            address,
            bus: Some(bus),
            hub,
            node,
            serving: Vec::new(),
        }
    }

    fn uplink(&self) -> Uplink {
        Uplink::over_bus(self.node.clone(), NODE)
    }

    async fn answer(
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

    async fn notify(&self, notice: Notice) {
        let subject = notice.subject(NODE);
        self.hub.publish(&subject, Bytes::new()).await.unwrap();
    }

    /// Another process of the Hub takes over. The node's connection stays.
    async fn replace_hub(&mut self) {
        self.serving.clear();
        self.hub = dial(&self.root, &self.issuer, self.address, &Principal::Hub);
        admit(&self.hub).await;
    }

    async fn cut(&mut self) {
        self.bus.take().unwrap().stop().await;
        let mut status = self.node.status();
        let gone = status.wait_for(|status| status.connected.is_none());
        tokio::time::timeout(SOON, gone).await.unwrap().unwrap();
    }

    async fn mend(&mut self) {
        self.bus = Some(bus(&self.root, &self.issuer, self.address).await);
        let back = async {
            self.hub.connected().await;
            admit(&self.hub).await;
            self.node.connected().await;
        };
        tokio::time::timeout(SOON, back).await.unwrap();
    }
}

fn dial(
    root: &str,
    issuer: &Issuer<'static, KeyPair>,
    bus: SocketAddr,
    principal: &Principal,
) -> Client {
    let (certificate, key) = own(issuer, principal);
    Client::start(orbit_bus_client::Config {
        endpoints: vec![Endpoint {
            host: bus.ip().to_string(),
            port: bus.port(),
        }],
        root: root.to_owned(),
        credentials: Credentials::Certificate { certificate, key },
        tuning: Tuning::default(),
    })
    .unwrap()
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    let held = async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let waited = tokio::time::timeout(SOON, held).await;
    assert!(waited.is_ok(), "never happened: {what}");
}

fn credential(name: char) -> InstanceCredential {
    InstanceCredential::new(format!("instance-7.{SECRET}-{name}"))
}

/// The state in which Instance 7 holds the credential `name`; none after a revocation.
fn state(revision: u64, name: Option<char>) -> AccessState {
    let held = name.map(|name| {
        let digest = credential(name).digest();
        (7, HeldCredential { digest })
    });
    AccessState {
        version: AccessVersion {
            hub: Uuid::nil(),
            revision,
        },
        origin: None,
        router: Some(SealedRouter {
            url: "http://router".into(),
            sealed_key: format!("sealed {SECRET}"),
        }),
        router_pending: false,
        credentials: held.into_iter().collect(),
        unissued: BTreeMap::new(),
        instances: BTreeSet::from([7]),
    }
}

/// Who may use the AI router is read whole at the start, after a notice, after a Hub that was away, and over each new
/// connection. While the Hub is away the node goes on with what it holds. Once its own connection is gone it could hear of no
/// revocation, so it holds nothing.
#[tokio::test]
async fn model_access_over_the_bus_follows_notices_reconnects_and_another_hub() {
    let (log, _logging) = logs();
    let mut line = Line::start().await;
    let current = Arc::new(Mutex::new(state(1, Some('A'))));
    let answer = |current: &Arc<Mutex<AccessState>>| {
        let current = Arc::clone(current);
        move |_: &[u8]| Ok(serde_json::to_vec(&*current.lock().unwrap()).unwrap())
    };
    line.answer(ask::MODEL_ACCESS, answer(&current)).await;
    let access = Arc::new(Access::default());
    let (uplink, connection) = (line.uplink(), bus_connection(&line.node, |_| {}));
    let following = Arc::clone(&access);
    tokio::spawn(async move {
        let open = |sealed: &str| sealed.strip_prefix("sealed ").map(str::to_owned);
        follow_access_over(&uplink, connection, &following, &open).await
    });
    let admits = |name| {
        matches!(
            access.upstream(&credential(name), |_| false),
            Upstream::Direct(_)
        )
    };
    eventually("the first state", || admits('A')).await;

    *current.lock().unwrap() = state(2, Some('B'));
    line.notify(Notice::ModelAccess).await;
    eventually("the noticed state", || admits('B') && !admits('A')).await;

    // A Hub that restarts says nothing to a node that it does not know yet. That it came is the notice.
    *current.lock().unwrap() = state(3, None);
    line.replace_hub().await;
    assert!(admits('B'), "it goes on while the Hub is away");
    line.answer(ask::MODEL_ACCESS, answer(&current)).await;
    eventually("the next Hub's state", || !admits('B')).await;

    *current.lock().unwrap() = state(4, Some('C'));
    line.notify(Notice::ModelAccess).await;
    eventually("another credential", || admits('C')).await;
    line.cut().await;
    eventually("nothing is held", || !admits('C')).await;
    *current.lock().unwrap() = state(5, Some('D'));
    line.mend().await;
    eventually("the missed state", || admits('D') && !admits('C')).await;

    let logged = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert!(logged.contains("model access sync failed"), "{logged}");
    assert!(!logged.contains("hunter2"), "{logged}");
}

/// A credential request gets the Hub's decision, and no other answer counts as one.
#[tokio::test]
async fn a_credential_request_over_the_bus_gets_the_hubs_decision() {
    let mut line = Line::start().await;
    let decide = |request: &[u8]| {
        let decision = match serde_json::from_slice(request).unwrap() {
            CredentialRequest::Fetch { instance_id: 7 } => CredentialDecision::Issued {
                instance_id: 7,
                credential: credential('A'),
                guarded: false,
            },
            CredentialRequest::Fetch { instance_id: 8 } => CredentialDecision::Revoked,
            CredentialRequest::Verify { credential: asked } if asked == credential('A') => {
                CredentialDecision::Verified {
                    instance_id: 7,
                    guarded: false,
                }
            }
            CredentialRequest::Verify { .. } => return Ok(b"no decision".to_vec()),
            _ => return Err(Refusal::new("hub.not_ready", "synthetic")),
        };
        Ok(serde_json::to_vec(&decision).unwrap())
    };
    line.answer(ask::MODEL_CREDENTIAL, decide).await;
    let client = CredentialClient::over(line.uplink());
    let issued = client.fetch(7).await;
    assert!(
        matches!(issued, CredentialDecision::Issued { credential: own, .. } if own == credential('A'))
    );
    assert_eq!(client.fetch(8).await, CredentialDecision::Revoked);
    let verified = client.check(&credential('A')).await;
    assert!(matches!(verified, CredentialDecision::Verified { .. }));
    for unanswered in [client.check(&credential('B')).await, client.fetch(9).await] {
        assert_eq!(unanswered, CredentialDecision::Unavailable);
    }
    assert!(!format!("{client:?}").contains("hunter2"));
}

/// The connection and the Hub at its end are told apart, and whoever has to act first hears of each change first.
#[tokio::test]
async fn a_new_connection_and_another_hub_are_new_generations() {
    let mut line = Line::start().await;
    let heard = Arc::new(Mutex::new(Vec::new()));
    let listener = Arc::clone(&heard);
    let (connection, reach) = (
        bus_connection(&line.node, move |online| {
            listener.lock().unwrap().push(online);
        }),
        bus_reach(&line.node),
    );
    let (own, whole) = (|| *connection.borrow(), || *reach.borrow());
    eventually("both stand", || own().1 && whole().1).await;
    let before = (own().0, whole().0);
    line.replace_hub().await;
    eventually("another Hub", || whole().1 && whole().0 > before.1).await;
    assert_eq!(own(), (before.0, true), "the node's connection stayed");

    let before = (own().0, whole().0);
    line.cut().await;
    eventually("both are gone", || !own().1 && !whole().1).await;
    line.mend().await;
    eventually("both are back", || own().1 && whole().1).await;
    assert!(own().0 > before.0 && whole().0 > before.1);
    assert_eq!(*heard.lock().unwrap(), [true, false, true]);
}

/// A burst of notices ends in quiet, one for something else is none, and what the Hub refuses is told from what got lost.
#[tokio::test]
async fn only_its_own_notices_are_changes_and_a_refusal_keeps_its_code() {
    let mut line = Line::start().await;
    let uplink = line.uplink();
    let mut changes = uplink
        .changes(Notice::Egress, |_, _| unreachable!("NATS alone has it"))
        .await
        .unwrap();
    let quiet = Duration::from_millis(300);
    line.notify(Notice::ModelAccess).await;
    let other = tokio::time::timeout(quiet, changes.next()).await;
    assert!(other.is_err(), "{other:?}");
    for _ in 0..20 {
        line.notify(Notice::Egress).await;
    }
    let mut told = 0;
    while let Ok(change) = tokio::time::timeout(quiet, changes.next()).await {
        assert_eq!(change, Ok(None), "it is read, whatever the notice says");
        told += 1;
    }
    assert!((1..=20).contains(&told), "{told}");

    line.answer(ask::POWER, |_| Err(Refusal::new(ask::DENIED, "synthetic")))
        .await;
    let denied = uplink.ask(ask::POWER, "", SOON).await.unwrap_err();
    assert!(denied.denied(), "{denied}");
    // Nobody serves it: that says nothing about the node.
    let away = uplink.ask(ask::CHAT, "", SOON).await.unwrap_err();
    assert!(!away.denied(), "{away}");
    assert!(uplink.nats().is_none());
}

/// Everything that is logged on this thread while the guard lives, at every level.
fn logs() -> (Arc<Mutex<Vec<u8>>>, tracing::subscriber::DefaultGuard) {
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
