//! The only UFW integration. Manages Orbit's coexistence rules (static Instance bridge rules and Cluster LAN allow
//! rules) on shared hosts where an external active `ufw` owns host policy, and lists every rule for the audit. Never
//! touches rules Orbit did not create.

use std::{
    collections::BTreeSet,
    io,
    net::Ipv4Addr,
    num::NonZeroU16,
    time::{Duration, Instant},
};

use orbit_command::{BoundedCommand, Error};
use orbit_proto::firewall::{
    ClusterLanAllow, ClusterLanProtocol,
    audit::{Section, Status},
};

use crate::policy;

const UFW: &str = "ufw";
/// One `ufw` call's bound. It edits a few rules; a call that takes longer is stuck, and its process group is killed.
const UFW_LIMIT: Duration = Duration::from_secs(60);
/// The bound of one `ufw` call that makes a change someone can still take back ([`ClusterLanStep::Add`],
/// [`ClusterLanStep::Delete`]). A slower `ufw` fails while it adds, before anything is deleted. When all deletions together
/// also get no longer than this, twice as long is enough to give them back at the same pace, the one that was cut off
/// included.
pub const CHANGE_LIMIT: Duration = Duration::from_secs(4);
/// The most output kept from one `ufw` call; `show added` lists a host's rules.
const UFW_OUTPUT: usize = 1024 * 1024;

fn run(ufw: &str, args: &[&str]) -> io::Result<Option<String>> {
    run_within(ufw, args, UFW_LIMIT)
}

fn run_within(ufw: &str, args: &[&str], limit: Duration) -> io::Result<Option<String>> {
    let mut command = BoundedCommand::new(ufw, limit);
    command
        .env("LC_ALL", "C")
        .args(args)
        .output_limit(UFW_OUTPUT)
        .on_overflow(orbit_command::Overflow::Kill);
    let output = match command.run() {
        Ok(output) => output,
        Err(Error::Spawn(err)) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(Error::Spawn(err) | Error::Wait(err)) => return Err(err),
        Err(err @ Error::TimedOut(_)) => {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("ufw {err}"),
            ));
        }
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
    run(ufw, &["status"])?.map_or(Ok(false), |text| active(&text))
}

/// Whether the first line of `ufw status` says that it is active.
fn active(text: &str) -> io::Result<bool> {
    match text.lines().next().map(str::trim) {
        Some("Status: active") => Ok(true),
        Some("Status: inactive") => Ok(false),
        _ => Err(io::Error::other("unrecognized ufw status")),
    }
}

/// The rule lines of `ufw status numbered`, as `ufw` prints them. They can hold comments that people wrote, so the
/// caller redacts them. The section is `absent` without `ufw` and `inactive` while it is switched off.
/// # Errors
/// Returns an error when the command fails or takes longer than `limit` ([`io::ErrorKind::TimedOut`]), or its status is
/// unrecognizable.
pub fn numbered(limit: Duration) -> io::Result<Section<String>> {
    numbered_with(UFW, limit)
}

fn numbered_with(ufw: &str, limit: Duration) -> io::Result<Section<String>> {
    let Some(text) = run_within(ufw, &["status", "numbered"], limit)? else {
        return Ok(Section::without(Status::Absent));
    };
    if !active(&text)? {
        return Ok(Section::without(Status::Inactive));
    }
    let rules = text.lines().filter(|line| line.starts_with('['));
    Ok(Section::ok(rules.map(str::to_owned).collect(), false))
}

/// Adds missing coexistence rules when UFW is active: into the host from `bridge`, and routed from it to Docker and to
/// the `wireguard` interface, where Instances reach servers on other nodes. The Instance ACLs name each destination.
/// # Errors
/// Returns an error for an invalid interface or failed UFW command.
pub fn ensure_bridge(bridge: &str, wireguard: &str) -> Result<bool, String> {
    bridge_rules(UFW, bridge, wireguard, Change::Ensure).map_err(|err| err.to_string())
}

/// Removes coexistence rules on an installed UFW, even when inactive.
/// # Errors
/// Returns an error for an invalid interface or failed UFW command.
pub fn remove_bridge(bridge: &str, wireguard: &str) -> Result<bool, String> {
    bridge_rules(UFW, bridge, wireguard, Change::Remove).map_err(|err| err.to_string())
}

/// Result of syncing Orbit's Cluster LAN allow rules in UFW.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ClusterLanSync {
    /// Whether any Orbit-tagged UFW rule was added or deleted.
    pub changed: bool,
    /// Diagnostics for desired rules skipped because an existing unowned UFW deny/reject rule matches.
    pub diagnostics: Vec<String>,
    /// Orbit's own rules that were not asked for and stay after [`ClusterLanStep::Add`].
    pub stale: Vec<ClusterLanAllow>,
}

