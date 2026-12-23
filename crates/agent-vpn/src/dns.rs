//! The private DNS zone file on the `dns` role holder, and the check that a server answers it.
//!
//! The standalone `orbit-dns.service` (the `orbit-dns` build, `crates/dns`) owns port 53 and answers from
//! `<state>/vpn/dns.json`, which it reloads when the file changes. The Technician never binds port 53: it only validates
//! and publishes that file ([`ZoneFile`]), and asks the service over UDP and TCP whether it answers the published zone
//! ([`verify_answers`]).
//!
//! - [`ZoneFile::apply`] validates a zone before anything changes, then publishes it atomically (a new file renamed into
//!   place), so the service never reads half a zone. It answers the file's SHA-256 digest, which the Gateway compares
//!   with the zone it sent.
//! - [`ZoneFile::restore`] puts the previous zone back after one that did not verify, and [`ZoneFile::withdraw`]
//!   deletes the file when the role leaves the node. Deleting the file alone never stops `orbit-dns.service`, which
//!   keeps its last zone: retirement stops the service first.
//! - [`verify_answers`] speaks just enough of the DNS wire format (RFC 1035) to ask `A` questions and read the
//!   answers; it accepts only the authoritative answer the zone gives the asking address.

use std::{
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::zone::{Answer, Zone};

pub use orbit_vpn_zone::Published;

/// TTL of every answer (`PrivateDnsAnswerExpiry`): `orbit-vpn-zone`'s, which the tests pin to `orbit-proto`'s.
pub const TTL: u32 = orbit_vpn_zone::DNS_TTL;

/// The DNS port `orbit-dns.service` serves on.
pub const PORT: u16 = 53;

/// `<state>/vpn/dns.json`: the zone and its listen addresses, as `orbit-dns.service` reads them.
#[derive(Debug, Clone)]
pub struct ZoneFile {
    file: PathBuf,
}

impl ZoneFile {
    /// The zone file under the agent's state folder.
    pub fn new(state: &str) -> Self {
        Self {
            file: PathBuf::from(state).join("vpn").join("dns.json"),
        }
    }

    /// Where the zone is saved.
    pub fn path(&self) -> &Path {
        &self.file
    }

    /// The saved listen address and zone, validated. The file is never changed here.
    ///
    /// # Errors
    ///
    /// The file is unreadable or holds an invalid zone; the message names the file.
    pub fn saved(&self) -> Result<Option<Published>, String> {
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

    /// `dns.converge` (and an older Hub's `vpn.converge` DNS part): validates `published` and publishes it atomically.
    /// An invalid zone is refused before anything changes. Answers the listen addresses, the counts, the digest of the
    /// saved bytes and whether the file changed.
    ///
    /// # Errors
    ///
    /// `vpn.dns_zone_invalid` (nothing changed) or `vpn.dns_save_failed`.
    pub fn apply(&self, published: Published) -> Result<Value, String> {
        published.zone.validate()?;
        let bytes = published.to_bytes();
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
        Ok(json!({
            "listen": published.listen,
            "lan": published.lan,
            "records": published.zone.records.len(),
            "suffixes": published.zone.suffixes.len(),
            "digest": digest,
            "changed": changed,
        }))
    }

    /// Puts `previous` back after a zone that could not be verified: the zone saved before, or none.
    ///
    /// # Errors
    ///
    /// The previous zone could not be saved, or the new one deleted.
    pub fn restore(&self, previous: Option<Published>) -> Result<(), String> {
        match previous {
            Some(published) => self.apply(published).map(drop),
            None => self.withdraw().map(drop),
        }
    }

    /// Deletes the saved zone (the dns role leaves the node). Answers whether a zone was saved.
    ///
    /// # Errors
    ///
    /// `vpn.dns_withdraw_failed` when the file exists and cannot be deleted.
    pub fn withdraw(&self) -> Result<bool, String> {
        match fs::remove_file(&self.file) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!("vpn.dns_withdraw_failed: {e}")),
        }
    }
}

