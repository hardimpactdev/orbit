//! The DNS protocol side: Hickory's UDP and TCP server with Orbit's answer rules, and the upstream forwarding. These
//! are the rules of `orbit-agent-vpn`'s in-process server, which keeps serving until the hub moves to this process.
//!
//! - One [`Listener`] per address (the `WireGuard` address and the optional LAN address), all answering from the one
//!   shared zone. No address any of them listens on is ever an upstream.
//! - Zone names answer from [`Zone`]: A records with TTL [`DNS_TTL`] and the AA flag, NODATA for other types.
//! - Every other name goes as the raw query to the upstreams: by default the non-loopback servers in
//!   `/run/systemd/resolve/resolv.conf` (read again for each question), else `1.1.1.1` and `8.8.8.8`. UDP with a 2 s
//!   timeout, then TCP when the answer is truncated or UDP fails. When no upstream answers, the reply is SERVFAIL.

use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, RwLock},
    time::Duration,
};

use hickory_server::{
    Server,
    net::runtime::Time,
    proto::{
        op::{Header, HeaderCounts, Message, Metadata, ResponseCode},
        rr::{DNSClass, RData, Record, RecordType, rdata::A},
    },
    server::{Request, RequestHandler, ResponseHandler, ResponseInfo},
    zone_handler::MessageResponseBuilder,
};
use orbit_vpn_zone::{Answer, DNS_TTL, Zone};
use rustix::net::SocketType;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::oneshot,
    task::JoinHandle,
};

/// The DNS port the hub serves on.
pub(crate) const PORT: u16 = 53;
/// Where the hub's resolvers are read from by default.
pub(crate) const RESOLV_CONF: &str = "/run/systemd/resolve/resolv.conf";
/// How long each upstream gets per transport by default.
pub(crate) const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(2);
const FALLBACK: [Ipv4Addr; 2] = [Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(8, 8, 8, 8)];

/// The zone being served, swapped whole on a reload.
pub(crate) type Shared = Arc<RwLock<Arc<Zone>>>;

/// Every socket address the server currently listens on, replaced whole on a reload.
pub(crate) type Locals = Arc<RwLock<BTreeSet<SocketAddr>>>;

/// Where forwarded questions go.
#[derive(Debug, Clone)]
pub(crate) enum Upstreams {
    /// The `nameserver` lines of this file, read for each question, with [`FALLBACK`] when it names none.
    ResolvConf(PathBuf),
    /// These servers, in order.
    Fixed(Vec<SocketAddr>),
}

/// Answers questions from the shared zone, forwarding the rest.
#[derive(Clone)]
pub(crate) struct Handler {
    pub(crate) zone: Shared,
    /// The addresses the server listens on, never used as upstreams.
    pub(crate) locals: Locals,
    pub(crate) upstreams: Upstreams,
    pub(crate) timeout: Duration,
}

/// UDP and TCP served on one address until stopped.
pub(crate) struct Listener {
    bound: SocketAddr,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Listener {
    /// The address it listens on (the kernel's port for 0).
    pub(crate) fn bound(&self) -> SocketAddr {
        self.bound
    }

    /// Whether it stopped on its own, after an error.
    pub(crate) fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    /// Stops it and waits until both its sockets are closed.
    pub(crate) async fn stop(self) {
        drop(self.stop);
        if let Err(err) = self.task.await {
            tracing::error!(%err, address = %self.bound, "private DNS listener failed");
        }
    }
}

/// UDP and TCP on `address`, served by `handler`.
pub(crate) fn serve(address: SocketAddr, handler: Handler) -> std::io::Result<Listener> {
    let (udp, tcp) = bind(address)?;
    let bound = udp.local_addr()?;
    let udp = tokio::net::UdpSocket::from_std(udp)?;
    let tcp = tokio::net::TcpListener::from_std(tcp)?;
    let timeout = handler.timeout;
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let mut server = Server::new(handler);
        server.register_socket(udp);
        server.register_listener(tcp, timeout.max(UPSTREAM_TIMEOUT), 4096);
        let shutdown = server.shutdown_token().clone();
        let done = server.block_until_done();
        tokio::pin!(done);
        // Dropping the sender is the stop: the sockets close when the server's tasks return.
        let result = tokio::select! {
            result = &mut done => result,
            _ = stopped => {
                shutdown.cancel();
                done.await
            }
        };
        if let Err(err) = result {
            tracing::error!(%err, address = %bound, "private DNS stopped");
        }
    });
    Ok(Listener { bound, stop, task })
}

