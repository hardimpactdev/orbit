//! The WireGuard data plane: one task moves packets between the tunnel device and UDP through a `boringtun`
//! session per peer.

use std::collections::BTreeSet;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use base64::Engine as _;
use boringtun::noise::errors::WireGuardError;
use boringtun::noise::handshake::parse_handshake_anon;
use boringtun::noise::rate_limiter::RateLimiter;
use boringtun::noise::{Packet, Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use chrono::{DateTime, Utc};
use orbit_proto::lan_route::{LAN_PROBE_DEADLINE, handshake_fresh};
use tokio::net::UdpSocket;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use super::super::lan_peers::{DesiredDynamicPeer, LiveLanPeer, LivePeerStats};
use super::config::{Endpoint, WgConfig};
use super::routes::{Cidr, RouteTable};
use super::utun::TunDevice;
use super::{Resolver, SocketBinder, bind_udp, system_resolve};

/// How often the engine runs each session's timers: handshakes, rekeys and keepalives.
const TIMER_TICK: Duration = Duration::from_millis(250);

/// Handshakes a node accepts per second before it asks for cookies, as `boringtun`'s own device does.
const HANDSHAKE_RATE_LIMIT: u64 = 100;

/// A DNS endpoint is resolved again when no handshake succeeded for this long (WireGuard's reject-after time plus a
/// margin) ...
const STALE_HANDSHAKE: Duration = Duration::from_secs(135);

/// ... at most this often.
const RESOLVE_INTERVAL: Duration = Duration::from_secs(30);

/// Big enough for any IP packet plus WireGuard's overhead.
const BUF_SIZE: usize = 65_536;

/// Maximum 24-bit peer index supported by `boringtun` (`index << 8`).
const MAX_PEER_IDX: u32 = 0x00FF_FFFF;

/// Live snapshot of the running WireGuard engine, returned over [`EngineCommand::Snapshot`].
#[derive(Debug, Clone)]
pub(super) struct EngineSnapshot {
    pub elapsed: Duration,
    pub own_public_key: [u8; 32],
    pub static_keys: BTreeSet<[u8; 32]>,
    pub live_lan_peers: Vec<LiveLanPeer>,
    pub all_peers: Vec<LivePeerStats>,
}

/// Control messages sent to a running [`Engine`] without touching the packet hot path.
pub(super) enum EngineCommand {
    /// Rebinds the tunnel's UDP socket to `port` (falling back to the `.conf`'s `ListenPort` or
    /// ephemeral port when `None`), keeping all peer sessions intact and immediately sending a
    /// keepalive to static peers so the hub learns the new source port.
    RebindPort {
        port: Option<u16>,
        reply: std_mpsc::SyncSender<Result<u16, String>>,
    },
    /// Captures the current live peer table and handshake/traffic statistics.
    Snapshot {
        reply: std_mpsc::SyncSender<EngineSnapshot>,
    },
    /// Applies dynamic Cluster LAN peers without ever touching static `.conf` peers.
    ApplyLanPeers {
        desired: Vec<DesiredDynamicPeer>,
        reset_keys: BTreeSet<[u8; 32]>,
        reply: std_mpsc::SyncSender<(bool, Option<Instant>)>,
    },
}

struct Peer {
    tunn: Tunn,
    /// Stable 24-bit peer identifier encoded in `boringtun` session indices (`peer_idx << 8`).
    peer_idx: u32,
    public_key: [u8; 32],
    allowed_ips: Vec<Cidr>,
    is_dynamic: bool,
    endpoint: Option<SocketAddr>,
    host: Option<(String, u16)>,
    last_resolve: Option<Instant>,
    resolving: bool,
    last_handshake_at: Option<DateTime<Utc>>,
    /// Monotonic time since `Engine::started_at` when this peer's current probe started.
    probe_started_at: Duration,
    /// Monotonic time since `Engine::started_at` when this peer last completed a handshake.
    last_handshake_monotonic: Option<Duration>,
}

/// The data plane of one tunnel.
pub struct Engine {
    tun: TunDevice,
    own_addresses: Vec<IpAddr>,
    udp: Udp,
    peers: Vec<Peer>,
    next_peer_idx: u32,
    routes: RouteTable,
    static_private: StaticSecret,
    static_public: PublicKey,
    rate_limiter: Arc<RateLimiter>,
    resolve: Arc<Resolver>,
    bind_socket: Arc<SocketBinder>,
    started_at: Instant,
    config_listen_port: Option<u16>,
    bound_fixed_port: Option<u16>,
    control: Option<mpsc::UnboundedReceiver<EngineCommand>>,
    lan_trigger: Arc<Notify>,
    probe_confirmed: Arc<Notify>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("peers", &self.peers.len())
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// Sets up a session per peer. `endpoints` holds each peer's resolved endpoint, in config order.
    pub fn new(
        cfg: &WgConfig,
        endpoints: &[Option<SocketAddr>],
        tun: TunDevice,
        udp: UdpSocket,
    ) -> Self {
        let static_private = StaticSecret::from(*cfg.interface.private_key);
        let static_public = PublicKey::from(&static_private);
        let rate_limiter = Arc::new(RateLimiter::new(&static_public, HANDSHAKE_RATE_LIMIT));
        let peers = cfg
            .peers
            .iter()
            .enumerate()
            .map(|(index, peer)| {
                let peer_idx =
                    u32::try_from(index).expect("a config holds far fewer than 2^24 peers");
                let tunn = Tunn::new(
                    static_private.clone(),
                    PublicKey::from(peer.public_key),
                    peer.preshared_key.as_deref().copied(),
                    peer.persistent_keepalive,
                    peer_idx,
                    Some(Arc::clone(&rate_limiter)),
                );
                Peer {
                    tunn,
                    peer_idx,
                    public_key: peer.public_key,
                    allowed_ips: peer.allowed_ips.clone(),
                    is_dynamic: false,
                    endpoint: endpoints.get(index).copied().flatten(),
                    host: match &peer.endpoint {
                        Some(Endpoint::Host(host, port)) => Some((host.clone(), *port)),
                        _ => None,
                    },
                    last_resolve: None,
                    resolving: false,
                    last_handshake_at: None,
                    probe_started_at: Duration::ZERO,
                    last_handshake_monotonic: None,
                }
            })
            .collect::<Vec<_>>();
        let next_peer_idx =
            u32::try_from(peers.len()).expect("a config holds far fewer than 2^24 peers");
        let routes = RouteTable::new(peers.iter().map(|p| p.allowed_ips.as_slice()));
        Self {
            tun,
            own_addresses: cfg.interface.addresses.iter().map(|(ip, _)| *ip).collect(),
            udp: Udp {
                dual_stack: udp.local_addr().is_ok_and(|a| a.is_ipv6()),
                socket: udp,
            },
            peers,
            next_peer_idx,
            routes,
            static_private,
            static_public,
            rate_limiter,
            resolve: Arc::new(system_resolve),
            bind_socket: Arc::new(bind_udp),
            started_at: Instant::now(),
            config_listen_port: cfg.interface.listen_port,
            bound_fixed_port: cfg.interface.listen_port,
            control: None,
            lan_trigger: Arc::default(),
            probe_confirmed: Arc::default(),
        }
    }

    /// Resolves stale endpoint names with `resolve` instead of the system resolver.
    pub fn resolving_with(self, resolve: Arc<Resolver>) -> Self {
        Self { resolve, ..self }
    }

    /// Attaches a control channel for in-place UDP rebinding, live snapshots, and dynamic LAN peers.
    pub(super) fn with_control(
        self,
        control: mpsc::UnboundedReceiver<EngineCommand>,
        bound_fixed_port: Option<u16>,
        bind_socket: Arc<SocketBinder>,
        lan_trigger: Arc<Notify>,
        probe_confirmed: Arc<Notify>,
    ) -> Self {
        Self {
            control: Some(control),
            lan_trigger,
            probe_confirmed,
            bound_fixed_port,
            bind_socket,
            ..self
        }
    }

    /// Runs until `cancel` fires (`Ok`) or the tunnel device fails (`Err`).
    pub async fn run(mut self, cancel: CancellationToken) -> io::Result<()> {
        let mut tun_buf = vec![0u8; BUF_SIZE];
        let mut udp_buf = vec![0u8; BUF_SIZE];
        let mut out = vec![0u8; BUF_SIZE];
        let mut timers = tokio::time::interval(TIMER_TICK);
        timers.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut limiter_reset = tokio::time::interval(Duration::from_secs(1));
        let (resolved_tx, mut resolved_rx) = mpsc::unbounded_channel::<(u32, Option<SocketAddr>)>();

        self.contact_peers(&mut out).await;
        loop {
            tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                read = self.tun.recv(&mut tun_buf) => {
                    let n = read?;
                    self.outbound(&tun_buf[..n], &mut out).await;
                }
                received = self.udp.socket.recv_from(&mut udp_buf) => match received {
                    Ok((n, from)) => self.inbound(&udp_buf[..n], canonical(from), &mut out).await,
                    Err(err) => tracing::debug!(%err, "WireGuard UDP receive failed"),
                },
                cmd = async {
                    match self.control.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => match cmd {
                    Some(cmd) => self.handle_command(cmd, &mut out).await,
                    None => self.control = None,
                },
                _ = timers.tick() => {
                    self.tick_timers(&mut out).await;
                    self.resolve_stale(&resolved_tx);
                }
                _ = limiter_reset.tick() => self.rate_limiter.reset_count(),
                Some((peer_idx, addr)) = resolved_rx.recv() => {
                    if let Some(peer) = self.peers.iter_mut().find(|p| p.peer_idx == peer_idx) {
                        peer.resolving = false;
                        if let Some(addr) = addr {
                            peer.endpoint = Some(addr);
                        }
                    }
                }
            }
        }
    }

    fn alloc_peer_idx(&mut self) -> u32 {
        loop {
            let candidate = self.next_peer_idx;
            self.next_peer_idx = if candidate >= MAX_PEER_IDX {
                0
            } else {
                candidate + 1
            };
            if !self.peers.iter().any(|p| p.peer_idx == candidate) {
                return candidate;
            }
        }
    }

    async fn handle_command(&mut self, cmd: EngineCommand, out: &mut [u8]) {
        match cmd {
            EngineCommand::RebindPort { port, reply } => {
                let res = self.rebind_port(port, out).await;
                let _ = reply.send(res);
            }
            EngineCommand::Snapshot { reply } => {
                let _ = reply.send(self.snapshot());
            }
            EngineCommand::ApplyLanPeers {
                desired,
                reset_keys,
                reply,
            } => {
                let changed = self.apply_lan_peers(&desired, &reset_keys, out).await;
                let deadline = self
                    .peers
                    .iter()
                    .filter(|peer| peer.is_dynamic && peer.allowed_ips.is_empty())
                    .map(|peer| self.started_at + peer.probe_started_at + LAN_PROBE_DEADLINE)
                    .min();
                let _ = reply.send((changed, deadline));
            }
        }
    }

    /// Rebinds the UDP socket in place when the desired fixed port changed, keeping every peer's
    /// `Tunn` session intact, sending an immediate keepalive to static peers so the hub follows
    /// the new source port without dropping the tunnel, and re-initiating probing dynamic peers
    /// that have never completed a handshake from the new port.
    async fn rebind_port(&mut self, port: Option<u16>, out: &mut [u8]) -> Result<u16, String> {
        let target_port = port.or(self.config_listen_port);
        let current_port = self.udp.socket.local_addr().ok().map(|a| a.port());
        if (target_port == self.bound_fixed_port && target_port.is_none())
            || (target_port.is_some() && current_port == target_port)
        {
            self.bound_fixed_port = target_port;
            return Ok(current_port.unwrap_or(0));
        }
        let std_sock = (self.bind_socket)(target_port)?;
        let bound_port = std_sock.local_addr().map(|a| a.port()).unwrap_or(0);
        let dual_stack = std_sock.local_addr().is_ok_and(|a| a.is_ipv6());
        let tokio_sock =
            UdpSocket::from_std(std_sock).map_err(|e| format!("WireGuard UDP socket: {e}"))?;
        self.udp = Udp {
            socket: tokio_sock,
            dual_stack,
        };
        self.bound_fixed_port = target_port;

        self.contact_peers(out).await;
        Ok(bound_port)
    }

    /// Initiate static sessions at startup. After a rebind, send keepalives and
    /// retry outstanding probes so peers learn the new port immediately.
    async fn contact_peers(&mut self, out: &mut [u8]) {
        for peer in &mut self.peers {
            let Some(endpoint) = peer.endpoint else {
                continue;
            };
            if peer.is_dynamic {
                if peer.allowed_ips.is_empty()
                    && peer.tunn.time_since_last_handshake().is_none()
                    && let TunnResult::WriteToNetwork(datagram) =
                        peer.tunn.format_handshake_initiation(out, true)
                {
                    self.udp.send(datagram, endpoint).await;
                }
                continue;
            }
            if let TunnResult::WriteToNetwork(datagram) = peer.tunn.encapsulate(&[], out) {
                self.udp.send(datagram, endpoint).await;
            }
        }
    }

    fn snapshot(&self) -> EngineSnapshot {
        let static_keys = self
            .peers
            .iter()
            .filter(|p| !p.is_dynamic)
            .map(|p| p.public_key)
            .collect();
        let mut live_lan_peers = Vec::new();
        let mut all_peers = Vec::with_capacity(self.peers.len());
        let now = Utc::now();
        for peer in &self.peers {
            let (age, tx_bytes, rx_bytes, _, _) = peer.tunn.stats();
            let promoted_ip = if peer.is_dynamic {
                peer.allowed_ips
                    .first()
                    .and_then(|c| match (c.addr, c.prefix) {
                        (IpAddr::V4(v4), 32) => Some(v4),
                        _ => None,
                    })
            } else {
                None
            };
            if peer.is_dynamic {
                live_lan_peers.push(LiveLanPeer {
                    public_key: peer.public_key,
                    endpoint: peer.endpoint,
                    promoted_ip,
                    time_since_last_handshake: age,
                    probe_started_at: peer.probe_started_at,
                    last_handshake_monotonic: peer.last_handshake_monotonic,
                });
            }
            let last_handshake_at = peer.last_handshake_at.or_else(|| {
                age.and_then(|d| chrono::Duration::from_std(d).ok())
                    .map(|d| now - d)
            });
            all_peers.push(LivePeerStats {
                public_key_b64: base64::engine::general_purpose::STANDARD.encode(peer.public_key),
                last_handshake_at,
                rx_bytes: u64::try_from(rx_bytes).unwrap_or(u64::MAX),
                tx_bytes: u64::try_from(tx_bytes).unwrap_or(u64::MAX),
                promoted_ip,
            });
        }
        EngineSnapshot {
            elapsed: self.started_at.elapsed(),
            own_public_key: *self.static_public.as_bytes(),
            static_keys,
            live_lan_peers,
            all_peers,
        }
    }

    async fn apply_lan_peers(
        &mut self,
        desired: &[DesiredDynamicPeer],
        reset_keys: &BTreeSet<[u8; 32]>,
        out: &mut [u8],
    ) -> bool {
        let before: Vec<([u8; 32], Option<SocketAddr>, Vec<Cidr>)> = self
            .peers
            .iter()
            .filter(|p| p.is_dynamic)
            .map(|p| (p.public_key, p.endpoint, p.allowed_ips.clone()))
            .collect();

        let desired_keys: BTreeSet<[u8; 32]> = desired.iter().map(|d| d.public_key).collect();
        let static_keys: BTreeSet<[u8; 32]> = self
            .peers
            .iter()
            .filter(|p| !p.is_dynamic)
            .map(|p| p.public_key)
            .collect();
        let own_key = *self.static_public.as_bytes();

        // Record probe start BEFORE removing/resetting or adding any peers so a handshake
        // initiated by the remote side during this probe window counts.
        let probe_started_at = self.started_at.elapsed();

        // Never remove or reset static (hub) peers.
        self.peers.retain(|p| {
            !p.is_dynamic
                || (desired_keys.contains(&p.public_key) && !reset_keys.contains(&p.public_key))
        });

        let mut needs_probe: Vec<u32> = Vec::new();
        for d in desired {
            if static_keys.contains(&d.public_key) || d.public_key == own_key {
                continue;
            }
            let new_allowed: Vec<Cidr> = d
                .allowed_ip
                .map(|ip| {
                    vec![Cidr {
                        addr: IpAddr::V4(ip),
                        prefix: 32,
                    }]
                })
                .unwrap_or_default();
            if let Some(existing) = self
                .peers
                .iter_mut()
                .find(|p| p.is_dynamic && p.public_key == d.public_key)
            {
                // A confirmation plan carries other peers through unchanged. Do
                // not queue another keepalive or restart an unrelated probe.
                if existing.endpoint == Some(d.endpoint) && existing.allowed_ips == new_allowed {
                    continue;
                }
                // A plan based on a snapshot taken before expiry must not restore the /32.
                if d.allowed_ip.is_some() && existing.last_handshake_monotonic.is_none() {
                    continue;
                }
                let was_promoted = !existing.allowed_ips.is_empty();
                existing.endpoint = Some(d.endpoint);
                existing.allowed_ips = new_allowed;
                if existing.allowed_ips.is_empty() {
                    if was_promoted {
                        existing.probe_started_at = probe_started_at;
                    }
                    if existing.tunn.time_since_last_handshake().is_none() {
                        needs_probe.push(existing.peer_idx);
                    }
                }
            } else {
                let peer_idx = self.alloc_peer_idx();
                let tunn = Tunn::new(
                    self.static_private.clone(),
                    PublicKey::from(d.public_key),
                    None,
                    Some(d.keepalive),
                    peer_idx,
                    Some(Arc::clone(&self.rate_limiter)),
                );
                let probing = new_allowed.is_empty();
                self.peers.push(Peer {
                    tunn,
                    peer_idx,
                    public_key: d.public_key,
                    allowed_ips: new_allowed,
                    is_dynamic: true,
                    endpoint: Some(d.endpoint),
                    host: None,
                    last_resolve: None,
                    resolving: false,
                    last_handshake_at: None,
                    probe_started_at,
                    last_handshake_monotonic: None,
                });
                if probing {
                    needs_probe.push(peer_idx);
                }
            }
        }

        // Rebuild longest-prefix table: static peers first, dynamic `/32` peers after.
        self.routes = RouteTable::new(self.peers.iter().map(|p| p.allowed_ips.as_slice()));

        // Initiate a WireGuard handshake immediately for every probing peer (`boringtun`'s
        // persistent keepalive timer alone would not fire until 25 s, past our 10 s settle window).
        for peer_idx in needs_probe {
            if let Some(peer) = self.peers.iter_mut().find(|p| p.peer_idx == peer_idx)
                && let Some(endpoint) = peer.endpoint
                && let TunnResult::WriteToNetwork(datagram) = peer.tunn.encapsulate(&[], out)
            {
                self.udp.send(datagram, endpoint).await;
            }
        }

        let after: Vec<([u8; 32], Option<SocketAddr>, Vec<Cidr>)> = self
            .peers
            .iter()
            .filter(|p| p.is_dynamic)
            .map(|p| (p.public_key, p.endpoint, p.allowed_ips.clone()))
            .collect();
        !reset_keys.is_empty() || before != after
    }

    /// Return local traffic to the device or encrypt it for the destination's peer.
    async fn outbound(&mut self, packet: &[u8], out: &mut [u8]) {
        let Some(dst) = Tunn::dst_address(packet) else {
            return;
        };
        // macOS can send the interface's own addresses through utun under a wider hub route.
        if self.own_addresses.contains(&dst) {
            write_to_device(&self.tun, packet).await;
            return;
        }
        let Some(index) = self.routes.lookup(dst) else {
            return;
        };
        let peer = &mut self.peers[index];
        match peer.tunn.encapsulate(packet, out) {
            TunnResult::WriteToNetwork(datagram) => {
                if let Some(endpoint) = peer.endpoint {
                    self.udp.send(datagram, endpoint).await;
                }
            }
            TunnResult::Err(err) => tracing::debug!(?err, "WireGuard encapsulate failed"),
            _ => {}
        }
    }

    /// A datagram from the network: find its peer, decrypt, and pass on what the session returns.
    async fn inbound(&mut self, datagram: &[u8], from: SocketAddr, out: &mut [u8]) {
        let Ok(parsed) = Tunn::parse_incoming_packet(datagram) else {
            return;
        };
        let is_cookie_reply = matches!(parsed, Packet::PacketCookieReply(_));
        let Some(index) = self.peer_for(&parsed) else {
            return;
        };
        let peer = &mut self.peers[index];
        // Reject before decapsulation so an off-endpoint handshake cannot refresh the
        // session, count towards promotion or flush queued packets to the wrong address.
        if peer.is_dynamic && peer.endpoint != Some(from) {
            return;
        }
        let prev_handshake = peer.tunn.time_since_last_handshake();
        let mut authenticated = false;
        match peer.tunn.decapsulate(Some(from.ip()), datagram, out) {
            TunnResult::Done => {
                // Only authenticated keepalives (`PacketData`) roam; `PacketCookieReply` is not
                // peer-authenticated (it depends only on the peer's public key and `mac1`).
                authenticated = !is_cookie_reply;
            }
            TunnResult::Err(err) => {
                tracing::debug!(?err, %from, "WireGuard packet refused");
            }
            TunnResult::WriteToNetwork(reply) => {
                // A rate-limiter cookie reply is not peer-authenticated: send it back without
                // roaming `peer.endpoint` or flushing queued packets.
                let reply_is_cookie = matches!(
                    Tunn::parse_incoming_packet(reply),
                    Ok(Packet::PacketCookieReply(_))
                );
                self.udp.send(reply, from).await;
                if !is_cookie_reply && !reply_is_cookie {
                    authenticated = true;
                    // The session may hold packets that waited for the handshake.
                    while let TunnResult::WriteToNetwork(queued) =
                        peer.tunn.decapsulate(None, &[], out)
                    {
                        self.udp.send(queued, from).await;
                    }
                }
            }
            TunnResult::WriteToTunnelV4(packet, src) => {
                authenticated = true;
                deliver(&self.tun, &self.routes, index, packet, IpAddr::V4(src)).await;
            }
            TunnResult::WriteToTunnelV6(packet, src) => {
                authenticated = true;
                deliver(&self.tun, &self.routes, index, packet, IpAddr::V6(src)).await;
            }
        }
        let new_handshake = peer.tunn.time_since_last_handshake();
        if let Some(age) = new_handshake
            && prev_handshake.is_none_or(|prev| age < prev)
        {
            peer.last_handshake_at = Some(Utc::now());
            peer.last_handshake_monotonic = Some(self.started_at.elapsed());
            if peer.is_dynamic && peer.allowed_ips.is_empty() {
                self.probe_confirmed.notify_one();
            }
        }
        // Roaming: an authenticated packet moves the peer's endpoint to where it came from.
        if authenticated && !peer.is_dynamic && peer.endpoint != Some(from) {
            peer.endpoint = Some(from);
        }
    }

    /// The peer a datagram belongs to: an initiation names its sender's static key; every other message names the
    /// session index this node gave the peer.
    fn peer_for(&self, packet: &Packet<'_>) -> Option<usize> {
        match packet {
            Packet::HandshakeInit(init) => {
                let half =
                    parse_handshake_anon(&self.static_private, &self.static_public, init).ok()?;
                self.peers
                    .iter()
                    .position(|p| p.public_key == half.peer_static_public)
            }
            Packet::HandshakeResponse(p) => self.index(p.receiver_idx),
            Packet::PacketCookieReply(p) => self.index(p.receiver_idx),
            Packet::PacketData(p) => self.index(p.receiver_idx),
        }
    }

    fn index(&self, receiver_idx: u32) -> Option<usize> {
        let peer_idx = receiver_idx >> 8;
        self.peers.iter().position(|p| p.peer_idx == peer_idx)
    }

    async fn tick_timers(&mut self, out: &mut [u8]) {
        for index in 0..self.peers.len() {
            let peer = &mut self.peers[index];
            let result = peer.tunn.update_timers(out);
            let age = peer.tunn.time_since_last_handshake();
            self.check_lan_session(index, &result, age);
            match result {
                TunnResult::WriteToNetwork(datagram) => {
                    if let Some(endpoint) = self.peers[index].endpoint {
                        self.udp.send(datagram, endpoint).await;
                    }
                }
                TunnResult::Err(WireGuardError::ConnectionExpired) => {}
                TunnResult::Err(err) => tracing::debug!(?err, "WireGuard timer error"),
                _ => {}
            }
        }
    }

    fn check_lan_session(&mut self, index: usize, result: &TunnResult<'_>, age: Option<Duration>) {
        let peer = &mut self.peers[index];
        if !peer.is_dynamic || peer.allowed_ips.is_empty() {
            return;
        }
        if !matches!(result, TunnResult::Err(WireGuardError::ConnectionExpired))
            && handshake_fresh(age)
        {
            return;
        }
        peer.allowed_ips.clear();
        peer.last_handshake_monotonic = None;
        self.routes = RouteTable::new(self.peers.iter().map(|p| p.allowed_ips.as_slice()));
        self.lan_trigger.notify_one();
    }

    /// Resolves a DNS endpoint again when the peer has no address or its handshakes went stale, off the packet
    /// path.
    fn resolve_stale(&mut self, tx: &mpsc::UnboundedSender<(u32, Option<SocketAddr>)>) {
        let now = Instant::now();
        let ipv6 = self.udp.dual_stack;
        for peer in &mut self.peers {
            let Some((host, port)) = peer.host.clone() else {
                continue;
            };
            let stale = peer.endpoint.is_none()
                || peer
                    .tunn
                    .time_since_last_handshake()
                    .is_none_or(|age| age > STALE_HANDSHAKE);
            let due = peer
                .last_resolve
                .is_none_or(|at| now.duration_since(at) >= RESOLVE_INTERVAL);
            if !stale || !due || peer.resolving {
                continue;
            }
            peer.last_resolve = Some(now);
            peer.resolving = true;
            let peer_idx = peer.peer_idx;
            let tx = tx.clone();
            let resolve = Arc::clone(&self.resolve);
            // A blocking thread: the engine's runtime shuts down without waiting for it, so a stalled lookup
            // never holds up a disconnect.
            tokio::task::spawn_blocking(move || {
                let addr = resolve(&host, port)
                    .ok()
                    .and_then(|addrs| pick_address(addrs, ipv6));
                let _ = tx.send((peer_idx, addr));
            });
        }
    }
}

/// Writes a decrypted packet to the device only when `peer_index` owns `src` under global
/// longest-prefix routing; anything else is a spoofed source and is dropped.
async fn deliver(
    tun: &TunDevice,
    routes: &RouteTable,
    peer_index: usize,
    packet: &[u8],
    src: IpAddr,
) {
    if routes.lookup(src) != Some(peer_index) {
        tracing::debug!(
            %src,
            peer_index,
            "dropped a packet whose source is not owned by this peer"
        );
        return;
    }
    write_to_device(tun, packet).await;
}

async fn write_to_device(tun: &TunDevice, packet: &[u8]) {
    if let Err(err) = tun.send(packet).await {
        tracing::debug!(%err, "tunnel device write failed");
    }
}

/// The tunnel's UDP socket, and whether it is dual-stack.
struct Udp {
    socket: UdpSocket,
    dual_stack: bool,
}

impl Udp {
    async fn send(&self, datagram: &[u8], to: SocketAddr) {
        let to = match to {
            // A dual-stack socket reaches IPv4 peers at their mapped address.
            SocketAddr::V4(v4) if self.dual_stack => {
                SocketAddr::new(IpAddr::V6(v4.ip().to_ipv6_mapped()), v4.port())
            }
            _ => to,
        };
        if let Err(err) = self.socket.send_to(datagram, to).await {
            tracing::debug!(%err, %to, "WireGuard UDP send failed");
        }
    }
}

/// An IPv4-mapped IPv6 source as the IPv4 address it is.
fn canonical(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

/// The first resolved address the socket can reach: IPv4 first, as `wg` prefers, then IPv6 on a dual-stack socket.
pub fn pick_address(addrs: impl IntoIterator<Item = SocketAddr>, ipv6: bool) -> Option<SocketAddr> {
    let addrs: Vec<SocketAddr> = addrs.into_iter().collect();
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| addrs.iter().find(|a| ipv6 && a.is_ipv6()))
        .copied()
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::config::parse_config;
    use super::super::config::tests::{KEY_A, KEY_B, KEY_C};
    use super::super::sysnet;
    use super::super::utun::{ChannelTun, UTUN_HEADER};
    use super::*;

    fn handshook_after_probe(peer: &LiveLanPeer) -> bool {
        peer.last_handshake_monotonic
            .is_some_and(|at| at >= peer.probe_started_at)
    }

    fn decode_key(b64: &str) -> [u8; 32] {
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap()
            .try_into()
            .unwrap()
    }

    fn public_b64(private_b64: &str) -> String {
        let public = PublicKey::from(&StaticSecret::from(decode_key(private_b64)));
        base64::engine::general_purpose::STANDARD.encode(public.as_bytes())
    }

    fn ipv4_packet(src: [u8; 4], dst: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let total = u16::try_from(20 + payload.len()).unwrap();
        let mut p = vec![0x45, 0, 0, 0, 0, 0, 0x40, 0, 64, 17, 0, 0];
        p[2..4].copy_from_slice(&total.to_be_bytes());
        p.extend_from_slice(&src);
        p.extend_from_slice(&dst);
        p.extend_from_slice(payload);
        p
    }

    fn channel_tun() -> (TunDevice, mpsc::Sender<Vec<u8>>, mpsc::Receiver<Vec<u8>>) {
        let (in_tx, in_rx) = mpsc::channel(16);
        let (out_tx, out_rx) = mpsc::channel(16);
        let tun = TunDevice::Channel(ChannelTun {
            inbound: in_rx,
            outbound: out_tx,
        });
        (tun, in_tx, out_rx)
    }

    const LAN_DEST: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 44, 0, 10));

    struct LanHarness {
        engine: Engine,
        hub: UdpSocket,
        lan: UdpSocket,
        desired: DesiredDynamicPeer,
        out: Vec<u8>,
    }

    async fn receive(socket: &UdpSocket) -> Vec<u8> {
        receive_from(socket).await.0
    }

    pub(in crate::macos::wireguard) async fn receive_from(
        socket: &UdpSocket,
    ) -> (Vec<u8>, SocketAddr) {
        let mut buf = vec![0; BUF_SIZE];
        let (n, from) = tokio::time::timeout(Duration::from_secs(3), socket.recv_from(&mut buf))
            .await
            .expect("loopback datagram")
            .unwrap();
        buf.truncate(n);
        (buf, from)
    }

    pub(in crate::macos::wireguard) async fn answer_lan_probe(
        socket: &UdpSocket,
        key: &str,
    ) -> SocketAddr {
        let (init, mac) = receive_from(socket).await;
        let mut peer = remote(key);
        let mut out = vec![0; BUF_SIZE];
        let TunnResult::WriteToNetwork(response) = peer.decapsulate(None, &init, &mut out) else {
            panic!("expected response to LAN probe");
        };
        socket.send_to(response, mac).await.unwrap();
        let confirmation = receive(socket).await;
        assert!(matches!(
            peer.decapsulate(None, &confirmation, &mut out),
            TunnResult::Done
        ));
        mac
    }

    fn remote(key: &str) -> Tunn {
        Tunn::new(
            StaticSecret::from(decode_key(key)),
            PublicKey::from(decode_key(&public_b64(KEY_A))),
            None,
            None,
            0,
            None,
        )
    }

    impl LanHarness {
        async fn probing() -> Self {
            let hub = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let lan = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let addr = hub.local_addr().unwrap();
            let cfg = parse_config(&format!(
                "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.6/32\n\
                 [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.0/24\nEndpoint = {addr}\n",
                public_b64(KEY_B)
            ))
            .unwrap();
            let mut engine = Engine::new(&cfg, &[Some(addr)], channel_tun().0, udp);
            let desired = DesiredDynamicPeer {
                public_key: decode_key(&public_b64(KEY_C)),
                endpoint: lan.local_addr().unwrap(),
                keepalive: 25,
                allowed_ip: None,
            };
            let mut out = vec![0; BUF_SIZE];
            engine
                .apply_lan_peers(std::slice::from_ref(&desired), &BTreeSet::new(), &mut out)
                .await;
            Self {
                engine,
                hub,
                lan,
                desired,
                out,
            }
        }

        async fn promote(&mut self) {
            let init = receive(&self.lan).await;
            let mut buf = vec![0; BUF_SIZE];
            let mut peer = remote(KEY_C);
            let TunnResult::WriteToNetwork(response) = peer.decapsulate(None, &init, &mut buf)
            else {
                panic!("expected response to LAN probe");
            };
            self.engine
                .inbound(response, self.desired.endpoint, &mut self.out)
                .await;
            assert!(handshook_after_probe(
                &self.engine.snapshot().live_lan_peers[0]
            ));
            // Drain the handshake confirmation and the queued probe keepalive.
            receive(&self.lan).await;
            receive(&self.lan).await;
            self.desired.allowed_ip = Some("10.44.0.10".parse().unwrap());
            self.engine
                .apply_lan_peers(
                    std::slice::from_ref(&self.desired),
                    &BTreeSet::new(),
                    &mut self.out,
                )
                .await;
            assert_eq!(self.engine.routes.lookup(LAN_DEST), Some(1));
        }

        fn expire(&mut self, index: usize) {
            self.engine.check_lan_session(
                index,
                &TunnResult::Err(WireGuardError::ConnectionExpired),
                Some(Duration::ZERO),
            );
        }
    }

    fn dual_stack_config(endpoint: SocketAddr) -> WgConfig {
        parse_config(&format!(
            "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.6/24, fd44::6/64\n\
             [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.0/16, fd44::/64\nEndpoint = {endpoint}\n",
            public_b64(KEY_B)
        ))
        .unwrap()
    }

    async fn engine_with_hub() -> (Engine, UdpSocket, mpsc::Receiver<Vec<u8>>) {
        let hub = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = hub.local_addr().unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (tun, _, device) = channel_tun();
        let engine = Engine::new(&dual_stack_config(addr), &[Some(addr)], tun, udp);
        (engine, hub, device)
    }

    async fn assert_local_delivery(packet: &[u8]) {
        let (mut engine, hub, mut device) = engine_with_hub().await;
        let mut out = vec![0; BUF_SIZE];
        engine.outbound(packet, &mut out).await;
        let frame = device.try_recv().expect("packet returned to the device");
        assert_eq!(&frame[UTUN_HEADER..], packet);
        // Check the nonblocking socket directly, independent of Tokio readiness notifications.
        let hub = hub.into_std().unwrap();
        assert_eq!(
            hub.recv_from(&mut out).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[tokio::test]
    async fn own_address_ipv4_packet_returns_to_device_and_never_reaches_a_peer() {
        let packet = ipv4_packet([10, 44, 0, 6], [10, 44, 0, 6], b"local");
        assert_local_delivery(&packet).await;
    }

    #[tokio::test]
    async fn own_address_ipv6_packet_returns_to_device() {
        let mut packet = vec![0x60, 0, 0, 0, 0, 0, 59, 64]; // IPv6, no next header
        let own = "fd44::6".parse::<std::net::Ipv6Addr>().unwrap();
        packet.extend_from_slice(&own.octets());
        packet.extend_from_slice(&own.octets());
        assert_local_delivery(&packet).await;
    }

    #[tokio::test]
    async fn own_address_other_destinations_still_reach_their_peer() {
        let (mut engine, hub, mut device) = engine_with_hub().await;
        let packet = ipv4_packet([10, 44, 0, 6], [10, 44, 0, 9], b"via hub");
        let mut out = vec![0; BUF_SIZE];
        engine.outbound(&packet, &mut out).await;
        assert_hub_receives(&mut engine, &hub, &mut out, &packet).await;
        assert_eq!(device.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    }

    #[test]
    fn own_address_up_plan_adds_no_route_for_own_address() {
        let cfg = dual_stack_config("203.0.113.7:51820".parse().unwrap());
        let plan = sysnet::up_plan(&cfg, "utun7", &[]);
        let routes: Vec<_> = plan
            .iter()
            .filter(|step| step.up.program == sysnet::ROUTE)
            .map(|step| step.up.to_string())
            .collect();
        let undo: Vec<_> = plan
            .iter()
            .filter_map(|step| step.undo.as_ref())
            .map(ToString::to_string)
            .collect();
        // ifconfig already installs the connected IPv6 prefix.
        assert_eq!(
            routes,
            ["/sbin/route -q -n add -inet 10.44.0.0/16 -interface utun7"]
        );
        assert_eq!(
            undo,
            ["/sbin/route -q -n delete -inet 10.44.0.0/16 -interface utun7"]
        );
    }

    async fn assert_hub_receives(
        engine: &mut Engine,
        socket: &UdpSocket,
        out: &mut [u8],
        packet: &[u8],
    ) {
        let mut hub = remote(KEY_B);
        let mut buf = vec![0; BUF_SIZE];
        let init = receive(socket).await;
        let TunnResult::WriteToNetwork(response) = hub.decapsulate(None, &init, &mut buf) else {
            panic!("expected hub handshake");
        };
        engine
            .inbound(response, socket.local_addr().unwrap(), out)
            .await;
        let confirmation = receive(socket).await;
        assert!(matches!(
            hub.decapsulate(None, &confirmation, &mut buf),
            TunnResult::Done
        ));
        let encrypted = receive(socket).await;
        let TunnResult::WriteToTunnelV4(received, _) = hub.decapsulate(None, &encrypted, &mut buf)
        else {
            panic!("hub did not decrypt the packet");
        };
        assert_eq!(received, packet);
    }

    #[tokio::test]
    async fn lan_expiry_demotes_promoted_peer_on_connection_expired() {
        let mut h = LanHarness::probing().await;
        h.promote().await;
        h.expire(1);
        assert_eq!(h.engine.snapshot().live_lan_peers[0].promoted_ip, None);
        let packet = ipv4_packet([10, 44, 0, 6], [10, 44, 0, 10], b"via hub");
        h.engine.outbound(&packet, &mut h.out).await;
        assert_hub_receives(&mut h.engine, &h.hub, &mut h.out, &packet).await;
    }

    #[tokio::test]
    async fn lan_expiry_demotes_on_stale_handshake() {
        let mut h = LanHarness::probing().await;
        h.promote().await;
        h.engine
            .check_lan_session(1, &TunnResult::Done, Some(Duration::from_secs(180)));
        assert_eq!(h.engine.routes.lookup(LAN_DEST), Some(1));
        h.engine
            .check_lan_session(1, &TunnResult::Done, Some(Duration::from_secs(181)));
        assert_eq!(h.engine.routes.lookup(LAN_DEST), Some(0));
    }

    #[tokio::test]
    async fn lan_expiry_wakes_controller_once_and_reprobe_recovers() {
        use futures::FutureExt as _;
        let mut h = LanHarness::probing().await;
        h.promote().await;
        h.expire(1);
        assert_eq!(h.engine.lan_trigger.notified().now_or_never(), Some(()));
        // A settle pass already in flight cannot undo the demotion.
        h.engine
            .apply_lan_peers(
                std::slice::from_ref(&h.desired),
                &BTreeSet::new(),
                &mut h.out,
            )
            .await;
        assert_eq!(h.engine.routes.lookup(LAN_DEST), Some(0));
        h.expire(1);
        assert_eq!(h.engine.lan_trigger.notified().now_or_never(), None);
        h.desired.allowed_ip = None;
        h.engine
            .apply_lan_peers(
                std::slice::from_ref(&h.desired),
                &BTreeSet::from([h.desired.public_key]),
                &mut h.out,
            )
            .await;
        h.promote().await;
    }

    #[tokio::test]
    async fn lan_expiry_never_touches_hub_peer() {
        use futures::FutureExt as _;
        let mut h = LanHarness::probing().await;
        h.promote().await;
        let mut hub = remote(KEY_B);
        let mut buf = vec![0; BUF_SIZE];
        let TunnResult::WriteToNetwork(init) = hub.format_handshake_initiation(&mut buf, false)
        else {
            panic!("expected hub initiation");
        };
        let roamed = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        h.engine
            .inbound(init, roamed.local_addr().unwrap(), &mut h.out)
            .await;
        let response = receive(&roamed).await;
        let TunnResult::WriteToNetwork(confirmation) = hub.decapsulate(None, &response, &mut buf)
        else {
            panic!("expected hub confirmation");
        };
        h.engine
            .inbound(confirmation, roamed.local_addr().unwrap(), &mut h.out)
            .await;
        let before = h.engine.snapshot().all_peers[0].clone();
        assert!(before.last_handshake_at.is_some());
        h.expire(0);
        h.engine
            .check_lan_session(0, &TunnResult::Done, Some(Duration::from_secs(181)));
        assert_eq!(h.engine.snapshot().all_peers[0], before);
        assert_eq!(
            h.engine.peers[0].endpoint,
            Some(roamed.local_addr().unwrap())
        );
        assert_eq!(
            h.engine.routes.lookup("10.44.0.1".parse().unwrap()),
            Some(0)
        );
        assert_eq!(h.engine.routes.lookup(LAN_DEST), Some(1));
        assert_eq!(h.engine.lan_trigger.notified().now_or_never(), None);
    }

    #[tokio::test]
    async fn lan_source_dynamic_peer_endpoint_does_not_roam() {
        let mut h = LanHarness::probing().await;
        h.promote().await;
        let mut peer = remote(KEY_C);
        let mut buf = vec![0; BUF_SIZE];
        let TunnResult::WriteToNetwork(init) = peer.format_handshake_initiation(&mut buf, false)
        else {
            panic!("expected LAN initiation");
        };
        h.engine
            .inbound(init, h.hub.local_addr().unwrap(), &mut h.out)
            .await;
        assert_eq!(h.engine.peers[1].endpoint, Some(h.desired.endpoint));
    }

    #[tokio::test]
    async fn lan_source_other_endpoint_never_promotes() {
        let mut h = LanHarness::probing().await;
        let init = receive(&h.lan).await;
        let mut buf = vec![0; BUF_SIZE];
        let mut peer = remote(KEY_C);
        let TunnResult::WriteToNetwork(response) = peer.decapsulate(None, &init, &mut buf) else {
            panic!("expected valid LAN response");
        };
        h.engine
            .inbound(response, h.hub.local_addr().unwrap(), &mut h.out)
            .await;
        let live = &h.engine.snapshot().live_lan_peers[0];
        assert!(!handshook_after_probe(live));
        assert_eq!(live.time_since_last_handshake, None);
        assert_eq!(h.engine.routes.lookup(LAN_DEST), Some(0));
        h.engine
            .inbound(response, h.desired.endpoint, &mut h.out)
            .await;
        assert!(handshook_after_probe(
            &h.engine.snapshot().live_lan_peers[0]
        ));
    }

    #[tokio::test]
    async fn handshake_response_flood_and_forged_cookie_reply_do_not_hijack_endpoint() {
        let victim_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let attacker_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let attacker_addr = attacker_udp.local_addr().unwrap();
        let legit_addr: SocketAddr = "198.51.100.10:51820".parse().unwrap();

        let cfg = parse_config(&format!(
            "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.1/32\n\
             [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.2/32\nEndpoint = {legit_addr}\n",
            public_b64(KEY_B)
        ))
        .unwrap();
        let (tun, _in_tx, _out_rx) = channel_tun();
        let mut engine = Engine::new(&cfg, &[Some(legit_addr)], tun, victim_udp);

        // Queue a packet and emit a HandshakeInit from victim -> peer 0 so the session holds
        // both a pending handshake (with `last_mac1`) and a queued packet.
        let mut init_buf = vec![0u8; BUF_SIZE];
        let ping = ipv4_packet([10, 44, 0, 1], [10, 44, 0, 2], b"secret");
        let init_packet = match engine.peers[0].tunn.encapsulate(&ping, &mut init_buf) {
            TunnResult::WriteToNetwork(p) => p.to_vec(),
            other => panic!("expected HandshakeInit, got {other:?}"),
        };

        // Attack 1: Forged PacketCookieReply crafted using only peer 0's public key.
        let peer0_pub = PublicKey::from(&StaticSecret::from(decode_key(KEY_B)));
        let cookie_forger = RateLimiter::new(&peer0_pub, 0);
        let mut forged_cookie_buf = vec![0u8; BUF_SIZE];
        let forged_cookie = match cookie_forger.verify_packet(
            Some("127.0.0.1".parse().unwrap()),
            &init_packet,
            &mut forged_cookie_buf,
        ) {
            Err(TunnResult::WriteToNetwork(cookie)) => cookie.to_vec(),
            other => panic!("expected forged PacketCookieReply, got {other:?}"),
        };

        let mut out = vec![0u8; BUF_SIZE];
        engine
            .inbound(&forged_cookie, attacker_addr, &mut out)
            .await;
        // Prove Tunn accepted the forged cookie (`TunnResult::Done`, non-zero mac2 on resend).
        let mut resend_buf = vec![0u8; BUF_SIZE];
        let resend = match engine.peers[0]
            .tunn
            .format_handshake_initiation(&mut resend_buf, true)
        {
            TunnResult::WriteToNetwork(p) => p.to_vec(),
            other => panic!("expected HandshakeInit resend, got {other:?}"),
        };
        assert_ne!(
            &resend[resend.len() - 16..],
            &[0u8; 16],
            "forged cookie reply was accepted by Tunn"
        );
        assert_eq!(
            engine.peers[0].endpoint,
            Some(legit_addr),
            "PacketCookieReply must never roam peer.endpoint"
        );

        // Attack 2: Flood > HANDSHAKE_RATE_LIMIT crafted HandshakeResponse packets with valid mac1.
        let victim_priv = StaticSecret::from(decode_key(KEY_A));
        let victim_pub = PublicKey::from(&victim_priv);
        let attacker_priv = StaticSecret::from(decode_key(KEY_C));
        let attacker_pub = PublicKey::from(&attacker_priv);
        let mut helper_victim = Tunn::new(victim_priv, attacker_pub, None, None, 0, None);
        let mut helper_attacker = Tunn::new(attacker_priv, victim_pub, None, None, 1, None);
        let mut tmp = vec![0u8; BUF_SIZE];
        let fake_init = match helper_victim.format_handshake_initiation(&mut tmp, false) {
            TunnResult::WriteToNetwork(p) => p.to_vec(),
            other => panic!("expected init, got {other:?}"),
        };
        let crafted_resp = match helper_attacker.decapsulate(None, &fake_init, &mut tmp) {
            TunnResult::WriteToNetwork(p) => p.to_vec(),
            other => panic!("expected HandshakeResponse, got {other:?}"),
        };

        for _ in 0..=(HANDSHAKE_RATE_LIMIT + 5) {
            engine.inbound(&crafted_resp, attacker_addr, &mut out).await;
        }
        assert_eq!(
            engine.peers[0].endpoint,
            Some(legit_addr),
            "HandshakeResponse flood must never hijack peer.endpoint"
        );

        // Rate limiter sent cookie replies and never flushed queued packets to the attacker.
        let mut recv_buf = vec![0u8; BUF_SIZE];
        let mut cookie_count = 0usize;
        while let Ok(Ok((n, _))) = tokio::time::timeout(
            Duration::from_millis(50),
            attacker_udp.recv_from(&mut recv_buf),
        )
        .await
        {
            assert!(
                matches!(
                    Tunn::parse_incoming_packet(&recv_buf[..n]),
                    Ok(Packet::PacketCookieReply(_))
                ),
                "unexpected non-cookie packet sent to attacker"
            );
            cookie_count += 1;
        }
        assert!(
            cookie_count >= 5,
            "expected rate-limiter cookie replies, got {cookie_count}"
        );
    }

    #[tokio::test]
    async fn deliver_drops_packet_from_broader_peer_spoofing_more_specific_peer_ip() {
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let cfg = parse_config(&format!(
            "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.1/32\n\
             [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.0/16\n\
             [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.2/32\n",
            public_b64(KEY_B),
            public_b64(KEY_C),
        ))
        .unwrap();
        let (tun, _in_tx, mut out_rx) = channel_tun();
        let engine = Engine::new(&cfg, &[None, None], tun, udp);

        // Peer 0 (`10.44.0.0/16`) spoofs peer 1's more-specific source IP `10.44.0.2`: dropped.
        let spoofed = ipv4_packet([10, 44, 0, 2], [10, 44, 0, 1], b"spoofed");
        deliver(
            &engine.tun,
            &engine.routes,
            0,
            &spoofed,
            IpAddr::from([10, 44, 0, 2]),
        )
        .await;
        assert!(
            out_rx.try_recv().is_err(),
            "broader peer must not deliver packets claiming a more-specific peer's source IP"
        );

        // Peer 0 sending from its own unshadowed IP `10.44.0.3`: delivered.
        let own = ipv4_packet([10, 44, 0, 3], [10, 44, 0, 1], b"from-peer-0");
        deliver(
            &engine.tun,
            &engine.routes,
            0,
            &own,
            IpAddr::from([10, 44, 0, 3]),
        )
        .await;
        assert_eq!(&out_rx.try_recv().unwrap()[4..], own.as_slice());

        // Peer 1 (`10.44.0.2/32`) sending from `10.44.0.2`: delivered.
        let legit = ipv4_packet([10, 44, 0, 2], [10, 44, 0, 1], b"from-peer-1");
        deliver(
            &engine.tun,
            &engine.routes,
            1,
            &legit,
            IpAddr::from([10, 44, 0, 2]),
        )
        .await;
        assert_eq!(&out_rx.try_recv().unwrap()[4..], legit.as_slice());
    }

    #[tokio::test]
    async fn rebind_port_reinitiates_only_probing_unhandshook_dynamic_peers_and_keeps_hub_unchanged()
     {
        let hub_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let hub_addr = hub_udp.local_addr().unwrap();
        let probing_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let probing_addr = probing_udp.local_addr().unwrap();
        let handshook_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let handshook_addr = handshook_udp.local_addr().unwrap();
        let engine_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        let cfg = parse_config(&format!(
            "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.6/32\n\
             [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.0/24\nEndpoint = {hub_addr}\nPersistentKeepalive = 25\n",
            public_b64(KEY_B),
        ))
        .unwrap();
        let (tun, _in_tx, mut out_rx) = channel_tun();
        let mut engine = Engine::new(&cfg, &[Some(hub_addr)], tun, engine_udp);

        // Complete an in-memory handshake + IPv4 packet with the static hub peer so it has an
        // established session and non-zero rx_bytes/tx_bytes.
        let my_pub = PublicKey::from(&StaticSecret::from(decode_key(KEY_A)));
        let mut hub_tunn = Tunn::new(
            StaticSecret::from(decode_key(KEY_B)),
            my_pub,
            None,
            None,
            0,
            None,
        );
        let mut buf = vec![0u8; BUF_SIZE];
        let mut out = vec![0u8; BUF_SIZE];
        let init = match engine.peers[0]
            .tunn
            .format_handshake_initiation(&mut buf, false)
        {
            TunnResult::WriteToNetwork(p) => p.to_vec(),
            other => panic!("expected hub HandshakeInit, got {other:?}"),
        };
        let resp = match hub_tunn.decapsulate(None, &init, &mut buf) {
            TunnResult::WriteToNetwork(p) => p.to_vec(),
            other => panic!("expected hub HandshakeResponse, got {other:?}"),
        };
        engine.inbound(&resp, hub_addr, &mut out).await;
        // Drain the keepalive sent to hub_udp and feed it to hub_tunn to finish hub's responder session.
        let mut recv_buf = vec![0u8; BUF_SIZE];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), hub_udp.recv_from(&mut recv_buf))
            .await
            .unwrap()
            .unwrap();
        let _ = hub_tunn.decapsulate(None, &recv_buf[..n], &mut buf);

        // Exchange one real IPv4 payload each way with hub so stats have non-zero rx/tx bytes.
        let hub_to_mac = ipv4_packet([10, 44, 0, 1], [10, 44, 0, 6], b"hub-rx");
        let enc_hub = match hub_tunn.encapsulate(&hub_to_mac, &mut buf) {
            TunnResult::WriteToNetwork(p) => p.to_vec(),
            other => panic!("expected hub data packet, got {other:?}"),
        };
        engine.inbound(&enc_hub, hub_addr, &mut out).await;
        assert_eq!(&out_rx.try_recv().unwrap()[4..], hub_to_mac.as_slice());

        let mac_to_hub = ipv4_packet([10, 44, 0, 6], [10, 44, 0, 1], b"hub-tx");
        engine.outbound(&mac_to_hub, &mut out).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), hub_udp.recv_from(&mut recv_buf))
            .await
            .unwrap()
            .unwrap();

        let hub_stats_before = engine
            .snapshot()
            .all_peers
            .into_iter()
            .find(|p| p.public_key_b64 == public_b64(KEY_B))
            .unwrap();
        assert!(hub_stats_before.rx_bytes > 0);
        assert!(hub_stats_before.tx_bytes > 0);

        // Add two dynamic peers: one probing without a handshake, and one that completes a handshake.
        let probing_pub = *PublicKey::from(&StaticSecret::from(decode_key(KEY_C))).as_bytes();
        let handshook_priv = StaticSecret::from([0x42u8; 32]);
        let handshook_pub = *PublicKey::from(&handshook_priv).as_bytes();
        let before_apply = engine.started_at.elapsed();
        engine
            .apply_lan_peers(
                &[
                    DesiredDynamicPeer {
                        public_key: probing_pub,
                        endpoint: probing_addr,
                        keepalive: 25,
                        allowed_ip: None,
                    },
                    DesiredDynamicPeer {
                        public_key: handshook_pub,
                        endpoint: handshook_addr,
                        keepalive: 25,
                        allowed_ip: None,
                    },
                ],
                &BTreeSet::new(),
                &mut out,
            )
            .await;
        let after_apply = engine.started_at.elapsed();

        // Both new peers recorded probe_started_at before being added (within [before_apply, after_apply]).
        for key in [probing_pub, handshook_pub] {
            let p = engine.peers.iter().find(|p| p.public_key == key).unwrap();
            assert!(p.probe_started_at >= before_apply && p.probe_started_at <= after_apply);
        }

        // Drain the initial HandshakeInits from the old ephemeral port.
        let (n1, _) =
            tokio::time::timeout(Duration::from_secs(2), probing_udp.recv_from(&mut recv_buf))
                .await
                .unwrap()
                .unwrap();
        assert!(matches!(
            Tunn::parse_incoming_packet(&recv_buf[..n1]),
            Ok(Packet::HandshakeInit(_))
        ));
        let (n2, _) = tokio::time::timeout(
            Duration::from_secs(2),
            handshook_udp.recv_from(&mut recv_buf),
        )
        .await
        .unwrap()
        .unwrap();
        let handshook_init = recv_buf[..n2].to_vec();

        // Complete the handshake for `handshook_pub` so it has an established session.
        let mut handshook_tunn = Tunn::new(handshook_priv, my_pub, None, None, 1, None);
        let handshook_resp = match handshook_tunn.decapsulate(None, &handshook_init, &mut buf) {
            TunnResult::WriteToNetwork(p) => p.to_vec(),
            other => panic!("expected dynamic HandshakeResponse, got {other:?}"),
        };
        engine
            .inbound(&handshook_resp, handshook_addr, &mut out)
            .await;
        assert!(
            engine
                .peers
                .iter()
                .find(|p| p.public_key == handshook_pub)
                .unwrap()
                .tunn
                .time_since_last_handshake()
                .is_some(),
            "dynamic peer must have an established handshake before rebind"
        );
        // Drain every packet flushed to handshook_udp on handshake completion (both the
        // HandshakeResponse keepalive and the queued empty probe packet).
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            handshook_udp.recv_from(&mut recv_buf),
        )
        .await
        .unwrap()
        .unwrap();
        while let Ok(Ok(_)) = tokio::time::timeout(
            Duration::from_millis(25),
            handshook_udp.recv_from(&mut recv_buf),
        )
        .await
        {}

        // Rebinding to the port the socket already holds (even when `bound_fixed_port` was `None`)
        // must skip the bind rather than failing with EADDRINUSE.
        let already_bound = engine.udp.socket.local_addr().unwrap().port();
        assert_eq!(
            engine
                .rebind_port(Some(already_bound), &mut out)
                .await
                .unwrap(),
            already_bound
        );
        assert_eq!(engine.bound_fixed_port, Some(already_bound));
        engine.bound_fixed_port = None;

        // Rebind to a new fixed port.
        let new_port = {
            let probe_sock = std::net::UdpSocket::bind((std::net::Ipv6Addr::UNSPECIFIED, 0))
                .or_else(|_| std::net::UdpSocket::bind("127.0.0.1:0"))
                .unwrap();
            probe_sock.local_addr().unwrap().port()
        };
        let bound = engine.rebind_port(Some(new_port), &mut out).await.unwrap();
        assert_eq!(bound, new_port);

        // 1. Static hub peer receives an encrypted keepalive (PacketData), NOT a HandshakeInit,
        //    and its reported stats stay unchanged.
        let (hn, hfrom) =
            tokio::time::timeout(Duration::from_secs(2), hub_udp.recv_from(&mut recv_buf))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(canonical(hfrom).port(), new_port);
        assert!(
            matches!(
                Tunn::parse_incoming_packet(&recv_buf[..hn]),
                Ok(Packet::PacketData(_))
            ),
            "hub peer must receive a keepalive data packet on rebind, never a forced HandshakeInit"
        );
        let hub_stats_after = engine
            .snapshot()
            .all_peers
            .into_iter()
            .find(|p| p.public_key_b64 == public_b64(KEY_B))
            .unwrap();
        assert_eq!(hub_stats_after.rx_bytes, hub_stats_before.rx_bytes);
        assert_eq!(hub_stats_after.tx_bytes, hub_stats_before.tx_bytes);

        // 2. Probing unhandshook dynamic peer receives a fresh HandshakeInit from `new_port`.
        let (pn, pfrom) =
            tokio::time::timeout(Duration::from_secs(2), probing_udp.recv_from(&mut recv_buf))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(canonical(pfrom).port(), new_port);
        assert!(
            matches!(
                Tunn::parse_incoming_packet(&recv_buf[..pn]),
                Ok(Packet::HandshakeInit(_))
            ),
            "probing unhandshook dynamic peer must be re-initiated from the rebound port"
        );

        // 3. Dynamic peer that already completed a handshake is NOT re-initiated.
        let extra = tokio::time::timeout(
            Duration::from_millis(75),
            handshook_udp.recv_from(&mut recv_buf),
        )
        .await;
        assert!(
            extra.is_err(),
            "dynamic peer with an existing handshake must not be re-initiated on rebind"
        );
    }
}
