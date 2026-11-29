//! Rules owned by their exact comment (ADR 0271): `ufw.ensure_rule` with a comment `orbit:<name>`, and `ufw.rule.list`.
//!
//! Such a rule is addressed by ufw's full tuple: `route`, `action`, `direction`, `log`, `interface_in`, `interface_out`,
//! `source`, `source_port`, `source_app`, `destination`, `port`, `destination_app` and `protocol`, each as ufw keeps it. The
//! primitive reads ufw's own records, the `### tuple ###` lines of `/etc/ufw/user.rules` and `/etc/ufw/user6.rules`, which
//! exist whether or not the firewall is active and keep each family and each comment (hex-encoded) apart. A record belongs
//! to the rule only when its traffic, action, log and comment all match. ufw keeps one rule per traffic tuple and family and
//! replaces it on an add that differs in action, log or comment, so any other record with the same traffic refuses before
//! any change. The words that add and delete a rule are the ones ufw writes for it (`UFWCommandRule.get_command`).

use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use super::plan::{port_shape, Input, Refusal};
use super::{Failure, IpFamily, Ufw};

/// The most rules `ufw.rule.list` answers; more refuse `firewall.output_too_large`.
pub const MAX_RULES: usize = 256;

const BAD: Refusal = "firewall.input_invalid";

/// One rule in the form `ufw.ensure_rule` takes it, without `ensure`: what `ufw.rule.list` answers for each rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Tuple {
    /// A `ufw route` rule.
    pub route: bool,
    /// `allow`, `deny`, `reject` or `limit`.
    pub action: String,
    /// `in` or `out`.
    pub direction: String,
    /// `log` or `log-all`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    /// `in on <interface>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interface_in: Option<String>,
    /// `out on <interface>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interface_out: Option<String>,
    /// `any`, an address or a network, as ufw writes it.
    pub source: String,
    /// The source port, a range or a list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_port: Option<String>,
    /// A ufw application as the source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_app: Option<String>,
    /// `any`, an address or a network, as ufw writes it.
    pub destination: String,
    /// The destination port, a range or a list, or `any`.
    pub port: String,
    /// A ufw application as the destination.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination_app: Option<String>,
    /// `any` or one protocol, as ufw keeps it: `any` is one rule for every protocol.
    pub protocol: String,
    /// The exact comment, `orbit:<name>`.
    pub comment: String,
}

/// `ufw.rule.list`'s answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Listed {
    /// The rules whose comment starts with the prefix, in ufw's order, one per rule for both families.
    pub rules: Vec<Tuple>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    comment_prefix: String,
}

/// One `### tuple ###` record of one family: its rule, and its comment decoded, which may be any text.
#[derive(Debug, Clone)]
struct Record {
    six: bool,
    tuple: Tuple,
}

/// Whether `text` is an exact comment: `orbit:` and up to 58 letters, digits, `.`, `_`, `:` or `-`.
pub fn exact_comment(text: &str) -> bool {
    text.strip_prefix("orbit:").is_some_and(|name| !name.is_empty() && name_shape(name))
}

