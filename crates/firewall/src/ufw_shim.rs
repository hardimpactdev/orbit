//! The only UFW integration. Manages Orbit's coexistence rules (static Instance bridge rules and Cluster LAN allow
//! rules) on shared hosts where an external active `ufw` owns host policy, and lists every rule for the audit. Never
//! touches rules Orbit did not create.

use std::{
    collections::BTreeSet,
    io,
    net::Ipv4Addr,
    num::NonZeroU16,
    sync::{Mutex, MutexGuard, PoisonError},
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
/// The bound of one `ufw` call of a change that can still be taken back: one that takes longer hangs.
const CHANGE_LIMIT: Duration = Duration::from_secs(4);
/// How many rules a change adds or deletes before it knows how long the way back takes for one.
const GUESSED: usize = 2;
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
    /// Goes back to the confirmed rules: adds those that are missing, then deletes what the change added. It is given no
    /// rules and reads nothing.
    Undo,
}

/// What [`ClusterLanStep::Add`] and [`ClusterLanStep::Delete`] did in `ufw`, and how long its commands took. They start
/// none that [`ClusterLanStep::Undo`] could not take back in time with all others. How long that takes is measured: a step
/// with more than [`GUESSED`] rules takes one back and makes it again before it goes on.
#[derive(Debug, Default, Clone)]
#[non_exhaustive]
pub struct ClusterLanChange {
    /// When everything has to be taken back, if it comes to that. Without it no time is kept for it.
    back: Option<Instant>,
    /// Orbit's rules that `ufw` holds again afterwards.
    pub confirmed: Vec<ClusterLanAllow>,
    /// The rules that are to be deleted for that. One is in here before the command that adds it starts: a command that is
    /// cut off may have done its work.
    pub added: Vec<ClusterLanAllow>,
    /// The confirmed rules that are to be added for that: those the change deleted, by the same rule, and those that were
    /// missing before.
    pub missing: Vec<ClusterLanAllow>,
    /// The longest time an `allow`, a `delete` and any command took.
    allow: Option<Sample>,
    delete: Option<Sample>,
    any: Duration,
}

/// The longest time one verb took.
#[derive(Debug, Clone, Copy)]
struct Sample {
    longest: Duration,
    /// What the other verb took at most by then: once it takes longer, so does this one.
    other: Option<Duration>,
}

impl ClusterLanChange {
    /// A change of the `confirmed` rules that is taken back by `back`, or never was.
    #[must_use]
    pub fn new(confirmed: Vec<ClusterLanAllow>, back: Instant) -> Self {
        Self {
            back: Some(back),
            confirmed,
            ..Self::default()
        }
    }

    /// When [`ClusterLanStep::Undo`] has to start at the latest.
    #[must_use]
    pub fn undo_by(&self) -> Option<Instant> {
        let back = self.back?;
        Some(back.checked_sub(self.undo()).unwrap_or_else(Instant::now))
    }

    fn sample(&self, verb: Verb) -> Option<Sample> {
        match verb {
            Verb::Allow => self.allow,
            Verb::Delete => self.delete,
        }
    }

    /// Notes that a command for `verb` took this long.
    fn took(&mut self, verb: Verb, time: Duration) {
        let (own, other) = match verb {
            Verb::Allow => (&mut self.allow, &mut self.delete),
            Verb::Delete => (&mut self.delete, &mut self.allow),
        };
        let beside = other.map(|other| other.longest);
        let sample = match *own {
            Some(own) if own.longest >= time => Sample {
                other: own.other.or(beside),
                ..own
            },
            _ => Sample {
                longest: time,
                other: beside,
            },
        };
        *own = Some(sample);
        if let Some(other) = other {
            other.other.get_or_insert(sample.longest);
        }
    }

    /// How long one more command for `verb` takes. A `ufw` that got slower since `verb` ran is slower at that too: its time
    /// grows as much as that of the other verb did, and is never less than what any command took. A verb that did not run
    /// yet counts as twice as slow as the other one.
    fn estimate(&self, verb: Verb) -> Duration {
        let other = self.sample(verb.back()).map(|other| other.longest);
        let Some(sample) = self.sample(verb) else {
            return self.any.max(2 * other.unwrap_or(self.any));
        };
        let grown = match (sample.other, other) {
            (Some(was), Some(now)) if !was.is_zero() && now > was => {
                let nanos =
                    sample.longest.as_nanos().saturating_mul(now.as_nanos()) / was.as_nanos();
                Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
            }
            _ => sample.longest,
        };
        grown.max(self.any)
    }

