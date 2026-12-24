//! Optional datagram carrier for one Remote Control route. VMPal forwards TCP
//! only, so the destination must be proven independently of the TCP listener.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket as StdSocket};
use std::sync::Arc;
use std::time::Duration;

use futures::{StreamExt, stream::FuturesUnordered};
use rustix::net::{self, SendFlags};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{self, Instant};

use super::super::{BRIDGE, Links, Ownership};
use super::{Peers, Tracked};

/// Per Instance. Even unauthenticated datagrams can create flows before the
/// guest checks the bind, so bound both sockets and outstanding requests.
pub(super) const MAX_FLOWS: usize = 32;
const QUEUE: usize = 4;
/// Count traffic in either direction. A viewer sends its bind once, then again as a keepalive
/// after each 25 s without a datagram either way, so a paused screen keeps its flow.
pub(super) const IDLE: Duration = Duration::from_secs(60);
/// Enough space for any IPv4 datagram, without inspecting its payload.
const BUFFER: usize = 65_535;
/// Refresh before the evidence expires, allowing for the 3 s host command cap.
const REFRESH: Duration = Duration::from_secs(10);
/// After a lookup that proved nothing, ask again soon enough to renew the current proof before it expires.
const RETRY: Duration = Duration::from_secs(1);
const FRESH: Duration = orbit_proto::vm_link::LIVENESS_TIMEOUT;
/// One flow that cannot open logs at most this often, so unauthenticated datagrams cannot flood the log.
const WARN_EVERY: Duration = Duration::from_secs(10);

type Address = Arc<dyn Fn(u64) -> Ownership + Send + Sync>;

#[derive(Clone)]
pub(super) struct Config {
    links: Arc<Links>,
    address: Address,
    pub(super) bridge: Ipv4Addr,
    pub(super) refresh: Duration,
    pub(super) retry: Duration,
    pub(super) fresh: Duration,
    #[cfg(test)]
    pub(super) guest: Option<SocketAddrV4>,
    #[cfg(test)]
    pub(super) progress: Option<std::sync::mpsc::Sender<Progress>>,
}

impl Config {
    pub(super) fn new(links: Arc<Links>, address: Address) -> Self {
        Self {
            links,
            address,
            bridge: BRIDGE,
            refresh: REFRESH,
            retry: RETRY,
            fresh: FRESH,
            #[cfg(test)]
            guest: None,
            #[cfg(test)]
            progress: None,
        }
    }

    pub(super) fn relay(&self, socket: StdSocket, instance: u64, peers: Arc<Peers>) -> Relay {
        Relay {
            socket,
            instance,
            peers,
            config: self.clone(),
        }
    }
}

pub(super) fn bind(at: SocketAddrV4, instance: u64) -> Option<StdSocket> {
    StdSocket::bind(at)
        .inspect_err(|error| tracing::warn!(instance, %error, "Remote Control UDP unavailable"))
        .ok()
}

pub(super) struct Relay {
    socket: StdSocket,
    instance: u64,
    peers: Arc<Peers>,
    config: Config,
}

#[cfg(test)]
#[derive(Debug)]
pub(super) struct Progress {
    pub(super) instance: u64,
    pub(super) checks: usize,
    pub(super) target: Option<SocketAddrV4>,
    pub(super) flows: usize,
    pub(super) packets: usize,
}

fn nonblocking(socket: StdSocket) -> io::Result<UdpSocket> {
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket)
}

impl Relay {
    pub(super) async fn run(self) {
        let instance = self.instance;
        if let Err(error) = self.serve().await {
            tracing::warn!(instance, %error, "Remote Control UDP disabled");
        }
    }