fn name_shape(text: &str) -> bool {
    text.len() <= 58 && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

fn interface_shape(text: &str) -> bool {
    (1..=15).contains(&text.len())
        && text.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn app_shape(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && text.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b" ._+-".contains(&b))
        && !text.ends_with(' ')
}

/// One port, a range, or a list of up to 15 of them, as ufw keeps it.
fn ports_shape(text: &str) -> bool {
    let parts: Vec<&str> = text.split(',').collect();
    parts.len() <= 15 && parts.iter().all(|part| port_shape(part))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Any,
    Four,
    Six,
}

/// `any`, or one address or network written as ufw writes it back: canonical, without host bits, and without a prefix that
/// spans the whole address or none of it. Answers its family.
fn address(text: &str) -> Option<Family> {
    if text == "any" {
        return Some(Family::Any);
    }
    let (host, prefix) = text.split_once('/').map_or((text, None), |(host, prefix)| (host, Some(prefix)));
    let parsed = host.parse::<IpAddr>().ok().filter(|parsed| parsed.to_string() == host)?;
    let (value, width) = match parsed {
        IpAddr::V4(four) => (u128::from(u32::from(four)), 32),
        IpAddr::V6(six) => (u128::from(six), 128),
    };
    if let Some(prefix) = prefix {
        let bits = prefix.parse::<u32>().ok().filter(|bits| bits.to_string() == prefix && (1..width).contains(bits))?;
        if value & ((1_u128 << (width - bits)) - 1) != 0 {
            return None;
        }
    }
    Some(if width == 128 { Family::Six } else { Family::Four })
}

/// The tuple's family: `Any` for a rule from and to anywhere, which ufw keeps once per family; `None` for two families.
fn family(tuple: &Tuple) -> Option<Family> {
    match (address(&tuple.source)?, address(&tuple.destination)?) {
        (Family::Any, other) | (other, Family::Any) => Some(other),
        (a, b) => (a == b).then_some(a),
    }
}

/// Whether the tuple is one ufw keeps, in the shape `ufw` itself takes.
fn valid(tuple: &Tuple) -> bool {
    let (inbound, outbound) = (tuple.interface_in.is_some(), tuple.interface_out.is_some());
    let direction = match (tuple.route, inbound, outbound) {
        (_, false, true) => "out",
        (false, false, false) => tuple.direction.as_str(),
        (false, true, true) => return false,
        _ => "in",
    };
    matches!(tuple.action.as_str(), "allow" | "deny" | "reject" | "limit")
        && tuple.direction == direction
        && matches!(direction, "in" | "out")
        && tuple.log.as_deref().map_or(true, |log| matches!(log, "log" | "log-all"))
        && tuple.interface_in.as_deref().map_or(true, interface_shape)
        && tuple.interface_out.as_deref().map_or(true, interface_shape)
        && tuple.source_port.as_deref().map_or(true, ports_shape)
        && (tuple.port == "any" || ports_shape(&tuple.port))
        && tuple.source_app.as_deref().map_or(true, app_shape)
        && tuple.destination_app.as_deref().map_or(true, app_shape)
        && matches!(tuple.protocol.as_str(), "any" | "tcp" | "udp" | "ah" | "esp" | "gre" | "ipv6" | "igmp")
        && exact_comment(&tuple.comment)
        && family(tuple).is_some()
}

/// The words ufw writes for the rule after `ufw`, without the comment: `UFWCommandRule.get_command`, and `route` before a
/// route rule.
fn spec(tuple: &Tuple) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let mut push = |word: &str| words.push(word.to_owned());
    if tuple.route {
        push("route");
    }
    push(&tuple.action);
    let to_port = tuple.port != "any" || tuple.destination_app.is_some();
    let short = tuple.source == "any"
        && tuple.destination == "any"
        && tuple.source_port.is_none()
        && tuple.source_app.is_none()
        && tuple.interface_in.is_none()
        && tuple.interface_out.is_none()
        && to_port;
    if short {
        if tuple.direction == "out" {
            push("out");
        }
        if let Some(log) = &tuple.log {
            push(log);
        }
        match &tuple.destination_app {
            Some(app) => push(app),
            None if tuple.protocol == "any" => push(&tuple.port),
            None => push(&format!("{}/{}", tuple.port, tuple.protocol)),
        }
        return words;
    }
    if let Some(interface) = &tuple.interface_in {
        push("in");
        push("on");
        push(interface);
    }
    if let Some(interface) = &tuple.interface_out {
        push("out");
        push("on");
        push(interface);
    } else if tuple.direction == "out" {
        push("out");
    }
    if let Some(log) = &tuple.log {
        push(log);
    }
    let sides = [
        ("from", &tuple.source, tuple.source_port.as_deref(), tuple.source_app.as_deref()),
        ("to", &tuple.destination, (tuple.port != "any").then_some(tuple.port.as_str()), tuple.destination_app.as_deref()),
    ];
    let mut located = false;
    for (word, location, port, app) in sides {
        if location != "any" || port.is_some() || app.is_some() {
            located = true;
            push(word);
            push(location);
            if let Some(app) = app {
                push("app");
                push(app);
            } else if let Some(port) = port {
                push("port");
                push(port);
            }
        }
    }
    if !located && tuple.interface_in.is_none() && tuple.interface_out.is_none() {
        push("to");
        push("any");
    }
    if tuple.protocol != "any" && tuple.source_app.is_none() && tuple.destination_app.is_none() {
        push("proto");
        push(&tuple.protocol);
    }
    words
}

