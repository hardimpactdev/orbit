//! The private route of each clone's Conn Server: the Mac counterpart of the Linux Instance's `conn` proxy device.
//!
//! The Hub advertises an Instance's Conn Server at `conn.listen:conn.port`, the node's private Orbit address and the
//! port it reserved. On a Mac, VMPal's forward binds that port on loopback only (`127.0.0.1` and `::1`) and carries it to
//! the guest's 3773; the agent's own relay and turns use that forward. A [`Routes`] entry listens on the private address
//! at the same port and copies every connection's bytes to the forward and back, as the Incus proxy device does on
//! Linux. It adds nothing to the stream: the guest's Conn Server authenticates every request and socket itself, so a
//! missing, invalid or revoked session is refused there, exactly as on Linux.
//!
//! - A route is first *held*: its socket is bound on the private endpoint, which keeps every other socket off it, but it
//!   does not listen, so a connection is refused and nothing behind the forward is reachable. It is *activated*, and
//!   only then forwards, once the caller has shown that VMPal's forward reaches the Instance's own clone and tunnel
//!   admission passes again.
//! - The route listens only on an address the admission check accepts: in production a private IPv4 address verified
//!   against the running Orbit tunnel ([`super::tunnel::tunnel_admit`]). It never binds a wildcard, loopback, LAN or
//!   public address, and never takes an endpoint another Instance's route or another process holds, on that address or
//!   on a wildcard. Live routes are revalidated via [`Routes::revalidate`] and closed on lost or ambiguous evidence.
//! - A revoke (`conn.session_revoke`) goes through the server's HTTP API, which refuses the session's new requests and
//!   closes its open sockets at once. The route forwards that close to the client: a stream the server ends is ended.
//! - [`Routes::close`] stops the listener and drops every connection it carries before it returns, so a destroyed
//!   Instance leaves no listener and no open stream, and its endpoint can be bound again at once.
//!
//! - An Instance created with Remote Control has a second route of the same kind ([`Service::RemoteControl`]): it
//!   listens on the same private address at the Instance's Remote Control port and copies bytes to VMPal's forward of
//!   that port, which reaches the guest's Remote Control on 3780. It opens, closes and recovers with the Conn route. The
//!   guest's Remote Control accepts connections only from the VM's gateway, the host, and checks each viewer's token.
//! - Each route carries UDP on the same endpoint, for Conn Server's QUIC and Remote Control's video. Each client gets
//!   its own bridge socket to the verified guest, bypassing VMPal's TCP-only forward. A Conn route that cannot bind its
//!   UDP port is refused; a Remote Control route keeps TCP. Remote Control's peer rules cover its UDP flows too.
//! - A Remote Control route records each connection's peer (its WireGuard address) with a cancel handle of its own.
//!   [`Routes::drop_peer`] (`remote_control.drop_peer`, sent when the Hub revokes a grant or an identity) closes one
//!   peer's connections on one Instance or on all of them, and refuses that peer's new connections there until a
//!   one-shot deadline [`DROP_REFUSAL`] later, which outlives every token minted before the revoke. The Conn route
//!   tracks no peer and is never dropped this way.
//!
//! The routes run on a small runtime of their own, so the blocking order handlers can open and close them.

mod udp;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::runtime::Runtime;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

/// How long a connection waits for VMPal's forward to accept it.
const FORWARD_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Each direction's copy buffer on a routed connection.
const COPY_BUFFER: usize = 64 * 1024;
/// How many connections may wait in the private listener's queue.
const BACKLOG: u32 = 128;
/// How long [`Routes::drop_peer`] refuses the dropped peer's new Remote Control connections: a token's lifetime, the
/// verifier's clock-skew allowance and a margin ([`orbit_proto::remote_control::DROP_REFUSAL_SECS`], 70 s).
#[allow(clippy::cast_sign_loss)]
pub(crate) const DROP_REFUSAL: Duration =
    Duration::from_secs(orbit_proto::remote_control::DROP_REFUSAL_SECS as u64);

/// Accepts or refuses the private address a route would listen on.
#[cfg(test)]
pub(crate) type Admit = dyn Fn(Ipv4Addr) -> Result<(), String> + Send + Sync;

/// Admission policy for private route addresses, with optional batch observation sharing.
pub(crate) trait Admitter: Send + Sync {
    fn check(&self, listen: Ipv4Addr) -> Result<(), String>;

    fn check_batch(&self, addrs: &[Ipv4Addr]) -> HashMap<Ipv4Addr, Result<(), String>> {
        let mut results = HashMap::with_capacity(addrs.len());
        for &addr in addrs {
            results.entry(addr).or_insert_with(|| self.check(addr));
        }
        results
    }
}

#[cfg(test)]
struct FnAdmitter(Box<Admit>);

#[cfg(test)]
impl Admitter for FnAdmitter {
    fn check(&self, listen: Ipv4Addr) -> Result<(), String> {
        (self.0)(listen)
    }
}

/// The guest service a route publishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Service {
    /// The guest's Conn Server, on 3773.
    Conn,
    /// The guest's Remote Control, on 3780.
    RemoteControl,
}

impl Service {
    const fn name(self) -> &'static str {
        match self {
            Self::Conn => "conn",
            Self::RemoteControl => "remote_control",
        }
    }
}

/// One route: an Instance's route for one service. A bare Instance id names its Conn route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub(crate) instance: u64,
    pub(crate) service: Service,
}

impl Key {
    /// Instance `instance`'s Remote Control route.
    pub(crate) const fn remote_control(instance: u64) -> Self {
        Self {
            instance,
            service: Service::RemoteControl,
        }
    }
}

impl From<u64> for Key {
    fn from(instance: u64) -> Self {
        Self {
            instance,
            service: Service::Conn,
        }
    }
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.service {
            Service::Conn => write!(f, "instance {}", self.instance),
            Service::RemoteControl => write!(f, "instance {} (Remote Control)", self.instance),
        }
    }
}

/// One route.
struct Route {
    generation: u64,
    at: SocketAddrV4,
    stage: Stage,
}

enum Stage {
    /// Bound, not listening: the endpoint is the Instance's, and every connection is refused.
    Held(TcpSocket, Option<std::net::UdpSocket>),
    /// Listening and forwarding until `stop`.
    Active {
        stop: CancellationToken,
        task: JoinHandle<()>,
    },
}

#[derive(Default)]
struct State {
    next_generation: u64,
    open: HashMap<Key, Route>,
}

impl State {
    fn alloc_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        self.next_generation
    }
}

/// The clock [`Peers`] reads its refusal deadlines against.
type Clock = Box<dyn Fn() -> Instant + Send + Sync>;

/// The live connections of every Remote Control route, each with its peer, and the peers a drop refuses for now.
struct Peers {
    clock: Clock,
    state: Mutex<PeerState>,
}

#[derive(Default)]
struct PeerState {
    next_id: u64,
    live: HashMap<u64, Live>,
    /// Refused peers: on one Instance (`Some`) or on every Instance (`None`), until the deadline.
    refused: HashMap<(Option<u64>, Ipv4Addr), Instant>,
}

/// One live Remote Control connection.
struct Live {
    instance: u64,
    peer: Ipv4Addr,
    cancel: CancellationToken,
    gate: Gate,
}

/// Whether a connection may still send. A send holds it for its one nonblocking write; a drop closes it under the
/// [`Peers`] lock, so the drop returns only after any send in progress and no send follows it.
type Gate = Arc<Mutex<bool>>;

/// A connection's place in [`Peers`]: removed when the connection ends.
struct Tracked {
    peers: Arc<Peers>,
    id: u64,
    cancel: CancellationToken,
    gate: Gate,
}

impl Tracked {
    /// Lock order is always [`Peers`] then a gate. A sender holds only its gate.
    fn gate(&self) -> MutexGuard<'_, bool> {
        self.gate.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.peers.lock().live.remove(&self.id);
    }
}

