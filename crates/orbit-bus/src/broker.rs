//! What the bus knows and decides. One lock guards the state, and nothing waits while it is held. Who may do something
//! is checked under the same lock that a new directory takes, so a revocation misses nobody who comes in meanwhile.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use orbit_bus_client::link::Link;
use orbit_bus_proto::control::{FromBus, HubPresence};
use orbit_bus_proto::directory::{Generation, PublicKey, Update};
use orbit_bus_proto::stream::{Answer, ServiceKind};
use orbit_bus_proto::{Frame, Id, Principal, Refusal, Stamp, code, inspect, subject};
use tokio::sync::{Notify, Semaphore, mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::{TaskTracker, task_tracker::TaskTrackerToken};

use crate::directory::{Held as HeldDirectory, Next, next};
use crate::quota::{Held, Usage, Waiting};
use crate::{HANDSHAKES, Limits};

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
    pub(crate) generation: Generation,
}

/// One connection that was let in.
#[derive(Debug)]
pub(crate) struct Session {
    pub(crate) id: Id,
    /// The client's session, which outlives the connection.
    pub(crate) client: Id,
    pub(crate) principal: Principal,
    /// Which of the principal's credentials it came in with. Every newer ticket has the same.
    pub(crate) generation: Generation,
    /// None for a client with a certificate.
    pub(crate) ticket: watch::Sender<Option<TicketTerm>>,
    pub(crate) link: Link,
    pub(crate) remote: SocketAddr,
    pub(crate) connected_at: i64,
    pub(crate) usage: Arc<Usage>,
    pub(crate) notices: mpsc::Sender<FromBus>,
    pub(crate) closed: CancellationToken,
    /// The directory ended the connection. The calls it made are cancelled then, not only left.
    pub(crate) revoked: AtomicBool,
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
    /// The Hub connection that reads it; none for everybody else.
    hub: Option<Id>,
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

/// A watch of the nodes: the names of those whose last state the watcher has not seen. However often one changes, it
/// waits once.
#[derive(Debug)]
pub(crate) struct Watch {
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

/// A node that counts as online.
#[derive(Debug)]
struct Node {
    connections: Vec<Id>,
    newest: Id,
    /// When the last connection ended; none while there is one.
    left: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
struct NewestHub {
    connection: Id,
    session: Id,
}

#[derive(Debug, Default)]
struct State {
    directory: Option<Arc<HeldDirectory>>,
    sessions: HashMap<Id, Arc<Session>>,
    usages: HashMap<Principal, Arc<Usage>>,
    lasting: HashMap<u64, Lasting>,
    services: BTreeMap<u64, Service>,
    watches: HashMap<u64, Arc<Watch>>,
    nodes: BTreeMap<String, Node>,
    /// The Hub that came last, also when it is gone. Only this connection acts for the Hub.
    newest_hub: Option<NewestHub>,
    /// The sessions of the Hubs before it, 16 bytes for each start of a Hub. None of them comes in again.
    former_hubs: HashSet<Id>,
    /// Since when that Hub is not connected; none while it is.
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
    state: Mutex<State>,
    /// Read on every message, so apart from the state.
    subscriptions: watch::Sender<Arc<[Arc<Subscription>]>>,
    /// One version of the directory is taken, and everything it forbids ended, before the next one.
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
        generation: &Generation,
        ticket: Option<&TicketTerm>,
    ) -> bool {
        let directory = self.directory.as_ref().map(|held| &held.content);
        match principal {
            Principal::Hub | Principal::Bus(_) => true,
            Principal::Node(_) | Principal::ConnUser(_) => directory.is_some_and(|directory| {
                let own = directory.principals.get(principal);
                own.is_some_and(|own| own.generation == *generation)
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

    /// Whether `session` is a Hub's connection that a newer one replaced.
    fn is_former_hub(&self, session: &Session) -> bool {
        session.principal == Principal::Hub
            && self.newest_hub.map(|hub| hub.connection) != Some(session.id)
    }

    fn hub_presence(&self) -> HubPresence {
        let hub = self.newest_hub.map(|hub| hub.connection);
        match hub.and_then(|id| self.sessions.get(&id)) {
            Some(hub) => HubPresence::Online {
                hub_session_id: hub.client,
            },
            None => HubPresence::Offline,
        }
    }

    /// Tells whoever watches the nodes that `name` changed.
    fn mark_node(&self, name: &str) {
        for watch in self.watches.values() {
            watch.mark(name);
        }
    }
}

impl Broker {
    pub(crate) fn new(bus_id: String, limits: Limits) -> Arc<Self> {
        Arc::new(Self {
            bus_id,
            limits,
            connections: Semaphore::new(limits.connections),
            handshakes: Arc::new(Semaphore::new(HANDSHAKES)),
            unproven: Semaphore::new(limits.unproven),
            state: Mutex::new(State {
                hub_left: Some(Instant::now()),
                ..State::default()
            }),
            subscriptions: watch::Sender::new(Arc::default()),
            syncing: tokio::sync::Mutex::default(),
            hub: watch::Sender::new(HubPresence::Offline),
            next_id: AtomicU64::new(1),
            counters: Counters::default(),
        })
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
    pub(crate) fn admits(&self, principal: &Principal, generation: &Generation) -> bool {
        self.state().admits(principal, generation, None)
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

    /// Lets a connection in, or says why not. An older connection of the same session ends, and so does the Hub that a new
    /// one replaces, for good.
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
        let vouched = matches!(session.principal, Principal::Hub | Principal::Bus(_));
        if state.directory.is_none() && !vouched {
            return Err(no_directory());
        }
        if !state.admits(&session.principal, &session.generation, ticket.as_ref()) {
            return Err(Refusal::new(
                code::UNKNOWN_PRINCIPAL,
                format_args!("the directory does not admit {}", session.principal),
            ));
        }
        if session.principal == Principal::Hub && state.former_hubs.contains(&session.client) {
            return Err(superseded());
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
            .find(|other| {
                other.principal == session.principal
                    && (other.client == session.client || other.principal == Principal::Hub)
            })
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
                let newest = NewestHub {
                    connection: session.id,
                    session: session.client,
                };
                let former = state.newest_hub.replace(newest);
                if let Some(former) = former.filter(|former| former.session != session.client) {
                    state.former_hubs.insert(former.session);
                }
                state.hub_left = None;
            }
            _ => {}
        }
        if let Some(older) = older {
            let reason = if older.client == session.client {
                Refusal::new(code::REPLACED, "a newer connection took its place")
            } else {
                superseded()
            };
            self.end(&mut state, &older, &reason);
        }
        let hub = state.hub_presence();
        self.hub.send_replace(hub);
        Ok(hub)
    }

    /// Continues a connection with a newer ticket of the same user.
    pub(crate) fn renew(&self, session: &Session, ticket: TicketTerm) -> Result<(), Refusal> {
        let state = self.state();
        if ticket.generation != session.generation
            || !state.admits(&session.principal, &session.generation, Some(&ticket))
        {
            let gone = "the Hub's key or this identity of the user is not in the directory";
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
            Principal::Hub if !state.is_former_hub(session) => {
                state.hub_left = Some(Instant::now());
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

    /// Ends every connection, because the server stops.
    pub(crate) fn shut_down(&self) {
        let mut state = self.state();
        state.stopped = true;
        let all: Vec<_> = state.sessions.values().cloned().collect();
        let stops = Refusal::new(code::SHUTDOWN, "the bus server stops");
        for session in &all {
            self.end(&mut state, session, &stops);
        }
    }

    fn check(state: &State, session: &Session, right: Right, subject: &str) -> Result<(), Refusal> {
        if state.is_former_hub(session) {
            let why = "a newer connection of the Hub took its place";
            return Err(Refusal::new(code::REPLACED, why));
        }
        let principal = &session.principal;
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
        Self::check(&state, session, right, subject)?;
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
            hub: (session.principal == Principal::Hub).then_some(session.id),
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

    /// Queues a message for every subscriber. A subscriber that is too slow for it misses it; nobody waits. A Hub that
    /// another one replaced gets nothing any more.
    pub(crate) fn publish(
        &self,
        session: &Session,
        subject: &str,
        payload: Bytes,
    ) -> Result<(), Refusal> {
        let from = &session.principal;
        let newest_hub = {
            let state = self.state();
            Self::check(&state, session, Right::Publish, subject)?;
            state.newest_hub.map(|hub| hub.connection)
        };
        let all = Arc::clone(&self.subscriptions.borrow());
        let mut matching = all
            .iter()
            .filter(|subscription| subscription.hub.is_none() || subscription.hub == newest_hub)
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

    /// The newest connection that serves `subject` and still may. Of the Hub's only its newest connection serves: one that
    /// was replaced would answer from what it knew before, whenever it registered.
    pub(crate) fn service(
        self: &Arc<Self>,
        subject: &str,
        kind: ServiceKind,
    ) -> Result<Serving, Refusal> {
        let mut state = self.state();
        let serves = |service: &&Service| {
            service.kind == kind
                && !state.is_former_hub(&service.session)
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

    /// Whether a node is there, as an answer.
    pub(crate) fn node(&self, name: &str) -> Frame<Answer> {
        Answer::Presence {
            node: name.to_owned(),
            connection_id: self.state().nodes.get(name).map(|node| node.newest),
        }
        .into()
    }

    /// Starts a watch of the nodes. It begins with every one that is online.
    pub(crate) fn watch(&self) -> (u64, Arc<Watch>) {
        let id = self.number();
        let mut state = self.state();
        let watch = Arc::new(Watch {
            changed: Mutex::new(state.nodes.keys().cloned().collect()),
            arrived: Notify::new(),
        });
        state.watches.insert(id, Arc::clone(&watch));
        (id, watch)
    }

    pub(crate) fn unwatch(&self, id: u64) {
        self.state().watches.remove(&id);
    }

    /// Takes the directory's next version from a connection of the Hub. When it answers a stamp, that version counts, and
    /// every connection it revokes and every stream it forbids is over.
    pub(crate) async fn sync(
        &self,
        hub: &Session,
        stamp: Stamp,
        update: Update,
    ) -> Result<Answer, Refusal> {
        let _one_at_a_time = self.syncing.lock().await;
        let (revoked, forbidden) = {
            let mut state = self.state();
            // A Hub that was replaced may have sent this before, and it arrives only now.
            if state.is_former_hub(hub) {
                return Err(Refusal::new(
                    code::DIRECTORY_STALE,
                    "a newer connection of the Hub owns the directory",
                ));
            }
            let current = state.directory.clone();
            match next(current.as_deref(), hub.client, stamp, update)? {
                Next::Resync => {
                    let have = current.map(|held| held.stamp);
                    return Ok(Answer::Resync { have });
                }
                Next::Take(taken) => self.enforce(&mut state, taken),
            }
        };
        for session in revoked {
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
        state: &mut State,
        directory: Arc<HeldDirectory>,
    ) -> (Vec<Arc<Session>>, Vec<CancellationToken>) {
        state.directory = Some(directory);
        let revoked: Vec<_> = state
            .sessions
            .values()
            .filter(|session| {
                let ticket = *session.ticket.borrow();
                !state.admits(&session.principal, &session.generation, ticket.as_ref())
            })
            .cloned()
            .collect();
        for session in &revoked {
            let reason = Refusal::new(code::REVOKED, "the directory revoked the principal");
            session.revoked.store(true, Ordering::Release);
            self.end(state, session, &reason);
            add(&self.counters.revoked_connections);
        }
        // A revoked node is not coming back: no grace time.
        let gone: Vec<_> = state
            .nodes
            .keys()
            .filter(|name| {
                let node = Principal::Node((*name).clone());
                let held = state.directory.as_ref();
                held.is_none_or(|held| !held.content.principals.contains_key(&node))
            })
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
                    version: held.stamp.version,
                    sha256: hex(&held.stamp.sha256),
                    principals: count(held.content.principals.len()),
                }),
            hub_session_id: match state.hub_presence() {
                HubPresence::Online { hub_session_id } => Some(hub_session_id.to_string()),
                HubPresence::Offline => None,
            },
            connections,
            nodes_online: state.nodes.keys().cloned().collect(),
            streams: count(state.lasting.len()),
            subscriptions: count(subscriptions + state.watches.len()),
            services: count(state.services.len()),
            counters: inspect::Counters {
                delivered: read(&self.counters.delivered),
                missed: read(&self.counters.missed),
                quota_refused: read(&self.counters.quota_refused),
                forbidden: read(&self.counters.forbidden),
                refused_connections: read(&self.counters.refused_connections),
                revoked_connections: read(&self.counters.revoked_connections),
            },
        }
    }
}

/// Why a Hub is out for good.
fn superseded() -> Refusal {
    Refusal::new(code::HUB_SUPERSEDED, "another Hub took its place")
}

/// Why nobody but the Hub comes in yet.
pub(crate) fn no_directory() -> Refusal {
    Refusal::new(
        code::HUB_OFFLINE,
        "the Hub gave the bus no directory yet; try again",
    )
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
    use std::time::Duration;

    use orbit_bus_client::link::{Tuning, dial, server};
    use orbit_bus_client::tls;
    use orbit_bus_proto::directory::{Acl, Directory};
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
    use tokio::time::timeout;

    use super::*;
    use crate::quota::Kind;

    /// The server's end of a connection on loopback.
    pub(crate) async fn link() -> Link {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let root = params.self_signed(&key).unwrap().pem();
        let bus = Principal::Bus("one".into()).certificate_name().unwrap();
        let own = KeyPair::generate().unwrap();
        let leaf = CertificateParams::new(vec![bus, "127.0.0.1".into()]).unwrap();
        let leaf = leaf.signed_by(&own, &Issuer::new(params, key)).unwrap();
        let identity = tls::Identity::from_pem(&leaf.pem(), &own.serialize_pem()).unwrap();
        let tuning = Tuning::default();
        let config = server(&tls::server(&root, &identity).unwrap(), tuning).unwrap();
        let near = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let address = near.local_addr().unwrap();
        let endpoint = format!("quic://{address}").parse().unwrap();
        tokio::spawn(async move {
            let client = tls::client(&root, None).unwrap();
            let far = dial(&endpoint, &client, tuning).await.unwrap();
            far.closed().await
        });
        Link::accepted(near.accept().await.unwrap().await.unwrap())
    }

    /// A connection of `principal`.
    pub(crate) async fn session(broker: &Broker, principal: &Principal) -> Arc<Session> {
        let usage = broker.usage(principal);
        Arc::new(Session {
            id: orbit_bus_client::new_id().unwrap(),
            client: orbit_bus_client::new_id().unwrap(),
            principal: principal.clone(),
            generation: [0; 16],
            ticket: watch::Sender::new(None),
            link: link().await,
            remote: ([127, 0, 0, 1], 1).into(),
            connected_at: 0,
            _connection: usage.take(Kind::Connections, 1).unwrap(),
            usage,
            notices: mpsc::channel(1).0,
            closed: CancellationToken::new(),
            revoked: AtomicBool::new(false),
            tasks: TaskTracker::new(),
        })
    }

    /// A broker with a connected Hub.
    pub(crate) async fn broker() -> (Arc<Broker>, Arc<Session>) {
        let broker = Broker::new("one".into(), Limits::default());
        let hub = session(&broker, &Principal::Hub).await;
        broker.join(&hub).unwrap();
        (broker, hub)
    }

    /// What a replaced Hub sent before it was cut off may be looked at only after. None of it counts, and its session never
    /// comes in again.
    #[tokio::test]
    async fn nothing_a_replaced_hub_sent_counts() {
        let (broker, former) = broker().await;
        broker.serve(&former, 1, "hub.>", ServiceKind::Call);
        let newer = session(&broker, &Principal::Hub).await;
        broker.join(&newer).unwrap();
        assert!(former.closed.is_cancelled());

        let refused = |refusal: Refusal| refusal.code;
        let published = broker.publish(&former, "node.a.notice", Bytes::new());
        assert_eq!(refused(published.unwrap_err()), code::REPLACED);
        for right in [Right::Publish, Right::Subscribe] {
            let grant = broker.grant(&former, right, "node.a.order");
            assert_eq!(refused(grant.unwrap_err()), code::REPLACED);
        }
        broker.serve(&former, 2, "hub.>", ServiceKind::Call);
        let found = broker.service("hub.state.a", ServiceKind::Call);
        assert_eq!(refused(found.unwrap_err()), code::NO_SERVICE);
        let directory = Directory::default();
        let (stamp, update) = (directory.stamp(), Update::Snapshot(directory));
        let synced = broker.sync(&former, stamp, update).await;
        assert_eq!(refused(synced.unwrap_err()), code::DIRECTORY_STALE);

        let gone = Refusal::new(code::SHUTDOWN, "it stops");
        broker.leave(&newer, &gone);
        let returned = broker.join(&former);
        assert_eq!(refused(returned.unwrap_err()), code::HUB_SUPERSEDED);
        assert_eq!(broker.report().hub_session_id, None);
    }

    /// The Hub hears that a directory holds only when nothing it forbids still runs, however long that takes to end.
    #[tokio::test]
    async fn the_answer_to_a_directory_waits_for_all_it_ends() {
        let (broker, hub) = broker().await;
        let node = Principal::Node("a".into());
        let directory = |version, acls: &[Acl]| Directory {
            version,
            principals: acls.iter().map(|acl| (node.clone(), acl.clone())).collect(),
            ..Directory::default()
        };
        let sync = |directory: Directory| {
            let (broker, hub) = (Arc::clone(&broker), Arc::clone(&hub));
            let stamp = directory.stamp();
            let update = Update::Snapshot(directory);
            let synced = async move { broker.sync(&hub, stamp, update).await };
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
        assert_eq!(broker.report().connections.len(), 1);
        drop(running);
        assert_eq!(synced.await.unwrap(), Ok(Answer::Directory(stamp)));
    }
}
