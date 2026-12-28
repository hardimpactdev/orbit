//! A node's split DNS, the hub's own included: only Orbit names go to the private DNS. Port of the old agent's
//! `apps/agent/src/commands/peer_dns.rs` (`usable`, `usable_uplink`, `has_uplink`) and of Orbit's `fleet.peer_dns`
//! flow: the `<interface>.dns-link` marker, `resolvectl` on the WireGuard link with `default-route no`, and the check
//! that a private name resolves through the link while a public one does not. The agent runs `resolvectl` itself, at
//! converge and from the marker at boot (`wireguard-up`); no wg-quick hook runs it.

use std::{net::IpAddr, sync::LazyLock, time::Duration};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::host::Host;
use super::net::valid_domain;

/// Orbit's limit, so systemd's 1,024 routing domains keep headroom (`PeerDnsPolicy`).
pub const MAX_DOMAINS: usize = 512;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Policy {
    /// The private DNS server: the `dns` node's address. On that node itself, its own address.
    pub server: IpAddr,
    /// The routing domains without `~`, such as `orbit` and `test`.
    pub domains: Vec<String>,
    /// Names that prove the policy, as Orbit's flow checks them. Optional, since a check needs a public resolver.
    #[serde(default)]
    pub check: Option<Check>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Check {
    /// Must resolve through the WireGuard link, such as `hub.orbit`.
    pub private: String,
    /// Must resolve, and not through the WireGuard link, such as `example.com`.
    pub public: String,
}

impl Policy {
    pub fn validate(&self) -> Result<(), String> {
        let invalid = |what: &str| Err(format!("wireguard.input_invalid: dns.{what}"));
        if self.domains.is_empty() || self.domains.len() > MAX_DOMAINS {
            return invalid("domains must hold 1 to 512 names");
        }
        if !self.domains.iter().all(|d| valid_domain(d)) {
            return invalid("domains");
        }
        if let Some(check) = &self.check
            && !(valid_domain(&check.private) && valid_domain(&check.public))
        {
            return invalid("check");
        }
        Ok(())
    }

    /// The domains sorted and without repeats, as `PeerDnsPolicy` renders them.
    pub fn sorted_domains(&self) -> Vec<String> {
        let mut domains = self.domains.clone();
        domains.sort();
        domains.dedup();
        domains
    }
}

/// The marker file: the link, the server, then one domain per line.
pub fn marker(interface: &str, policy: &Policy) -> String {
    let mut out = format!("{interface}\n{}\n", policy.server);
    for domain in policy.sorted_domains() {
        out.push_str(&domain);
        out.push('\n');
    }
    out
}

/// The policy a marker holds, for the boot unit: `None` unless it names `interface` and holds a server and valid
/// domains.
pub fn parse_marker(interface: &str, text: &str) -> Option<Policy> {
    let mut lines = text.lines();
    if lines.next()? != interface {
        return None;
    }
    let server = lines.next()?.parse().ok()?;
    let policy = Policy {
        server,
        domains: lines.map(String::from).collect(),
        check: None,
    };
    policy.validate().ok()?;
    Some(policy)
}

/// Puts `policy` in effect on the live link and in the marker the boot unit applies, then runs its check.
pub fn converge(host: &Host, policy: &Policy) -> Result<Value, String> {
    let changed = !live_matches(host, policy);
    if changed && !apply(host, policy) {
        return Err("wireguard.peer_dns_apply_failed".into());
    }
    let marker = marker(&host.interface, policy);
    let marker_changed = host
        .publish_private(&host.dns_link(), marker.as_bytes())
        .map_err(|_| "wireguard.peer_dns_apply_failed")?;
    if let Some(names) = &policy.check {
        check(host, names)?;
    }
    Ok(json!({
        "server": policy.server,
        "domains": policy.sorted_domains(),
        "changed": changed || marker_changed,
        "checked": policy.check.is_some(),
    }))
}

/// Refuses a policy on a node without a resolver off the tunnel: every public name would fail with the private DNS.
pub fn require_uplink(host: &Host, policy: &Policy) -> Result<(), String> {
    if has_uplink(host, &policy.server.to_string()) {
        Ok(())
    } else {
        Err("wireguard.peer_dns_uplink_missing".into())
    }
}

/// Drops the link's DNS settings.
pub fn revert(host: &Host) -> bool {
    host.succeeds("resolvectl", &["revert", &host.interface])
}

static SERVER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Fa-f0-9:.]+$").expect("literal pattern"));

