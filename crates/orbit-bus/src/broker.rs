//! What the bus knows and decides. One lock guards the state, and nothing waits while it is held. Who may do something
//! is checked under the same lock that a new directory takes, so a revocation misses nobody who comes in meanwhile.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use orbit_bulk_relay::{Relay, Rules};
use orbit_bus_client::link::Link;
use orbit_bus_proto::control::{FromBus, HubPresence};
use orbit_bus_proto::directory::{CertificateDigest, Directory, PublicKey, Update};
use orbit_bus_proto::stream::{Answer, Generation, ServiceKind};
use orbit_bus_proto::{Frame, Id, Principal, Refusal, Stamp, code, inspect, subject};
use tokio::sync::{Notify, Semaphore, mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::{TaskTracker, task_tracker::TaskTrackerToken};

use crate::directory::{Held as HeldDirectory, Next, Store, next};
use crate::quota::{Held, Kind, Usage, Waiting};
use crate::{HANDSHAKES, Limits};

/// What a waiting message costs besides its bytes.
const MESSAGE_OVERHEAD: usize = 128;
/// How long the bus remembers who removed a document, and how many removals of one principal. A write of an earlier
/// writer is on its way for less.
const REMOVED_FOR: Duration = Duration::from_hours(1);
const REMOVED: usize = 4096;

/// Which of its rights a principal uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Right {
    Publish,
    Subscribe,
}

/// How a person's app proved itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TicketTerm {
    pub(crate) expires_at: i64,
    pub(crate) signer: PublicKey,
    pub(crate) fleet_epoch: u64,
}

/// One connection that was let in.
#[derive(Debug)]
pub(crate) struct Session {
    pub(crate) id: Id,
    /// The client's session, which outlives the connection.
    pub(crate) client: Id,
    pub(crate) principal: Principal,
    pub(crate) certificate: Option<CertificateDigest>,
    /// None for a client with a certificate.
    pub(crate) ticket: watch::Sender<Option<TicketTerm>>,
    pub(crate) link: Link,
    pub(crate) remote: SocketAddr,
    pub(crate) connected_at: i64,
    pub(crate) usage: Arc<Usage>,
    pub(crate) notices: mpsc::Sender<FromBus>,
    pub(crate) closed: CancellationToken,
    /// Everything that runs for the connection. Once it is empty nothing of the connection goes on.
    pub(crate) tasks: TaskTracker,
    pub(crate) _connection: Held,
}

/// A stream that lasts, and the right it needs.
#[derive(Debug)]
struct Lasting {
    principal: Principal,
    right: Right,
    subject: String,
    /// Tells the stream to end, because the right or the connection is gone.
    end: CancellationToken,
    /// The stream ended.
    ended: CancellationToken,
}

/// Held by a stream that lasts. Dropped, the stream is over.
#[derive(Debug)]
pub(crate) struct Grant {
    broker: Arc<Broker>,
    id: u64,
    pub(crate) end: CancellationToken,
    _ended: DropGuard,
}

impl Drop for Grant {
    fn drop(&mut self) {
        self.broker.state().lasting.remove(&self.id);
    }
}

/// One subscription's messages that were not sent yet.
#[derive(Debug)]
pub(crate) struct Subscription {
    id: u64,
    pattern: String,
    usage: Arc<Usage>,
    queue: Mutex<Queue>,
    pub(crate) arrived: Notify,
}

#[derive(Debug, Default)]
struct Queue {
    messages: VecDeque<(Bytes, Waiting)>,
    missed: u64,
}

impl Subscription {
    /// The next frame, and how many messages were lost before it.
    pub(crate) fn next(&self) -> (u64, Option<(Bytes, Waiting)>) {
        let mut queue = lock(&self.queue);
        (
            std::mem::take(&mut queue.missed),
            queue.messages.pop_front(),
        )
    }
}

/// A watch of documents or nodes: the names whose last value the watcher has not seen. However often one changes, it
/// waits once.
#[derive(Debug)]
pub(crate) struct Watch {
    /// The documents' pattern; none for the nodes.
    pattern: Option<String>,
    changed: Mutex<BTreeSet<String>>,
    pub(crate) arrived: Notify,
}

impl Watch {
    fn mark(&self, name: &str) {
        lock(&self.changed).insert(name.to_owned());
        self.arrived.notify_one();
    }

    pub(crate) fn take(&self) -> BTreeSet<String> {
        std::mem::take(&mut *lock(&self.changed))
    }
}

/// A subject pattern that a connection serves.
#[derive(Debug, Clone)]
pub(crate) struct Service {
    pub(crate) session: Arc<Session>,
    /// The client's own number for it.
    pub(crate) number: u32,
    pattern: String,
    kind: ServiceKind,
}

/// Whoever serves one call or log. Its right and its connection are watched, and waited for, from the moment it was
/// found.
#[derive(Debug)]
pub(crate) struct Serving {
    pub(crate) service: Service,
    pub(crate) grant: Grant,
    _running: TaskTrackerToken,
}

#[derive(Debug)]
struct Document {
    generation: Generation,
    payload: Bytes,
    by: Principal,
    bytes: Held,
    _count: Held,
}

/// A document that was removed. An earlier writer cannot bring it back.
#[derive(Debug)]
struct Removed {
    id: u64,
    generation: Generation,
}

