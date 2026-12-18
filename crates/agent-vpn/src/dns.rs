//! The hub's private DNS server, inside the agent: it replaces Orbit's PHP listener (`resources/private-dns/serve.php`,
//! `PrivateDnsRequestHandler`, `PrivateDnsTransportServer`, `SocketPrivateDnsUpstream`) and its dnsmasq backend. The
//! protocol work is hickory-server's; this file holds Orbit's rules.
//!
//! - It listens on UDP and TCP port 53 of the hub's WireGuard address, bound with `IP_FREEBIND` (Orbit's socket unit
//!   sets `FreeBind=yes`), so it binds before the tunnel is up.
//! - Zone names answer from [`Zone`]: A records with TTL 30 and the AA flag, NODATA for other types.
//! - Every other name goes as the raw query to the hub's upstream resolvers: the non-loopback servers in
//!   `/run/systemd/resolve/resolv.conf`, else `1.1.1.1` and `8.8.8.8` (Orbit's dnsmasq `no-resolv` upstreams). UDP with a
//!   2 s timeout, then TCP when the answer is truncated or UDP fails (`SocketPrivateDnsUpstream`). When no upstream
//!   answers, the reply is SERVFAIL (Orbit answered NXDOMAIN, which resolvers cache as a lasting "no such name").
//!
//! The zone and its listen address live in `<state>/vpn/dns.json`, so the agent serves again after a restart. A zone is
//! validated before it is saved, and the saved one again when the agent starts: an invalid saved zone is left on disk
//! and not served, and the listener stays down until the Gateway applies a valid one.
//!
//! Port 53 moves to the standalone `orbit-dns.service`, which answers from the same file. [`Dns::stop_for_handover`]
//! releases the sockets and leaves the file in place; while handed over, [`Dns::apply`] still saves each zone (the
//! service reloads it) and never binds. [`Dns::resume_after_handover`] serves in-process again, for a rollback.

use std::{
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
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
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    runtime::Handle,
    task::JoinHandle,
};

use super::zone::{Answer, Zone};

pub use orbit_vpn_zone::Published;

/// TTL of every answer (`PrivateDnsAnswerExpiry`): `orbit-vpn-zone`'s, which the tests pin to `orbit-proto`'s.
pub const TTL: u32 = orbit_vpn_zone::DNS_TTL;

/// The agent's DNS server: the zone it answers from and the task that listens.
pub struct Dns {
    file: PathBuf,
    port: u16,
    runtime: Option<Handle>,
    zone: Arc<RwLock<Arc<Zone>>>,
    serving: Mutex<Option<Serving>>,
    /// Port 53 belongs to `orbit-dns.service`: zones are saved and never bound here.
    handed_over: AtomicBool,
}

/// Where the server listens and the task that serves there.
struct Serving {
    listen: IpAddr,
    /// The port UDP and TCP are bound to: the server's own port, or the one the kernel picked for port 0.
    port: u16,
    task: JoinHandle<()>,
}

/// The DNS port the hub serves on.
pub const PORT: u16 = 53;

const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(2);
const FALLBACK: [Ipv4Addr; 2] = [Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(8, 8, 8, 8)];
const RESOLV_CONF: &str = "/run/systemd/resolve/resolv.conf";
/// How long [`Dns::stop_for_handover`] waits for the listener's sockets to close.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);

impl Dns {
    /// A server that listens on `port` once a zone is applied, and serves the saved zone right away when it is valid.
    pub fn start(runtime: Handle, state: &str, port: u16) -> Self {
        Self::start_with(runtime, state, port, false)
    }