/// The SHA-256 of a file's bytes, as [`ZoneFile::apply`] answers it.
pub fn digest(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// How many zone names a probe asks at most.
const PROBE_NAMES: usize = 8;

/// Asks the server at `address` for names of `zone` over UDP and then TCP, and accepts only the authoritative answer
/// `zone` gives the asking address: proof that a server answering this zone owns the port. A zone with no names
/// accepts any reply.
///
/// # Errors
///
/// Which transport got no answer, or a wrong one.
pub fn probe(address: SocketAddr, zone: &Zone, timeout: Duration) -> Result<(), String> {
    verify_answers(address, zone, None, timeout)
}

/// [`probe`] that asks first the names whose answer differs from `previous`, so a server still answering the previous
/// zone fails: a stale answer is never taken for the new zone.
///
/// # Errors
///
/// Which transport and name got no answer, or a wrong one.
pub fn verify_answers(
    address: SocketAddr,
    zone: &Zone,
    previous: Option<&Zone>,
    timeout: Duration,
) -> Result<(), String> {
    let names = probe_names(zone, previous);
    let expect_zone = !names.is_empty();
    let names = if expect_zone {
        names
    } else {
        vec!["orbit-dns-probe.invalid".to_owned()]
    };
    for name in names {
        // Any id the reply must echo; the probe asks one question and waits for its answer only.
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0x4f44, |d| (d.subsec_nanos() >> 8) as u16);
        let query = wire::query(id, &name).map_err(|e| format!("dns.probe: {name}: {e}"))?;
        let check =
            |transport: &str, reply: std::io::Result<(Vec<u8>, IpAddr)>| -> Result<(), String> {
                let fail = |why: String| format!("dns.probe_{transport}: {address}: {why}");
                let (reply, source) = reply.map_err(|e| fail(e.to_string()))?;
                let reply = wire::Reply::parse(&reply).map_err(fail)?;
                if reply.id != id || !reply.response {
                    return Err(fail("not a reply to the probe".into()));
                }
                if !expect_zone {
                    return Ok(());
                }
                if !reply.authoritative || reply.rcode != 0 {
                    return Err(fail(format!("{name} not answered from the zone")));
                }
                let expected = match zone.answer(&name, true, source) {
                    Answer::Address(ip) => vec![ip],
                    Answer::NoData | Answer::Forward => Vec::new(),
                };
                if reply.addresses != expected {
                    return Err(fail(format!(
                        "{name} answered {:?}, the published zone answers {expected:?}",
                        reply.addresses
                    )));
                }
                Ok(())
            };
        check("udp", ask_udp(address, &query, timeout))?;
        check("tcp", ask_tcp(address, &query, timeout))?;
    }
    Ok(())
}

/// The zone names a probe asks, at most [`PROBE_NAMES`]: those whose answer changed from `previous` first.
fn probe_names(zone: &Zone, previous: Option<&Zone>) -> Vec<String> {
    let any = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    let mut names: Vec<(bool, String)> = zone
        .records
        .keys()
        .chain(zone.suffixes.keys())
        .map(|name| {
            let same = previous
                .is_some_and(|old| old.answer(name, true, any) == zone.answer(name, true, any));
            (same, name.clone())
        })
        .collect();
    names.sort();
    names.dedup_by(|a, b| a.1 == b.1);
    names
        .into_iter()
        .take(PROBE_NAMES)
        .map(|(_, name)| name)
        .collect()
}

