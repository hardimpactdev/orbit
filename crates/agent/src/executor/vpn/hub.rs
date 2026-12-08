//! The WireGuard hub on the node with the `vpn` role. Port of the old agent's `wireguard.project-hub`
//! (`apps/agent/src/commands/wireguard.rs`) and the hub steps of Orbit's Swamp converge
//! (`swamp/ansible/tasks/node-converge-hub*.yml`), with the hub file rendered as `WireGuardServerConfigRenderer` does.
//!
//! The Gateway sends the whole peer list. The agent keeps its own private key, writes the persisted configuration
//! (every peer, so a reboot brings them back), keeps IPv4 forwarding on, and changes the running interface with
//! `wg set` peer by peer: only what differs, so other peers keep their tunnel.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    net::Ipv4Addr,
    num::NonZeroU16,
};

use serde::Deserialize;
use serde_json::{Value, json};

use super::host::{self, Host, is_key};
use super::net::{Cidr, valid_name};

/// One peer of the hub: a node (prod nodes included) or another WireGuard member.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    /// The node's name; a comment in the hub file.
    pub name: String,
    pub public_key: String,
    /// The peer's WireGuard address; the hub routes `<address>/32` to it.
    pub address: Ipv4Addr,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    /// The hub's own address with the VPN subnet, such as `10.6.0.1/24`.
    pub address: Cidr,
    pub listen_port: NonZeroU16,
    pub peers: Vec<Peer>,
}

/// At most this many peers, so the hub file stays small.
const MAX_PEERS: usize = 4096;

impl Input {
    pub fn validate(&self) -> Result<(), String> {
        let invalid = |what: &str| format!("vpn.input_invalid: {what}");
        if self.peers.len() > MAX_PEERS {
            return Err(invalid("too many peers"));
        }
        let mut keys = BTreeSet::new();
        let mut addresses = BTreeSet::new();
        for peer in &self.peers {
            if !valid_name(&peer.name) {
                return Err(invalid(&format!("peer name {:?}", peer.name)));
            }
            if !is_key(&peer.public_key) || !keys.insert(peer.public_key.as_str()) {
                return Err(invalid(&format!("public_key of {}", peer.name)));
            }
            if peer.address == self.address.ip
                || !self.address.contains(peer.address)
                || !addresses.insert(peer.address)
            {
                return Err(invalid(&format!("address of {}", peer.name)));
            }
        }
        Ok(())
    }
}

/// The persisted hub file. It holds no key: `PostUp` loads it from the key file.
pub fn render(host: &Host, input: &Input) -> String {
    let mut peers = input.peers.clone();
    peers.sort_by(|a, b| a.name.cmp(&b.name).then(a.address.cmp(&b.address)));
    let mut out = format!(
        "# Managed by Orbit.\n[Interface]\nAddress = {}\nListenPort = {}\n{}\n",
        input.address,
        input.listen_port,
        host::key_hook(host)
    );
    for peer in peers {
        out.push_str(&format!(
            "\n[Peer]\n# {}\nPublicKey = {}\nAllowedIPs = {}/32\n",
            peer.name, peer.public_key, peer.address
        ));
    }
    out
}

/// The sysctl file that keeps forwarding on across a reboot.
fn forwarding_file(host: &Host) -> std::path::PathBuf {
    host.sysctl
        .join(format!("90-{}-wireguard-forwarding.conf", host.interface))
}

const FORWARDING: &[u8] = b"net.ipv4.ip_forward=1\n";

/// Applies the WireGuard hub and updates the firewall once the configured listener is live.
pub fn converge(
    host: &Host,
    input: &Input,
    listener_ready: impl FnOnce() -> Result<(), String>,
) -> Result<Value, String> {
    input.validate()?;
    let (public_key, key_created) = host::ensure_key(host).map_err(String::from)?;
    if input.peers.iter().any(|p| p.public_key == public_key) {
        return Err("vpn.input_invalid: a peer has the hub's own key".into());
    }

    // Forwarding: persisted, then live.
    let forwarding = forwarding_file(host);
    fs::create_dir_all(&host.sysctl).map_err(|_| "vpn.forwarding_failed")?;
    let mut forwarding_changed = host
        .publish(&forwarding, FORWARDING, 0o644)
        .map_err(|_| "vpn.forwarding_failed")?;
    if host
        .read("sysctl", &["-n", "net.ipv4.ip_forward"])
        .as_deref()
        != Some("1")
    {
        if !host.succeeds("sysctl", &["-w", "net.ipv4.ip_forward=1"]) {
            return Err("vpn.forwarding_failed".into());
        }
        forwarding_changed = true;
    }

    // The persisted file, with the previous one kept until the live interface follows it.
    let config = host.config();
    let backup = host.path(&format!(".{}.conf.rollback", host.interface));
    let previous = fs::read(&config).ok();
    let rendered = render(host, input);
    let config_changed = host
        .publish_private(&config, rendered.as_bytes())
        .map_err(|_| "vpn.hub_install_failed")?;
    if config_changed {
        if let Some(bytes) = &previous {
            host.publish_private(&backup, bytes)
                .map_err(|_| "vpn.hub_install_failed")?;
        }
        if !host.succeeds("wg-quick", &["strip", &config.to_string_lossy()]) {
            restore(host, previous.as_deref());
            return Err("vpn.hub_config_invalid".into());
        }
    }

    let live = match apply_live(host, input, &public_key) {
        Ok(live) => live,
        Err(error) => {
            if config_changed {
                restore(host, previous.as_deref());
            }
            return Err(error);
        }
    };
    let _ = host::remove(&backup);
    listener_ready()?;

    // Every recorded peer must be loaded (`node-converge-hub-peers.yml`: `vpn.hub_peer_missing`).
    let loaded: BTreeSet<String> = host
        .read("wg", &["show", &host.interface, "peers"])
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    let wanted: BTreeSet<String> = input.peers.iter().map(|p| p.public_key.clone()).collect();
    if loaded != wanted {
        return Err("vpn.hub_peer_missing".into());
    }

    Ok(json!({
        "interface": host.interface,
        "public_key": public_key,
        "key_created": key_created,
        "config_changed": config_changed,
        "forwarding_changed": forwarding_changed,
        "started": live.started,
        "restarted": live.restarted,
        "peers": {
            "added": live.added,
            "changed": live.changed,
            "removed": live.removed,
            "unchanged": live.unchanged,
        },
    }))
}

