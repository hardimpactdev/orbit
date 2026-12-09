//! A peer's split DNS: only Orbit names go to the private DNS on the hub. Port of the old agent's
//! `apps/agent/src/commands/peer_dns.rs` (`post_up`, `usable`, `usable_uplink`, `has_uplink`) and of Orbit's
//! `fleet.peer_dns` flow (`docs/cli/fleet/peer-dns.mmd`, `workflow-operation-fleet-peer-dns.yaml`): the `PostUp` hook,
//! the `<interface>.dns-link` marker, `resolvectl` on the WireGuard link with `default-route no`, and the check that a
//! private name resolves through the link while a public one does not.

use std::{fs, io, net::IpAddr, os::unix::fs::PermissionsExt, sync::LazyLock};

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::host::{Host, remove};
use super::net::valid_domain;

/// Orbit's limit, so systemd's 1,024 routing domains keep headroom (`PeerDnsPolicy`).
pub const MAX_DOMAINS: usize = 512;

const WG_QUICK_PROFILE: &str = "wg-quick";
const WG_QUICK_LOCAL: &str = "local/wg-quick";
const APPARMOR_RULES: &str = r#"  dbus (send)
      bus=system
      path=/org/freedesktop/resolve1
      interface=org.freedesktop.resolve1.Manager
      member="{RevertLink,GetLink,SetLinkDefaultRoute}"
      peer=(name=org.freedesktop.resolve1, label=unconfined),

  dbus (send)
      bus=system
      path=/org/freedesktop/resolve1/link/*
      interface=org.freedesktop.DBus.Properties
      member="{Get,GetAll}"
      peer=(name=org.freedesktop.resolve1, label=unconfined),

  file r /etc/nsswitch.conf,
  file r /etc/passwd,
"#;

/// Extends the packaged profile so wg-quick can run the resolver hooks at boot.
pub(super) fn ensure_apparmor(host: &Host) -> io::Result<()> {
    let profile = host.apparmor.join(WG_QUICK_PROFILE);
    if !profile.try_exists()? {
        return Ok(());
    }

    // The profile is shared by every interface, whose WireGuard locks are separate.
    let directory = fs::File::open(&host.apparmor)?;
    rustix::fs::flock(&directory, rustix::fs::FlockOperation::LockExclusive)?;
    let local = host.apparmor.join(WG_QUICK_LOCAL);
    let (previous, mode) = match fs::read_to_string(&local) {
        Ok(contents) if contents.contains(APPARMOR_RULES.trim()) => return Ok(()),
        Ok(contents) => (Some(contents), fs::metadata(&local)?.permissions().mode()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (None, 0o644),
        Err(error) => return Err(error),
    };
    fs::create_dir_all(host.apparmor.join("local"))?;
    let mut contents = previous.clone().unwrap_or_default();
    if !contents.is_empty() && !contents.ends_with('\n') {
        contents.push('\n');
    }
    contents.push_str("\n  # Orbit WireGuard split DNS\n");
    contents.push_str(APPARMOR_RULES);
    host.publish(&local, contents.as_bytes(), mode)?;

    if host.succeeds("apparmor_parser", &["-r", &profile.to_string_lossy()]) {
        return Ok(());
    }
    // Restore the file so the next converge retries the reload.
    match previous {
        Some(contents) => host.publish(&local, contents.as_bytes(), mode).map(|_| ()),
        None => remove(&local),
    }
    .map_err(|error| {
        io::Error::other(format!(
            "reload failed and could not restore local policy: {error}"
        ))
    })?;
    Err(io::Error::other(
        "could not reload wg-quick AppArmor profile",
    ))
}

/// A missing local policy is drift, even while the running tunnel and resolver agree.
pub(super) fn apparmor_matches(host: &Host) -> bool {
    match host.apparmor.join(WG_QUICK_PROFILE).try_exists() {
        Ok(false) => true,
        Ok(true) => fs::read_to_string(host.apparmor.join(WG_QUICK_LOCAL))
            .is_ok_and(|contents| contents.contains(APPARMOR_RULES.trim())),
        Err(_) => false,
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Policy {
    /// The private DNS server: the hub's WireGuard address.
    pub server: IpAddr,
    /// The routing domains without `~`, such as `orbit` and `test`.
    pub domains: Vec<String>,
    /// Names that prove the policy, as Orbit's flow checks them. Optional, since a check needs a public resolver.
    #[serde(default)]
    pub check: Option<Check>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Check {
    /// Must resolve through the WireGuard link, such as `gateway.orbit`.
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

/// wg-quick runs hooks in a shell. The route marker is escaped so a domain that names an account never expands to its
/// home. Orbit's hook sets the server and domains, then skips the default-route write if the link already reports `no`.
pub fn post_up(policy: &Policy) -> String {
    let routed: Vec<String> = policy
        .sorted_domains()
        .iter()
        .map(|domain| format!("\\~{domain}"))
        .collect();
    format!(
        "PostUp = resolvectl dns %i {}; resolvectl domain %i {}; case \"$(resolvectl default-route %i 2>/dev/null)\" in *:no|*\" no\") ;; *) resolvectl default-route %i no ;; esac",
        policy.server,
        routed.join(" ")
    )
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

pub fn has_uplink(host: &Host, private: &str) -> bool {
    host.read_bounded(5, 2, "resolvectl", &["dns"])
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
    let out = host.read_bounded(20, 5, "resolvectl", &["query", "--cache=no", name])?;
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
