//! Rules owned by their exact comment (ADR 0271): `ufw.ensure_rule` with the tuple fields, and `ufw.rule.list`. The comment
//! and the list's prefix come wholly from the order, checked by charset and length only.
//!
//! The primitive writes and deletes one shape, the one Orbit's rules take: an `allow`, plain or `route`, with exact
//! interfaces, one address or `any` on each side, `tcp` or `udp`, one destination port and the exact comment. It reads ufw's
//! own records, the `### tuple ###` lines of `/etc/ufw/user.rules` and `/etc/ufw/user6.rules`, which exist whether or not the
//! firewall is active and keep each family and each comment (hex-encoded, so read whole) apart. A record belongs to the rule
//! only when its traffic, action, log and comment all match. ufw keeps one rule per traffic tuple and family, replaces it on
//! an add that differs in action, log or comment, and deletes by specification whatever comment it has, so any other
//! record with the rule's traffic refuses before any change. A rule from and to anywhere has one record per family, and the
//! primitive adds and deletes each family's record on its own, through ufw's explicit `0.0.0.0/0` and `::/0`.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use super::plan::{Input, Refusal};
use super::{Failure, IpFamily, Ufw};

/// The most rules `ufw.rule.list` answers; more refuse `firewall.output_too_large`.
pub const MAX_RULES: usize = 256;

const BAD: Refusal = "firewall.input_invalid";

/// One rule in the form `ufw.ensure_rule` takes it, without `ensure`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Tuple {
    /// A `ufw route` rule.
    pub route: bool,
    /// `allow`.
    pub action: String,
    /// `in on <interface>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interface_in: Option<String>,
    /// `out on <interface>`, on a route rule with `interface_in`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interface_out: Option<String>,
    /// `any` or one address.
    pub source: String,
    /// `any` or one address.
    pub destination: String,
    /// One destination port.
    pub port: String,
    /// `tcp` or `udp`.
    pub protocol: String,
    /// The exact comment, from the order.
    pub comment: String,
}

/// One rule `ufw.rule.list` answers: a tuple, or a rule under the prefix in another shape, which this primitive never
/// deletes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum Entry {
    /// A rule `ufw.ensure_rule` addresses.
    Rule(Tuple),
    /// A rule in a shape Orbit never writes, or with a comment that is not exact.
    Unaddressable {
        /// Always `true`.
        unaddressable: bool,
        /// Its comment, whole.
        comment: String,
    },
}

/// `ufw.rule.list`'s answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Listed {
    /// The rules whose comment starts with the prefix, in ufw's order, one entry for both families of a rule.
    pub rules: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    comment_prefix: String,
}

/// The traffic, action and log of one `### tuple ###` record, as ufw keeps them, and its comment decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    family: IpFamily,
    route: bool,
    action: String,
    log: String,
    protocol: String,
    port: String,
    destination: String,
    source_port: String,
    source: String,
    apps: String,
    interfaces: String,
    comment: String,
}

/// The longest comment or prefix: ufw sets no limit of its own, so the limit of iptables' comment match.
pub const MAX_COMMENT_BYTES: usize = 255;

/// Every word ufw 0.36.2 reads as syntax in a command line, compared case-insensitively. From `ufw/frontend.py`'s
/// `parse_command`: the basic, app, logging, default, status, show and rule commands it registers; and from `ufw/parser.py`'s
/// `UFWCommandRule.parse` and `UFWCommandRouteRule.parse`: the rule keys, `route`, `rule`, `log`, `log-all` and `any`.
pub const UFW_WORDS: &[&str] = &[
    "added", "after-rules", "allow", "any", "app", "basic", "before-rules", "builtins", "comment", "default", "delete",
    "deny", "disable", "enable", "from", "full", "help", "high", "in", "info", "insert", "limit", "list", "listening", "log",
    "log-all", "logging", "logging-rules", "low", "medium", "numbered", "off", "on", "out", "port", "prepend", "proto", "raw",
    "reject", "reload", "reset", "route", "rule", "show", "status", "to", "update", "user-rules", "verbose", "version",
];

/// Whether `text` is a comment or a comment prefix this primitive takes, so that ufw reads it as plain data: 1 to
/// [`MAX_COMMENT_BYTES`] bytes of letters, digits, `.`, `_`, `:`, `/` and `-`, one token with no leading `-` (no flag, such
/// as `--rootdir=`), and none of [`UFW_WORDS`]. A newline is never in it, so a comment ufw keeps over two lines never
/// matches one.
pub fn exact_comment(text: &str) -> bool {
    (1..=MAX_COMMENT_BYTES).contains(&text.len())
        && !text.starts_with('-')
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
        && !UFW_WORDS.iter().any(|word| word.eq_ignore_ascii_case(text))
}