/// Whether one `resolvectl dns` server can answer public names: not the private server, a loopback, or an unspecified
/// address.
fn usable(server: &str, private: &str) -> bool {
    let server = server.split(['%', '#']).next().unwrap_or("");
    if server == private || server == "::1" || server == "::" || server == "0.0.0.0" {
        return false;
    }
    let octets: Vec<&str> = server.split('.').collect();
    if octets.len() == 4
        && octets
            .iter()
            .all(|octet| !octet.is_empty() && octet.bytes().all(|byte| byte.is_ascii_digit()))
    {
        let values: Vec<u64> = octets
            .iter()
            .map(|octet| octet.parse().unwrap_or(u64::MAX))
            .collect();
        return values.iter().all(|value| *value <= 255) && values[0] != 127;
    }
    server.contains(':') && SERVER.is_match(server)
}

/// Whether `resolvectl dns`, which also lists the global `resolved.conf` servers, names a usable server on a link
/// other than the WireGuard one.
pub fn usable_uplink(listing: &str, interface: &str, private: &str) -> bool {
    static SCOPE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(Global|Link [0-9]+ \([^)]+\)): ?").expect("literal pattern")
    });
    let own = format!("({interface}):");
    listing.split('\n').any(|line| {
        if !SCOPE.is_match(line) || (line.starts_with("Link ") && line.contains(&own)) {
            return false;
        }
        let servers = line.split_once(':').map_or("", |(_, rest)| rest);
        servers
            .split_whitespace()
            .any(|server| usable(server, private))
    })
}

fn has_uplink(host: &Host, private: &str) -> bool {
    host.read_bounded(Duration::from_secs(5), "resolvectl", &["dns"])
        .is_some_and(|listing| usable_uplink(&listing, &host.interface, private))
}

/// A `resolvectl <setting> <link>` value: the text after its first colon.
fn setting_value(output: &str) -> String {
    output
        .split_once(':')
        .map_or(output, |(_, value)| value)
        .trim()
        .to_string()
}

/// Whether the live link already holds the policy (the flow's `notIf` guard).
pub fn live_matches(host: &Host, policy: &Policy) -> bool {
    let read = |setting: &str| {
        host.read("resolvectl", &[setting, &host.interface])
            .map(|out| setting_value(&out))
    };
    let mut domains: Vec<String> = read("domain")
        .unwrap_or_default()
        .split_whitespace()
        .map(String::from)
        .collect();
    domains.sort();
    let wanted: Vec<String> = policy
        .sorted_domains()
        .iter()
        .map(|d| format!("~{d}"))
        .collect();
    read("dns").as_deref() == Some(policy.server.to_string().as_str())
        && domains == wanted
        && read("default-route").as_deref() == Some("no")
}

/// Sets the server, the routing domains and ensures `default-route no` on the link.
pub fn apply(host: &Host, policy: &Policy) -> bool {
    let server = policy.server.to_string();
    let routed: Vec<String> = policy
        .sorted_domains()
        .iter()
        .map(|d| format!("~{d}"))
        .collect();
    let mut domain = vec!["domain", host.interface.as_str()];
    domain.extend(routed.iter().map(String::as_str));
    if !(host.succeeds("resolvectl", &["dns", &host.interface, &server])
        && host.succeeds("resolvectl", &domain))
    {
        return false;
    }
    if host
        .read("resolvectl", &["default-route", &host.interface])
        .is_some_and(|out| setting_value(&out) == "no")
    {
        return true;
    }
    host.succeeds("resolvectl", &["default-route", &host.interface, "no"])
}

/// The link `resolvectl query` names for an answer (`-- link: <name>`), or `None` when the name does not resolve.
pub fn query_link(host: &Host, name: &str) -> Option<String> {
    let out = host.read_bounded(
        Duration::from_secs(20),
        "resolvectl",
        &["query", "--cache=no", name],
    )?;
    Some(parse_query_link(&out).unwrap_or_default())
}

pub(super) fn parse_query_link(output: &str) -> Option<String> {
    output
        .lines()
        .find_map(|line| line.split_once("-- link: "))
        .map(|(_, link)| link.trim().to_string())
}

/// Orbit's check after a policy change: the private name resolves through the link, the public one resolves elsewhere.
pub fn check(host: &Host, check: &Check) -> Result<(), String> {
    match query_link(host, &check.private) {
        None => return Err(format!("dns.private_unresolved: {}", check.private)),
        Some(link) if link != host.interface => {
            return Err(format!("dns.private_not_on_link: {}", check.private));
        }
        Some(_) => {}
    }
    match query_link(host, &check.public) {
        None => Err(format!("dns.public_unresolved: {}", check.public)),
        Some(link) if link == host.interface => {
            Err(format!("dns.public_on_link: {}", check.public))
        }
        Some(_) => Ok(()),
    }
}
