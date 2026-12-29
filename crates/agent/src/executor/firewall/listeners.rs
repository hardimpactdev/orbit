//! The sockets other machines can reach, from procfs: TCP listeners and unconnected UDP sockets, IPv4 and IPv6, each
//! named by the `comm` of the processes that hold it. Command lines and environments are never opened.
//!
//! [`served`] tells in the same way whether a daemon runs behind a Unix socket, without connecting to it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Instant;

use orbit_proto::firewall::audit::{Listener, Protocol};

/// A bound address of one socket.
type Endpoint = (Protocol, IpAddr, u16);

/// The files of `/proc/net`, and the state a socket that waits for anyone has in them: `TCP_LISTEN`, and `TCP_CLOSE`
/// for a UDP socket without a peer.
const TABLES: [(&str, Protocol, &str); 4] = [
    ("tcp", Protocol::Tcp, "0A"),
    ("tcp6", Protocol::Tcp, "0A"),
    ("udp", Protocol::Udp, "07"),
    ("udp6", Protocol::Udp, "07"),
];

/// `__SO_ACCEPTCON` in the flags of `/proc/net/unix`: the socket listens.
const SO_ACCEPTCON: u32 = 1 << 16;

/// Reads the listeners under `proc`, in order. One that several differently named processes hold is listed once for
/// each name; one that no readable process holds, such as a kernel socket, has none.
///
/// # Errors
///
/// A socket table that cannot be read or understood, or [`io::ErrorKind::TimedOut`] past `until`.
pub(super) fn read(proc: &Path, until: Instant) -> io::Result<Vec<Listener>> {
    let mut sockets: BTreeMap<u64, BTreeSet<Endpoint>> = BTreeMap::new();
    for (name, protocol, waiting) in TABLES {
        let file = match File::open(proc.join("net").join(name)) {
            Ok(file) => file,
            // A kernel without IPv6 has no such table, and so no such socket.
            Err(err) if err.kind() == io::ErrorKind::NotFound && name.ends_with('6') => continue,
            Err(err) => return Err(err),
        };
        for line in BufReader::new(file).lines().skip(1) {
            in_time(until)?;
            let line = line?;
            let (address, port, state, inode) = socket(&line)
                .ok_or_else(|| io::Error::other(format!("unreadable line in /proc/net/{name}")))?;
            if state == waiting && !address.is_loopback() {
                let endpoint = (protocol, address, port);
                sockets.entry(inode).or_default().insert(endpoint);
            }
        }
    }
    let mut names = holders(proc, &sockets, until)?;
    let mut out = BTreeSet::new();
    for (inode, endpoints) in sockets {
        let names: Vec<Option<String>> = match names.remove(&inode) {
            Some(names) => names.into_iter().map(Some).collect(),
            None => vec![None],
        };
        for (protocol, address, port) in endpoints {
            out.extend(names.iter().map(|process| Listener {
                protocol,
                address,
                port,
                process: process.clone(),
            }));
        }
    }
    Ok(out.into_iter().collect())
}

fn in_time(until: Instant) -> io::Result<()> {
    if Instant::now() < until {
        Ok(())
    } else {
        Err(io::ErrorKind::TimedOut.into())
    }
}

/// Both ends of every TCP connection that the process with the folder `process` holds, its own end first.
///
/// # Errors
///
/// Those of [`read`].
pub(super) fn connected(process: &Path, until: Instant) -> io::Result<Vec<super::revoke::Ends>> {
    let mut held = BTreeSet::new();
    for file in fs::read_dir(process.join("fd"))? {
        in_time(until)?;
        // A descriptor can close at any point of this walk.
        let target = fs::read_link(file?.path()).ok();
        held.extend(target.and_then(|target| inode(target.to_str()?)));
    }
    let mut out = Vec::new();
    for name in ["tcp", "tcp6"] {
        let file = match File::open(process.join("net").join(name)) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound && name == "tcp6" => continue,
            Err(err) => return Err(err),
        };
        for line in BufReader::new(file).lines().skip(1) {
            in_time(until)?;
            let line = line?;
            let bad = || io::Error::other(format!("unreadable line in net/{name}"));
            let (address, port, _, inode) = socket(&line).ok_or_else(bad)?;
            if held.contains(&inode) {
                let remote = line.split_ascii_whitespace().nth(2).and_then(endpoint);
                out.push((
                    SocketAddr::new(address, port),
                    remote.ok_or_else(bad)?.into(),
                ));
            }
        }
    }
    Ok(out)
}

/// `sl local_address rem_address st tx:rx tr:when retrnsmt uid timeout inode ...`: the local address, port, state and
/// inode.
fn socket(line: &str) -> Option<(IpAddr, u16, &str, u64)> {
    let fields: Vec<&str> = line.split_ascii_whitespace().collect();
    let (address, port) = endpoint(fields.get(1)?)?;
    Some((address, port, fields.get(3)?, fields.get(9)?.parse().ok()?))
}

