//! UFW allow-rule mirroring when the host runs an active UFW alongside Orbit's nftables table.
//!
//! Orbit's nftables chains have policy `accept`, so an `accept` only passes the packet on; when UFW is active with a
//! default incoming `deny`, UFW drops the packet unless the allow is also present in UFW. This module mirrors Orbit's
//! `allow` rules into UFW under Orbit's own comment marker (`<prefix>:rule-<id>`), removes them on destroy, checks for
//! missing mirrors during drift inspection, and never touches any rule without that marker.
//!
//! Ported from the old Orbit agent's `crates/firewall/src/lib.rs` (`Ufw`, `NodeUfw`, `ipv6`, bounded file reads) and
//! `crates/firewall/src/owned.rs` (`Record`, `### tuple ###` parsing, hex comment decoding, foreign-tuple refusal),
//! and `apps/agent/src/commands/firewall/{inventory,native}.rs` (`Backend`, status recognition).

use std::fs;
use std::io::{ErrorKind, Read as _};
use std::net::IpAddr;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::Failure;
use crate::policy::Protocol;
use crate::rules::{self, FirewallRule, Verdict};

const UFW: &str = "/usr/sbin/ufw";
const TIMEOUT: &str = "/usr/bin/timeout";
const MAX_FILE_BYTES: u64 = 8 << 20;

/// One of UFW's two address families, each with its own stored record file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum IpFamily {
    /// IPv4: `/etc/ufw/user.rules`.
    Four,
    /// IPv6: `/etc/ufw/user6.rules`.
    Six,
}

impl IpFamily {
    /// Wire label (`v4` or `v6`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Four => "v4",
            Self::Six => "v6",
        }
    }

    const fn any_cidr(self) -> &'static str {
        match self {
            Self::Four => "0.0.0.0/0",
            Self::Six => "::/0",
        }
    }
}

/// Whether UFW is active, inactive, or not installed on the node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Backend {
    /// `ufw status` reports `Status: active`.
    Active,
    /// `ufw status` reports `Status: inactive`.
    Inactive,
    /// `/usr/sbin/ufw` does not exist.
    Absent,
}

/// How the firewall store reaches UFW: the host's `/usr/sbin/ufw` in production, a double in tests.
pub trait Ufw {
    /// Checks whether UFW is active, inactive, or absent.
    ///
    /// # Errors
    ///
    /// `firewall.ufw_read_failed` when UFW is present but its status cannot be read or is unrecognized.
    fn status(&self) -> Result<Backend, Failure>;

    /// UFW's stored rule records for one family (`/etc/ufw/user.rules` or `/etc/ufw/user6.rules`).
    ///
    /// # Errors
    ///
    /// `firewall.ufw_read_failed` when the file cannot be read.
    fn records(&self, family: IpFamily) -> Result<String, Failure>;

    /// Whether UFW manages IPv6 (`IPV6=yes` in `/etc/default/ufw` / `/etc/ufw/ufw.conf` and `/proc/sys/net/ipv6`).
    ///
    /// # Errors
    ///
    /// `firewall.ufw_read_failed` when the config files cannot be read.
    fn ipv6(&self) -> Result<bool, Failure>;

    /// Runs `ufw` with these arguments.
    ///
    /// # Errors
    ///
    /// `firewall.ufw_apply_failed` when UFW refuses the change.
    fn apply(&self, args: &[String]) -> Result<(), Failure>;
}

/// The node's own UFW, each call bounded by `timeout`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NodeUfw;

