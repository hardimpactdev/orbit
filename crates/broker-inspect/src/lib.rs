//! The read-only host read of an installed `nats-server`: its systemd unit file, its main process and the config it
//! reads, its TCP listeners and any other process on the broker's ports, and the owner of its `JetStream` store.
//!
//! The `nats` role's Orbit Agent answers the Hub's `nats.inspect` call with [`inspect`], and the Hub's own
//! `orbit-hub broker-adopt` reads a broker on the serving host itself, which runs no Orbit Agent, with the same
//! function. Everything here reads files under `/etc`, the store and `/proc`; nothing writes, signals or starts
//! anything. A [`BrokerInspection`] holds public facts only: SHA-256 digests stand for files, and secret-bearing
//! command-line values read `[REDACTED]`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use orbit_proto::nats::STORE_DIR;
use orbit_proto::rpc::{BrokerInspect, BrokerInspection};
use sha2::{Digest as _, Sha256};

/// The broker's unit, named as nats-server names it.
pub const UNIT: &str = "nats-server.service";
/// The user the broker runs as, and that owns its store.
pub const STORE_USER: &str = "nats";
/// The broker's config file.
pub const CONFIG: &str = "/etc/nats/nats.conf";

/// The files the read looks at. Tests point them at a scratch folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// The config file the role writes, [`CONFIG`].
    pub config: String,
    /// The unit file.
    pub unit_file: String,
    /// The `JetStream` store, [`STORE_DIR`].
    pub store: String,
}

impl Default for Paths {
    fn default() -> Self {
        Self {
            config: CONFIG.into(),
            unit_file: format!("/etc/systemd/system/{UNIT}"),
            store: STORE_DIR.into(),
        }
    }
}

/// What the host shows of the broker before anything changes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Observed {
    /// The unit file at [`Paths::unit_file`], when present.
    pub unit_file: Option<String>,
    /// The unit's live main process.
    pub main_pid: Option<u32>,
    /// The config file the main process was started with (`-c`/`--config`).
    pub config_arg: Option<String>,
    /// The live config at [`Paths::config`] with its includes, when present.
    pub config: Option<String>,
    /// The TCP listeners of the main process.
    pub listeners: BTreeSet<SocketAddr>,
    /// Listeners on the broker's ports held by another process (`None` when no process here holds the socket).
    pub foreign: Vec<(SocketAddr, Option<u32>)>,
    /// The owner of an existing store folder.
    pub store_owner: Option<String>,
}

/// The uid of local user `name` in `passwd` text (`/etc/passwd`), when it has one.
pub fn passwd_uid(passwd: &str, name: &str) -> Option<u32> {
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next() == Some(name))
            .then(|| fields.nth(1).and_then(|uid| uid.parse().ok()))
            .flatten()
    })
}

/// The SHA-256 of a file, lowercase hex.
///
/// # Errors
/// Fails when the file cannot be read.
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    use std::fmt::Write as _;

    let mut hash = Sha256::new();
    std::io::copy(&mut fs::File::open(path)?, &mut hash)?;
    Ok(hash.finalize().iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    }))
}

fn vanished(error: &std::io::Error) -> bool {
    const ESRCH: i32 = 3;
    error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(ESRCH)
}

/// The `/proc/<pid>` folders under `proc_root`.
fn proc_pids(proc_root: &Path) -> std::io::Result<Vec<std::path::PathBuf>> {
    let mut pids = Vec::new();
    for entry in fs::read_dir(proc_root)? {
        let entry = entry?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
        {
            pids.push(entry.path());
        }
    }
    Ok(pids)
}

/// Reads one `/proc/<pid>/...` entry: `None` when the process exited during the scan, an error naming the entry for
/// anything else, so the read fails closed.
fn proc_entry<T>(
    path: &Path,
    read: impl FnOnce(&Path) -> std::io::Result<T>,
) -> std::io::Result<Option<T>> {
    match read(path) {
        Ok(value) => Ok(Some(value)),
        Err(error) if vanished(&error) => Ok(None),
        Err(error) => Err(std::io::Error::new(
            error.kind(),
            format!("{}: {error}", path.display()),
        )),
    }
}