/// A node that counts as online.
#[derive(Debug)]
struct Node {
    connections: Vec<Id>,
    newest: Id,
    /// When the last connection ended; none while there is one.
    left: Option<Instant>,
}

#[derive(Debug, Default)]
struct State {
    directory: Option<Arc<HeldDirectory>>,
    sessions: HashMap<Id, Arc<Session>>,
    usages: HashMap<Principal, Arc<Usage>>,
    lasting: HashMap<u64, Lasting>,
    services: BTreeMap<u64, Service>,
    documents: BTreeMap<String, Document>,
    removed: HashMap<String, Removed>,
    /// Each principal's removals, the oldest first.
    removals: HashMap<Principal, VecDeque<(Instant, u64, String)>>,
    watches: HashMap<u64, Arc<Watch>>,
    nodes: BTreeMap<String, Node>,
    /// The connected Hub's connections, the newest last.
    hubs: Vec<Id>,
    /// Since when no Hub is connected; none while one is.
    hub_left: Option<Instant>,
    /// The server stops: nobody comes in any more.
    stopped: bool,
}

#[derive(Debug, Default)]
struct Counters {
    delivered: AtomicU64,
    missed: AtomicU64,
    quota_refused: AtomicU64,
    forbidden: AtomicU64,
    fenced: AtomicU64,
    refused_connections: AtomicU64,
    revoked_connections: AtomicU64,
}