impl Peers {
    fn new(clock: Clock) -> Self {
        Self {
            clock,
            state: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, PeerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records a connection from `peer` to Instance `instance`, or answers `None` while a drop refuses the peer there.
    /// A deadline that has passed is forgotten.
    fn admit(self: &Arc<Self>, instance: u64, peer: Ipv4Addr) -> Option<Tracked> {
        let now = (self.clock)();
        let mut state = self.lock();
        for key in [(Some(instance), peer), (None, peer)] {
            match state.refused.get(&key) {
                Some(&until) if now < until => return None,
                Some(_) => {
                    state.refused.remove(&key);
                }
                None => {}
            }
        }
        state.next_id = state.next_id.wrapping_add(1);
        let id = state.next_id;
        let cancel = CancellationToken::new();
        let gate = Arc::new(Mutex::new(true));
        state.live.insert(
            id,
            Live {
                instance,
                peer,
                cancel: cancel.clone(),
                gate: Arc::clone(&gate),
            },
        );
        drop(state);
        Some(Tracked {
            peers: Arc::clone(self),
            id,
            cancel,
            gate,
        })
    }

    /// Cancels `peer`'s connections to `instance`, or to every Instance, and refuses the peer there until
    /// [`DROP_REFUSAL`] from now. Answers how many connections it cancelled.
    fn drop_peer(&self, instance: Option<u64>, peer: Ipv4Addr) -> usize {
        let now = (self.clock)();
        let until = now + DROP_REFUSAL;
        let mut state = self.lock();
        state.refused.retain(|_, deadline| now < *deadline);
        let deadline = state.refused.entry((instance, peer)).or_insert(until);
        *deadline = (*deadline).max(until);
        let mut dropped = 0;
        state.live.retain(|_, live| {
            let hit = live.peer == peer && instance.is_none_or(|id| id == live.instance);
            if hit {
                *live.gate.lock().unwrap_or_else(PoisonError::into_inner) = false;
                live.cancel.cancel();
                dropped += 1;
            }
            !hit
        });
        dropped
    }
}

/// The private routes of this Mac's clones.
pub(crate) struct Routes {
    admit: Box<dyn Admitter>,
    state: Mutex<State>,
    runtime: OnceLock<Runtime>,
    udp: Option<udp::Config>,
    #[cfg(test)]
    test_forward: Option<SocketAddrV4>,
    peers: Arc<Peers>,
}

impl Routes {
    #[cfg(test)]
    pub(crate) fn new(admit: Box<Admit>) -> Self {
        Self::with_admitter(Box::new(FnAdmitter(admit)))
    }

    pub(crate) fn with_admitter(admit: Box<dyn Admitter>) -> Self {
        Self::with_clock(admit, Box::new(Instant::now))
    }

    fn with_clock(admit: Box<dyn Admitter>, clock: Clock) -> Self {
        Self {
            admit,
            state: Mutex::default(),
            runtime: OnceLock::new(),
            udp: None,
            #[cfg(test)]
            test_forward: None,
            peers: Arc::new(Peers::new(clock)),
        }
    }

    /// Enables both services' datagrams with independent guest and host address evidence.
    pub(crate) fn with_udp(
        mut self,
        links: Arc<super::Links>,
        address: impl Fn(u64) -> super::Ownership + Send + Sync + 'static,
    ) -> Self {
        self.udp = Some(udp::Config::new(links, Arc::new(address)));
        self
    }

    /// Closes every live Remote Control connection from WireGuard address `peer` to Instance `instance`, or to every
    /// Instance when `instance` is `None`, and refuses that peer's new Remote Control connections there for
    /// [`DROP_REFUSAL`]. Other peers' connections and every Conn route are untouched. Answers how many connections it
    /// closed; a peer with none is progress.
    pub(crate) fn drop_peer(&self, instance: Option<u64>, peer: Ipv4Addr) -> usize {
        let dropped = self.peers.drop_peer(instance, peer);
        tracing::info!(?instance, %peer, dropped, "Remote Control peer dropped");
        dropped
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn runtime(&self) -> Result<&Runtime, String> {
        if let Some(runtime) = self.runtime.get() {
            return Ok(runtime);
        }
        let built = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("conn-routes")
            .enable_io()
            .enable_time()
            .build()
            .map_err(|e| format!("conn.listen_unavailable: cannot start the route runtime: {e}"))?;
        Ok(self.runtime.get_or_init(|| built))
    }

    /// Evaluates admission for `addrs` in one shared observation where supported.
    pub(crate) fn check_batch(&self, addrs: &[Ipv4Addr]) -> HashMap<Ipv4Addr, Result<(), String>> {
        self.admit.check_batch(addrs)
    }

    /// Whether a route may listen on `at`, and no other route, of another Instance or of this Instance's other
    /// service, holds `at`'s port.
    ///
    /// # Errors
    /// `conn.listen_unsafe` or `conn.listen_unavailable` from the admission check, or `conn.listen_conflict`.
    pub(crate) fn check(&self, key: impl Into<Key>, at: SocketAddrV4) -> Result<(), String> {
        let key = key.into();
        self.admit.check(*at.ip())?;
        conflict(&self.state(), key, at)
    }

    /// Holds `at` for Instance `instance` without listening: no connection reaches anything until
    /// [`Routes::activate`]. A route the Instance held before closes first; another Instance's route or another
    /// process's socket is never touched.
    ///
    /// # Errors
    /// The checks of [`Routes::check`] refuse it, or the address cannot be bound.
    pub(crate) fn hold(&self, key: impl Into<Key>, at: SocketAddrV4) -> Result<(), String> {
        self.hold_with_generation(key.into(), at).map(|_| ())
    }

    fn hold_with_generation(&self, key: Key, at: SocketAddrV4) -> Result<u64, String> {
        self.check(key, at)?;
        self.close_key(key);
        let socket = bind(at)?;
        let udp = self.bind_udp(key, at)?;
        let mut state = self.state();
        conflict(&state, key, at)?;
        let generation = state.alloc_generation();
        state.open.insert(
            key,
            Route {
                generation,
                at,
                stage: Stage::Held(socket, udp),
            },
        );
        Ok(generation)
    }

    /// The route's UDP socket, when datagrams are enabled. Only Remote Control does without one it cannot bind.
    fn bind_udp(&self, key: Key, at: SocketAddrV4) -> Result<Option<std::net::UdpSocket>, String> {
        if self.udp.is_none() {
            return Ok(None);
        }
        match (std::net::UdpSocket::bind(at), key.service) {
            (Ok(socket), _) => Ok(Some(socket)),
            (Err(error), Service::Conn) => Err(listen_error(format_args!("UDP {at}"), &error)),
            (Err(error), Service::RemoteControl) => {
                tracing::warn!(instance = key.instance, %error, "Remote Control UDP unavailable");
                Ok(None)
            }
        }
    }

    /// Rechecks tunnel admission and starts forwarding the endpoint Instance `instance` holds to VMPal's forward at
    /// `127.0.0.1:<port>`. Call it only once that forward is known to reach the Instance's own clone.
    ///
    /// # Errors
    /// The Instance holds no endpoint, tunnel admission fails, or it cannot listen; the held endpoint is released then.
    pub(crate) fn activate(&self, key: impl Into<Key>) -> Result<(), String> {
        let key = key.into();
        let (generation, at) = {
            let state = self.state();
            let Some(route) = state.open.get(&key) else {
                return Err(format!("conn.listen_unavailable: {key} holds no endpoint"));
            };
            match route.stage {
                Stage::Held(..) => (route.generation, route.at),
                Stage::Active { .. } => return Ok(()),
            }
        };
        // Recheck tunnel admission outside the lock before exposing the listener.
        if let Err(err) = self.admit.check(*at.ip()) {
            self.close_if_generation(key, generation);
            return Err(err);
        }
        self.activate_held(key, generation)
    }

    fn activate_held(&self, key: Key, expected_generation: u64) -> Result<(), String> {
        let runtime = self.runtime()?;
        let mut state = self.state();
        let matches = state.open.get(&key).is_some_and(|r| {
            r.generation == expected_generation && matches!(r.stage, Stage::Held(..))
        });
        if !matches {
            return Err(format!("conn.listen_unavailable: {key} holds no endpoint"));
        }
        let Some(route) = state.open.remove(&key) else {
            return Err(format!("conn.listen_unavailable: {key} holds no endpoint"));
        };
        let Stage::Held(socket, held_udp) = route.stage else {
            state.open.insert(key, route);
            return Ok(());
        };
        let at = route.at;
        // The held socket may have queued datagrams before activation. Only a
        // new bind after the final admission check may carry client traffic.
        let udp = match held_udp {
            Some(held) => {
                drop(held);
                self.bind_udp(key, at)?
            }
            None => None,
        };
        let relay = self.udp.as_ref().zip(udp).map(|(config, socket)| {
            config.relay(socket, key, udp::Profile::new(key.service, &self.peers))
        });
        let listener = {
            let _entered = runtime.enter();
            // Linux checks TIME_WAIT again at listen, so restore reuse when the hold ends.
            #[cfg(all(test, target_os = "linux"))]
            socket.set_reuseaddr(true).expect("reuse at listen");
            socket
                .listen(BACKLOG)
                .map_err(|e| format!("conn.listen_unavailable: cannot listen on {at}: {e}"))?
        };
        let stop = CancellationToken::new();
        let forward = SocketAddrV4::new(Ipv4Addr::LOCALHOST, at.port());
        #[cfg(test)]
        let forward = self.test_forward.unwrap_or(forward);
        let track = match key.service {
            Service::Conn => None,
            Service::RemoteControl => Some((Arc::clone(&self.peers), key.instance)),
        };
        let task = runtime.spawn(serve_route(listener, forward, stop.clone(), track, relay));
        let generation = state.alloc_generation();
        state.open.insert(
            key,
            Route {
                generation,
                at,
                stage: Stage::Active { stop, task },
            },
        );
        tracing::info!(instance = key.instance, service = key.service.name(), %at, "private route open");
        Ok(())
    }

    /// Blocks until `expected` has been delivered into the held UDP socket's kernel receive buffer,
    /// leaving the datagram queued (`peek` is non-destructive) so activation genuinely discards it.
    #[cfg(test)]
    fn wait_held_udp_queued(&self, key: Key, expected: &[u8], timeout: Duration) {
        let socket = {
            let state = self.state();
            match state.open.get(&key).map(|route| &route.stage) {
                Some(Stage::Held(_, Some(udp))) => udp.try_clone().expect("clone held UDP socket"),
                _ => panic!("expected held UDP socket for {key}"),
            }
        };
        socket.set_read_timeout(Some(timeout)).unwrap();
        let mut buf = vec![0; expected.len().max(1) + 1];
        let len = socket.peek(&mut buf).expect("held UDP datagram queued");
        assert_eq!(&buf[..len], expected);
    }

    /// Holds and activates at once, for a forward already known to reach the Instance's clone.
    ///
    /// # Errors
    /// As [`Routes::hold`] and [`Routes::activate`].
    pub(crate) fn open(&self, key: impl Into<Key>, at: SocketAddrV4) -> Result<(), String> {
        let key = key.into();
        let generation = self.hold_with_generation(key, at)?;
        self.activate_held(key, generation).inspect_err(|_| {
            self.close_if_generation(key, generation);
        })
    }

    /// Closes every route of Instance `instance`, its Conn route and its Remote Control route: the listeners and every
    /// connection they carry are gone when this returns. A route that is not open is progress. Call it off the async
    /// runtime: it waits.
    pub(crate) fn close(&self, instance: u64) {
        for service in [Service::Conn, Service::RemoteControl] {
            self.close_key(Key { instance, service });
        }
    }

    fn close_key(&self, key: Key) {
        let Some(route) = self.state().open.remove(&key) else {
            return;
        };
        self.stop_removed(key, route);
    }

    /// Closes route `key` only if its generation still matches `expected_generation`, preventing a stale validation
    /// from closing a replacement route.
    fn close_if_generation(&self, key: Key, expected_generation: u64) -> bool {
        let removed = {
            let mut state = self.state();
            if state
                .open
                .get(&key)
                .is_some_and(|route| route.generation == expected_generation)
            {
                state.open.remove(&key)
            } else {
                None
            }
        };
        let Some(route) = removed else {
            return false;
        };
        self.stop_removed(key, route);
        true
    }

    fn stop_removed(&self, key: Key, route: Route) {
        let Stage::Active { stop, task } = route.stage else {
            // A held socket is released as it drops.
            return;
        };
        stop.cancel();
        let (instance, service) = (key.instance, key.service.name());
        if let Some(runtime) = self.runtime.get()
            && runtime.block_on(task).is_err()
        {
            tracing::warn!(instance, service, "the private route stopped abnormally");
        }
        tracing::info!(instance, service, at = %route.at, "private route closed");
    }

    /// Rechecks every active route against live tunnel admission using one shared observation, closing only affected
    /// routes whose generation still matches. Does zero work when no routes are active and never holds the route state
    /// lock during I/O.
    pub(crate) fn revalidate(&self) -> Vec<u64> {
        let active: Vec<(Key, u64, SocketAddrV4)> = {
            let state = self.state();
            state
                .open
                .iter()
                .filter_map(|(&key, route)| {
                    matches!(route.stage, Stage::Active { .. }).then_some((
                        key,
                        route.generation,
                        route.at,
                    ))
                })
                .collect()
        };
        if active.is_empty() {
            return Vec::new();
        }
        let addrs: Vec<Ipv4Addr> = active.iter().map(|(_, _, at)| *at.ip()).collect();
        let outcomes = self.admit.check_batch(&addrs);
        let mut closed = Vec::new();
        for (key, generation, at) in active {
            if let Some(Err(reason)) = outcomes.get(at.ip())
                && self.close_if_generation(key, generation)
            {
                tracing::warn!(
                    instance = key.instance,
                    service = key.service.name(),
                    %at,
                    %reason,
                    "private route closed after tunnel check failed"
                );
                if !closed.contains(&key.instance) {
                    closed.push(key.instance);
                }
            }
        }
        closed
    }

    /// Whether route `key` forwards.
    #[cfg(test)]
    pub(crate) fn active(&self, key: impl Into<Key>) -> bool {
        self.state()
            .open
            .get(&key.into())
            .is_some_and(|route| matches!(route.stage, Stage::Active { .. }))
    }

    /// Where route `key` listens, when it is open.
    pub(crate) fn at(&self, key: impl Into<Key>) -> Option<SocketAddrV4> {
        self.state().open.get(&key.into()).map(|route| route.at)
    }

    /// The Instances with an open route, each once, in id order.
    pub(crate) fn instances(&self) -> Vec<u64> {
        let mut instances: Vec<u64> = self.state().open.keys().map(|key| key.instance).collect();
        instances.sort_unstable();
        instances.dedup();
        instances
    }

    /// Opens the route of an Instance a restart recovers, once VMPal's forward answers the environment id its create
    /// recorded. The caller has already read that id inside the clone: a port file alone never publishes a guest.
    ///
    /// # Errors
    /// The forward does not answer that server, or [`Routes::open`] refuses.
    pub(crate) fn recover(
        &self,
        instance: u64,
        at: SocketAddrV4,
        environment: &str,
    ) -> Result<(), String> {
        self.check(instance, at)?;
        same_environment(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, at.port()),
            environment,
        )?;
        self.open(instance, at)
    }
}

/// Refuses `at` when a route other than `key` holds its port.
fn conflict(state: &State, key: Key, at: SocketAddrV4) -> Result<(), String> {
    match state
        .open
        .iter()
        .find(|(other, route)| **other != key && route.at.port() == at.port())
    {
        Some((holder, _)) => Err(format!(
            "conn.listen_conflict: {holder} holds port {}",
            at.port()
        )),
        None => Ok(()),
    }
}

impl Drop for Routes {
    fn drop(&mut self) {
        // The agent may stop on its async runtime, where a blocking runtime shutdown is refused. Dropping the tasks
        // closes every listener and connection.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// Whether the server at `at` answers environment `expected`.
///
/// # Errors
/// `conn.unready` when it does not answer, or `conn.environment_mismatch` when another server answers.
pub(crate) fn same_environment(at: SocketAddrV4, expected: &str) -> Result<(), String> {
    #[cfg(test)]
    let at = fake::placed(at);
    let found = orbit_agent::conn_guest::environment(at)?;
    if found.id == expected {
        Ok(())
    } else {
        Err(format!(
            "conn.environment_mismatch: {at} answers another Conn Server"
        ))
    }
}

/// A listener on exactly `at`, which no other socket holds.
///
/// It sets `SO_REUSEADDR`, as the Linux proxy device does, so the closed connections of an earlier route (`TIME_WAIT`)
/// never keep an Instance from its endpoint. On macOS that option would also let it bind beneath a wildcard listener on
/// the port, so a wildcard socket of either family refuses the route first. A socket on exactly `at` refuses the bind
/// itself.
fn bind(at: SocketAddrV4) -> Result<TcpSocket, String> {
    let refuse = |e: std::io::Error| listen_error(at, &e);
    // A test hands over the socket it has held on `at` since it chose the port, so no other socket can take the
    // endpoint first (`fake::claim`). It carries `SO_REUSEADDR` again, as a fresh socket would, so the probe passes it by.
    #[cfg(test)]
    let claimed = fake::take_claim(at);
    // An endpoint a test has the route close and bind again (`fake::rebinds`).
    #[cfg(test)]
    let rebound = fake::rebound(at);
    #[cfg(test)]
    let unclaimed_wildcard = if claimed.is_some() || rebound {
        fake::settled_wildcard
    } else {
        unclaimed_wildcard
    };
    unclaimed_wildcard(at.port())?;
    #[cfg(test)]
    if let Some(socket) = claimed {
        #[cfg(target_os = "linux")]
        socket.set_reuseaddr(false).map_err(refuse)?;
        return Ok(socket);
    }
    let socket = TcpSocket::new_v4().map_err(refuse)?;
    socket.set_reuseaddr(true).map_err(refuse)?;
    #[cfg(test)]
    let at = fake::placed(at);
    let bind = || socket.bind(at.into());
    #[cfg(test)]
    let bind = || {
        if rebound {
            fake::released(bind)
        } else {
            bind()
        }
    };
    bind().map_err(refuse)?;
    // Linux permits a second SO_REUSEADDR socket to listen while this one is only bound.
    #[cfg(all(test, target_os = "linux"))]
    socket.set_reuseaddr(false).map_err(refuse)?;
    Ok(socket)
}

/// Why `endpoint` cannot be bound: another socket holds it, or this host cannot listen there.
fn listen_error(endpoint: impl std::fmt::Display, error: &std::io::Error) -> String {
    let code = if error.kind() == std::io::ErrorKind::AddrInUse {
        "conn.listen_conflict"
    } else {
        "conn.listen_unavailable"
    };
    format!("{code}: cannot listen on {endpoint}: {error}")
}

/// Refuses a port a wildcard socket holds: a probe binds each wildcard with `SO_REUSEADDR`, which only an exact holder
/// refuses, and is dropped without listening.
fn unclaimed_wildcard(port: u16) -> Result<(), String> {
    let probes = [
        (
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
            TcpSocket::new_v4(),
        ),
        (
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)),
            TcpSocket::new_v6(),
        ),
    ];
    for (wildcard, probe) in probes {
        // A host without IPv6 has no IPv6 wildcard to hold the port.
        let Ok(probe) = probe else { continue };
        // Linux wildcards overlap the fake guest on 127.0.0.1. A different loopback address
        // still conflicts with every IPv4 wildcard listener. Keep the IPv6 probe IPv6-only.
        #[cfg(all(test, target_os = "linux"))]
        let wildcard = if wildcard.is_ipv4() {
            SocketAddr::from(([127, 0, 0, 2], port))
        } else {
            rustix::net::sockopt::set_ipv6_v6only(&probe, true).expect("IPv6-only wildcard probe");
            wildcard
        };
        match probe
            .set_reuseaddr(true)
            .and_then(|()| probe.bind(wildcard))
        {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                return Err(format!(
                    "conn.listen_conflict: a socket on {wildcard} holds port {port}"
                ));
            }
            Err(e) if wildcard.is_ipv6() => {
                tracing::debug!(%e, "no IPv6 wildcard probe");
            }
            Err(e) => {
                return Err(format!(
                    "conn.listen_unavailable: cannot check {wildcard}: {e}"
                ));
            }
        }
    }
    Ok(())
}

/// The route owns both carriers. Joining here makes close wait for every socket.
async fn serve_route(
    listener: TcpListener,
    forward: SocketAddrV4,
    stop: CancellationToken,
    track: Option<(Arc<Peers>, u64)>,
    udp: Option<udp::Relay>,
) {
    let tcp = serve(listener, forward, stop.clone(), track);
    if let Some(relay) = udp {
        tokio::join!(tcp, stop.run_until_cancelled(relay.run()));
    } else {
        tcp.await;
    }
}

/// The next connection and its peer.
async fn accept(listener: &TcpListener) -> std::io::Result<(TcpStream, SocketAddr)> {
    let (client, peer) = listener.accept().await?;
    #[cfg(test)]
    let peer = fake::named_peer(peer);
    Ok((client, peer))
}

/// Accepts connections until `stop`, then drops the listener and every connection it carries. With `track` (a Remote
/// Control route: its [`Peers`] and Instance) each connection is recorded with its peer, so [`Routes::drop_peer`] can
/// cancel it, and a peer a drop refuses is closed at once.
async fn serve(
    listener: TcpListener,
    forward: SocketAddrV4,
    stop: CancellationToken,
    track: Option<(Arc<Peers>, u64)>,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            () = stop.cancelled() => break,
            accepted = accept(&listener) => match accepted {
                Ok((client, peer)) => match &track {
                    None => {
                        connections.spawn(carry(client, forward));
                    }
                    Some((peers, instance)) => {
                        let IpAddr::V4(ip) = peer.ip() else {
                            // The route listens on IPv4 alone.
                            continue;
                        };
                        let Some(tracked) = peers.admit(*instance, ip) else {
                            tracing::info!(instance, %peer, "Remote Control connection refused after a drop");
                            drop(client);
                            continue;
                        };
                        connections.spawn(async move {
                            tokio::select! {
                                () = tracked.cancel.cancelled() => {}
                                () = carry(client, forward) => {}
                            }
                            drop(tracked);
                        });
                    }
                },
                Err(error) => {
                    // Such as a full descriptor table: wait for connections to end rather than spin.
                    tracing::warn!(%error, "Conn private route cannot accept");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    drop(listener);
    connections.shutdown().await;
}

/// Copies one connection to VMPal's forward and back until either side ends it.
async fn carry(mut client: TcpStream, forward: SocketAddrV4) {
    let mut guest =
        match tokio::time::timeout(FORWARD_CONNECT_TIMEOUT, TcpStream::connect(forward)).await {
            Ok(Ok(guest)) => guest,
            Ok(Err(error)) => {
                tracing::debug!(%forward, %error, "the Conn forward refused a routed connection");
                return;
            }
            Err(_) => {
                tracing::debug!(%forward, "the Conn forward did not accept a routed connection");
                return;
            }
        };
    // Interactive traffic (terminal keys, screen input and frames) must not wait for Nagle's coalescing on either hop.
    for stream in [&client, &guest] {
        if let Err(error) = stream.set_nodelay(true) {
            tracing::debug!(%error, "cannot set TCP_NODELAY on a routed connection");
        }
    }
    // Screen frames are large. Tokio's 8 KiB default would split each into many small writes.
    let _ =
        tokio::io::copy_bidirectional_with_sizes(&mut client, &mut guest, COPY_BUFFER, COPY_BUFFER)
            .await;
}

/// Refuses an address that is not a private unicast one: the wildcard, loopback, link-local, broadcast, multicast and
/// public addresses.
///
/// # Errors
/// `conn.listen_unsafe` naming the address.
pub(crate) fn private(listen: Ipv4Addr) -> Result<(), String> {
    if listen.is_private() {
        Ok(())
    } else {
        Err(format!(
            "conn.listen_unsafe: {listen} is not a private address"
        ))
    }
}

/// Every IPv4 address of this host with its interface's name.
#[cfg(test)]
pub(crate) fn interfaces() -> Vec<(String, Ipv4Addr)> {
    super::tunnel::host_interfaces()
        .unwrap_or_default()
        .into_iter()
        .map(|entry| (entry.name, entry.addr))
        .collect()
}

#[cfg(test)]
pub(crate) mod fake {
    //! A stand-in guest Conn Server and a stand-in private address, on this machine's real sockets.

    use std::collections::HashSet;
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};

    use super::*;

    /// Whether this host delivers connections to this test binary on none of its private addresses. macOS's Application
    /// Firewall withholds them from an unsigned binary, whatever the route does.
    fn withheld() -> bool {
        static WITHHELD: OnceLock<bool> = OnceLock::new();
        *WITHHELD.get_or_init(|| {
            std::env::var_os("ORBIT_TEST_ROUTES_ON_LOOPBACK").is_some()
                || !private_addresses().iter().any(|(_, addr)| usable(*addr))
        })
    }

    /// Whether each address [`stand_in`] chose delivers connections. The first verdict stays: a test that runs keeps its
    /// endpoints where they are, whatever the host's addresses do meanwhile.
    static VERDICTS: Mutex<Option<HashMap<Ipv4Addr, bool>>> = Mutex::new(None);

    /// Whether the endpoints on `addr` are on loopback instead. An address that delivers does not vouch for another:
    /// when a VM stops, its bridge goes, and what is left may be an address the firewall withholds.
    fn moved(addr: Ipv4Addr) -> bool {
        let verdict = VERDICTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_default()
            .get(&addr)
            .copied();
        addr.is_private() && verdict.map_or_else(withheld, |delivers| !delivers)
    }

    /// Where the endpoint `at` is on this host: the one place that says so, for the route under test, its holders and its
    /// clients alike. That is `at` itself, unless the host withholds connections on its address ([`moved`]). Then the
    /// endpoint has a loopback port of its own, which a firewall leaves alone, and the tests prove the same.
    pub(crate) fn placed(at: SocketAddrV4) -> SocketAddrV4 {
        static PLACES: Mutex<Option<HashMap<SocketAddrV4, u16>>> = Mutex::new(None);
        if at.port() == 0 || !moved(*at.ip()) {
            return at;
        }
        let mut places = PLACES.lock().unwrap_or_else(PoisonError::into_inner);
        let port = *places.get_or_insert_default().entry(at).or_insert_with(|| {
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .and_then(|free| free.local_addr())
                .expect("a free loopback port")
                .port()
        });
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)
    }

    /// The peers [`connect_from`] speaks for from loopback, by the client socket's own address.
    static NAMED_PEERS: Mutex<Option<HashMap<SocketAddr, Ipv4Addr>>> = Mutex::new(None);

    /// The peer a connection from `peer` stands for: the one [`connect_from`] named for it, else `peer` itself.
    pub(super) fn named_peer(peer: SocketAddr) -> SocketAddr {
        let named = NAMED_PEERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_default()
            .remove(&peer);
        named.map_or(peer, |ip| SocketAddrV4::new(ip, peer.port()).into())
    }

    /// `at` with a port the host picks now, when it is placed elsewhere and names none.
    fn numbered(at: SocketAddrV4) -> std::io::Result<SocketAddrV4> {
        if at.port() != 0 || !moved(*at.ip()) {
            return Ok(at);
        }
        let port = TcpListener::bind(at)?.local_addr()?.port();
        Ok(SocketAddrV4::new(*at.ip(), port))
    }

    /// Another process's listener on a private endpoint of `listen`.
    pub(crate) fn holder(listen: Ipv4Addr) -> std::io::Result<(TcpListener, SocketAddrV4)> {
        let at = numbered(SocketAddrV4::new(listen, 0))?;
        let listener = TcpListener::bind(placed(at))?;
        let port = if at.port() == 0 {
            listener.local_addr()?.port()
        } else {
            at.port()
        };
        Ok((listener, SocketAddrV4::new(listen, port)))
    }

    /// The handshake can finish before macOS delivers the connection to the listener.
    /// Require the new client's peer address, even if an earlier probe is queued.
    pub(crate) fn assert_holder_accepts(holder: &TcpListener, at: SocketAddrV4) {
        holder.set_nonblocking(true).unwrap();
        let client = connect(at).unwrap();
        if let Err(missed) = accepts_client(holder, &client, Duration::from_secs(3)) {
            // The test has failed. What comes now says whether that was this connection, this listener or this address.
            let again = connect(at)
                .map_err(|e| e.to_string())
                .and_then(|second| accepts_client(holder, &second, FREE_WAIT));
            let delivers = accepts(*placed(at).ip());
            panic!(
                "{missed}; endpoint {at} placed at {}; a second client of the holder: {again:?}; a new listener on its \
                 address gets a connection: {delivers}",
                placed(at)
            );
        }
    }

    /// A socket's address, or why it has none.
    fn named(address: std::io::Result<SocketAddr>) -> String {
        address.map_or_else(|e| e.to_string(), |address| address.to_string())
    }

    /// Waits up to `limit` until `holder` accepts `client`. Otherwise it answers what came instead: a connection that is
    /// never delivered and one that comes from another peer are different failures.
    pub(super) fn accepts_client(
        holder: &TcpListener,
        client: &TcpStream,
        limit: Duration,
    ) -> Result<(), String> {
        holder.set_nonblocking(true).unwrap();
        let expected = client.local_addr().unwrap();
        let deadline = Instant::now() + limit;
        let (mut others, mut aborted) = (Vec::new(), 0);
        loop {
            match holder.accept() {
                Ok((_, peer)) if peer == expected => return Ok(()),
                Ok((_, peer)) => others.push(peer),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionAborted => aborted += 1,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => panic!("holder accept failed: {e}"),
            }
            if Instant::now() >= deadline {
                let came = if others.is_empty() {
                    "nobody else came".to_owned()
                } else {
                    format!("it accepted {others:?} instead")
                };
                return Err(format!(
                    "holder did not accept {expected}: {came}, {aborted} aborted, client error {:?}, holder {}, client \
                     connected to {}",
                    client.take_error(),
                    named(holder.local_addr()),
                    named(client.peer_addr())
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A connection to the endpoint `at`.
    pub(crate) fn connect(at: SocketAddrV4) -> std::io::Result<TcpStream> {
        TcpStream::connect(placed(at))
    }

    /// What the server at the endpoint `at` answers for its environment.
    pub(crate) fn environment(
        at: SocketAddrV4,
    ) -> Result<orbit_agent::conn_guest::Environment, String> {
        orbit_agent::conn_guest::environment(placed(at))
    }

    /// Sockets tests bound on private endpoints, each waiting for the route that binds its address.
    static CLAIMS: Mutex<Vec<(SocketAddrV4, TcpSocket)>> = Mutex::new(Vec::new());

    /// How many loopback ports a test's setup tries before it gives up on finding one that is also free on the private
    /// address.
    pub(crate) const CLAIM_ATTEMPTS: usize = 5;

    /// Takes the socket a test claimed on exactly `at`, if one waits there, with `SO_REUSEADDR` set as the route's own
    /// bind sets it.
    pub(super) fn take_claim(at: SocketAddrV4) -> Option<TcpSocket> {
        let mut claims = CLAIMS.lock().unwrap_or_else(PoisonError::into_inner);
        let index = claims.iter().position(|(claimed, _)| *claimed == at)?;
        let socket = claims.swap_remove(index).1;
        socket
            .set_reuseaddr(true)
            .expect("SO_REUSEADDR on a claimed socket");
        Some(socket)
    }

    /// A private endpoint a test holds for the route under test. The route's next bind of [`Claim::at`] takes the socket;
    /// until then no other socket, in this process or another, can bind the endpoint. Dropping an unused claim releases it.
    pub(crate) struct Claim {
        pub(crate) at: SocketAddrV4,
    }

    impl Drop for Claim {
        fn drop(&mut self) {
            drop(take_claim(self.at));
        }
    }

    /// Binds `at` as the route binds an endpoint, and holds the socket for the route's next bind of the address. Port
    /// `0` claims a port the system picks.
    ///
    /// # Errors
    /// Another socket holds `at` (`AddrInUse`), or the socket cannot be made.
    pub(crate) fn claim(at: SocketAddrV4) -> std::io::Result<Claim> {
        let at = numbered(at)?;
        let socket = TcpSocket::new_v4()?;
        socket.set_reuseaddr(true)?;
        socket.bind(placed(at).into())?;
        // As `bind` does: Linux lets a second `SO_REUSEADDR` socket bind beside one that does not listen yet.
        #[cfg(target_os = "linux")]
        socket.set_reuseaddr(false)?;
        let at = SocketAddrV4::new(
            *at.ip(),
            if at.port() == 0 {
                socket.local_addr()?.port()
            } else {
                at.port()
            },
        );
        CLAIMS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((at, socket));
        Ok(Claim { at })
    }

    /// Starts a loopback holder with `start` and claims its port on `listen` for the route under test, once `free` has
    /// confirmed the unclaimed endpoint (it runs first: macOS drops connections to a socket that is bound and does not
    /// listen, so a claimed endpoint no longer refuses). When `free` says no, or another socket holds the port on `listen`
    /// or (on macOS) on a wildcard address, the holder is dropped and a new one started: only the test's own setup
    /// repeats, never the code under test. After [`CLAIM_ATTEMPTS`] the test fails and says which.
    pub(crate) fn claimed<T>(
        listen: Ipv4Addr,
        mut start: impl FnMut() -> T,
        port: impl Fn(&T) -> u16,
        free: impl Fn(SocketAddrV4) -> bool,
    ) -> (T, Claim) {
        let (mut answering, mut taken) = (Vec::new(), Vec::new());
        for _ in 0..CLAIM_ATTEMPTS {
            let holder = start();
            let at = SocketAddrV4::new(listen, port(&holder));
            if !free(at) {
                answering.push(at);
                continue;
            }
            match claim(at) {
                Ok(claim) => match wildcard_free(at) {
                    Ok(()) => return (holder, claim),
                    Err(e) if e.starts_with("conn.listen_conflict") => taken.push(at),
                    Err(e) => panic!("cannot check the wildcards of {at}: {e}"),
                },
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => taken.push(at),
                Err(e) => panic!("cannot claim {at}: {e}"),
            }
        }
        panic!(
            "no endpoint on {listen} was free in {CLAIM_ATTEMPTS} attempts: already answering before the route opened \
             {answering:?}, already bound {taken:?}"
        );
    }

    /// Whether the route's wildcard check passes for the claimed `at`. On macOS a concurrent wildcard listener can take
    /// the holder's port before the claim does, since BSD lets the `SO_REUSEADDR` claim bind beneath it. Linux refuses
    /// that claim itself (`AddrInUse`). There the claim also holds the port without reuse until the route takes it, so
    /// probing it now would meet the test's own socket.
    fn wildcard_free(at: SocketAddrV4) -> Result<(), String> {
        if cfg!(target_os = "macos") {
            unclaimed_wildcard(at.port())
        } else {
            Ok(())
        }
    }

    /// Whether `at` refuses a connection now. A test that has not claimed `at` yet asks it once: nothing of its own was
    /// closed there, so [`refused`]'s wait for a released descriptor does not apply, and anything else (an answer, or a
    /// connection macOS drops for a bound socket) is another holder. It takes at most [`FREE_WAIT`].
    pub(crate) fn refuses_now(at: SocketAddrV4) -> bool {
        refuses(placed(at).into())
    }

    fn refuses(at: std::net::SocketAddr) -> bool {
        matches!(
            TcpStream::connect_timeout(&at, FREE_WAIT),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused
        )
    }

    /// How long [`refuses_now`] waits for a connection that is neither refused nor established.
    const FREE_WAIT: Duration = Duration::from_millis(500);

    /// A fake guest on a loopback port that the test also holds on `listen` for the route under test.
    pub(crate) fn claimed_guest(
        listen: Ipv4Addr,
        environment: &str,
        tokens: &[&str],
    ) -> (FakeGuest, Claim) {
        claimed(
            listen,
            || FakeGuest::start(environment, tokens),
            |guest| guest.forward.port(),
            |_| true,
        )
    }

    /// Starts a fake guest, claims its port on `listen`, and opens `key` on `routes`. On macOS, a
    /// concurrent ephemeral wildcard bind (`0.0.0.0:0` or `[::]:0`) in another test or process can
    /// still claim the port in the narrow window between `claimed_guest` and `routes.open`; retrying
    /// setup on `conn.listen_conflict` avoids that race without weakening `unclaimed_wildcard`.
    pub(crate) fn open_claimed_guest(
        routes: &Routes,
        listen: Ipv4Addr,
        key: impl Into<Key>,
        environment: &str,
        tokens: &[&str],
    ) -> (FakeGuest, SocketAddrV4) {
        let key = key.into();
        let mut conflicts = Vec::new();
        for _ in 0..CLAIM_ATTEMPTS {
            let (guest, claim) = claimed_guest(listen, environment, tokens);
            let at = claim.at;
            match routes.open(key, at) {
                Ok(()) => return (guest, at),
                Err(e) if e.starts_with("conn.listen_conflict") => conflicts.push((at, e)),
                Err(e) => panic!("failed to open route for {key:?} on {at}: {e}"),
            }
        }
        panic!("route open conflicted in {CLAIM_ATTEMPTS} attempts: {conflicts:?}");
    }

    /// Runs a test's `attempt` again, from its own setup, while one of its own sockets cannot get its address: another
    /// socket took a port the test had to leave unbound (`AddrInUse`), or the host has no such address or no free port
    /// now (`AddrNotAvailable`), as when a VM bridge goes away on a Mac that runs VMs. So `attempt` picks its
    /// [`stand_in`] itself. Any other error, and every failed assertion, ends the test.
    pub(crate) fn retry_taken_port(mut attempt: impl FnMut() -> std::io::Result<()>) {
        for _ in 0..CLAIM_ATTEMPTS {
            match attempt() {
                Ok(()) => return,
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                    eprintln!(
                        "another socket took a port the test chose ({e}); its setup starts again"
                    );
                }
                Err(e) if e.kind() == std::io::ErrorKind::AddrNotAvailable => {
                    eprintln!("the host lost an address or port ({e}); the setup starts again");
                    std::thread::sleep(Duration::from_millis(250));
                }
                Err(e) => panic!("{e}"),
            }
        }
        panic!("the test's sockets got no address in {CLAIM_ATTEMPTS} attempts");
    }

    /// A port nothing holds on loopback or on `listen` now, for a test that must leave it unbound for a while.
    pub(crate) fn unbound_port(listen: Ipv4Addr) -> u16 {
        for _ in 0..CLAIM_ATTEMPTS {
            let held = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind loopback");
            let port = held.local_addr().expect("address").port();
            if TcpListener::bind((listen, port)).is_ok() {
                return port;
            }
        }
        panic!("no loopback port was also free on {listen} in {CLAIM_ATTEMPTS} attempts");
    }

    /// A private, non-loopback IPv4 address of this host that stands in for the Orbit tunnel address, with its
    /// interface. Loopback cannot stand in: VMPal's forward holds `127.0.0.1` on the same port.
    ///
    /// The first [`usable`] private address is taken, whatever order the host lists its interfaces in. When there is
    /// none, any will do: [`placed`] keeps the tests' sockets off it.
    pub(crate) fn stand_in() -> Option<(String, Ipv4Addr)> {
        let found = chosen(&private_addresses(), |addr| !withheld() && usable(addr));
        if found.is_none() {
            eprintln!(
                "no private IPv4 address on this host: the route proof needs one and is skipped"
            );
        }
        found
    }

    /// [`stand_in`] among this host's `private` addresses, of which `usable` says what each delivers now. When none does,
    /// one that never did is taken before one that running tests use as it is.
    pub(super) fn chosen(
        private: &[(String, Ipv4Addr)],
        usable: impl Fn(Ipv4Addr) -> bool,
    ) -> Option<(String, Ipv4Addr)> {
        let usable = private.iter().find(|(_, addr)| usable(*addr));
        let mut verdicts = VERDICTS.lock().unwrap_or_else(PoisonError::into_inner);
        let verdicts = verdicts.get_or_insert_default();
        let found = usable
            .or_else(|| {
                let unproven = |addr| verdicts.get(addr) != Some(&true);
                private.iter().find(|(_, addr)| unproven(addr))
            })
            .or(private.first())?;
        verdicts.entry(found.1).or_insert(usable.is_some());
        Some(found.clone())
    }

    fn private_addresses() -> Vec<(String, Ipv4Addr)> {
        interfaces()
            .into_iter()
            .filter(|(_, addr)| addr.is_private())
            .collect()
    }

    /// Whether the tests can prove a route on `addr` itself: it delivers a connection from each source address they
    /// connect from, loopback and `addr`, and refuses a closed port. A host's own WireGuard tunnel address may drop a
    /// connection to a closed port.
    fn usable(addr: Ipv4Addr) -> bool {
        refuses_a_closed_port(addr)
            && accepts_from(Ipv4Addr::LOCALHOST, addr)
            && accepts_from(addr, addr)
    }

    /// Whether a listener of this process on `addr` gets a connection made to it.
    pub(crate) fn accepts(addr: Ipv4Addr) -> bool {
        accepts_from(Ipv4Addr::UNSPECIFIED, addr)
    }

    /// Whether a listener of this process on `addr` gets a connection made to it from `from`. A firewall can complete the
    /// handshake and still withhold the connection from the listener, so only the accept counts.
    fn accepts_from(from: Ipv4Addr, addr: Ipv4Addr) -> bool {
        let accepted = || -> std::io::Result<bool> {
            let listener = TcpListener::bind((addr, 0))?;
            listener.set_nonblocking(true)?;
            let _client = connect_bound(from, listener.local_addr()?, Some(FREE_WAIT), |_| ())?;
            let deadline = Instant::now() + FREE_WAIT;
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok(_) => return Ok(true),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(false)
        };
        accepted().unwrap_or(false)
    }

    /// Whether `addr` refuses a connection to a port that was just bound there and released.
    fn refuses_a_closed_port(addr: Ipv4Addr) -> bool {
        TcpListener::bind((addr, 0))
            .and_then(|probe| probe.local_addr())
            .is_ok_and(refuses)
    }

    /// Routes that admit only `listen`.
    pub(crate) fn routes_for(listen: Ipv4Addr) -> Routes {
        Routes::new(Box::new(move |addr| {
            if addr == listen {
                Ok(())
            } else {
                Err(format!("conn.listen_unsafe: {addr} is not the stand-in"))
            }
        }))
    }

    #[derive(Default)]
    struct Sessions {
        tokens: HashSet<String>,
        /// Open streams by token, so a revoke closes them.
        streams: Vec<(String, TcpStream)>,
    }

    /// A Conn Server behind VMPal's loopback forward. It answers its environment document without a session; every
    /// other request needs `Authorization: Bearer <token>` of a live session. `GET /stream` echoes bytes until the
    /// session is revoked; `POST /api/auth/clients/revoke` with `{"sessionId": "<token>"}` revokes as the real server's
    /// HTTP API does: new requests are refused and open sockets close.
    pub(crate) struct FakeGuest {
        pub(crate) forward: SocketAddrV4,
        sessions: Arc<Mutex<Sessions>>,
        stopped: Arc<AtomicBool>,
        accepting: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeGuest {
        pub(crate) fn start(environment: &str, tokens: &[&str]) -> Self {
            Self::start_on(Ipv4Addr::LOCALHOST, 0, environment, tokens)
        }

        pub(crate) fn start_on(
            addr: Ipv4Addr,
            port: u16,
            environment: &str,
            tokens: &[&str],
        ) -> Self {
            Self::try_start_on(addr, port, environment, tokens).expect("bind the fake guest")
        }

        /// As [`FakeGuest::start_on`], for a test that chose `port` earlier and must start again when another socket
        /// took it meanwhile.
        pub(crate) fn try_start_on(
            addr: Ipv4Addr,
            port: u16,
            environment: &str,
            tokens: &[&str],
        ) -> std::io::Result<Self> {
            let listener = bind_released(SocketAddrV4::new(addr, port))?;
            let std::net::SocketAddr::V4(forward) = listener.local_addr().expect("address") else {
                unreachable!()
            };
            let sessions = Arc::new(Mutex::new(Sessions {
                tokens: tokens.iter().map(|t| (*t).to_owned()).collect(),
                streams: Vec::new(),
            }));
            let environment = environment.to_owned();
            let shared = Arc::clone(&sessions);
            let stopped = Arc::new(AtomicBool::new(false));
            let stop = Arc::clone(&stopped);
            let accepting = std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    let Ok(stream) = stream else { return };
                    let shared = Arc::clone(&shared);
                    let environment = environment.clone();
                    std::thread::spawn(move || answer(stream, &environment, &shared));
                }
            });
            Ok(Self {
                forward,
                sessions,
                stopped,
                accepting: Some(accepting),
            })
        }

        /// Stops accepting: the forward refuses new connections once this returns.
        pub(crate) fn stop(&mut self) {
            if let Some(accepting) = self.accepting.take() {
                self.stopped.store(true, Ordering::SeqCst);
                // Wake the accept loop, which then drops the listener.
                let _ = TcpStream::connect(self.forward);
                let _ = accepting.join();
            }
        }

        pub(crate) fn live(&self, token: &str) -> bool {
            self.sessions.lock().unwrap().tokens.contains(token)
        }
    }

    impl Drop for FakeGuest {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn answer(mut stream: TcpStream, environment: &str, sessions: &Mutex<Sessions>) {
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut head = Vec::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if line == "\r\n" {
                break;
            }
            head.push(line.trim_end().to_owned());
        }
        let Some(request) = head.first() else { return };
        let mut parts = request.split_whitespace();
        let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        let header = |name: &str| {
            head.iter().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.trim()
                    .eq_ignore_ascii_case(name)
                    .then(|| value.trim().to_owned())
            })
        };
        let reply = |stream: &mut TcpStream, status: &str, body: &str| {
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        };
        if method == "GET" && path == orbit_agent::conn_guest::ENVIRONMENT_PATH {
            reply(
                &mut stream,
                "200 OK",
                &format!(r#"{{"environmentId":"{environment}","version":"test"}}"#),
            );
            return;
        }
        let token = header("authorization")
            .and_then(|value| value.strip_prefix("Bearer ").map(str::to_owned));
        let authorized = token
            .as_ref()
            .is_some_and(|t| sessions.lock().unwrap().tokens.contains(t));
        let Some(token) = token.filter(|_| authorized) else {
            reply(
                &mut stream,
                "401 Unauthorized",
                r#"{"error":"unauthorized"}"#,
            );
            return;
        };
        match (method, path) {
            ("GET", "/stream") => {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
                sessions
                    .lock()
                    .unwrap()
                    .streams
                    .push((token, stream.try_clone().expect("clone")));
                let mut buffer = [0_u8; 4096];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            if stream.write_all(&buffer[..n]).is_err() {
                                return;
                            }
                        }
                    }
                }
            }
            ("POST", "/api/auth/clients/revoke") => {
                let length: usize = header("content-length")
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                let doc: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let target = doc["sessionId"].as_str().unwrap_or_default().to_owned();
                let revoked = {
                    let mut sessions = sessions.lock().unwrap();
                    let revoked = sessions.tokens.remove(&target);
                    sessions.streams.retain(|(t, open)| {
                        if *t == target {
                            let _ = open.shutdown(Shutdown::Both);
                            false
                        } else {
                            true
                        }
                    });
                    revoked
                };
                reply(
                    &mut stream,
                    "200 OK",
                    &format!(r#"{{"revoked":{revoked}}}"#),
                );
            }
            _ => reply(&mut stream, "200 OK", r#"{"ok":true}"#),
        }
    }

    /// One HTTP/1.0 request through `at` with `bearer`; answers the status.
    pub(crate) fn status(at: SocketAddrV4, path: &str, bearer: Option<&str>) -> u16 {
        orbit_agent::conn_guest::http(placed(at), "GET", path, bearer, None)
            .expect("the request is answered")
            .0
    }

    /// Opens an echo stream through `at` with `bearer`; answers the socket after the response head.
    pub(crate) fn open_stream(at: SocketAddrV4, bearer: &str) -> TcpStream {
        stream_on(connect(at).expect("connect"), at, bearer)
    }

    /// A connection to `at` from source address `from`, so the route sees `from` as its peer.
    ///
    /// macOS routes no other address of the host to loopback. So where the host has `at` [`placed`] on loopback, the
    /// connection comes from there too, and [`named_peer`] gives the route the peer it stands for.
    ///
    /// # Errors
    /// The host cannot bind `from` or connect it; [`retry_taken_port`] says when the test starts again.
    pub(crate) fn connect_from(from: Ipv4Addr, at: SocketAddrV4) -> std::io::Result<TcpStream> {
        let to = placed(at);
        if to == at || from.is_loopback() {
            return connect_bound(from, to.into(), None, |_| ());
        }
        // The host must still have the address, as when the connection came from it.
        TcpListener::bind((from, 0)).map_err(|e| failed("bind", from, at.into(), e))?;
        connect_bound(Ipv4Addr::LOCALHOST, to.into(), None, |client| {
            NAMED_PEERS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert_default()
                .insert(client, from);
        })
    }

    fn failed(call: &str, from: Ipv4Addr, to: SocketAddr, e: std::io::Error) -> std::io::Error {
        std::io::Error::new(e.kind(), format!("{call} from {from} to {to}: {e}"))
    }

    /// Connects from `from` to `to`, within `limit`. `bound` gets the socket's own address before it connects.
    fn connect_bound(
        from: Ipv4Addr,
        to: SocketAddr,
        limit: Option<Duration>,
        bound: impl FnOnce(SocketAddr),
    ) -> std::io::Result<TcpStream> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let stream = runtime.block_on(async {
            let socket = TcpSocket::new_v4()?;
            socket
                .bind(SocketAddrV4::new(from, 0).into())
                .map_err(|e| failed("bind", from, to, e))?;
            bound(socket.local_addr()?);
            let connecting = socket.connect(to);
            let stream = match limit {
                Some(limit) => tokio::time::timeout(limit, connecting).await?,
                None => connecting.await,
            };
            stream
                .map_err(|e| failed("connect", from, to, e))?
                .into_std()
        })?;
        stream.set_nonblocking(false)?;
        Ok(stream)
    }