/// The value of the first `key` in nats-server config text: `key: value`, `key = value` or `key value`, quoted or
/// bare. Comments (`#`, `//`) are skipped.
pub fn value_of(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let line = strip_comment(line);
        let mut from = 0;
        while let Some(at) = line[from..].find(key).map(|at| at + from) {
            from = at + key.len();
            let before = line[..at].chars().next_back();
            if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                continue;
            }
            let rest = &line[from..];
            if rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
                continue;
            }
            let rest = rest
                .trim_start()
                .trim_start_matches([':', '='])
                .trim_start();
            let value = match rest.chars().next() {
                Some(q @ ('"' | '\'')) => rest[1..].split(q).next().unwrap_or(""),
                Some(_) => rest
                    .split(|c: char| c.is_whitespace() || matches!(c, ',' | '}' | ';' | ']'))
                    .next()
                    .unwrap_or(""),
                None => "",
            };
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

/// The `JetStream` store a config names (`store_dir`, or its `storedir` spelling).
pub fn store_dir(text: &str) -> Option<String> {
    value_of(text, "store_dir").or_else(|| value_of(text, "storedir"))
}

/// The users a config's auth callout lets in directly (`auth_users`). `nats-server` refuses to reload a config that
/// changes them, so a running broker takes another set only on a restart.
pub fn callout_users(text: &str) -> BTreeSet<String> {
    let text: String = text
        .lines()
        .flat_map(|line| [strip_comment(line), "\n"])
        .collect();
    let Some((_, rest)) = text.split_once("auth_users") else {
        return BTreeSet::new();
    };
    let Some((_, list)) = rest.split_once('[') else {
        return BTreeSet::new();
    };
    list.split(']')
        .next()
        .unwrap_or("")
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|user| !user.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Whether `token` appears as a whole word outside comments.
pub fn has_token(text: &str, token: &str) -> bool {
    text.lines().any(|line| {
        let line = strip_comment(line);
        line.match_indices(token).any(|(at, _)| {
            let word = |c: char| c.is_alphanumeric() || c == '_';
            !line[..at].chars().next_back().is_some_and(word)
                && !line[at + token.len()..].chars().next().is_some_and(word)
        })
    })
}

/// A config line without surrounding space, or empty when it is a comment.
pub fn strip_comment(line: &str) -> &str {
    let line = line.trim();
    if line.starts_with('#') || line.starts_with("//") {
        ""
    } else {
        line
    }
}

/// The config at `path` with each `include` line replaced by the file it names (relative to `path`'s folder).
pub fn effective_config(path: &Path) -> Option<String> {
    fn expand(path: &Path, depth: u8, out: &mut String) -> Option<()> {
        let text = fs::read_to_string(path).ok()?;
        for line in text.lines() {
            let included = strip_comment(line)
                .strip_prefix("include")
                .filter(|rest| rest.starts_with(char::is_whitespace))
                .map(|rest| rest.trim().trim_end_matches(';').trim_matches(['"', '\'']));
            match included {
                Some(name) if depth < 8 => {
                    let folder = path.parent().unwrap_or(Path::new("/"));
                    expand(&folder.join(name), depth + 1, out)?;
                }
                _ => {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        Some(())
    }
    let mut out = String::new();
    expand(path, 0, &mut out).map(|()| out)
}

/// The `-c`/`--config` argument of a NUL-separated command line.
pub fn config_arg(cmdline: &[u8]) -> Option<String> {
    let args: Vec<String> = cmdline
        .split(|b| *b == 0)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    args.iter()
        .enumerate()
        .find_map(|(i, arg)| match arg.as_str() {
            "-c" | "--config" | "-config" => args.get(i + 1).cloned(),
            other => other
                .strip_prefix("-c=")
                .or_else(|| other.strip_prefix("--config="))
                .map(str::to_owned),
        })
}

/// Which of `/proc/net/tcp` and `/proc/net/tcp6` a socket table came from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    V4,
    V6,
}

/// The listening TCP sockets in `/proc/net/tcp` (or `tcp6` for [`Family::V6`]) text, with their inodes.
fn parse_listeners(text: &str, family: Family) -> Vec<(SocketAddr, u64)> {
    const LISTEN: &str = "0A";
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 10 || fields[3] != LISTEN {
                return None;
            }
            let (ip, port) = fields[1].split_once(':')?;
            let port = u16::from_str_radix(port, 16).ok()?;
            let word = |hex: &str| u32::from_str_radix(hex, 16).ok().map(u32::to_le_bytes);
            let ip = if family == Family::V6 {
                if ip.len() != 32 {
                    return None;
                }
                let mut bytes = [0u8; 16];
                for (i, chunk) in bytes.chunks_mut(4).enumerate() {
                    chunk.copy_from_slice(&word(&ip[i * 8..i * 8 + 8])?);
                }
                let ip = Ipv6Addr::from(bytes);
                ip.to_ipv4_mapped().map_or(IpAddr::V6(ip), IpAddr::V4)
            } else {
                IpAddr::V4(Ipv4Addr::from(word(ip)?))
            };
            Some((SocketAddr::new(ip, port), fields[9].parse().ok()?))
        })
        .collect()
}

/// The process holding each socket inode in `wanted`, from the `fd` links under `proc_root`.
fn socket_owners(proc_root: &Path, wanted: &BTreeSet<u64>) -> std::io::Result<BTreeMap<u64, u32>> {
    let mut owners = BTreeMap::new();
    for pid_dir in proc_pids(proc_root)? {
        let Some(pid) = pid_dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Some(fds) = proc_entry(&pid_dir.join("fd"), |dir| {
            fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()
        })?
        else {
            continue;
        };
        for fd in fds {
            let Ok(link) = fs::read_link(fd.path()) else {
                continue;
            };
            let inode = link
                .to_str()
                .and_then(|l| l.strip_prefix("socket:["))
                .and_then(|l| l.strip_suffix(']'))
                .and_then(|n| n.parse::<u64>().ok());
            if let Some(inode) = inode.filter(|i| wanted.contains(i)) {
                owners.insert(inode, pid);
            }
        }
    }
    Ok(owners)
}

/// Reads the host as [`Observed`] from `proc_root`, given the unit's main process.
///
/// `store_uid` is the uid of the `nats` user, when the host has one: a store it owns reads `nats`, any other `uid N`.
///
/// # Errors
/// Fails when `proc_root`'s socket tables or a process's open files cannot be read.
pub fn observe(
    ports: &BTreeSet<u16>,
    paths: &Paths,
    proc_root: &Path,
    main_pid: Option<u32>,
    store_uid: Option<u32>,
) -> Result<Observed, String> {
    let mut sockets = Vec::new();
    for (file, family) in [("net/tcp", Family::V4), ("net/tcp6", Family::V6)] {
        match fs::read_to_string(proc_root.join(file)) {
            Ok(text) => sockets.extend(parse_listeners(&text, family)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && family == Family::V6 => {}
            Err(e) => return Err(format!("read {}: {e}", proc_root.join(file).display())),
        }
    }
    let inodes = sockets.iter().map(|(_, inode)| *inode).collect();
    let owners = socket_owners(proc_root, &inodes).map_err(|e| format!("read sockets: {e}"))?;
    let mut observed = Observed {
        unit_file: fs::read_to_string(&paths.unit_file).ok(),
        main_pid,
        config_arg: main_pid
            .and_then(|pid| fs::read(proc_root.join(format!("{pid}/cmdline"))).ok())
            .and_then(|cmdline| config_arg(&cmdline)),
        config: effective_config(Path::new(&paths.config)),
        store_owner: match fs::metadata(&paths.store) {
            Ok(meta) if store_uid == Some(meta.uid()) => Some(STORE_USER.to_owned()),
            Ok(meta) => Some(format!("uid {}", meta.uid())),
            Err(_) => None,
        },
        ..Observed::default()
    };
    for (addr, inode) in sockets {
        let owner = owners.get(&inode).copied();
        if owner.is_some() && owner == main_pid {
            observed.listeners.insert(addr);
        } else if ports.contains(&addr.port()) {
            observed.foreign.push((addr, owner));
        }
    }
    Ok(observed)
}

/// Answers the Hub's installed-broker probe ([`BrokerInspect`]): the same host read as [`observe`], plus the running
/// executable, its arguments and public config facts. Reads only; never signals, writes or starts anything.
///
/// # Errors
/// Fails like [`observe`].
pub fn inspect(
    call: &BrokerInspect,
    paths: &Paths,
    proc_root: &Path,
    main_pid: Option<u32>,
    store_uid: Option<u32>,
) -> Result<BrokerInspection, String> {
    let ports = call.ports.iter().copied().collect();
    let o = observe(&ports, paths, proc_root, main_pid, store_uid)?;
    let process = |entry: &str| main_pid.map(|pid| proc_root.join(format!("{pid}/{entry}")));
    let exe = process("exe");
    let text = o.config.as_deref().unwrap_or("");
    let websocket_cert_file = value_of(text, "cert_file");
    let exec_start = o.unit_file.as_deref().and_then(exec_program);
    Ok(BrokerInspection {
        unit: UNIT.to_owned(),
        exec_start_resolved: exec_start
            .as_deref()
            .and_then(|program| fs::canonicalize(program).ok())
            .map(|path| path.display().to_string()),
        exec_start,
        main_pid,
        executable: exe
            .as_ref()
            .and_then(|exe| fs::read_link(exe).ok())
            .map(|path| path.display().to_string()),
        executable_sha256: exe.and_then(|exe| sha256_file(&exe).ok()),
        args: process("cmdline")
            .and_then(|cmdline| fs::read(cmdline).ok())
            .map_or_else(Vec::new, |cmdline| redacted_args(&cmdline)),
        config_path: o.config_arg,
        config_sha256: o
            .config
            .as_deref()
            .map(|text| orbit_proto::pki::sha256_hex(text.as_bytes())),
        server_name: value_of(text, "server_name"),
        jetstream: has_token(text, "jetstream"),
        store_dir: store_dir(text),
        store_owner: o.store_owner,
        issuer: value_of(text, "issuer"),
        users: nkey_users(text),
        websocket_certificate_sha256: websocket_cert_file
            .as_deref()
            .and_then(|path| fs::read_to_string(path).ok())
            .and_then(|pem| {
                first_certificate(&pem).map(|c| orbit_proto::pki::sha256_hex(c.as_bytes()))
            }),
        websocket_cert_file,
        listeners: o.listeners.into_iter().collect(),
        foreign: o.foreign.into_iter().map(|(addr, _)| addr).collect(),
    })
}

/// The program a unit file's `ExecStart=` runs.
pub fn exec_program(unit: &str) -> Option<String> {
    unit.lines()
        .filter_map(|line| line.trim().strip_prefix("ExecStart="))
        .find_map(|exec| {
            exec.trim_start_matches(['-', '@', '+', '!', ':'])
                .split_whitespace()
                .next()
                .map(str::to_owned)
        })
}

/// A NUL-separated command line with the value of each secret-bearing nats-server flag replaced.
pub fn redacted_args(cmdline: &[u8]) -> Vec<String> {
    const SECRET: &[&str] = &["--user", "--pass", "--auth", "--routes", "--cluster"];
    let mut out = Vec::new();
    let mut hide_next = false;
    for arg in cmdline.split(|b| *b == 0).filter(|a| !a.is_empty()) {
        let arg = String::from_utf8_lossy(arg);
        if std::mem::take(&mut hide_next) {
            out.push(orbit_redact::REDACTED.to_owned());
            continue;
        }
        let flag = arg.split_once('=').map_or(arg.as_ref(), |(flag, _)| flag);
        let secret = SECRET.iter().any(|s| flag == *s || flag == &s[1..]);
        match (secret, arg.split_once('=')) {
            (true, Some((flag, _))) => out.push(format!("{flag}={}", orbit_redact::REDACTED)),
            (true, None) => {
                hide_next = true;
                out.push(arg.into_owned());
            }
            (false, _) => out.push(orbit_redact::redact_credentials(&arg)),
        }
    }
    out
}

/// The nkey user public keys a config names: 56-character base32 words starting with `U`.
pub fn nkey_users(text: &str) -> Vec<String> {
    let users: BTreeSet<String> = text
        .lines()
        .map(strip_comment)
        .flat_map(|line| line.split(|c: char| !c.is_ascii_alphanumeric()))
        .filter(|word| {
            word.len() == 56
                && word.starts_with('U')
                && word
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b))
        })
        .map(str::to_owned)
        .collect();
    users.into_iter().collect()
}

/// The first certificate block of a PEM file that may also hold the key; the key is never returned.
pub fn first_certificate(pem: &str) -> Option<&str> {
    const END: &str = "-----END CERTIFICATE-----";
    let start = pem.find("-----BEGIN CERTIFICATE-----")?;
    let end = pem[start..].find(END)? + start + END.len();
    Some(&pem[start..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callout_users_are_the_auth_users_alone_outside_comments() {
        let users = |text: &str| callout_users(text).into_iter().collect::<Vec<_>>();
        let text = "# auth_users: [ UOLD ]\naccounts { ORBIT { users: [ { nkey: UOTHER } ] } }\n\
             authorization { auth_callout { issuer: A, auth_users: [ UHUB,\n \"UGATEWAY\" ] } }\n";
        assert_eq!(users(text), ["UGATEWAY", "UHUB"]);
        assert_eq!(users("listen: 127.0.0.1:4222\n"), [""; 0]);
    }
}