impl Ufw for NodeUfw {
    fn status(&self) -> Result<Backend, Failure> {
        match fs::metadata(UFW) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Backend::Absent),
            Err(e) => {
                return Err(Failure::new(
                    "firewall.ufw_read_failed",
                    format!("{UFW}: {e}"),
                ));
            }
            Ok(_) => {}
        }
        let output = Command::new(TIMEOUT)
            .args(["30", UFW, "status"])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| Failure::new("firewall.ufw_read_failed", e.to_string()))?;
        if !output.status.success() {
            return Err(Failure::new(
                "firewall.ufw_read_failed",
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_status(&stdout)
            .ok_or_else(|| Failure::new("firewall.ufw_read_failed", "unrecognized ufw status"))
    }

    fn records(&self, family: IpFamily) -> Result<String, Failure> {
        read_bounded(match family {
            IpFamily::Four => "/etc/ufw/user.rules",
            IpFamily::Six => "/etc/ufw/user6.rules",
        })
    }

    fn ipv6(&self) -> Result<bool, Failure> {
        let default_ufw = read_bounded("/etc/default/ufw")?;
        let ufw_conf = read_bounded("/etc/ufw/ufw.conf")?;
        Ok(parse_ipv6_setting(&[&default_ufw, &ufw_conf])
            && Path::new("/proc/sys/net/ipv6").exists())
    }

    fn apply(&self, args: &[String]) -> Result<(), Failure> {
        let output = Command::new(TIMEOUT)
            .arg("60")
            .arg(UFW)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| Failure::new("firewall.ufw_apply_failed", e.to_string()))?;
        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let detail = if stderr.is_empty() {
                String::from_utf8_lossy(&output.stdout).trim().to_owned()
            } else {
                stderr
            };
            Err(Failure::new("firewall.ufw_apply_failed", detail))
        }
    }
}

/// Reads one UFW config or rule file, bounded to 8 MiB.
fn read_bounded(path: &str) -> Result<String, Failure> {
    let failed = |detail: String| Failure::new("firewall.ufw_read_failed", detail);
    let mut text = String::new();
    let read = fs::File::open(path)
        .and_then(|file| file.take(MAX_FILE_BYTES + 1).read_to_string(&mut text))
        .map_err(|e| failed(format!("{path}: {e}")))?;
    if read as u64 > MAX_FILE_BYTES {
        return Err(failed(format!("{path}: over 8 MiB")));
    }
    Ok(text)
}

/// Parses `ufw status` output: requires exactly one `Status: active` or `Status: inactive` line.
#[must_use]
pub fn parse_status(stdout: &str) -> Option<Backend> {
    let mut found = None;
    for line in stdout.lines().map(str::trim) {
        let state = match line.to_ascii_lowercase().as_str() {
            "status: active" => Some(Backend::Active),
            "status: inactive" => Some(Backend::Inactive),
            _ => None,
        };
        if let Some(state) = state
            && found.replace(state).is_some()
        {
            return None;
        }
    }
    found
}

/// Parses `IPV6=yes|no` from UFW's defaults files (`/etc/default/ufw`, `/etc/ufw/ufw.conf`); later lines win.
#[must_use]
pub fn parse_ipv6_setting(files: &[&str]) -> bool {
    let mut ipv6: Option<String> = None;
    for content in files {
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((key, value)) = trimmed.split_once('=') else {
                continue;
            };
            if !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                continue;
            }
            let value = value.trim().trim_matches(['"', '\'']);
            if !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                continue;
            }
            if key.eq_ignore_ascii_case("ipv6") {
                ipv6 = Some(value.to_ascii_lowercase());
            }
        }
    }
    ipv6.as_deref() == Some("yes")
}

/// One `### tuple ###` record from `/etc/ufw/user.rules` or `/etc/ufw/user6.rules`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Address family (`Four` or `Six`).
    pub family: IpFamily,
    /// `true` for a `route:` rule.
    pub route: bool,
    /// `allow`, `deny`, `reject`, `limit`.
    pub action: String,
    /// `log`, `log-all`, or empty.
    pub log: String,
    /// `tcp`, `udp`, or `any`.
    pub protocol: String,
    /// Destination port, range `first:last`, or `any`.
    pub port: String,
    /// Destination address/CIDR (`0.0.0.0/0` or `::/0` for anywhere).
    pub destination: String,
    /// Source port or `any`.
    pub source_port: String,
    /// Source address/CIDR (`0.0.0.0/0` or `::/0` for anywhere).
    pub source: String,
    /// Application profile tuple, or empty.
    pub apps: String,
    /// Interface token (`in`, `in_<iface>`, `in_<in>!out_<out>`, etc.).
    pub interfaces: String,
    /// Decoded comment, or empty.
    pub comment: String,
}

impl Record {
    /// Whether this record has the exact mirror shape Orbit writes (plain inbound allow, TCP/UDP, no log/app/iface).
    #[must_use]
    pub fn is_mirror_shape(&self) -> bool {
        !self.route
            && self.action == "allow"
            && self.log.is_empty()
            && matches!(self.protocol.as_str(), "tcp" | "udp")
            && self.source_port == "any"
            && self.apps.is_empty()
            && self.interfaces == "in"
            && self.destination == self.family.any_cidr()
    }
}

