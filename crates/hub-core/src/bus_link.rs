//! The Hub's connection to the message bus, beside NATS while the fleet moves from one to the other.
//!
//! The bus runs on the node that holds the `bus` role, or at `ORBIT_BUS_ENDPOINT` when none does. [`follow`] looks for it in
//! the background, however late it starts and wherever it moves. The Hub makes itself a certificate, dials that address, and
//! does the same for every connection it gets: it gives the bus the list of who may connect ([`crate::bus_access`]). Until
//! then the bus lets in nobody else.
//!
//! NATS serves the whole fleet without the bus. Only [`usable`] says that it can be used now. What a bus that is away can hold
//! up are the orders that went over it before ([`crate::bus_orders`]), and a revocation, only of a node that got something to
//! connect to it with ([`AccessRemoval`]): that bus keeps the list it has, and lets the node in until the Hub is back.
//!
//! The Hub's certificate and the root it trusts the bus by belong to one client. A replaced Fleet Root CA, or a certificate
//! that gets old, makes a new one ([`outdated`]).
//!
//! The nodes learn the bus's address when they ask for their certificate ([`certify`]). Those that are on the bus count as
//! online ([`presence::follow_bus`]), and the Hub answers there what it answers over NATS ([`crate::asks`]).
//!
//! What the Hub tells everybody goes out on both transports. Here it is a notice, which says only that something changed
//! ([`Link::notify`], [`Link::tell_apps`]). It waits in a queue of its own, so the bus never holds up whoever tells it, and
//! nothing says whether it arrived: whoever connects, or sees the Hub come back, reads everything again.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{PoisonError, RwLock};
use std::time::Duration;

use axum::body::Bytes;
use chrono::{DateTime, TimeDelta, Utc};
use orbit_bus_client::client::LogReader;
use orbit_bus_client::link::{CONNECTION_WINDOW, Tuning};
use orbit_bus_client::{Client, Config, Credentials, Error};
use orbit_bus_proto::fleet;
pub use orbit_bus_proto::fleet::Notice;
use orbit_bus_proto::inspect::Report;
use orbit_bus_proto::{Endpoint, Id, PORT, Principal, code, principal::generation_name};
use orbit_extension::BusMetrics;
use orbit_proto::node_key::{Certified, Certify};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::access::{self, RevokeFailureCode, WireGuardNetwork};
use crate::bus_access::SyncError;
use crate::bus_orders::{self, Calls};
use crate::node_id::NodeId;
use crate::{AppState, bus_role, db, pki, presence};

mod telemetry;

/// How long the Hub's certificate lasts. Each client gets a new one, and makes way for the next after half of that.
const HUB_CERTIFICATE: TimeDelta = TimeDelta::days(365);
/// How long a node's certificate lasts, unless the Fleet Root CA ends sooner. Its agent asks for a new one well before.
const NODE_CERTIFICATE: TimeDelta = TimeDelta::hours(24);
/// How many bytes may wait for the Hub, which talks to the whole fleet over one connection.
pub(crate) const HUB_WINDOW: usize = 4 * CONNECTION_WINDOW;
/// How often the Hub looks where the records say the bus is. `orbit-hub bus-config` gives the role from another process, so
/// no signal within this one tells of every change.
const LOOK: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 2000 });
/// How long the Hub waits before it gives the bus the list again that it did not take. Changes meanwhile go along.
const RETRY: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 2000 });
/// How long the bus may take to confirm the list, and to cut off whoever a change of it revokes. Longer than a connection to
/// a bus that is gone takes to end ([`Tuning::idle`]), so that one never passes for a bus that refuses.
const CONFIRM: Duration = Duration::from_secs(20);
/// How long the Hub stays away from a bus on which another Hub took its place. Two that run at once must not take turns
/// all the time, and one that ran by mistake must not end the link for good.
const SUPERSEDED: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
/// How long the Hub finds nobody at a bus that said it stops before it counts as gone. A restart takes less, and there is time for
/// more than one attempt to connect.
const GONE: Duration = Duration::from_millis(if cfg!(any(test, feature = "test-fixtures")) {
    1000
} else {
    30_000
});
/// How long after a start of the Hub its jobs wait for a node that is known from the bus. The Hub finds a bus that runs within
/// seconds, and an agent that lost it too connects again soon.
const FIRST_LOOK: Duration = Duration::from_secs(if cfg!(any(test, feature = "test-fixtures")) {
    5
} else {
    120
});
/// How long a caller that goes on either way waits for the bus to know its change.
const TELL: Duration = Duration::from_secs(5);

/// A client on its way to the bus or on it, and what it was made for.
#[derive(Debug, Clone)]
pub struct Dialed {
    client: Client,
    /// Where the records said the bus is.
    at: Endpoint,
    /// The Fleet Root CA certificate it trusts the bus by, PEM.
    root: String,
    /// When its own certificate is old enough for a new one.
    renew: DateTime<Utc>,
    /// What waits to be published, in order: each subject with its payload. The last copy ends [`send_notices`].
    notices: mpsc::UnboundedSender<(String, Bytes)>,
}

impl Dialed {
    fn connection(&self) -> Option<Id> {
        let status = self.client.status();
        let status = status.borrow();
        status.connected.as_ref().map(|c| c.connection_id)
    }

    /// Whether whoever connects at `now` can still trust the server's certificate, as the Hub did when its own connection
    /// began. True without a connection: nothing says otherwise.
    fn server_counts(&self, now: DateTime<Utc>) -> bool {
        let status = self.client.status();
        let status = status.borrow();
        let certificate = status.connected.as_ref().map(|c| &c.server_certificate);
        certificate.is_none_or(|der| pki::ends_at_der(der).is_ok_and(|end| now < end))
    }
}

/// Held by whoever waits for an order.
pub(crate) struct Waits<'a> {
    link: &'a Link,
    order: (String, String),
    /// Its end wakes [`Link::abandoned`].
    notify: bool,
}

impl Waits<'_> {
    /// Ends the wait for an order that did not go out over the bus. Nobody gave one up, so nobody looks for what became of it.
    pub(crate) fn dismiss(mut self) {
        self.notify = false;
    }
}

impl Drop for Waits<'_> {
    fn drop(&mut self) {
        let mut waits = self
            .link
            .waits
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = waits.get_mut(&self.order) {
            *count -= 1;
            if *count == 0 {
                waits.remove(&self.order);
            }
        }
        drop(waits);
        if self.notify {
            self.link.abandoned.notify_one();
        }
    }
}

/// The Hub's end of the bus.
#[derive(Debug, Default)]
pub struct Link {
    /// `ORBIT_BUS_ENDPOINT`.
    configured: Option<Endpoint>,
    /// The client that [`follow`] keeps on the bus.
    client: RwLock<Option<Dialed>>,
    /// How many wait for each order and node ([`Waits`]).
    waits: std::sync::Mutex<HashMap<(String, String), usize>>,
    /// Somebody gave up waiting for an order.
    abandoned: tokio::sync::Notify,
    /// When the Hub began to look for the bus after its start.
    began: std::sync::OnceLock<Instant>,
    /// How often a bus ended the Hub's connection because it stops.
    shut: tokio::sync::watch::Sender<u64>,
    /// How often the records got the receipt of an order.
    receipts: tokio::sync::watch::Sender<u64>,
    /// What happened on this link since the Hub started.
    telemetry: telemetry::Telemetry,
    /// Tests: how long one call for an order may stay open.
    #[cfg(any(test, feature = "test-fixtures"))]
    calls: std::sync::Mutex<Option<Calls>>,
    /// Tests: how long the Hub's certificate lasts.
    #[cfg(any(test, feature = "test-fixtures"))]
    lifetime: std::sync::Mutex<Option<TimeDelta>>,
    /// Tests: where the bus at an address of the records really listens.
    #[cfg(any(test, feature = "test-fixtures"))]
    listening: std::sync::Mutex<HashMap<String, Endpoint>>,
}

impl Link {
    /// The link of a Hub that finds the bus at `configured` while no node holds the role.
    #[must_use]
    pub fn new(configured: Option<Endpoint>) -> Self {
        Self {
            configured,
            ..Self::default()
        }
    }

    fn hold(&self, client: Option<Dialed>) {
        *self.client.write().unwrap_or_else(PoisonError::into_inner) = client;
    }

    /// The client. It may be connecting.
    pub fn client(&self) -> Option<Dialed> {
        self.client
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Counts the caller as one that waits for the order `id` of `node`.
    pub(crate) fn wait_for(&self, id: &str, node: &str) -> Waits<'_> {
        let order = (id.to_owned(), node.to_owned());
        let mut waits = self.waits.lock().unwrap_or_else(PoisonError::into_inner);
        *waits.entry(order.clone()).or_default() += 1;
        Waits {
            link: self,
            order,
            notify: true,
        }
    }

    /// Whether somebody waits for the order `id` of `node`.
    pub(crate) fn waits(&self, id: &str, node: &str) -> bool {
        let waits = self.waits.lock().unwrap_or_else(PoisonError::into_inner);
        waits.contains_key(&(id.to_owned(), node.to_owned()))
    }

    /// Returns once somebody stopped to wait for an order since the last time.
    pub(crate) async fn abandoned(&self) {
        self.abandoned.notified().await;
    }

    /// Whether the Hub started so lately, `asked` being when somebody began to wait, that a node may be on the bus which the Hub did
    /// not see there yet. The time counts from when it began to look for the bus, as its start may take a while before that.
    fn first_look(&self, asked: Instant) -> bool {
        let began = self.began.get().copied().unwrap_or(asked);
        began.elapsed() < FIRST_LOOK
    }

    /// A receiver that changes whenever the bus itself says that it stops. The network going away does not change it.
    pub fn shut(&self) -> tokio::sync::watch::Receiver<u64> {
        self.shut.subscribe()
    }

    /// A receiver that changes whenever the records got the receipt of some order. Whoever waits for one subscribes before reading
    /// the records, and misses none.
    pub(crate) fn receipts(&self) -> tokio::sync::watch::Receiver<u64> {
        self.receipts.subscribe()
    }

    /// Wakes whoever waits for a receipt, after that was committed.
    pub(crate) fn receipt_stored(&self) {
        self.receipts.send_modify(|count| *count += 1);
    }

    /// How long one call for an order may stay open.
    pub(crate) fn calls(&self) -> Calls {
        #[cfg(any(test, feature = "test-fixtures"))]
        if let Some(calls) = *self.calls.lock().expect("no test panicked with it") {
            return calls;
        }
        Calls::ORDER
    }