    /// [`Dns::start`], or with `handed_over` a server that loads the saved zone and leaves port 53 to
    /// `orbit-dns.service`, which already serves it.
    pub fn start_with(runtime: Handle, state: &str, port: u16, handed_over: bool) -> Self {
        let dns = Self::new(Some(runtime), state, port);
        dns.handed_over.store(handed_over, Ordering::SeqCst);
        match dns.saved() {
            Ok(Some(_)) if handed_over => {
                tracing::info!(
                    "private DNS served by orbit-dns.service: the agent does not listen"
                );
            }
            Ok(Some(published)) => {
                *dns.zone.write().expect("zone lock") = Arc::new(published.zone);
                match dns.listen(published.listen) {
                    Ok(()) => tracing::info!(listen = %published.listen, "private DNS serving"),
                    Err(err) => tracing::error!(%err, "private DNS listen failed"),
                }
            }
            Ok(None) => {}
            Err(err) => tracing::error!(
                %err,
                "private DNS zone not loaded: serving nothing until the Gateway applies a valid zone"
            ),
        }
        dns
    }

    /// A server that never listens, for tests of other actions.
    #[cfg(any(test, feature = "test-util"))]
    pub fn detached(state: &str) -> Self {
        Self::new(None, state, 0)
    }

    /// A server on `port`; port 0 takes a free port the kernel picks, which [`Dns::port`] answers once it listens.
    fn new(runtime: Option<Handle>, state: &str, port: u16) -> Self {
        Self {
            file: PathBuf::from(state).join("vpn").join("dns.json"),
            port,
            runtime,
            zone: Arc::default(),
            serving: Mutex::new(None),
            handed_over: AtomicBool::new(false),
        }
    }

    /// Whether port 53 is left to `orbit-dns.service`.
    pub fn is_handed_over(&self) -> bool {
        self.handed_over.load(Ordering::SeqCst)
    }

