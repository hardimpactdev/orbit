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
use super::routes::RouteTable;
use super::utun::TunDevice;
use super::{Resolver, system_resolve};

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
    resolve: Arc<Resolver>,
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
        let routes = RouteTable::new(cfg.peers.iter().map(|p| p.allowed_ips.as_slice()));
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
            resolve: Arc::new(system_resolve),
        }
    }

    /// Resolves stale endpoint names with `resolve` instead of the system resolver.
    pub fn resolving_with(self, resolve: Arc<Resolver>) -> Self {
        Self { resolve, ..self }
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
        let Ok(parsed) = Tunn::parse_incoming_packet(datagram) else {
            return;
        };
        let is_cookie_reply = matches!(parsed, Packet::PacketCookieReply(_));
        let Some(index) = self.peer_for(&parsed) else {
            return;
        };
        let peer = &mut self.peers[index];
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
        // Roaming: an authenticated packet moves the peer's endpoint to where it came from.
        if authenticated && peer.endpoint != Some(from) {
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
            let resolve = Arc::clone(&self.resolve);
            // A blocking thread: the engine's runtime shuts down without waiting for it, so a stalled lookup
            // never holds up a disconnect.
            tokio::task::spawn_blocking(move || {
                let addr = resolve(&host, port)
                    .ok()
                    .and_then(|addrs| pick_address(addrs, ipv6));
                let _ = tx.send((index, addr));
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
mod tests {
    use base64::Engine as _;

    use super::super::config::parse_config;
    use super::super::config::tests::{KEY_A, KEY_B, KEY_C};
    use super::super::utun::ChannelTun;
    use super::*;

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
}