/// One end as the table prints it. An IPv4 address in IPv6 form is the IPv4 address.
fn endpoint(text: &str) -> Option<(IpAddr, u16)> {
    let (address, port) = text.split_once(':')?;
    // Each 32-bit word of the address is printed as a number, so its bytes are in host order.
    let words = address
        .as_bytes()
        .chunks(8)
        .map(|word| u32::from_str_radix(std::str::from_utf8(word).ok()?, 16).ok())
        .map(|word| word.map(u32::to_ne_bytes))
        .collect::<Option<Vec<_>>>()?;
    let address = match words.as_slice() {
        [v4] => IpAddr::from(Ipv4Addr::from(*v4)),
        [_, _, _, _] => IpAddr::from(Ipv6Addr::from(<[u8; 16]>::try_from(words.concat()).ok()?)),
        _ => return None,
    };
    Some((address.to_canonical(), u16::from_str_radix(port, 16).ok()?))
}

/// Whether a process other than PID 1 holds every socket that listens at one of `paths`. systemd (PID 1) listens for a
/// stopped daemon and starts it on the first connection, so this looks only at who holds the socket.
///
/// # Errors
///
/// Those of [`read`].
pub(super) fn served(proc: &Path, paths: &[&str], until: Instant) -> io::Result<bool> {
    let mut listening = BTreeSet::new();
    for line in BufReader::new(File::open(proc.join("net/unix"))?)
        .lines()
        .skip(1)
    {
        in_time(until)?;
        // `Num RefCount Protocol Flags Type St Inode Path`; an unbound socket has no path.
        let line = line?;
        let fields: Vec<&str> = line.split_ascii_whitespace().collect();
        if !fields.get(7).is_some_and(|path| paths.contains(path)) {
            continue;
        }
        let bad = || io::Error::other("unreadable line in /proc/net/unix");
        let flags = u32::from_str_radix(fields[3], 16).map_err(|_| bad())?;
        if flags & SO_ACCEPTCON != 0 {
            listening.insert(fields[6].parse::<u64>().map_err(|_| bad())?);
        }
    }
    let mut held = BTreeSet::new();
    if !listening.is_empty() {
        for (process, sockets) in holding(proc, |inode| listening.contains(&inode), until)? {
            if process.file_name().is_some_and(|pid| pid != "1") {
                held.extend(sockets);
            }
        }
    }
    Ok(!listening.is_empty() && held == listening)
}

/// The process names that hold each wanted socket.
fn holders(
    proc: &Path,
    wanted: &BTreeMap<u64, BTreeSet<Endpoint>>,
    until: Instant,
) -> io::Result<BTreeMap<u64, BTreeSet<String>>> {
    let mut names: BTreeMap<u64, BTreeSet<String>> = BTreeMap::new();
    for (process, sockets) in holding(proc, |inode| wanted.contains_key(&inode), until)? {
        let Ok(comm) = fs::read(process.join("comm")) else {
            continue;
        };
        let comm = String::from_utf8_lossy(&comm);
        let comm = comm.strip_suffix('\n').unwrap_or(&comm);
        for inode in sockets {
            names.entry(inode).or_default().insert(comm.to_owned());
        }
    }
    Ok(names)
}

/// The processes, by their folder in `proc`, that hold wanted sockets, and which.
fn holding(
    proc: &Path,
    wanted: impl Fn(u64) -> bool,
    until: Instant,
) -> io::Result<Vec<(PathBuf, BTreeSet<u64>)>> {
    let mut out = Vec::new();
    for process in fs::read_dir(proc)? {
        in_time(until)?;
        let process = process?;
        let is_pid = process
            .file_name()
            .to_str()
            .is_some_and(|name| name.bytes().all(|b| b.is_ascii_digit()));
        // A process can end at any point of this walk; its sockets are then someone else's or gone.
        let Some(files) = is_pid
            .then(|| fs::read_dir(process.path().join("fd")).ok())
            .flatten()
        else {
            continue;
        };
        let mut held = BTreeSet::new();
        for file in files.map_while(Result::ok) {
            in_time(until)?;
            let inode = fs::read_link(file.path())
                .ok()
                .and_then(|target| inode(target.to_str()?));
            held.extend(inode.filter(|inode| wanted(*inode)));
        }
        if !held.is_empty() {
            out.push((process.path(), held));
        }
    }
    Ok(out)
}

/// The inode in `socket:[123]`. 0 is no inode.
fn inode(target: &str) -> Option<u64> {
    target
        .strip_prefix("socket:[")?
        .strip_suffix(']')?
        .parse()
        .ok()
        .filter(|inode| *inode != 0)
}
