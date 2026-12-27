//! The agent's one connection to the message bus. The Linux and the macOS agent do everything they do with the Hub over it.
//!
//! The node proves itself to the Hub with its own key and gets a certificate for a day, the Fleet Root CA and the address
//! of the bus ([`orbit_proto::node_key`]). It asks again well before the certificate ends, and when it cannot reach the bus
//! or the Hub is away from it: the bus may have moved. The answer counts only with the signature of the Hub key this node
//! pinned, since whoever answers in the Hub's place could name a root and a bus of its own. A changed answer starts a new
//! connection, everything that serves or asks here moves to it, and the old one closes. The agent does not restart for that.
//!
//! What the Hub answered last stays in a private file, so an agent that starts while the Hub is away still connects.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use orbit_bulk::identity::NodeKey as TlsKey;
use orbit_bus_client::client::{Delivery, Event, LogWriter, Request};
use orbit_bus_client::link::Tuning;
use orbit_bus_client::{Client, Config, Credentials, Error};
use orbit_bus_proto::control::HubPresence;
use orbit_bus_proto::fleet::{self, Notice};
use orbit_bus_proto::{Refusal, code};
use orbit_proto::node_key::{CERTIFY_PATH, Certified, Certify, NodeKey};
use orbit_proto::rpc;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_util::task::AbortOnDropHandle;

use crate::lane::HubKey;

/// The Hub does not answer this yet, such as while it starts. The node asks again.
const NOT_READY: &str = "hub.not_ready";
/// The Hub's answer is not what was asked for.
const ANSWER_INVALID: &str = "hub.answer_invalid";

/// How long the Hub's certificate counts, in seconds, and the age at which the node asks for the next one.
const CERTIFICATE: i64 = 24 * 60 * 60;
const RENEW: i64 = CERTIFICATE / 2;
/// How often the node looks at the certificate's age: a timer stands still while a Mac sleeps.
const LOOK: Duration = Duration::from_secs(10 * 60);
/// How long the bus may be unreachable, and the Hub away from it, before the node asks where the bus is.
const UNREACHABLE: Duration = Duration::from_secs(3);
const HUB_AWAY: Duration = Duration::from_secs(10);
/// The first and the longest pause between two such questions.
const ASK_PAUSE: Duration = Duration::from_secs(2);
const ASK_PAUSE_MAX: Duration = Duration::from_secs(30);
/// How long the Hub may take to answer over HTTP.
const HTTP: Duration = Duration::from_secs(10);
/// The largest answer the node reads.
const HTTP_ANSWER: usize = 64 * 1024;
/// How long a new connection may take while the old one still works.
const CONNECT: Duration = Duration::from_secs(15);
/// How long the old connection stays for the answers that are on their way.
const DRAIN: Duration = Duration::from_secs(30);
/// The first and the longest pause before a request or a registration is tried again.
const RETRY: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(2);
/// How long one question for a whole setting may take, and the pause after one that failed.
const FOLLOW: Duration = Duration::from_secs(30);
const FOLLOW_RETRY: Duration = Duration::from_secs(2);

/// Who the node is and where it finds the Hub.
#[derive(Debug, Clone)]
pub struct Settings {
    /// The Hub's private HTTP address, such as `http://10.6.0.1:8080`.
    pub hub_url: String,
    /// This node's name.
    pub node: String,
    /// This node's own key.
    pub key: Arc<NodeKey>,
    /// The Hub's key this node pinned.
    pub hub_key: HubKey,
    /// Where the last answer is kept.
    pub file: PathBuf,
    /// The Fleet Root CA certificate file. When it exists, an `https` Hub is trusted under it alone.
    pub fleet_root: Option<PathBuf>,
}

/// The Hub's HTTP address on a node that was set up for the message broker before this bus and has none: the Hub served at
/// the broker's host, on its default port. It is only where to ask. Nobody but the Hub this node pinned can answer there,
/// and the node keeps the address once it did ([`Bus::connected`]).
#[must_use]
pub fn former_hub_url(broker: &str) -> Option<String> {
    let first = broker.split(',').next()?.trim();
    let host = first.split_once("://").map_or(first, |(_, rest)| rest);
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let host = host.rsplit_once(':').map_or(host, |(host, _)| host);
    let host: IpAddr = host.trim_matches(['[', ']']).parse().ok()?;
    Some(format!("http://{}", SocketAddr::new(host, 8080)))
}