    /// Tests: a call for an order stays open for so long.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn limit_calls(&self, calls: Calls) {
        *self.calls.lock().expect("no test panicked with it") = Some(calls);
    }

    /// Calls whoever serves `subject`, for up to `limit`, over the connection there is now. Unlike [`Client::call`] it never
    /// waits for one: the caller decides whether to send again once the Hub is back.
    ///
    /// # Errors
    /// [`Error::Lost`] when the Hub is not on the bus, or leaves it, or as [`Client::call`].
    pub(crate) async fn call(
        &self,
        subject: &str,
        payload: Bytes,
        limit: Duration,
    ) -> Result<Bytes, Error> {
        let open = self.telemetry.call();
        let result = self
            .now(async |client| client.call(subject, payload, limit).await)
            .await;
        open.completed(&result);
        result
    }

    /// What the bus says of itself now. None while the Hub is not on it, or when no answer comes within `limit`. It is no
    /// [`Self::call`], so whoever watches the bus does not change what the Hub counts.
    pub(crate) async fn inspect(&self, limit: Duration) -> Option<Report> {
        let asked = self.now(async |client| client.inspect().await);
        let why = match tokio::time::timeout(limit, asked).await {
            Ok(Ok(report)) => return Some(report),
            Ok(Err(error)) => bus_orders::reason(&error).to_owned(),
            Err(_) => code::TIMEOUT.to_owned(),
        };
        tracing::debug!(%why, "the message bus does not tell its state");
        None
    }

    /// What the Hub counted on this link, and what the bus says of itself within `inspect_timeout`.
    pub(crate) async fn metrics(&self, inspect_timeout: Duration) -> BusMetrics {
        let broker = self.inspect(inspect_timeout).await;
        // Read only now: the link may have ended while the bus was asked.
        let hub = self.telemetry.read(self.connected());
        BusMetrics {
            broker: broker.filter(|_| hub.connected),
            hub,
        }
    }

    /// Opens the live log `subject` over the connection there is now. The log ends with that connection.
    ///
    /// # Errors
    /// As [`Self::call`]. A refusal comes with the first [`LogReader::next`].
    pub(crate) async fn open_log(&self, subject: &str, payload: Bytes) -> Result<LogReader, Error> {
        self.now(async |client| client.open_log(subject, payload).await)
            .await
    }

    /// Does `work` over the connection there is now, and gives it up when that ends.
    async fn now<T>(
        &self,
        work: impl AsyncFnOnce(&Client) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let away = || Error::Lost("the Hub is not on the message bus".into());
        let dialed = self.client().ok_or_else(away)?;
        let mut status = dialed.client.status();
        let connection = dialed.connection().ok_or_else(away)?;
        let left = status.wait_for(|now| {
            let now = now.connected.as_ref().map(|c| c.connection_id);
            now != Some(connection)
        });
        tokio::select! {
            biased;
            done = work(&dialed.client) => done,
            _ = left => Err(away()),
        }
    }

    /// Whether the Hub has a connection to the bus now.
    pub(crate) fn connected(&self) -> bool {
        self.client()
            .is_some_and(|dialed| dialed.connection().is_some())
    }

    /// Queues `payload` for everybody who hears `subject`. Nobody does while the Hub is away.
    fn publish(&self, subject: String, payload: Bytes) {
        let on_it = |dialed: &Dialed| dialed.connection().is_some();
        if let Some(dialed) = self.client().filter(on_it) {
            // Without a receiver the client was given up.
            let _ = dialed.notices.send((subject, payload));
        }
    }

    /// Tells `node` over the bus that something changed, after that was committed. Never waits.
    pub fn notify(&self, node: NodeId, notice: Notice) {
        self.publish(notice.subject(&node.to_string()), Bytes::new());
    }

    /// [`Self::notify`] for the node called `node`.
    pub async fn notify_node(&self, node: &str, notice: Notice) {
        if !self.connected() {
            return;
        }
        match db::node_ids::find(node).await {
            Ok(Some(id)) => self.notify(id, notice),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, %node, notice = notice.name(), "cannot read whom to tell over the message bus");
            }
        }
    }

    /// [`Self::notify`] for every node that may be on the bus. The Hub may learn a moment late that one came, so it does not
    /// matter whom it sees there.
    pub async fn notify_all(&self, notice: Notice) {
        if !self.connected() {
            return;
        }
        match db::bus_access::nodes().await {
            Ok(nodes) => nodes.keys().for_each(|node| self.notify(*node, notice)),
            Err(error) => {
                tracing::warn!(%error, notice = notice.name(), "cannot read whom to tell over the message bus");
            }
        }
    }

    /// Tells people's apps over the bus that something changed, after that was committed. Never waits.
    pub fn tell_apps(&self, notice: &impl serde::Serialize) {
        match serde_json::to_vec(notice) {
            Ok(payload) => self.publish(fleet::CONN_EVENTS.to_owned(), payload.into()),
            Err(_) => tracing::error!("a notice for the apps is no JSON"),
        }
    }

    /// Tests: the bus at `address` of the records listens at `endpoint`.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn listens(&self, address: &str, endpoint: Endpoint) {
        let mut listening = self.listening.lock().expect("no test panicked with it");
        listening.insert(address.to_owned(), endpoint);
    }

    /// Tests: what to dial for `endpoint` of the records.
    #[cfg(any(test, feature = "test-fixtures"))]
    fn dialed(&self, endpoint: Endpoint) -> Endpoint {
        let listening = self.listening.lock().expect("no test panicked with it");
        listening.get(&endpoint.host).cloned().unwrap_or(endpoint)
    }
}

/// `ORBIT_BUS_ENDPOINT`, `quic://<address>:<port>`: a bus that runs although no node holds its role. Unset or empty is none.
///
/// # Errors
/// It is no such text, or names an address outside `network`, the only place the bus is served.
pub fn configured(network: WireGuardNetwork) -> anyhow::Result<Option<Endpoint>> {
    match std::env::var("ORBIT_BUS_ENDPOINT") {
        Ok(text) => parse_configured(&text, network),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => anyhow::bail!("ORBIT_BUS_ENDPOINT: {error}"),
    }
}

fn parse_configured(text: &str, network: WireGuardNetwork) -> anyhow::Result<Option<Endpoint>> {
    if text.is_empty() {
        return Ok(None);
    }
    let endpoint: Endpoint = text
        .parse()
        .map_err(|error| anyhow::anyhow!("ORBIT_BUS_ENDPOINT: {error}"))?;
    anyhow::ensure!(
        network.address(&endpoint.host).is_some(),
        "ORBIT_BUS_ENDPOINT must name a host address inside ORBIT_WIREGUARD_CIDR"
    );
    Ok(Some(endpoint))
}

/// Where the bus is: the address of the node that holds the role, in the fleet's network, or the configured one. None when
/// the fleet has no bus.
///
/// # Errors
/// The records could not be read, or that node has no address in the network.
pub async fn endpoint(state: &AppState) -> db::Result<Option<Endpoint>> {
    let holder = db::sql(
        "SELECT n.name, n.wireguard_ip FROM node_roles r JOIN nodes n ON n.id = r.node
         WHERE r.role = 'bus' AND r.status = 'active'",
    )?
    .select_one()
    .await?;
    let Some(row) = holder else {
        return Ok(state.bus_link.configured.clone());
    };
    let (node, address): (String, Option<String>) = (row.try_get(0)?, row.try_get(1)?);
    let address = bus_role::address(&node, address.as_deref()).map_err(laravel::Error::msg)?;
    Ok(Some(Endpoint {
        host: address.to_string(),
        port: PORT,
    }))
}

/// Dials the bus at `endpoint` as the Hub. The client connects, and connects again, by itself.
async fn dial(
    #[cfg_attr(not(any(test, feature = "test-fixtures")), allow(unused_variables))]
    state: &AppState,
    at: Endpoint,
    now: DateTime<Utc>,
) -> anyhow::Result<Dialed> {
    let (endpoint, lifetime) = (at.clone(), HUB_CERTIFICATE);
    #[cfg(any(test, feature = "test-fixtures"))]
    let (endpoint, lifetime) = (
        state.bus_link.dialed(endpoint),
        (*state
            .bus_link
            .lifetime
            .lock()
            .expect("no test panicked with it"))
        .unwrap_or(lifetime),
    );
    let root = pki::root().await?;
    let key = rcgen::KeyPair::generate()?;
    let certificate = pki::issue_bus(
        &root,
        &Principal::Hub,
        &[],
        &key.public_key_pem(),
        lifetime,
        now,
    )?;
    let client = Client::start(Config {
        endpoints: vec![endpoint],
        root: root.certificate.clone(),
        credentials: Credentials::Certificate {
            certificate,
            key: key.serialize_pem(),
        },
        tuning: tuning(),
    })
    .map_err(anyhow::Error::msg)?;
    let (notices, queued) = mpsc::unbounded_channel();
    tokio::spawn(send_notices(client.clone(), queued));
    Ok(Dialed {
        client,
        at,
        root: root.certificate,
        renew: now + lifetime / 2,
        notices,
    })
}

/// Publishes what is queued, in order. A connection that stands still holds up the queue until the client notices, and what
/// waits then is lost with it.
async fn send_notices(client: Client, mut queued: mpsc::UnboundedReceiver<(String, Bytes)>) {
    while let Some((subject, payload)) = queued.recv().await {
        if let Err(error) = client.publish(&subject, payload).await {
            let why = bus_orders::reason(&error);
            tracing::debug!(%subject, why, "a notice did not reach the message bus");
        }
    }
}

fn tuning() -> Tuning {
    let tuning = Tuning {
        connection_window: HUB_WINDOW,
        ..Tuning::default()
    };
    // Tests cut the Hub off and wait until it notices.
    #[cfg(any(test, feature = "test-fixtures"))]
    let tuning = Tuning {
        keep_alive: Duration::from_millis(400),
        idle: Duration::from_secs(2),
        ..tuning
    };
    tuning
}

