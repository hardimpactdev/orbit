//! The WireGuard side of a staged hub switch, and the fencing and retirement of a former hub.
//!
//! A switch is planned while the old control channel still answers: [`snapshot`] reads the interface the node holds
//! now, and [`render_peer_switch`] or [`render_hub`] renders the one it switches to. Both go into the Orbit Agent's
//! switch state before anything changes, so [`apply_switch`] later needs neither NATS nor the Hub to put either
//! side in effect.
//!
//! A former hub is fenced first ([`fence`]): the marker is persisted before the boot unit stops and the interface goes,
//! and from then on no hub file is applied to the interface, whether by a rollback, `wireguard-up` at boot or
//! `vpn.converge`. Retirement ([`retire`]) deletes the hub's interface and files and checks they are gone. Neither
//! touches the private DNS zone or its server: a relocation moves the tunnel only.

use std::{fs, io, num::NonZeroU16};

use orbit_proto::hub_switch::{WireGuardConfig, WireGuardHubPlan};
use serde_json::{Value, json};

use super::config::{self, Stored};
use super::host::{self, Host};
use super::hub::{self, FENCED};
use super::kernel::IpNet;
use super::live::{self, Desired};
use super::net::Cidr;
use super::peer;
use super::unit;

/// The interface the node holds now: its file and whether it keeps forwarding on as a hub.
pub fn snapshot(host: &Host) -> Result<WireGuardConfig, String> {
    let config = match fs::read_to_string(host.config()) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("wireguard.config_unreadable: {error}")),
    };
    Ok(WireGuardConfig {
        config,
        forwarding: hub::forwarding_file(host).exists(),
    })
}

/// Whether a side's file is a hub's: it has a listener and only inbound peers (no hub endpoint).
pub fn is_hub(side: &WireGuardConfig) -> bool {
    side.config
        .as_deref()
        .and_then(|text| config::parse(text).ok())
        .is_some_and(|stored| stored.is_hub())
}

/// Whether a relocation fenced this node's hub.
pub fn is_fenced(host: &Host) -> bool {
    host.fence().exists()
}

fn v4(net: &IpNet) -> Option<Cidr> {
    match net.addr {
        std::net::IpAddr::V4(ip) => Some(Cidr {
            ip,
            prefix: net.prefix,
        }),
        std::net::IpAddr::V6(_) => None,
    }
}

/// The node's file as a peer of another hub: the same address and subnet, the new hub's key and endpoint. A peer
/// re-points its one hub; a hub (the former hub of a relocation) becomes a peer at its own address. The endpoint is
/// resolved now, while the node still has its resolver path, and pinned as an address.
pub fn render_peer_switch(
    host: &Host,
    prior: &WireGuardConfig,
    endpoint: &str,
    public_key: &str,
) -> Result<WireGuardConfig, String> {
    let invalid = |what: &str| format!("wireguard.switch_invalid: {what}");
    let text = prior
        .config
        .as_deref()
        .ok_or_else(|| invalid("the node has no WireGuard peer file"))?;
    let stored = config::parse(text).map_err(|error| invalid(&error))?;
    let address = stored
        .addresses
        .iter()
        .find_map(v4)
        .ok_or_else(|| invalid("the interface file has no IPv4 address"))?;
    let allowed_ips = if stored.is_hub() {
        // A hub's address carries the VPN subnet.
        peer::network(address)
    } else {
        let [hub] = stored.peers.as_slice() else {
            return Err(invalid("the peer file does not hold exactly one hub"));
        };
        hub.allowed_ips
            .iter()
            .find_map(v4)
            .ok_or_else(|| invalid("the hub routes no IPv4 subnet"))?
    };
    let resolved = host
        .resolve(endpoint, 1)
        .map_err(|error| format!("wireguard.peer_endpoint_unresolved: {error}"))?;
    let pinned = resolved
        .first()
        .ok_or_else(|| invalid("the hub endpoint resolves to nothing"))?
        .to_string();
    let input = peer::Input {
        address,
        listen_port: None,
        hub: peer::Hub {
            public_key: public_key.into(),
            endpoint: pinned,
            allowed_ips,
        },
        lan_peers: Vec::new(),
        dns: None,
    };
    input.validate()?;
    Ok(WireGuardConfig {
        config: Some(peer::render(&input)),
        forwarding: false,
    })
}