/// The last answer in the agent's state folder.
#[must_use]
pub fn state_file(state: &Path) -> PathBuf {
    state.join("bus.json")
}

/// A certificate with its key, and when the node asked for it, in Unix seconds.
#[derive(Clone, Serialize, Deserialize)]
struct Held {
    #[serde(flatten)]
    certified: Certified,
    key: String,
    asked_at: i64,
}

impl Held {
    /// What the last run kept, while it still counts.
    fn load(path: &Path) -> Option<Self> {
        let bytes = zeroize::Zeroizing::new(std::fs::read(path).ok()?);
        let Ok(held) = serde_json::from_slice::<Self>(&bytes) else {
            tracing::warn!(path = %path.display(), "the kept bus certificate is unreadable");
            return None;
        };
        (held.age() < CERTIFICATE).then_some(held)
    }

    fn save(&self, path: &Path) {
        let saved = serde_json::to_vec(self)
            .map(zeroize::Zeroizing::new)
            .map_err(std::io::Error::other)
            .and_then(|bytes| {
                orbit_atomic_file::Publish::new(0o600)
                    .create_parent(0o700)
                    .write(path, &bytes)
            });
        if let Err(error) = saved {
            // This run has it in memory.
            tracing::warn!(%error, path = %path.display(), "could not keep the bus certificate");
        }
    }

    /// A clock that went back makes it old: the node then asks again.
    fn age(&self) -> i64 {
        let age = now() - self.asked_at;
        if age < 0 { CERTIFICATE } else { age }
    }

    fn connect(&self) -> Result<Client, String> {
        let endpoints = &self.certified.endpoints;
        Client::start(Config {
            endpoints: endpoints
                .iter()
                .map(|endpoint| endpoint.parse())
                .collect::<Result<_, _>>()?,
            root: self.certified.root.clone(),
            credentials: Credentials::Certificate {
                certificate: self.certified.certificate.clone(),
                key: self.key.clone(),
            },
            tuning: Tuning::default(),
        })
    }