/// Whether two records have the same traffic tuple (everything except action, log, and comment).
/// UFW allows at most one record per `(family, traffic tuple)`.
#[must_use]
pub fn same_traffic(a: &Record, b: &Record) -> bool {
    (
        &a.family,
        a.route,
        &a.protocol,
        &a.port,
        &a.destination,
        &a.source_port,
        &a.source,
        &a.apps,
        &a.interfaces,
    ) == (
        &b.family,
        b.route,
        &b.protocol,
        &b.port,
        &b.destination,
        &b.source_port,
        &b.source,
        &b.apps,
        &b.interfaces,
    )
}

fn decode_hex(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let decoded: Option<Vec<u8>> = bytes
        .chunks(2)
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|s| u8::from_str_radix(s, 16).ok())
        })
        .collect();
    String::from_utf8(decoded?).ok()
}

/// Canonicalizes an IP address or CIDR so parsed records match normalized rule sources.
fn canonical_endpoint(text: &str) -> String {
    match text.split_once('/') {
        Some((addr, prefix)) => addr
            .parse::<IpAddr>()
            .map_or_else(|_| text.to_owned(), |ip| format!("{ip}/{prefix}")),
        None => text
            .parse::<IpAddr>()
            .map_or_else(|_| text.to_owned(), |ip| ip.to_string()),
    }
}

/// Parses one `### tuple ###` line from UFW's rule files.
#[must_use]
pub fn parse_record(line: &str, family: IpFamily) -> Option<Record> {
    let body = line.strip_prefix("### tuple ### ")?;
    let (body, comment) = match body.split_once(" comment=") {
        Some((body, encoded)) => (body, decode_hex(encoded.trim())?),
        None => (body, String::new()),
    };
    let fields: Vec<&str> = body.split(' ').collect();
    let (core, apps, interfaces) = match fields.as_slice() {
        [core @ .., interfaces] if core.len() == 6 => (core, String::new(), *interfaces),
        [core @ .., dapp, sapp, interfaces] if core.len() == 6 => {
            (core, format!("{dapp} {sapp}"), *interfaces)
        }
        _ => return None,
    };
    let [action, protocol, port, destination, source_port, source] = core else {
        return None;
    };
    let (route, action) = action
        .strip_prefix("route:")
        .map_or((false, *action), |rest| (true, rest));
    let (action, log) = action.split_once('_').unwrap_or((action, ""));
    Some(Record {
        family,
        route,
        action: action.to_owned(),
        log: log.to_owned(),
        protocol: (*protocol).to_owned(),
        port: (*port).to_owned(),
        destination: canonical_endpoint(destination),
        source_port: (*source_port).to_owned(),
        source: canonical_endpoint(source),
        apps,
        interfaces: interfaces.to_owned(),
        comment,
    })
}

/// Extracts the positive rule ID from a comment matching `<comment_prefix><id>`, e.g. `orbit:rule-12` or
/// `orbit-omega:rule-12`. Returns `None` for any comment without that exact marker.
#[must_use]
pub fn owned_rule_id(comment: &str, comment_prefix: &str) -> Option<u64> {
    if comment_prefix.is_empty() {
        return None;
    }
    let rest = comment.strip_prefix(comment_prefix)?;
    if rest.is_empty() || rest.starts_with('0') || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u64>().ok().filter(|id| *id > 0)
}

/// Checks that `comment_prefix` is a safe UFW marker prefix, such as `orbit:rule-` or `orbit-omega:rule-`.
#[must_use]
pub fn valid_comment_prefix(prefix: &str) -> bool {
    (1..=64).contains(&prefix.len())
        && !prefix.starts_with('-')
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
}

/// Reads every `### tuple ###` record from the active UFW families.
fn read_records(ufw: &impl Ufw, families: &[IpFamily]) -> Result<Vec<Record>, Failure> {
    let mut all = Vec::new();
    for &family in families {
        for line in ufw
            .records(family)?
            .lines()
            .filter(|l| l.starts_with("### tuple ###"))
        {
            all.push(parse_record(line, family).ok_or_else(|| {
                Failure::new("firewall.ufw_read_failed", format!("unread record: {line}"))
            })?);
        }
    }
    Ok(all)
}