/// Keeps the Hub on the bus the records name, wherever and whenever it runs. Never ends, and nothing depends on it: a fleet
/// without a bus, or with one that is down, is served by NATS alone.
pub async fn follow(state: AppState) {
    state.bus_link.began.get_or_init(Instant::now);
    let mut said = String::new();
    loop {
        let started = async {
            let endpoint = endpoint(&state)
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            anyhow::Ok(match endpoint {
                Some(endpoint) => Some(dial(&state, endpoint, Utc::now()).await?),
                None => None,
            })
        }
        .await;
        match started {
            Ok(Some(dialed)) => {
                said.clear();
                tracing::info!(endpoint = %dialed.at, "following the message bus");
                state.bus_link.hold(Some(dialed.clone()));
                let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
                let stopped = async { drop(stopped.await) };
                let client = dialed.client.clone();
                let mut online = std::pin::pin!(presence::follow_bus(&state, &client, stopped));
                let superseded = tokio::select! {
                    () = give_lists(&state, &dialed) => true,
                    () = outdated(&state, &dialed) => false,
                    () = answer_nodes(&state, &dialed.client) => false,
                    () = bus_orders::settle(&state) => false,
                    () = note_shutdowns(&state, &dialed.client) => false,
                    () = &mut online => false,
                };
                state.bus_link.hold(None);
                // It ends only now, so it was not over above.
                drop(stop);
                online.await;
                if superseded {
                    tracing::error!(endpoint = %dialed.at, "another Hub took this one's place on the message bus");
                    tokio::select! {
                        () = tokio::time::sleep(SUPERSEDED) => {}
                        () = outdated(&state, &dialed) => {}
                    }
                }
                dialed.client.close().await;
                continue;
            }
            Ok(None) => said.clear(),
            Err(error) => {
                let error = format!("{error:#}");
                if error != said {
                    tracing::warn!(%error, "cannot dial the message bus; trying again");
                    said = error;
                }
            }
        }
        tokio::time::sleep(LOOK).await;
    }
}

/// Answers the nodes over `client` until the caller gives it up. It is one service for the client's whole life, which opens it
/// again on each connection. A node that is quicker than that finds nobody (`bus.no_service`), and asks again.
///
/// It is apart from the list of who may connect, so a bus that refuses the service still gets every revocation.
async fn answer_nodes(state: &AppState, client: &Client) {
    loop {
        match state.asks.serve(client).await {
            Ok(_serving) => std::future::pending().await,
            Err(error) => {
                tracing::warn!(%error, "the message bus does not take the Hub's answers; trying again");
                tokio::time::sleep(RETRY).await;
            }
        }
    }
}

/// Returns once the Hub needs another client than `dialed`:
///
/// - The records name another bus, or none. Records that cannot be read, or that name a holder without a usable address, name
///   no other.
/// - Its certificate gets old.
/// - The Fleet Root CA was replaced, and the client lost the bus. Until then the bus runs under the former root as well, and
///   takes the Hub's revocations on the connection it has. The node's converge restarts it under the new one.
async fn outdated(state: &AppState, dialed: &Dialed) {
    let mut counted = true;
    loop {
        tokio::time::sleep(LOOK).await;
        let counts = dialed.server_counts(Utc::now());
        if counted && !counts {
            tracing::warn!(endpoint = %dialed.at, "the message bus's certificate ended; it takes nobody new until it has another one");
        }
        counted = counts;
        match endpoint(state).await {
            Ok(now) if now.as_ref() != Some(&dialed.at) => return,
            Ok(_) => {}
            Err(error) => tracing::debug!(%error, "cannot tell where the message bus is"),
        }
        if Utc::now() >= dialed.renew {
            return;
        }
        if dialed.connection().is_none() && !trusts(dialed).await {
            return;
        }
    }
}

/// Whether the root `dialed` trusts the bus by is the fleet's. One that cannot be read is no other.
async fn trusts(dialed: &Dialed) -> bool {
    match db::pki::root_certificate().await {
        Ok(root) => root.as_ref() == Some(&dialed.root),
        Err(error) => {
            tracing::debug!(%error, "cannot read the Fleet Root CA");
            true
        }
    }
}

/// Gives the bus the whole list with each new connection, and every change of it. Returns when another Hub took this one's
/// place, or the client ended.
async fn give_lists(state: &AppState, dialed: &Dialed) {
    let Dialed { client, at, .. } = dialed;
    let mut status = client.status();
    let mut given = None;
    let mut counted = None;
    // When the bus gets the changes that the Hub heard of. Kept here, as whatever ends the wait below would lose it.
    let mut due = None;
    loop {
        let connected = {
            let now = status.borrow_and_update();
            if now.last_error.as_ref().and_then(Error::code) == Some(code::HUB_SUPERSEDED) {
                return;
            }
            now.connected.as_ref().map(|c| c.connection_id)
        };
        if let Some(new) = connected.filter(|_| connected != given) {
            // A list that the bus did not take is given again over the same connection.
            if counted.replace(new) != Some(new) {
                state.bus_link.telemetry.connected();
            }
            unbar(state).await;
            let took =
                tokio::time::timeout(CONFIRM, state.bus_access.connected(client, at, new)).await;
            let error = match took {
                Ok(Ok(())) => {
                    tracing::info!("the message bus took the list of who may connect");
                    given = connected;
                    continue;
                }
                Ok(Err(error)) => error.to_string(),
                Err(_) => "no answer in time".to_owned(),
            };
            tracing::warn!(%error, "the message bus did not take the list of who may connect");
            tokio::time::sleep(RETRY).await;
            continue;
        }
        if due.is_none() && !state.bus_access.barred().is_empty() {
            // Nobody has to say when a change ends that was given up.
            due = Some(Instant::now() + RETRY);
        }
        tokio::select! {
            changed = status.changed() => if changed.is_err() {
                return;
            },
            // Every change of the records, whether or not somebody waits for it. A new connection meanwhile brings all.
            () = state.bus_access.retry(), if due.is_none() => due = Some(Instant::now() + RETRY),
            () = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                due = None;
                if let Err(code) = sync(state).await {
                    tracing::warn!(?code, "the message bus does not know a change of the records yet");
                }
            }
        }
    }
}

/// Lets the nodes in again whose change or removal is over, however it ended: nothing holds the node's access claim or the
/// claim of its removal. So before every list the Hub gives, as a node of the same name may be another one by then.
async fn unbar(state: &AppState) {
    for (node, barred) in state.bus_access.barred() {
        let key = crate::locks::Locks::node_access_key(&barred.name);
        let leaves = db::node_removal::claimed(&barred.name)
            .await
            .unwrap_or(true);
        if !leaves && !state.locks.held(&key) {
            state.bus_access.unbar_since(node, &barred);
        }
    }
}

/// A bus that can be used now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Usable {
    /// Where it is.
    pub endpoint: Endpoint,
    /// The Fleet Root CA certificate it runs under, PEM: the one the Hub's own connection to it was checked by.
    pub root: String,
}

/// The bus, if it can be used now: the Hub is connected to the one the records name, that one runs under the fleet's root of
/// this moment with a certificate that has not ended, and it holds the list of who may connect.
///
/// The Hub's own connection outlives the server's certificate. It stays, to pass on what is revoked, and the server's restart
/// with another one ends it.
pub async fn usable(state: &AppState) -> Option<Usable> {
    let dialed = state.bus_link.client()?;
    let serves = dialed
        .connection()
        .is_some_and(|connection| state.bus_access.holds(connection));
    if !serves
        || !dialed.server_counts(Utc::now())
        || endpoint(state).await.ok().flatten().as_ref() != Some(&dialed.at)
    {
        return None;
    }
    let root = db::pki::root_certificate().await.ok().flatten();
    (root.as_ref() == Some(&dialed.root)).then_some(Usable {
        endpoint: dialed.at,
        root: dialed.root,
    })
}