/// The hub's file for a destination that becomes the hub, checked as `vpn.converge` checks it. The node keeps its own
/// key, which becomes the hub's: answers it with the file.
pub fn render_hub(
    host: &Host,
    plan: &WireGuardHubPlan,
) -> Result<(WireGuardConfig, String), String> {
    let invalid = |what: &str| format!("vpn.input_invalid: {what}");
    let address: Cidr = plan
        .address
        .parse()
        .map_err(|error: String| invalid(&error))?;
    let listen_port =
        NonZeroU16::new(plan.listen_port).ok_or_else(|| invalid("listen_port is 0"))?;
    let input = hub::Input {
        address,
        listen_port,
        peers: plan
            .peers
            .iter()
            .map(|peer| hub::Peer {
                name: peer.name.clone(),
                public_key: peer.public_key.clone(),
                address: peer.address,
            })
            .collect(),
        split_dns: None,
    };
    input.validate()?;
    let (_, public_key, _) = host::ensure_key(host).map_err(String::from)?;
    if input.peers.iter().any(|peer| peer.public_key == public_key) {
        return Err(invalid("a peer has the hub's own key"));
    }
    Ok((
        WireGuardConfig {
            config: Some(hub::render(&input)),
            forwarding: true,
        },
        public_key,
    ))
}

/// The node's WireGuard public key, made with its private key when there is none yet.
pub fn public_key(host: &Host) -> Result<String, String> {
    host::ensure_key(host)
        .map(|(_, public, _)| public)
        .map_err(String::from)
}

/// Puts one side of a switch in effect: the file, forwarding, the live interface in place and the boot unit, then
/// checks the kernel runs it. A hub file is refused on a fenced node. Needs no network but the kernel.
pub fn apply_switch(host: &Host, side: &WireGuardConfig) -> Result<Value, String> {
    super::locked(host, || match side.config.as_deref() {
        Some(text) => apply_file(host, text, side.forwarding),
        None => {
            let deleted = remove_interface(host)?;
            Ok(json!({"interface": host.interface, "deleted": deleted}))
        }
    })
}

fn apply_file(host: &Host, text: &str, forwarding: bool) -> Result<Value, String> {
    let stored =
        config::parse(text).map_err(|error| format!("wireguard.config_invalid: {error}"))?;
    if stored.is_hub() && is_fenced(host) {
        return Err(FENCED.into());
    }
    if forwarding {
        hub::ensure_forwarding(host)?;
    } else {
        host::remove(&hub::forwarding_file(host)).map_err(|_| "vpn.forwarding_failed")?;
    }
    let private_key = host::private_key(host).map_err(String::from)?;
    let desired = Desired::from_stored(host, &stored, 1)
        .map_err(|error| format!("wireguard.peer_endpoint_unresolved: {error}"))?;
    let config = host.config();
    let previous = fs::read(&config).ok();
    host.publish_private(&config, text.as_bytes())
        .map_err(|_| "wireguard.switch_config_failed")?;
    let applied = match live::apply(
        host.kernel.as_ref(),
        &host.interface,
        &private_key,
        &desired,
    ) {
        Ok(applied) => applied,
        Err(error) => {
            match previous {
                Some(bytes) => drop(host.publish_private(&config, &bytes)),
                None => drop(host::remove(&config)),
            }
            return Err(format!("wireguard.switch_apply_failed: {error}"));
        }
    };
    verify(host, &stored)?;
    unit::ensure(host).map_err(|error| format!("wireguard.switch_unit_failed: {error}"))?;
    Ok(json!({
        "interface": host.interface,
        "hub": stored.is_hub(),
        "listen_port": stored.listen_port,
        "created": applied.created,
        "address_changed": applied.addresses_changed(),
        "peers": {
            "added": applied.added.len(),
            "changed": applied.changed.len(),
            "removed": applied.removed.len(),
            "unchanged": applied.unchanged,
        },
    }))
}

/// The kernel runs the file: its listener and exactly its peers.
fn verify(host: &Host, stored: &Stored) -> Result<(), String> {
    let device = host
        .kernel
        .device(&host.interface)
        .map_err(|error| format!("wireguard.switch_verify_failed: {error}"))?
        .ok_or("wireguard.switch_verify_failed: the interface is missing")?;
    if let Some(port) = stored.listen_port
        && device.listen_port != port
    {
        return Err(format!(
            "wireguard.switch_verify_failed: listening on {} instead of {port}",
            device.listen_port
        ));
    }
    let mut live: Vec<_> = device.peers.iter().map(|peer| peer.public_key).collect();
    let mut wanted: Vec<_> = stored.peers.iter().map(|peer| peer.public_key).collect();
    live.sort_unstable();
    wanted.sort_unstable();
    if live != wanted {
        return Err("wireguard.switch_verify_failed: the peers differ from the file".into());
    }
    Ok(())
}