/// The UFW mirror records desired for all `Allow` operator rules, in Orbit's rule order.
#[must_use]
pub fn desired_records(rules: &[FirewallRule], comment_prefix: &str, ipv6: bool) -> Vec<Record> {
    let mut out = Vec::new();
    for rule in rules::order(rules)
        .into_iter()
        .filter(|r| r.action == Verdict::Allow)
    {
        let comment = format!("{comment_prefix}{}", rule.id);
        let families: &[IpFamily] = if rule.source == "any" {
            if ipv6 {
                &[IpFamily::Four, IpFamily::Six]
            } else {
                &[IpFamily::Four]
            }
        } else if rule.source.contains(':') {
            &[IpFamily::Six]
        } else {
            &[IpFamily::Four]
        };
        let protocols: &[Protocol] = match rule.protocol {
            rules::Transport::Tcp => &[Protocol::Tcp],
            rules::Transport::Udp => &[Protocol::Udp],
            rules::Transport::Any => &[Protocol::Tcp, Protocol::Udp],
        };
        for &protocol in protocols {
            let proto = match protocol {
                Protocol::Tcp => "tcp",
                Protocol::Udp => "udp",
            };
            for &family in families {
                let source = if rule.source == "any" {
                    family.any_cidr().to_owned()
                } else {
                    rule.source.clone()
                };
                out.push(Record {
                    family,
                    route: false,
                    action: "allow".to_owned(),
                    log: String::new(),
                    protocol: proto.to_owned(),
                    port: rule.port.clone(),
                    destination: family.any_cidr().to_owned(),
                    source_port: "any".to_owned(),
                    source,
                    apps: String::new(),
                    interfaces: "in".to_owned(),
                    comment: comment.clone(),
                });
            }
        }
    }
    out
}

/// Builds the `ufw` CLI arguments to add one mirror allow record.
#[must_use]
pub fn add_args(record: &Record) -> Vec<String> {
    let destination = match (record.source.as_str(), record.family) {
        ("0.0.0.0/0", IpFamily::Four) => "0.0.0.0/0",
        ("::/0", IpFamily::Six) => "::/0",
        _ => "any",
    };
    vec![
        record.action.clone(),
        "in".to_owned(),
        "proto".to_owned(),
        record.protocol.clone(),
        "from".to_owned(),
        record.source.clone(),
        "to".to_owned(),
        destination.to_owned(),
        "port".to_owned(),
        record.port.clone(),
        "comment".to_owned(),
        record.comment.clone(),
    ]
}

/// Builds the `ufw` CLI arguments to delete one owned mirror allow record.
#[must_use]
pub fn delete_args(record: &Record) -> Vec<String> {
    let mut args = vec!["--force".to_owned(), "delete".to_owned()];
    args.extend(add_args(record));
    args
}

/// Observed UFW state on the node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// UFW is absent or inactive; no mirroring is needed.
    Inactive,
    /// UFW is active with its IPv6 setting and all stored records.
    Active {
        /// Whether UFW manages IPv6.
        ipv6: bool,
        /// All `### tuple ###` records from the managed families.
        all: Vec<Record>,
    },
}

/// Planned UFW mirror changes, validated before any mutation runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// UFW is absent or inactive.
    Inactive,
    /// UFW is active; holds the exact removals and additions needed to match `desired`.
    Active {
        /// Whether UFW manages IPv6.
        ipv6: bool,
        /// Exact owned records expected after applying.
        desired: Vec<Record>,
        /// Owned records to delete first.
        to_delete: Vec<Record>,
        /// Missing desired records to add.
        to_add: Vec<Record>,
    },
}

/// Inspects UFW state on the node.
///
/// # Errors
///
/// `firewall.ufw_read_failed` when UFW exists but its status, IPv6 setting, or rule files cannot be read.
pub fn inspect(ufw: &impl Ufw) -> Result<State, Failure> {
    match ufw.status()? {
        Backend::Absent | Backend::Inactive => Ok(State::Inactive),
        Backend::Active => {
            let ipv6 = ufw.ipv6()?;
            let families: &[IpFamily] = if ipv6 {
                &[IpFamily::Four, IpFamily::Six]
            } else {
                &[IpFamily::Four]
            };
            let all = read_records(ufw, families)?;
            Ok(State::Active { ipv6, all })
        }
    }
}

