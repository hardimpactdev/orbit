//! What the bus knows and decides. One lock guards the state, and nothing waits while it is held. Who may do something
//! is checked under the same lock that a new directory takes, so a revocation misses nobody who comes in meanwhile.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use orbit_bus_client::link::Link;
use orbit_bus_proto::control::{FromBus, HubPresence};
use orbit_bus_proto::directory::{CertificateDigest, PublicKey, Update};
use orbit_bus_proto::stream::{Answer, Generation, ServiceKind};
use orbit_bus_proto::{Frame, Id, Principal, Refusal, Stamp, code, inspect, subject};
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;

use crate::Limits;
use crate::directory::{Held as HeldDirectory, Next, Store, next};
use crate::quota::{Held, Kind, Usage, Waiting};

/// What a waiting message costs besides its bytes.
const MESSAGE_OVERHEAD: usize = 128;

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
    /// Tells the stream to end, because the right is gone.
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

#[derive(Debug)]
struct Document {
    generation: Generation,
    /// None once it was removed. The bus remembers who removed it, so an earlier writer cannot bring it back.
    payload: Option<Bytes>,
    count: Held,
    bytes: Held,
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
    watches: HashMap<u64, Arc<Watch>>,
    nodes: BTreeMap<String, Node>,
    /// The connected Hub's connections, the newest last.
    hubs: Vec<Id>,
    /// Since when no Hub is connected; none while one is.
    hub_left: Option<Instant>,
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

impl State {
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
                    && ticket.is_none_or(|ticket| directory.hub_keys.contains(&ticket.signer))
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
                fleet_epoch: self
                    .directory
                    .as_ref()
                    .map_or(0, |held| held.content.fleet_epoch),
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
    pub(crate) fn new(bus_id: String, limits: Limits, store: Store) -> Result<Arc<Self>, String> {
        let directory = store.load()?;
        Ok(Arc::new(Self {
            bus_id,
            limits,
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

    pub(crate) fn hub_keys(&self) -> BTreeSet<PublicKey> {
        self.state()
            .directory
            .as_ref()
            .map_or_else(BTreeSet::new, |held| held.content.hub_keys.clone())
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
            let gone = "the Hub's key or the user is not in the directory";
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
        let mut state = self.state();
        let all: Vec<_> = state.sessions.values().cloned().collect();
        let stops = Refusal::new(code::SHUTDOWN, "the bus server stops");
        for session in &all {
            self.end(&mut state, session, &stops);
        }
        all.iter().map(|session| session.link.clone()).collect()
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
        let (id, end, ended) = (
            self.number(),
            CancellationToken::new(),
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
        Ok(Grant {
            broker: Arc::clone(self),
            id,
            end,
            _ended: ended.drop_guard(),
        })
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

    /// The newest connection that serves `subject`.
    pub(crate) fn service(&self, subject: &str, kind: ServiceKind) -> Result<Service, Refusal> {
        self.state()
            .services
            .values()
            .rev()
            .find(|service| service.kind == kind && subject::covers(&service.pattern, subject))
            .cloned()
            .ok_or_else(|| Refusal::new(code::NO_SERVICE, format_args!("nobody serves {subject}")))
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
        let epoch = state
            .directory
            .as_ref()
            .map_or(0, |held| held.content.fleet_epoch);
        let mut newest = Generation::new(epoch, 0);
        if let Some(document) = state.documents.get(key) {
            newest = newest.max(document.generation);
        }
        if generation < newest {
            add(&self.counters.fenced);
            return Ok(Err(newest));
        }
        let size = payload
            .as_ref()
            .map_or(0, |payload| payload.len() + key.len());
        match state.documents.get_mut(key) {
            Some(document) if document.count.is_of(&session.usage) => {
                document.bytes.resize(size)?;
                (document.generation, document.payload) = (generation, payload);
            }
            _ => {
                let document = Document {
                    generation,
                    payload,
                    count: session.usage.take(Kind::Documents, 1)?,
                    bytes: session.usage.take(Kind::DocumentBytes, size)?,
                };
                state.documents.insert(key.to_owned(), document);
            }
        }
        state.mark_document(key);
        Ok(Ok(()))
    }

    /// A document's last value as an answer.
    pub(crate) fn document(&self, key: &str) -> Frame<Answer> {
        let key = key.to_owned();
        match self.state().documents.get(&key) {
            Some(Document {
                generation,
                payload: Some(payload),
                ..
            }) => {
                let generation = *generation;
                Frame::new(Answer::Document { key, generation }, payload.clone())
            }
            _ => Answer::Absent { key }.into(),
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
                .iter()
                .filter(|(key, document)| {
                    document.payload.is_some() && subject::covers(pattern, key)
                })
                .map(|(key, _)| key.clone())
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
            session.tasks.close();
            session.tasks.wait().await;
        }
        for ended in forbidden {
            ended.cancelled().await;
        }
        Ok(Answer::Directory(stamp))
    }

    /// Makes `directory` count. Answers the connections it ended and the streams it told to end.
    fn enforce(
        &self,
        directory: Arc<HeldDirectory>,
    ) -> (Vec<Arc<Session>>, Vec<CancellationToken>) {
        let mut state = self.state();
        let epoch = directory.content.fleet_epoch;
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
            .collect();
        // The epoch alone fences the writers of removed documents of earlier epochs.
        state.documents.retain(|_, document| {
            document.payload.is_some() || document.generation.fleet_epoch >= epoch
        });
        self.hub.send_replace(state.hub_presence());
        (revoked, forbidden)
    }

    /// What `orbit-bus inspect` shows.
    pub(crate) fn report(&self, relay: Option<inspect::Relay>) -> inspect::Report {
        let count = |count: usize| u32::try_from(count).unwrap_or(u32::MAX);
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let subscriptions = self.subscriptions.borrow().len();
        let state = self.state();
        let documents = || {
            state
                .documents
                .values()
                .filter_map(|document| document.payload.as_ref())
        };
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
            documents: count(documents().count()),
            document_bytes: documents()
                .map(|payload| u64::try_from(payload.len()).unwrap_or(u64::MAX))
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
            relay,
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
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use orbit_bus_client::link::Tuning;
    use orbit_bus_proto::WSS_PATH;
    use orbit_bus_proto::directory::{Acl, Directory};
    use tokio::time::timeout;

    use super::*;

    /// A connection of `principal`, over a WebSocket in memory.
    async fn session(broker: &Broker, principal: &Principal) -> Arc<Session> {
        let (near, far) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let url = format!("ws://bus{WSS_PATH}");
            let (_socket, _) = tokio_tungstenite::client_async(url, far).await.unwrap();
            std::future::pending::<()>().await;
        });
        let usage = broker.usage(principal);
        Arc::new(Session {
            id: orbit_bus_client::new_id().unwrap(),
            client: orbit_bus_client::new_id().unwrap(),
            principal: principal.clone(),
            certificate: None,
            ticket: watch::Sender::new(None),
            link: Link::accept_wss(near, Tuning::default()).await.unwrap(),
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
        let broker = Broker::new("one".into(), Limits::default(), store.clone()).unwrap();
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
        let short = Duration::from_millis(100);

        // The node loses its right, not its connection.
        let (stamp, mut synced) = sync(directory(2, &[Acl::default()]));
        assert!(timeout(short, &mut synced).await.is_err());
        assert!(grant.end.is_cancelled() && !session.closed.is_cancelled());
        drop(grant);
        assert_eq!(synced.await.unwrap(), Ok(Answer::Directory(stamp)));

        let (stamp, mut synced) = sync(directory(3, &[]));
        assert!(timeout(short, &mut synced).await.is_err());
        assert!(session.closed.is_cancelled());
        assert_eq!(broker.report(None).connections.len(), 0);
        drop(running);
        assert_eq!(synced.await.unwrap(), Ok(Answer::Directory(stamp)));
        assert_eq!(store.load().unwrap().unwrap().stamp, stamp);
    }
}