fn ask_udp(
    address: SocketAddr,
    query: &[u8],
    timeout: Duration,
) -> std::io::Result<(Vec<u8>, IpAddr)> {
    let local: SocketAddr = match address {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let socket = std::net::UdpSocket::bind(local)?;
    socket.set_read_timeout(Some(timeout))?;
    socket.connect(address)?;
    let source = socket.local_addr()?.ip();
    socket.send(query)?;
    let mut buffer = vec![0u8; 65_535];
    let read = socket.recv(&mut buffer)?;
    buffer.truncate(read);
    Ok((buffer, source))
}

fn ask_tcp(
    address: SocketAddr,
    query: &[u8],
    timeout: Duration,
) -> std::io::Result<(Vec<u8>, IpAddr)> {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect_timeout(&address, timeout)?;
    let source = stream.local_addr()?.ip();
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let length = u16::try_from(query.len()).map_err(std::io::Error::other)?;
    stream.write_all(&length.to_be_bytes())?;
    stream.write_all(query)?;
    let mut length = [0u8; 2];
    stream.read_exact(&mut length)?;
    let mut buffer = vec![0u8; usize::from(u16::from_be_bytes(length))];
    stream.read_exact(&mut buffer)?;
    Ok((buffer, source))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The few parts of the DNS wire format (RFC 1035 section 4) the verifier needs: an `A` question, and a reply's
/// header and `A` answers.
pub mod wire {
    use std::net::Ipv4Addr;

    const QR: u16 = 0x8000;
    const AA: u16 = 0x0400;
    const RD: u16 = 0x0100;
    const TYPE_A: u16 = 1;
    const CLASS_IN: u16 = 1;
    const HEADER: usize = 12;

    /// A query for the `A` record of `name`, with recursion desired.
    ///
    /// # Errors
    ///
    /// `name` has an empty or too long label, or is too long as a whole.
    pub fn query(id: u16, name: &str) -> Result<Vec<u8>, String> {
        let mut out = Vec::with_capacity(HEADER + name.len() + 6);
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(&RD.to_be_bytes());
        out.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
        encode_name(&mut out, name)?;
        out.extend_from_slice(&TYPE_A.to_be_bytes());
        out.extend_from_slice(&CLASS_IN.to_be_bytes());
        Ok(out)
    }

    fn encode_name(out: &mut Vec<u8>, name: &str) -> Result<(), String> {
        let name = name.strip_suffix('.').unwrap_or(name);
        if name.len() > 253 {
            return Err("name too long".into());
        }
        for label in name.split('.') {
            let len = u8::try_from(label.len())
                .ok()
                .filter(|len| (1..=63).contains(len))
                .ok_or_else(|| format!("bad label {label:?}"))?;
            out.push(len);
            out.extend_from_slice(label.as_bytes());
        }
        out.push(0);
        Ok(())
    }

    /// What the verifier reads from a reply.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Reply {
        pub id: u16,
        /// The QR bit: a response, not a query.
        pub response: bool,
        /// The AA bit.
        pub authoritative: bool,
        /// RCODE: 0 is NOERROR.
        pub rcode: u8,
        /// The `IN A` answers, in order.
        pub addresses: Vec<Ipv4Addr>,
    }

    impl Reply {
        /// Reads the header, skips the questions and collects the `IN A` answers.
        ///
        /// # Errors
        ///
        /// The message is cut short or a name is malformed.
        pub fn parse(bytes: &[u8]) -> Result<Self, String> {
            let mut reader = Reader { bytes, at: 0 };
            let id = reader.u16()?;
            let flags = reader.u16()?;
            let questions = reader.u16()?;
            let answers = reader.u16()?;
            reader.u16()?;
            reader.u16()?;
            for _ in 0..questions {
                reader.skip_name()?;
                reader.take(4)?;
            }
            let mut addresses = Vec::new();
            for _ in 0..answers {
                reader.skip_name()?;
                let kind = reader.u16()?;
                let class = reader.u16()?;
                reader.take(4)?;
                let length = usize::from(reader.u16()?);
                let data = reader.take(length)?;
                if kind == TYPE_A && class == CLASS_IN && length == 4 {
                    addresses.push(Ipv4Addr::new(data[0], data[1], data[2], data[3]));
                }
            }
            Ok(Self {
                id,
                response: flags & QR != 0,
                authoritative: flags & AA != 0,
                rcode: (flags & 0x000f) as u8,
                addresses,
            })
        }
    }

    /// A query's id, name (lowercase, without the final dot), type and class, as a stand-in server reads it.
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn parse_query(bytes: &[u8]) -> Result<(u16, u16, String, u16, u16), String> {
        let mut reader = Reader { bytes, at: 0 };
        let id = reader.u16()?;
        let flags = reader.u16()?;
        if reader.u16()? != 1 {
            return Err("one question expected".into());
        }
        reader.take(6)?;
        let mut labels = Vec::new();
        loop {
            let len = usize::from(reader.take(1)?[0]);
            if len == 0 {
                break;
            }
            if len > 63 {
                return Err("compressed or bad label in a query".into());
            }
            labels.push(String::from_utf8_lossy(reader.take(len)?).to_ascii_lowercase());
        }
        let kind = reader.u16()?;
        let class = reader.u16()?;
        Ok((id, flags, labels.join("."), kind, class))
    }

    /// A reply to the query `query` (as [`parse_query`] read it, raw bytes included): authoritative with `address`
    /// when given, authoritative and empty (NODATA) for `Some(None)`, REFUSED for `None`.
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn reply(
        query: &[u8],
        flags: u16,
        answer: Option<Option<Ipv4Addr>>,
        ttl: u32,
    ) -> Vec<u8> {
        let question_end = {
            let mut at = HEADER;
            while at < query.len() && query[at] != 0 {
                at += usize::from(query[at]) + 1;
            }
            (at + 5).min(query.len())
        };
        let mut out = Vec::with_capacity(question_end + 16);
        out.extend_from_slice(&query[..2]);
        let (aa, rcode, count) = match answer {
            Some(Some(_)) => (AA, 0, 1u16),
            Some(None) => (AA, 0, 0),
            None => (0, 5, 0),
        };
        out.extend_from_slice(&(QR | aa | (flags & RD) | rcode).to_be_bytes());
        out.extend_from_slice(&[0, 1]);
        out.extend_from_slice(&count.to_be_bytes());
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&query[HEADER..question_end]);
        if let Some(Some(address)) = answer {
            out.extend_from_slice(&[0xc0, 0x0c]);
            out.extend_from_slice(&TYPE_A.to_be_bytes());
            out.extend_from_slice(&CLASS_IN.to_be_bytes());
            out.extend_from_slice(&ttl.to_be_bytes());
            out.extend_from_slice(&4u16.to_be_bytes());
            out.extend_from_slice(&address.octets());
        }
        out
    }

    struct Reader<'a> {
        bytes: &'a [u8],
        at: usize,
    }

    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
            let end = self
                .at
                .checked_add(n)
                .filter(|end| *end <= self.bytes.len());
            let end = end.ok_or("message cut short")?;
            let out = &self.bytes[self.at..end];
            self.at = end;
            Ok(out)
        }

        fn u16(&mut self) -> Result<u16, String> {
            let b = self.take(2)?;
            Ok(u16::from_be_bytes([b[0], b[1]]))
        }

        /// Skips a name: labels up to the root, or up to a compression pointer.
        fn skip_name(&mut self) -> Result<(), String> {
            loop {
                let len = self.take(1)?[0];
                match len & 0xc0 {
                    0 if len == 0 => return Ok(()),
                    0 => {
                        self.take(usize::from(len))?;
                    }
                    0xc0 => {
                        self.take(1)?;
                        return Ok(());
                    }
                    _ => return Err("bad label".into()),
                }
            }
        }
    }
}