fn add(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

#[derive(Debug)]
pub(crate) struct Broker {
    pub(crate) bus_id: String,
    pub(crate) limits: Limits,
    /// Room for connections, for handshakes, and for connections whose client has proved nothing yet.
    pub(crate) connections: Semaphore,
    pub(crate) handshakes: Arc<Semaphore>,
    pub(crate) unproven: Semaphore,
    /// The bulk relay this server runs. It serves by the same directory.
    relay: Option<Arc<Relay>>,
    store: Store,
    state: Mutex<State>,
    /// Read on every message, so apart from the state.
    subscriptions: watch::Sender<Arc<[Arc<Subscription>]>>,
    /// Orders the versions of the directory while one is written to disk.
    syncing: tokio::sync::Mutex<()>,
    pub(crate) hub: watch::Sender<HubPresence>,
    next_id: AtomicU64,
    counters: Counters,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whom the relay serves by `directory`: nobody without one.
fn relay_rules(directory: Option<&Directory>) -> Rules {
    let nodes = directory.iter().flat_map(|d| d.principals.keys());
    Rules {
        nodes: Some(
            nodes
                .filter_map(|principal| match principal {
                    Principal::Node(name) => Some(name.clone()),
                    _ => None,
                })
                .collect(),
        ),
        hub_keys: directory.map_or_else(BTreeSet::new, |d| d.hub_keys.clone()),
        revoked_certificates: directory
            .map_or_else(BTreeSet::new, |d| d.revoked_certificates.clone()),
    }
}

impl State {
    fn epoch(&self) -> u64 {
        self.directory
            .as_ref()
            .map_or(0, |held| held.content.fleet_epoch)
    }

    /// Remembers that `by` removed the document `key`.
    fn remember(&mut self, by: &Principal, key: &str, generation: Generation, id: u64) {
        self.removed
            .insert(key.to_owned(), Removed { id, generation });
        let all = self.removals.entry(by.clone()).or_default();
        all.push_back((Instant::now(), id, key.to_owned()));
        while all.len() > REMOVED
            || all
                .front()
                .is_some_and(|(at, ..)| at.elapsed() > REMOVED_FOR)
        {
            let Some((_, id, key)) = all.pop_front() else {
                break;
            };
            // The key may have been written, or removed again, since.
            if self.removed.get(&key).is_some_and(|last| last.id == id) {
                self.removed.remove(&key);
            }
        }
    }

    /// Drops what principals left behind that the directory does not name any more, so that they cost nothing.
    fn forget_strangers(&mut self) {
        let Some(directory) = self.directory.clone() else {
            return;
        };
        let known = |principal: &Principal| {
            matches!(principal, Principal::Hub)
                || directory.content.principals.contains_key(principal)
        };
        self.removals.retain(|by, all| {
            let known = known(by);
            for (_, id, key) in all.iter().filter(|_| !known) {
                if self.removed.get(key).is_some_and(|last| last.id == *id) {
                    self.removed.remove(key);
                }
            }
            known
        });
        let gone = self.documents.iter().filter(|(_, d)| !known(&d.by));
        let gone: Vec<String> = gone.map(|(key, _)| key.clone()).collect();
        for key in gone {
            self.documents.remove(&key);
            self.mark_document(&key);
        }
    }

    /// Whether `principal` may still be connected with this proof.
    fn admits(
        &self,
        principal: &Principal,
        certificate: Option<&CertificateDigest>,
        ticket: Option<&TicketTerm>,
    ) -> bool {
        let directory = self.directory.as_ref().map(|held| &held.content);
        if certificate.is_some_and(|own| {
            directory.is_some_and(|directory| directory.revoked_certificates.contains(own))
        }) {
            return false;
        }
        match principal {
            Principal::Hub | Principal::Bus(_) => true,
            Principal::Node(_) | Principal::ConnUser(_) => directory.is_some_and(|directory| {
                directory.principals.contains_key(principal)
                    && ticket.is_none_or(|ticket| {
                        ticket.fleet_epoch == directory.fleet_epoch
                            && directory.hub_keys.contains(&ticket.signer)
                    })
            }),
        }
    }

    fn may(&self, principal: &Principal, right: Right, subject: &str) -> bool {
        match principal {
            Principal::Hub => true,
            Principal::Bus(_) => false,
            Principal::Node(_) | Principal::ConnUser(_) => self
                .directory
                .as_ref()
                .and_then(|held| held.content.principals.get(principal))
                .is_some_and(|acl| match right {
                    Right::Publish => acl.may_publish(subject),
                    Right::Subscribe => acl.may_subscribe(subject),
                }),
        }
    }

    fn hub_presence(&self) -> HubPresence {
        match self.hubs.last().and_then(|id| self.sessions.get(id)) {
            Some(hub) => HubPresence::Online {
                fleet_epoch: self.epoch(),
                hub_session_id: hub.client,
            },
            None => HubPresence::Offline,
        }
    }

    /// Tells whoever watches the nodes that `name` changed.
    fn mark_node(&self, name: &str) {
        for watch in self.watches.values().filter(|w| w.pattern.is_none()) {
            watch.mark(name);
        }
    }

    /// Tells whoever watches the document that it changed.
    fn mark_document(&self, key: &str) {
        for watch in self.watches.values() {
            if matches!(&watch.pattern, Some(pattern) if subject::covers(pattern, key)) {
                watch.mark(key);
            }
        }
    }
}

impl Broker {
    pub(crate) fn new(
        bus_id: String,
        limits: Limits,
        store: Store,
        relay: Option<Arc<Relay>>,
    ) -> Result<Arc<Self>, String> {
        let directory = store.load()?;
        if let Some(relay) = &relay {
            relay.enforce(relay_rules(directory.as_ref().map(|held| &held.content)));
        }
        Ok(Arc::new(Self {
            bus_id,
            limits,
            connections: Semaphore::new(limits.connections),
            handshakes: Arc::new(Semaphore::new(HANDSHAKES)),
            unproven: Semaphore::new(limits.unproven),
            relay,
            store,
            state: Mutex::new(State {
                directory,
                hub_left: Some(Instant::now()),
                ..State::default()
            }),
            subscriptions: watch::Sender::new(Arc::default()),
            syncing: tokio::sync::Mutex::default(),
            hub: watch::Sender::new(HubPresence::Offline),
            next_id: AtomicU64::new(1),
            counters: Counters::default(),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn number(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn count_refused_connection(&self) {
        add(&self.counters.refused_connections);
    }

    /// Counts `refusal` for [`Self::report`].
    pub(crate) fn count_refusal(&self, refusal: &Refusal) {
        match refusal.code.as_str() {
            code::QUOTA => add(&self.counters.quota_refused),
            code::FORBIDDEN => add(&self.counters.forbidden),
            _ => {}
        }
    }

    pub(crate) fn directory(&self) -> Option<Arc<HeldDirectory>> {
        self.state().directory.clone()
    }

    /// Whether the directory admits whom a certificate names.
    pub(crate) fn admits(&self, principal: &Principal, certificate: &CertificateDigest) -> bool {
        self.state().admits(principal, Some(certificate), None)
    }

    /// What `principal` uses, over all its connections.
    pub(crate) fn usage(&self, principal: &Principal) -> Arc<Usage> {
        let quota = match principal {
            Principal::Hub => self.limits.hub_quota,
            _ => self.limits.quota,
        };
        let mut state = self.state();
        // A stranger who is refused leaves nothing behind for long.
        state.usages.retain(|_, usage| Arc::strong_count(usage) > 1);
        Arc::clone(
            state
                .usages
                .entry(principal.clone())
                .or_insert_with(|| Usage::new(quota)),
        )
    }

    /// Lets a connection in, or says why not. An older connection of the same session ends.
    pub(crate) fn join(&self, session: &Arc<Session>) -> Result<HubPresence, Refusal> {
        let mut state = self.state();
        let ticket = *session.ticket.borrow();
        if state.stopped {
            return Err(Refusal::new(code::SHUTDOWN, "the bus server stops"));
        }
        if let Principal::Bus(id) = &session.principal
            && *id != self.bus_id
        {
            return Err(Refusal::new(
                code::UNKNOWN_PRINCIPAL,
                "this is another bus server",
            ));
        }
        if !state.admits(
            &session.principal,
            session.certificate.as_ref(),
            ticket.as_ref(),
        ) {
            return Err(Refusal::new(
                code::UNKNOWN_PRINCIPAL,
                format_args!("the directory does not admit {}", session.principal),
            ));
        }
        // The Hub vouches for people. Without it nobody new comes in for long: it may have revoked them since.
        if ticket.is_some()
            && state
                .hub_left
                .is_some_and(|left| left.elapsed() >= self.limits.conn_offline_grace)
        {
            return Err(Refusal::new(
                code::HUB_OFFLINE,
                "the Hub is away; try again when it is back",
            ));
        }
        let older = state
            .sessions
            .values()
            .find(|other| other.client == session.client && other.principal == session.principal)
            .cloned();
        state.sessions.insert(session.id, Arc::clone(session));
        match &session.principal {
            Principal::Node(name) => {
                let node = state.nodes.entry(name.clone()).or_insert(Node {
                    connections: Vec::new(),
                    newest: session.id,
                    left: None,
                });
                node.connections.push(session.id);
                (node.newest, node.left) = (session.id, None);
                state.mark_node(name);
            }
            Principal::Hub => {
                state.hubs.push(session.id);
                state.hub_left = None;
            }
            _ => {}
        }
        if let Some(older) = older {
            let replaced = Refusal::new(code::REPLACED, "a newer connection took its place");
            self.end(&mut state, &older, &replaced);
        }
        let hub = state.hub_presence();
        self.hub.send_replace(hub);
        Ok(hub)
    }

    /// Continues a connection with a newer ticket of the same user.
    pub(crate) fn renew(&self, session: &Session, ticket: TicketTerm) -> Result<(), Refusal> {
        let state = self.state();
        if !state.admits(&session.principal, None, Some(&ticket)) {
            let gone = "the Hub's key, the user or the ticket's epoch is not the directory's";
            return Err(Refusal::new(code::TICKET_INVALID, gone));
        }
        session.ticket.send_replace(Some(ticket));
        Ok(())
    }

    /// Ends a connection now, in every respect but the tasks that still notice it.
    fn end(&self, state: &mut State, session: &Session, reason: &Refusal) {
        session.link.close(reason);
        session.closed.cancel();
        if state.sessions.remove(&session.id).is_none() {
            return;
        }
        state
            .services
            .retain(|_, service| service.session.id != session.id);
        match &session.principal {
            Principal::Node(name) => {
                if let Some(node) = state.nodes.get_mut(name) {
                    node.connections.retain(|id| *id != session.id);
                    match node.connections.last() {
                        Some(newest) => node.newest = *newest,
                        None => node.left = Some(Instant::now()),
                    }
                    state.mark_node(name);
                }
            }
            Principal::Hub => {
                state.hubs.retain(|id| *id != session.id);
                if state.hubs.is_empty() {
                    state.hub_left = Some(Instant::now());
                }
                self.hub.send_replace(state.hub_presence());
            }
            _ => {}
        }
        tracing::info!(principal = %session.principal, connection = %session.id, %reason, "a connection ended");
    }

    /// Ends a connection that is over. A node counts as offline when it does not come back within the grace time.
    pub(crate) fn leave(self: &Arc<Self>, session: &Session, reason: &Refusal) {
        let mut state = self.state();
        self.end(&mut state, session, reason);
        let Principal::Node(name) = &session.principal else {
            return;
        };
        let Some(left) = state.nodes.get(name).and_then(|node| node.left) else {
            return;
        };
        drop(state);
        let (broker, name) = (Arc::clone(self), name.clone());
        tokio::spawn(async move {
            tokio::time::sleep_until(left + broker.limits.node_grace).await;
            let mut state = broker.state();
            if state
                .nodes
                .get(&name)
                .is_some_and(|node| node.left == Some(left))
            {
                state.nodes.remove(&name);
                state.mark_node(&name);
            }
        });
    }

    /// Ends every connection, because the server stops, and answers them.
    pub(crate) fn shut_down(&self) -> Vec<Link> {
        if let Some(relay) = &self.relay {
            relay.close();
        }
        let mut state = self.state();
        state.stopped = true;
        let all: Vec<_> = state.sessions.values().cloned().collect();
        let stops = Refusal::new(code::SHUTDOWN, "the bus server stops");
        for session in &all {
            self.end(&mut state, session, &stops);
        }
        all.iter().map(|session| session.link.clone()).collect()
    }

    /// Waits until the bulk relay's connections are gone, after [`Self::shut_down`].
    pub(crate) async fn relay_ended(&self) {
        if let Some(relay) = &self.relay {
            relay.ended().await;
        }
    }

    fn check(
        state: &State,
        principal: &Principal,
        right: Right,
        subject: &str,
    ) -> Result<(), Refusal> {
        let valid = match right {
            Right::Publish => subject::is_subject(subject),
            Right::Subscribe => subject::is_pattern(subject),
        };
        if !valid {
            return Err(Refusal::new(
                code::SUBJECT_INVALID,
                "the subject is not a valid one",
            ));
        }
        if state.may(principal, right, subject) {
            return Ok(());
        }
        Err(Refusal::new(
            code::FORBIDDEN,
            format_args!("{principal} has no right to {subject}"),
        ))
    }

    /// Checks a right for a stream that lasts. The stream ends when the right does.
    pub(crate) fn grant(
        self: &Arc<Self>,
        session: &Session,
        right: Right,
        subject: &str,
    ) -> Result<Grant, Refusal> {
        let mut state = self.state();
        Self::check(&state, &session.principal, right, subject)?;
        Ok(self.lasting(&mut state, session, right, subject))
    }

    /// Watches a right that was checked under the same lock.
    fn lasting(
        self: &Arc<Self>,
        state: &mut State,
        session: &Session,
        right: Right,
        subject: &str,
    ) -> Grant {
        let (id, end, ended) = (
            self.number(),
            session.closed.child_token(),
            CancellationToken::new(),
        );
        let lasting = Lasting {
            principal: session.principal.clone(),
            right,
            subject: subject.to_owned(),
            end: end.clone(),
            ended: ended.clone(),
        };
        state.lasting.insert(id, lasting);
        Grant {
            broker: Arc::clone(self),
            id,
            end,
            _ended: ended.drop_guard(),
        }
    }

    pub(crate) fn subscribe(&self, session: &Session, pattern: &str) -> Arc<Subscription> {
        let subscription = Arc::new(Subscription {
            id: self.number(),
            pattern: pattern.to_owned(),
            usage: Arc::clone(&session.usage),
            queue: Mutex::default(),
            arrived: Notify::new(),
        });
        self.subscriptions.send_modify(|all| {
            let new = std::iter::once(&subscription);
            *all = all.iter().chain(new).cloned().collect();
        });
        subscription
    }

    pub(crate) fn unsubscribe(&self, subscription: &Subscription) {
        self.subscriptions.send_modify(|all| {
            let others = all.iter().filter(|other| other.id != subscription.id);
            *all = others.cloned().collect();
        });
    }

    /// Queues a message for every subscriber. A subscriber that is too slow for it misses it; nobody waits.
    pub(crate) fn publish(
        &self,
        from: &Principal,
        subject: &str,
        payload: Bytes,
    ) -> Result<(), Refusal> {
        Self::check(&self.state(), from, Right::Publish, subject)?;
        let all = Arc::clone(&self.subscriptions.borrow());
        let mut matching = all
            .iter()
            .filter(|subscription| subject::covers(&subscription.pattern, subject))
            .peekable();
        if matching.peek().is_none() {
            return Ok(());
        }
        let head = Answer::Message {
            subject: subject.to_owned(),
            from: from.clone(),
        };
        let frame = Frame::new(head, payload)
            .encode()
            .map_err(|error| Refusal::new(code::PROTOCOL, error))?;
        for subscription in matching {
            let waiting = subscription
                .usage
                .wait(from, frame.len() + MESSAGE_OVERHEAD);
            let mut queue = lock(&subscription.queue);
            if let Ok(waiting) = waiting {
                queue.messages.push_back((frame.clone(), waiting));
                add(&self.counters.delivered);
            } else {
                queue.missed += 1;
                add(&self.counters.missed);
            }
            subscription.arrived.notify_one();
        }
        Ok(())
    }

    pub(crate) fn serve(
        &self,
        session: &Arc<Session>,
        number: u32,
        pattern: &str,
        kind: ServiceKind,
    ) -> u64 {
        let id = self.number();
        let service = Service {
            session: Arc::clone(session),
            number,
            pattern: pattern.to_owned(),
            kind,
        };
        let mut state = self.state();
        // A connection that ended meanwhile was already forgotten.
        if state.sessions.contains_key(&session.id) {
            state.services.insert(id, service);
        }
        id
    }

    pub(crate) fn stop_serving(&self, id: u64) {
        self.state().services.remove(&id);
    }

    /// The newest connection that serves `subject` and still may.
    pub(crate) fn service(
        self: &Arc<Self>,
        subject: &str,
        kind: ServiceKind,
    ) -> Result<Serving, Refusal> {
        let mut state = self.state();
        let serves = |service: &&Service| {
            service.kind == kind
                && subject::covers(&service.pattern, subject)
                && state.may(&service.session.principal, Right::Subscribe, subject)
        };
        let service = state.services.values().rev().find(serves).cloned();
        let service = service.ok_or_else(|| {
            Refusal::new(code::NO_SERVICE, format_args!("nobody serves {subject}"))
        })?;
        Ok(Serving {
            grant: self.lasting(&mut state, &service.session, Right::Subscribe, subject),
            _running: service.session.tasks.token(),
            service,
        })
    }

    /// Writes a document, or removes it without a `payload`. The inner error is the newer writer's generation.
    pub(crate) fn write_document(
        &self,
        session: &Session,
        key: &str,
        generation: Generation,
        payload: Option<Bytes>,
    ) -> Result<Result<(), Generation>, Refusal> {
        let mut state = self.state();
        Self::check(&state, &session.principal, Right::Publish, key)?;
        let epoch = state.epoch();
        if generation.fleet_epoch > epoch {
            return Err(Refusal::new(
                code::PROTOCOL,
                format_args!("the bus's directory is at epoch {epoch}"),
            ));
        }
        let written = state.documents.get(key).map(|document| document.generation);
        let removed = state.removed.get(key).map(|removed| removed.generation);
        let newest = written.max(removed).max(Some(Generation::new(epoch, 0)));
        if let Some(newest) = newest.filter(|newest| generation < *newest) {
            add(&self.counters.fenced);
            return Ok(Err(newest));
        }
        if let Some(payload) = payload {
            let size = payload.len() + key.len();
            match state.documents.get_mut(key) {
                Some(document) if document.by == session.principal => {
                    document.bytes.resize(size)?;
                    (document.generation, document.payload) = (generation, payload);
                }
                _ => {
                    let document = Document {
                        generation,
                        payload,
                        by: session.principal.clone(),
                        bytes: session.usage.take(Kind::DocumentBytes, size)?,
                        _count: session.usage.take(Kind::Documents, 1)?,
                    };
                    state.documents.insert(key.to_owned(), document);
                }
            }
            state.removed.remove(key);
        } else {
            state.documents.remove(key);
            state.remember(&session.principal, key, generation, self.number());
        }
        state.mark_document(key);
        Ok(Ok(()))
    }

    /// A document's last value as an answer.
    pub(crate) fn document(&self, key: &str) -> Frame<Answer> {
        let key = key.to_owned();
        match self.state().documents.get(&key) {
            Some(document) => {
                let generation = document.generation;
                Frame::new(
                    Answer::Document { key, generation },
                    document.payload.clone(),
                )
            }
            None => Answer::Absent { key }.into(),
        }
    }

    /// Checks the right to read one document.
    pub(crate) fn read_document(
        &self,
        principal: &Principal,
        key: &str,
    ) -> Result<Frame<Answer>, Refusal> {
        Self::check(&self.state(), principal, Right::Subscribe, key)?;
        Ok(self.document(key))
    }

    /// Whether a node is there, as an answer.
    pub(crate) fn node(&self, name: &str) -> Frame<Answer> {
        Answer::Presence {
            node: name.to_owned(),
            connection_id: self.state().nodes.get(name).map(|node| node.newest),
        }
        .into()
    }

    /// Starts a watch of the documents `pattern` matches, or of the nodes. It begins with everything there is.
    pub(crate) fn watch(&self, pattern: Option<String>) -> (u64, Arc<Watch>) {
        let id = self.number();
        let mut state = self.state();
        let existing = match &pattern {
            Some(pattern) => state
                .documents
                .keys()
                .filter(|key| subject::covers(pattern, key))
                .cloned()
                .collect(),
            None => state.nodes.keys().cloned().collect(),
        };
        let watch = Arc::new(Watch {
            pattern,
            changed: Mutex::new(existing),
            arrived: Notify::new(),
        });
        state.watches.insert(id, Arc::clone(&watch));
        (id, watch)
    }

    pub(crate) fn unwatch(&self, id: u64) {
        self.state().watches.remove(&id);
    }

    /// Takes the directory's next version. When it answers a stamp, the version is on disk, and every connection it
    /// revokes and every stream it forbids is over.
    pub(crate) async fn sync(&self, stamp: Stamp, update: Update) -> Result<Answer, Refusal> {
        let _one_at_a_time = self.syncing.lock().await;
        let current = self.state().directory.clone();
        let taken = match next(current.as_deref(), stamp, update)? {
            Next::Same => return Ok(Answer::Directory(stamp)),
            Next::Resync => {
                let have = current.map(|held| held.stamp);
                return Ok(Answer::Resync { have });
            }
            Next::Take(taken) => taken,
        };
        let (store, saved) = (self.store.clone(), Arc::clone(&taken));
        tokio::task::spawn_blocking(move || store.save(&saved))
            .await
            .map_err(|error| error.to_string())
            .and_then(|saved| saved)
            .map_err(|error| Refusal::new(code::INTERNAL, error))?;

        let (revoked, forbidden) = self.enforce(taken);
        for session in revoked {
            session.link.cut().await;
            session.tasks.close();
            session.tasks.wait().await;
        }
        for ended in forbidden {
            ended.cancelled().await;
        }
        let mut state = self.state();
        state.usages.retain(|_, usage| Arc::strong_count(usage) > 1);
        Ok(Answer::Directory(stamp))
    }

    /// Makes `directory` count. Answers the connections it ended and the streams it told to end.
    fn enforce(
        &self,
        directory: Arc<HeldDirectory>,
    ) -> (Vec<Arc<Session>>, Vec<CancellationToken>) {
        let mut state = self.state();
        let transfers = self
            .relay
            .iter()
            .flat_map(|relay| relay.enforce(relay_rules(Some(&directory.content))));
        let transfers: Vec<_> = transfers.collect();
        if directory.content.fleet_epoch > state.epoch() {
            // The epoch alone fences the writers of before.
            state.removed.clear();
            state.removals.clear();
        }
        state.directory = Some(directory);
        let revoked: Vec<_> = state
            .sessions
            .values()
            .filter(|session| {
                let ticket = *session.ticket.borrow();
                !state.admits(
                    &session.principal,
                    session.certificate.as_ref(),
                    ticket.as_ref(),
                )
            })
            .cloned()
            .collect();
        for session in &revoked {
            let reason = Refusal::new(code::REVOKED, "the directory revoked the principal");
            self.end(&mut state, session, &reason);
            add(&self.counters.revoked_connections);
        }
        // A revoked node is not coming back: no grace time.
        let gone: Vec<_> = state
            .nodes
            .keys()
            .filter(|name| !state.admits(&Principal::Node((*name).clone()), None, None))
            .cloned()
            .collect();
        for name in gone {
            state.nodes.remove(&name);
            state.mark_node(&name);
        }
        let forbidden = state
            .lasting
            .values()
            .filter(|stream| !state.may(&stream.principal, stream.right, &stream.subject))
            .map(|stream| {
                stream.end.cancel();
                stream.ended.clone()
            })
            .chain(transfers)
            .collect();
        state.forget_strangers();
        self.hub.send_replace(state.hub_presence());
        (revoked, forbidden)
    }

    /// What `orbit-bus inspect` shows.
    pub(crate) fn report(&self) -> inspect::Report {
        let count = |count: usize| u32::try_from(count).unwrap_or(u32::MAX);
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let subscriptions = self.subscriptions.borrow().len();
        let state = self.state();
        let mut connections: Vec<_> = state
            .sessions
            .values()
            .map(|session| inspect::Connection {
                connection_id: session.id.to_string(),
                session_id: session.client.to_string(),
                principal: session.principal.to_string(),
                transport: session.link.transport(),
                remote: session.remote.to_string(),
                connected_at: session.connected_at,
            })
            .collect();
        connections.sort_by(|a, b| {
            (&a.principal, &a.connection_id).cmp(&(&b.principal, &b.connection_id))
        });
        inspect::Report {
            bus_id: self.bus_id.clone(),
            directory: state
                .directory
                .as_ref()
                .map(|held| inspect::DirectoryReport {
                    fleet_epoch: held.stamp.fleet_epoch,
                    version: held.stamp.version,
                    sha256: hex(&held.stamp.sha256),
                    principals: count(held.content.principals.len()),
                }),
            hub_session_id: match state.hub_presence() {
                HubPresence::Online { hub_session_id, .. } => Some(hub_session_id.to_string()),
                HubPresence::Offline => None,
            },
            connections,
            nodes_online: state.nodes.keys().cloned().collect(),
            streams: count(state.lasting.len()),
            subscriptions: count(subscriptions + state.watches.len()),
            services: count(state.services.len()),
            documents: count(state.documents.len()),
            document_bytes: state
                .documents
                .values()
                .map(|document| u64::try_from(document.payload.len()).unwrap_or(u64::MAX))
                .sum(),
            counters: inspect::Counters {
                delivered: read(&self.counters.delivered),
                missed: read(&self.counters.missed),
                quota_refused: read(&self.counters.quota_refused),
                forbidden: read(&self.counters.forbidden),
                fenced: read(&self.counters.fenced),
                refused_connections: read(&self.counters.refused_connections),
                revoked_connections: read(&self.counters.revoked_connections),
            },
            relay: self.relay.as_ref().map(|relay| {
                let now = relay.stats();
                inspect::Relay {
                    waiting: count(now.waiting),
                    active: count(now.active),
                    transfers: now.transfers,
                    bytes: now.bytes,
                }
            }),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        // Writing to a string cannot fail.
        let _ = write!(text, "{byte:02x}");
        text
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use orbit_bus_client::link::Tuning;
    use orbit_bus_proto::WSS_PATH;
    use orbit_bus_proto::directory::{Acl, Directory};
    use tokio::time::timeout;

    use super::*;
    use crate::support;

    /// A WebSocket in memory.
    pub(crate) async fn link() -> Link {
        let (near, far) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let url = format!("ws://bus{WSS_PATH}");
            let (_socket, _) = tokio_tungstenite::client_async(url, far).await.unwrap();
            std::future::pending::<()>().await;
        });
        Link::accept_wss(near, Tuning::default()).await.unwrap()
    }

    /// A connection of `principal`.
    async fn session(broker: &Broker, principal: &Principal) -> Arc<Session> {
        let usage = broker.usage(principal);
        Arc::new(Session {
            id: orbit_bus_client::new_id().unwrap(),
            client: orbit_bus_client::new_id().unwrap(),
            principal: principal.clone(),
            certificate: None,
            ticket: watch::Sender::new(None),
            link: link().await,
            remote: ([127, 0, 0, 1], 1).into(),
            connected_at: 0,
            _connection: usage.take(Kind::Connections, 1).unwrap(),
            usage,
            notices: mpsc::channel(1).0,
            closed: CancellationToken::new(),
            tasks: TaskTracker::new(),
        })
    }

    /// The Hub hears that a directory holds only when nothing it forbids still runs, however long that takes to end.
    #[tokio::test]
    async fn the_answer_to_a_directory_waits_for_all_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let broker = Broker::new("one".into(), Limits::default(), store.clone(), None).unwrap();
        let node = Principal::Node("a".into());
        let directory = |version, acls: &[Acl]| Directory {
            fleet_epoch: 1,
            version,
            principals: acls
                .iter()
                .map(|acl| (node.clone(), acl.clone()))
                .collect::<BTreeMap<_, _>>(),
            ..Directory::default()
        };
        let sync = |directory: Directory| {
            let broker = Arc::clone(&broker);
            let stamp = directory.stamp();
            let synced = async move { broker.sync(stamp, Update::Snapshot(directory)).await };
            (stamp, tokio::spawn(synced))
        };
        let reads = Acl {
            subscribe: vec!["a.>".into()],
            ..Acl::default()
        };
        sync(directory(1, &[reads])).1.await.unwrap().unwrap();
        let session = session(&broker, &node).await;
        broker.join(&session).unwrap();
        let running = session.tasks.token();
        let grant = broker.grant(&session, Right::Subscribe, "a.b").unwrap();
        // A log that the node serves, from the moment that the bus found who serves it.
        broker.serve(&session, 1, "a.>", ServiceKind::Log);
        let serving = broker.service("a.log", ServiceKind::Log).unwrap();
        let short = Duration::from_millis(100);

        // The node loses its right, not its connection.
        let (stamp, mut synced) = sync(directory(2, &[Acl::default()]));
        assert!(timeout(short, &mut synced).await.is_err());
        assert!(grant.end.is_cancelled() && !session.closed.is_cancelled());
        assert!(serving.grant.end.is_cancelled());
        drop(grant);
        assert!(timeout(short, &mut synced).await.is_err());
        let found = broker.service("a.log", ServiceKind::Log);
        assert_eq!(found.unwrap_err().code, code::NO_SERVICE);
        drop(serving);
        assert_eq!(synced.await.unwrap(), Ok(Answer::Directory(stamp)));

        let (stamp, mut synced) = sync(directory(3, &[]));
        assert!(timeout(short, &mut synced).await.is_err());
        assert!(session.closed.is_cancelled());
        assert_eq!(broker.report().connections.len(), 0);
        drop(running);
        assert_eq!(synced.await.unwrap(), Ok(Answer::Directory(stamp)));
        assert_eq!(store.load().unwrap().unwrap().stamp, stamp);
    }
    /// What the relay carries is among what a directory's answer waits for. On this one thread nothing runs between the
    /// change and the first look.
    #[tokio::test]
    async fn the_answer_to_a_directory_waits_for_the_relay() {
        use orbit_bulk::identity::Principal as End;
        use orbit_bulk::rendezvous::{Side, join};
        let bulk = support::Fleet::new();
        let dir = tempfile::tempdir().unwrap();
        let relay = Relay::new(Rules::default());
        let store = Store::new(dir.path());
        let limits = Limits::default();
        let broker = Broker::new("one".into(), limits, store, Some(Arc::clone(&relay))).unwrap();
        let directory = |version, names: &[&str]| {
            let nodes = names.iter().map(|name| Principal::Node((*name).into()));
            Directory {
                version,
                principals: nodes.map(|node| (node, Acl::default())).collect(),
                hub_keys: [bulk.hub_key()].into(),
                ..Directory::default()
            }
        };
        let first = directory(1, &["a", "b"]);
        let synced = broker.sync(first.stamp(), Update::Snapshot(first));
        synced.await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(Arc::clone(&relay).listen(listener, bulk.identity(&End::Relay)));
        let stored = support::stage(
            &orbit_bulk::staging::Shelf::new(dir.path().join("a")),
            "export-01",
            b"abc",
        );
        let ticket = bulk.verified(&bulk.ticket("export-01", &stored));
        let a = bulk.identity(&support::node("a"));
        let limit = Duration::from_secs(10);
        let source = tokio::spawn(async move {
            let joined = join(address, &ticket, Side::Source, &a, limit).await;
            joined.map(drop)
        });
        while relay.stats().waiting == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let next = directory(2, &["a"]);
        let stamp = next.stamp();
        let held = HeldDirectory {
            content: next,
            stamp,
        };
        let (_, awaited) = broker.enforce(Arc::new(held));
        assert_eq!(awaited.len(), 1);
        assert!(!awaited[0].is_cancelled() && relay.stats().waiting == 1);
        timeout(limit, awaited[0].cancelled()).await.unwrap();
        assert_eq!(relay.stats().waiting, 0);
        source.await.unwrap().unwrap_err();
    }

    /// Removals cost no quota, and nothing of a principal that is gone stays.
    #[tokio::test]
    async fn removed_documents_and_principals_leave_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let broker = Broker::new("one".into(), Limits::default(), store, None).unwrap();
        let all = Acl {
            publish: vec![">".into()],
            subscribe: vec![">".into()],
        };
        let sync = async |version, names: &[&str]| {
            let named = names.iter().map(|name| Principal::Node((*name).into()));
            let directory = Directory {
                fleet_epoch: 1,
                version,
                principals: named.map(|node| (node, all.clone())).collect(),
                ..Directory::default()
            };
            let synced = broker.sync(directory.stamp(), Update::Snapshot(directory));
            synced.await.unwrap();
        };
        sync(1, &["a", "b"]).await;
        let [a, b] = ["a", "b"].map(|name| Principal::Node(name.into()));
        let first = session(&broker, &a).await;
        let other = session(&broker, &b).await;
        broker.join(&first).unwrap();
        broker.join(&other).unwrap();
        let generation = Generation::new(1, 5);
        let write = |by: &Session, key: &str, generation, payload| {
            broker.write_document(by, key, generation, payload)
        };
        let some = || Some(Bytes::from_static(b"x"));
        for n in 0..(REMOVED + 10) {
            let key = format!("a.{n}");
            write(&first, &key, generation, some()).unwrap().unwrap();
            write(&first, &key, generation, None).unwrap().unwrap();
        }
        write(&other, "b.0", generation, None).unwrap().unwrap();
        // One principal's removals push out its own oldest ones alone.
        let earlier = Generation::new(1, 4);
        assert_eq!(broker.state().removed.len(), REMOVED + 1);
        for key in ["a.10", "a.200", "b.0"] {
            assert_eq!(write(&other, key, earlier, some()), Ok(Err(generation)));
        }
        write(&first, "a.kept", generation, some())
            .unwrap()
            .unwrap();
        assert_eq!(broker.report().documents, 1);

        drop(first);
        sync(2, &["b"]).await;
        let state = broker.state();
        assert!(!state.usages.contains_key(&a) && state.usages.contains_key(&b));
        assert_eq!((state.documents.len(), state.removed.len()), (0, 1));
        assert!(!state.removals.contains_key(&a));
    }
}