    /// Whether both lead to the same bus.
    fn same_bus(&self, other: &Self) -> bool {
        self.certified.endpoints == other.certified.endpoints
            && self.certified.root == other.certified.root
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The Hub's HTTP route for a certificate.
struct Certifier {
    http: reqwest::Client,
    url: String,
    node: String,
    key: Arc<NodeKey>,
    hub_key: HubKey,
}

impl Certifier {
    fn new(settings: &Settings) -> Result<Self, String> {
        let mut hardened = orbit_http::HardenedClient::new(HTTP, HTTP);
        let https = settings.hub_url.starts_with("https://");
        if https && let Some(path) = settings.fleet_root.as_ref().filter(|path| path.exists()) {
            let pem = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
            let root = reqwest::Certificate::from_pem(&pem)
                .map_err(|_| format!("{} is no PEM certificate", path.display()))?;
            hardened = hardened.root_certificate(root);
        }
        let http = hardened.builder().timeout(HTTP).build();
        Ok(Self {
            http: http.map_err(|e| format!("make the Hub client: {e}"))?,
            url: format!("{}{CERTIFY_PATH}", settings.hub_url.trim_end_matches('/')),
            node: settings.node.clone(),
            key: Arc::clone(&settings.key),
            hub_key: settings.hub_key.clone(),
        })
    }

    async fn ask(&self) -> Result<Held, String> {
        #[derive(Deserialize)]
        struct Data {
            data: Certified,
        }
        let hub = self.hub_key.get();
        let hub = hub.ok_or("this node has pinned no key of the Hub, so it can trust no answer")?;
        let key = TlsKey::generate()?;
        let asked_at = now();
        let request = Certify::sign(&self.key, &self.node, &key.public_pem(), asked_at);
        let sent = self.http.post(&self.url).json(&request).send().await;
        let response = sent.map_err(|e| format!("the Hub did not answer: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("the Hub gave no certificate: HTTP {status}"));
        }
        let read = orbit_http::read_bounded_json::<Data>(response, HTTP_ANSWER).await;
        let certified = read.map_err(|e| format!("read the certificate: {e}"))?.data;
        if !certified.verify(&hub, &request, now()) {
            return Err("the answer is not signed by the Hub this node pinned".into());
        }
        Ok(Held {
            certified,
            key: key.private_pem(),
            asked_at,
        })
    }
}

/// One connection while it is the agent's.
#[derive(Clone)]
struct Session {
    client: Client,
    /// Set before the agent itself ends the connection. What the bus then ends was not cancelled by anybody.
    leaving: Arc<AtomicBool>,
}

impl Session {
    fn new(client: Client) -> Self {
        Self {
            client,
            leaving: Arc::default(),
        }
    }

    fn is_connected(&self) -> bool {
        self.client.status().borrow().connected.is_some()
    }

    async fn close(self) {
        self.leaving.store(true, Ordering::Release);
        self.client.close().await;
    }
}

/// Tells whether a call that ends was cancelled, or ends because the agent leaves the connection it came over.
#[derive(Debug, Clone, Default)]
pub struct Leaving(Arc<AtomicBool>);

impl Leaving {
    /// Whether the agent leaves the connection.
    #[must_use]
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Says when something should be asked or told again.
#[derive(Debug)]
pub struct Due(watch::Receiver<u64>);

impl Due {
    fn new(mut signal: watch::Receiver<u64>) -> Self {
        if *signal.borrow() > 0 {
            signal.mark_changed();
        }
        Self(signal)
    }

    /// Waits until it is due. What became due since the last wait counts once.
    pub async fn wait(&mut self) {
        if self.0.changed().await.is_err() {
            std::future::pending().await
        }
    }
}

struct Inner {
    node: String,
    runtime: tokio::runtime::Handle,
    session: watch::Sender<Option<Session>>,
    endpoints: watch::Sender<Vec<String>>,
    connected: watch::Sender<bool>,
    /// Whether the Hub can be reached over the bus now.
    hub: watch::Sender<bool>,
    /// Counts up when the node can reach the Hub, or can reach it again.
    again: watch::Sender<u64>,
    /// Counts up with [`Self::again`], and when the Hub says that this changed.
    notices: HashMap<Notice, watch::Sender<u64>>,
}

/// The agent's connection to the bus. Every copy is the same one.
#[derive(Clone)]
pub struct Bus {
    inner: Arc<Inner>,
    _tasks: Arc<[AbortOnDropHandle<()>; 2]>,
}

impl std::fmt::Debug for Bus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bus")
            .field("node", &self.inner.node)
            .field("endpoints", &*self.inner.endpoints.borrow())
            .finish_non_exhaustive()
    }
}

/// Something the agent serves on the bus, on whichever connection it has. Dropped, it is served no more.
#[derive(Debug)]
pub struct Serving(#[expect(dead_code, reason = "dropping it is its use")] AbortOnDropHandle<()>);

impl Bus {
    /// Starts to connect and returns at once. Call it within the agent's runtime.
    ///
    /// # Errors
    /// The Fleet Root CA file cannot be read.
    pub fn start(settings: Settings) -> Result<Self, String> {
        let certifier = Certifier::new(&settings)?;
        let inner = Arc::new(Inner {
            node: settings.node,
            runtime: tokio::runtime::Handle::current(),
            session: watch::Sender::new(None),
            endpoints: watch::Sender::default(),
            connected: watch::Sender::default(),
            hub: watch::Sender::default(),
            again: watch::Sender::default(),
            notices: Notice::ALL
                .map(|notice| (notice, watch::Sender::default()))
                .into(),
        });
        let driver = Arc::clone(&inner).drive(certifier, settings.file);
        let listener = Arc::clone(&inner).listen();
        let tasks = [driver_task(driver), driver_task(listener)];
        Ok(Self {
            inner,
            _tasks: Arc::new(tasks),
        })
    }

    /// This node's name.
    #[must_use]
    pub fn node(&self) -> &str {
        &self.inner.node
    }

    /// Where the bus is that the agent uses or tries now.
    #[must_use]
    pub fn endpoints(&self) -> Vec<String> {
        self.inner.endpoints.borrow().clone()
    }

    /// Whether the agent is connected to the bus now, and every change of it.
    #[must_use]
    pub fn connected(&self) -> watch::Receiver<bool> {
        self.inner.connected.subscribe()
    }

    /// Whether the Hub can be reached over the bus now, and every change of it.
    #[must_use]
    pub fn hub(&self) -> watch::Receiver<bool> {
        self.inner.hub.subscribe()
    }

    /// Due when the node can reach the Hub, and each time it can again: a report the Hub needs goes out then.
    #[must_use]
    pub fn again(&self) -> Due {
        Due::new(self.inner.again.subscribe())
    }

    /// As [`Self::again`], and when the Hub says that `notice` changed.
    #[must_use]
    pub fn due(&self, notice: Notice) -> Due {
        Due::new(self.inner.notices[&notice].subscribe())
    }

    /// Asks or tells the Hub `what` ([`orbit_proto::ask`]) and waits up to `limit` for its answer. While the Hub or the
    /// bus is away it asks again, so the Hub can get one question twice.
    ///
    /// # Errors
    /// The Hub refused, or nobody answered in time. No error quotes the question or the answer.
    pub async fn ask<A: DeserializeOwned>(
        &self,
        what: &str,
        question: &(impl Serialize + Sync),
        limit: Duration,
    ) -> Result<A, Error> {
        let invalid = |why| Error::Refused(Refusal::new(ANSWER_INVALID, why));
        let question = serde_json::to_vec(question)
            .map(Bytes::from)
            .map_err(|_| invalid("the question is no JSON"))?;
        let subject = fleet::to_hub(what, &self.inner.node);
        let (deadline, mut pause) = (Instant::now() + limit, RETRY);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let asked = async {
                let session = self.inner.session().await;
                session.client.call(&subject, question.clone(), left).await
            };
            let late = || Refusal::new(code::TIMEOUT, "the Hub did not answer in time");
            let error = match timeout(left, asked).await {
                Err(_) => return Err(late().into()),
                Ok(Ok(answer)) => {
                    return serde_json::from_slice(&answer)
                        .map_err(|_| invalid("the Hub's answer is malformed"));
                }
                Ok(Err(error)) => error,
            };
            if !may_pass(&error) || Instant::now() + pause >= deadline {
                return Err(error);
            }
            sleep(pause).await;
            pause = (pause * 2).min(RETRY_MAX);
        }
    }

    /// [`Self::ask`] from a blocking thread.
    ///
    /// # Errors
    /// As [`Self::ask`].
    pub fn ask_blocking<A: DeserializeOwned>(
        &self,
        what: &str,
        question: &(impl Serialize + Sync),
        limit: Duration,
    ) -> Result<A, Error> {
        self.block_on(self.ask(what, question, limit))
    }

    /// Runs `work` on the agent's runtime from a blocking thread.
    pub fn block_on<T>(&self, work: impl Future<Output = T>) -> T {
        self.inner.runtime.block_on(work)
    }

    /// Keeps a whole setting as the Hub has it: asks `what` each time it is due and hands the answer to `take`. It asks
    /// again soon when that fails, and after the time `take` gives. It never ends.
    pub async fn follow<A, F>(&self, notice: Notice, what: &str, mut take: impl FnMut(A) -> F)
    where
        A: DeserializeOwned,
        F: Future<Output = anyhow::Result<Option<Duration>>>,
    {
        let mut turns = self.turns(notice, what);
        turns.first().await;
        loop {
            let taken = match self.ask(what, &(), FOLLOW).await {
                Ok(answer) => take(answer).await,
                Err(error) => Err(error.into()),
            };
            turns.after(taken).await;
        }
    }

    /// The turns [`Self::follow`] takes, for one that asks for `what` itself.
    #[must_use]
    pub fn turns<'a>(&self, notice: Notice, what: &'a str) -> Turns<'a> {
        Turns {
            due: self.due(notice),
            what,
            failed: false,
        }
    }