/// A DNS server for tests that answers a zone like `orbit-dns` does, on UDP and TCP of one address: from the zone file
/// it reads at every query (a service that reloads), or from a fixed zone (a stale one). Names outside the zone get
/// REFUSED; it never forwards.
#[cfg(any(test, feature = "test-util"))]
pub mod stand_in {
    use std::{
        io::{Read, Write},
        net::{SocketAddr, TcpListener, TcpStream, UdpSocket},
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread::JoinHandle,
        time::Duration,
    };

    use super::{Answer, Published, TTL, Zone, wire};

    /// Where the stand-in takes its zone from.
    #[derive(Debug, Clone)]
    pub enum Source {
        /// `vpn/dns.json`, read at every query.
        File(PathBuf),
        /// One zone, whatever the file says.
        Fixed(Zone),
    }

    /// A running stand-in; it stops when dropped.
    pub struct StandIn {
        address: SocketAddr,
        stop: Arc<AtomicBool>,
        threads: Vec<JoinHandle<()>>,
    }

    impl StandIn {
        /// Serves `source` on UDP and TCP of `address`; port 0 takes one port free for both.
        ///
        /// # Errors
        ///
        /// The address cannot be bound.
        pub fn serve(address: SocketAddr, source: Source) -> std::io::Result<Self> {
            let (udp, tcp) = bind(address)?;
            Self::serve_on(udp, tcp, source)
        }