/// What a sync does with the rules it is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClusterLanStep {
    /// Adds those that are missing, and then deletes Orbit's other ones.
    Replace,
    /// Adds those that are missing, beside Orbit's other ones, which it names.
    Add,
    /// Deletes them. They are Orbit's own, as [`Self::Add`] named them: it reads nothing.
    Delete,
    /// Adds them again after [`Self::Delete`], however far that got: it reads nothing either.
    GiveBack,
}

/// Syncs Orbit's Cluster LAN allow rules in UFW when UFW is active, as `step` says. It deletes only rules tagged for
/// `prefix`. Never touches or takes over rules Orbit did not create: an existing
/// unowned matching allow is left as-is, and an existing unowned matching deny/reject is left as-is and reported in
/// `diagnostics`.
///
/// All its commands together end by `until`. Without it each has its own limit.
///
/// # Errors
/// Returns an error for an invalid name prefix, a failed UFW command, or one that did not end in time.
pub fn sync_cluster_lan(
    prefix: &str,
    allows: &[ClusterLanAllow],
    step: ClusterLanStep,
    until: Option<Instant>,
) -> Result<ClusterLanSync, String> {
    sync_cluster_lan_with(UFW, prefix, allows, step, until).map_err(|err| err.to_string())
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
    let trimmed = line.trim();
    if !trimmed.starts_with("ufw allow ") {
        return None;
    }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnownedAction {
    Allow,
    Deny,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct UnownedRule {
    action: UnownedAction,
    source: Ipv4Addr,
    protocol: Option<ClusterLanProtocol>,
    port: NonZeroU16,
}

impl UnownedRule {
    fn matches(self, target: ClusterLanAllow) -> bool {
        self.source == target.source
            && self.port == target.port
            && self.protocol.is_none_or(|proto| proto == target.protocol)
    }
}

fn parse_ipv4_host(token: &str) -> Option<Ipv4Addr> {
    let host = token.strip_suffix("/32").unwrap_or(token);
    host.parse().ok()
}

fn parse_port_spec(token: &str) -> Option<(NonZeroU16, Option<ClusterLanProtocol>)> {
    if let Some((port, proto)) = token.split_once('/') {
        let proto = match proto {
            "tcp" => ClusterLanProtocol::Tcp,
            "udp" => ClusterLanProtocol::Udp,
            _ => return None,
        };
        Some((port.parse().ok()?, Some(proto)))
    } else {
        Some((token.parse().ok()?, None))
    }
}

/// Parses an unowned inbound UFW rule from `ufw show added` that matches `(source IPv4, to any port, proto)`
/// without an interface restriction, so Orbit never overwrites or takes over an operator's rule.
fn parse_unowned_cluster_lan(line: &str) -> Option<UnownedRule> {
    let trimmed = line.trim();
    let body = if trimmed.ends_with('\'')
        && let Some((head, _)) = trimmed.split_once(" comment '")
    {
        head
    } else {
        trimmed
    };
    let mut tokens = body.split_whitespace().peekable();
    if tokens.next()? != "ufw" {
        return None;
    }
    let action = match tokens.next()? {
        "allow" | "limit" => UnownedAction::Allow,
        "deny" | "reject" => UnownedAction::Deny,
        _ => return None,
    };
    let mut protocol: Option<ClusterLanProtocol> = None;
    let mut source: Option<Ipv4Addr> = None;
    let mut to_any = false;
    let mut port: Option<NonZeroU16> = None;
    while let Some(tok) = tokens.next() {
        match tok {
            "in" | "log" | "log-all" => {}
            "proto" => match tokens.next()? {
                "tcp" => protocol = Some(ClusterLanProtocol::Tcp),
                "udp" => protocol = Some(ClusterLanProtocol::Udp),
                "any" => protocol = None,
                _ => return None,
            },
            "from" => {
                source = Some(parse_ipv4_host(tokens.next()?)?);
                if tokens.peek() == Some(&"port") {
                    return None;
                }
            }
            "to" => {
                let dst = tokens.next()?;
                if dst != "any" && dst != "0.0.0.0/0" {
                    return None;
                }
                to_any = true;
                if tokens.peek() == Some(&"port") {
                    tokens.next();
                    let (parsed_port, parsed_proto) = parse_port_spec(tokens.next()?)?;
                    port = Some(parsed_port);
                    if let Some(p) = parsed_proto {
                        protocol = Some(p);
                    }
                }
            }
            "port" if to_any && port.is_none() => {
                let (parsed_port, parsed_proto) = parse_port_spec(tokens.next()?)?;
                port = Some(parsed_port);
                if let Some(p) = parsed_proto {
                    protocol = Some(p);
                }
            }
            _ => return None,
        }
    }
    if !to_any {
        return None;
    }
    Some(UnownedRule {
        action,
        source: source?,
        protocol,
        port: port?,
    })
}

/// [`sync_cluster_lan`] with the program `ufw`.
///
/// # Errors
/// As [`sync_cluster_lan`].
pub fn sync_cluster_lan_with(
    ufw: &str,
    prefix: &str,
    allows: &[ClusterLanAllow],
    step: ClusterLanStep,
    until: Option<Instant>,
) -> io::Result<ClusterLanSync> {
    let limit = match step {
        ClusterLanStep::Add | ClusterLanStep::Delete => CHANGE_LIMIT,
        ClusterLanStep::Replace | ClusterLanStep::GiveBack => UFW_LIMIT,
    };
    let run = |args: &[&str]| {
        let left = until.map_or(limit, |until| {
            limit.min(until.saturating_duration_since(Instant::now()))
        });
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "ufw did not finish in time",
            ));
        }
        run_within(ufw, args, left)
    };
    if !orbit_proto::is_name_prefix(prefix) {
        return Err(io::Error::other(format!("invalid name prefix: {prefix}")));
    }
    let desired: BTreeSet<ClusterLanAllow> = allows
        .iter()
        .copied()
        .filter(|allow| allow.source.is_private())
        .collect();
    let add = |rule: ClusterLanAllow| edit(&run, prefix, rule, &["allow"]);
    let delete = |rule: ClusterLanAllow| edit(&run, prefix, rule, &["--force", "delete", "allow"]);
    let known = match step {
        ClusterLanStep::Delete => Some(desired.iter().try_for_each(|rule| delete(*rule))),
        ClusterLanStep::GiveBack => Some(desired.iter().try_for_each(|rule| add(*rule))),
        ClusterLanStep::Replace | ClusterLanStep::Add => None,
    };
    if let Some(done) = known {
        return done.map(|()| ClusterLanSync {
            changed: !desired.is_empty(),
            ..ClusterLanSync::default()
        });
    }
    if !desired.is_empty() && !run(&["status"])?.map_or(Ok(false), |text| active(&text))? {
        return Ok(ClusterLanSync::default());
    }
    let Some(added) = run(&["show", "added"])? else {
        return Ok(ClusterLanSync::default());
    };
    let mut owned = BTreeSet::new();
    let mut unowned = Vec::new();
    for line in added.lines() {
        if let Some(rule) = parse_cluster_lan_comment(prefix, line) {
            owned.insert(rule);
        } else if let Some(rule) = parse_unowned_cluster_lan(line) {
            unowned.push(rule);
        }
    }
    let mut out = ClusterLanSync::default();
    for rule in desired.difference(&owned) {
        let matching: Vec<UnownedRule> = unowned
            .iter()
            .copied()
            .filter(|existing| existing.matches(*rule))
            .collect();
        if matching
            .iter()
            .any(|existing| existing.action == UnownedAction::Deny)
        {
            out.diagnostics.push(format!(
                "skipped Cluster LAN allow {} -> {}/{}: blocked by existing unowned UFW deny rule",
                rule.source,
                rule.port,
                rule.protocol.as_str()
            ));
            continue;
        }
        if matching
            .iter()
            .any(|existing| existing.action == UnownedAction::Allow)
        {
            continue;
        }
        add(*rule)?;
        out.changed = true;
    }
    let stale = owned.difference(&desired).copied();
    if step == ClusterLanStep::Add {
        out.stale = stale.collect();
        return Ok(out);
    }
    for rule in stale {
        delete(rule)?;
        out.changed = true;
    }
    Ok(out)
}

/// Runs `verb` for Orbit's own `rule`.
fn edit(
    run: &dyn Fn(&[&str]) -> io::Result<Option<String>>,
    prefix: &str,
    rule: ClusterLanAllow,
    verb: &[&str],
) -> io::Result<()> {
    let (source, port) = (rule.source.to_string(), rule.port.to_string());
    let comment = cluster_lan_comment(prefix, rule);
    let rule = [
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
    run(&[verb, &rule].concat())?.ok_or(io::ErrorKind::NotFound)?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Ensure,
    Remove,
}

fn bridge_rules(ufw: &str, bridge: &str, wireguard: &str, change: Change) -> io::Result<bool> {
    for interface in [bridge, wireguard] {
        if !policy::valid_interface(interface) {
            return Err(io::Error::other(format!(
                "invalid interface name: {interface}"
            )));
        }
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
        (&["route"][..], &["out", "on", wireguard][..], "wireguard"),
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