    /// Answers the Hub's calls on this node's subject `what` ([`fleet::to_node`]). `handler`'s future is dropped when the
    /// call is cancelled, and when the agent leaves the connection, which [`Leaving`] tells apart.
    #[must_use]
    pub fn serve_calls<F>(
        &self,
        what: &str,
        handler: impl Fn(Bytes, Leaving) -> F + Send + Sync + 'static,
    ) -> Serving
    where
        F: Future<Output = Result<Bytes, Refusal>> + Send + 'static,
    {
        let (subject, handler) = (self.own(what), Arc::new(handler));
        self.keep(move |session| {
            let (subject, handler) = (subject.clone(), Arc::clone(&handler));
            async move {
                let leaving = Leaving(session.leaving);
                let answer = move |request: Request| handler(request.payload, leaving.clone());
                session.client.serve_calls(&subject, answer).await
            }
        })
    }

    /// Answers the Hub's calls that read the node's state or signal it ([`orbit_proto::rpc`]), at most [`rpc::SLOTS`] at
    /// once.
    #[must_use]
    pub fn serve_rpc<H: rpc::Handler>(&self, handler: Arc<H>) -> Serving {
        #[derive(Deserialize)]
        struct Kind {
            kind: String,
        }
        let slots = Arc::new(tokio::sync::Semaphore::new(rpc::SLOTS));
        self.serve_calls(fleet::RPC, move |payload, _| {
            let (slots, handler) = (Arc::clone(&slots), Arc::clone(&handler));
            async move {
                // Whoever only waits for an order takes no slot from the call that cancels it.
                let waits = serde_json::from_slice::<Kind>(&payload)
                    .is_ok_and(|call| call.kind == <rpc::OrderOutcome as rpc::Call>::KIND);
                let _slot = if waits {
                    None
                } else {
                    slots.acquire().await.ok()
                };
                Ok(rpc::answer(handler, &payload).await.into())
            }
        })
    }