    /// How long taking everything back takes, and a quarter more for a `ufw` that slows down only then.
    fn undo(&self) -> Duration {
        let pace = |verb: Verb| {
            let time = self.estimate(verb);
            time.saturating_add(time / 4)
        };
        let (allow, delete) = (pace(Verb::Allow), pace(Verb::Delete));
        let times = |pace: Duration, rules: &[ClusterLanAllow]| {
            pace.saturating_mul(u32::try_from(rules.len()).unwrap_or(u32::MAX))
        };
        times(allow, &self.missing).saturating_add(times(delete, &self.added))
    }
}

/// Syncs Orbit's Cluster LAN allow rules in UFW when UFW is active, as `step` says. It deletes only rules tagged for
/// `prefix`. Never touches or takes over rules Orbit did not create: an existing unowned matching allow is left as-is,
/// and an existing unowned matching deny/reject is left as-is and reported in `diagnostics`.
///
/// All its commands together end by `until`. Without it each has its own limit. `change` is what the change did before, and
/// follows what this step does as it happens: whoever stops waiting for it can still take it back.
///
/// # Errors
/// Returns an error for an invalid name prefix, a failed UFW command, or one that did not end in time.
pub fn sync_cluster_lan(
    prefix: &str,
    allows: &[ClusterLanAllow],
    step: ClusterLanStep,
    until: Option<Instant>,
    change: &Mutex<ClusterLanChange>,
) -> Result<ClusterLanSync, String> {
    sync_cluster_lan_with(UFW, prefix, allows, step, until, change).map_err(|err| err.to_string())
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
    change: &Mutex<ClusterLanChange>,
) -> io::Result<ClusterLanSync> {
    if !orbit_proto::is_name_prefix(prefix) {
        return Err(io::Error::other(format!("invalid name prefix: {prefix}")));
    }
    let ufw = Ufw {
        program: ufw,
        prefix,
        step,
        until,
        change,
    };
    let desired: BTreeSet<ClusterLanAllow> = allows
        .iter()
        .copied()
        .filter(|allow| allow.source.is_private())
        .collect();
    let done = |changed| ClusterLanSync {
        changed,
        ..ClusterLanSync::default()
    };
    match step {
        ClusterLanStep::Delete => {
            ufw.edit_all(Verb::Delete, desired.iter().copied())?;
            return Ok(done(!desired.is_empty()));
        }
        ClusterLanStep::Undo => return ufw.undo().map(done),
        ClusterLanStep::Replace | ClusterLanStep::Add => {}
    }
    if !desired.is_empty()
        && !ufw
            .run(&["status"])?
            .map_or(Ok(false), |text| active(&text))?
    {
        return Ok(ClusterLanSync::default());
    }
    let Some(added) = ufw.run(&["show", "added"])? else {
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
    let mut missing = Vec::new();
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
        missing.push(*rule);
    }
    if step == ClusterLanStep::Add {
        let mut change = ufw.change();
        let lost = change.confirmed.iter().copied().filter(|rule| {
            !owned.contains(rule) && !unowned.iter().any(|existing| existing.matches(*rule))
        });
        let lost: Vec<_> = lost.collect();
        change.missing.extend(lost);
    }
    ufw.edit_all(Verb::Allow, missing.iter().copied())?;
    out.changed = !missing.is_empty();
    let stale = owned.difference(&desired).copied();
    if step == ClusterLanStep::Add {
        out.stale = stale.collect();
        return Ok(out);
    }
    let stale: Vec<_> = stale.collect();
    ufw.edit_all(Verb::Delete, stale.iter().copied())?;
    out.changed |= !stale.is_empty();
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verb {
    Allow,
    Delete,
}

impl Verb {
    fn back(self) -> Self {
        match self {
            Self::Allow => Self::Delete,
            Self::Delete => Self::Allow,
        }
    }
}

/// `ufw` during one step of a change.
struct Ufw<'a> {
    program: &'a str,
    prefix: &'a str,
    step: ClusterLanStep,
    until: Option<Instant>,
    change: &'a Mutex<ClusterLanChange>,
}

