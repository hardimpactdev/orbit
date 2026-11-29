//! Rules owned by their exact comment (ADR 0271): `ufw.ensure_rule` with a comment `orbit:<name>`, and `ufw.rule.list`.
//!
//! Such a rule is addressed by its full tuple: `route`, `interface_in`, `interface_out`, `source`, `destination`, `port` and
//! `protocol`. Its lines are read from `ufw show added`, which ufw answers on an inactive firewall too, and matched by the
//! specification ufw itself writes there (`UFWCommandRule.get_command`), so the words that add a line also delete it. A line
//! belongs to the rule only when it carries the rule's comment: a line with the same specification and another comment, or
//! none, is refused before any change. A new line is appended, as `ufw` and `ufw route` place it.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use super::plan::{port_shape, Input, Refusal};
use super::{Failure, Ufw};

/// The most rules `ufw.rule.list` answers; more refuse `firewall.output_too_large`.
pub const MAX_RULES: usize = 256;

const BAD: Refusal = "firewall.input_invalid";

/// One rule in the form `ufw.ensure_rule` takes it, without `ensure`: what `ufw.rule.list` answers for each line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Tuple {
    /// A `ufw route` rule.
    pub route: bool,
    /// `allow` or `deny`.
    pub action: String,
    /// `in on <interface>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interface_in: Option<String>,
    /// `out on <interface>`, on a route rule only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interface_out: Option<String>,
    /// `any`, an address or a network, as ufw writes it.
    pub source: String,
    /// `any`, an address or a network, as ufw writes it.
    pub destination: String,
    /// One port or a range `first:last`.
    pub port: String,
    /// `tcp` or `udp`; `any` in an input means one line for each.
    pub protocol: String,
    /// The exact comment, `orbit:<name>`.
    pub comment: String,
}

/// `ufw.rule.list`'s answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Listed {
    /// The added rules whose comment starts with the prefix, in ufw's order.
    pub rules: Vec<Tuple>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    comment_prefix: String,
}

/// One line of `ufw show added`: the words after `ufw`, and its comment.
struct Added {
    spec: String,
    comment: Option<String>,
}

/// Whether `text` is an exact comment: `orbit:` and up to 58 letters, digits, `.`, `_`, `:` or `-`.
pub fn exact_comment(text: &str) -> bool {
    text.strip_prefix("orbit:")
        .is_some_and(|name| !name.is_empty() && name_shape(name))
}