    /// As [`open_stream`], from peer address `from`.
    pub(crate) fn open_stream_from(
        from: Ipv4Addr,
        at: SocketAddrV4,
        bearer: &str,
    ) -> std::io::Result<TcpStream> {
        Ok(stream_on(connect_from(from, at)?, at, bearer))
    }

    /// Whether the route closes a connection from `from` to `at` without forwarding it: the request is never answered.
    pub(crate) fn refused_from(
        from: Ipv4Addr,
        at: SocketAddrV4,
        bearer: &str,
    ) -> std::io::Result<bool> {
        let mut stream = connect_from(from, at)?;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        // A write can meet the route's close already.
        let _ = write!(
            stream,
            "GET /stream HTTP/1.1\r\nHost: {at}\r\nAuthorization: Bearer {bearer}\r\n\r\n"
        );
        Ok(ended(&mut stream))
    }

    /// Routes that admit only `listen` and read refusal deadlines from `clock`.
    pub(crate) fn routes_with_clock(listen: Ipv4Addr, clock: Arc<Mutex<Instant>>) -> Routes {
        let admit = move |addr| {
            if addr == listen {
                Ok(())
            } else {
                Err(format!("conn.listen_unsafe: {addr} is not the stand-in"))
            }
        };
        Routes::with_clock(
            Box::new(FnAdmitter(Box::new(admit))),
            Box::new(move || *clock.lock().unwrap_or_else(PoisonError::into_inner)),
        )
    }