/// How many ports a bind to port 0 tries before it gives up.
const ANY_PORT_TRIES: usize = 64;

/// UDP and TCP sockets on `address`, with `IP_FREEBIND` and `SO_REUSEADDR`, non-blocking for tokio.
///
/// On port 0 the kernel picks a free UDP port, and TCP binds the same number while the UDP socket still holds it. A
/// number TCP already uses is tried again with another UDP port.
fn bind(address: SocketAddr) -> std::io::Result<(std::net::UdpSocket, std::net::TcpListener)> {
    if address.port() != 0 {
        return Ok((
            socket(address, SocketType::DGRAM)?.into(),
            socket(address, SocketType::STREAM)?.into(),
        ));
    }
    let mut tries = 0;
    loop {
        let udp = std::net::UdpSocket::from(socket(address, SocketType::DGRAM)?);
        let picked = SocketAddr::new(address.ip(), udp.local_addr()?.port());
        match socket(picked, SocketType::STREAM) {
            Ok(tcp) => return Ok((udp, tcp.into())),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && tries < ANY_PORT_TRIES => {
                tries += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// One bound socket on `address`: a listening TCP socket (`STREAM`), or a UDP socket (`DGRAM`). `IP_FREEBIND` lets
/// the hub bind its `WireGuard` address before the tunnel is up.
fn socket(address: SocketAddr, kind: SocketType) -> std::io::Result<rustix::fd::OwnedFd> {
    use rustix::net::{AddressFamily, SocketFlags, bind, listen, socket_with, sockopt};
    let family = match address {
        SocketAddr::V4(_) => AddressFamily::INET,
        SocketAddr::V6(_) => AddressFamily::INET6,
    };
    let fd = socket_with(
        family,
        kind,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    match address {
        SocketAddr::V4(_) => sockopt::set_ip_freebind(&fd, true)?,
        SocketAddr::V6(_) => sockopt::set_ipv6_freebind(&fd, true)?,
    }
    sockopt::set_socket_reuseaddr(&fd, true)?;
    bind(&fd, &address)?;
    if kind == SocketType::STREAM {
        listen(&fd, 128)?;
    }
    Ok(fd)
}

#[async_trait::async_trait]
impl RequestHandler for Handler {
    async fn handle_request<R: ResponseHandler, T: Time>(
        &self,
        request: &Request,
        mut response: R,
    ) -> ResponseInfo {
        let failed = || {
            let mut metadata = Metadata::response_from_request(&request.metadata);
            metadata.response_code = ResponseCode::ServFail;
            ResponseInfo::from(Header {
                metadata,
                counts: HeaderCounts::default(),
            })
        };
        let Ok(info) = request.request_info() else {
            let builder = MessageResponseBuilder::from_message_request(request);
            return response
                .send_response(builder.error_msg(&request.metadata, ResponseCode::FormErr))
                .await
                .unwrap_or_else(|_| failed());
        };
        let query = info.query;
        let name = query.name().to_string();
        let is_a = query.query_type() == RecordType::A;
        let zone = Arc::clone(&self.zone.read().expect("zone lock"));
        let answer = if query.query_class() == DNSClass::IN {
            zone.answer(&name, is_a, request.src().ip())
        } else {
            Answer::Forward
        };
        let builder = MessageResponseBuilder::from_message_request(request);
        let mut metadata = Metadata::response_from_request(&request.metadata);
        let sent = match answer {
            Answer::Address(address) => {
                metadata.authoritative = true;
                let record = Record::from_rdata(
                    query.original().name().clone(),
                    DNS_TTL,
                    RData::A(A(address)),
                );
                let answers = [record];
                response
                    .send_response(builder.build(metadata, answers.iter(), [], [], []))
                    .await
            }
            Answer::NoData => {
                metadata.authoritative = true;
                response
                    .send_response(builder.build_no_records(metadata))
                    .await
            }
            Answer::Forward => match self.forward(request.as_slice()).await {
                Some(reply) => {
                    let mut metadata = reply.metadata;
                    metadata.id = request.metadata.id;
                    response
                        .send_response(builder.build(
                            metadata,
                            reply.answers.iter(),
                            reply.authorities.iter(),
                            [],
                            reply.additionals.iter(),
                        ))
                        .await
                }
                None => {
                    response
                        .send_response(builder.error_msg(&request.metadata, ResponseCode::ServFail))
                        .await
                }
            },
        };
        sent.unwrap_or_else(|_| failed())
    }
}

impl Handler {
    /// The servers a forwarded question goes to, in order.
    async fn targets(&self) -> Vec<SocketAddr> {
        match &self.upstreams {
            Upstreams::Fixed(list) => {
                let locals = self.locals.read().expect("locals lock");
                list.iter()
                    .copied()
                    .filter(|target| !locals.contains(target))
                    .collect()
            }
            Upstreams::ResolvConf(path) => {
                let local: Vec<IpAddr> = self
                    .locals
                    .read()
                    .expect("locals lock")
                    .iter()
                    .map(SocketAddr::ip)
                    .collect();
                let conf = tokio::fs::read_to_string(path).await.unwrap_or_default();
                upstreams(&conf, &local)
                    .into_iter()
                    .map(|ip| SocketAddr::new(ip, PORT))
                    .collect()
            }
        }
    }

    /// Sends the raw query to each upstream until one answers.
    async fn forward(&self, query: &[u8]) -> Option<Message> {
        for target in self.targets().await {
            let udp = tokio::time::timeout(self.timeout, ask_udp(query, target))
                .await
                .ok()
                .flatten();
            if let Some(reply) = udp
                && !reply.metadata.truncation
            {
                return Some(reply);
            }
            if let Some(reply) = tokio::time::timeout(self.timeout, ask_tcp(query, target))
                .await
                .ok()
                .flatten()
            {
                return Some(reply);
            }
        }
        None
    }
}

/// The resolvers the hub forwards to: `nameserver` lines that are not loopback and none of the addresses the hub
/// listens on (`local`), else [`FALLBACK`].
pub(crate) fn upstreams(resolv_conf: &str, local: &[IpAddr]) -> Vec<IpAddr> {
    let found: Vec<IpAddr> = resolv_conf
        .lines()
        .filter_map(|line| line.trim().strip_prefix("nameserver"))
        .filter_map(|rest| rest.trim().split('%').next()?.parse().ok())
        .filter(|ip: &IpAddr| !ip.is_loopback() && !ip.is_unspecified() && !local.contains(ip))
        .collect();
    if found.is_empty() {
        FALLBACK.iter().map(|ip| IpAddr::V4(*ip)).collect()
    } else {
        found
    }
}

async fn ask_udp(query: &[u8], target: SocketAddr) -> Option<Message> {
    let local: SocketAddr = match target {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let socket = tokio::net::UdpSocket::bind(local).await.ok()?;
    socket.connect(target).await.ok()?;
    socket.send(query).await.ok()?;
    let mut buffer = vec![0u8; 65_535];
    let read = socket.recv(&mut buffer).await.ok()?;
    let reply = Message::from_vec(&buffer[..read]).ok()?;
    (query.len() >= 2 && reply.metadata.id == u16::from_be_bytes([query[0], query[1]]))
        .then_some(reply)
}

async fn ask_tcp(query: &[u8], target: SocketAddr) -> Option<Message> {
    let mut stream = tokio::net::TcpStream::connect(target).await.ok()?;
    let length = u16::try_from(query.len()).ok()?;
    stream.write_all(&length.to_be_bytes()).await.ok()?;
    stream.write_all(query).await.ok()?;
    let length = stream.read_u16().await.ok()?;
    let mut buffer = vec![0u8; usize::from(length)];
    stream.read_exact(&mut buffer).await.ok()?;
    Message::from_vec(&buffer).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstreams_skip_loopback_and_every_hub_address() {
        let local: [IpAddr; 2] = ["10.6.0.1".parse().unwrap(), "192.168.6.10".parse().unwrap()];
        let conf = "# resolv\nnameserver 127.0.0.53\nnameserver 10.6.0.1\nnameserver 192.168.6.10\nnameserver 192.0.2.53\nnameserver fe80::1%2\n";
        assert_eq!(
            upstreams(conf, &local),
            vec![
                "192.0.2.53".parse::<IpAddr>().unwrap(),
                "fe80::1".parse().unwrap()
            ]
        );
        assert_eq!(
            upstreams("nameserver 127.0.0.53\n", &local),
            vec![
                "1.1.1.1".parse::<IpAddr>().unwrap(),
                "8.8.8.8".parse().unwrap()
            ]
        );
    }

    #[test]
    fn port_0_binds_udp_and_tcp_to_one_port_the_kernel_picks() {
        for _ in 0..50 {
            let (udp, tcp) = bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let port = udp.local_addr().unwrap().port();
            assert_ne!(port, 0);
            assert_eq!(tcp.local_addr().unwrap().port(), port);
        }
    }
}