    /// Stops the in-process listener and waits until its UDP and TCP sockets are closed, so `orbit-dns.service` can
    /// bind the port. The saved zone in `<state>/vpn/dns.json` stays, for the service to answer from; later
    /// [`Dns::apply`] calls keep saving zones without binding. Unlike [`Dns::withdraw`], nothing is deleted.
    ///
    /// # Errors
    ///
    /// `vpn.dns_release_failed` when the port is still held after the wait; the server stays handed over and the
    /// caller resumes it ([`Dns::resume_after_handover`]).
    pub fn stop_for_handover(&self) -> Result<(), String> {
        self.handed_over.store(true, Ordering::SeqCst);
        let Some(serving) = self.serving.lock().expect("serving lock").take() else {
            return Ok(());
        };
        serving.task.abort();
        let socket = SocketAddr::new(serving.listen, serving.port);
        let deadline = Instant::now() + RELEASE_TIMEOUT;
        loop {
            let held = if serving.task.is_finished() {
                released(socket).err().map(|e| e.to_string())
            } else {
                Some("listener still running".into())
            };
            match held {
                None => return Ok(()),
                Some(why) if Instant::now() >= deadline => {
                    return Err(format!("vpn.dns_release_failed: {socket}: {why}"));
                }
                Some(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    /// Serves in-process again after [`Dns::stop_for_handover`]: loads the saved zone and listens on its address. With
    /// no saved zone the server waits for the Gateway's next one, as at startup.
    ///
    /// # Errors
    ///
    /// The saved zone is unreadable or invalid, or the port cannot be bound.
    pub fn resume_after_handover(&self) -> Result<(), String> {
        self.handed_over.store(false, Ordering::SeqCst);
        let Some(published) = self.saved()? else {
            return Ok(());
        };
        *self.zone.write().expect("zone lock") = Arc::new(published.zone);
        self.listen(published.listen)
    }

    /// Whether the in-process listener is up.
    pub fn is_listening(&self) -> bool {
        self.serving
            .lock()
            .expect("serving lock")
            .as_ref()
            .is_some_and(|serving| !serving.task.is_finished())
    }

    /// The saved listen address and zone (`<state>/vpn/dns.json`), validated.
    ///
    /// # Errors
    ///
    /// The file is unreadable or holds an invalid zone.
    pub fn saved_zone(&self) -> Result<Option<Published>, String> {
        self.saved()
    }

    /// The port the server listens on, while it listens.
    #[cfg(test)]
    fn port(&self) -> Option<u16> {
        self.serving
            .lock()
            .expect("serving lock")
            .as_ref()
            .map(|serving| serving.port)
    }

    /// The saved listen address and zone, refused when unreadable or invalid. The file is never changed here.
    fn saved(&self) -> Result<Option<Published>, String> {
        let bytes = match fs::read(&self.file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", self.file.display())),
        };
        let published: Published =
            serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", self.file.display()))?;
        published
            .zone
            .validate()
            .map_err(|e| format!("{}: {e}", self.file.display()))?;
        Ok(Some(published))
    }

    /// `vpn.converge`'s DNS part: saves the zone, answers from it at once, and listens on `listen`. An invalid zone is
    /// refused before anything changes: the saved file and the zone being served stay as they were. While handed over
    /// the zone is saved for `orbit-dns.service` and nothing is bound.
    pub fn apply(&self, published: Published) -> Result<Value, String> {
        published.zone.validate()?;
        let bytes = serde_json::to_vec(&published).map_err(|e| e.to_string())?;
        let digest = hex(&Sha256::digest(&bytes));
        let changed = fs::read(&self.file).ok().as_deref() != Some(bytes.as_slice());
        if changed {
            let dir = self.file.parent().expect("file has a folder");
            fs::create_dir_all(dir).map_err(|_| "vpn.dns_save_failed")?;
            let mode = orbit_host::FileMode {
                owner: None,
                mode: 0o644,
            };
            orbit_host::file_publish(&self.file, &bytes, mode)
                .map_err(|_| "vpn.dns_save_failed")?;
        }
        let records = published.zone.records.len();
        let suffixes = published.zone.suffixes.len();
        *self.zone.write().expect("zone lock") = Arc::new(published.zone);
        self.listen(published.listen)?;
        Ok(json!({
            "listen": published.listen,
            "records": records,
            "suffixes": suffixes,
            "digest": digest,
            "changed": changed,
        }))
    }

    /// Stops serving and deletes the saved zone (the vpn role leaves the node). Answers whether a zone was saved.
    pub fn withdraw(&self) -> Result<bool, String> {
        if let Some(serving) = self.serving.lock().expect("serving lock").take() {
            serving.task.abort();
        }
        *self.zone.write().expect("zone lock") = Arc::default();
        match fs::remove_file(&self.file) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!("vpn.dns_withdraw_failed: {e}")),
        }
    }

    /// Listens on `address`, moving the listener when the address changed.
    fn listen(&self, address: IpAddr) -> Result<(), String> {
        let Some(runtime) = &self.runtime else {
            return Ok(());
        };
        if self.is_handed_over() {
            return Ok(());
        }
        let mut serving = self.serving.lock().expect("serving lock");
        if let Some(current) = serving.as_ref()
            && current.listen == address
            && !current.task.is_finished()
        {
            return Ok(());
        }
        if let Some(previous) = serving.take() {
            previous.task.abort();
        }
        let socket = SocketAddr::new(address, self.port);
        let (udp, tcp) =
            bind(socket).map_err(|e| format!("vpn.dns_listen_failed: {socket}: {e}"))?;
        let port = udp
            .local_addr()
            .map_err(|e| format!("vpn.dns_listen_failed: {e}"))?
            .port();
        let _entered = runtime.enter();
        let udp = tokio::net::UdpSocket::from_std(udp)
            .map_err(|e| format!("vpn.dns_listen_failed: {e}"))?;
        let tcp = tokio::net::TcpListener::from_std(tcp)
            .map_err(|e| format!("vpn.dns_listen_failed: {e}"))?;
        let handler = Handler {
            zone: self.zone.clone(),
            listen: address,
        };
        let task = runtime.spawn(async move {
            let mut server = Server::new(handler);
            server.register_socket(udp);
            server.register_listener(tcp, UPSTREAM_TIMEOUT, 4096);
            if let Err(err) = server.block_until_done().await {
                tracing::error!(%err, "private DNS stopped");
            }
        });
        *serving = Some(Serving {
            listen: address,
            port,
            task,
        });
        Ok(())
    }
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
            socket(address, false)?.into(),
            socket(address, true)?.into(),
        ));
    }
    let mut tries = 0;
    loop {
        let udp = std::net::UdpSocket::from(socket(address, false)?);
        let picked = SocketAddr::new(address.ip(), udp.local_addr()?.port());
        match socket(picked, true) {
            Ok(tcp) => return Ok((udp, tcp.into())),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && tries < ANY_PORT_TRIES => {
                tries += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Whether nothing holds `address` any more: a UDP socket binds there without `SO_REUSEADDR`, and a TCP socket with it
/// (which a listener still refuses, while connections the old server closed in `TIME_WAIT` do not).
fn released(address: SocketAddr) -> std::io::Result<()> {
    use rustix::net::{AddressFamily, SocketFlags, SocketType, bind, socket_with, sockopt};
    let family = match address {
        SocketAddr::V4(_) => AddressFamily::INET,
        SocketAddr::V6(_) => AddressFamily::INET6,
    };
    for (kind, reuse) in [(SocketType::DGRAM, false), (SocketType::STREAM, true)] {
        let fd = socket_with(family, kind, SocketFlags::CLOEXEC, None)?;
        match address {
            SocketAddr::V4(_) => sockopt::set_ip_freebind(&fd, true)?,
            SocketAddr::V6(_) => sockopt::set_ipv6_freebind(&fd, true)?,
        }
        sockopt::set_socket_reuseaddr(&fd, reuse)?;
        bind(&fd, &address)?;
    }
    Ok(())
}

/// Asks the server at `address` for a name of `zone` over UDP and then TCP, and accepts only an authoritative answer
/// from it: proof that a server answering this zone owns the port. A zone with no names accepts any reply.
///
/// # Errors
///
/// Which transport got no answer, or a wrong one.
pub fn probe(address: SocketAddr, zone: &Zone, timeout: Duration) -> Result<(), String> {
    use hickory_server::proto::{
        op::{MessageType, OpCode, Query},
        rr::Name,
    };
    let name = zone
        .records
        .keys()
        .chain(zone.suffixes.keys())
        .next()
        .cloned();
    let expect_authority = name.is_some();
    let name = name.unwrap_or_else(|| "orbit-dns-probe.invalid".into());
    let fqdn = Name::from_ascii(format!("{}.", name.trim_end_matches('.')))
        .map_err(|e| format!("dns.probe: {name}: {e}"))?;
    // Any id the reply must echo; the probe asks one question and waits for its answer only.
    let id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0x4f44, |d| (d.subsec_nanos() >> 8) as u16);
    let mut query = Message::new(id, MessageType::Query, OpCode::Query);
    query.add_query(Query::query(fqdn, RecordType::A));
    let bytes = query.to_vec().map_err(|e| format!("dns.probe: {e}"))?;
    let check = |transport: &str, reply: std::io::Result<Vec<u8>>| -> Result<(), String> {
        let reply = reply.map_err(|e| format!("dns.probe_{transport}: {address}: {e}"))?;
        let reply = Message::from_vec(&reply)
            .map_err(|e| format!("dns.probe_{transport}: {address}: {e}"))?;
        if reply.metadata.id != id || reply.metadata.message_type != MessageType::Response {
            return Err(format!(
                "dns.probe_{transport}: {address}: not a reply to the probe"
            ));
        }
        if expect_authority && !reply.metadata.authoritative {
            return Err(format!(
                "dns.probe_{transport}: {address}: {name} not answered from the zone"
            ));
        }
        Ok(())
    };
    check("udp", probe_udp(address, &bytes, timeout))?;
    check("tcp", probe_tcp(address, &bytes, timeout))
}

fn probe_udp(address: SocketAddr, query: &[u8], timeout: Duration) -> std::io::Result<Vec<u8>> {
    let local: SocketAddr = match address {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let socket = std::net::UdpSocket::bind(local)?;
    socket.set_read_timeout(Some(timeout))?;
    socket.connect(address)?;
    socket.send(query)?;
    let mut buffer = vec![0u8; 65_535];
    let read = socket.recv(&mut buffer)?;
    buffer.truncate(read);
    Ok(buffer)
}

fn probe_tcp(address: SocketAddr, query: &[u8], timeout: Duration) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect_timeout(&address, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let length = u16::try_from(query.len()).map_err(std::io::Error::other)?;
    stream.write_all(&length.to_be_bytes())?;
    stream.write_all(query)?;
    let mut length = [0u8; 2];
    stream.read_exact(&mut length)?;
    let mut buffer = vec![0u8; usize::from(u16::from_be_bytes(length))];
    stream.read_exact(&mut buffer)?;
    Ok(buffer)
}

/// One bound socket on `address`: a listening TCP socket, or a UDP socket.
fn socket(address: SocketAddr, tcp: bool) -> std::io::Result<rustix::fd::OwnedFd> {
    use rustix::net::{AddressFamily, SocketFlags, SocketType, bind, listen, socket_with, sockopt};
    let family = match address {
        SocketAddr::V4(_) => AddressFamily::INET,
        SocketAddr::V6(_) => AddressFamily::INET6,
    };
    let kind = if tcp {
        SocketType::STREAM
    } else {
        SocketType::DGRAM
    };
    let fd = socket_with(
        family,
        kind,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?;
    match address {
        SocketAddr::V4(_) => sockopt::set_ip_freebind(&fd, true)?,
        SocketAddr::V6(_) => sockopt::set_ipv6_freebind(&fd, true)?,
    }
    sockopt::set_socket_reuseaddr(&fd, true)?;
    bind(&fd, &address)?;
    if tcp {
        listen(&fd, 128)?;
    }
    Ok(fd)
}

struct Handler {
    zone: Arc<RwLock<Arc<Zone>>>,
    listen: IpAddr,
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
        let zone = self.zone.read().expect("zone lock").clone();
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
                let record =
                    Record::from_rdata(query.original().name().clone(), TTL, RData::A(A(address)));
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
            Answer::Forward => match forward(request.as_slice(), self.listen).await {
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

/// The resolvers the hub forwards to: `nameserver` lines that are not loopback and not the hub's own address.
pub fn upstreams(resolv_conf: &str, listen: IpAddr) -> Vec<IpAddr> {
    let found: Vec<IpAddr> = resolv_conf
        .lines()
        .filter_map(|line| line.trim().strip_prefix("nameserver"))
        .filter_map(|rest| rest.trim().split('%').next()?.parse().ok())
        .filter(|ip: &IpAddr| !ip.is_loopback() && !ip.is_unspecified() && *ip != listen)
        .collect();
    if found.is_empty() {
        FALLBACK.iter().map(|ip| IpAddr::V4(*ip)).collect()
    } else {
        found
    }
}

/// Sends the raw query to each upstream until one answers.
async fn forward(query: &[u8], listen: IpAddr) -> Option<Message> {
    let conf = tokio::fs::read_to_string(RESOLV_CONF)
        .await
        .unwrap_or_default();
    for upstream in upstreams(&conf, listen) {
        let target = SocketAddr::new(upstream, 53);
        let udp = tokio::time::timeout(UPSTREAM_TIMEOUT, ask_udp(query, target))
            .await
            .ok()
            .flatten();
        match udp {
            Some(reply) if !reply.metadata.truncation => return Some(reply),
            _ => {}
        }
        if let Some(reply) = tokio::time::timeout(UPSTREAM_TIMEOUT, ask_tcp(query, target))
            .await
            .ok()
            .flatten()
        {
            return Some(reply);
        }
    }
    None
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
#[path = "dns_tests.rs"]
mod tests;