impl Ufw<'_> {
    fn change(&self) -> MutexGuard<'_, ClusterLanChange> {
        self.change.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether what it does now can still be taken back.
    fn can_be_undone(&self) -> bool {
        matches!(self.step, ClusterLanStep::Add | ClusterLanStep::Delete)
    }

    fn run(&self, args: &[&str]) -> io::Result<Option<String>> {
        let limit = if self.can_be_undone() {
            CHANGE_LIMIT
        } else {
            UFW_LIMIT
        };
        self.run_within(args, limit)
    }

    fn run_within(&self, args: &[&str], limit: Duration) -> io::Result<Option<String>> {
        let started = Instant::now();
        let left = self.until.map_or(limit, |until| {
            limit.min(until.saturating_duration_since(started))
        });
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "ufw did not finish in time",
            ));
        }
        let done = run_within(self.program, args, left);
        let mut change = self.change();
        change.any = change.any.max(started.elapsed());
        done
    }

    /// Adds or deletes Orbit's own `rules`.
    fn edit_all(
        &self,
        verb: Verb,
        rules: impl ExactSizeIterator<Item = ClusterLanAllow>,
    ) -> io::Result<()> {
        let measures = self.can_be_undone() && rules.len() > GUESSED;
        for (at, rule) in rules.enumerate() {
            if self.can_be_undone() {
                self.record(verb, rule)?;
            }
            self.edit(verb, rule)?;
            if measures && at + 1 == GUESSED && self.change().sample(verb.back()).is_none() {
                self.edit(verb.back(), rule)?;
                self.edit(verb, rule)?;
            }
        }
        Ok(())
    }

    fn edit(&self, verb: Verb, rule: ClusterLanAllow) -> io::Result<()> {
        let limit = if self.can_be_undone() {
            self.spare(verb)?
        } else {
            UFW_LIMIT
        };
        let (source, port) = (rule.source.to_string(), rule.port.to_string());
        let comment = cluster_lan_comment(self.prefix, rule);
        let words = [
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
        let start = match verb {
            Verb::Allow => &["allow"][..],
            Verb::Delete => &["--force", "delete", "allow"],
        };
        let started = Instant::now();
        let done = self.run_within(&[start, &words].concat(), limit);
        self.change().took(verb, started.elapsed());
        done?.ok_or(io::ErrorKind::NotFound)?;
        Ok(())
    }

    /// Puts on record what taking `verb` back for `rule` needs, unless there is no time to do that afterwards.
    fn record(&self, verb: Verb, rule: ClusterLanAllow) -> io::Result<()> {
        let mut change = self.change();
        let before = change.clone();
        match (verb, change.confirmed.contains(&rule)) {
            (Verb::Allow, false) => change.added.push(rule),
            (Verb::Delete, true) => change.missing.push(rule),
            // A confirmed rule that was missing is on record already, and any other one that goes needs no way back.
            (Verb::Allow, true) | (Verb::Delete, false) => {}
        }
        drop(change);
        self.spare(verb).map(drop).inspect_err(|_| {
            *self.change() = before;
        })
    }

    /// How long a command for `verb` may take so that everything on record can still be taken back in time. An error when
    /// `ufw` needs longer.
    fn spare(&self, verb: Verb) -> io::Result<Duration> {
        let change = self.change();
        let Some(by) = change.undo_by() else {
            return Ok(CHANGE_LIMIT);
        };
        let left = by.saturating_duration_since(Instant::now());
        let longest = change
            .sample(verb)
            .map_or(change.any, |sample| sample.longest);
        if left.is_zero() || left < longest.max(change.any) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "ufw is too slow: more changes could not be taken back in time",
            ));
        }
        Ok(CHANGE_LIMIT.min(left))
    }

    /// Takes the change back, as far as `ufw` lets it. Answers whether there was anything to take back, or the first error.
    fn undo(&self) -> io::Result<bool> {
        let (missing, added) = {
            let change = self.change();
            (change.missing.clone(), change.added.clone())
        };
        let edits = missing.iter().map(|rule| (Verb::Allow, *rule));
        let edits = edits.chain(added.iter().map(|rule| (Verb::Delete, *rule)));
        let done: Vec<_> = edits.map(|(verb, rule)| self.edit(verb, rule)).collect();
        let any = !done.is_empty();
        done.into_iter().collect::<io::Result<()>>().map(|()| any)
    }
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
