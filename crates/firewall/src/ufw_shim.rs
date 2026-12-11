//! The only UFW integration. It manages static Instance bridge rules and scoped private-LAN peer rules on shared hosts.

use std::{io, process::Command};

use crate::policy::{self, LanPeerPort};

const UFW: &str = "ufw";

fn run(ufw: &str, args: &[&str]) -> io::Result<Option<String>> {
    let output = match Command::new(ufw).env("LC_ALL", "C").args(args).output() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let status = output.status;
    if !status.success() {
        return Err(io::Error::other(format!("ufw exited with {status}")));
    }
    Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()))
}

/// Reports whether external UFW owns the host firewall.
/// # Errors
/// Returns an error when the command fails or its status is unrecognizable.
pub fn is_active() -> io::Result<bool> {
    status(UFW)
}

fn status(ufw: &str) -> io::Result<bool> {
    let output = run(ufw, &["status"])?;
    match output
        .as_deref()
        .map(|text| text.lines().next().map(str::trim))
    {
        Some(Some("Status: active")) => Ok(true),
        None | Some(Some("Status: inactive")) => Ok(false),
        _ => Err(io::Error::other("unrecognized ufw status")),
    }
}

/// Adds missing coexistence rules when UFW is active.
/// # Errors
/// Returns an error for an invalid interface or failed UFW command.
pub fn ensure_bridge(bridge: &str) -> Result<bool, String> {
    bridge_rules(UFW, bridge, Change::Ensure).map_err(|err| err.to_string())
}

/// Removes coexistence rules on an installed UFW, even when inactive.
/// # Errors
/// Returns an error for an invalid interface or failed UFW command.
pub fn remove_bridge(bridge: &str) -> Result<bool, String> {
    bridge_rules(UFW, bridge, Change::Remove).map_err(|err| err.to_string())
}

/// Adds a scoped `/32` private-LAN TCP peer rule when UFW is active.
/// # Errors
/// Returns an error for a non-private peer IP, invalid prefix/key, or failed UFW command.
pub fn ensure_lan_peer(prefix: &str, key: &str, peer: LanPeerPort) -> Result<bool, String> {
    lan_peer_rule(UFW, prefix, key, peer, Change::Ensure).map_err(|err| err.to_string())
}

/// Removes a scoped `/32` private-LAN TCP peer rule on an installed UFW, even when inactive.
/// # Errors
/// Returns an error for a non-private peer IP, invalid prefix/key, or failed UFW command.
pub fn remove_lan_peer(prefix: &str, key: &str, peer: LanPeerPort) -> Result<bool, String> {
    lan_peer_rule(UFW, prefix, key, peer, Change::Remove).map_err(|err| err.to_string())
}

fn valid_prefix(prefix: &str) -> bool {
    !prefix.is_empty()
        && prefix.len() <= 32
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn valid_peer_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Ensure,
    Remove,
}

fn bridge_rules(ufw: &str, bridge: &str, change: Change) -> io::Result<bool> {
    if !policy::valid_interface(bridge) {
        return Err(io::Error::other(format!(
            "invalid bridge interface name: {bridge}"
        )));
    }
    let remove = change == Change::Remove;
    if !remove && !status(ufw)? {
        return Ok(false);
    }
    let Some(added) = run(ufw, &["show", "added"])? else {
        return Ok(false);
    };
    let force = if remove { &["--force"][..] } else { &[][..] };
    let delete = if remove { &["delete"][..] } else { &[][..] };
    let input = ["allow", "in", "on", bridge];
    let mut changed = false;
    for (route, tail, suffix) in [
        (&[][..], &[][..], "in"),
        (&["route"][..], &["out", "on", "docker0"][..], "docker"),
    ] {
        let comment = format!("{bridge}-{suffix}");
        let ending = format!(" comment '{comment}'");
        if added.lines().any(|line| line.trim_end().ends_with(&ending)) == remove {
            let args = [force, route, delete, &input, tail, &["comment", &comment]].concat();
            run(ufw, &args)?.ok_or(io::ErrorKind::NotFound)?;
            changed = true;
        }
    }
    Ok(changed)
}

fn lan_peer_rule(
    ufw: &str,
    prefix: &str,
    key: &str,
    peer: LanPeerPort,
    change: Change,
) -> io::Result<bool> {
    if !peer.source.is_private() {
        return Err(io::Error::other(format!(
            "LAN peer source must be a private IPv4 address: {}",
            peer.source
        )));
    }
    if !valid_prefix(prefix) {
        return Err(io::Error::other(format!(
            "invalid firewall prefix: {prefix}"
        )));
    }
    if !valid_peer_key(key) {
        return Err(io::Error::other(format!("invalid LAN peer key: {key}")));
    }
    let remove = change == Change::Remove;
    if !remove && !status(ufw)? {
        return Ok(false);
    }
    let Some(added) = run(ufw, &["show", "added"])? else {
        return Ok(false);
    };
    let comment = format!("{prefix}-lan-peer:{key}");
    let ending = format!(" comment '{comment}'");
    if added.lines().any(|line| line.trim_end().ends_with(&ending)) != remove {
        return Ok(false);
    }
    let source = peer.source.to_string();
    let port = peer.port.get().to_string();
    let force = if remove { &["--force"][..] } else { &[][..] };
    let delete = if remove { &["delete"][..] } else { &[][..] };
    let rule = [
        "allow",
        "from",
        source.as_str(),
        "to",
        "any",
        "port",
        port.as_str(),
        "proto",
        "tcp",
        "comment",
        comment.as_str(),
    ];
    let args = [force, delete, &rule].concat();
    run(ufw, &args)?.ok_or(io::ErrorKind::NotFound)?;
    Ok(true)
}

#[cfg(test)]
#[path = "ufw_shim_tests.rs"]
mod tests;
