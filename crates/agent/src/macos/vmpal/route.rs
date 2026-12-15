//! The private route of each clone's Conn Server: the Mac counterpart of the Linux Instance's `conn` proxy device.
//!
//! The Gateway advertises an Instance's Conn Server at `conn.listen:conn.port`, the node's private Orbit address and the
//! port it reserved. On a Mac, VMPal's forward binds that port on loopback only (`127.0.0.1` and `::1`) and carries it to
//! the guest's 3773; the agent's own relay and turns use that forward. A [`Routes`] entry listens on the private address
//! at the same port and copies every connection's bytes to the forward and back, as the Incus proxy device does on
//! Linux. It adds nothing to the stream: the guest's Conn Server authenticates every request and socket itself, so a
//! missing, invalid or revoked session is refused there, exactly as on Linux.
//!
//! - A route is first *held*: its socket is bound on the private endpoint, which keeps every other socket off it, but it
//!   does not listen, so a connection is refused and nothing behind the forward is reachable. It is *activated*, and
//!   only then forwards, once the caller has shown that VMPal's forward reaches the Instance's own clone.
//! - The route listens only on an address the admission check accepts: in production a private IPv4 address that sits
//!   on the running Orbit tunnel's interface ([`tunnel_admit`]). It never binds a wildcard, loopback, LAN or public
//!   address, and never takes an endpoint another Instance's route or another process holds, on that address or on a
//!   wildcard.
//! - A revoke (`conn.session_revoke`) goes through the server's HTTP API, which refuses the session's new requests and
//!   closes its open sockets at once. The route forwards that close to the client: a stream the server ends is ended.
//! - [`Routes::close`] stops the listener and drops every connection it carries before it returns, so a destroyed
//!   Instance leaves no listener and no open stream, and its endpoint can be bound again at once.
//!
//! The routes run on a small runtime of their own, so the blocking order handlers can open and close them.

use std::collections::HashMap;
use std::ffi::CStr;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::runtime::Runtime;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

/// How long a connection waits for VMPal's forward to accept it.
const FORWARD_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How many connections may wait in the private listener's queue.
const BACKLOG: u32 = 128;

/// Accepts or refuses the private address a route would listen on.
pub(crate) type Admit = dyn Fn(Ipv4Addr) -> Result<(), String> + Send + Sync;

/// One Instance's route.
struct Route {
    at: SocketAddrV4,
    stage: Stage,
}

enum Stage {
    /// Bound, not listening: the endpoint is the Instance's, and every connection is refused.
    Held(TcpSocket),
    /// Listening and forwarding until `stop`.
    Active {
        stop: CancellationToken,
        task: JoinHandle<()>,
    },
}

#[derive(Default)]
struct State {
    open: HashMap<u64, Route>,
}

/// The private routes of this Mac's clones.
pub(crate) struct Routes {
    admit: Box<Admit>,
    state: Mutex<State>,
    runtime: OnceLock<Runtime>,
}

