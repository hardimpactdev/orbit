//! The WireGuard hub on the node with the `vpn` role. Port of the old agent's `wireguard.project-hub`
//! (`apps/agent/src/commands/wireguard.rs`). The hub file follows `WireGuardServerConfigRenderer`.
//!
//! The Hub sends the whole peer list. The agent keeps its own private key, writes the persisted configuration
//! (every peer, so a reboot brings them back through `orbit-vpn@<interface>`), keeps IPv4 forwarding on, and changes
//! the kernel's interface in place over netlink: only what differs, so other peers keep their tunnel.

use std::{collections::BTreeSet, fs, net::Ipv4Addr, num::NonZeroU16};

use serde::Deserialize;
use serde_json::{Value, json};

use super::host::{self, Host, is_key};
use super::live::{self, Desired};
use super::net::{Cidr, valid_name};
use super::{keys, peer_dns, unit};

/// One peer of the hub: a node (prod nodes included) or another WireGuard member.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Peer {
    /// The node's name; a comment in the hub file.
    pub name: String,
    pub public_key: String,
    /// The peer's WireGuard address; the hub routes `<address>/32` to it.
    pub address: Ipv4Addr,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Input {
    /// The hub's own address with the VPN subnet, such as `10.6.0.1/24`.
    pub address: Cidr,
    pub listen_port: NonZeroU16,
    pub peers: Vec<Peer>,
    /// How the hub's own host resolves Orbit names, as every peer does. Absent (no single `dns` node, or an older Hub),
    /// the host's resolver stays as it is.
    #[serde(default)]
    pub split_dns: Option<peer_dns::Policy>,
}

/// At most this many peers, so the hub file stays small.
const MAX_PEERS: usize = 4096;

impl Input {
    pub fn validate(&self) -> Result<(), String> {
        let invalid = |what: &str| format!("vpn.input_invalid: {what}");
        if self.peers.len() > MAX_PEERS {
            return Err(invalid("too many peers"));
        }
        let mut seen = BTreeSet::new();
        let mut addresses = BTreeSet::new();
        for peer in &self.peers {
            if !valid_name(&peer.name) {
                return Err(invalid(&format!("peer name {:?}", peer.name)));
            }
            if !is_key(&peer.public_key)
                || keys::decode_public(&peer.public_key).is_none()
                || !seen.insert(peer.public_key.as_str())
            {
                return Err(invalid(&format!("public_key of {}", peer.name)));
            }
            if peer.address == self.address.ip
                || !self.address.contains(peer.address)
                || !addresses.insert(peer.address)
            {
                return Err(invalid(&format!("address of {}", peer.name)));
            }
        }
        if let Some(policy) = &self.split_dns {
            policy
                .validate()
                .map_err(|error| invalid(&format!("split_dns: {error}")))?;
        }
        Ok(())
    }
}

/// The persisted hub file. It holds no key and no hook: the boot unit loads the key from the key file.
pub fn render(input: &Input) -> String {
    let mut peers = input.peers.clone();
    peers.sort_by(|a, b| a.name.cmp(&b.name).then(a.address.cmp(&b.address)));
    let mut out = format!(
        "# Managed by Orbit.\n[Interface]\nAddress = {}\nListenPort = {}\n",
        input.address, input.listen_port,
    );
    for peer in peers {
        out.push_str(&format!(
            "\n[Peer]\n# {}\nPublicKey = {}\nAllowedIPs = {}/32\n",
            peer.name, peer.public_key, peer.address
        ));
    }
    out
}

/// Keeps IPv4 forwarding on: persisted, then live. Answers whether anything changed.
pub(super) fn ensure_forwarding(host: &Host) -> Result<bool, String> {
    let forwarding = forwarding_file(host);
    fs::create_dir_all(&host.sysctl).map_err(|_| "vpn.forwarding_failed")?;
    let mut changed = host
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
        changed = true;
    }
    Ok(changed)
}

/// The sysctl file that keeps forwarding on across a reboot.
pub(super) fn forwarding_file(host: &Host) -> std::path::PathBuf {
    host.sysctl
        .join(format!("90-{}-wireguard-forwarding.conf", host.interface))
}

const FORWARDING: &[u8] = b"net.ipv4.ip_forward=1\n";

/// The refusal of anything that would bring a fenced former hub back.
pub(super) const FENCED: &str =
    "vpn.hub_fenced: this node's hub was fenced by a relocation and is never brought back";

/// The interface the hub input wants.
fn desired(input: &Input) -> Desired {
    Desired {
        addresses: host::addresses(input.address),
        listen_port: Some(input.listen_port.get()),
        peers: input
            .peers
            .iter()
            .filter_map(|peer| {
                Some(live::Peer {
                    public_key: keys::decode_public(&peer.public_key)?,
                    endpoint: Vec::new(),
                    keepalive: 0,
                    allowed_ips: vec![super::kernel::IpNet {
                        addr: peer.address.into(),
                        prefix: 32,
                    }],
                })
            })
            .collect(),
    }
}

