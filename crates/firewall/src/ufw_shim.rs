//! The only UFW integration. Manages Orbit's coexistence rules (static Instance bridge rules and Cluster LAN allow
//! rules) on shared hosts where an external active `ufw` owns host policy, and lists every rule for the audit. Never
//! touches rules Orbit did not create.
//!
//! [`Ufw`] is the whole of it, for the one order that retires it: which rules are not Orbit's, and `ufw` off and on again.

use std::{
    collections::BTreeSet,
    fmt, fs, io,
    net::Ipv4Addr,
    num::NonZeroU16,
    path::PathBuf,
    time::{Duration, Instant},
};

use orbit_command::{BoundedCommand, Error};
use orbit_proto::firewall::{
    ClusterLanAllow, ClusterLanProtocol, Digest,
    audit::{Section, Status},
};

use crate::{Failure, policy};

const UFW: &str = "ufw";
/// One `ufw` call's bound. It edits a few rules; a call that takes longer is stuck, and its process group is killed.
pub const UFW_LIMIT: Duration = Duration::from_secs(60);
/// The most output kept from one `ufw` call; `show added` lists a host's rules.
const UFW_OUTPUT: usize = 1024 * 1024;

fn run(ufw: &str, args: &[&str]) -> io::Result<Option<String>> {
    run_within(ufw, args, UFW_LIMIT)
}

fn run_within(ufw: &str, args: &[&str], limit: Duration) -> io::Result<Option<String>> {
    let printed = output_within(ufw, args, limit)?;
    Ok(printed.map(|printed| String::from_utf8_lossy(&printed).into_owned()))
}

/// What one `ufw` call printed, whole. None without `ufw`.
fn output_within(ufw: &str, args: &[&str], limit: Duration) -> io::Result<Option<Vec<u8>>> {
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
    Ok(Some(output.stdout))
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
    /// Adds those that are missing, beside Orbit's other ones, which it names.
    Add,
    /// Deletes them. They are Orbit's own, as [`Self::Add`] named them: it reads nothing.
    Delete,
}

/// Syncs Orbit's Cluster LAN allow rules in UFW when UFW is active, as `step` says. It deletes only rules tagged for
/// `prefix`. Never touches or takes over rules Orbit did not create: an existing unowned matching allow is left as-is,
/// and an existing unowned matching deny/reject is left as-is and reported in `diagnostics`.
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
    parse_cluster_lan_tag(prefix, comment)
}