/// Whether the input takes the comment-owned form: it names any tuple field, `route`, `interface_in`, `interface_out` or
/// `destination`. Each tuple `ufw.rule.list` answers names `route` and `destination`.
pub fn addressed(input: &Input) -> bool {
    input.route.is_some() || input.interface_in.is_some() || input.interface_out.is_some() || input.destination.is_some()
}

fn interface_shape(text: &str) -> bool {
    (1..=15).contains(&text.len())
        && text.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn port_shape(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 5
        && text.bytes().all(|b| b.is_ascii_digit())
        && !text.starts_with('0')
        && text.parse::<u32>().is_ok_and(|port| port <= 65_535)
}

/// One side of a rule: anywhere, or one address of one family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Any,
    Address(IpFamily),
}

/// `any`, or one address as ufw writes it back (canonical).
fn address(text: &str) -> Option<Side> {
    if text == "any" {
        return Some(Side::Any);
    }
    let parsed = text.parse::<IpAddr>().ok().filter(|parsed| parsed.to_string() == text)?;
    Some(Side::Address(if parsed.is_ipv6() { IpFamily::Six } else { IpFamily::Four }))
}

/// Both families, which a rule from and to anywhere has where ufw keeps IPv6.
const BOTH: &[IpFamily] = &[IpFamily::Four, IpFamily::Six];

/// The families the rule has records in: an address's family, or for a rule from and to anywhere the families ufw keeps
/// (`anywhere`). `None` when the two sides disagree or one is not an address.
fn families(tuple: &Tuple, anywhere: &[IpFamily]) -> Option<Vec<IpFamily>> {
    match (address(&tuple.source)?, address(&tuple.destination)?) {
        (Side::Any, Side::Any) => Some(anywhere.to_vec()),
        (Side::Address(family), Side::Any) | (Side::Any, Side::Address(family)) => Some(vec![family]),
        (Side::Address(a), Side::Address(b)) => (a == b).then(|| vec![a]),
    }
}

/// Whether the tuple is in the one shape this primitive writes.
fn valid(tuple: &Tuple) -> bool {
    tuple.action == "allow"
        && tuple.interface_in.as_deref().map_or(true, interface_shape)
        && tuple.interface_out.as_deref().map_or(true, |out| tuple.route && tuple.interface_in.is_some() && interface_shape(out))
        && port_shape(&tuple.port)
        && matches!(tuple.protocol.as_str(), "tcp" | "udp")
        && exact_comment(&tuple.comment)
        && families(tuple, BOTH).is_some()
}

/// The words after `ufw` that add or delete the rule's record of one family, without the comment. A side that is `any` of a
/// rule from and to anywhere is written `0.0.0.0/0` or `::/0`, which ufw keeps for that family alone.
fn spec(tuple: &Tuple, family: IpFamily) -> Vec<String> {
    let anywhere = tuple.source == "any" && tuple.destination == "any";
    let side = |location: &str| match (anywhere, family) {
        (true, IpFamily::Six) => "::/0".to_owned(),
        (true, _) => "0.0.0.0/0".to_owned(),
        (false, _) => location.to_owned(),
    };
    let mut words: Vec<String> = Vec::new();
    if tuple.route {
        words.push("route".to_owned());
    }
    words.push(tuple.action.clone());
    if let Some(interface) = &tuple.interface_in {
        words.extend(["in".to_owned(), "on".to_owned(), interface.clone()]);
    }
    if let Some(interface) = &tuple.interface_out {
        words.extend(["out".to_owned(), "on".to_owned(), interface.clone()]);
    }
    words.extend(["from".to_owned(), side(&tuple.source), "to".to_owned(), side(&tuple.destination)]);
    words.extend(["port".to_owned(), tuple.port.clone(), "proto".to_owned(), tuple.protocol.clone()]);
    words
}

/// The record ufw keeps for the tuple in one family, without its comment.
fn wanted(tuple: &Tuple, family: IpFamily) -> Record {
    let anywhere = |location: &str| match (location, family) {
        ("any", IpFamily::Six) => "::/0".to_owned(),
        ("any", _) => "0.0.0.0/0".to_owned(),
        (other, _) => other.to_owned(),
    };
    let interfaces = match (&tuple.interface_in, &tuple.interface_out) {
        (Some(inbound), Some(outbound)) => format!("in_{inbound}!out_{outbound}"),
        (Some(inbound), None) => format!("in_{inbound}"),
        _ => "in".to_owned(),
    };
    Record {
        family,
        route: tuple.route,
        action: tuple.action.clone(),
        log: String::new(),
        protocol: tuple.protocol.clone(),
        port: tuple.port.clone(),
        destination: anywhere(&tuple.destination),
        source_port: "any".to_owned(),
        source: anywhere(&tuple.source),
        apps: String::new(),
        interfaces,
        comment: tuple.comment.clone(),
    }
}