    /// Serves the live logs on this node's subject `what`. `handler`'s future is dropped when the reader leaves.
    #[must_use]
    pub fn serve_logs<F>(
        &self,
        what: &str,
        handler: impl Fn(Bytes, LogWriter) -> F + Send + Sync + 'static,
    ) -> Serving
    where
        F: Future<Output = Result<(), Refusal>> + Send + 'static,
    {
        let (subject, handler) = (self.own(what), Arc::new(handler));
        self.keep(move |session| {
            let (subject, handler) = (subject.clone(), Arc::clone(&handler));
            async move {
                let answer = move |request: Request, log| handler(request.payload, log);
                session.client.serve_logs(&subject, answer).await
            }
        })
    }

    fn own(&self, what: &str) -> String {
        fleet::to_node(&self.inner.node, what)
    }

    /// Opens something on every connection the agent has in turn. The earlier one stays until the next is open.
    fn keep<S, F>(&self, open: impl Fn(Session) -> F + Send + 'static) -> Serving
    where
        S: Send + 'static,
        F: Future<Output = Result<S, Error>> + Send,
    {
        let mut sessions = self.inner.session.subscribe();
        Serving(driver_task(async move {
            let mut held = None;
            loop {
                let Some(session) = sessions.borrow_and_update().clone() else {
                    if sessions.changed().await.is_err() {
                        return;
                    }
                    continue;
                };
                match open(session).await {
                    Ok(opened) => drop(held.replace(opened)),
                    Err(error) => {
                        tracing::warn!(%error, "could not serve the Hub yet");
                        sleep(RETRY_MAX).await;
                        continue;
                    }
                }
                if sessions.changed().await.is_err() {
                    return;
                }
            }
        }))
    }

    /// Leaves the bus. What still runs for the Hub is not cancelled: the journal answers it later.
    pub async fn close(&self) {
        let session = self.inner.session.borrow().clone();
        if let Some(session) = session {
            session.close().await;
        }
    }
}

/// When a setting is asked for: each time it is due, and again soon after a turn that failed.
#[derive(Debug)]
pub struct Turns<'a> {
    due: Due,
    what: &'a str,
    failed: bool,
}

impl Turns<'_> {
    /// Waits for the first turn.
    pub async fn first(&mut self) {
        self.due.wait().await;
    }

    /// Waits for the turn after one that ended with `result`: a failure, or after how long to ask again anyway.
    pub async fn after(&mut self, result: anyhow::Result<Option<Duration>>) {
        let what = self.what;
        let again = match result {
            Ok(again) => {
                self.failed = false;
                again
            }
            Err(error) => {
                // A Hub that restarts fails every attempt until it is back.
                if std::mem::replace(&mut self.failed, true) {
                    tracing::debug!(%error, what, "still without the Hub's setting; the last one stays");
                } else {
                    tracing::warn!(%error, what, "could not take the Hub's setting; the last one stays");
                }
                Some(FOLLOW_RETRY)
            }
        };
        let pause = async {
            match again {
                Some(pause) => sleep(pause).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = self.due.wait() => {}
            () = pause => {}
        }
    }
}

fn driver_task(task: impl Future<Output = ()> + Send + 'static) -> AbortOnDropHandle<()> {
    AbortOnDropHandle::new(tokio::spawn(task))
}

/// Whether the same question can be answered in a moment: the Hub, the bus or the connection is away.
fn may_pass(error: &Error) -> bool {
    match error {
        Error::Lost(_) => true,
        Error::Refused(refusal) => matches!(
            refusal.code.as_str(),
            NOT_READY | code::NO_SERVICE | code::SERVICE_LOST
        ),
        Error::Frame(_) => false,
    }
}

/// Why the node asks the Hub for a certificate and the bus's address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// It has none that counts.
    Missing,
    /// The one it has gets old.
    Old,
    /// The bus cannot be reached.
    Unreachable,
    /// The bus answers, and the Hub is not there.
    HubAway,
}