/// Counts how often the bus ends the connection of `client` because it stops ([`Link::shut`]). Only the server can say that, over
/// the connection that its certificate proved. Never ends.
async fn note_shutdowns(state: &AppState, client: &Client) {
    let mut status = client.status();
    let mut connected = false;
    loop {
        let stops = {
            let now = status.borrow_and_update();
            let was = std::mem::replace(&mut connected, now.connected.is_some());
            was && !connected
                && now.last_error.as_ref().and_then(Error::code) == Some(code::SHUTDOWN)
        };
        if stops {
            tracing::info!("the message bus says that it stops");
            state.bus_link.shut.send_modify(|count| *count += 1);
        }
        if status.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Whether the bus that the records name, which said that it stops, is gone: true once the Hub dialed it for [`GONE`] and found
/// nobody, and false when it is back, as after a restart. The time in which the Hub still goes there from another bus does not count.
pub async fn stays_away(state: &AppState) -> bool {
    away_for(state, GONE).await
}

/// Whether `node`, which nobody has right now, may only be unseen because the Hub just started: the records name a bus, and the
/// node got its last order there or asked for a certificate to connect lately. A node on NATS alone did neither.
pub(crate) async fn may_show_up(state: &AppState, node: &str) -> db::Result<bool> {
    if !state.bus_link.first_look(Instant::now()) {
        return Ok(false);
    }
    let since = Utc::now() - NODE_CERTIFICATE;
    // A holder without a usable address is no bus.
    Ok(db::order_transports::known_on_bus(node, since).await?
        && matches!(endpoint(state).await, Ok(Some(_))))
}

/// Returns once `node` is online, or the time after the start is over in which it may still show up.
pub(crate) async fn shows_up(state: &AppState, node: &str) {
    let asked = Instant::now();
    let mut changes = state.presence.changes();
    while !state.presence.is_online(node) && state.bus_link.first_look(asked) {
        let _ = tokio::time::timeout(Duration::from_millis(500), changes.changed()).await;
    }
}

/// Returns once the Hub dialed the bus that the records name for `limit` without a connection in all that time. That says nothing
/// about the bus: the network may be gone.
pub async fn unreached(state: &AppState, limit: Duration) {
    while !away_for(state, limit).await {
        tokio::time::sleep(GONE / 20).await;
    }
}

async fn away_for(state: &AppState, limit: Duration) -> bool {
    let mut since = Instant::now();
    while since.elapsed() < limit {
        tokio::time::sleep(GONE / 20).await;
        let dialed = state.bus_link.client();
        let named = endpoint(state).await.ok().flatten();
        match dialed.filter(|dialed| named.as_ref() == Some(&dialed.at)) {
            None => since = Instant::now(),
            Some(dialed) if dialed.connection().is_some() => return false,
            Some(_) => {}
        }
    }
    true
}

/// Why a node got no certificate.
#[derive(Debug)]
pub enum CertifyError {
    /// The request is not one the node signed just now, or did not come from the node's address, or the node's agent has yet to
    /// finish its move to the node's identity. The answer does not say which.
    Refused,
    /// The public key cannot be certified.
    KeyInvalid(String),
    /// The fleet has no bus.
    NoBus,
    /// The Hub could not do its part.
    Failed(String),
}

impl From<laravel::Error> for CertifyError {
    fn from(error: laravel::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

/// Certifies the key of the node that signed `request` with the key the Hub recorded, and says where the bus is, also while
/// it is down. `peer` is where the request came from: the node's own address in the fleet's network.
///
/// # Errors
/// See [`CertifyError`].
pub async fn certify(
    state: &AppState,
    request: &Certify,
    peer: IpAddr,
    now: DateTime<Utc>,
) -> Result<Certified, CertifyError> {
    // The node names its identity. A node whose access was revoked has no key, and a removed one no record.
    let Ok(id) = request.node.parse::<NodeId>() else {
        return Err(CertifyError::Refused);
    };
    let node = match db::node_ids::name(id).await? {
        Some(name) => db::get_node(&name).await?,
        None => None,
    };
    let Some((node, nats_key)) = node.and_then(|node| {
        let key = node.nats_key.clone()?;
        Some((node, key))
    }) else {
        return Err(CertifyError::Refused);
    };
    let address = node.wireguard_ip.as_deref();
    let at_home = address.is_some_and(|own| own.parse() == Ok(peer.to_canonical()));
    if !at_home || !request.verify(&nats_key, now.timestamp()) {
        return Err(CertifyError::Refused);
    }
    let endpoint = endpoint(state).await?.ok_or(CertifyError::NoBus)?;
    let failed = |error: &dyn std::fmt::Display| CertifyError::Failed(error.to_string());
    let root = pki::root().await.map_err(|error| failed(&error))?;
    let principal = Principal::Node(node.id.to_string());
    let generation = generation_name(&db::bus_access::node_generation(&nats_key));
    let certificate = pki::issue_bus(
        &root,
        &principal,
        &[&generation],
        &request.public_key,
        NODE_CERTIFICATE,
        now,
    )
    .map_err(|error| match error {
        pki::Error::Key(why) => CertifyError::KeyInvalid(why),
        other => failed(&other),
    })?;
    // Not 24 hours from now: the root may end before that, and the certificate with it.
    let expires_at = pki::ends_at(&certificate).map_err(|error| failed(&error))?;
    let key = db::hub_key::signing_key().await?;
    let certified = Certified {
        certificate,
        root: root.certificate,
        endpoints: vec![endpoint.to_string()],
        expires_at: expires_at.timestamp(),
        signature: String::new(),
    }
    .sign(&key, request);
    // Last, so that a node whose key or address changed meanwhile gets nothing, nor one that still has a name on NATS.
    if !db::bus_access::certified(&node.name, &nats_key, address, now).await? {
        return Err(CertifyError::Refused);
    }
    Ok(certified)
}

/// What became of a change that the bus was told of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Told {
    /// The bus at this address confirmed it: whoever the records no longer name is cut off there. It says nothing about a
    /// former bus that may still run.
    Confirmed(Endpoint),
    /// The Hub is not connected to a bus. One that runs keeps the list it has. It gets the whole one with the Hub's next
    /// connection, before the Hub uses it, and cuts off only then whom the records revoked.
    Away,
}

/// Makes a committed change of the records count on the bus.
///
/// # Errors
/// The Hub is connected, and the bus did not confirm the change. The Hub sends it again until the bus does, and counts the
/// bus as unusable until then.
pub async fn sync(state: &AppState) -> Result<Told, RevokeFailureCode> {
    let Some(dialed) = state.bus_link.client() else {
        return Ok(Told::Away);
    };
    let Some(before) = dialed.connection() else {
        return Ok(Told::Away);
    };
    let client = &dialed.client;
    unbar(state).await;
    let why = match tokio::time::timeout(CONFIRM, state.bus_access.sync(client, &dialed.at)).await {
        Ok(Ok(())) => return Ok(Told::Confirmed(dialed.at)),
        Ok(Err(SyncError::Records(error))) => {
            tracing::warn!(%error, "cannot read who may use the message bus");
            RevokeFailureCode::Internal
        }
        Ok(Err(SyncError::Bus(error))) => {
            tracing::warn!(%error, "the message bus did not take a change of who may connect");
            match error {
                Error::Refused(_) => RevokeFailureCode::Rejected,
                _ => RevokeFailureCode::Unreachable,
            }
        }
        Err(_) => RevokeFailureCode::Timeout,
    };
    state.bus_access.failed();
    // A stream may end a moment before its connection does.
    let mut status = client.status();
    let gone = status.wait_for(|now| {
        let now = now.connected.as_ref().map(|c| c.connection_id);
        now != Some(before)
    });
    match tokio::time::timeout(Duration::from_millis(250), gone).await {
        Ok(_) => Ok(Told::Away),
        Err(_) => Err(why),
    }
}

/// [`sync`] after `what` was committed, for a caller that goes on either way. The Hub sends the change again by itself when
/// the bus does not confirm it.
pub async fn changed(state: &AppState, what: &'static str) {
    let code = match tokio::time::timeout(TELL, sync(state)).await {
        Ok(Ok(_)) => return,
        Ok(Err(code)) => code,
        Err(_) => {
            state.bus_access.unconfirmed();
            RevokeFailureCode::Timeout
        }
    };
    tracing::warn!(
        what,
        ?code,
        "the message bus does not know a change of who may connect yet"
    );
}

/// The bus that `node` runs, or would run.
fn hosted(node: &db::Node) -> Option<Endpoint> {
    let address = bus_role::address(&node.name, node.wireguard_ip.as_deref()).ok()?;
    Some(Endpoint {
        host: address.to_string(),
        port: PORT,
    })
}

/// Notes that the bus on `node` stopped, as the node or the Hub's own host said: nobody is on it, and no revocation waits for
/// it any more.
///
/// # Errors
/// The records cannot be written.
pub async fn stopped(node: &str) -> db::Result<()> {
    match db::get_node(node).await?.as_ref().and_then(hosted) {
        Some(bus) => db::bus_access::stopped(&bus).await,
        None => Ok(()),
    }
}

/// Whether a bus may still let `node` in after `change` with what it got before, although the one at `confirmed` said that it
/// does not. Never for a node that got nothing, so a fleet without a bus, or one whose bus nobody used, goes on as if there
/// were none.
async fn may_admit(
    state: &AppState,
    node: &str,
    change: access::Revocation<'_>,
    confirmed: Option<&Endpoint>,
    now: DateTime<Utc>,
) -> db::Result<bool> {
    use access::Revocation::{Grant, Identity, Removal};
    if let Grant { serving } = change {
        // Any other grant lets nobody hear the Hub.
        if !state.is_serving_node(serving) || state.bus_access.user(node).await?.is_some() {
            return Ok(false);
        }
    }
    let Some(record) = db::get_node(node).await? else {
        return Ok(false);
    };
    let own = hosted(&record);
    let is = |bus: &str, at: Option<&Endpoint>| at.is_some_and(|at| at.to_string() == bus);
    let mut tickets = db::bus_access::ticketed_at(node, now).await?;
    tickets.retain(|bus| !is(bus, confirmed));
    if matches!(change, Removal { offline: false }) {
        // The node's agent stops the bus on it before the node goes.
        tickets.retain(|bus| !is(bus, own.as_ref()));
    }
    if !tickets.is_empty() {
        return Ok(true);
    }
    let certified = matches!(change, Identity | Removal { .. })
        && confirmed.is_none()
        && db::bus_access::certified_at(node).await?.is_some();
    if !certified {
        return Ok(false);
    }
    // A bus keeps an agent's connection until the Hub ends it, however old the certificate. That does not count for the bus on
    // the node itself, whose host has it anyway: a lost holder could never be removed otherwise, as nobody but its own bus can
    // confirm that, and no other node could take its place. Nor does it in a fleet that has no bus any more.
    let runs_it = db::get_role(node, orbit_proto::BUS_ROLE).await?.is_some();
    Ok(!runs_it
        && match endpoint(state).await {
            Ok(named) => named.is_some() && named != own,
            Err(_) => true,
        })
}

/// The records hold the new identity of `node`, or a new node of that name, or none any more: the bus lets in whom they
/// name. The caller still holds what claims the node.
pub async fn reidentified(state: &AppState, node: &str) {
    state.bus_access.unbar(node);
    changed(state, "a node's new identity").await;
}

/// Ends the bus connections that a change of a node or a grant revokes. It fails while a bus that does not confirm that may
/// still let the node in: the one of now, or a former one that nobody saw stop.
#[derive(Debug)]
pub struct AccessRemoval;

impl access::AccessRemovalHook for AccessRemoval {
    fn removed<'a>(&'a self, _consumer: &'a str, _serving: &'a str) -> access::HookFuture<'a> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn revoke<'a>(
        &'a self,
        state: &'a AppState,
        node: &'a str,
        change: access::Revocation<'a>,
    ) -> access::RevokeFuture<'a> {
        Box::pin(async move {
            let serving = match change {
                access::Revocation::Grant { serving } => serving,
                access::Revocation::Identity | access::Revocation::Removal { .. } => node,
            };
            // The records still name the node, as they change only after this, and the agent of one that is removed online works
            // until the end. The bus cuts the node off now, and [`unbar`] lets it in again as whoever it is then. So nothing
            // that happens to the network in between leaves the former one in.
            let ends = match change {
                access::Revocation::Identity | access::Revocation::Removal { offline: true } => {
                    true
                }
                access::Revocation::Grant { .. }
                | access::Revocation::Removal { offline: false } => false,
            };
            let id = match db::node_ids::find(node).await {
                Ok(id) => id,
                Err(error) => {
                    tracing::warn!(%node, %error, "cannot read who a node is on the message bus");
                    let (kind, code) = (access::RevokeTargetKind::Bus, RevokeFailureCode::Internal);
                    return Err(vec![access::RevokeFailure::new(kind, serving, None, code)]);
                }
            };
            let barred = || id.is_none_or(|id| state.bus_access.barred().contains_key(&id));
            if let Some(id) = id.filter(|_| ends) {
                state.bus_access.bar(id, node);
            }
            let (confirmed, code) = match sync(state).await {
                // A list that had the node again says nothing, as when the caller's claim ended too early.
                Ok(Told::Confirmed(_)) if ends && !barred() => (None, RevokeFailureCode::Internal),
                Ok(Told::Confirmed(at)) => (Some(at), RevokeFailureCode::Unreachable),
                Ok(Told::Away) => (None, RevokeFailureCode::Unreachable),
                Err(code) => (None, code),
            };
            let now = Utc::now();
            let code = match may_admit(state, node, change, confirmed.as_ref(), now).await {
                Ok(false) => return Ok(()),
                Ok(true) => code,
                Err(error) => {
                    tracing::warn!(%node, %error, "cannot read what a node got for the message bus");
                    RevokeFailureCode::Internal
                }
            };
            let kind = access::RevokeTargetKind::Bus;
            Err(vec![access::RevokeFailure::new(kind, serving, None, code)])
        })
    }
}

#[cfg(test)]
mod tests {
    use laravel::Application;
    use orbit_bus_proto::ticket::CLOCK_SKEW;
    use orbit_proto::BUS_ROLE;
    use orbit_proto::node_key::NodeKey;

    use super::*;
    use crate::live_bus::{LiveBus, identity};

    const LIMIT: Duration = Duration::from_secs(15);

    async fn node(name: &str, address: &str) {
        db::insert_node(name, name, &[], Utc::now()).await.unwrap();
        db::access::set_address(name, Some(address)).await.unwrap();
    }

    async fn hold(node: &str) {
        db::set_role(node, BUS_ROLE, "active", Utc::now())
            .await
            .unwrap();
    }

    /// Waits until the Hub can use the bus at `address`, or none.
    async fn until(state: &AppState, address: Option<&str>) {
        let wanted = address.map(|address| format!("quic://{address}:{PORT}"));
        let reached = async {
            while usable(state).await.map(|bus| bus.endpoint.to_string()) != wanted {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let reached = tokio::time::timeout(LIMIT, reached).await;
        reached.unwrap_or_else(|_| panic!("the usable bus is not {wanted:?}"));
    }

    /// [`until`] the bus at `address` can be used, and the client that the Hub had on it. While it changes to its next one it has
    /// none, so asking for it only afterwards can find nothing.
    async fn client_at(state: &AppState, address: &str) -> Dialed {
        let wanted = format!("quic://{address}:{PORT}");
        let reached = async {
            loop {
                let held = state.bus_link.client();
                let usable = usable(state).await.map(|bus| bus.endpoint.to_string());
                match held {
                    Some(dialed) if usable.as_ref() == Some(&wanted) => return dialed,
                    _ => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        };
        let reached = tokio::time::timeout(LIMIT, reached).await;
        reached.unwrap_or_else(|_| panic!("the usable bus is not {wanted}"))
    }

    /// The agent of `node`, which has `key`: it asks the Hub for a certificate and dials the bus.
    async fn agent(bus: &LiveBus, state: &AppState, node: &str, key: &NodeKey) -> Client {
        let own = rcgen::KeyPair::generate().unwrap();
        let now = Utc::now();
        let id = identity(node).await;
        let request = Certify::sign(key, &id, &own.public_key_pem(), now.timestamp());
        let record = db::get_node(node).await.unwrap().unwrap();
        let peer = record.wireguard_ip.unwrap().parse().unwrap();
        let certified = certify(state, &request, peer, now).await.unwrap();
        bus.dial(Credentials::Certificate {
            certificate: certified.certificate,
            key: own.serialize_pem(),
        })
    }

    async fn on(client: &Client) {
        let mut status = client.status();
        let on = status.wait_for(|now| now.connected.is_some());
        tokio::time::timeout(LIMIT, on).await.unwrap().unwrap();
    }

    async fn off(client: &Client) {
        let mut status = client.status();
        let off = status.wait_for(|now| now.connected.is_none());
        tokio::time::timeout(LIMIT, off).await.unwrap().unwrap();
        let back = status.wait_for(|now| now.connected.is_some());
        let back = tokio::time::timeout(Duration::from_millis(500), back).await;
        assert!(back.is_err(), "it came back");
    }

    const GRANT: access::Revocation<'static> = access::Revocation::Grant {
        serving: crate::testing::SERVING_NODE,
    };

    async fn revoke(
        state: &AppState,
        node: &str,
        change: access::Revocation<'_>,
    ) -> Result<(), RevokeFailureCode> {
        let hook = &AccessRemoval as &dyn access::AccessRemovalHook;
        hook.revoke(state, node, change).await.map_err(|failures| {
            assert_eq!(failures.len(), 1);
            assert_eq!(failures[0].kind, access::RevokeTargetKind::Bus);
            failures[0].code
        })
    }

    fn bus_at(address: &str) -> Endpoint {
        format!("quic://{address}:{PORT}").parse().unwrap()
    }

    /// The app of `node` got one ticket, for the bus at `address`, that ends in `seconds`.
    async fn ticket(node: &str, address: &str, seconds: i64) {
        let now = Utc::now();
        db::sql("DELETE FROM bus_tickets WHERE node = (SELECT id FROM nodes WHERE name = ?1)")
            .unwrap()
            .bind(node)
            .statement()
            .await
            .unwrap();
        let until = now.timestamp() + seconds;
        db::bus_access::ticketed(node, &bus_at(address), &[7; 16], until, now)
            .await
            .unwrap();
    }

    fn at_once(began: std::time::Instant) {
        assert!(began.elapsed() < Duration::from_secs(1), "it held up");
    }

    /// One Hub that never restarts: it has no bus, then one that is not up yet, one that restarts, one that moves, and none.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_hub_finds_a_bus_that_starts_late_restarts_or_moves(app: Application) {
        let state: AppState = (*crate::testing::state(&app).await).clone();
        node("a", "10.44.0.21").await;
        node("b", "10.44.0.22").await;
        laravel::task::spawn(follow(state.clone()));
        tokio::time::sleep(LOOK * 4).await;
        let began = std::time::Instant::now();
        assert!(state.bus_link.client().is_none(), "nobody runs a bus");
        assert_eq!(usable(&state).await, None);
        assert_eq!(sync(&state).await, Ok(Told::Away));
        at_once(began);

        let mut first = LiveBus::down(&state, "10.44.0.21").await;
        let mut second = LiveBus::down(&state, "10.44.0.22").await;
        hold("a").await;
        tokio::time::sleep(LOOK * 4).await;
        let began = std::time::Instant::now();
        assert!(state.bus_link.client().is_some(), "it dials the holder");
        assert_eq!(usable(&state).await, None, "the bus is not up");
        assert_eq!(sync(&state).await, Ok(Told::Away), "and holds nothing up");
        at_once(began);
        first.start().await;
        until(&state, Some("10.44.0.21")).await;

        first.stop().await;
        until(&state, None).await;
        first.start().await;
        until(&state, Some("10.44.0.21")).await;

        second.start().await;
        db::delete_role("a", BUS_ROLE).await.unwrap();
        hold("b").await;
        assert_eq!(usable(&state).await, None, "the former bus counts no more");
        until(&state, Some("10.44.0.22")).await;

        db::delete_role("b", BUS_ROLE).await.unwrap();
        let left = async {
            while state.bus_link.client().is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(LIMIT, left).await.unwrap();
        assert_eq!(usable(&state).await, None);
    }

    /// The UDP socket `port`, once the bus that stopped there let go of it. None: another test was faster, so it is taken too.
    async fn take(port: u16) -> Option<tokio::net::UdpSocket> {
        let freed = async {
            loop {
                match tokio::net::UdpSocket::bind(("127.0.0.1", port)).await {
                    Ok(socket) => return socket,
                    Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(2), freed)
            .await
            .ok()
    }

    /// The bus of the tests counts on no port that is free for another test meanwhile. What its clients dial stays bound while it
    /// is down, and it starts while somebody has the port where it listened before.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_live_bus_starts_while_its_former_port_is_taken(app: Application) {
        use std::sync::atomic::Ordering;

        let state: AppState = (*crate::testing::state(&app).await).clone();
        let key = NodeKey::generate().unwrap();
        node("a", "10.44.0.21").await;
        node("b", "10.44.0.22").await;
        node("c", "10.44.0.23").await;
        db::set_nats_key("c", &key.public()).await.unwrap();
        let bound = |bus: &LiveBus, address: &str| {
            assert_eq!(bus.port.load(Ordering::SeqCst), 0, "it is down");
            let hub = state.bus_link.dialed(bus_at(address)).port;
            for port in [hub, bus.direct.port()] {
                let taken = std::net::UdpSocket::bind(("127.0.0.1", port));
                let taken = taken.expect_err("another test can take the port");
                assert_eq!(taken.kind(), std::io::ErrorKind::AddrInUse);
            }
        };

        let mut first = LiveBus::down(&state, "10.44.0.21").await;
        let mut late = LiveBus::down(&state, "10.44.0.22").await;
        bound(&first, "10.44.0.21");
        hold("a").await;
        laravel::task::spawn(follow(state.clone()));
        first.start().await;
        until(&state, Some("10.44.0.21")).await;
        let client = agent(&first, &state, "c", &key).await;
        on(&client).await;

        let former = first.port.load(Ordering::SeqCst);
        first.stop().await;
        until(&state, None).await;
        off(&client).await;
        bound(&first, "10.44.0.21");
        let squatter = take(former).await;
        first.start().await;
        until(&state, Some("10.44.0.21")).await;
        on(&client).await;

        bound(&late, "10.44.0.22");
        late.start().await;
        db::delete_role("a", BUS_ROLE).await.unwrap();
        hold("b").await;
        until(&state, Some("10.44.0.22")).await;
        on(&agent(&late, &state, "c", &key).await).await;
        if let Some(squatter) = squatter {
            for bus in [&first, &late] {
                assert_ne!(bus.port.load(Ordering::SeqCst), former);
            }
            let strayed = squatter.try_recv_from(&mut [0; 2048]);
            let strayed = strayed.expect_err("it got what was for the bus");
            assert_eq!(strayed.kind(), std::io::ErrorKind::WouldBlock);
        }

        // Each task that carries to a bus has its port, and the sockets are theirs.
        let left = [&first, &late].map(|bus| std::sync::Arc::downgrade(&bus.port));
        assert!(left.iter().all(|port| port.strong_count() > 3));
        drop((first, late));
        let ended = async {
            while left.iter().any(|port| port.strong_count() > 0) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let ended = tokio::time::timeout(LIMIT, ended).await;
        ended.expect("a dropped bus leaves tasks and sockets");
    }

    /// Whoever is on the bus is online and answered there, from the start and after the Hub lost the bus in any way. No
    /// connection adds a second service, and each request is answered once. NATS has its nodes all along.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_nodes_on_the_bus_are_online_and_answered_after_every_reconnect(app: Application) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use orbit_bus_proto::fleet::to_hub;

        use crate::presence::{self, ConnId, Transport};

        let state: AppState = (*crate::testing::state(&app).await).clone();
        let keys = [(), ()].map(|()| NodeKey::generate().unwrap());
        node("a", "10.44.0.21").await;
        for (name, address, key) in [
            ("both", "10.44.0.22", &keys[0]),
            ("moved", "10.44.0.23", &keys[1]),
        ] {
            node(name, address).await;
            db::set_nats_key(name, &key.public()).await.unwrap();
        }
        let asked = std::sync::Arc::new(AtomicUsize::new(0));
        let count = std::sync::Arc::clone(&asked);
        state.asks.on("count", move |node: String, _| {
            count.fetch_add(1, Ordering::SeqCst);
            async move { Ok::<_, crate::asks::Failure>(node) }
        });
        laravel::task::spawn(follow(state.clone()));
        presence::test_connect(&state, "both", ConnId::new("test", 1), Utc::now()).await;
        let on_transports = async |both: Option<Transport>, moved: Option<Transport>| {
            let presence = &state.presence;
            let reached = async {
                while (presence.transport("both"), presence.transport("moved")) != (both, moved) {
                    assert!(presence.is_online("both"), "NATS has it all along");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            let reached = tokio::time::timeout(LIMIT, reached).await;
            reached.unwrap_or_else(|_| panic!("not on {both:?} and {moved:?}"));
            assert_eq!(presence.is_online("moved"), moved.is_some());
        };
        let (nats, bus_too) = (Some(Transport::Nats), Some(Transport::Bus));
        tokio::time::sleep(LOOK * 4).await;
        on_transports(nats, None).await;

        let mut bus = LiveBus::down(&state, "10.44.0.21").await;
        hold("a").await;
        bus.start().await;
        until(&state, Some("10.44.0.21")).await;
        let both = agent(&bus, &state, "both", &keys[0]).await;
        let moved = agent(&bus, &state, "moved", &keys[1]).await;
        for ending in ["restart", "network", "the role goes"] {
            on_transports(bus_too, bus_too).await;
            for (client, name) in [(&both, "both"), (&moved, "moved")] {
                asked.store(0, Ordering::SeqCst);
                let answered = async {
                    loop {
                        // The Hub's service opens a moment after the node was let in again.
                        let subject = to_hub("count", &identity(name).await);
                        match client.call(&subject, "".into(), LIMIT).await {
                            Ok(answer) => return answer,
                            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                        }
                    }
                };
                let answer = tokio::time::timeout(LIMIT, answered).await.unwrap();
                assert_eq!(answer, format!("\"{name}\""));
                assert_eq!(asked.load(Ordering::SeqCst), 1, "{ending}");
            }
            let foreign = to_hub("count", &identity("both").await);
            let foreign = moved.call(&foreign, "".into(), LIMIT).await;
            assert_eq!(foreign.unwrap_err().code(), Some(code::FORBIDDEN));
            assert_eq!(asked.load(Ordering::SeqCst), 1);
            let hub = state.bus_link.client().unwrap().client;
            let report = hub.inspect().await.unwrap();
            assert_eq!((report.services, report.subscriptions), (1, 1), "{ending}");

            match ending {
                "restart" => {
                    bus.stop().await;
                    on_transports(nats, None).await;
                    bus.start().await;
                }
                "network" => {
                    bus.reachable(false);
                    on_transports(nats, None).await;
                    assert!(moved.status().borrow().connected.is_some());
                    bus.reachable(true);
                }
                _ => {
                    db::delete_role("a", BUS_ROLE).await.unwrap();
                    on_transports(nats, None).await;
                }
            }
        }
        let moved = db::get_node("moved").await.unwrap().unwrap();
        assert!(moved.offline_since.is_some());
    }

    /// The Hub stays on the bus, which runs with its limits of production, and a node leaves it. NATS takes over at once, or
    /// nobody has the node: not only when the bus or NATS would have waited for it.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_node_that_leaves_the_bus_is_gone_from_it_at_once(app: Application) {
        use crate::presence::{self, ConnId, Connection, Transport};

        let state: AppState = (*crate::testing::state(&app).await).clone();
        let keys = [(), ()].map(|()| NodeKey::generate().unwrap());
        node("a", "10.44.0.21").await;
        for (name, address, key) in [
            ("both", "10.44.0.22", &keys[0]),
            ("moved", "10.44.0.23", &keys[1]),
        ] {
            node(name, address).await;
            db::set_nats_key(name, &key.public()).await.unwrap();
        }
        let mut bus = LiveBus::down(&state, "10.44.0.21").await;
        hold("a").await;
        bus.start().await;
        laravel::task::spawn(follow(state.clone()));
        until(&state, Some("10.44.0.21")).await;
        let nats = ConnId::new("test", 1);
        presence::test_connect(&state, "both", nats.clone(), Utc::now()).await;
        let reach = async |name: &str, transport: Option<Transport>| {
            let began = std::time::Instant::now();
            while state.presence.transport(name) != transport {
                tokio::time::sleep(Duration::from_millis(2)).await;
                assert!(began.elapsed() < LIMIT, "{name} is not on {transport:?}");
            }
            began.elapsed()
        };
        let offline = async |name: &str| db::get_node(name).await.unwrap().unwrap().offline_since;
        let hub = state.bus_link.client().unwrap().connection();
        for _ in 0..2 {
            let both = agent(&bus, &state, "both", &keys[0]).await;
            let moved = agent(&bus, &state, "moved", &keys[1]).await;
            for name in ["both", "moved"] {
                reach(name, Some(Transport::Bus)).await;
            }
            both.close().await;
            moved.close().await;
            let at_once = presence::DISCONNECT_GRACE / 5;
            assert!(reach("both", Some(Transport::Nats)).await < at_once);
            assert!(reach("moved", None).await < at_once);
            let left = state.presence.connection("both");
            assert_eq!(left, Some(Connection::Nats(nats.clone())));
            assert!(state.presence.is_online("both") && !state.presence.is_online("moved"));
            let written = async {
                while offline("moved").await.is_none() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(at_once, written).await.unwrap();
            assert_eq!(offline("both").await, None);
        }
        assert_eq!(state.bus_link.client().unwrap().connection(), hub);
    }

    /// The Hub loses the bus while its records are busy. Nobody counts as being on it any more, although nothing can be written
    /// down yet. What is written and told then is what really happened.
    #[laravel::test(app = crate::testing::testing)]
    async fn nobody_stays_on_a_lost_bus_while_the_records_are_busy(app: Application) {
        use crate::presence::{self, ConnId, Transport};

        let state: AppState = (*crate::testing::state(&app).await).clone();
        node("a", "10.44.0.21").await;
        let names = ["n1", "n2", "n3", "n4", "both"];
        let mut keys = Vec::new();
        for (n, name) in names.iter().enumerate() {
            node(name, &format!("10.44.0.{}", 30 + n)).await;
            let key = NodeKey::generate().unwrap();
            db::set_nats_key(name, &key.public()).await.unwrap();
            keys.push(key);
        }
        let mut bus = LiveBus::down(&state, "10.44.0.21").await;
        hold("a").await;
        bus.start().await;
        laravel::task::spawn(follow(state.clone()));
        until(&state, Some("10.44.0.21")).await;
        presence::test_connect(&state, "both", ConnId::new("test", 1), Utc::now()).await;
        let mut agents = Vec::new();
        for (name, key) in names.iter().zip(&keys) {
            agents.push(agent(&bus, &state, name, key).await);
        }
        let reached = async |wanted: [Option<Transport>; 5]| {
            let all = async {
                while names.map(|name| state.presence.transport(name)) != wanted {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(LIMIT, all).await.expect("in time");
        };
        let updates = async || {
            let nodes = std::cell::RefCell::new(Vec::new());
            crate::realtime::drain(&state, |subject, payload| {
                if subject.ends_with(".events.node.updated") {
                    let event: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                    nodes.borrow_mut().push(event.to_string());
                }
                std::future::ready(true)
            })
            .await;
            nodes.into_inner()
        };
        reached([Some(Transport::Bus); 5]).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = updates().await;

        // The one connection to the records.
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let (taken, held) = tokio::sync::oneshot::channel::<()>();
        let busy = laravel::task::spawn(async move {
            db::transaction(async |_| {
                taken.send(()).unwrap();
                released.await.unwrap();
                Ok(())
            })
            .await
        });
        held.await.unwrap();
        bus.stop().await;
        reached([None, None, None, None, Some(Transport::Nats)]).await;
        assert!(!busy.is_finished(), "nothing was written until here");
        assert!(updates().await.is_empty());
        release.send(()).unwrap();
        busy.await.unwrap().unwrap();

        let written = async {
            for name in &names[..4] {
                while db::get_node(name)
                    .await
                    .unwrap()
                    .unwrap()
                    .offline_since
                    .is_none()
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        };
        tokio::time::timeout(LIMIT, written).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let both = db::get_node("both").await.unwrap().unwrap();
        assert_eq!(both.offline_since, None);
        let told = updates().await;
        assert_eq!(told.len(), 4, "{told:?}");
        assert!(told.iter().all(|event| !event.contains("\"both\"")));
    }

    /// Nobody tells the bus of a change but the Hub itself: at once while it is there, and with the whole list when it comes
    /// back or runs elsewhere.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_change_of_the_records_counts_on_the_bus_also_after_an_outage(app: Application) {
        let state: AppState = (*crate::testing::state(&app).await).clone();
        node("a", "10.44.0.21").await;
        node("b", "10.44.0.22").await;
        let keys = [(), ()].map(|()| NodeKey::generate().unwrap());
        for (node, key) in ["a", "b"].into_iter().zip(&keys) {
            db::set_nats_key(node, &key.public()).await.unwrap();
        }
        let mut bus = LiveBus::down(&state, "10.44.0.21").await;
        hold("a").await;
        bus.start().await;
        laravel::task::spawn(follow(state.clone()));
        until(&state, Some("10.44.0.21")).await;
        let (a, b) = (
            agent(&bus, &state, "a", &keys[0]).await,
            agent(&bus, &state, "b", &keys[1]).await,
        );
        on(&a).await;
        on(&b).await;

        let rekeyed = NodeKey::generate().unwrap();
        db::set_nats_key("b", &rekeyed.public()).await.unwrap();
        off(&b).await;
        let b = agent(&bus, &state, "b", &rekeyed).await;
        on(&b).await;

        // Its key goes while the bus is away.
        bus.stop().await;
        until(&state, None).await;
        db::revoke_unjoined_node("b").await.unwrap();
        bus.start().await;
        until(&state, Some("10.44.0.21")).await;
        on(&a).await;
        off(&b).await;

        // And while the bus moves.
        let mut moved = LiveBus::down(&state, "10.44.0.22").await;
        moved.start().await;
        db::delete_role("a", BUS_ROLE).await.unwrap();
        hold("b").await;
        until(&state, Some("10.44.0.22")).await;
        on(&agent(&moved, &state, "a", &keys[0]).await).await;
    }

    /// The bus is there and does not get the newest list: a revocation is not finished then, nobody new uses the bus, and the
    /// Hub makes up for it by itself.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_list_the_bus_did_not_get_makes_it_unusable_until_it_does(app: Application) {
        let state: AppState = (*crate::testing::state(&app).await).clone();
        node("a", "10.44.0.21").await;
        node("b", "10.44.0.22").await;
        let mut bus = LiveBus::down(&state, "10.44.0.21").await;
        hold("a").await;
        bus.start().await;
        laravel::task::spawn(follow(state.clone()));
        until(&state, Some("10.44.0.21")).await;
        let rename = async |from: &str, to: &str| {
            let statement = format!("ALTER TABLE {from} RENAME TO {to}");
            let query = laravel::db::default_connection().unwrap();
            let query = query.query(laravel::db::AssertSqlSafe(statement));
            query.statement().await.unwrap();
        };
        rename("hub_signing_key", "away").await;
        assert_eq!(revoke(&state, "b", GRANT).await, Ok(()), "it got no ticket");
        ticket("b", "10.44.0.21", 900).await;
        let failed = revoke(&state, "b", GRANT).await;
        assert_eq!(failed, Err(RevokeFailureCode::Internal));
        assert_eq!(usable(&state).await, None);
        rename("away", "hub_signing_key").await;
        until(&state, Some("10.44.0.21")).await;
        assert_eq!(revoke(&state, "b", GRANT).await, Ok(()));
    }

    /// Another Hub that ran by mistake takes this one's place, and does not end the link for good.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_hub_comes_back_after_another_one_took_its_place(app: Application) {
        let state: AppState = (*crate::testing::state(&app).await).clone();
        node("a", "10.44.0.21").await;
        let mut bus = LiveBus::down(&state, "10.44.0.21").await;
        hold("a").await;
        bus.start().await;
        laravel::task::spawn(follow(state.clone()));
        until(&state, Some("10.44.0.21")).await;
        let at = endpoint(&state).await.unwrap().unwrap();
        let other = dial(&state, at, Utc::now()).await.unwrap().client;
        on(&other).await;
        until(&state, None).await;
        other.close().await;
        until(&state, Some("10.44.0.21")).await;
    }

    /// A Hub that is away from the bus, also one that only just started, cannot tell what the bus still holds. It says so for a
    /// node that may get in with what it has, and for nobody else.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_revocation_away_from_the_bus_fails_only_for_a_node_it_may_let_in(app: Application) {
        use access::Revocation::{Grant, Identity, Removal};
        const A: &str = "10.44.0.21";
        const AWAY: Result<(), RevokeFailureCode> = Err(RevokeFailureCode::Unreachable);
        let state: AppState = (*crate::testing::state(&app).await).clone();
        node("a", "10.44.0.21").await;
        node("b", "10.44.0.22").await;
        let removal = Removal { offline: true };
        for held in [false, true] {
            if held {
                hold("a").await;
            }
            for change in [GRANT, Identity, removal] {
                assert_eq!(revoke(&state, "b", change).await, Ok(()), "{change:?}");
                assert_eq!(revoke(&state, "nobody", change).await, Ok(()));
            }
        }

        ticket("b", A, 900).await;
        for change in [GRANT, Identity, removal] {
            assert_eq!(revoke(&state, "b", change).await, AWAY, "{change:?}");
        }
        assert_eq!(revoke(&state, "b", Grant { serving: "a" }).await, Ok(()));
        // The bus's clock may run behind, but not for long.
        ticket("b", A, -CLOCK_SKEW / 2).await;
        assert_eq!(revoke(&state, "b", GRANT).await, AWAY);
        ticket("b", A, -CLOCK_SKEW - 1).await;
        assert_eq!(revoke(&state, "b", GRANT).await, Ok(()));

        // An agent stays on the bus with its certificate until the Hub ends that, and has nothing to do with a grant.
        db::set_nats_key("b", "its key").await.unwrap();
        let address = Some("10.44.0.22");
        let long_ago = Utc::now() - TimeDelta::days(90);
        let noted = db::bus_access::certified("b", "its key", address, long_ago).await;
        assert!(noted.unwrap());
        assert_eq!(revoke(&state, "b", GRANT).await, Ok(()));
        assert_eq!(revoke(&state, "b", Identity).await, AWAY);
        assert_eq!(revoke(&state, "b", removal).await, AWAY);

        // The holder itself: nobody but its own bus could confirm its removal, and that one goes with it.
        db::set_nats_key("a", "another key").await.unwrap();
        let noted = db::bus_access::certified("a", "another key", Some(A), Utc::now()).await;
        assert!(noted.unwrap());
        assert_eq!(revoke(&state, "a", Identity).await, Ok(()));
        assert_eq!(revoke(&state, "a", removal).await, Ok(()));
        // An app may still be on it, but only until its ticket ends. An agent that answers stops the bus itself.
        ticket("a", A, 900).await;
        assert_eq!(revoke(&state, "a", GRANT).await, AWAY);
        assert_eq!(revoke(&state, "a", removal).await, AWAY);
        assert_eq!(
            revoke(&state, "a", Removal { offline: false }).await,
            Ok(())
        );
        ticket("a", A, -CLOCK_SKEW - 1).await;
        assert_eq!(revoke(&state, "a", removal).await, Ok(()));

        db::delete_role("a", BUS_ROLE).await.unwrap();
        assert_eq!(revoke(&state, "b", Identity).await, Ok(()), "no bus runs");
    }

    /// The bus of now cannot speak for a former one that nobody saw stop. One that stopped has nobody on it, until it runs
    /// again with a list that names them.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_former_bus_holds_up_a_revocation_until_it_is_known_to_have_stopped(
        app: Application,
    ) {
        const AWAY: Result<(), RevokeFailureCode> = Err(RevokeFailureCode::Unreachable);
        let state: AppState = (*crate::testing::state(&app).await).clone();
        node("a", "10.44.0.21").await;
        node("b", "10.44.0.22").await;
        let mut second = LiveBus::down(&state, "10.44.0.22").await;
        second.start().await;
        hold("b").await;
        laravel::task::spawn(follow(state.clone()));
        until(&state, Some("10.44.0.22")).await;

        ticket("b", "10.44.0.22", 900).await;
        assert_eq!(
            revoke(&state, "b", GRANT).await,
            Ok(()),
            "it confirmed that"
        );
        ticket("b", "10.44.0.21", 900).await;
        assert_eq!(revoke(&state, "b", GRANT).await, AWAY);
        stopped("a").await.unwrap();
        assert_eq!(revoke(&state, "b", GRANT).await, Ok(()));
        db::bus_access::listed(&bus_at("10.44.0.21")).await.unwrap();
        assert_eq!(revoke(&state, "b", GRANT).await, AWAY);
        // The Hub is on that one now, and it confirms a list without the ticket.
        let mut first = LiveBus::down(&state, "10.44.0.21").await;
        first.start().await;
        db::delete_role("b", BUS_ROLE).await.unwrap();
        hold("a").await;
        until(&state, Some("10.44.0.21")).await;
        assert_eq!(revoke(&state, "b", GRANT).await, Ok(()));
        let left = db::bus_access::ticketed_at("b", Utc::now()).await.unwrap();
        assert!(left.is_empty(), "{left:?}");
    }

    /// The network between the Hub and the bus goes for a while. The bus runs on with whom it knew.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_hub_catches_up_with_a_bus_that_ran_on_without_it(app: Application) {
        let state: AppState = (*crate::testing::state(&app).await).clone();
        node("a", "10.44.0.21").await;
        node("b", "10.44.0.22").await;
        let key = NodeKey::generate().unwrap();
        db::set_nats_key("b", &key.public()).await.unwrap();
        let mut bus = LiveBus::down(&state, "10.44.0.21").await;
        hold("a").await;
        bus.start().await;
        laravel::task::spawn(follow(state.clone()));
        until(&state, Some("10.44.0.21")).await;
        let b = agent(&bus, &state, "b", &key).await;
        on(&b).await;

        let identity = access::Revocation::Identity;
        // Without a claim on the node nobody keeps it off.
        let unclaimed = revoke(&state, "b", identity).await;
        assert_eq!(unclaimed, Err(RevokeFailureCode::Internal));
        let _claim = state.locks.claim_revoking(["b"]).await.unwrap();
        let away = Err(RevokeFailureCode::Unreachable);
        // The Hub has not noticed yet at the first, and has at the second.
        bus.reachable(false);
        assert_eq!(revoke(&state, "b", identity).await, away);
        until(&state, None).await;
        assert_eq!(revoke(&state, "b", identity).await, away);
        let other = NodeKey::generate().unwrap();
        db::set_nats_key("b", &other.public()).await.unwrap();
        assert!(
            b.status().borrow().connected.is_some(),
            "the bus knows nothing"
        );
        bus.reachable(true);
        until(&state, Some("10.44.0.21")).await;
        off(&b).await;
        assert_eq!(revoke(&state, "b", identity).await, Ok(()));
    }

    /// The bus cuts a node off before its identity changes. The network goes before the change is saved, and the former one is
    /// out all the same. A change that is given up lets it in again.
    #[laravel::test(app = crate::testing::testing)]
    async fn an_identity_change_is_over_on_the_bus_before_it_is_saved(app: Application) {
        let state: AppState = (*crate::testing::state(&app).await).clone();
        node("a", "10.44.0.21").await;
        node("b", "10.44.0.22").await;
        let key = NodeKey::generate().unwrap();
        db::set_nats_key("b", &key.public()).await.unwrap();
        let mut bus = LiveBus::down(&state, "10.44.0.21").await;
        hold("a").await;
        bus.start().await;
        laravel::task::spawn(follow(state.clone()));
        until(&state, Some("10.44.0.21")).await;
        let b = agent(&bus, &state, "b", &key).await;
        on(&b).await;
        crate::testing::record_serving().await;
        let now = Utc::now();
        let serving = crate::testing::SERVING_NODE;
        db::access::add_grant("b", serving, now).await.unwrap();
        let user = state.bus_access.user("b").await.unwrap().unwrap();
        let (at, end) = (bus_at("10.44.0.21"), now.timestamp() + 900);
        db::bus_access::ticketed("b", &at, &user.tickets(&at), end, now)
            .await
            .unwrap();

        let identity = access::Revocation::Identity;
        let given_up = state.locks.claim_revoking(["b"]).await.unwrap();
        assert_eq!(revoke(&state, "b", identity).await, Ok(()));
        off(&b).await;
        drop(given_up);
        on(&b).await;
        let left = db::bus_access::ticketed_at("b", Utc::now()).await.unwrap();
        assert_eq!(left.len(), 1, "its ticket counts again");

        let _claim = state.locks.claim_revoking(["b"]).await.unwrap();
        assert_eq!(revoke(&state, "b", identity).await, Ok(()));
        bus.reachable(false);
        let other = NodeKey::generate().unwrap();
        db::set_nats_key("b", &other.public()).await.unwrap();
        until(&state, None).await;
        off(&b).await;
        bus.reachable(true);
        until(&state, Some("10.44.0.21")).await;
        reidentified(&state, "b").await;
        on(&agent(&bus, &state, "b", &other).await).await;
        off(&b).await;
    }

    /// A device is removed and another one takes its name while the fleet has no bus, so nobody was told of either. The first
    /// list has the new one, though no other change follows. One whose access changes at that moment is not on it, and is
    /// once that ends.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_first_list_has_everybody_whose_change_is_over(app: Application) {
        let state: AppState = (*crate::testing::state(&app).await).clone();
        crate::testing::record_serving().await;
        laravel::task::spawn(follow(state.clone()));
        node("a", "10.44.0.21").await;
        let mut bus = LiveBus::down(&state, "10.44.0.21").await;
        bus.start().await;
        let serving = crate::testing::SERVING_NODE;
        let add = async |name: &str| {
            node(name, "10.44.0.30").await;
            db::access::add_grant(name, serving, Utc::now())
                .await
                .unwrap();
        };
        let at = bus_at("10.44.0.21");
        let admitted = async |name: &str| {
            let user = state.bus_access.user(name).await.unwrap().unwrap();
            let id = db::node_ids::require(name).await.unwrap();
            state.bus_access.admits(&at, id, &user.tickets(&at)).await
        };
        add("b").await;
        let removal = access::Revocation::Removal { offline: true };
        assert_eq!(revoke(&state, "b", removal).await, Ok(()));
        assert!(db::node_removal::delete("b", true).await.unwrap());
        add("b").await;
        node("c", "10.44.0.31").await;
        db::access::add_grant("c", serving, Utc::now())
            .await
            .unwrap();
        let claim = state.locks.claim_revoking(["c"]).await.unwrap();
        let identity = access::Revocation::Identity;
        assert_eq!(revoke(&state, "c", identity).await, Ok(()));

        hold("a").await;
        until(&state, Some("10.44.0.21")).await;
        assert!(admitted("b").await, "the first list has the new device");
        for _ in 0..2 {
            assert!(!admitted("c").await, "its access still changes");
            // Another connection, and another list.
            bus.stop().await;
            until(&state, None).await;
            bus.start().await;
            until(&state, Some("10.44.0.21")).await;
        }
        assert!(!admitted("c").await);
        drop(claim);
        let back = async {
            while !admitted("c").await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(LIMIT, back).await.unwrap();
    }

    /// The fleet's root is replaced and the bus's node converged, at the same address and with the Hub running.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_hub_follows_a_bus_under_a_replaced_root(app: Application) {
        let state: AppState = (*crate::testing::state(&app).await).clone();
        node("a", "10.44.0.21").await;
        let key = NodeKey::generate().unwrap();
        db::set_nats_key("a", &key.public()).await.unwrap();
        let mut bus = LiveBus::down(&state, "10.44.0.21").await;
        hold("a").await;
        bus.start().await;
        laravel::task::spawn(follow(state.clone()));
        until(&state, Some("10.44.0.21")).await;
        let former = usable(&state).await.unwrap().root;

        pki::generate(true).await.unwrap();
        assert_eq!(
            usable(&state).await,
            None,
            "the bus runs under the former root"
        );
        // The bus still takes what the Hub revokes.
        tokio::time::sleep(LOOK * 4).await;
        assert!(matches!(sync(&state).await, Ok(Told::Confirmed(_))));

        bus.converge().await;
        until(&state, Some("10.44.0.21")).await;
        let root = usable(&state).await.unwrap().root;
        assert_ne!(root, former);
        assert_eq!(Some(root), db::pki::root_certificate().await.unwrap());
        // It holds the whole list again.
        on(&agent(&bus, &state, "a", &key).await).await;
    }

    /// The bus outlives its certificate. The Hub keeps its connection and revokes over it, and names the bus to nobody until
    /// that one runs again with another certificate.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_bus_whose_certificate_ended_is_not_usable_until_it_has_another(app: Application) {
        let state: AppState = (*crate::testing::state(&app).await).clone();
        node("a", "10.44.0.21").await;
        let mut bus = LiveBus::down(&state, "10.44.0.21").await;
        bus.lasts(TimeDelta::seconds(3)).await;
        hold("a").await;
        bus.start().await;
        laravel::task::spawn(follow(state.clone()));
        until(&state, Some("10.44.0.21")).await;
        let connection = state.bus_link.client().unwrap().connection();
        assert!(connection.is_some());

        until(&state, None).await;
        assert_eq!(state.bus_link.client().unwrap().connection(), connection);
        assert!(matches!(sync(&state).await, Ok(Told::Confirmed(_))));
        bus.converge().await;
        until(&state, Some("10.44.0.21")).await;
        assert_ne!(state.bus_link.client().unwrap().connection(), connection);
    }

    /// The signed answer says when the certificate in it ends: after a day, or with the root when that ends sooner.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_certified_node_is_told_when_its_certificate_really_ends(app: Application) {
        let state: AppState = (*crate::testing::state(&app).await).clone();
        node("a", "10.44.0.21").await;
        hold("a").await;
        let key = NodeKey::generate().unwrap();
        db::set_nats_key("a", &key.public()).await.unwrap();
        let hub = db::hub_key::signing_key().await.unwrap();
        let hub = hub.verifying_key().to_bytes();
        let own = rcgen::KeyPair::generate().unwrap().public_key_pem();
        let now = DateTime::from_timestamp(Utc::now().timestamp(), 0).unwrap();
        let ask = async || {
            let request = Certify::sign(&key, &identity("a").await, &own, now.timestamp());
            let peer = "10.44.0.21".parse().unwrap();
            let certified = certify(&state, &request, peer, now).await.unwrap();
            let end = pki::ends_at(&certified.certificate).unwrap().timestamp();
            assert_eq!(certified.expires_at, end);
            assert!(certified.verify(&hub, &request, end - 1));
            assert!(!certified.verify(&hub, &request, end));
            end - now.timestamp()
        };
        assert_eq!(ask().await, 24 * 3600);

        let root = rcgen::KeyPair::generate().unwrap();
        let mut ca = rcgen::CertificateParams::default();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(1));
        ca.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
        let at = |time: DateTime<Utc>| {
            time::OffsetDateTime::from_unix_timestamp(time.timestamp()).unwrap()
        };
        ca.not_before = at(now - TimeDelta::days(30));
        ca.not_after = at(now + TimeDelta::hours(6));
        let certificate = ca.self_signed(&root).unwrap().pem();
        pki::import(&certificate, &root.serialize_pem(), true)
            .await
            .unwrap();
        assert_eq!(ask().await, 6 * 3600);
    }

    /// An agent that still has a name on NATS gets no certificate at any step of its move, and nothing notes that it did. Once the
    /// name is gone the same request counts.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_node_is_certified_only_once_its_agent_moved_to_the_identity(app: Application) {
        use crate::db::node_wire::{Phase, test_legacy, test_moved};

        let state: AppState = (*crate::testing::state(&app).await).clone();
        node("a", "10.44.0.21").await;
        hold("a").await;
        let key = NodeKey::generate().unwrap();
        db::set_nats_key("a", &key.public()).await.unwrap();
        let own = rcgen::KeyPair::generate().unwrap().public_key_pem();
        let now = Utc::now();
        let request = Certify::sign(&key, &identity("a").await, &own, now.timestamp());
        let peer = "10.44.0.21".parse().unwrap();
        for phase in [None, Some(Phase::Migrating), Some(Phase::CuttingOver)] {
            test_legacy("a", phase).await;
            let refused = certify(&state, &request, peer, now).await;
            assert!(
                matches!(refused, Err(CertifyError::Refused)),
                "{phase:?}: {refused:?}"
            );
            let noted = "SELECT count(*) FROM nodes WHERE bus_certified_at IS NOT NULL";
            let noted = db::sql(noted).unwrap().scalar::<i64>().await;
            assert_eq!(noted.unwrap(), Some(0), "{phase:?}");
        }
        test_moved("a").await;
        certify(&state, &request, peer, now).await.unwrap();
    }

    /// The Hub outlives its own certificate: the bus takes it also after that one ended.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_hub_renews_its_certificate_before_it_ends(app: Application) {
        let state: AppState = (*crate::testing::state(&app).await).clone();
        let life = TimeDelta::seconds(4);
        *state.bus_link.lifetime.lock().unwrap() = Some(life);
        node("a", "10.44.0.21").await;
        let mut bus = LiveBus::down(&state, "10.44.0.21").await;
        hold("a").await;
        bus.start().await;
        laravel::task::spawn(follow(state.clone()));
        let first = client_at(&state, "10.44.0.21").await.renew + life / 2;

        while Utc::now() <= first {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        bus.stop().await;
        until(&state, None).await;
        bus.start().await;
        let renewed = client_at(&state, "10.44.0.21").await;
        assert!(renewed.renew > first - life / 2);
    }

    /// What `ORBIT_BUS_ENDPOINT` names counts while no node holds the role.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_configured_bus_counts_until_a_node_holds_the_role(app: Application) {
        let mut state: AppState = (*crate::testing::state(&app).await).clone();
        let network = WireGuardNetwork::testing();
        let configured = |text| parse_configured(text, network);
        assert_eq!(configured("").unwrap(), None);
        for bad in ["10.44.0.9:4470", "quic://192.168.1.2:4470", "quic://bus:1"] {
            assert!(configured(bad).is_err(), "{bad}");
        }
        let own = configured("quic://10.44.0.9:4471").unwrap();
        state.bus_link = std::sync::Arc::new(Link::new(own.clone()));
        assert_eq!(endpoint(&state).await.unwrap(), own);
        node("a", "10.44.0.21").await;
        hold("a").await;
        let at = endpoint(&state).await.unwrap().unwrap();
        assert_eq!(at.to_string(), "quic://10.44.0.21:4470");
    }

    /// Only who gave up on an order has somebody look for what became of it.
    #[test]
    fn a_dismissed_wait_ends_without_a_word() {
        use futures::FutureExt as _;
        let link = Link::default();
        let told = || link.abandoned().now_or_never().is_some();
        let (one, two) = (link.wait_for("op.0", "n1"), link.wait_for("op.0", "n1"));
        one.dismiss();
        assert!(link.waits("op.0", "n1"), "somebody else still does");
        two.dismiss();
        assert!(!link.waits("op.0", "n1"));
        assert!(!told());
        drop(link.wait_for("op.0", "n1"));
        assert!(!link.waits("op.0", "n1"));
        assert!(told());
    }
}