/// Whether two records have the same traffic, as ufw's `UFWRule.match` compares them: all but the action, the log and the
/// comment.
fn same_traffic(a: &Record, b: &Record) -> bool {
    (&a.family, a.route, &a.protocol, &a.port, &a.destination, &a.source_port, &a.source, &a.apps, &a.interfaces)
        == (&b.family, b.route, &b.protocol, &b.port, &b.destination, &b.source_port, &b.source, &b.apps, &b.interfaces)
}

fn hex(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    if bytes.len() % 2 != 0 {
        return None;
    }
    let decoded: Option<Vec<u8>> =
        bytes.chunks(2).map(|pair| std::str::from_utf8(pair).ok().and_then(|pair| u8::from_str_radix(pair, 16).ok())).collect();
    String::from_utf8(decoded?).ok()
}

/// An address as Rust writes the parsed value, so a record and an input compare as addresses: ufw keeps `::c000:201` as
/// `::192.0.2.1`. Anything else (`0.0.0.0/0`, a network) stays as ufw wrote it.
fn canonical(text: &str) -> String {
    text.parse::<IpAddr>().map_or_else(|_| text.to_owned(), |address| address.to_string())
}

/// One `### tuple ###` line as ufw writes it (`_write_rules`); `None` for a record outside that form.
fn record(line: &str, family: IpFamily) -> Option<Record> {
    let body = line.strip_prefix("### tuple ### ")?;
    let (body, comment) = match body.split_once(" comment=") {
        Some((body, encoded)) => (body, hex(encoded.trim())?),
        None => (body, String::new()),
    };
    let fields: Vec<&str> = body.split(' ').collect();
    let (core, apps, interfaces) = match fields.as_slice() {
        [core @ .., interfaces] if core.len() == 6 => (core, String::new(), *interfaces),
        [core @ .., dapp, sapp, interfaces] if core.len() == 6 => (core, format!("{dapp} {sapp}"), *interfaces),
        _ => return None,
    };
    let [action, protocol, port, destination, source_port, source] = core else { return None };
    let (route, action) = action.strip_prefix("route:").map_or((false, *action), |action| (true, action));
    let (action, log) = action.split_once('_').unwrap_or((action, ""));
    Some(Record {
        family,
        route,
        action: action.to_owned(),
        log: log.to_owned(),
        protocol: (*protocol).to_owned(),
        port: (*port).to_owned(),
        destination: canonical(destination),
        source_port: (*source_port).to_owned(),
        source: canonical(source),
        apps,
        interfaces: interfaces.to_owned(),
        comment,
    })
}

/// The record's rule as a tuple, when it is in the one shape this primitive writes and ufw keeps it as this primitive would.
fn tuple(record: &Record) -> Option<Tuple> {
    let anywhere = |location: &str| if matches!(location, "0.0.0.0/0" | "::/0") { "any".to_owned() } else { location.to_owned() };
    let (interface_in, interface_out) = match record.interfaces.split_once('!') {
        Some((inbound, outbound)) => (Some(inbound.strip_prefix("in_")?.to_owned()), Some(outbound.strip_prefix("out_")?.to_owned())),
        None if record.interfaces == "in" => (None, None),
        None => (Some(record.interfaces.strip_prefix("in_")?.to_owned()), None),
    };
    let tuple = Tuple {
        route: record.route,
        action: record.action.clone(),
        interface_in,
        interface_out,
        source: anywhere(&record.source),
        destination: anywhere(&record.destination),
        port: record.port.clone(),
        protocol: record.protocol.clone(),
        comment: record.comment.clone(),
    };
    (valid(&tuple) && families(&tuple, BOTH)?.contains(&record.family) && wanted(&tuple, record.family) == *record).then_some(tuple)
}

/// The families ufw manages: IPv6 too only when ufw can use it ([`Ufw::ipv6`]), as its backend decides.
fn usable(ufw: &impl Ufw) -> Result<&'static [IpFamily], Failure> {
    Ok(if ufw.ipv6()? { BOTH } else { &[IpFamily::Four] })
}

/// Every record of the families ufw manages, in ufw's order: like ufw, it reads `user6.rules` only when it uses IPv6. A line
/// that only looks like a record refuses.
fn records(ufw: &impl Ufw, families: &[IpFamily]) -> Result<Vec<Record>, Failure> {
    let mut all = Vec::new();
    for family in families.iter().copied() {
        for line in ufw.records(family)?.lines().filter(|line| line.starts_with("### tuple ###")) {
            all.push(record(line, family).ok_or(Failure { code: "firewall.read_failed", detail: format!("unread record: {line}") })?);
        }
    }
    Ok(all)
}