impl Inner {
    async fn session(&self) -> Session {
        let mut sessions = self.session.subscribe();
        loop {
            if let Some(session) = sessions.borrow_and_update().clone() {
                return session;
            }
            // The sender lives as long as `self`.
            let _ = sessions.changed().await;
        }
    }

    /// Keeps the agent on the bus the Hub names, with a certificate that counts.
    async fn drive(self: Arc<Self>, certifier: Certifier, file: PathBuf) {
        let mut held = Held::load(&file);
        if let Some(kept) = &held {
            match kept.connect() {
                Ok(client) => self.replace(client, kept),
                Err(error) => {
                    tracing::warn!(%error, "the kept bus certificate does not work");
                    held = None;
                }
            }
        }
        let mut pause = ASK_PAUSE;
        loop {
            let why = match &held {
                Some(held) => self.trouble(held, &mut pause).await,
                None => Why::Missing,
            };
            match certifier.ask().await {
                Ok(fresh) => {
                    if let Some(taken) = self.take(fresh, held.as_ref(), why).await {
                        taken.save(&file);
                        held = Some(taken);
                    }
                }
                Err(error) => tracing::warn!(%error, ?why, "no certificate for the message bus"),
            }
            sleep(pause).await;
            pause = (pause * 2).min(ASK_PAUSE_MAX);
        }
    }

    /// Waits until there is a reason to ask the Hub. `pause` starts anew once the bus and the Hub are both there.
    async fn trouble(&self, held: &Held, pause: &mut Duration) -> Why {
        let session = self.session().await;
        let (mut status, mut hub) = (session.client.status(), session.client.hub());
        let mut since: Option<(Why, Instant)> = None;
        loop {
            if held.age() >= RENEW {
                return Why::Old;
            }
            let connected = status.borrow_and_update().connected.is_some();
            let away = *hub.borrow_and_update() == HubPresence::Offline;
            let now = match (connected, away) {
                (false, _) => Some(Why::Unreachable),
                (true, true) => Some(Why::HubAway),
                (true, false) => None,
            };
            if now.is_none() {
                *pause = ASK_PAUSE;
            }
            if since.map(|(why, _)| why) != now {
                since = now.map(|why| (why, Instant::now()));
            }
            let left = u64::try_from(RENEW - held.age()).unwrap_or_default();
            let look = Instant::now() + LOOK.min(Duration::from_secs(left));
            let patience = since.map(|(why, since)| {
                let patience = if why == Why::Unreachable {
                    UNREACHABLE
                } else {
                    HUB_AWAY
                };
                (why, since + patience)
            });
            tokio::select! {
                () = sleep_until(patience.map_or(look, |(_, until)| until.min(look))) => {
                    if let Some((why, until)) = patience
                        && Instant::now() >= until
                    {
                        return why;
                    }
                }
                _ = status.changed() => {}
                _ = hub.changed() => {}
            }
        }
    }

    /// Moves to what the Hub answered, unless the connection the agent has is as good.
    async fn take(&self, fresh: Held, held: Option<&Held>, why: Why) -> Option<Held> {
        let current = self.session.borrow().clone();
        let works = current.filter(Session::is_connected);
        if works.is_some() && why != Why::Old && held.is_some_and(|held| held.same_bus(&fresh)) {
            return None;
        }
        let client = match fresh.connect() {
            Ok(client) => client,
            Err(error) => {
                tracing::warn!(%error, "the Hub's certificate does not work");
                return None;
            }
        };
        // A connection that works is given up only for another one that does.
        if works.is_some() && timeout(CONNECT, client.connected()).await.is_err() {
            tracing::warn!("the bus the Hub names does not answer; staying on the present one");
            client.close().await;
            return None;
        }
        self.replace(client, &fresh);
        Some(fresh)
    }

    fn replace(&self, client: Client, held: &Held) {
        let endpoints = held.certified.endpoints.clone();
        tracing::info!(?endpoints, "using the message bus");
        self.endpoints.send_replace(endpoints);
        let old = self.session.send_replace(Some(Session::new(client)));
        if let Some(old) = old {
            tokio::spawn(async move {
                if old.is_connected() {
                    sleep(DRAIN).await;
                }
                old.close().await;
            });
        }
    }

