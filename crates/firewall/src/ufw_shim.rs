//! The only UFW integration. Manages Orbit's coexistence rules (static Instance bridge rules and Cluster LAN allow
//! rules) on shared hosts where an external active `ufw` owns host policy. Never touches rules Orbit did not create.

use std::{collections::BTreeSet, io, net::Ipv4Addr, num::NonZeroU16, time::Duration};

use orbit_command::{BoundedCommand, Error};
use orbit_proto::firewall::{ClusterLanAllow, ClusterLanProtocol};

use crate::policy;

const UFW: &str = "ufw";
/// One `ufw` call's bound. It edits a few rules; a call that takes longer is stuck, and its process group is killed.
const UFW_LIMIT: Duration = Duration::from_secs(60);
/// The most output kept from one `ufw` call; `show added` lists a host's rules.
const UFW_OUTPUT: usize = 1024 * 1024;

fn run(ufw: &str, args: &[&str]) -> io::Result<Option<String>> {
    let mut command = BoundedCommand::new(ufw, UFW_LIMIT);
    command
        .env("LC_ALL", "C")
        .args(args)
        .output_limit(UFW_OUTPUT)
        .on_overflow(orbit_command::Overflow::Kill);
    let output = match command.run() {
        Ok(output) => output,
        Err(Error::Spawn(err)) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(Error::Spawn(err) | Error::Wait(err)) => return Err(err),
        Err(err) => return Err(io::Error::other(format!("ufw {err}"))),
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

/// Syncs Orbit's Cluster LAN allow rules in UFW when UFW is active, adding missing rules and deleting only stale
/// rules tagged for `prefix`. Never touches rules Orbit did not create.
///
/// # Errors
/// Returns an error for an invalid name prefix or failed UFW command.
pub fn sync_cluster_lan(prefix: &str, allows: &[ClusterLanAllow]) -> Result<bool, String> {
    sync_cluster_lan_with(UFW, prefix, allows).map_err(|err| err.to_string())
}

fn cluster_lan_comment(prefix: &str, allow: ClusterLanAllow) -> String {
    format!(
        "{prefix}-cluster-lan:{}:{}:{}",
        allow.source,
        allow.protocol.as_str(),
        allow.port
    )
}

fn parse_cluster_lan_comment(prefix: &str, line: &str) -> Option<ClusterLanAllow> {
    let trimmed = line.trim_end();
    let comment = trimmed.rsplit_once(" comment '")?.1.strip_suffix('\'')?;
    let rest = comment.strip_prefix(&format!("{prefix}-cluster-lan:"))?;
    let mut parts = rest.split(':');
    let source: Ipv4Addr = parts.next()?.parse().ok()?;
    let protocol = match parts.next()? {
        "tcp" => ClusterLanProtocol::Tcp,
        "udp" => ClusterLanProtocol::Udp,
        _ => return None,
    };
    let port: NonZeroU16 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(ClusterLanAllow {
        source,
        protocol,
        port,
    })
}

fn sync_cluster_lan_with(ufw: &str, prefix: &str, allows: &[ClusterLanAllow]) -> io::Result<bool> {
    if !orbit_proto::is_name_prefix(prefix) {
        return Err(io::Error::other(format!("invalid name prefix: {prefix}")));
    }
    let desired: BTreeSet<ClusterLanAllow> = allows
        .iter()
        .copied()
        .filter(|allow| allow.source.is_private())
        .collect();
    if !desired.is_empty() && !status(ufw)? {
        return Ok(false);
    }
    let Some(added) = run(ufw, &["show", "added"])? else {
        return Ok(false);
    };
    let existing: BTreeSet<ClusterLanAllow> = added
        .lines()
        .filter_map(|line| parse_cluster_lan_comment(prefix, line))
        .collect();
    let mut changed = false;
    for stale in existing.difference(&desired) {
        let source = stale.source.to_string();
        let port = stale.port.to_string();
        let comment = cluster_lan_comment(prefix, *stale);
        let args = [
            "--force",
            "delete",
            "allow",
            "in",
            "proto",
            stale.protocol.as_str(),
            "from",
            &source,
            "to",
            "any",
            "port",
            &port,
            "comment",
            &comment,
        ];
        run(ufw, &args)?.ok_or(io::ErrorKind::NotFound)?;
        changed = true;
    }
    for rule in desired.difference(&existing) {
        let source = rule.source.to_string();
        let port = rule.port.to_string();
        let comment = cluster_lan_comment(prefix, *rule);
        let args = [
            "allow",
            "in",
            "proto",
            rule.protocol.as_str(),
            "from",
            &source,
            "to",
            "any",
            "port",
            &port,
            "comment",
            &comment,
        ];
        run(ufw, &args)?.ok_or(io::ErrorKind::NotFound)?;
        changed = true;
    }
    Ok(changed)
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

#[cfg(test)]
#[path = "ufw_shim_tests.rs"]
mod tests;