/// Puts the previous hub file back after a failed apply.
fn restore(host: &Host, previous: Option<&[u8]>) {
    let backup = host.path(&format!(".{}.conf.rollback", host.interface));
    match previous {
        Some(bytes) => {
            let _ = host.publish_private(&host.config(), bytes);
        }
        None => {
            let _ = host::remove(&host.config());
        }
    }
    let _ = host::remove(&backup);
}

#[derive(Default)]
struct Live {
    started: bool,
    restarted: bool,
    added: Vec<String>,
    changed: Vec<String>,
    removed: Vec<String>,
    unchanged: usize,
}

/// Starts the hub, or changes the running one to the input without dropping a peer that stays.
fn apply_live(host: &Host, input: &Input, public_key: &str) -> Result<Live, String> {
    let service = host.service();
    let mut live = Live::default();
    if !host.succeeds("systemctl", &["enable", &service]) {
        return Err("vpn.hub_start_failed".into());
    }
    if !host::active(host) {
        if !host.succeeds("systemctl", &["start", &service]) || !host::active(host) {
            return Err("vpn.hub_start_failed".into());
        }
        live.started = true;
        live.added = input.peers.iter().map(|p| p.name.clone()).collect();
        return Ok(live);
    }

    // A changed hub address needs wg-quick to set it up again; every peer reconnects.
    if interface_address(host).as_ref() != Some(&input.address) {
        if !host.succeeds("systemctl", &["restart", &service]) || !host::active(host) {
            return Err("vpn.hub_start_failed".into());
        }
        live.restarted = true;
        live.added = input.peers.iter().map(|p| p.name.clone()).collect();
        return Ok(live);
    }

    let wg = |args: &[&str]| -> Result<(), String> {
        let mut all = vec!["set", host.interface.as_str()];
        all.extend_from_slice(args);
        if host.succeeds("wg", &all) {
            Ok(())
        } else {
            Err("vpn.hub_apply_failed".into())
        }
    };
    if host
        .read("wg", &["show", &host.interface, "public-key"])
        .as_deref()
        != Some(public_key)
    {
        wg(&["private-key", &host.key().to_string_lossy()])?;
    }
    let port = input.listen_port.to_string();
    if host
        .read("wg", &["show", &host.interface, "listen-port"])
        .as_deref()
        != Some(port.as_str())
    {
        wg(&["listen-port", &port])?;
    }

    let current = live_peers(host)?;
    for peer in &input.peers {
        let wanted = format!("{}/32", peer.address);
        match current.get(&peer.public_key) {
            Some(allowed) if *allowed == wanted => live.unchanged += 1,
            found => {
                wg(&["peer", &peer.public_key, "allowed-ips", &wanted])?;
                if found.is_some() {
                    live.changed.push(peer.name.clone());
                } else {
                    live.added.push(peer.name.clone());
                }
            }
        }
    }
    let wanted: BTreeSet<&str> = input.peers.iter().map(|p| p.public_key.as_str()).collect();
    for key in current.keys() {
        if !wanted.contains(key.as_str()) {
            wg(&["peer", key, "remove"])?;
            live.removed.push(key.clone());
        }
    }
    Ok(live)
}

/// `wg show <if> allowed-ips`: each peer's key and its allowed addresses, sorted and space-joined.
fn live_peers(host: &Host) -> Result<BTreeMap<String, String>, String> {
    let listing = host
        .read("wg", &["show", &host.interface, "allowed-ips"])
        .ok_or("vpn.hub_apply_failed")?;
    Ok(parse_allowed_ips(&listing))
}

pub(super) fn parse_allowed_ips(listing: &str) -> BTreeMap<String, String> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let key = fields.next()?;
            let mut ips: Vec<&str> = fields.filter(|ip| *ip != "(none)").collect();
            ips.sort_unstable();
            Some((key.to_string(), ips.join(" ")))
        })
        .collect()
}

/// The interface's IPv4 address as `ip -4 -o address show dev <if>` reports it.
fn interface_address(host: &Host) -> Option<Cidr> {
    let listing = host.read(
        "ip",
        &["-4", "-o", "address", "show", "dev", &host.interface],
    )?;
    parse_address(&listing)
}

pub(super) fn parse_address(listing: &str) -> Option<Cidr> {
    let line = listing.lines().next()?;
    let mut fields = line.split_whitespace();
    fields.find(|f| *f == "inet")?;
    fields.next()?.parse().ok()
}

/// Stops and disables the hub and deletes its files; the key goes only with `purge`. Answers whether a hub file was
/// there.
pub fn remove(host: &Host, purge: bool) -> bool {
    let had = host.config().exists();
    host.succeeds("systemctl", &["disable", "--now", &host.service()]);
    let _ = host::remove(&host.config());
    let _ = host::remove(&forwarding_file(host));
    if purge {
        let _ = host::remove(&host.key());
    }
    had
}

#[cfg(test)]
#[path = "hub_tests.rs"]
mod tests;