/// Deletes the live interface and checks it is gone.
fn remove_interface(host: &Host) -> Result<bool, String> {
    let deleted = live::delete(host.kernel.as_ref(), &host.interface)
        .map_err(|error| format!("vpn.hub_fence_failed: {error}"))?;
    let still = host
        .kernel
        .link(&host.interface)
        .map_err(|error| format!("vpn.hub_fence_failed: {error}"))?;
    if still.is_some() {
        return Err("vpn.hub_fence_failed: the interface is still there".into());
    }
    Ok(deleted)
}

/// Whether the node's interface file is a hub's.
fn runs_hub(host: &Host) -> Result<bool, String> {
    Ok(is_hub(&snapshot(host)?))
}

fn mark_fenced(host: &Host) -> Result<bool, String> {
    host.ensure_directory()
        .and_then(|()| host.publish_private(&host.fence(), b"fenced by a hub relocation\n"))
        .map_err(|error| format!("vpn.hub_fence_failed: {error}"))
}

/// Fences the former hub: persists the fence first, then, while the interface is still the hub, stops its boot unit and
/// deletes the interface, checked gone. A former hub that already switched to a peer keeps that tunnel: the fence only
/// keeps its hub file from coming back. Its files, its key and the private DNS stay.
pub(crate) fn fence(host: &Host) -> Result<Value, String> {
    super::locked(host, || {
        let hub = runs_hub(host)?;
        let newly = mark_fenced(host)?;
        let (unit_stopped, deleted) = if hub {
            let stopped = unit::stop(host);
            if unit::running(host) {
                return Err("vpn.hub_fence_failed: the boot unit still runs".into());
            }
            (stopped, remove_interface(host)?)
        } else {
            (false, false)
        };
        Ok(json!({
            "interface": host.interface,
            "fenced": true,
            "replay": !newly && !deleted && !unit_stopped,
            "hub_stopped": hub,
            "interface_deleted": deleted,
            "unit_stopped": unit_stopped,
        }))
    })
}

/// Retires the former hub: fences it, then deletes the hub's interface, file, forwarding and boot unit and checks each
/// is gone. A former hub that already switched to a peer keeps its tunnel and loses only the hub's forwarding file.
/// The key, the fence and the private DNS stay.
pub(crate) fn retire(host: &Host) -> Result<Value, String> {
    super::locked(host, || {
        let hub = runs_hub(host)?;
        mark_fenced(host)?;
        let mut left = Vec::new();
        if hub || !host.config().exists() {
            hub::remove(host, false);
            match host.kernel.link(&host.interface) {
                Ok(None) => {}
                Ok(Some(_)) => left.push("interface".to_owned()),
                Err(error) => left.push(format!("interface ({error})")),
            }
            for (what, path) in [("config", host.config()), ("unit", unit::path(host))] {
                if path.exists() {
                    left.push(what.to_owned());
                }
            }
            if unit::running(host) {
                left.push("unit running".to_owned());
            }
        } else {
            host::remove(&hub::forwarding_file(host))
                .map_err(|error| format!("vpn.hub_retire_failed: {error}"))?;
        }
        if hub::forwarding_file(host).exists() {
            left.push("forwarding".to_owned());
        }
        if !left.is_empty() {
            return Err(format!(
                "vpn.hub_retire_incomplete: still present: {}",
                left.join(", ")
            ));
        }
        Ok(json!({"interface": host.interface, "retired": true, "had_hub": hub}))
    })
}

/// The hub's peers as the kernel runs them now: each key, its latest handshake (Unix seconds, null before the first)
/// and its traffic. Changes nothing.
pub fn handshakes(host: &Host) -> Result<Value, String> {
    let device = host
        .kernel
        .device(&host.interface)
        .map_err(|error| format!("vpn.handshakes_unreadable: {error}"))?
        .ok_or("vpn.hub_missing: the interface is missing")?;
    let peers: Vec<Value> = super::health::traffic(&device)
        .into_iter()
        .map(|peer| {
            json!({
                "public_key": peer.public_key,
                "last_handshake": peer.last_handshake.map(|at| at.as_secs()),
                "rx_bytes": peer.rx_bytes.unwrap_or(0),
                "tx_bytes": peer.tx_bytes.unwrap_or(0),
            })
        })
        .collect();
    Ok(json!({"interface": host.interface, "listen_port": device.listen_port, "peers": peers}))
}

#[cfg(test)]
#[path = "handoff_tests.rs"]
mod tests;