/// Plans UFW mirror convergence from `state` to `rules` without mutating anything.
///
/// Refuses before any write if an IPv6 allow is requested while UFW IPv6 is off, if two desired rules share one UFW
/// tuple, if a foreign (unmarked) UFW rule occupies a desired tuple, or if an owned marker sits on an unaddressable
/// rule shape.
///
/// # Errors
///
/// `firewall.input_invalid`, `firewall.ufw_apply_failed`, `firewall.rule_overlap`, `firewall.rule_foreign`,
/// `firewall.ufw_read_failed`.
pub fn plan_sync(
    state: &State,
    rules: &[FirewallRule],
    comment_prefix: &str,
) -> Result<Plan, Failure> {
    if !valid_comment_prefix(comment_prefix) {
        return Err(Failure::from("firewall.input_invalid"));
    }
    let State::Active { ipv6, all } = state else {
        return Ok(Plan::Inactive);
    };
    let desired = desired_records(rules, comment_prefix, *ipv6);
    if !*ipv6 && desired.iter().any(|r| r.family == IpFamily::Six) {
        return Err(Failure::new(
            "firewall.ufw_apply_failed",
            "IPv6 is disabled in ufw",
        ));
    }
    for (i, a) in desired.iter().enumerate() {
        if desired[i + 1..].iter().any(|b| same_traffic(a, b)) {
            return Err(Failure::new(
                "firewall.rule_overlap",
                format!(
                    "two allow rules share ufw tuple {}/{} from {}",
                    a.port, a.protocol, a.source
                ),
            ));
        }
    }
    let mut owned = Vec::new();
    let mut foreign = Vec::new();
    for record in all {
        if owned_rule_id(&record.comment, comment_prefix).is_some() {
            owned.push(record);
        } else {
            foreign.push(record);
        }
    }
    for want in &desired {
        if foreign.iter().any(|f| same_traffic(f, want)) {
            return Err(Failure::new(
                "firewall.rule_foreign",
                format!(
                    "ufw already has a non-orbit rule for {}/{} from {}",
                    want.port, want.protocol, want.source
                ),
            ));
        }
    }
    let mut to_delete = Vec::new();
    for &rec in &owned {
        if !desired.contains(rec) {
            if !rec.is_mirror_shape() {
                return Err(Failure::new(
                    "firewall.ufw_read_failed",
                    format!("unaddressable owned ufw rule: {}", rec.comment),
                ));
            }
            to_delete.push(rec.clone());
        }
    }
    let to_add: Vec<Record> = desired
        .iter()
        .filter(|want| !owned.contains(want))
        .cloned()
        .collect();
    Ok(Plan::Active {
        ipv6: *ipv6,
        desired,
        to_delete,
        to_add,
    })
}

/// Applies a validated [`Plan`] to UFW and verifies the stored records read back identically.
/// Returns whether any UFW command ran.
///
/// # Errors
///
/// `firewall.ufw_apply_failed`, `firewall.ufw_read_failed`, `firewall.ufw_verify_failed`.
pub fn apply_plan(ufw: &impl Ufw, plan: &Plan, comment_prefix: &str) -> Result<bool, Failure> {
    let Plan::Active {
        ipv6,
        desired,
        to_delete,
        to_add,
    } = plan
    else {
        return Ok(false);
    };
    if to_delete.is_empty() && to_add.is_empty() {
        return Ok(false);
    }
    for rec in to_delete {
        ufw.apply(&delete_args(rec))?;
    }
    for rec in to_add {
        ufw.apply(&add_args(rec))?;
    }
    let families: &[IpFamily] = if *ipv6 {
        &[IpFamily::Four, IpFamily::Six]
    } else {
        &[IpFamily::Four]
    };
    let after = read_records(ufw, families)?;
    let owned_after: Vec<&Record> = after
        .iter()
        .filter(|r| owned_rule_id(&r.comment, comment_prefix).is_some())
        .collect();
    if owned_after.len() != desired.len()
        || !desired.iter().all(|w| owned_after.contains(&w))
    {
        return Err(Failure::new(
            "firewall.ufw_verify_failed",
            "ufw rules read back differ",
        ));
    }
    Ok(true)
}

#[cfg(test)]
#[path = "ufw_tests.rs"]
mod tests;