impl Routes {
    pub(crate) fn new(admit: Box<Admit>) -> Self {
        Self {
            admit,
            state: Mutex::default(),
            runtime: OnceLock::new(),
        }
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

    /// Whether a route may listen on `listen`, and no other Instance's route holds `at`.
    ///
    /// # Errors
    /// `conn.listen_unsafe` or `conn.listen_unavailable` from the admission check, or `conn.listen_conflict`.
    pub(crate) fn check(&self, instance: u64, at: SocketAddrV4) -> Result<(), String> {
        (self.admit)(*at.ip())?;
        let state = self.state();
        if let Some((holder, _)) = state
            .open
            .iter()
            .find(|(id, route)| **id != instance && route.at.port() == at.port())
        {
            return Err(format!(
                "conn.listen_conflict: instance {holder} holds port {}",
                at.port()
            ));
        }
        Ok(())
    }

    /// Holds `at` for Instance `instance` without listening: no connection reaches anything until
    /// [`Routes::activate`]. A route the Instance held before closes first; another Instance's route or another
    /// process's socket is never touched.
    ///
    /// # Errors
    /// The checks of [`Routes::check`] refuse it, or the address cannot be bound.
    pub(crate) fn hold(&self, instance: u64, at: SocketAddrV4) -> Result<(), String> {
        self.check(instance, at)?;
        self.close(instance);
        let socket = bind(at)?;
        self.state().open.insert(
            instance,
            Route {
                at,
                stage: Stage::Held(socket),
            },
        );
        Ok(())
    }

    /// Starts forwarding the endpoint Instance `instance` holds to VMPal's forward at `127.0.0.1:<port>`. Call it only
    /// once that forward is known to reach the Instance's own clone.
    ///
    /// # Errors
    /// The Instance holds no endpoint, or it cannot listen; the endpoint is released then.
    pub(crate) fn activate(&self, instance: u64) -> Result<(), String> {
        let runtime = self.runtime()?;
        let mut state = self.state();
        let Some(route) = state.open.remove(&instance) else {
            return Err(format!(
                "conn.listen_unavailable: instance {instance} holds no endpoint"
            ));
        };
        let socket = match route.stage {
            Stage::Held(socket) => socket,
            active @ Stage::Active { .. } => {
                state.open.insert(
                    instance,
                    Route {
                        at: route.at,
                        stage: active,
                    },
                );
                return Ok(());
            }
        };
        let at = route.at;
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
        let task = runtime.spawn(serve(listener, forward, stop.clone()));
        state.open.insert(
            instance,
            Route {
                at,
                stage: Stage::Active { stop, task },
            },
        );
        tracing::info!(instance, %at, "Conn private route open");
        Ok(())
    }

    /// Holds and activates at once, for a forward already known to reach the Instance's clone.
    ///
    /// # Errors
    /// As [`Routes::hold`] and [`Routes::activate`].
    pub(crate) fn open(&self, instance: u64, at: SocketAddrV4) -> Result<(), String> {
        self.hold(instance, at)?;
        self.activate(instance)
            .inspect_err(|_| self.close(instance))
    }

    /// Closes Instance `instance`'s route: the listener and every connection it carries are gone when this returns. A
    /// route that is not open is progress. Call it off the async runtime: it waits.
    pub(crate) fn close(&self, instance: u64) {
        let Some(route) = self.state().open.remove(&instance) else {
            return;
        };
        let Stage::Active { stop, task } = route.stage else {
            // A held socket is released as it drops.
            return;
        };
        stop.cancel();
        if let Some(runtime) = self.runtime.get()
            && runtime.block_on(task).is_err()
        {
            tracing::warn!(instance, "the Conn private route stopped abnormally");
        }
        tracing::info!(instance, at = %route.at, "Conn private route closed");
    }

    /// Whether Instance `instance`'s route forwards.
    #[cfg(test)]
    pub(crate) fn active(&self, instance: u64) -> bool {
        self.state()
            .open
            .get(&instance)
            .is_some_and(|route| matches!(route.stage, Stage::Active { .. }))
    }

    /// Where Instance `instance`'s route listens, when it is open.
    #[cfg(test)]
    pub(crate) fn at(&self, instance: u64) -> Option<SocketAddrV4> {
        self.state().open.get(&instance).map(|route| route.at)
    }

    /// The Instances whose routes are open.
    pub(crate) fn instances(&self) -> Vec<u64> {
        self.state().open.keys().copied().collect()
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
        (self.admit)(*at.ip())?;
        same_environment(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, at.port()),
            environment,
        )?;
        self.open(instance, at)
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
    let refuse = |e: std::io::Error| {
        let code = if e.kind() == std::io::ErrorKind::AddrInUse {
            "conn.listen_conflict"
        } else {
            "conn.listen_unavailable"
        };
        format!("{code}: cannot listen on {at}: {e}")
    };
    unclaimed_wildcard(at.port())?;
    let socket = TcpSocket::new_v4().map_err(refuse)?;
    socket.set_reuseaddr(true).map_err(refuse)?;
    socket.bind(at.into()).map_err(refuse)?;
    // Linux permits a second SO_REUSEADDR socket to listen while this one is only bound.
    #[cfg(all(test, target_os = "linux"))]
    socket.set_reuseaddr(false).map_err(refuse)?;
    Ok(socket)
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

/// Accepts connections until `stop`, then drops the listener and every connection it carries.
async fn serve(listener: TcpListener, forward: SocketAddrV4, stop: CancellationToken) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            () = stop.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((client, _)) => {
                    connections.spawn(carry(client, forward));
                }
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
    let _ = tokio::io::copy_bidirectional(&mut client, &mut guest).await;
}

/// The production admission check: `listen` must be private and sit on the interface `tunnel` names, the running Orbit
/// tunnel's.
pub(crate) fn tunnel_admit(
    tunnel: impl Fn() -> Option<String> + Send + Sync + 'static,
) -> Box<Admit> {
    Box::new(move |listen| {
        private(listen)?;
        let tunnel = tunnel().ok_or_else(|| {
            format!("conn.listen_unavailable: the Orbit network is not connected, so {listen} has no tunnel")
        })?;
        match interface_of(listen) {
            Some(interface) if interface == tunnel => Ok(()),
            Some(interface) => Err(format!(
                "conn.listen_unsafe: {listen} is on {interface}, not on the Orbit network's {tunnel}"
            )),
            None => Err(format!(
                "conn.listen_unavailable: {listen} is not an address of this Mac"
            )),
        }
    })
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

/// The interface that holds IPv4 address `addr`, when one does.
pub(crate) fn interface_of(addr: Ipv4Addr) -> Option<String> {
    interfaces()
        .into_iter()
        .find(|(_, a)| *a == addr)
        .map(|(name, _)| name)
}

/// Every IPv4 address of this host with its interface's name.
pub(crate) fn interfaces() -> Vec<(String, Ipv4Addr)> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` writes the head of a list it allocates into `list`; it is freed once below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut cursor = list;
    while !cursor.is_null() {
        // SAFETY: `cursor` is a node of the list `getifaddrs` returned, which stays valid until `freeifaddrs`.
        let entry = unsafe { &*cursor };
        cursor = entry.ifa_next;
        if entry.ifa_addr.is_null() || entry.ifa_name.is_null() {
            continue;
        }
        // SAFETY: a non-null `ifa_addr` points at a socket address whose family names its type.
        let family = i32::from(unsafe { (*entry.ifa_addr).sa_family });
        if family != libc::AF_INET {
            continue;
        }
        // SAFETY: an `AF_INET` address is a `sockaddr_in`.
        let sin = unsafe { &*entry.ifa_addr.cast::<libc::sockaddr_in>() };
        // SAFETY: `ifa_name` is a NUL-terminated string the list owns.
        let name = unsafe { CStr::from_ptr(entry.ifa_name) };
        found.push((
            name.to_string_lossy().into_owned(),
            Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)),
        ));
    }
    // SAFETY: `list` came from `getifaddrs` and is freed once.
    unsafe { libc::freeifaddrs(list) };
    found
}

#[cfg(test)]
pub(crate) mod fake {
    //! A stand-in guest Conn Server and a stand-in private address, on this machine's real sockets.

    use std::collections::HashSet;
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;

    /// A private, non-loopback IPv4 address of this host that stands in for the Orbit tunnel address, with its
    /// interface. Loopback cannot stand in: VMPal's forward holds `127.0.0.1` on the same port.
    pub(crate) fn stand_in() -> Option<(String, Ipv4Addr)> {
        let found = interfaces().into_iter().find(|(_, addr)| addr.is_private());
        if found.is_none() {
            eprintln!(
                "no private IPv4 address on this host: the route proof needs one and is skipped"
            );
        }
        found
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
            let listener = TcpListener::bind((addr, port)).expect("bind the fake guest");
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
            Self {
                forward,
                sessions,
                stopped,
                accepting: Some(accepting),
            }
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
        orbit_agent::conn_guest::http(at, "GET", path, bearer, None)
            .expect("the request is answered")
            .0
    }

    /// Opens an echo stream through `at` with `bearer`; answers the socket after the response head.
    pub(crate) fn open_stream(at: SocketAddrV4, bearer: &str) -> TcpStream {
        let mut stream = TcpStream::connect(at).expect("connect");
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

    /// Whether no connection to `at` is established: refused, or, as macOS does for a bound socket that does not listen,
    /// dropped until the timeout.
    pub(crate) fn unreachable(at: SocketAddrV4) -> bool {
        TcpStream::connect_timeout(&at.into(), Duration::from_secs(1)).is_err()
    }

    /// Whether nothing listens on `at`.
    pub(crate) fn refused(at: SocketAddrV4) -> bool {
        matches!(
            TcpStream::connect_timeout(&at.into(), Duration::from_secs(2)),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused
        )
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener as StdListener;

    use super::fake::*;
    use super::*;

    const TOKEN: &str = "token-held";

    #[test]
    fn the_route_reaches_the_guest_on_the_advertised_address_and_streams_both_ways() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let guest = FakeGuest::start("env-7", &[TOKEN]);
        let at = SocketAddrV4::new(listen, guest.forward.port());
        let routes = routes_for(listen);
        // Before the route opens, the advertised address refuses the connection, as in pilot 67.
        assert!(refused(at));
        routes.open(7, at).unwrap();
        assert_eq!(routes.at(7), Some(at));
        assert_eq!(
            orbit_agent::conn_guest::environment(at).unwrap().id,
            "env-7"
        );
        let mut stream = open_stream(at, TOKEN);
        assert_eq!(echo(&mut stream, b"first turn"), b"first turn");
        let large = vec![b'x'; 256 * 1024];
        assert_eq!(echo(&mut stream, &large), large);
        assert_eq!(echo(&mut stream, b"second turn"), b"second turn");
        // The route listens on the advertised address alone: every other address of this host refuses the port,
        // except loopback, where VMPal's forward (here the fake guest) holds it.
        for (_, other) in interfaces() {
            if other != listen && !other.is_loopback() {
                assert!(refused(SocketAddrV4::new(other, at.port())), "{other}");
            }
        }
        routes.close(7);
    }

    #[test]
    fn a_held_endpoint_refuses_connections_and_keeps_other_sockets_off_until_activated() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let guest = FakeGuest::start("env-7", &[TOKEN]);
        let at = SocketAddrV4::new(listen, guest.forward.port());
        let routes = routes_for(listen);
        routes.hold(7, at).unwrap();
        assert!(!routes.active(7));
        assert!(unreachable(at), "a held endpoint forwards nothing");
        assert!(StdListener::bind(at).is_err(), "no other socket takes it");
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
        drop(StdListener::bind(at).expect("the endpoint is free"));
        assert!(routes.activate(7).is_err(), "nothing is held any more");
    }

    #[test]
    fn the_guest_refuses_missing_invalid_and_revoked_sessions_through_the_route_and_ends_their_streams()
     {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let guest = FakeGuest::start("env-7", &[TOKEN, "token-other"]);
        let at = SocketAddrV4::new(listen, guest.forward.port());
        let routes = routes_for(listen);
        routes.open(7, at).unwrap();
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

    #[test]
    fn an_endpoint_another_instance_or_process_holds_is_refused_and_left_with_its_holder() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        let guest = FakeGuest::start("env-8", &[TOKEN]);
        let at = SocketAddrV4::new(listen, guest.forward.port());
        let routes = routes_for(listen);
        routes.open(8, at).unwrap();
        let error = routes.open(7, at).unwrap_err();
        assert!(error.starts_with("conn.listen_conflict"), "{error}");
        assert_eq!(routes.at(7), None);
        assert_eq!(routes.at(8), Some(at));
        assert_eq!(status(at, "/api/threads", Some(TOKEN)), 200);

        // A socket of another process on the private address keeps it, even with `SO_REUSEADDR` on its side.
        let holder = StdListener::bind((listen, 0)).unwrap();
        let std::net::SocketAddr::V4(taken) = holder.local_addr().unwrap() else {
            unreachable!()
        };
        let error = routes.open(9, taken).unwrap_err();
        assert!(error.starts_with("conn.listen_conflict"), "{error}");
        assert_eq!(routes.at(9), None);
        holder.set_nonblocking(true).unwrap();
        let _client = std::net::TcpStream::connect(taken).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(holder.accept().is_ok(), "the holder still accepts");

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
        let mut first = FakeGuest::start("env-7", &[TOKEN]);
        let second = FakeGuest::start("env-8", &[TOKEN]);
        let at7 = SocketAddrV4::new(listen, first.forward.port());
        let at8 = SocketAddrV4::new(listen, second.forward.port());
        let routes = routes_for(listen);
        routes.open(7, at7).unwrap();
        routes.open(8, at8).unwrap();
        assert_eq!(
            orbit_agent::conn_guest::environment(at7).unwrap().id,
            "env-7"
        );
        assert_eq!(
            orbit_agent::conn_guest::environment(at8).unwrap().id,
            "env-8"
        );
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
        assert_eq!(
            orbit_agent::conn_guest::environment(at7).unwrap().id,
            "env-7"
        );
        // A guest that is gone leaves the route refusing nothing at the listener but ending every connection.
        first.stop();
        assert!(orbit_agent::conn_guest::environment(at7).is_err());
        routes.close(7);
        routes.close(8);
        assert!(refused(at8));
    }

    #[test]
    fn a_recovered_route_opens_only_to_the_recorded_server() {
        let Some((_, listen)) = stand_in() else {
            return;
        };
        // A port nothing holds yet: the guest is still booting.
        let port = StdListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let at = SocketAddrV4::new(listen, port);
        let routes = routes_for(listen);
        assert!(routes.recover(7, at, "env-7").is_err());
        assert_eq!(routes.at(7), None);
        assert!(refused(at), "no route to a forward that does not answer");

        // Another server on the forward is not the recorded one: the route stays shut.
        let stranger = FakeGuest::start_on(Ipv4Addr::LOCALHOST, port, "env-other", &[TOKEN]);
        let error = routes.recover(7, at, "env-7").unwrap_err();
        assert!(error.starts_with("conn.environment_mismatch"), "{error}");
        assert!(refused(at));
        drop(stranger);

        let _guest = FakeGuest::start_on(Ipv4Addr::LOCALHOST, port, "env-7", &[TOKEN]);
        routes.recover(7, at, "env-7").unwrap();
        assert_eq!(routes.instances(), [7]);
        assert_eq!(status(at, "/api/threads", Some(TOKEN)), 200);
        routes.close(7);
        assert!(routes.instances().is_empty());
    }

    #[test]
    fn the_production_check_admits_only_a_private_address_on_the_orbit_tunnel() {
        for unsafe_address in [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::BROADCAST,
            Ipv4Addr::new(224, 0, 0, 1),
            Ipv4Addr::new(169, 254, 1, 1),
            Ipv4Addr::new(8, 8, 8, 8),
            Ipv4Addr::new(100, 64, 0, 1),
        ] {
            let error = tunnel_admit(|| Some("utun9".into()))(unsafe_address).unwrap_err();
            assert!(
                error.starts_with("conn.listen_unsafe"),
                "{unsafe_address}: {error}"
            );
        }
        let error = tunnel_admit(|| None)(Ipv4Addr::new(10, 44, 0, 6)).unwrap_err();
        assert!(error.starts_with("conn.listen_unavailable"), "{error}");
        // TEST-NET style private address no interface holds.
        let error =
            tunnel_admit(|| Some("utun9".into()))(Ipv4Addr::new(10, 255, 254, 253)).unwrap_err();
        assert!(error.starts_with("conn.listen_unavailable"), "{error}");

        let Some((interface, listen)) = stand_in() else {
            return;
        };
        // A LAN address is refused when it is not on the tunnel, and admitted only on the tunnel's interface.
        let error = tunnel_admit(|| Some("utun9".into()))(listen).unwrap_err();
        assert!(error.starts_with("conn.listen_unsafe"), "{error}");
        assert_eq!(
            tunnel_admit(move || Some(interface.clone()))(listen),
            Ok(())
        );

        let routes = Routes::new(tunnel_admit(|| Some("utun9".into())));
        assert!(routes.open(7, SocketAddrV4::new(listen, 41000)).is_err());
        assert!(
            routes
                .open(7, SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 41000))
                .is_err()
        );
        assert_eq!(routes.at(7), None);
    }
}