    fn stream_on(mut stream: TcpStream, at: SocketAddrV4, bearer: &str) -> TcpStream {
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        write!(
            stream,
            "GET /stream HTTP/1.1\r\nHost: {at}\r\nAuthorization: Bearer {bearer}\r\n\r\n"
        )
        .unwrap();
        let mut head = [0_u8; 19];
        stream.read_exact(&mut head).unwrap();
        assert_eq!(&head, b"HTTP/1.1 200 OK\r\n\r\n");
        stream
    }

    /// Sends `bytes` and reads them back.
    pub(crate) fn echo(stream: &mut TcpStream, bytes: &[u8]) -> Vec<u8> {
        stream.write_all(bytes).unwrap();
        let mut back = vec![0; bytes.len()];
        stream.read_exact(&mut back).unwrap();
        back
    }

    /// Whether the peer ended `stream`: a read answers end of file or a reset before the timeout.
    pub(crate) fn ended(stream: &mut TcpStream) -> bool {
        let mut byte = [0_u8; 1];
        match stream.read(&mut byte) {
            Ok(n) => n == 0,
            Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset,
        }
    }

    /// Bounded wait for a just-closed socket's address to become free again when a concurrent
    /// `fork()` child in another test thread (such as `scaleset` `pre_exec` or isolation probes)
    /// transiently duplicates the descriptor before calling `execve()` or `_exit()`.
    const SOCKET_RELEASE_WAIT: Duration = Duration::from_secs(10);
    const SOCKET_RELEASE_POLL: Duration = Duration::from_millis(10);