    async fn serve(self) -> io::Result<()> {
        let Self {
            socket,
            instance,
            peers,
            config,
        } = self;
        let listener = nonblocking(socket)?;
        let mut ready = config.links.ready_address(instance);
        let mut checks = JoinSet::new();
        let mut refresh = time::interval(config.refresh);
        refresh.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut expires = Instant::now();
        let mut target = None;
        let mut viewers = HashMap::new();
        let mut flows = FuturesUnordered::new();
        let mut buf = vec![0; BUFFER];
        let mut warned: Option<Instant> = None;
        #[cfg(test)]
        let (mut packets, mut completed) = (0, 0);
        loop {
            if target.is_none() && !viewers.is_empty() {
                flows.clear();
                viewers.clear();
            }
            #[cfg(test)]
            if let Some(tx) = &config.progress {
                let _ = tx.send(Progress {
                    instance,
                    checks: completed,
                    target,
                    flows: flows.len(),
                    packets,
                });
            }
            tokio::select! {
                // Invalidation and expiry take precedence over queued traffic.
                biased;
                changed = ready.changed() => {
                    // Invalidate even if a rapid reconnect reported the same address.
                    target = None;
                    if changed.is_err() {
                        return Ok(());
                    }
                    refresh.reset_immediately();
                }
                () = time::sleep_until(expires), if target.is_some() => {
                    target = None;
                }
                _ = refresh.tick(), if checks.is_empty() => {
                    let Some(ip) = *ready.borrow() else { continue };
                    if !shared_guest(ip) {
                        continue;
                    }
                    // One bounded host lookup at a time, never on the route worker
                    // or per packet. A delayed result belongs to its link version.
                    let version = ready.clone();
                    let address = Arc::clone(&config.address);
                    let deadline = Instant::now() + config.fresh;
                    checks.spawn_blocking(move || (version, ip, address(instance), deadline));
                }
                Some(result) = checks.join_next(), if !checks.is_empty() => {
                    let (version, ip, host, deadline) = result.map_err(io::Error::other)?;
                    if version.has_changed().unwrap_or(true) {
                        refresh.reset_immediately();
                        continue;
                    }
                    #[cfg(test)]
                    { completed += 1; }
                    match host {
                        Ownership::Running(host) if host == IpAddr::from(ip) && Instant::now() < deadline => {
                            target = Some(SocketAddrV4::new(ip, orbit_proto::remote_control::GUEST_PORT));
                            expires = deadline;
                        }
                        // A failed lookup neither renews nor revokes: the current proof, if any, still expires on
                        // time and closes every flow then.
                        Ownership::Unknown(error) => {
                            tracing::debug!(instance, %error, "Remote Control UDP ownership lookup failed");
                            refresh.reset_after(config.retry);
                        }
                        Ownership::Running(_) | Ownership::Absent => target = None,
                    }
                }
                Some((viewer, result)) = flows.next(), if !flows.is_empty() => {
                    viewers.remove(&viewer);
                    if let Err(error) = result {
                        tracing::warn!(instance, %viewer, %error, "Remote Control UDP flow dropped");
                    }
                }
                packet = listener.recv_from(&mut buf) => {
                    let (len, viewer) = packet?;
                    #[cfg(test)]
                    { packets += 1; }
                    let (Some(guest), SocketAddr::V4(client)) = (target, viewer) else { continue };
                    if Instant::now() >= expires || ready.has_changed().unwrap_or(true) {
                        continue;
                    }
                    if let std::collections::hash_map::Entry::Vacant(entry) = viewers.entry(viewer) {
                        if flows.len() >= MAX_FLOWS {
                            continue;
                        }
                        let Some(tracked) = peers.admit(instance, *client.ip()) else { continue };
                        #[cfg(test)]
                        let guest = config.guest.unwrap_or(guest);
                        let upstream = match connect(config.bridge, guest) {
                            Ok(upstream) => upstream,
                            Err(error) => {
                                // Only this viewer's flow fails. Every other flow and the listener stay up.
                                if warned.is_none_or(|at| at.elapsed() >= WARN_EVERY) {
                                    warned = Some(Instant::now());
                                    tracing::warn!(instance, %viewer, %error, "Remote Control UDP flow cannot open");
                                }
                                continue;
                            }
                        };
                        let (tx, rx) = mpsc::channel(QUEUE);
                        entry.insert(tx);
                        flows.push(flow(upstream, &listener, viewer, rx, tracked, ready.clone()));
                    }
                    // A saturated viewer loses packets without delaying anyone else.
                    let _ = viewers[&viewer].try_send(buf[..len].to_vec());
                }
            }
        }
    }
}

fn connect(bridge: Ipv4Addr, guest: SocketAddrV4) -> io::Result<UdpSocket> {
    let socket = StdSocket::bind((bridge, 0))?;
    socket.connect(guest)?;
    nonblocking(socket)
}

/// One viewer's flow, naming the viewer so its end, failed or not, releases only that flow.
async fn flow(
    upstream: UdpSocket,
    listener: &UdpSocket,
    viewer: SocketAddr,
    packets: mpsc::Receiver<Vec<u8>>,
    tracked: Tracked,
    ready: watch::Receiver<Option<Ipv4Addr>>,
) -> (SocketAddr, io::Result<()>) {
    (
        viewer,
        carry(upstream, listener, viewer, packets, tracked, ready).await,
    )
}

pub(super) fn shared_guest(ip: Ipv4Addr) -> bool {
    ip != BRIDGE
        && !matches!(ip.octets()[3], 0 | 255)
        && orbit_proxy::Ipv4Cidr::slash_24(BRIDGE).contains(ip.into())
}

/// These futures are owned by the route, never detached. Dropping one closes
/// its connected socket and discards both kernel and application queues.
pub(super) async fn carry(
    upstream: UdpSocket,
    listener: &UdpSocket,
    viewer: SocketAddr,
    mut packets: mpsc::Receiver<Vec<u8>>,
    tracked: Tracked,
    ready: watch::Receiver<Option<Ipv4Addr>>,
) -> io::Result<()> {
    let mut buf = vec![0; BUFFER];
    loop {
        tokio::select! {
            biased;
            () = tracked.cancel.cancelled() => break,
            () = time::sleep(IDLE) => break,
            Some(packet) = packets.recv() => {
                if let Err(error) = send(&tracked, &ready, || net::send(&upstream, &packet, SendFlags::empty()))
                    && !dropped(&error)
                {
                    return Err(error);
                }
            }
            received = upstream.recv(&mut buf) => {
                let len = received?;
                // A delivery to this viewer that fails for good ends this flow alone; the route
                // and every other viewer's flow keep running.
                if let Err(error) = send(&tracked, &ready, || net::sendto(listener, &buf[..len], SendFlags::empty(), &viewer))
                    && !dropped(&error)
                {
                    return Err(error);
                }
            }
        }
    }
    Ok(())
}

/// A full socket or interface queue drops the datagram, as the network may; the flow goes on.
fn dropped(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
        || error.raw_os_error() == Some(rustix::io::Errno::NOBUFS.raw_os_error())
}

/// Serialize the final nonblocking send with revocation and link changes.
/// Neither a queued request nor a readable reply can win a race with a drop:
/// [`Peers::drop_peer`] closes this connection's own gate, waiting for a send
/// in progress, before it answers. Sends hold only that gate, never the
/// host-wide peer table, so one viewer's send never waits for another's.
pub(super) fn send(
    tracked: &Tracked,
    ready: &watch::Receiver<Option<Ipv4Addr>>,
    write: impl FnOnce() -> rustix::io::Result<usize>,
) -> io::Result<()> {
    let open = tracked.gate();
    let link = ready.borrow();
    if *open && link.is_some() && !link.has_changed() {
        write()?;
    }
    Ok(())
}
