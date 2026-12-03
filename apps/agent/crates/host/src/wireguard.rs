//! The public key and allowed-IP peer set of one live interface.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use crypto_box::SecretKey;
use serde::{Deserialize, Serialize};

use crate::conditional::{conflict, object};
use zeroize::Zeroizing;

use crate::{bounded, invalid, Failure, System};

type Peers = BTreeMap<String, BTreeSet<String>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFile {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Interface {
    interface: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ensure {
    interface: String,
    public_key: String,
    peers: Vec<Peer>,
    settings: Option<Settings>,
    from_peers: Option<Peers>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Settings {
    listen_port: u16,
    fwmark: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Peer {
    public_key: String,
    allowed_ips: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct PublicKey {
    public_key: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct PeerSet {
    peers: Peers,
}

/// Derives only the public key from one node-local `WireGuard` private key file.
///
/// # Errors
///
/// Invalid path, failed read or malformed key file.
pub fn wireguard_key_read(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<PublicKey, Failure> {
    let KeyFile { path } = object(input)?;
    if !bounded(&path) {
        return Err(invalid("WireGuard key file"));
    }
    let file = crate::private_file::private_contents(system, &path, 45).map_err(|_| failure())?;
    let public_key = file
        .map(|bytes| {
            let wire = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
            let mut key = Zeroizing::new([0; 32]);
            let length = STANDARD
                .decode_slice(wire, &mut *key)
                .map_err(|_| failure())?;
            if length != key.len() || key.iter().all(|&b| b == 0) {
                return Err(failure());
            }
            Ok(STANDARD.encode(SecretKey::from(*key).public_key().as_bytes()))
        })
        .transpose()?;
    Ok(PublicKey { public_key })
}

#[derive(Debug, Serialize)]
pub struct LinkState {
    public_key: Option<String>,
    up: bool,
    listen_port: u16,
    fwmark: u32,
}

#[derive(Deserialize)]
struct Link {
    ifname: String,
    flags: Vec<String>,
}

/// Observes public settings and administrative state of one live interface.
/// # Errors
/// Invalid interface, failed read or malformed link state.
pub fn wireguard_link_read(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<LinkState, Failure> {
    let Interface { interface } = object(input)?;
    validate_interface(&interface)?;
    let output = system
        .run_clean(
            Duration::from_secs(3),
            &["/usr/sbin/ip", "-json", "link", "show", "dev", &interface].map(str::to_owned),
        )
        .map_err(|_| failure())?;
    let links: Vec<Link> = serde_json::from_str(&output).map_err(|_| failure())?;
    let [link] = links.as_slice() else {
        return Err(failure());
    };
    if link.ifname != interface {
        return Err(failure());
    }
    let Settings {
        listen_port,
        fwmark,
    } = settings(system, &interface)?;
    Ok(LinkState {
        public_key: key(system, &interface)?,
        up: link.flags.iter().any(|flag| flag == "UP"),
        listen_port,
        fwmark,
    })
}

fn settings(system: &impl System, interface: &str) -> Result<Settings, Failure> {
    let setting = |field: &str| {
        command(
            system,
            vec!["show".to_owned(), interface.to_owned(), field.to_owned()],
        )
    };
    let listen_port = setting("listen-port")?
        .trim()
        .parse()
        .map_err(|_| failure())?;
    let mark = setting("fwmark")?;
    let fwmark = match mark.trim() {
        "off" => 0,
        hex => hex
            .strip_prefix("0x")
            .and_then(|value| u32::from_str_radix(value, 16).ok())
            .ok_or_else(failure)?,
    };
    Ok(Settings {
        listen_port,
        fwmark,
    })
}

/// Reads public peer keys and allowed IPs independently of a write.
///
/// # Errors
///
/// Invalid interface, failed read or malformed peer state.
pub fn wireguard_peers_read(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<PeerSet, Failure> {
    let Interface { interface } = object(input)?;
    validate_interface(&interface)?;
    Ok(PeerSet {
        peers: peers(system, &interface)?,
    })
}

/// Converges the public peer set and optional settings while retaining the installed key.
///
/// # Errors
///
/// Invalid input, an unexpected interface key, failed write or failed read-back.
pub fn wireguard_peers_ensure(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<u32, Failure> {
    let Ensure {
        interface,
        public_key,
        peers: requested,
        settings: desired_settings,
        from_peers,
    } = object(input)?;
    validate_interface(&interface)?;
    if !valid_key(&public_key)
        || requested.len() > 128
        || desired_settings
            .as_ref()
            .is_some_and(|settings| settings.listen_port == 0)
    {
        return Err(invalid("WireGuard key or peer count"));
    }
    let mut desired = Peers::new();
    let mut prefixes = BTreeSet::new();
    for peer in requested {
        if !valid_key(&peer.public_key)
            || peer.public_key == public_key
            || peer.allowed_ips.len() > 32
        {
            return Err(invalid("WireGuard peer"));
        }
        let mut allowed = BTreeSet::new();
        for address in peer.allowed_ips {
            let prefix = cidr(&address).ok_or_else(|| invalid("WireGuard allowed IP"))?;
            if !prefixes.insert(prefix.clone()) {
                return Err(invalid("duplicate WireGuard allowed IP"));
            }
            allowed.insert(prefix);
        }
        if desired.insert(peer.public_key, allowed).is_some() {
            return Err(invalid("duplicate WireGuard peer"));
        }
    }
    if key(system, &interface)?.as_ref() != Some(&public_key) {
        return Err(conflict());
    }
    let live = peers(system, &interface)?;
    if let Some(before) = &from_peers {
        if before.len() > 128 || (live != *before && live != desired) {
            return Err(conflict());
        }
    }

    let mut args = vec!["set".to_owned(), interface.clone()];
    let mut changes = 0;
    if let Some(wanted) = &desired_settings {
        let current = settings(system, &interface)?;
        if current.listen_port != wanted.listen_port {
            args.extend(["listen-port".to_owned(), wanted.listen_port.to_string()]);
            changes += 1;
        }
        if current.fwmark != wanted.fwmark {
            args.extend(["fwmark".to_owned(), wanted.fwmark.to_string()]);
            changes += 1;
        }
    }
    for removed in live.keys().filter(|peer| !desired.contains_key(*peer)) {
        args.extend(["peer".to_owned(), removed.clone(), "remove".to_owned()]);
        changes += 1;
    }
    for (peer, allowed) in desired
        .iter()
        .filter(|(peer, allowed)| live.get(*peer) != Some(*allowed))
    {
        args.extend([
            "peer".to_owned(),
            peer.clone(),
            "allowed-ips".to_owned(),
            allowed.iter().cloned().collect::<Vec<_>>().join(","),
        ]);
        changes += 1;
    }
    if changes != 0 {
        if key(system, &interface)?.as_ref() != Some(&public_key)
            || (from_peers.is_some() && peers(system, &interface)? != live)
        {
            return Err(conflict());
        }
        command(system, args)?;
        if key(system, &interface)?.as_ref() != Some(&public_key)
            || peers(system, &interface)? != desired
        {
            return Err(conflict());
        }
        if let Some(wanted) = &desired_settings {
            if settings(system, &interface)? != *wanted {
                return Err(conflict());
            }
        }
    }
    Ok(changes)
}

const DNS_HOOK_PREFIX: &str = "PostUp = resolvectl dns %i ";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DnsHook {
    interface: String,
    configuration: String,
    lock: String,
    recovery_markers: Vec<String>,
    public_key: String,
    from_sha256: String,
    server: IpAddr,
    domains: Vec<String>,
}

/// Ensures the managed split-DNS hook of the existing Orbit peer, under the native peer writer lock.
///
/// # Errors
///
/// Refuses invalid policy, an unrelated live key, pending recovery, a stale digest or a missing Interface section or ambiguous hook.
pub fn wireguard_dns_hook_ensure(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<u32, Failure> {
    let DnsHook {
        interface, configuration, lock, recovery_markers, public_key, from_sha256, server, domains,
    } = object(input)?;
    validate_interface(&interface)?;
    if !crate::absolute(&configuration)
        || !crate::absolute(&lock)
        || recovery_markers.len() > 4
        || recovery_markers.iter().any(|path| !crate::absolute(path))
        || !valid_key(&public_key)
        || domains.is_empty()
        || domains.len() > 512
        || domains.iter().any(|domain| {
            domain.is_empty()
                || domain.len() > 253
                || !domain.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
        })
    {
        return Err(invalid("WireGuard peer DNS policy"));
    }
    let routing = domains.iter().map(|domain| format!(r"\~{domain}")).collect::<Vec<_>>().join(" ");
    let hook = format!("{DNS_HOOK_PREFIX}{server}; resolvectl domain %i {routing}");
    let _guard = crate::lock::exclusive(system, &lock, crate::lock::WAIT)?;
    for marker in &recovery_markers {
        match std::fs::symlink_metadata(system.path(marker)) {
            Ok(_) => return Err(Failure::new("wireguard.peer_recovery_pending", "an earlier peer transaction needs recovery")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(failure()),
        }
    }
    if key(system, &interface)?.as_ref() != Some(&public_key) {
        return Err(conflict());
    }
    crate::line::line_ensure(system, &serde_json::json!({
        "path": configuration,
        "state": "present",
        "line": hook,
        "existing": {"section": "Interface", "prefix": DNS_HOOK_PREFIX, "insert_if_missing": true},
        "from_sha256": from_sha256,
    }))
}

fn validate_interface(name: &str) -> Result<(), Failure> {
    if name.is_empty()
        || name.len() > 15
        || matches!(name, "all" | "." | "..")
        || !name.as_bytes()[0].is_ascii_alphanumeric()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(invalid("WireGuard interface"));
    }
    Ok(())
}

fn valid_key(key: &str) -> bool {
    key.len() == 44
        && STANDARD
            .decode(key)
            .is_ok_and(|bytes| bytes.len() == 32 && bytes.iter().any(|&b| b != 0))
}

fn cidr(value: &str) -> Option<String> {
    let (ip, bits) = value.split_once('/')?;
    let ip: IpAddr = ip.parse().ok()?;
    let bits: u32 = bits.parse().ok()?;
    let (number, width) = match ip {
        IpAddr::V4(ip) => (u128::from(u32::from(ip)), 32),
        IpAddr::V6(ip) => (u128::from(ip), 128),
    };
    if bits > width || (bits..width).any(|bit| number & (1 << (width - bit - 1)) != 0) {
        return None;
    }
    Some(format!("{ip}/{bits}"))
}

fn failure() -> Failure {
    Failure::new(
        "wireguard.command_failed",
        "WireGuard public state unavailable or could not be applied",
    )
}

fn command(system: &impl System, arguments: Vec<String>) -> Result<String, Failure> {
    let mut argv = vec!["/usr/bin/wg".to_owned()];
    argv.extend(arguments);
    system
        .run_clean(Duration::from_secs(3), &argv)
        .map_err(|_| failure())
}

fn key(system: &impl System, name: &str) -> Result<Option<String>, Failure> {
    let output = command(
        system,
        vec!["show".to_owned(), name.to_owned(), "public-key".to_owned()],
    )?;
    match output.trim() {
        "(none)" => Ok(None),
        key if valid_key(key) => Ok(Some(key.to_owned())),
        _ => Err(failure()),
    }
}

fn peers(system: &impl System, name: &str) -> Result<Peers, Failure> {
    let output = command(
        system,
        vec!["show".to_owned(), name.to_owned(), "allowed-ips".to_owned()],
    )?;
    if output.len() > 24 * 1024 {
        return Err(failure());
    }
    let mut result = Peers::new();
    for line in output.lines() {
        let (key, allowed) = line.split_once('\t').ok_or_else(failure)?;
        if !valid_key(key) {
            return Err(failure());
        }
        let allowed = if allowed == "(none)" {
            BTreeSet::new()
        } else {
            allowed
                .split(|ch: char| ch == ',' || ch.is_ascii_whitespace())
                .filter(|field| !field.is_empty())
                .map(|field| cidr(field).ok_or_else(failure))
                .collect::<Result<_, _>>()?
        };
        if result.insert(key.to_owned(), allowed).is_some() {
            return Err(failure());
        }
    }
    Ok(result)
}
