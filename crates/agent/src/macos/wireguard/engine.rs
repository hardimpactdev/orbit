//! The WireGuard data plane: one task moves packets between the tunnel device and UDP through a `boringtun`
//! session per peer.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use boringtun::noise::errors::WireGuardError;
use boringtun::noise::handshake::parse_handshake_anon;
use boringtun::noise::rate_limiter::RateLimiter;
use boringtun::noise::{Packet, Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::config::{Endpoint, WgConfig};
use super::routes::{Cidr, RouteTable};
use super::utun::TunDevice;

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

struct Peer {
    tunn: Tunn,
    public_key: [u8; 32],
    allowed: Vec<Cidr>,
    endpoint: Option<SocketAddr>,
    host: Option<(String, u16)>,
    last_resolve: Option<Instant>,
    resolving: bool,
}

/// The data plane of one tunnel.
pub struct Engine {
    tun: TunDevice,
    udp: Udp,
    peers: Vec<Peer>,
    routes: RouteTable,
    static_private: StaticSecret,
    static_public: PublicKey,
    rate_limiter: Arc<RateLimiter>,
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
                let tunn = Tunn::new(
                    static_private.clone(),
                    PublicKey::from(peer.public_key),
                    peer.preshared_key.as_deref().copied(),
                    peer.persistent_keepalive,
                    u32::try_from(index).expect("a config holds far fewer than 2^24 peers"),
                    Some(Arc::clone(&rate_limiter)),
                );
                Peer {
                    tunn,
                    public_key: peer.public_key,
                    allowed: peer.allowed_ips.clone(),
                    endpoint: endpoints.get(index).copied().flatten(),
                    host: match &peer.endpoint {
                        Some(Endpoint::Host(host, port)) => Some((host.clone(), *port)),
                        _ => None,
                    },
                    last_resolve: None,
                    resolving: false,
                }
            })
            .collect::<Vec<_>>();
        let routes = RouteTable::new(peers.iter().map(|p| p.allowed.as_slice()));
        Self {
            tun,
            udp: Udp {
                dual_stack: udp.local_addr().is_ok_and(|a| a.is_ipv6()),
                socket: udp,
            },
            peers,
            routes,
            static_private,
            static_public,
            rate_limiter,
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
        let (resolved_tx, mut resolved_rx) =
            mpsc::unbounded_channel::<(usize, Option<SocketAddr>)>();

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
                _ = timers.tick() => {
                    self.tick_timers(&mut out).await;
                    self.resolve_stale(&resolved_tx);
                }
                _ = limiter_reset.tick() => self.rate_limiter.reset_count(),
                Some((index, addr)) = resolved_rx.recv() => {
                    if let Some(peer) = self.peers.get_mut(index) {
                        peer.resolving = false;
                        if let Some(addr) = addr {
                            peer.endpoint = Some(addr);
                        }
                    }
                }
            }
        }
    }

    /// A packet from the device: pick the peer by destination, encrypt and send.
    async fn outbound(&mut self, packet: &[u8], out: &mut [u8]) {
        let Some(dst) = Tunn::dst_address(packet) else {
            return;
        };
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
        let Some(index) = self.peer_for(datagram) else {
            return;
        };
        let peer = &mut self.peers[index];
        let mut authenticated = false;
        match peer.tunn.decapsulate(Some(from.ip()), datagram, out) {
            TunnResult::Done => authenticated = true,
            TunnResult::Err(err) => {
                tracing::debug!(?err, %from, "WireGuard packet refused");
            }
            TunnResult::WriteToNetwork(reply) => {
                authenticated = true;
                self.udp.send(reply, from).await;
                // The session may hold packets that waited for the handshake.
                while let TunnResult::WriteToNetwork(queued) = peer.tunn.decapsulate(None, &[], out)
                {
                    self.udp.send(queued, from).await;
                }
            }
            TunnResult::WriteToTunnelV4(packet, src) => {
                authenticated = true;
                deliver(&self.tun, &peer.allowed, packet, IpAddr::V4(src)).await;
            }
            TunnResult::WriteToTunnelV6(packet, src) => {
                authenticated = true;
                deliver(&self.tun, &peer.allowed, packet, IpAddr::V6(src)).await;
            }
        }
        // Roaming: an authenticated packet moves the peer's endpoint to where it came from.
        if authenticated && peer.endpoint != Some(from) {
            peer.endpoint = Some(from);
        }
    }

    /// The peer a datagram belongs to: an initiation names its sender's static key; every other message names the
    /// session index this node gave the peer.
    fn peer_for(&self, datagram: &[u8]) -> Option<usize> {
        match Tunn::parse_incoming_packet(datagram).ok()? {
            Packet::HandshakeInit(init) => {
                let half =
                    parse_handshake_anon(&self.static_private, &self.static_public, &init).ok()?;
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
        let index = usize::try_from(receiver_idx >> 8).ok()?;
        (index < self.peers.len()).then_some(index)
    }

    async fn tick_timers(&mut self, out: &mut [u8]) {
        for peer in &mut self.peers {
            match peer.tunn.update_timers(out) {
                TunnResult::WriteToNetwork(datagram) => {
                    if let Some(endpoint) = peer.endpoint {
                        self.udp.send(datagram, endpoint).await;
                    }
                }
                TunnResult::Err(WireGuardError::ConnectionExpired) => {}
                TunnResult::Err(err) => tracing::debug!(?err, "WireGuard timer error"),
                _ => {}
            }
        }
    }

    /// Resolves a DNS endpoint again when the peer has no address or its handshakes went stale, off the packet
    /// path.
    fn resolve_stale(&mut self, tx: &mpsc::UnboundedSender<(usize, Option<SocketAddr>)>) {
        let now = Instant::now();
        let ipv6 = self.udp.dual_stack;
        for (index, peer) in self.peers.iter_mut().enumerate() {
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
            let tx = tx.clone();
            tokio::spawn(async move {
                let addr = tokio::net::lookup_host((host.as_str(), port))
                    .await
                    .ok()
                    .and_then(|addrs| pick_address(addrs, ipv6));
                let _ = tx.send((index, addr));
            });
        }
    }
}

/// Writes a decrypted packet to the device when its source lies in the peer's `AllowedIPs`; anything else is a
/// spoofed source and is dropped.
async fn deliver(tun: &TunDevice, allowed: &[Cidr], packet: &[u8], src: IpAddr) {
    if !allowed.iter().any(|c| c.contains(src)) {
        tracing::debug!(%src, "dropped a packet from outside the peer's AllowedIPs");
        return;
    }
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