        /// Takes ownership of a reserved UDP/TCP pair without releasing the port between bind and start.
        ///
        /// # Errors
        ///
        /// The sockets have different addresses or cannot be configured.
        pub fn serve_on(udp: UdpSocket, tcp: TcpListener, source: Source) -> std::io::Result<Self> {
            let address = udp.local_addr()?;
            if address != tcp.local_addr()? {
                return Err(std::io::Error::other("DNS sockets must share one address"));
            }
            udp.set_read_timeout(Some(Duration::from_millis(20)))?;
            tcp.set_nonblocking(true)?;
            let stop = Arc::new(AtomicBool::new(false));
            let udp_thread = {
                let (stop, source) = (stop.clone(), source.clone());
                std::thread::spawn(move || {
                    let mut buffer = [0u8; 4096];
                    while !stop.load(Ordering::SeqCst) {
                        if let Ok((read, from)) = udp.recv_from(&mut buffer)
                            && let Some(reply) = answer(&source, &buffer[..read], from)
                        {
                            let _ = udp.send_to(&reply, from);
                        }
                    }
                })
            };
            let tcp_thread = {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        match tcp.accept() {
                            Ok((stream, from)) => {
                                let _ = serve_tcp(stream, from, &source);
                            }
                            Err(_) => std::thread::sleep(Duration::from_millis(10)),
                        }
                    }
                })
            };
            Ok(Self {
                address,
                stop,
                threads: vec![udp_thread, tcp_thread],
            })
        }

        /// The address and port it serves.
        pub fn address(&self) -> SocketAddr {
            self.address
        }
    }

    impl Drop for StandIn {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            for thread in self.threads.drain(..) {
                let _ = thread.join();
            }
        }
    }

    /// Reserves UDP and TCP together for [`StandIn::serve_on`]. Port zero selects a port free for both.
    ///
    /// # Errors
    ///
    /// The address cannot be bound.
    pub fn bind(address: SocketAddr) -> std::io::Result<(UdpSocket, TcpListener)> {
        if address.port() != 0 {
            return Ok((UdpSocket::bind(address)?, TcpListener::bind(address)?));
        }
        let mut tries = 0;
        loop {
            let udp = UdpSocket::bind(address)?;
            match TcpListener::bind(udp.local_addr()?) {
                Ok(tcp) => return Ok((udp, tcp)),
                Err(_) if tries < 64 => tries += 1,
                Err(e) => return Err(e),
            }
        }
    }

    fn serve_tcp(mut stream: TcpStream, from: SocketAddr, source: &Source) -> std::io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut length = [0u8; 2];
        stream.read_exact(&mut length)?;
        let mut query = vec![0u8; usize::from(u16::from_be_bytes(length))];
        stream.read_exact(&mut query)?;
        if let Some(reply) = answer(source, &query, from) {
            let length = u16::try_from(reply.len()).map_err(std::io::Error::other)?;
            stream.write_all(&length.to_be_bytes())?;
            stream.write_all(&reply)?;
        }
        Ok(())
    }

    fn answer(source: &Source, query: &[u8], from: SocketAddr) -> Option<Vec<u8>> {
        let (_, flags, name, kind, class) = wire::parse_query(query).ok()?;
        let zone = match source {
            Source::Fixed(zone) => zone.clone(),
            Source::File(file) => std::fs::read(file)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Published>(&bytes).ok())
                .map(|published| published.zone)
                .unwrap_or_default(),
        };
        let answer = if class == 1 {
            zone.answer(&name, kind == 1, from.ip())
        } else {
            Answer::Forward
        };
        let answer = match answer {
            Answer::Address(address) => Some(Some(address)),
            Answer::NoData => Some(None),
            Answer::Forward => None,
        };
        Some(wire::reply(query, flags, answer, TTL))
    }
}

#[cfg(test)]
#[path = "dns_tests.rs"]
mod tests;