fn parse_cluster_lan_tag(prefix: &str, comment: &str) -> Option<ClusterLanAllow> {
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
    let run = |args: &[&str]| {
        let left = until.map_or(UFW_LIMIT, |until| {
            UFW_LIMIT.min(until.saturating_duration_since(Instant::now()))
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
    if step == ClusterLanStep::Delete {
        for rule in &desired {
            edit(&run, prefix, *rule, &["--force", "delete", "allow"])?;
        }
        return Ok(ClusterLanSync {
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
        edit(&run, prefix, *rule, &["allow"])?;
        out.changed = true;
    }
    out.stale = owned.difference(&desired).copied().collect();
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

/// The comments of the rules that [`ensure_bridge`] adds.
fn bridge_tags(bridge: &str) -> [String; 3] {
    ["in", "docker", "wireguard"].map(|suffix| format!("{bridge}-{suffix}"))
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
    let [into, docker, to_wireguard] = bridge_tags(bridge);
    for (route, tail, comment) in [
        (&[][..], &[][..], into),
        (&["route"][..], &["out", "on", "docker0"][..], docker),
        (&["route"][..], &["out", "on", wireguard][..], to_wireguard),
    ] {
        let ending = format!(" comment '{comment}'");
        if added.lines().any(|line| line.trim_end().ends_with(&ending)) == remove {
            let args = [force, route, delete, &input, tail, &["comment", &comment]].concat();
            run(ufw, &args)?.ok_or(io::ErrorKind::NotFound)?;
            changed = true;
        }
    }
    Ok(changed)
}

/// The host's `ufw`, for the order that retires it.
pub trait Ufw {
    /// The rules that are not Orbit's. The one way to read them, whether somebody is to accept them or did.
    ///
    /// Orbit's own carry a comment of this installation: one that starts with `<prefix>:`, a Cluster LAN rule's as
    /// [`sync_cluster_lan`] writes it, or one of the three that [`ensure_bridge`] gives the rules of `bridge`. Every other
    /// rule is somebody else's, also with a comment that only looks like these.
    ///
    /// # Errors
    ///
    /// `firewall.ufw_inactive` when `ufw` is off or not installed. `firewall.ufw_unreadable` for output that is cut or is
    /// not what `ufw` prints. `firewall.ufw_manages_builtins` when switching `ufw` would flush the chains of others.
    fn unowned(&self, prefix: &str, bridge: &str) -> Result<Unowned, Failure>;
    /// Whether `ufw`'s chains are in the kernel.
    ///
    /// # Errors
    ///
    /// As [`is_active`].
    fn is_active(&self) -> io::Result<bool>;
    /// Switches `ufw` off, now and for the next boot. Its rules stay in its own files.
    ///
    /// # Errors
    ///
    /// When the command fails, or `ufw` is still active after it.
    fn disable(&self) -> io::Result<()>;
    /// Switches `ufw` on with all of its rules, whatever a call that was cut off left. Something else has to protect the
    /// host meanwhile, because `ufw` stops first.
    ///
    /// # Errors
    ///
    /// When a command fails, or `ufw` is not active after them.
    fn restore(&self) -> io::Result<()>;
}

/// How many `ufw` calls the longest [`Ufw`] step makes: [`Ufw::restore`].
pub const LONGEST_STEP: u32 = 4;

/// The rules in `ufw` that are not Orbit's.
#[derive(Clone, PartialEq, Eq)]
pub struct Unowned {
    /// Their lines in `ufw status numbered`, without the number and the space around. People wrote what is in the comments,
    /// so they are never logged, and are redacted before anyone sees them.
    pub rules: Vec<String>,
    /// The digest of these lines, joined by a line feed.
    pub digest: Digest,
}

impl fmt::Debug for Unowned {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Unowned")
            .field("rules", &self.rules.len())
            .field("digest", &self.digest)
            .finish()
    }
}

/// The program `ufw` with the files that configure it.
#[derive(Debug, Clone)]
pub struct Program {
    /// The command, by name or path.
    pub ufw: String,
    /// The files that `ufw` reads its settings from, the last one first.
    pub settings: [PathBuf; 2],
}

impl Program {
    /// The one of this host.
    #[must_use]
    pub fn host() -> Self {
        Self {
            ufw: UFW.to_owned(),
            settings: ["/etc/ufw/ufw.conf", "/etc/default/ufw"].map(PathBuf::from),
        }
    }

    /// Whether `ufw` flushes the built-in chains, and so what Docker has in them, each time it starts or stops.
    fn manages_builtins(&self) -> io::Result<bool> {
        for file in &self.settings {
            let text = fs::read_to_string(file)?;
            let mut set = text
                .lines()
                .filter_map(|line| line.trim().strip_prefix("MANAGE_BUILTINS="));
            if let Some(value) = set.next_back() {
                let value = value.split('#').next().unwrap_or_default().trim();
                return Ok(value.trim_matches(['"', '\'']).eq_ignore_ascii_case("yes"));
            }
        }
        Ok(false)
    }

    fn call(&self, args: &[&str]) -> io::Result<()> {
        run(&self.ufw, args)?.ok_or(io::ErrorKind::NotFound)?;
        Ok(())
    }
}

impl Ufw for Program {
    fn unowned(&self, prefix: &str, bridge: &str) -> Result<Unowned, Failure> {
        let unreadable =
            |why: &dyn fmt::Display| Failure::new("firewall.ufw_unreadable", why.to_string());
        let inactive = |why| Failure::new("firewall.ufw_inactive", why);
        let printed = output_within(&self.ufw, &["status", "numbered"], UFW_LIMIT)
            .map_err(|error| unreadable(&error))?
            .ok_or_else(|| inactive("ufw is not installed on this node"))?;
        // Not one byte may be replaced: the digest is over what `ufw` printed.
        let printed = std::str::from_utf8(&printed)
            .map_err(|_| unreadable(&"ufw printed a rule that is no UTF-8"))?;
        let rules = unowned_rules(printed, prefix, bridge)
            .map_err(|why| unreadable(&why))?
            .ok_or_else(|| inactive("ufw does not decide on this node"))?;
        if self
            .manages_builtins()
            .map_err(|error| unreadable(&error))?
        {
            return Err(Failure::new(
                "firewall.ufw_manages_builtins",
                "MANAGE_BUILTINS=yes has ufw flush the built-in chains, and what Docker has in them, whenever it starts or stops",
            ));
        }
        let digest = Digest::of(rules.join("\n").as_bytes());
        Ok(Unowned { rules, digest })
    }

    fn is_active(&self) -> io::Result<bool> {
        status(&self.ufw)
    }

    fn disable(&self) -> io::Result<()> {
        self.call(&["disable"])?;
        if self.is_active()? {
            return Err(io::Error::other("ufw is still active after its disable"));
        }
        Ok(())
    }

    /// A `disable` that was cut off leaves chains without their rules, and `enable` takes them for a firewall that runs. It
    /// also reports no failure of a `ufw` that was enabled before. So `ufw` is always switched off first.
    fn restore(&self) -> io::Result<()> {
        let stopped = self.call(&["disable"]);
        if self.is_active()? {
            stopped?;
            return Err(io::Error::other(
                "ufw did not stop, so it cannot start anew",
            ));
        }
        self.call(&["--force", "enable"])?;
        if self.is_active()? {
            Ok(())
        } else {
            Err(io::Error::other("ufw is not active after its enable"))
        }
    }
}

/// The rules of `ufw status numbered` that are not Orbit's, in order. None when `ufw` is off. No error repeats a line.
fn unowned_rules(
    printed: &str,
    prefix: &str,
    bridge: &str,
) -> Result<Option<Vec<String>>, &'static str> {
    let table = match printed.split_once('\n') {
        Some(("Status: inactive", "")) => return Ok(None),
        // Without a rule that line is all.
        Some(("Status: active", "")) => return Ok(Some(Vec::new())),
        Some(("Status: active", table)) => table,
        _ => return Err("ufw printed no known status"),
    };
    // An empty line comes before the heading and another one after the last rule. Without that one, rules are missing.
    let table = table
        .strip_prefix('\n')
        .and_then(|table| table.strip_suffix("\n\n"))
        .ok_or("ufw's output is cut")?;
    let mut lines = table.split('\n');
    let mut is_heading = |expected: [&str; 3]| {
        lines
            .next()
            .is_some_and(|line| line.split_whitespace().eq(expected))
    };
    if !is_heading(["To", "Action", "From"]) || !is_heading(["--", "------", "----"]) {
        return Err("ufw printed no known heading");
    }
    let (mut rules, mut count) = (Vec::new(), 0_usize);
    for line in lines {
        let numbered = line
            .strip_prefix('[')
            .and_then(|line| line.split_once("] "))
            .filter(|(number, _)| number.trim_start().parse() == Ok(count + 1));
        let (_, rule) = numbered
            .filter(|(_, rule)| is_rule(rule))
            .ok_or("ufw printed a line that is no rule")?;
        count += 1;
        if !is_own(rule, prefix, bridge) {
            rules.push(rule.trim().to_owned());
        }
    }
    if count == 0 {
        return Err("ufw printed a heading and no rule");
    }
    Ok(Some(rules))
}

/// Between a rule and its comment.
const COMMENT: &str = " # ";

/// Whether `rule` says where to, what it does in which direction, and where from. A comment and what `ufw` adds in brackets,
/// such as `(log, out)`, are neither.
fn is_rule(rule: &str) -> bool {
    let rule = rule.split(COMMENT).next().unwrap_or_default();
    let words: Vec<_> = rule.split_whitespace().collect();
    words.windows(4).any(|part| {
        matches!(part[1], "ALLOW" | "DENY" | "REJECT" | "LIMIT")
            && matches!(part[2], "IN" | "OUT" | "FWD")
            && !part[3].starts_with('(')
    })
}

/// Whether `rule`, as `ufw` printed it, has a comment that only this installation writes. With more than one mark of a
/// comment nobody can tell where it starts.
fn is_own(rule: &str, prefix: &str, bridge: &str) -> bool {
    let Some((_, comment)) = rule.split_once(COMMENT) else {
        return false;
    };
    if comment.contains(COMMENT) {
        return false;
    }
    let is_named = comment
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix(':'))
        .is_some_and(|name| !name.trim().is_empty());
    let is_cluster_lan = || {
        parse_cluster_lan_tag(prefix, comment).is_some_and(|allow| {
            allow.source.is_private() && cluster_lan_comment(prefix, allow) == comment
        })
    };
    is_named || is_cluster_lan() || bridge_tags(bridge).iter().any(|tag| tag == comment)
}

/// `rule` with its comment changed by `redact`. What `ufw` itself says of the rule stays.
#[must_use]
pub fn with_comment(rule: &str, redact: impl FnOnce(&str) -> String) -> String {
    match rule.split_once(COMMENT) {
        Some((rule, comment)) => format!("{rule}{COMMENT}{}", redact(comment)),
        None => rule.to_owned(),
    }
}

#[cfg(test)]
#[path = "ufw_shim_tests.rs"]
mod tests;