    /// Hears the Hub's notices on every connection, and tells what is due.
    async fn listen(self: Arc<Self>) {
        let mut sessions = self.session.subscribe();
        loop {
            let Some(session) = sessions.borrow_and_update().clone() else {
                let _ = sessions.changed().await;
                continue;
            };
            let heard = self.hear(&session.client);
            let mut status = session.client.status();
            let connected = async {
                loop {
                    let connected = status.borrow_and_update().connected.is_some();
                    self.connected
                        .send_if_modified(|now| std::mem::replace(now, connected) != connected);
                    if status.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            };
            tokio::select! {
                () = connected => {}
                error = heard => {
                    tracing::warn!(%error, "could not hear the Hub's notices");
                    self.hub.send_replace(false);
                    sleep(RETRY_MAX).await;
                }
                _ = sessions.changed() => {}
            }
        }
    }

    async fn hear(&self, client: &Client) -> Error {
        // Heard before anything is asked, so no change falls between the two.
        let pattern = format!("node.{}.notice.*", self.node);
        let mut notices = match client.subscribe(&pattern).await {
            Ok(notices) => notices,
            Err(error) => return error,
        };
        let mut hub = client.hub();
        hub.mark_changed();
        loop {
            tokio::select! {
                _ = hub.changed() => {
                    let online = *hub.borrow_and_update() != HubPresence::Offline;
                    self.hub.send_replace(online);
                    if online {
                        bump(&self.again);
                        self.notices.values().for_each(bump);
                    }
                }
                event = notices.next() => match event {
                    Ok(Event::Item(Delivery::Message { subject, .. })) => {
                        for (notice, due) in &self.notices {
                            if notice.subject(&self.node) == subject {
                                bump(due);
                            }
                        }
                    }
                    Ok(Event::Item(Delivery::Missed(_)) | Event::Interrupted) => {
                        self.notices.values().for_each(bump);
                    }
                    Ok(Event::Current) => {}
                    Err(error) => return error,
                }
            }
        }
    }
}

fn bump(due: &watch::Sender<u64>) {
    due.send_modify(|count| *count += 1);
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::test_bus::{Fleet, SOON, within};

    /// A bus that moves is followed in the process: what is served, asked and followed goes on over the new one, and an
    /// answer that is still due is not taken for cancelled.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_agent_moves_to_another_bus_without_a_restart() {
        let mut fleet = Fleet::new("mini").await;
        let bus = fleet.agent();
        let cancelled = Arc::new(Mutex::new(Vec::new()));
        let _serving = bus.serve_calls(fleet::RPC, {
            let cancelled = Arc::clone(&cancelled);
            move |payload, leaving| {
                struct Dropped(Arc<Mutex<Vec<bool>>>, Leaving, bool);
                impl Drop for Dropped {
                    fn drop(&mut self) {
                        if !self.2 {
                            self.0.lock().unwrap().push(!self.1.is_set());
                        }
                    }
                }
                let call = Dropped(Arc::clone(&cancelled), leaving, false);
                async move {
                    let mut call = call;
                    if payload == "wait" {
                        std::future::pending::<()>().await;
                    }
                    call.2 = true;
                    Ok(payload)
                }
            }
        });
        let answers = Arc::new(Mutex::new(Vec::new()));
        let followed = {
            let (bus, answers) = (bus.clone(), Arc::clone(&answers));
            tokio::spawn(async move {
                bus.follow(Notice::Egress, "echo", |answer: String| {
                    answers.lock().unwrap().push(answer);
                    std::future::ready(Ok(None))
                })
                .await;
            })
        };
        fleet.reached(&bus).await;
        assert_eq!(fleet.call(fleet::RPC, "one").await.unwrap(), "one");
        within(|| !answers.lock().unwrap().is_empty()).await;
        assert_eq!(fleet.certificates(), 1);
        let waiting = {
            let hub = fleet.hub();
            let subject = fleet::to_node("mini", fleet::RPC);
            tokio::spawn(async move { hub.call(&subject, "wait".into(), SOON).await })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;

        // The old bus is gone, and the Hub is on another one.
        fleet.move_bus().await;
        fleet.reached(&bus).await;
        assert_eq!(bus.endpoints(), fleet.endpoints());
        assert_eq!(fleet.call(fleet::RPC, "two").await.unwrap(), "two");
        within(|| answers.lock().unwrap().len() >= 2).await;
        assert!(waiting.await.unwrap().is_err());
        within(|| !cancelled.lock().unwrap().is_empty()).await;
        assert_eq!(
            *cancelled.lock().unwrap(),
            [false],
            "the agent left, nobody cancelled"
        );
        followed.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_restarted_agent_connects_while_the_hubs_http_is_away() {
        let fleet = Fleet::new("mini").await;
        let bus = fleet.agent();
        fleet.reached(&bus).await;
        bus.close().await;
        drop(bus);
        let file = fleet.settings().file;
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(&file).unwrap().permissions(),
        );
        assert_eq!(mode & 0o777, 0o600);
        fleet.stop_http();
        let bus = fleet.agent();
        fleet.reached(&bus).await;
        let answer: String = bus.ask("echo", &"hi", SOON).await.unwrap();
        assert_eq!(answer, "\"hi\"");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hub_that_is_not_ready_is_asked_again_and_a_refusal_is_final() {
        let fleet = Fleet::new("mini").await;
        let bus = fleet.agent();
        let answer: String = bus.ask("later", &(), SOON).await.unwrap();
        assert_eq!(answer, "ready");
        let refused = bus.ask::<()>("denied", &"hunter2", SOON).await.unwrap_err();
        assert_eq!(refused.code(), Some("test.denied"));
        let malformed = bus.ask::<u64>("echo", &"hunter2", SOON).await.unwrap_err();
        assert_eq!(malformed.code(), Some(ANSWER_INVALID));
        assert!(!malformed.to_string().contains("hunter2"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_notice_asks_for_the_whole_setting_again() {
        let fleet = Fleet::new("mini").await;
        let bus = fleet.agent();
        let mut due = bus.due(Notice::Managed);
        let mut other = bus.due(Notice::Egress);
        timeout(SOON, due.wait()).await.unwrap();
        timeout(SOON, other.wait()).await.unwrap();
        fleet.notify(Notice::Managed).await;
        timeout(SOON, due.wait()).await.unwrap();
        let quiet = timeout(Duration::from_millis(200), other.wait()).await;
        assert!(quiet.is_err(), "a notice is about one setting");
        // A Hub that comes back is asked for everything.
        fleet.restart_hub().await;
        timeout(SOON, due.wait()).await.unwrap();
        timeout(SOON, other.wait()).await.unwrap();
    }

    /// Whoever answers in the Hub's place names its own root and its own bus. The node goes to neither, and keeps nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_answer_that_the_pinned_hub_did_not_sign_is_worth_nothing() {
        let fleet = Fleet::new("mini").await;
        for pinned in [None, Some([7; 32])] {
            let settings = Settings {
                hub_key: HubKey::new(pinned),
                ..fleet.settings()
            };
            let file = settings.file.clone();
            let bus = Bus::start(settings).unwrap();
            sleep(Duration::from_millis(500)).await;
            assert!(!*bus.connected().borrow() && bus.endpoints().is_empty());
            assert!(!file.exists());
        }
        assert_eq!(
            fleet.certificates(),
            1,
            "without a pinned key it does not even ask"
        );
        let bus = fleet.agent();
        fleet.reached(&bus).await;
    }

    #[test]
    fn a_node_from_before_the_bus_finds_the_hub_at_its_brokers_host() {
        for (broker, hub) in [
            ("nats://10.6.0.1:4222", Some("http://10.6.0.1:8080")),
            ("tls://10.8.0.1:4323", Some("http://10.8.0.1:8080")),
            (
                "nats://[fd00::1]:4222,nats://10.6.0.9:4222",
                Some("http://[fd00::1]:8080"),
            ),
            ("nats://broker.example:4222", None),
            ("", None),
        ] {
            assert_eq!(former_hub_url(broker).as_deref(), hub, "{broker}");
        }
    }

    #[test]
    fn a_certificate_gets_old_and_a_clock_that_went_back_makes_it_old() {
        let held = |asked_at| Held {
            certified: Certified {
                certificate: String::new(),
                root: String::new(),
                endpoints: vec!["quic://10.6.0.1:4470".into()],
                expires_at: 0,
                signature: String::new(),
            },
            key: String::new(),
            asked_at,
        };
        assert!(held(now()).age() < RENEW);
        assert!(held(now() - RENEW).age() >= RENEW);
        assert!(held(now() + 600).age() >= CERTIFICATE);
        let dir = tempfile::tempdir().unwrap();
        let file = state_file(dir.path());
        held(now() - CERTIFICATE).save(&file);
        assert!(Held::load(&file).is_none());
        held(now()).save(&file);
        assert!(Held::load(&file).is_some());
        std::fs::write(&file, "{").unwrap();
        assert!(Held::load(&file).is_none());
    }
}