/// Whether two rules have the same traffic, as ufw's `UFWRule.match` compares them: all but the action, the log and the
/// comment. An application rule's ports and protocol come from its profile, so its name stands for them.
fn same_traffic(a: &Tuple, b: &Tuple) -> bool {
    let apps = a.source_app.is_some() || a.destination_app.is_some() || b.source_app.is_some() || b.destination_app.is_some();
    a.route == b.route
        && a.direction == b.direction
        && a.interface_in == b.interface_in
        && a.interface_out == b.interface_out
        && a.source == b.source
        && a.destination == b.destination
        && a.source_app == b.source_app
        && a.destination_app == b.destination_app
        && (apps || (a.source_port == b.source_port && a.port == b.port && a.protocol == b.protocol))
}

fn same_rule(record: &Tuple, wanted: &Tuple) -> bool {
    same_traffic(record, wanted) && record.action == wanted.action && record.log == wanted.log && record.comment == wanted.comment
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

/// One `### tuple ###` line as ufw writes it (`_write_rules`); `None` for any other line or a record outside that form.
fn record(line: &str, family: IpFamily) -> Option<Record> {
    let body = line.strip_prefix("### tuple ### ")?;
    let (body, comment) = match body.split_once(" comment=") {
        Some((body, encoded)) => (body, hex(encoded.trim())?),
        None => (body, String::new()),
    };
    let fields: Vec<&str> = body.split(' ').collect();
    let (core, apps, ifaces) = match fields.as_slice() {
        [core @ .., ifaces] if core.len() == 6 => (core, None, *ifaces),
        [core @ .., dapp, sapp, ifaces] if core.len() == 6 => (core, Some((*dapp, *sapp)), *ifaces),
        _ => return None,
    };
    let [action, protocol, port, destination, source_port, source] = core else { return None };
    let (route, action) = action.strip_prefix("route:").map_or((false, *action), |action| (true, action));
    let (action, log) = action.split_once('_').map_or((action, None), |(action, log)| (action, Some(log.to_owned())));
    let (direction, interface_in, interface_out) = match ifaces.split_once('!') {
        Some((inbound, outbound)) => {
            ("in".to_owned(), Some(inbound.strip_prefix("in_")?.to_owned()), Some(outbound.strip_prefix("out_")?.to_owned()))
        }
        None => match ifaces.split_once('_') {
            Some(("in", interface)) => ("in".to_owned(), Some(interface.to_owned()), None),
            Some(("out", interface)) => ("out".to_owned(), None, Some(interface.to_owned())),
            None => (ifaces.to_owned(), None, None),
            Some(_) => return None,
        },
    };
    let anywhere = |location: &str| if matches!(location, "0.0.0.0/0" | "::/0") { "any".to_owned() } else { location.to_owned() };
    let app = |name: &str| (name != "-").then(|| name.replace("%20", " "));
    let tuple = Tuple {
        route,
        action: action.to_owned(),
        direction,
        log,
        interface_in,
        interface_out,
        source: anywhere(source),
        source_port: (*source_port != "any").then(|| (*source_port).to_owned()),
        source_app: apps.and_then(|(_, sapp)| app(sapp)),
        destination: anywhere(destination),
        port: (*port).to_owned(),
        destination_app: apps.and_then(|(dapp, _)| app(dapp)),
        protocol: (*protocol).to_owned(),
        comment,
    };
    Some(Record { six: family == IpFamily::Six, tuple })
}

/// Every record of both families, in ufw's order; a line that only looks like a record refuses.
fn records(ufw: &impl Ufw) -> Result<Vec<Record>, Failure> {
    let mut all = Vec::new();
    for family in [IpFamily::Four, IpFamily::Six] {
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
    let route = input.route.unwrap_or(false);
    let direction = input.direction.unwrap_or_else(|| {
        if input.interface_out.is_some() && input.interface_in.is_none() { "out" } else { "in" }.to_owned()
    });
    let tuple = Tuple {
        route,
        action: input.action,
        direction,
        log: input.log,
        interface_in: input.interface_in,
        interface_out: input.interface_out,
        source: input.source,
        source_port: input.source_port,
        source_app: input.source_app,
        destination: input.destination.unwrap_or_else(|| "any".to_owned()),
        port: input.port,
        destination_app: input.destination_app,
        protocol: input.protocol,
        comment: input.comment,
    };
    if !valid(&tuple) {
        return Err(BAD);
    }
    Ok((tuple, input.ensure == "absent"))
}

/// Converges a rule owned by its exact comment and returns how many ufw changes it made.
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
    // A rule from and to anywhere is one record per family, IPv6 only where ufw keeps IPv6.
    let families: Vec<bool> = match family(&tuple) {
        Some(Family::Six) => vec![true],
        Some(Family::Four) => vec![false],
        _ if ufw.ipv6()? => vec![false, true],
        _ => vec![false],
    };
    let held = |all: &[Record], six: bool| all.iter().any(|record| record.six == six && same_rule(&record.tuple, &tuple));
    let before = records(ufw)?;
    if before.iter().any(|record| same_traffic(&record.tuple, &tuple) && !same_rule(&record.tuple, &tuple)) {
        return Err(Failure::from("firewall.rule_foreign"));
    }
    let words = spec(&tuple);
    let change = if absent {
        [false, true].iter().any(|six| held(&before, *six)).then(|| {
            let (scope, rule) = words.split_first().filter(|(first, _)| *first == "route").map_or((None, words.as_slice()), |(first, rule)| (Some(first), rule));
            [vec!["--force".to_owned()], scope.cloned().into_iter().collect(), vec!["delete".to_owned()], rule.to_vec()].concat()
        })
    } else {
        // ufw adds each missing family's record and skips one it holds.
        families.iter().any(|six| !held(&before, *six)).then(|| [words.clone(), vec!["comment".to_owned(), tuple.comment.clone()]].concat())
    };
    let Some(args) = change else { return Ok(0) };
    ufw.apply(&args)?;
    let after = records(ufw)?;
    if absent && [false, true].iter().any(|six| held(&after, *six)) {
        return Err(Failure::from("firewall.remove_verify_failed"));
    }
    if !absent && families.iter().any(|six| !held(&after, *six)) {
        return Err(Failure::from("firewall.verify_failed"));
    }
    Ok(1)
}

/// `ufw.rule.list`: the rules whose comment starts with `comment_prefix`, as tuples, one per rule for both families. It
/// changes nothing, and it reads an inactive firewall too.
///
/// # Errors
///
/// `firewall.input_invalid` unless the prefix is `orbit:` and a name's characters; `firewall.read_failed`;
/// `firewall.rule_unaddressable` when a matching record is not one `ufw.ensure_rule` addresses; `firewall.output_too_large`
/// past [`MAX_RULES`].
pub fn list(ufw: &impl Ufw, input: &serde_json::Value) -> Result<Listed, Failure> {
    let prefix = serde_json::from_value::<ListInput>(input.clone())
        .ok()
        .filter(|input| input.comment_prefix.strip_prefix("orbit:").is_some_and(name_shape))
        .ok_or(Failure::from(BAD))?
        .comment_prefix;
    let mut rules: Vec<Tuple> = Vec::new();
    for Record { tuple, .. } in records(ufw)? {
        if !tuple.comment.starts_with(&prefix) {
            continue;
        }
        // An application rule's ports and protocol come from its profile: its name addresses it.
        let tuple = if tuple.source_app.is_some() || tuple.destination_app.is_some() {
            Tuple { source_port: None, port: "any".to_owned(), protocol: "any".to_owned(), ..tuple }
        } else {
            tuple
        };
        if !valid(&tuple) {
            return Err(Failure::from("firewall.rule_unaddressable"));
        }
        if !rules.contains(&tuple) {
            rules.push(tuple);
        }
        if rules.len() > MAX_RULES {
            return Err(Failure::from("firewall.output_too_large"));
        }
    }
    Ok(Listed { rules })
}