fn names(input: &Input, keys: &[String]) -> Vec<String> {
    keys.iter()
        .map(|key| {
            input
                .peers
                .iter()
                .find(|peer| &peer.public_key == key)
                .map_or_else(|| key.clone(), |peer| peer.name.clone())
        })
        .collect()
}

/// Applies the WireGuard hub and updates the firewall once the configured listener is live.
pub fn converge(
    host: &Host,
    input: &Input,
    listener_ready: impl FnOnce() -> Result<(), String>,
) -> Result<Value, String> {
    input.validate()?;
    if host.fence().exists() {
        return Err(FENCED.into());
    }
    let (private_key, public_key, key_created) = host::ensure_key(host).map_err(String::from)?;
    if input.peers.iter().any(|p| p.public_key == public_key) {
        return Err("vpn.input_invalid: a peer has the hub's own key".into());
    }

    let forwarding_changed = ensure_forwarding(host)?;

    // The persisted file, with the previous one kept until the live interface follows it.
    let config = host.config();
    let backup = host.path(&format!(".{}.conf.rollback", host.interface));
    let previous = fs::read(&config).ok();
    let config_changed = host
        .publish_private(&config, render(input).as_bytes())
        .map_err(|_| "vpn.hub_install_failed")?;
    if config_changed && let Some(bytes) = &previous {
        host.publish_private(&backup, bytes)
            .map_err(|_| "vpn.hub_install_failed")?;
    }

    let applied = match live::apply(
        host.kernel.as_ref(),
        &host.interface,
        &private_key,
        &desired(input),
    ) {
        Ok(applied) => applied,
        Err(error) => {
            if config_changed {
                restore(host, previous.as_deref());
            }
            return Err(format!("vpn.hub_apply_failed: {error}"));
        }
    };
    let _ = host::remove(&backup);
    let unit = unit::ensure(host).map_err(|error| format!("vpn.hub_start_failed: {error}"))?;
    let apparmor_removed = unit::remove_legacy_apparmor(host).unwrap_or_else(|error| {
        tracing::warn!(%error, "could not remove Orbit's legacy wg-quick AppArmor rules");
        false
    });
    listener_ready()?;

    // Every recorded peer must be loaded (`node-converge-hub-peers.yml`: `vpn.hub_peer_missing`).
    let loaded: BTreeSet<String> = host
        .kernel
        .device(&host.interface)
        .ok()
        .flatten()
        .map(|device| {
            device
                .peers
                .iter()
                .map(|p| keys::encode(&p.public_key))
                .collect()
        })
        .unwrap_or_default();
    let wanted: BTreeSet<String> = input.peers.iter().map(|p| p.public_key.clone()).collect();
    if loaded != wanted {
        return Err("vpn.hub_peer_missing".into());
    }

    // Last, so the peers have their tunnel whatever this host's resolver does.
    let split_dns = input
        .split_dns
        .as_ref()
        .map(|policy| {
            peer_dns::require_uplink(host, policy)?;
            peer_dns::converge(host, policy)
        })
        .transpose()?;

    Ok(json!({
        "interface": host.interface,
        "public_key": public_key,
        "key_created": key_created,
        "config_changed": config_changed,
        "forwarding_changed": forwarding_changed,
        "started": applied.created,
        "address_changed": applied.addresses_changed(),
        "unit": {
            "name": host.service(),
            "file_changed": unit.file_changed,
            "enabled": unit.enabled,
            "legacy_disabled": unit.legacy_disabled,
        },
        "legacy_apparmor_removed": apparmor_removed,
        "peers": {
            "added": names(input, &applied.added),
            "changed": names(input, &applied.changed),
            "removed": applied.removed,
            "unchanged": applied.unchanged,
        },
        "split_dns": split_dns,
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

/// Stops and disables the hub, deletes its interface and its files; the key goes only with `purge`. Answers whether a
/// hub file was there. The fence marker stays: [`super::retire_hub`] keeps it, and only the `vpn` role leaving the node
/// ([`super::remove_hub`]) clears it.
pub fn remove(host: &Host, purge: bool) -> bool {
    let had = host.config().exists();
    unit::remove(host);
    if let Err(error) = live::delete(host.kernel.as_ref(), &host.interface) {
        tracing::warn!(%error, "could not delete the WireGuard hub interface");
    }
    if let Err(error) = unit::remove_legacy_apparmor(host) {
        tracing::warn!(%error, "could not remove Orbit's legacy wg-quick AppArmor rules");
    }
    let _ = host::remove(&host.config());
    let _ = host::remove(&host.dns_link());
    let _ = host::remove(&forwarding_file(host));
    if purge {
        let _ = host::remove(&host.key());
    }
    had
}

#[cfg(test)]
#[path = "hub_tests.rs"]
mod tests;