fn name_shape(text: &str) -> bool {
    text.len() <= 58
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

fn interface_shape(text: &str) -> bool {
    (1..=15).contains(&text.len())
        && text
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// `any`, or one address or network written as ufw writes it back: canonical, without host bits, and without a prefix that
/// spans the whole address or none of it. Answers its family.
fn address(text: &str) -> Option<Family> {
    if text == "any" {
        return Some(Family::Any);
    }
    let (host, prefix) = text
        .split_once('/')
        .map_or((text, None), |(host, prefix)| (host, Some(prefix)));
    let parsed = host
        .parse::<IpAddr>()
        .ok()
        .filter(|parsed| parsed.to_string() == host)?;
    let (value, width) = match parsed {
        IpAddr::V4(four) => (u128::from(u32::from(four)), 32),
        IpAddr::V6(six) => (u128::from(six), 128),
    };
    if let Some(prefix) = prefix {
        let bits = prefix
            .parse::<u32>()
            .ok()
            .filter(|bits| bits.to_string() == prefix && (1..width).contains(bits))?;
        if value & ((1_u128 << (width - bits)) - 1) != 0 {
            return None;
        }
    }
    Some(if width == 128 { Family::Six } else { Family::Four })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Any,
    Four,
    Six,
}

/// Whether the tuple is one this primitive addresses; its protocol may be `any`, which only an input means.
fn valid(tuple: &Tuple) -> bool {
    let families = (address(&tuple.source), address(&tuple.destination));
    matches!(tuple.action.as_str(), "allow" | "deny")
        && matches!(tuple.protocol.as_str(), "tcp" | "udp" | "any")
        && port_shape(&tuple.port)
        && exact_comment(&tuple.comment)
        && tuple.interface_in.as_deref().map_or(true, interface_shape)
        && tuple
            .interface_out
            .as_deref()
            .map_or(true, |out| tuple.route && interface_shape(out))
        && match families {
            (Some(Family::Any), Some(_)) | (Some(_), Some(Family::Any)) => true,
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
}

/// The words ufw writes for the tuple's line of one protocol in `ufw show added`, without `ufw` and the comment.
fn spec(tuple: &Tuple, protocol: &str) -> Vec<String> {
    let mut words: Vec<&str> = Vec::new();
    if tuple.route {
        words.push("route");
    }
    words.push(&tuple.action);
    let short = tuple.source == "any"
        && tuple.destination == "any"
        && tuple.interface_in.is_none()
        && tuple.interface_out.is_none();
    let joined = format!("{}/{protocol}", tuple.port);
    if short {
        words.push(&joined);
    } else {
        if let Some(interface) = &tuple.interface_in {
            words.extend(["in", "on", interface]);
        }
        if let Some(interface) = &tuple.interface_out {
            words.extend(["out", "on", interface]);
        }
        if tuple.source != "any" {
            words.extend(["from", &tuple.source]);
        }
        words.extend([
            "to",
            &tuple.destination,
            "port",
            &tuple.port,
            "proto",
            protocol,
        ]);
    }
    words.into_iter().map(str::to_owned).collect()
}

/// The tuple of one `ufw show added` specification, when this primitive would write it the same way.
fn parse(spec_text: &str, comment: &str) -> Option<Tuple> {
    let mut words = spec_text.split(' ').peekable();
    let route = words.next_if_eq(&"route").is_some();
    let action = words.next()?.to_owned();
    let mut tuple = Tuple {
        route,
        action,
        interface_in: None,
        interface_out: None,
        source: "any".to_owned(),
        destination: "any".to_owned(),
        port: String::new(),
        protocol: String::new(),
        comment: comment.to_owned(),
    };
    let rest: Vec<&str> = words.collect();
    let mut rest = rest.as_slice();
    if let [short] = rest {
        let (port, protocol) = short.split_once('/')?;
        (tuple.port, tuple.protocol) = (port.to_owned(), protocol.to_owned());
    } else {
        if let ["in", "on", interface, tail @ ..] = rest {
            (tuple.interface_in, rest) = (Some((*interface).to_owned()), tail);
        }
        if let ["out", "on", interface, tail @ ..] = rest {
            (tuple.interface_out, rest) = (Some((*interface).to_owned()), tail);
        }
        if let ["from", source, tail @ ..] = rest {
            (tuple.source, rest) = ((*source).to_owned(), tail);
        }
        let ["to", destination, "port", port, "proto", protocol] = rest else {
            return None;
        };
        (tuple.destination, tuple.port, tuple.protocol) = (
            (*destination).to_owned(),
            (*port).to_owned(),
            (*protocol).to_owned(),
        );
    }
    (tuple.protocol != "any" && valid(&tuple) && spec(&tuple, &tuple.protocol).join(" ") == spec_text).then_some(tuple)
}

fn added(stdout: &str) -> Vec<Added> {
    stdout
        .lines()
        .filter_map(|line| line.strip_prefix("ufw "))
        .map(|line| match line.split_once(" comment '") {
            Some((spec, comment)) => Added {
                spec: spec.to_owned(),
                comment: Some(comment.strip_suffix('\'').unwrap_or(comment).to_owned()),
            },
            None => Added {
                spec: line.to_owned(),
                comment: None,
            },
        })
        .collect()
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

/// Converges a rule owned by its exact comment and returns how many ufw changes it made.
///
/// # Errors
///
/// `firewall.input_invalid`, `firewall.backend_inactive` (present only), `firewall.read_failed`, `firewall.rule_foreign`
/// when a line with the rule's specification carries another comment or none, `firewall.apply_failed`,
/// `firewall.verify_failed` or `firewall.remove_verify_failed`.
pub fn ensure(ufw: &impl Ufw, input: Input) -> Result<u32, Failure> {
    let (tuple, absent) = owned(input)?;
    if !absent {
        super::plan::inventory(&ufw.status()?)?;
    }
    let protocols: &[&str] = if tuple.protocol == "any" {
        &["tcp", "udp"]
    } else {
        &[tuple.protocol.as_str()]
    };
    let specs: Vec<Vec<String>> = protocols
        .iter()
        .map(|protocol| spec(&tuple, protocol))
        .collect();
    let mine = |lines: &[Added], words: &[String]| {
        let text = words.join(" ");
        lines.iter().any(|line| {
            line.spec == text && line.comment.as_deref() == Some(tuple.comment.as_str())
        })
    };
    let before = added(&ufw.added()?);
    if specs.iter().any(|words| {
        let text = words.join(" ");
        before.iter().any(|line| {
            line.spec == text && line.comment.as_deref() != Some(tuple.comment.as_str())
        })
    }) {
        return Err(Failure::from("firewall.rule_foreign"));
    }
    let mut changes = 0_u32;
    for words in &specs {
        match (absent, mine(&before, words)) {
            (true, true) => {
                let (scope, rule) = words
                    .split_first()
                    .filter(|(first, _)| *first == "route")
                    .map_or((None, words.as_slice()), |(first, rule)| {
                        (Some(first), rule)
                    });
                let mut delete = vec!["--force".to_owned()];
                delete.extend(scope.cloned());
                delete.push("delete".to_owned());
                delete.extend(rule.iter().cloned());
                ufw.apply(&delete)?;
            }
            (false, false) => ufw.apply(
                &[
                    words.clone(),
                    vec!["comment".to_owned(), tuple.comment.clone()],
                ]
                .concat(),
            )?,
            _ => continue,
        }
        changes += 1;
    }
    let after = if changes == 0 {
        before
    } else {
        added(&ufw.added()?)
    };
    for words in &specs {
        match (absent, mine(&after, words)) {
            (true, true) => return Err(Failure::from("firewall.remove_verify_failed")),
            (false, false) => return Err(Failure::from("firewall.verify_failed")),
            _ => {}
        }
    }
    Ok(changes)
}

/// `ufw.rule.list`: the added rules whose comment starts with `comment_prefix`, as tuples. It changes nothing, and it reads an
/// inactive firewall too.
///
/// # Errors
///
/// `firewall.input_invalid` unless the prefix is `orbit:` and a name's characters; `firewall.read_failed`;
/// `firewall.rule_unaddressable` when a matching line is not one `ufw.ensure_rule` addresses; `firewall.output_too_large`
/// past [`MAX_RULES`].
pub fn list(ufw: &impl Ufw, input: &serde_json::Value) -> Result<Listed, Failure> {
    let prefix = serde_json::from_value::<ListInput>(input.clone())
        .ok()
        .filter(|input| {
            input
                .comment_prefix
                .strip_prefix("orbit:")
                .is_some_and(name_shape)
        })
        .ok_or(Failure::from(BAD))?
        .comment_prefix;
    let mut rules = Vec::new();
    for line in added(&ufw.added()?) {
        let Some(comment) = line.comment.filter(|comment| comment.starts_with(&prefix)) else {
            continue;
        };
        rules
            .push(parse(&line.spec, &comment).ok_or(Failure::from("firewall.rule_unaddressable"))?);
        if rules.len() > MAX_RULES {
            return Err(Failure::from("firewall.output_too_large"));
        }
    }
    Ok(Listed { rules })
}