/// Checks an input with an exact comment and returns its tuple and whether it is absent.
fn owned(input: Input) -> Result<(Tuple, bool), Refusal> {
    if input.retain || !matches!(input.ensure.as_str(), "present" | "absent") {
        return Err(BAD);
    }
    let tuple = Tuple {
        route: input.route.unwrap_or(false),
        action: input.action,
        interface_in: input.interface_in,
        interface_out: input.interface_out,
        source: input.source,
        destination: input.destination.unwrap_or_else(|| "any".to_owned()),
        port: input.port,
        protocol: input.protocol,
        comment: input.comment,
    };
    if !valid(&tuple) {
        return Err(BAD);
    }
    Ok((tuple, input.ensure == "absent"))
}

/// Converges a rule owned by its exact comment and returns how many ufw changes it made: one per family.
///
/// # Errors
///
/// `firewall.input_invalid`, `firewall.backend_inactive` (present only), `firewall.read_failed`, `firewall.rule_foreign`
/// when another record has the rule's traffic, `firewall.apply_failed`, `firewall.verify_failed` or
/// `firewall.remove_verify_failed`.
pub fn ensure(ufw: &impl Ufw, input: Input) -> Result<u32, Failure> {
    let (tuple, absent) = owned(input)?;
    if !absent {
        super::plan::inventory(&ufw.status()?)?;
    }
    let managed = usable(ufw)?;
    let before = records(ufw, managed)?;
    let mine: Vec<Record> = [IpFamily::Four, IpFamily::Six].into_iter().map(|family| wanted(&tuple, family)).collect();
    if before.iter().any(|record| mine.iter().any(|own| same_traffic(record, own) && record != own)) {
        return Err(Failure::from("firewall.rule_foreign"));
    }
    let held = |all: &[Record], family: IpFamily| all.contains(&wanted(&tuple, family));
    // Absent deletes each record left in a family ufw manages, as `ufw delete` does. Present adds each needed record that is
    // missing; ufw refuses an IPv6 address it cannot use, so that add fails instead of passing unwritten.
    let changes: Vec<IpFamily> = families(&tuple, managed)
        .ok_or(Failure::from(BAD))?
        .into_iter()
        .filter(|family| if absent { managed.contains(family) && held(&before, *family) } else { !held(&before, *family) })
        .collect();
    for family in &changes {
        let words = spec(&tuple, *family);
        let args = if absent {
            let (scope, rule) = words.split_first().filter(|(first, _)| *first == "route").map_or((None, words.as_slice()), |(first, rule)| (Some(first), rule));
            [vec!["--force".to_owned()], scope.cloned().into_iter().collect(), vec!["delete".to_owned()], rule.to_vec()].concat()
        } else {
            [words, vec!["comment".to_owned(), tuple.comment.clone()]].concat()
        };
        ufw.apply(&args)?;
    }
    if changes.is_empty() {
        return Ok(0);
    }
    let after = records(ufw, managed)?;
    if changes.iter().any(|family| held(&after, *family) == absent) {
        return Err(Failure::from(if absent { "firewall.remove_verify_failed" } else { "firewall.verify_failed" }));
    }
    Ok(u32::try_from(changes.len()).unwrap_or(u32::MAX))
}

/// `ufw.rule.list`: the rules whose comment starts with `comment_prefix`, each a tuple or unaddressable, one entry for both
/// families of a rule. It changes nothing, and it reads an inactive firewall too.
///
/// # Errors
///
/// `firewall.input_invalid` unless the prefix has a comment's shape ([`exact_comment`]); `firewall.read_failed`;
/// `firewall.output_too_large` past [`MAX_RULES`].
pub fn list(ufw: &impl Ufw, input: &serde_json::Value) -> Result<Listed, Failure> {
    let prefix = serde_json::from_value::<ListInput>(input.clone())
        .ok()
        .filter(|input| exact_comment(&input.comment_prefix))
        .ok_or(Failure::from(BAD))?
        .comment_prefix;
    let mut rules: Vec<Entry> = Vec::new();
    for record in records(ufw, usable(ufw)?)?.iter().filter(|record| record.comment.starts_with(&prefix)) {
        let entry = tuple(record)
            .map_or_else(|| Entry::Unaddressable { unaddressable: true, comment: record.comment.clone() }, Entry::Rule);
        if !rules.contains(&entry) {
            rules.push(entry);
        }
        if rules.len() > MAX_RULES {
            return Err(Failure::from("firewall.output_too_large"));
        }
    }
    Ok(Listed { rules })
}