    /// The route's wildcard check for a port the test claimed. [`claimed`] probed the same wildcards just before, and a
    /// child that another test thread starts meanwhile inherits that closed probe until its `execve()`. The check would
    /// take it for another holder, so it runs again until the probe is gone. A holder that stays is still refused.
    pub(super) fn settled_wildcard(port: u16) -> Result<(), String> {
        let deadline = std::time::Instant::now() + SOCKET_RELEASE_WAIT;
        loop {
            match unclaimed_wildcard(port) {
                Err(e)
                    if e.starts_with("conn.listen_conflict")
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(SOCKET_RELEASE_POLL);
                }
                checked => return checked,
            }
        }
    }

    /// Binds `at` after the route or fake guest that held it has been closed, polling briefly on
    /// `AddrInUse` while any concurrent `fork()` child finishes `execve()` or `_exit()`.
    pub(crate) fn bind_released(at: SocketAddrV4) -> std::io::Result<TcpListener> {
        released(|| TcpListener::bind(placed(at)))
    }

    /// Claims `at` for the route's next bind, after the route that held it has been closed: as [`bind_released`], it waits
    /// for a concurrent `fork()` child to let go of the closed socket.
    pub(crate) fn claim_released(at: SocketAddrV4) -> Claim {
        released(|| claim(at)).unwrap_or_else(|e| panic!("{at} is not released: {e}"))
    }

    /// Endpoints a test has the route under test close and bind again at once ([`rebinds`]).
    static REBOUND: Mutex<Vec<SocketAddrV4>> = Mutex::new(Vec::new());

    /// While it lives, the route's own bind of the endpoint `at` waits for a concurrent `fork()` child to let go of the
    /// socket the route closed there just before. It waits on `AddrInUse` alone and for [`SOCKET_RELEASE_WAIT`] at most:
    /// every other refusal, and every step before the bind, fails as it would in the agent.
    pub(crate) fn rebinds(at: SocketAddrV4) -> Rebinds {
        REBOUND
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(at);
        Rebinds(at)
    }

    pub(crate) struct Rebinds(SocketAddrV4);

    impl Drop for Rebinds {
        fn drop(&mut self) {
            REBOUND
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|at| *at != self.0);
        }
    }

    pub(super) fn rebound(at: SocketAddrV4) -> bool {
        REBOUND
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&at)
    }

    pub(super) fn released<T>(bind: impl Fn() -> std::io::Result<T>) -> std::io::Result<T> {
        let deadline = std::time::Instant::now() + SOCKET_RELEASE_WAIT;
        loop {
            match bind() {
                Ok(socket) => return Ok(socket),
                Err(err)
                    if err.kind() == std::io::ErrorKind::AddrInUse
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(SOCKET_RELEASE_POLL);
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Whether no connection to `at` is established: refused, or, as macOS does for a bound socket that does not listen,
    /// dropped until the timeout.
    pub(crate) fn unreachable(at: SocketAddrV4) -> bool {
        TcpStream::connect_timeout(&placed(at).into(), Duration::from_secs(1)).is_err()
    }

    /// Whether nothing listens on `at`, polling briefly while any concurrent `fork()` child in
    /// another test thread releases a transiently duplicated descriptor after close.
    pub(crate) fn refused(at: SocketAddrV4) -> bool {
        let deadline = std::time::Instant::now() + SOCKET_RELEASE_WAIT;
        loop {
            let now = std::time::Instant::now();
            let timeout = deadline
                .saturating_duration_since(now)
                .clamp(Duration::from_millis(1), Duration::from_millis(200));
            match TcpStream::connect_timeout(&placed(at).into(), timeout) {
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => return true,
                _ if std::time::Instant::now() < deadline => {
                    std::thread::sleep(SOCKET_RELEASE_POLL);
                }
                _ => return false,
            }
        }
    }

    /// Whether a just-closed listener on `at` is gone on any address, including a tunnel address that drops a
    /// connection to a closed port instead of refusing it: the endpoint binds again once any concurrent `fork()` child
    /// has released it, and establishes no connection. The endpoint stays held meanwhile by a socket that never listens,
    /// so neither another test's listener nor a copy of this probe in a `fork()` child can answer in the route's place.
    ///
    /// # Errors
    /// Says whether the endpoint is still bound or still answers.
    pub(crate) fn closed_endpoint(at: SocketAddrV4) -> Result<(), String> {
        let _held = released(|| claim(at)).map_err(|e| format!("{at} is still bound: {e}"))?;
        if unreachable(at) {
            Ok(())
        } else {
            Err(format!("{at} still establishes connections"))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener as StdListener;

    use super::fake::*;
    use super::*;

    const TOKEN: &str = "token-held";

    use super::super::{Links, Ownership};
    use std::net::UdpSocket;

    const VM: Ipv4Addr = Ipv4Addr::new(192, 168, 64, 9);
    const OTHER_VM: Ipv4Addr = Ipv4Addr::new(192, 168, 64, 10);
    const LOCAL: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
    const LIMIT: Duration = Duration::from_secs(10);
    const RC_IDLE: Duration = Duration::from_secs(60);
    const RC_MAX_FLOWS: usize = 32;

    fn datagrams() -> UdpSocket {
        let socket = UdpSocket::bind(LOCAL).unwrap();
        socket.set_read_timeout(Some(LIMIT)).unwrap();
        socket
    }

    /// Reserve the same loopback endpoint for UDP and the route's TCP listener.
    fn claimed_datagrams() -> (UdpSocket, Claim) {
        claimed(
            Ipv4Addr::LOCALHOST,
            datagrams,
            |s| s.local_addr().unwrap().port(),
            |_| true,
        )
    }

    /// How the route refuses a port that a wildcard socket holds. No socket of a route or of these tests is one, unlike
    /// the holder of the exact endpoint, which `cannot listen on` names.
    const WILDCARD_TAKEN: &str = "conn.listen_conflict: a socket on ";

    /// Runs `attempt` on a port reserved as [`claimed_datagrams`] does. On macOS any other process can still take that
    /// port on a wildcard address before the route binds it, as an ephemeral `0.0.0.0:0` listener does. That says nothing
    /// of the route, so `attempt` starts over on another port. Every other error and assertion fails the test at once.
    fn on_claimed_port<T>(mut attempt: impl FnMut(UdpSocket, Claim) -> Result<T, String>) -> T {
        let mut taken = Vec::new();
        for _ in 0..CLAIM_ATTEMPTS {
            let (socket, claim) = claimed_datagrams();
            match attempt(socket, claim) {
                Err(e) if e.starts_with(WILDCARD_TAKEN) => taken.push(e),
                done => return done.unwrap(),
            }
        }
        panic!("another socket took the port in {CLAIM_ATTEMPTS} attempts: {taken:?}");
    }

    fn receive(socket: &UdpSocket, expected: &[u8]) -> SocketAddr {
        let mut bytes = [0; 128];
        let (len, from) = socket.recv_from(&mut bytes).unwrap();
        assert_eq!(&bytes[..len], expected);
        from
    }

    fn empty(socket: &UdpSocket) {
        socket.set_nonblocking(true).unwrap();
        assert_eq!(
            socket.recv(&mut [0]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        socket.set_nonblocking(false).unwrap();
    }

    /// Keep real peer admission, address verification and route lifecycle. Only
    /// the endpoints after verification are redirected to ephemeral loopback ports.
    struct UdpTest {
        routes: Routes,
        links: Arc<Links>,
        guest: UdpSocket,
        clock: Arc<Mutex<Instant>>,
        progress: std::sync::mpsc::Receiver<udp::Progress>,
    }

    impl UdpTest {
        fn new() -> Self {
            Self::with_address(|id| match id {
                7 => Ownership::Running(VM.into()),
                8 => Ownership::Running(OTHER_VM.into()),
                _ => Ownership::Absent,
            })
        }

        fn with_address(address: impl Fn(u64) -> Ownership + Send + Sync + 'static) -> Self {
            let links = Arc::new(Links::unused());
            let guest = datagrams();
            let clock = Arc::new(Mutex::new(Instant::now()));
            let mut routes = routes_with_clock(Ipv4Addr::LOCALHOST, Arc::clone(&clock))
                .with_udp(Arc::clone(&links), address);
            let config = routes.udp.as_mut().unwrap();
            let (tx, progress) = std::sync::mpsc::channel();
            config.progress = Some(tx);
            // Linux routes all of 127/8. A distinct bridge detects an accidental wildcard bind.
            config.bridge = if cfg!(target_os = "linux") {
                Ipv4Addr::new(127, 0, 0, 2)
            } else {
                Ipv4Addr::LOCALHOST
            };
            let SocketAddr::V4(at) = guest.local_addr().unwrap() else {
                unreachable!()
            };
            config.guest = Some(at);
            Self {
                routes,
                links,
                guest,
                clock,
                progress,
            }
        }

        /// The next matching progress of the Instance's Remote Control relay.
        fn wait(&self, instance: u64, done: impl Fn(&udp::Progress) -> bool) -> udp::Progress {
            self.wait_for(Key::remote_control(instance), done)
        }

        fn wait_for(&self, key: Key, done: impl Fn(&udp::Progress) -> bool) -> udp::Progress {
            let deadline = Instant::now() + LIMIT;
            loop {
                let p = self
                    .progress
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
                if p.key == key && done(&p) {
                    return p;
                }
            }
        }

        fn hold(&self, instance: u64) -> SocketAddrV4 {
            self.hold_key(Key::remote_control(instance))
        }

        fn hold_key(&self, key: Key) -> SocketAddrV4 {
            on_claimed_port(|probe, claim| {
                drop(probe);
                self.routes.hold(key, claim.at).map(|()| claim.at)
            })
        }

        fn open(&self, instance: u64, ip: Ipv4Addr) -> SocketAddrV4 {
            self.links.report(instance, Some(ip), true);
            self.activated(Key::remote_control(instance), ip, 3780)
        }

        /// Opens the Conn route of a guest whose Remote Control is not ready.
        fn open_conn(&self, instance: u64, ip: Ipv4Addr) -> SocketAddrV4 {
            self.links.report(instance, Some(ip), false);
            self.activated(instance.into(), ip, 3773)
        }

        fn activated(&self, key: Key, ip: Ipv4Addr, port: u16) -> SocketAddrV4 {
            let at = self.hold_key(key);
            self.routes.activate(key).unwrap();
            let p = self.wait_for(key, |p| p.checks == 1);
            assert_eq!(p.target, Some(SocketAddrV4::new(ip, port)));
            at
        }

        fn request(&self, viewer: &UdpSocket, at: SocketAddrV4, data: &[u8]) -> SocketAddr {
            viewer.send_to(data, at).unwrap();
            let upstream = receive(&self.guest, data);
            assert_eq!(upstream.ip(), self.routes.udp.as_ref().unwrap().bridge);
            upstream
        }
    }

    // The relay closes and immediately rebinds its UDP port even during activation.
    // A concurrent fork (for example a scaleset isolation probe) can inherit the
    // descriptor until exec or exit. Run each case alone so the release checks
    // still require an immediate bind, with no grace period or retries.
    fn isolated_udp_test(check: fn()) {
        isolated_test(&[], check);
    }

    /// Runs `check` as the calling test in a process of its own, with `settings` as its environment.
    fn isolated_test(settings: &[(&str, &str)], check: fn()) {
        const CHILD: &str = "ORBIT_TEST_UDP_RELAY_CHILD";
        let thread = std::thread::current();
        let name = thread.name().expect("libtest test name");
        if std::env::var(CHILD).as_deref() == Ok(name) {
            check();
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .env_clear()
            .envs(settings.iter().copied())
            .env(CHILD, name)
            .args(["--exact", name])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("test result: ok. 1 passed;"),
            "{name} exited with {}\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn udp_relay_held_queue_is_discarded_and_two_viewers_get_their_own_replies() {
        isolated_udp_test(check_held_queue);
    }

    fn check_held_queue() {
        let test = UdpTest::new();
        let (a, b) = (datagrams(), datagrams());
        test.links.report(7, Some(VM), true);
        let at = test.hold(7);
        assert!(UdpSocket::bind(at).is_err());
        a.send_to(b"before", at).unwrap();
        test.routes
            .wait_held_udp_queued(Key::remote_control(7), b"before", LIMIT);
        empty(&test.guest);
        test.routes.activate(Key::remote_control(7)).unwrap();
        let ready = test.wait(7, |p| p.target.is_some());
        assert_eq!(ready.packets, 0, "activation must discard the held queue");
        let first = test.request(&a, at, b"a");
        let second = test.request(&b, at, b"b");
        assert_ne!(first, second);
        assert_eq!(first, test.request(&a, at, b"again"));
        test.guest.send_to(b"second", second).unwrap();
        test.guest.send_to(b"first", first).unwrap();
        assert_eq!(receive(&a, b"first"), at.into());
        assert_eq!(receive(&b, b"second"), at.into());
        test.routes.close(7);
    }

    #[test]
    fn udp_relay_scoped_and_global_drop_end_both_carriers_and_refuse_until_expiry() {
        isolated_udp_test(check_drop_peer);
    }

    fn check_drop_peer() {
        let mut test = UdpTest::new();
        let tcp = FakeGuest::start("env", &[TOKEN]);
        test.routes.test_forward = Some(tcp.forward);
        let a = test.open(7, VM);
        let b = test.open(8, OTHER_VM);
        let viewer = datagrams();
        let mut stream = open_stream(a, TOKEN);
        let first = test.request(&viewer, a, b"7");
        let second = test.request(&viewer, b, b"8");
        assert_eq!(test.routes.drop_peer(Some(7), PEER_A), 2);
        test.guest.send_to(b"late", first).unwrap();
        assert!(ended(&mut stream));
        assert_eq!(test.request(&viewer, b, b"still open"), second);
        *test.clock.lock().unwrap() += Duration::from_secs(69);
        viewer.send_to(b"refused", a).unwrap();
        test.wait(7, |p| p.packets == 2 && p.flows == 0);
        empty(&test.guest);
        empty(&viewer);
        *test.clock.lock().unwrap() += Duration::from_secs(1);
        test.request(&viewer, a, b"allowed");
        assert_eq!(test.routes.drop_peer(None, PEER_A), 2);
        *test.clock.lock().unwrap() += Duration::from_secs(69);
        for (instance, at, packets) in [(7, a, 4), (8, b, 3)] {
            datagrams().send_to(b"global", at).unwrap();
            test.wait(instance, |p| p.packets == packets && p.flows == 0);
        }
        empty(&test.guest);
        *test.clock.lock().unwrap() += Duration::from_secs(1);
        test.request(&viewer, a, b"again 7");
        test.request(&viewer, b, b"again 8");
        test.routes.close(7);
        test.routes.close(8);
    }

    #[test]
    fn udp_relay_replacement_and_teardown_release_every_socket() {
        isolated_udp_test(check_replacement_and_teardown);
    }

    fn check_replacement_and_teardown() {
        // The route refuses to open again beneath a wildcard listener, and lets go of its sockets.
        #[cfg(target_os = "macos")]
        {
            let foreign = |at: SocketAddrV4| StdListener::bind((Ipv4Addr::UNSPECIFIED, at.port()));
            let (at, _) = replacement_and_teardown(|at| foreign(at).ok()).expect_err("refused");
            UdpSocket::bind(at).expect("private UDP endpoint released");
        }
        // Any other process can take the port on a wildcard address while the route is open, as an
        // ephemeral `0.0.0.0:0` does on macOS. That says nothing of the route's own sockets, so the
        // case starts over on another port.
        let mut taken = Vec::new();
        for _ in 0..CLAIM_ATTEMPTS {
            match replacement_and_teardown(|_| None) {
                Ok(()) => return,
                Err(conflict) => taken.push(conflict),
            }
        }
        panic!("another socket took the port in {CLAIM_ATTEMPTS} attempts: {taken:?}");
    }

    /// Opens a route again on its own endpoint, with what `meanwhile` holds, and closes it.
    ///
    /// # Errors
    /// The endpoint, when a wildcard socket holds its port by then. No socket of the route is one, so
    /// everything the route itself failed to release still fails the test at once.
    fn replacement_and_teardown(
        meanwhile: impl FnOnce(SocketAddrV4) -> Option<StdListener>,
    ) -> Result<(), (SocketAddrV4, String)> {
        let test = UdpTest::new();
        let key = Key::remote_control(7);
        let at = test.open(7, VM);
        let generation = test.routes.state().open[&key].generation;
        let viewer = datagrams();
        let old = test.request(&viewer, at, b"old");
        let _foreign = meanwhile(at);
        match test.routes.open(key, at) {
            Err(e) if e.starts_with(WILDCARD_TAKEN) => return Err((at, e)),
            opened => opened.unwrap(),
        }
        let _released = UdpSocket::bind(old).expect("old upstream closed");
        assert!(!test.routes.close_if_generation(key, generation));
        test.wait(7, |p| p.target.is_some() && p.packets == 0);
        let new = test.request(&viewer, at, b"new");
        test.routes.close(7);
        assert!(test.routes.peers.lock().live.is_empty());
        UdpSocket::bind(new).expect("replacement upstream closed");
        UdpSocket::bind(at).expect("private UDP endpoint released");
        Ok(())
    }

    #[test]
    fn udp_relay_requires_current_running_clone_ownership_and_stops_on_address_change() {
        isolated_udp_test(check_guest_ownership);
    }

    fn check_guest_ownership() {
        for ip in [
            Ipv4Addr::LOCALHOST,
            super::super::BRIDGE,
            Ipv4Addr::new(192, 168, 64, 0),
            Ipv4Addr::new(192, 168, 64, 255),
            Ipv4Addr::new(192, 168, 65, 2),
        ] {
            assert!(!udp::shared_guest(ip), "{ip}");
        }
        let test = UdpTest::new();
        let viewer = datagrams();
        let at = test.hold(7);
        test.routes.activate(Key::remote_control(7)).unwrap();
        viewer.send_to(b"no link", at).unwrap();
        test.wait(7, |p| p.packets == 1 && p.flows == 0);
        test.links.report(7, Some(OTHER_VM), true);
        assert!(test.wait(7, |p| p.checks == 1).target.is_none());
        viewer.send_to(b"wrong VM", at).unwrap();
        test.wait(7, |p| p.packets == 2 && p.flows == 0);
        test.links.report(7, Some(VM), true);
        test.wait(7, |p| p.target.is_some());
        let upstream = test.request(&viewer, at, b"owned");
        test.links.report(7, Some(OTHER_VM), true);
        let changed = test.wait(7, |p| p.checks == 3);
        assert_eq!(changed.flows, 0);
        assert!(changed.target.is_none());
        UdpSocket::bind(upstream).expect("address change closes upstream");
        viewer.send_to(b"stale", at).unwrap();
        test.wait(7, |p| p.packets == 4 && p.flows == 0);
        test.routes.close(7);

        let unknown = test.hold(9);
        test.links.report(9, Some(VM), true);
        test.routes.activate(Key::remote_control(9)).unwrap();
        assert!(test.wait(9, |p| p.checks == 1).target.is_none());
        viewer.send_to(b"unproven", unknown).unwrap();
        test.wait(9, |p| p.packets == 1 && p.flows == 0);
        empty(&test.guest);
        test.routes.close(9);
    }

    #[test]
    fn udp_relay_late_host_proof_cannot_authorize_a_reconnected_guest() {
        isolated_udp_test(check_late_host_proof);
    }

    fn check_late_host_proof() {
        let (entered, checking) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let wait = Mutex::new(Some(wait));
        let test = UdpTest::with_address(move |_| {
            let Some(first) = wait.lock().unwrap().take() else {
                return Ownership::Absent;
            };
            entered.send(()).unwrap();
            first.recv_timeout(LIMIT).unwrap();
            Ownership::Running(VM.into())
        });
        test.links.report(7, Some(VM), true);
        let at = test.hold(7);
        test.routes.activate(Key::remote_control(7)).unwrap();
        checking.recv_timeout(LIMIT).unwrap();
        test.links.report(7, Some(VM), false);
        test.links.report(7, Some(VM), true);
        release.send(()).unwrap();
        // The only current proof is the second lookup, which found no running clone.
        assert!(test.wait(7, |p| p.checks == 1).target.is_none());
        datagrams().send_to(b"late", at).unwrap();
        test.wait(7, |p| p.packets == 1 && p.flows == 0);
        empty(&test.guest);
        test.routes.close(7);
    }

    #[test]
    fn udp_relay_missing_bridge_fails_each_flow_and_keeps_the_relay_and_tcp() {
        isolated_udp_test(check_missing_bridge);
    }

    fn check_missing_bridge() {
        let mut test = UdpTest::new();
        let tcp = FakeGuest::start("env", &[TOKEN]);
        test.routes.test_forward = Some(tcp.forward);
        test.routes.udp.as_mut().unwrap().bridge = Ipv4Addr::new(192, 0, 2, 1);
        let at = test.open(7, VM);
        let viewer = datagrams();
        viewer.send_to(b"no bridge", at).unwrap();
        test.wait(7, |p| p.packets == 1 && p.flows == 0);
        // The relay keeps serving: a later viewer's packet is still read, and the flow alone fails again.
        datagrams().send_to(b"again", at).unwrap();
        let p = test.wait(7, |p| p.packets == 2);
        assert_eq!(p.flows, 0);
        assert!(p.target.is_some());
        empty(&test.guest);
        assert!(
            UdpSocket::bind(at).is_err(),
            "the relay still owns the listener"
        );
        let mut stream = open_stream(at, TOKEN);
        assert_eq!(echo(&mut stream, b"still TCP"), b"still TCP");
        test.routes.close(7);
    }

    #[test]
    fn udp_relay_one_flow_error_drops_only_that_flow() {
        isolated_udp_test(check_flow_error);
    }

    fn check_flow_error() {
        let mut test = UdpTest::new();
        let at = test.open(7, VM);
        let (a, b) = (datagrams(), datagrams());
        test.request(&a, at, b"a");
        let second = test.request(&b, at, b"b");
        assert_eq!(test.wait(7, |p| p.packets == 2).flows, 2);
        // With the guest's port closed, A's next datagram draws an ICMP port unreachable that fails A's connected
        // upstream socket alone.
        let guest = test.guest.local_addr().unwrap();
        drop(std::mem::replace(&mut test.guest, datagrams()));
        a.send_to(b"refused", at).unwrap();
        test.wait(7, |p| p.packets == 3 && p.flows == 1);
        test.guest = UdpSocket::bind(guest).unwrap();
        test.guest.set_read_timeout(Some(LIMIT)).unwrap();
        // B's flow survived with its own upstream socket, and A opens a fresh one.
        assert_eq!(test.request(&b, at, b"b again"), second);
        test.request(&a, at, b"a again");
        assert_eq!(test.wait(7, |p| p.packets == 5).flows, 2);
        test.routes.close(7);
    }

    #[test]
    fn udp_relay_failed_lookup_keeps_flows_only_while_the_last_proof_is_fresh() {
        isolated_udp_test(check_failed_lookup);
    }

    fn check_failed_lookup() {
        use std::collections::VecDeque;
        // The scripted answers, in order; the last repeats.
        let script = Arc::new(Mutex::new(VecDeque::from([Ownership::Running(VM.into())])));
        let answers = Arc::clone(&script);
        let mut test = UdpTest::with_address(move |_| {
            let mut answers = answers.lock().unwrap();
            if answers.len() > 1 {
                answers.pop_front().unwrap()
            } else {
                answers[0].clone()
            }
        });
        let config = test.routes.udp.as_mut().unwrap();
        config.refresh = Duration::from_millis(300);
        config.retry = Duration::from_millis(50);
        config.fresh = Duration::from_secs(2);
        let set = |answer: Ownership| *script.lock().unwrap() = VecDeque::from([answer]);
        let at = test.open(7, VM);
        let viewer = datagrams();
        let upstream = test.request(&viewer, at, b"owned");

        // Failed lookups inside the proof's freshness keep the flow and its upstream socket.
        set(Ownership::Unknown("vmpal timed out".into()));
        let p = test.wait(7, |p| p.checks >= 4);
        assert_eq!((p.flows, p.target.is_some()), (1, true));
        assert_eq!(test.request(&viewer, at, b"kept"), upstream);
        // They never renew it: the proof expires and every flow closes.
        let expired = test.wait(7, |p| p.target.is_none());
        assert_eq!(expired.flows, 0);
        UdpSocket::bind(upstream).expect("expiry closes upstream");

        // A fresh proof restores the relay; a failed lookup then a different running address revokes it at once.
        set(Ownership::Running(VM.into()));
        test.wait(7, |p| p.target.is_some());
        let upstream = test.request(&viewer, at, b"proven again");
        *script.lock().unwrap() = VecDeque::from([
            Ownership::Unknown("vmpal timed out".into()),
            Ownership::Running(OTHER_VM.into()),
        ]);
        assert_eq!(test.wait(7, |p| p.target.is_none()).flows, 0);
        UdpSocket::bind(upstream).expect("mismatch closes upstream");

        // A replaced link revokes as well, whatever the lookup says.
        set(Ownership::Running(VM.into()));
        test.wait(7, |p| p.target.is_some());
        let upstream = test.request(&viewer, at, b"proven once more");
        set(Ownership::Unknown("vmpal timed out".into()));
        test.links.report(7, Some(VM), false);
        test.links.report(7, Some(VM), true);
        assert_eq!(test.wait(7, |p| p.target.is_none()).flows, 0);
        UdpSocket::bind(upstream).expect("link replacement closes upstream");
        test.routes.close(7);
    }

    /// Sends hold only the connection's gate, and a drop returns only once no further send can happen.
    #[test]
    fn udp_relay_drop_races_sends_without_the_peer_lock_and_leaks_none_after_it() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        for _ in 0..200 {
            let peers = Arc::new(Peers::new(Box::new(Instant::now)));
            let tracked = peers.admit(7, PEER_A).unwrap();
            let (_link, ready) = tokio::sync::watch::channel(Some(VM));
            udp::send(Some(&tracked), &ready, || {
                assert!(
                    peers.state.try_lock().is_ok(),
                    "a send holds the host-wide peer lock"
                );
                Ok(1)
            })
            .unwrap();
            let revoked = Arc::new(AtomicBool::new(false));
            let (sent, late) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
            let sender = {
                let (revoked, sent, late) =
                    (Arc::clone(&revoked), Arc::clone(&sent), Arc::clone(&late));
                std::thread::spawn(move || {
                    while !tracked.cancel.is_cancelled() || sent.load(Ordering::Relaxed) == 0 {
                        udp::send(Some(&tracked), &ready, || {
                            if revoked.load(Ordering::SeqCst) {
                                late.fetch_add(1, Ordering::SeqCst);
                            }
                            sent.fetch_add(1, Ordering::SeqCst);
                            Ok(1)
                        })
                        .unwrap();
                    }
                    // Sends after the drop are suppressed, not errors.
                    for _ in 0..10 {
                        udp::send(Some(&tracked), &ready, || {
                            late.fetch_add(1, Ordering::SeqCst);
                            Ok(1)
                        })
                        .unwrap();
                    }
                })
            };
            while sent.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            assert_eq!(peers.drop_peer(Some(7), PEER_A), 1);
            revoked.store(true, Ordering::SeqCst);
            sender.join().unwrap();
            assert_eq!(late.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn udp_relay_limits_flows_without_evicting_active_viewers() {
        isolated_udp_test(check_flow_limit);
    }

    fn check_flow_limit() {
        let test = UdpTest::new();
        let at = test.open(7, VM);
        let viewers: Vec<_> = (0..RC_MAX_FLOWS).map(|_| datagrams()).collect();
        for viewer in &viewers {
            test.request(viewer, at, b"bind");
        }
        datagrams().send_to(b"overflow", at).unwrap();
        let full = test.wait(7, |p| p.packets > RC_MAX_FLOWS);
        assert_eq!(full.flows, RC_MAX_FLOWS);
        test.request(&viewers[0], at, b"still live");
        test.routes.close(7);
    }

    #[test]
    fn udp_relay_idle_expiry_counts_guest_video_and_releases_the_flow() {
        isolated_udp_test(check_idle_expiry);
    }

    #[tokio::main(flavor = "current_thread", start_paused = true)]
    async fn check_idle_expiry() {
        use tokio::net::UdpSocket as AsyncSocket;
        use tokio::task::spawn_blocking;
        use tokio::time::timeout;

        let peers = Arc::new(Peers::new(Box::new(Instant::now)));
        let tracked = peers.admit(7, PEER_A).unwrap();
        let guest = datagrams();
        let upstream = AsyncSocket::bind(LOCAL).await.unwrap();
        upstream.connect(guest.local_addr().unwrap()).await.unwrap();
        let viewer = datagrams();
        let listener = AsyncSocket::bind(LOCAL).await.unwrap();
        let at = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let (_link, ready) = tokio::sync::watch::channel(Some(VM));
        let client = viewer.local_addr().unwrap();
        let mut flow = tokio::spawn(async move {
            udp::carry(
                upstream,
                &listener,
                client,
                rx,
                Some(tracked),
                ready,
                RC_IDLE,
            )
            .await
        });

        // spawn_blocking inhibits Tokio's clock auto-advance while the kernel
        // delivers each datagram. Only the idle checks should advance time.
        tx.send(vec![1]).await.unwrap();
        let (guest, from) = spawn_blocking(move || {
            let from = receive(&guest, &[1]);
            (guest, from)
        })
        .await
        .unwrap();
        tokio::time::advance(RC_IDLE / 2).await;
        spawn_blocking(move || {
            guest.send_to(&[2], from).unwrap();
            assert_eq!(receive(&viewer, &[2]), at);
        })
        .await
        .unwrap();

        // Video extends the flow past the original deadline, then silence expires it.
        assert!(
            timeout(RC_IDLE / 2 + Duration::from_secs(1), &mut flow)
                .await
                .is_err()
        );
        timeout(RC_IDLE / 2, flow)
            .await
            .expect("idle flow expired")
            .unwrap()
            .unwrap();
        assert!(peers.lock().live.is_empty());
        UdpSocket::bind(from).expect("idle socket released");
    }

    #[test]
    fn udp_relay_viewer_keepalives_hold_a_quiet_flow_and_abandoned_flows_still_expire() {
        isolated_udp_test(check_keepalive);
    }

    /// A paused or still screen sends no video. The viewer's 28-byte bind, repeated every
    /// 25 s, keeps its flow through a five-minute pause; once it stops, the flow expires
    /// after 60 s as before.
    #[tokio::main(flavor = "current_thread", start_paused = true)]
    async fn check_keepalive() {
        use tokio::net::UdpSocket as AsyncSocket;
        use tokio::task::spawn_blocking;
        use tokio::time::timeout;

        const KEEPALIVE: Duration = Duration::from_secs(25);
        let peers = Arc::new(Peers::new(Box::new(Instant::now)));
        let tracked = peers.admit(7, PEER_A).unwrap();
        let guest = Arc::new(datagrams());
        let upstream = AsyncSocket::bind(LOCAL).await.unwrap();
        upstream.connect(guest.local_addr().unwrap()).await.unwrap();
        let listener = AsyncSocket::bind(LOCAL).await.unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let (_link, ready) = tokio::sync::watch::channel(Some(VM));
        let client = datagrams().local_addr().unwrap();
        let mut flow = tokio::spawn(async move {
            udp::carry(
                upstream,
                &listener,
                client,
                rx,
                Some(tracked),
                ready,
                RC_IDLE,
            )
            .await
        });

        let bind = vec![7; 28];
        let mut from = None;
        let mut quiet = Duration::ZERO;
        while quiet < Duration::from_secs(300) {
            tx.send(bind.clone()).await.unwrap();
            // spawn_blocking inhibits Tokio's clock auto-advance while the kernel delivers.
            let (expected, to) = (bind.clone(), Arc::clone(&guest));
            from = Some(
                spawn_blocking(move || receive(&to, &expected))
                    .await
                    .unwrap(),
            );
            tokio::time::advance(KEEPALIVE).await;
            quiet += KEEPALIVE;
            assert!(!flow.is_finished(), "the flow holds at {quiet:?}");
        }

        // The viewer is gone: no more keepalives, and the flow ends 60 s after the last one.
        assert!(
            timeout(RC_IDLE - KEEPALIVE - Duration::from_secs(1), &mut flow)
                .await
                .is_err()
        );
        timeout(Duration::from_secs(2), flow)
            .await
            .expect("an abandoned flow expires")
            .unwrap()
            .unwrap();
        assert!(peers.lock().live.is_empty());
        UdpSocket::bind(from.unwrap()).expect("idle socket released");
    }

    #[test]
    fn udp_relay_failed_return_send_ends_that_flow_and_keeps_another_viewer() {
        isolated_udp_test(check_failed_return_send);
    }

    #[tokio::main(flavor = "current_thread")]
    async fn check_failed_return_send() {
        use tokio::net::UdpSocket as AsyncSocket;

        let peers = Arc::new(Peers::new(Box::new(Instant::now)));
        let listener = AsyncSocket::bind(LOCAL).await.unwrap();
        let at = listener.local_addr().unwrap();
        let (_link, ready) = tokio::sync::watch::channel(Some(VM));
        // Broadcast without SO_BROADCAST: every send to this viewer fails for good.
        let unreachable: SocketAddr = (Ipv4Addr::BROADCAST, 9).into();
        let flow = |viewer: SocketAddr| {
            let tracked = peers.admit(7, PEER_A).unwrap();
            let guest = datagrams();
            let ready = ready.clone();
            let listener = &listener;
            async move {
                let upstream = AsyncSocket::bind(LOCAL).await.unwrap();
                upstream.connect(guest.local_addr().unwrap()).await.unwrap();
                guest.connect(upstream.local_addr().unwrap()).unwrap();
                let (tx, rx) = tokio::sync::mpsc::channel(1);
                (
                    guest,
                    tx,
                    udp::carry(
                        upstream,
                        listener,
                        viewer,
                        rx,
                        Some(tracked),
                        ready,
                        RC_IDLE,
                    ),
                )
            }
        };
        let viewer = datagrams();
        let (bad_guest, _bad_tx, bad) = flow(unreachable).await;
        let (good_guest, _good_tx, good) = flow(viewer.local_addr().unwrap()).await;
        tokio::pin!(bad, good);
        bad_guest.send(b"lost").unwrap();
        let error = tokio::select! {
            result = &mut bad => result.expect_err("the failed send ends the flow"),
            _ = &mut good => unreachable!("the other flow keeps running"),
        };
        assert_ne!(error.kind(), std::io::ErrorKind::WouldBlock);
        good_guest.send(b"video").unwrap();
        let received = tokio::task::spawn_blocking(move || receive(&viewer, b"video"));
        tokio::select! {
            from = received => assert_eq!(from.unwrap(), at),
            _ = &mut good => unreachable!("the other flow keeps running"),
        }
    }

    #[test]
    fn udp_relay_occupied_port_keeps_remote_control_tcp_and_conn_working() {
        isolated_udp_test(check_occupied_port);
    }

    fn check_occupied_port() {
        let mut test = UdpTest::new();
        let guest = FakeGuest::start("env", &[TOKEN]);
        test.routes.test_forward = Some(guest.forward);
        test.links.report(7, Some(VM), true);
        // Only Remote Control starts with its UDP port occupied.
        let conn = on_claimed_port(|probe, claim| {
            drop(probe);
            test.routes.open(7, claim.at).map(|()| claim.at)
        });
        let (occupied, rc) = on_claimed_port(|occupied, claim| {
            let opened = test.routes.open(Key::remote_control(7), claim.at);
            opened.map(|()| (occupied, claim.at))
        });
        for at in [conn, rc] {
            let mut stream = open_stream(at, TOKEN);
            assert_eq!(echo(&mut stream, b"TCP"), b"TCP");
        }
        let viewer = datagrams();
        viewer.send_to(b"holder", rc).unwrap();
        receive(&occupied, b"holder");
        test.wait_for(7.into(), |p| p.target.is_some());
        test.request(&viewer, conn, b"QUIC");
        test.routes.close(7);
    }

    #[test]
    fn udp_relay_profiles_bound_each_service() {
        let peers = Arc::new(Peers::new(Box::new(Instant::now)));
        let conn = udp::Profile::new(Service::Conn, &peers);
        assert_eq!((conn.guest_port, conn.max_flows), (3773, 64));
        assert_eq!(conn.queue_capacity, 256);
        assert_eq!(conn.idle_timeout, Duration::from_secs(130));
        assert!(conn.peers.is_none());
        let rc = udp::Profile::new(Service::RemoteControl, &peers);
        assert_eq!((rc.guest_port, rc.max_flows), (3780, RC_MAX_FLOWS));
        assert_eq!((rc.queue_capacity, rc.idle_timeout), (4, RC_IDLE));
        assert!(rc.peers.is_some_and(|own| Arc::ptr_eq(&own, &peers)));
    }

    #[test]
    fn udp_relay_conn_carries_bursts_both_ways_and_close_releases_its_socket() {
        isolated_udp_test(check_conn_burst);
    }

    fn check_conn_burst() {
        const BURST: u8 = 64;
        let test = UdpTest::new();
        let at = test.open_conn(7, VM);
        let client = datagrams();
        let upstream = test.request(&client, at, b"initial");
        for n in 0..BURST {
            client.send_to(&[n], at).unwrap();
        }
        for n in 0..BURST {
            assert_eq!(receive(&test.guest, &[n]), upstream);
        }
        for n in 0..BURST {
            test.guest.send_to(&[n], upstream).unwrap();
        }
        for n in 0..BURST {
            assert_eq!(receive(&client, &[n]), at.into());
        }
        // Remote Control coming up or going away leaves Conn's flow and its upstream socket alone.
        for ready in [true, false] {
            test.links.report(7, Some(VM), ready);
            assert_eq!(test.request(&client, at, b"same flow"), upstream);
        }
        test.routes.close(7);
        UdpSocket::bind(upstream).expect("upstream closed");
        UdpSocket::bind(at).expect("private UDP endpoint released");
    }

    /// The burst waits in the flow's own queue here: the flow is not polled until all of it has arrived.
    #[test]
    fn udp_relay_conn_queue_holds_a_burst_that_overflows_remote_control() {
        let peers = Arc::new(Peers::new(Box::new(Instant::now)));
        let accepted = |service| {
            let (tx, _rx) = tokio::sync::mpsc::channel::<Vec<u8>>(
                udp::Profile::new(service, &peers).queue_capacity,
            );
            (0..64).filter(|n| tx.try_send(vec![*n]).is_ok()).count()
        };
        assert_eq!(accepted(Service::Conn), 64);
        assert_eq!(accepted(Service::RemoteControl), 4);
    }

    #[test]
    fn udp_relay_drop_peer_never_touches_conn_flows() {
        isolated_udp_test(check_drop_peer_spares_conn);
    }

    fn check_drop_peer_spares_conn() {
        let test = UdpTest::new();
        let rc = test.open(7, VM);
        let conn = test.activated(7.into(), VM, 3773);
        let client = datagrams();
        test.request(&client, rc, b"video");
        let upstream = test.request(&client, conn, b"QUIC");
        for instance in [Some(7), None] {
            test.routes.drop_peer(instance, PEER_A);
            assert_eq!(test.request(&client, conn, b"still QUIC"), upstream);
            // A new flow of the refused peer opens too.
            test.request(&datagrams(), conn, b"new QUIC");
        }
        // The same drop ended and refuses this peer's Remote Control flow.
        client.send_to(b"refused", rc).unwrap();
        test.wait(7, |p| p.packets == 2 && p.flows == 0);
        empty(&test.guest);
        test.routes.close(7);
    }

    #[test]
    fn udp_relay_occupied_port_refuses_the_conn_route() {
        isolated_udp_test(check_occupied_conn_port);
    }

    fn check_occupied_conn_port() {
        let test = UdpTest::new();
        on_claimed_port(|occupied, claim| {
            let error = test.routes.open(7, claim.at).unwrap_err();
            if error.starts_with(WILDCARD_TAKEN) {
                return Err(error);
            }
            assert!(error.starts_with("conn.listen_conflict: "), "{error}");
            assert!(error.contains("UDP"), "{error}");
            assert_eq!(test.routes.at(7), None);
            assert!(refused(claim.at), "no TCP listener without UDP");
            drop(occupied);
            Ok(())
        });

        // The port is lost between the hold and the activation.
        on_claimed_port(|probe, claim| {
            drop(probe);
            let at = claim.at;
            test.routes.hold(7, at)?;
            let occupied = {
                let mut state = test.routes.state();
                let Stage::Held(_, held) = &mut state.open.get_mut(&7.into()).unwrap().stage else {
                    unreachable!()
                };
                held.as_ref().unwrap().try_clone().unwrap()
            };
            let error = test.routes.activate(7).unwrap_err();
            assert!(error.starts_with("conn.listen_conflict: "), "{error}");
            assert_eq!(test.routes.at(7), None);
            assert!(refused(at), "no TCP listener without UDP");
            drop(occupied);
            test.routes.open(7, at)
        });
        test.routes.close(7);
    }

    #[test]
    fn a_claimed_port_is_given_up_only_to_a_wildcard_socket() {
        isolated_udp_test(check_claimed_port);
    }

    fn check_claimed_port() {
        let test = UdpTest::new();
        let mut foreign = None;
        let at = on_claimed_port(|probe, claim| {
            drop(probe);
            let at = claim.at;
            if foreign.is_none() {
                match wildcard_listener(at.port()) {
                    Ok(listener) => foreign = Some((listener, at)),
                    // Another process was faster, so this port is no use to provoke the refusal on.
                    Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                        return Err(format!("{WILDCARD_TAKEN}{at}: {e}"));
                    }
                    Err(e) => panic!("no wildcard listener beside {at}: {e}"),
                }
                // Without the claim the route refuses the wildcard at once, instead of waiting for it to go away.
                drop(claim);
            }
            test.routes.hold(7, at).map(|()| at)
        });
        assert_ne!(at, foreign.unwrap().1);
        assert_eq!(test.routes.at(7), Some(at));
        test.routes.close(7);

        // A socket on the exact endpoint is no such accident: that refusal ends the test, and says so.
        let refusal = listen_error(LOCAL, &std::io::ErrorKind::AddrInUse.into());
        assert!(refusal.starts_with("conn.listen_conflict: cannot listen on "));
        let mut attempts = 0;
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            on_claimed_port(|_, _| {
                attempts += 1;
                Err::<(), _>(refusal.clone())
            });
        }))
        .expect_err("the refusal ends the test");
        let message = ended.downcast_ref::<String>().expect("a panic message");
        assert!(message.contains(&refusal), "{message}");
        assert_eq!(attempts, 1);
    }

    /// Another process's wildcard listener on a port a test claimed. Linux has none beside a claimed loopback port, so it
    /// listens where the route's own check looks for one there.
    fn wildcard_listener(port: u16) -> std::io::Result<StdListener> {
        let wildcard = if cfg!(target_os = "linux") {
            Ipv4Addr::new(127, 0, 0, 2)
        } else {
            Ipv4Addr::UNSPECIFIED
        };
        StdListener::bind((wildcard, port))
    }

    #[test]
    fn the_route_reaches_the_guest_on_the_advertised_address_and_streams_both_ways() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        // Before the route opens, the advertised address refuses the connection, as in pilot 67.
        let (_guest, claim) = claimed(
            listen,
            || FakeGuest::start("env-7", &[TOKEN]),
            |guest| guest.forward.port(),
            refuses_now,
        );
        let at = claim.at;
        let routes = routes_for(listen);
        routes.open(7, at).unwrap();
        assert_eq!(routes.at(7), Some(at));
        assert_eq!(environment(at).unwrap().id, "env-7");
        let mut stream = open_stream(at, TOKEN);
        assert_eq!(echo(&mut stream, b"first turn"), b"first turn");
        let large = vec![b'x'; 256 * 1024];
        assert_eq!(echo(&mut stream, &large), large);
        assert_eq!(echo(&mut stream, b"second turn"), b"second turn");
        // The route listens on the advertised address alone: no other address of this host connects on the port,
        // except loopback, where VMPal's forward (here the fake guest) holds it. A tunnel address may drop the
        // connection rather than refuse it, so the proof is that none is established.
        for (_, other) in interfaces() {
            if other != listen && !other.is_loopback() {
                assert!(unreachable(SocketAddrV4::new(other, at.port())), "{other}");
            }
        }
        routes.close(7);
    }

    #[test]
    fn a_held_endpoint_refuses_connections_and_keeps_other_sockets_off_until_activated() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let (_guest, claim) = claimed_guest(listen, "env-7", &[TOKEN]);
        let at = claim.at;
        let routes = routes_for(listen);
        routes.hold(7, at).unwrap();
        assert!(!routes.active(7));
        assert!(unreachable(at), "a held endpoint forwards nothing");
        assert!(
            StdListener::bind(placed(at)).is_err(),
            "no other socket takes it"
        );
        let error = routes.hold(8, at).unwrap_err();
        assert!(error.starts_with("conn.listen_conflict"), "{error}");
        routes.activate(7).unwrap();
        assert!(routes.active(7));
        assert_eq!(status(at, "/api/threads", Some(TOKEN)), 200);
        routes.close(7);
        assert!(refused(at));
        // Releasing a held endpoint frees it too.
        routes.hold(7, at).unwrap();
        routes.close(7);
        drop(bind_released(at).expect("the endpoint is free"));
        assert!(routes.activate(7).is_err(), "nothing is held any more");
    }

    #[test]
    fn the_guest_refuses_missing_invalid_and_revoked_sessions_through_the_route_and_ends_their_streams()
     {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let routes = routes_for(listen);
        let (guest, at) = open_claimed_guest(&routes, listen, 7, "env-7", &[TOKEN, "token-other"]);
        assert_eq!(status(at, "/api/threads", None), 401);
        assert_eq!(status(at, "/api/threads", Some("token-forged")), 401);
        assert_eq!(status(at, "/api/threads", Some(TOKEN)), 200);
        let mut held = open_stream(at, TOKEN);
        let mut other = open_stream(at, "token-other");
        assert_eq!(echo(&mut held, b"before"), b"before");

        // `conn.session_revoke` revokes through the server's HTTP API at the forward, as the Mac agent does.
        orbit_agent::conn_guest::revoke_each(guest.forward, "token-other", &[TOKEN.to_owned()])
            .unwrap();
        assert!(!guest.live(TOKEN));
        // New requests of the revoked session are refused; its open stream is ended through the route.
        assert_eq!(status(at, "/api/threads", Some(TOKEN)), 401);
        assert!(ended(&mut held));
        // Another session's stream carries on.
        assert_eq!(echo(&mut other, b"still here"), b"still here");
        routes.close(7);
    }

    /// A holder that does not get its client fails either way, and says whether nobody came or somebody else did.
    #[test]
    fn a_holder_without_its_client_says_who_came_instead() {
        let listen = || StdListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let to = |listener: &StdListener| {
            std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap()
        };
        let (holder, elsewhere) = (listen(), listen());
        let limit = Duration::from_millis(500);

        // An earlier connection in the queue does not stand in for the client, and does not hide it.
        let earlier = to(&holder);
        let client = to(&holder);
        assert_eq!(accepts_client(&holder, &client, limit), Ok(()));
        drop(earlier);

        // This client is another listener's, as one that never reaches the holder.
        let lost = to(&elsewhere);
        let expected = lost.local_addr().unwrap();
        let nobody = accepts_client(&holder, &lost, limit).unwrap_err();
        assert!(
            nobody.contains(&format!("did not accept {expected}")),
            "{nobody}"
        );
        assert!(nobody.contains("nobody else came"), "{nobody}");
        // Both sockets as they are, which here shows that the client went to another listener.
        for (who, listener) in [("holder", &holder), ("client connected to", &elsewhere)] {
            let named = format!("{who} {}", listener.local_addr().unwrap());
            assert!(nobody.contains(&named), "{named}: {nobody}");
        }

        let other = to(&holder);
        let somebody = accepts_client(&holder, &lost, limit).unwrap_err();
        assert!(
            somebody.contains(&format!("did not accept {expected}")),
            "{somebody}"
        );
        let other = other.local_addr().unwrap().to_string();
        assert!(somebody.contains(&other), "{somebody}");
        assert!(!somebody.contains("nobody else came"), "{somebody}");
    }

    #[test]
    fn an_endpoint_another_instance_or_process_holds_is_refused_and_left_with_its_holder() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        // Only Instance 8's endpoint is claimed for the route; the endpoints held below stay with their holders.
        let routes = routes_for(listen);
        let (_guest, at) = open_claimed_guest(&routes, listen, 8, "env-8", &[TOKEN]);
        let error = routes.open(7, at).unwrap_err();
        assert!(error.starts_with("conn.listen_conflict"), "{error}");
        assert_eq!(routes.at(7), None);
        assert_eq!(routes.at(8), Some(at));
        assert_eq!(status(at, "/api/threads", Some(TOKEN)), 200);

        // A socket of another process on the private address keeps it, even with `SO_REUSEADDR` on its side.
        let (holder, taken) = holder(listen).unwrap();
        let error = routes.open(9, taken).unwrap_err();
        assert!(error.starts_with("conn.listen_conflict"), "{error}");
        assert_eq!(routes.at(9), None);
        assert_holder_accepts(&holder, taken);

        // A wildcard listener on the port keeps it too: the route never binds beneath it.
        let wildcard = StdListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = wildcard.local_addr().unwrap().port();
        let error = routes
            .open(10, SocketAddrV4::new(listen, port))
            .unwrap_err();
        assert!(error.starts_with("conn.listen_conflict"), "{error}");
        if let Ok(wildcard6) = StdListener::bind((std::net::Ipv6Addr::UNSPECIFIED, 0)) {
            let port = wildcard6.local_addr().unwrap().port();
            let error = routes
                .open(11, SocketAddrV4::new(listen, port))
                .unwrap_err();
            assert!(error.starts_with("conn.listen_conflict"), "{error}");
        }
        assert_eq!(routes.instances(), [8]);
        routes.close(8);
    }

    #[test]
    fn two_instances_route_independently_and_teardown_ends_connections_and_frees_the_port() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let routes = routes_for(listen);
        let (mut first, at7) = open_claimed_guest(&routes, listen, 7, "env-7", &[TOKEN]);
        let (_second, at8) = open_claimed_guest(&routes, listen, 8, "env-8", &[TOKEN]);
        assert_eq!(environment(at7).unwrap().id, "env-7");
        assert_eq!(environment(at8).unwrap().id, "env-8");
        let mut stream7 = open_stream(at7, TOKEN);
        let mut stream8 = open_stream(at8, TOKEN);
        assert_eq!(echo(&mut stream7, b"seven"), b"seven");
        assert_eq!(echo(&mut stream8, b"eight"), b"eight");

        routes.close(7);
        assert!(ended(&mut stream7), "teardown closes retained connections");
        assert!(refused(at7), "teardown removes the listener");
        assert_eq!(routes.at(7), None);
        assert_eq!(echo(&mut stream8, b"unaffected"), b"unaffected");
        // Closing again is progress.
        routes.close(7);

        // The endpoint is free at once: the Instance's route opens on it again.
        routes.open(7, at7).unwrap();
        assert_eq!(environment(at7).unwrap().id, "env-7");
        // A guest that is gone leaves the route refusing nothing at the listener but ending every connection.
        first.stop();
        assert!(environment(at7).is_err());
        routes.close(7);
        routes.close(8);
        assert!(refused(at8));
    }

    #[test]
    fn a_recovered_route_opens_only_to_the_recorded_server() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        // The port must stay unbound while the guest boots, so another socket may take it meanwhile: then the test
        // starts again on a new port.
        retry_taken_port(|| {
            // A port nothing holds yet: the guest is still booting.
            let port = unbound_port(listen);
            let at = SocketAddrV4::new(listen, port);
            let routes = routes_for(listen);
            assert!(routes.recover(7, at, "env-7").is_err());
            assert_eq!(routes.at(7), None);
            assert!(refused(at), "no route to a forward that does not answer");

            // Another server on the forward is not the recorded one: the route stays shut.
            let stranger =
                FakeGuest::try_start_on(Ipv4Addr::LOCALHOST, port, "env-other", &[TOKEN])?;
            let error = routes.recover(7, at, "env-7").unwrap_err();
            assert!(error.starts_with("conn.environment_mismatch"), "{error}");
            assert!(refused(at));
            drop(stranger);

            let _guest = FakeGuest::try_start_on(Ipv4Addr::LOCALHOST, port, "env-7", &[TOKEN])?;
            let _claim = claim(at)?;
            routes.recover(7, at, "env-7").unwrap();
            assert_eq!(routes.instances(), [7]);
            assert_eq!(status(at, "/api/threads", Some(TOKEN)), 200);
            routes.close(7);
            assert!(routes.instances().is_empty());
            Ok(())
        });
    }

    #[test]
    fn the_production_check_admits_only_a_private_address_on_the_orbit_tunnel() {
        use super::super::tunnel::tunnel_admit;

        let control = "nats://10.200.0.2:4222".to_owned();
        for unsafe_address in [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::BROADCAST,
            Ipv4Addr::new(224, 0, 0, 1),
            Ipv4Addr::new(169, 254, 1, 1),
            Ipv4Addr::new(8, 8, 8, 8),
            Ipv4Addr::new(100, 64, 0, 1),
        ] {
            let error = tunnel_admit(|| Some("utun9".into()), control.clone())
                .check(unsafe_address)
                .unwrap_err();
            assert!(
                error.starts_with("conn.listen_unsafe"),
                "{unsafe_address}: {error}"
            );
        }
        let error = tunnel_admit(|| None, control.clone())
            .check(Ipv4Addr::new(10, 255, 254, 253))
            .unwrap_err();
        assert!(error.starts_with("conn.listen_unavailable"), "{error}");
        // TEST-NET style private address no interface holds.
        let error = tunnel_admit(|| Some("utun9".into()), control.clone())
            .check(Ipv4Addr::new(10, 255, 254, 253))
            .unwrap_err();
        assert!(error.starts_with("conn.listen_unavailable"), "{error}");

        let Some((interface, listen)) = stand_in() else {
            return;
        };
        // A LAN address is refused when it is not on the tunnel, and admitted only on the managed tunnel's interface.
        let error = tunnel_admit(|| Some("utun9".into()), control.clone())
            .check(listen)
            .unwrap_err();
        assert!(error.starts_with("conn.listen_unsafe"), "{error}");
        assert_eq!(
            tunnel_admit(move || Some(interface.clone()), control.clone()).check(listen),
            Ok(())
        );

        let routes = Routes::with_admitter(tunnel_admit(|| Some("utun9".into()), control));
        assert!(routes.open(7, SocketAddrV4::new(listen, 41000)).is_err());
        assert!(
            routes
                .open(7, SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 41000))
                .is_err()
        );
        assert_eq!(routes.at(7), None);
    }

    /// Another test thread's child can hold the claim's own closed probe for a moment. The route waits for it.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_claimed_endpoint_opens_after_an_inherited_probe_is_gone() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let (_guest, claim) = claimed_guest(listen, "env-7", &[TOKEN]);
        let at = claim.at;
        let inherited = TcpSocket::new_v4().unwrap();
        inherited.set_reuseaddr(true).unwrap();
        // The claim's own probe may linger here too.
        let wildcard = SocketAddr::from((Ipv4Addr::UNSPECIFIED, at.port()));
        while inherited.bind(wildcard).is_err() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(unclaimed_wildcard(at.port()).is_err());
        let child = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(inherited);
        });
        let routes = routes_for(listen);
        routes.hold(7, at).unwrap();
        child.join().unwrap();
    }

    #[test]
    fn disconnect_before_activation_rechecks_and_releases_held_endpoint() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let Some((_, listen)) = stand_in() else {
            return;
        };
        let (_guest, claim) = claimed_guest(listen, "env-7", &[TOKEN]);
        let at = claim.at;
        let up = Arc::new(AtomicBool::new(true));
        let routes = Routes::new(Box::new({
            let up = Arc::clone(&up);
            move |addr| {
                if addr == listen && up.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err("conn.listen_unavailable: tunnel disconnected".into())
                }
            }
        }));

        routes.hold(7, at).unwrap();
        assert!(!routes.active(7));
        assert!(unreachable(at));

        // Tunnel drops before activation: activate rechecks admission, fails, and releases the socket.
        up.store(false, Ordering::SeqCst);
        let err = routes.activate(7).unwrap_err();
        assert!(err.starts_with("conn.listen_unavailable"), "{err}");
        assert_eq!(routes.at(7), None);
        assert!(!routes.active(7));
        drop(bind_released(at).expect("held socket released on failed recheck"));
    }

    #[test]
    fn live_route_revalidation_closes_selectively_and_skips_idle_work() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        // Pick two distinct bindable IPv4 addresses separate from FakeGuest's 127.0.0.1, those that accept connections
        // first. An address a firewall filters is still used when there is no other: the test then fails, never skips.
        let pair = if StdListener::bind((Ipv4Addr::new(127, 0, 0, 2), 0)).is_ok()
            && StdListener::bind((Ipv4Addr::new(127, 0, 0, 3), 0)).is_ok()
        {
            Some((Ipv4Addr::new(127, 0, 0, 2), Ipv4Addr::new(127, 0, 0, 3)))
        } else {
            let mut addrs: Vec<Ipv4Addr> = interfaces()
                .into_iter()
                .map(|(_, ip)| ip)
                .filter(|ip| ip.is_private())
                .collect();
            addrs.sort();
            addrs.dedup();
            addrs.sort_by_cached_key(|ip| !accepts(*ip));
            (addrs.len() >= 2).then(|| (addrs[0], addrs[1]))
        };
        let Some((addr_a, addr_b)) = pair else {
            return;
        };

        struct SelectiveAdmit {
            allowed: Mutex<std::collections::HashSet<Ipv4Addr>>,
            batch_calls: AtomicUsize,
        }
        impl Admitter for SelectiveAdmit {
            fn check(&self, listen: Ipv4Addr) -> Result<(), String> {
                if self.allowed.lock().unwrap().contains(&listen) {
                    Ok(())
                } else {
                    Err(format!("conn.listen_unavailable: {listen} lost tunnel"))
                }
            }
            fn check_batch(&self, addrs: &[Ipv4Addr]) -> HashMap<Ipv4Addr, Result<(), String>> {
                self.batch_calls.fetch_add(1, Ordering::SeqCst);
                let allowed = self.allowed.lock().unwrap();
                addrs
                    .iter()
                    .copied()
                    .map(|ip| {
                        let res = if allowed.contains(&ip) {
                            Ok(())
                        } else {
                            Err(format!("conn.listen_unavailable: {ip} lost tunnel"))
                        };
                        (ip, res)
                    })
                    .collect()
            }
        }

        let admit = Arc::new(SelectiveAdmit {
            allowed: Mutex::new([addr_a, addr_b].into_iter().collect()),
            batch_calls: AtomicUsize::new(0),
        });
        struct SharedAdmit(Arc<SelectiveAdmit>);
        impl Admitter for SharedAdmit {
            fn check(&self, listen: Ipv4Addr) -> Result<(), String> {
                self.0.check(listen)
            }
            fn check_batch(&self, addrs: &[Ipv4Addr]) -> HashMap<Ipv4Addr, Result<(), String>> {
                self.0.check_batch(addrs)
            }
        }

        let routes = Routes::with_admitter(Box::new(SharedAdmit(Arc::clone(&admit))));
        // Idle revalidation performs zero work.
        assert!(routes.revalidate().is_empty());
        assert_eq!(admit.batch_calls.load(Ordering::SeqCst), 0);

        let (_guest7, at7) = open_claimed_guest(&routes, addr_a, 7, "env-7", &[TOKEN]);
        let (_guest8, at8) = open_claimed_guest(&routes, addr_b, 8, "env-8", &[TOKEN]);

        let mut stream7 = open_stream(at7, TOKEN);
        let mut stream8 = open_stream(at8, TOKEN);
        assert_eq!(echo(&mut stream7, b"seven"), b"seven");
        assert_eq!(echo(&mut stream8, b"eight"), b"eight");

        // Drop only addr_a: revalidate shares one batch call and closes only Instance 7.
        admit.allowed.lock().unwrap().remove(&addr_a);
        let closed = routes.revalidate();
        assert_eq!(closed, vec![7]);
        assert_eq!(admit.batch_calls.load(Ordering::SeqCst), 1);
        assert!(ended(&mut stream7), "affected live stream closed");
        closed_endpoint(at7).expect("affected listener closed");
        assert_eq!(routes.at(7), None);

        // Instance 8 stays open and its live stream keeps flowing untouched.
        assert_eq!(routes.at(8), Some(at8));
        assert_eq!(echo(&mut stream8, b"still-alive"), b"still-alive");
        assert_eq!(status(at8, "/api/threads", Some(TOKEN)), 200);

        // Drop addr_b as well.
        admit.allowed.lock().unwrap().remove(&addr_b);
        assert_eq!(routes.revalidate(), vec![8]);
        assert!(ended(&mut stream8));
        closed_endpoint(at8).expect("affected listener closed");
        assert!(routes.instances().is_empty());
    }

    #[test]
    fn stale_revalidation_does_not_hold_lock_during_io_or_close_a_replacement_route() {
        use std::sync::{Arc, Mutex, mpsc};

        let Some((_, listen)) = stand_in() else {
            return;
        };
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        struct BlockingBatchAdmit {
            listen: Ipv4Addr,
            entered: Mutex<Option<mpsc::Sender<()>>>,
            release: Mutex<Option<mpsc::Receiver<()>>>,
        }
        impl Admitter for BlockingBatchAdmit {
            fn check(&self, addr: Ipv4Addr) -> Result<(), String> {
                if addr == self.listen {
                    Ok(())
                } else {
                    Err("conn.listen_unsafe: wrong address".into())
                }
            }
            fn check_batch(&self, addrs: &[Ipv4Addr]) -> HashMap<Ipv4Addr, Result<(), String>> {
                if let Some(tx) = self.entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release.lock().unwrap().take() {
                    let _ = rx.recv();
                }
                addrs
                    .iter()
                    .copied()
                    .map(|ip| (ip, Err("conn.listen_unavailable: stale failure".into())))
                    .collect()
            }
        }

        let routes = Arc::new(Routes::with_admitter(Box::new(BlockingBatchAdmit {
            listen,
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(Some(release_rx)),
        })));
        let (_guest_old, at_old) = open_claimed_guest(&routes, listen, 7, "env-old", &[TOKEN]);
        let mut old_stream = open_stream(at_old, TOKEN);
        assert_eq!(echo(&mut old_stream, b"old"), b"old");

        // Start revalidation on a background thread; pause it mid-I/O.
        let routes_bg = Arc::clone(&routes);
        let bg = std::thread::spawn(move || routes_bg.revalidate());
        entered_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("revalidate entered I/O");

        // While revalidate is blocked in I/O, replacing Instance 7 must NOT deadlock (lock not held).
        let (_guest_new, at_new) = open_claimed_guest(&routes, listen, 7, "env-new", &[TOKEN]);
        assert!(ended(&mut old_stream));
        let mut new_stream = open_stream(at_new, TOKEN);
        assert_eq!(echo(&mut new_stream, b"replacement"), b"replacement");

        // Release stale validation; it returns an error for the old generation and must leave the replacement alive.
        release_tx.send(()).unwrap();
        let closed = bg.join().unwrap();
        assert!(closed.is_empty(), "stale validation closed {closed:?}");
        assert_eq!(routes.at(7), Some(at_new));
        assert!(routes.active(7));
        assert_eq!(echo(&mut new_stream, b"still-open"), b"still-open");
        routes.close(7);
    }

    /// The two peers the drop tests tell apart: loopback and the stand-in private address, each a source address the
    /// route sees as the connection's peer.
    const PEER_A: Ipv4Addr = Ipv4Addr::LOCALHOST;

    /// A host that loses the address costs the test its attempt, not its result.
    #[test]
    fn a_peer_address_the_host_lacks_starts_the_setup_again() {
        // TEST-NET-1: no host has it.
        let mut from = Ipv4Addr::new(192, 0, 2, 1);
        let holder = StdListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, holder.local_addr().unwrap().port());
        let mut failures = Vec::new();
        retry_taken_port(|| {
            let source = std::mem::replace(&mut from, PEER_A);
            let connected = connect_from(source, at).map(|_| ());
            failures.extend(connected.as_ref().err().map(ToString::to_string));
            connected
        });
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(
            failures[0].starts_with("bind from 192.0.2.1"),
            "{failures:?}"
        );
    }

    /// A Mac whose LAN address is firewalled runs these tests on a VM's bridge until the VM stops. The tests that start
    /// then must not trust the LAN address because the bridge delivered before, and those that run keep their endpoints.
    #[test]
    fn a_stand_in_that_goes_away_leaves_no_test_on_an_address_that_never_delivered() {
        isolated_test(&[], || {
            // Neither address has to be this host's: an endpoint on the one is never bound, and on the other it is on
            // loopback. So this proves the same on every host, also one with loopback alone.
            let lan = ("en0".to_owned(), Ipv4Addr::new(10, 99, 0, 1));
            let bridge = ("bridge100".to_owned(), Ipv4Addr::new(192, 168, 64, 1));
            let on_loopback = |addr| placed(SocketAddrV4::new(addr, 4000)).ip().is_loopback();

            let both = [lan.clone(), bridge.clone()];
            assert_eq!(chosen(&both, |addr| addr == bridge.1), Some(bridge.clone()));
            assert!(!on_loopback(bridge.1), "the bridge delivers");

            // The VM stops.
            assert_eq!(chosen(&both[..1], |_| false), Some(lan.clone()));
            assert!(on_loopback(lan.1), "the LAN address delivers nothing");
            let routes = routes_for(lan.1);
            let (_guest, at) = open_claimed_guest(&routes, lan.1, 7, "env-1", &[TOKEN]);
            assert_eq!(status(at, "/api/threads", Some(TOKEN)), 200);
            assert!(!on_loopback(bridge.1), "a running test keeps its place");

            // Nor does an address change its place when it delivers later.
            assert_eq!(chosen(&both, |_| true), Some(lan.clone()));
            assert!(on_loopback(lan.1));
            assert_eq!(status(at, "/api/threads", Some(TOKEN)), 200);
        });
    }

    /// A Mac whose firewall withholds its private addresses has every endpoint on loopback, which macOS reaches from no
    /// other address of the host. The peers are still told apart there. Linux would route both, so the source is checked.
    #[test]
    fn peers_are_told_apart_where_the_host_withholds_private_addresses() {
        isolated_test(&[("ORBIT_TEST_ROUTES_ON_LOOPBACK", "1")], || {
            retry_taken_port(|| {
                let Some((_, listen)) = stand_in() else {
                    return Ok(());
                };
                let routes = routes_for(listen);
                let key = Key::remote_control(7);
                let (_rc, at) = open_claimed_guest(&routes, listen, key, "env", &[TOKEN]);
                let mut a = open_stream_from(PEER_A, at, TOKEN)?;
                let mut b = open_stream_from(listen, at, TOKEN)?;
                for stream in [&a, &b] {
                    assert_eq!(stream.local_addr()?.ip(), Ipv4Addr::LOCALHOST);
                    assert_eq!(stream.peer_addr()?.ip(), Ipv4Addr::LOCALHOST);
                }
                assert_eq!(routes.drop_peer(Some(7), listen), 1);
                assert!(ended(&mut b), "the named peer's connection closes");
                assert_eq!(echo(&mut a, b"other peer"), b"other peer");
                assert!(refused_from(listen, at, TOKEN)?);
                assert_eq!(routes.drop_peer(Some(7), PEER_A), 1);
                assert!(ended(&mut a));
                routes.close(7);
                Ok(())
            });
        });
    }

    #[test]
    fn drop_peer_closes_only_that_peers_remote_control_connections_on_that_instance() {
        retry_taken_port(|| {
            let Some((_, listen)) = stand_in() else {
                return Ok(());
            };
            let peer_b = listen;
            let routes = routes_for(listen);
            let (_rc7, rc7_at) = open_claimed_guest(
                &routes,
                listen,
                Key::remote_control(7),
                "env-rc-7",
                &[TOKEN],
            );
            let (_rc8, rc8_at) = open_claimed_guest(
                &routes,
                listen,
                Key::remote_control(8),
                "env-rc-8",
                &[TOKEN],
            );
            // The Instance's Conn route (Conn Server's route) is open on the same address beside it.
            let (_conn7, conn7_at) = open_claimed_guest(&routes, listen, 7, "env-7", &[TOKEN]);

            let mut a7 = open_stream_from(PEER_A, rc7_at, TOKEN)?;
            let mut a7_second = open_stream_from(PEER_A, rc7_at, TOKEN)?;
            let mut b7 = open_stream_from(peer_b, rc7_at, TOKEN)?;
            let mut a8 = open_stream_from(PEER_A, rc8_at, TOKEN)?;
            let mut a_conn = open_stream_from(PEER_A, conn7_at, TOKEN)?;
            for stream in [&mut a7, &mut a7_second, &mut b7, &mut a8, &mut a_conn] {
                assert_eq!(echo(stream, b"before"), b"before");
            }

            assert_eq!(routes.drop_peer(Some(7), PEER_A), 2);
            assert!(ended(&mut a7), "the peer's connection closes");
            assert!(ended(&mut a7_second), "every connection of the peer closes");
            assert_eq!(echo(&mut b7, b"other peer"), b"other peer");
            assert_eq!(echo(&mut a8, b"other instance"), b"other instance");
            assert_eq!(echo(&mut a_conn, b"conn route"), b"conn route");
            // The Conn route tracks no peer: the dropped peer still connects to it.
            let mut a_conn_new = open_stream_from(PEER_A, conn7_at, TOKEN)?;
            assert_eq!(echo(&mut a_conn_new, b"new conn"), b"new conn");
            // Another peer still connects to the Instance's Remote Control.
            let mut b7_new = open_stream_from(peer_b, rc7_at, TOKEN)?;
            assert_eq!(echo(&mut b7_new, b"new"), b"new");
            // A second drop finds nothing left to close.
            assert_eq!(routes.drop_peer(Some(7), PEER_A), 0);
            for key in [Key::remote_control(7), Key::remote_control(8), 7.into()] {
                assert!(routes.active(key), "{key} still forwards");
            }
            routes.close(7);
            routes.close(8);
            Ok(())
        });
    }

    #[test]
    fn drop_peer_without_an_instance_closes_the_peer_on_every_instance() {
        retry_taken_port(|| {
            let Some((_, listen)) = stand_in() else {
                return Ok(());
            };
            let peer_b = listen;
            let routes = routes_for(listen);
            let (_rc7, rc7_at) = open_claimed_guest(
                &routes,
                listen,
                Key::remote_control(7),
                "env-rc-7",
                &[TOKEN],
            );
            let (_rc8, rc8_at) = open_claimed_guest(
                &routes,
                listen,
                Key::remote_control(8),
                "env-rc-8",
                &[TOKEN],
            );
            let mut a7 = open_stream_from(PEER_A, rc7_at, TOKEN)?;
            let mut a8 = open_stream_from(PEER_A, rc8_at, TOKEN)?;
            let mut b7 = open_stream_from(peer_b, rc7_at, TOKEN)?;
            let mut b8 = open_stream_from(peer_b, rc8_at, TOKEN)?;

            assert_eq!(routes.drop_peer(None, PEER_A), 2);
            assert!(ended(&mut a7));
            assert!(ended(&mut a8));
            assert_eq!(echo(&mut b7, b"seven"), b"seven");
            assert_eq!(echo(&mut b8, b"eight"), b"eight");
            assert!(refused_from(PEER_A, rc7_at, TOKEN)?);
            assert!(refused_from(PEER_A, rc8_at, TOKEN)?);
            routes.close(7);
            routes.close(8);
            Ok(())
        });
    }

    #[test]
    fn a_dropped_peer_is_refused_for_70_seconds_then_accepted() {
        assert_eq!(DROP_REFUSAL, Duration::from_secs(70));
        retry_taken_port(|| {
            let Some((_, listen)) = stand_in() else {
                return Ok(());
            };
            let peer_b = listen;
            let now = Arc::new(Mutex::new(Instant::now()));
            let routes = routes_with_clock(listen, Arc::clone(&now));
            let (_rc7, rc7_at) = open_claimed_guest(
                &routes,
                listen,
                Key::remote_control(7),
                "env-rc-7",
                &[TOKEN],
            );
            let (_rc8, rc8_at) = open_claimed_guest(
                &routes,
                listen,
                Key::remote_control(8),
                "env-rc-8",
                &[TOKEN],
            );
            let advance = |by: Duration| *now.lock().unwrap() += by;

            assert_eq!(routes.drop_peer(Some(7), PEER_A), 0);
            assert!(refused_from(PEER_A, rc7_at, TOKEN)?, "refused at once");
            // Only that peer, and only on that Instance.
            let mut b7 = open_stream_from(peer_b, rc7_at, TOKEN)?;
            assert_eq!(echo(&mut b7, b"b"), b"b");
            let mut a8 = open_stream_from(PEER_A, rc8_at, TOKEN)?;
            assert_eq!(echo(&mut a8, b"a8"), b"a8");

            advance(DROP_REFUSAL - Duration::from_millis(1));
            assert!(
                refused_from(PEER_A, rc7_at, TOKEN)?,
                "refused until the deadline"
            );
            advance(Duration::from_millis(1));
            let mut a7 = open_stream_from(PEER_A, rc7_at, TOKEN)?;
            assert_eq!(echo(&mut a7, b"after"), b"after");

            // A drop on every Instance refuses the peer everywhere for 70 s; a later drop on one Instance runs its own
            // deadline from its own time.
            assert_eq!(routes.drop_peer(None, PEER_A), 2);
            advance(Duration::from_secs(30));
            routes.drop_peer(Some(8), PEER_A);
            advance(Duration::from_secs(39));
            assert!(refused_from(PEER_A, rc7_at, TOKEN)?);
            assert!(refused_from(PEER_A, rc8_at, TOKEN)?);
            advance(Duration::from_secs(1));
            let mut a7 = open_stream_from(PEER_A, rc7_at, TOKEN)?;
            assert_eq!(echo(&mut a7, b"seven"), b"seven");
            assert!(
                refused_from(PEER_A, rc8_at, TOKEN)?,
                "the later drop on 8 still runs"
            );
            advance(Duration::from_secs(30));
            let mut a8 = open_stream_from(PEER_A, rc8_at, TOKEN)?;
            assert_eq!(echo(&mut a8, b"eight"), b"eight");
            routes.close(7);
            routes.close(8);
            Ok(())
        });
    }

    #[test]
    fn the_drop_action_reads_its_params() {
        let routes = routes_for(Ipv4Addr::new(10, 0, 0, 1));
        let ok =
            super::super::drop_peer(&routes, &serde_json::json!({"peer_ip": "10.44.0.9"})).unwrap();
        assert_eq!(ok, serde_json::json!({"dropped": 0}));
        let ok = super::super::drop_peer(
            &routes,
            &serde_json::json!({"instance_id": 7, "peer_ip": "10.44.0.9"}),
        )
        .unwrap();
        assert_eq!(ok, serde_json::json!({"dropped": 0}));
        for params in [
            serde_json::json!({}),
            serde_json::json!({"peer_ip": "nope"}),
            serde_json::json!({"peer_ip": "::1"}),
            serde_json::json!({"peer_ip": "10.44.0.9", "instance_id": "7"}),
        ] {
            let error = super::super::drop_peer(&routes, &params).unwrap_err();
            assert_eq!(error.code(), "remote_control.params_invalid", "{params}");
        }
    }
}
