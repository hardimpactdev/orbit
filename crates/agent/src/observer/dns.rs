//! Read-only Linux public DNS upstream observation for Node state, Doctor, and UpCloud
//! UDP-return validation. Excludes loopback stubs, LAN/private addresses, and tunnel or
//! split-DNS-only links.
//!
//! Also the Node's continuous DNS resolution probes ([`Probes`]): every [`PROBE_INTERVAL`] one A query for
//! [`PRIVATE_NAME`] to the private resolver and one for a fixed public name to the host resolver, each bounded by
//! [`PROBE_TIMEOUT`]. A Node with a private resolver also asks its host resolver for [`PRIVATE_NAME`], as every process
//! on it does: the private DNS can answer while the host never asks it ([`PRIVATE_UNRESOLVED`]). The probes only read
//! files and send queries; they never change `/etc/resolv.conf`, systemd-resolved or the Node's split DNS.

use std::{
    collections::BTreeSet,
    fs,
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use chrono::{SecondsFormat, Utc};
use orbit_proto::state::{
    DnsObservation, DnsProbeObservation, DnsProbeOutcome, DnsResolutionObservation,
    DnsResolverSource, NodeState, ObservedUdpEndpoint, is_public_ip,
};

use crate::executor::node_setup::{CommandOutput, Files, Host, Invocation, SystemHost};

const CMD_TIMEOUT_SECS: u64 = 5;
const DEFAULT_DNS_PORT: u16 = 53;
const RESOLV_CONF_PATH: &str = "/etc/resolv.conf";
const MAX_RESOLV_CONF_BYTES: u64 = 64 * 1024;
const RESOLVED_SERVICE: &str = "systemd-resolved.service";

/// Observes active Linux public DNS upstreams on the live host (read-only).
pub(super) fn observe(wireguard_interface: Option<&str>) -> DnsObservation {
    let mut host = SystemHost;
    observe_with(&Files::system(), &mut host, wireguard_interface)
}

/// Observes active Linux public DNS upstreams through an injected filesystem and command host.
pub(super) fn observe_with(
    files: &Files,
    host: &mut impl Host,
    wireguard_interface: Option<&str>,
) -> DnsObservation {
    let mut obs = DnsObservation {
        observed_at: Some(Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)),
        ..DnsObservation::default()
    };

    if let Some((start, end)) = super::time::read_local_port_range(files) {
        obs.local_port_start = Some(start);
        obs.local_port_end = Some(end);
    }

    let resolved_state = is_resolved_active(host);
    if resolved_state == Some(true) {
        obs.resolver = Some("systemd-resolved".into());
        if let Some(out) = run_cmd(host, &["resolvectl", "status"])
            && let Some(upstreams) =
                collect_resolved_upstreams(files, &out.stdout, wireguard_interface)
        {
            obs.public_upstreams = Some(upstreams);
            return obs;
        }
        if resolv_conf_has_loopback_stub(files) {
            obs.problems.push("dns.stub_without_resolver".into());
        }
        return obs;
    }

    // systemd-resolved is inactive or systemctl is unavailable; inspect /etc/resolv.conf.
    let Some(resolv) = read_resolv_conf(files) else {
        return obs;
    };
    let parsed = parse_resolv_conf(&resolv);
    if parsed.has_loopback_stub {
        // When systemctl was unavailable, try `resolvectl status` once in case systemd-resolved is
        // running behind the loopback stub.
        if resolved_state.is_none()
            && let Some(out) = run_cmd(host, &["resolvectl", "status"])
            && let Some(upstreams) =
                collect_resolved_upstreams(files, &out.stdout, wireguard_interface)
        {
            obs.resolver = Some("systemd-resolved".into());
            obs.public_upstreams = Some(upstreams);
            return obs;
        }
        obs.resolver = Some("resolv.conf".into());
        obs.problems.push("dns.stub_without_resolver".into());
        return obs;
    }

    if parsed.saw_any_nameserver {
        obs.resolver = Some("resolv.conf".into());
        obs.public_upstreams = Some(parsed.public_upstreams);
    }
    obs
}

fn run_cmd(host: &mut impl Host, argv: &[&str]) -> Option<CommandOutput> {
    host.execute(&Invocation::new(argv, CMD_TIMEOUT_SECS))
        .ok()
        .filter(|o| o.code == 0)
}

fn is_resolved_active(host: &mut impl Host) -> Option<bool> {
    let out = run_cmd(
        host,
        &[
            "systemctl",
            "show",
            "--property=ActiveState",
            RESOLVED_SERVICE,
        ],
    )?;
    for line in out.stdout.lines() {
        if let Some(state) = line.strip_prefix("ActiveState=") {
            return Some(state.trim() == "active");
        }
    }
    None
}

fn read_resolv_conf(files: &Files) -> Option<String> {
    let path = files.path(RESOLV_CONF_PATH);
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_RESOLV_CONF_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn resolv_conf_has_loopback_stub(files: &Files) -> bool {
    read_resolv_conf(files).is_some_and(|text| parse_resolv_conf(&text).has_loopback_stub)
}

#[derive(Debug, Default)]
struct ResolvConf {
    saw_any_nameserver: bool,
    has_loopback_stub: bool,
    has_non_loopback_nameserver: bool,
    public_upstreams: Vec<ObservedUdpEndpoint>,
}

fn parse_resolv_conf(text: &str) -> ResolvConf {
    let mut out = ResolvConf::default();
    let mut public = BTreeSet::new();
    for raw in text.lines() {
        let line = raw.split(['#', ';']).next().unwrap_or_default().trim();
        let mut tokens = line.split_whitespace();
        if tokens.next() != Some("nameserver") {
            continue;
        }
        let Some(addr) = tokens.next() else {
            continue;
        };
        let Some((ip, port)) = parse_dns_server_token(addr) else {
            continue;
        };
        out.saw_any_nameserver = true;
        if ip.is_loopback() || ip.is_unspecified() {
            out.has_loopback_stub = true;
        } else {
            out.has_non_loopback_nameserver = true;
            if is_public_ip(ip) {
                public.insert(ObservedUdpEndpoint {
                    address: ip.to_string(),
                    port,
                });
            }
        }
    }
    out.public_upstreams = public.into_iter().collect();
    out
}

#[derive(Debug, Default)]
struct ResolvedSection {
    ifname: Option<String>,
    resolv_conf_mode: Option<String>,
    current_scopes: Vec<String>,
    protocols: Vec<String>,
    default_route: Option<bool>,
    dns_servers: Vec<String>,
    current_dns_server: Option<String>,
    fallback_dns_servers: Vec<String>,
    dns_domains: Vec<String>,
}

impl ResolvedSection {
    fn is_global(&self) -> bool {
        self.ifname.is_none()
    }

    fn has_catchall_domain(&self) -> bool {
        self.dns_domains.iter().any(|d| d == "~.")
    }

    fn is_split_dns_only(&self) -> bool {
        !self.dns_domains.is_empty()
            && self
                .dns_domains
                .iter()
                .all(|d| d.starts_with('~') && d != "~.")
    }

    fn explicit_default_route(&self) -> Option<bool> {
        if self.protocols.iter().any(|p| p == "+DefaultRoute") {
            Some(true)
        } else if self.protocols.iter().any(|p| p == "-DefaultRoute") {
            Some(false)
        } else {
            self.default_route
        }
    }

    /// Whether `systemd-resolved` routes general (non-split-only) DNS lookups to this section,
    /// independent of whether the interface is excluded from public egress observation.
    fn is_general_route(&self) -> bool {
        if self.is_global() {
            return true;
        }
        if !self.current_scopes.iter().any(|s| s == "DNS") {
            return false;
        }
        if self.has_catchall_domain() {
            return true;
        }
        match self.explicit_default_route() {
            Some(default_route) => default_route,
            None => !self.is_split_dns_only(),
        }
    }

    fn is_observable_general_route(&self, wireguard_interface: Option<&str>) -> bool {
        if let Some(name) = self.ifname.as_deref()
            && is_excluded_interface(name, wireguard_interface)
        {
            return false;
        }
        self.is_general_route()
    }

    /// Whether this section has explicit primary (non-fallback) DNS servers configured.
    /// On Global, `Current DNS Server:` alone can reflect an active fallback server when
    /// `DNS Servers:` is empty, so only `dns_servers` counts as primary on Global.
    fn has_configured_primary_dns(&self) -> bool {
        if self.is_global() {
            !self.dns_servers.is_empty()
        } else {
            !self.dns_servers.is_empty() || self.current_dns_server.is_some()
        }
    }
}

fn is_excluded_interface(name: &str, wireguard_interface: Option<&str>) -> bool {
    if wireguard_interface == Some(name) || name == "lo" {
        return true;
    }
    const PREFIXES: &[&str] = &[
        "wg",
        "tun",
        "tap",
        "tailscale",
        "utun",
        "docker",
        "br-",
        "incusbr",
        "lxdbr",
        "virbr",
        "veth",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

#[derive(Clone, Copy)]
enum ActiveField {
    DnsServers,
    FallbackDnsServers,
    DnsDomain,
    Other,
}

struct ParsedResolvectl {
    resolv_conf_mode: Option<String>,
    active_primary_upstreams: Vec<ObservedUdpEndpoint>,
    has_any_general_primary: bool,
    fallback_upstreams: Vec<ObservedUdpEndpoint>,
}

fn collect_resolved_upstreams(
    files: &Files,
    output: &str,
    wireguard_interface: Option<&str>,
) -> Option<Vec<ObservedUdpEndpoint>> {
    let parsed = parse_resolvectl_status(output, wireguard_interface)?;
    let mut endpoints: BTreeSet<ObservedUdpEndpoint> =
        parsed.active_primary_upstreams.into_iter().collect();

    let mut foreign_has_direct_nameserver = false;
    if parsed.resolv_conf_mode.as_deref() == Some("foreign") {
        let resolv_text = read_resolv_conf(files)?;
        let resolv = parse_resolv_conf(&resolv_text);
        foreign_has_direct_nameserver = resolv.has_non_loopback_nameserver;
        endpoints.extend(resolv.public_upstreams);
    }

    if !parsed.has_any_general_primary && !foreign_has_direct_nameserver {
        endpoints.extend(parsed.fallback_upstreams);
    }

    Some(endpoints.into_iter().collect())
}

fn parse_resolvectl_status(
    output: &str,
    wireguard_interface: Option<&str>,
) -> Option<ParsedResolvectl> {
    let mut sections: Vec<ResolvedSection> = Vec::new();
    let mut active_field = ActiveField::Other;

    for raw in output.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            active_field = ActiveField::Other;
            continue;
        }
        let indented = raw.starts_with([' ', '\t']);
        if !indented {
            if trimmed == "Global" {
                sections.push(ResolvedSection::default());
                active_field = ActiveField::Other;
                continue;
            }
            if let Some(ifname) = parse_link_header(trimmed) {
                sections.push(ResolvedSection {
                    ifname: Some(ifname.to_owned()),
                    ..ResolvedSection::default()
                });
                active_field = ActiveField::Other;
                continue;
            }
        }

        let Some(section) = sections.last_mut() else {
            continue;
        };

        if let Some(rest) = trimmed.strip_prefix("Current Scopes:") {
            section.current_scopes = split_words(rest);
            active_field = ActiveField::Other;
        } else if let Some(rest) = trimmed.strip_prefix("Protocols:") {
            section.protocols = split_words(rest);
            active_field = ActiveField::Other;
        } else if let Some(rest) = trimmed.strip_prefix("Default Route:") {
            section.default_route = match rest.trim() {
                "yes" => Some(true),
                "no" => Some(false),
                _ => None,
            };
            active_field = ActiveField::Other;
        } else if let Some(rest) = trimmed.strip_prefix("resolv.conf mode:") {
            let val = rest.trim();
            if !val.is_empty() {
                section.resolv_conf_mode = Some(val.to_owned());
            }
            active_field = ActiveField::Other;
        } else if let Some(rest) = trimmed.strip_prefix("Current DNS Server:") {
            let val = rest.trim();
            if !val.is_empty() && val != "none" {
                section.current_dns_server = Some(val.to_owned());
            }
            active_field = ActiveField::Other;
        } else if let Some(rest) = trimmed.strip_prefix("DNS Servers:") {
            section.dns_servers.extend(split_words(rest));
            active_field = ActiveField::DnsServers;
        } else if let Some(rest) = trimmed.strip_prefix("Fallback DNS Servers:") {
            section.fallback_dns_servers.extend(split_words(rest));
            active_field = ActiveField::FallbackDnsServers;
        } else if let Some(rest) = trimmed.strip_prefix("DNS Domain:") {
            section.dns_domains.extend(split_words(rest));
            active_field = ActiveField::DnsDomain;
        } else if is_field_label_line(trimmed) {
            // Another labeled key-value line (e.g. `LLMNR setting: no`, `MulticastDNS setting: no`).
            active_field = ActiveField::Other;
        } else if indented {
            // Wrapped continuation line for a multi-line server or domain list.
            match active_field {
                ActiveField::DnsServers => section.dns_servers.extend(split_words(trimmed)),
                ActiveField::FallbackDnsServers => {
                    section.fallback_dns_servers.extend(split_words(trimmed));
                }
                ActiveField::DnsDomain => section.dns_domains.extend(split_words(trimmed)),
                ActiveField::Other => {}
            }
        } else {
            active_field = ActiveField::Other;
        }
    }

    if sections.is_empty() {
        return None;
    }

    let resolv_conf_mode = sections
        .iter()
        .find(|s| s.is_global())
        .and_then(|s| s.resolv_conf_mode.clone());

    let has_any_general_primary = sections
        .iter()
        .any(|s| s.is_general_route() && s.has_configured_primary_dns());

    let mut active_tokens: Vec<&str> = Vec::new();
    let mut fallback_tokens: Vec<&str> = Vec::new();

    for section in &sections {
        if section.is_global() {
            fallback_tokens.extend(section.fallback_dns_servers.iter().map(String::as_str));
            if section.dns_servers.is_empty()
                && let Some(current) = section.current_dns_server.as_deref()
            {
                fallback_tokens.push(current);
            }
        }
        if section.is_observable_general_route(wireguard_interface)
            && section.has_configured_primary_dns()
        {
            active_tokens.extend(section.dns_servers.iter().map(String::as_str));
            if let Some(current) = section.current_dns_server.as_deref() {
                active_tokens.push(current);
            }
        }
    }

    Some(ParsedResolvectl {
        resolv_conf_mode,
        active_primary_upstreams: public_endpoints_from_tokens(&active_tokens),
        has_any_general_primary,
        fallback_upstreams: public_endpoints_from_tokens(&fallback_tokens),
    })
}

fn public_endpoints_from_tokens(tokens: &[&str]) -> Vec<ObservedUdpEndpoint> {
    let mut endpoints = BTreeSet::new();
    for token in tokens {
        if let Some((ip, port)) = parse_dns_server_token(token)
            && is_public_ip(ip)
        {
            endpoints.insert(ObservedUdpEndpoint {
                address: ip.to_string(),
                port,
            });
        }
    }
    endpoints.into_iter().collect()
}

fn is_field_label_line(trimmed: &str) -> bool {
    trimmed.split_once(':').is_some_and(|(label, rest)| {
        !label.is_empty() && (rest.is_empty() || rest.starts_with(' '))
    })
}

fn parse_link_header(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("Link ")?;
    let (index, after_index) = rest.split_once(" (")?;
    if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ifname = after_index.strip_suffix(')')?;
    (!ifname.is_empty()).then_some(ifname)
}

fn split_words(s: &str) -> Vec<String> {
    s.split_whitespace()
        .filter(|w| !w.is_empty() && *w != "none")
        .map(ToOwned::to_owned)
        .collect()
}

/// Parses systemd-resolved / resolv.conf server syntax:
/// `1.1.1.1`, `1.1.1.1:5353`, `1.1.1.1#cloudflare-dns.com`, `2a04:3540:53::1`,
/// `[2a04:3540:53::1]:5353#host`, `fe80::1%eth0`.
fn parse_dns_server_token(token: &str) -> Option<(IpAddr, u16)> {
    let without_sni = token.split('#').next()?.trim();
    if without_sni.is_empty() {
        return None;
    }
    if let Some(bracketed) = without_sni.strip_prefix('[') {
        let (addr_part, rest) = bracketed.split_once(']')?;
        let ip_str = addr_part.split('%').next()?;
        let ip: IpAddr = ip_str.parse().ok()?;
        let port = if let Some(port_str) = rest.strip_prefix(':') {
            let p: u16 = port_str.parse().ok()?;
            (p > 0).then_some(p)?
        } else if rest.is_empty() {
            DEFAULT_DNS_PORT
        } else {
            return None;
        };
        return Some((ip, port));
    }
    let without_zone = without_sni.split('%').next()?;
    if let Ok(ip) = without_zone.parse::<IpAddr>() {
        return Some((ip, DEFAULT_DNS_PORT));
    }
    if let Ok(sock) = without_zone.parse::<SocketAddr>() {
        return (sock.port() > 0).then_some((sock.ip(), sock.port()));
    }
    None
}

/// How often the resolution probes run.
pub(super) const PROBE_INTERVAL: Duration = Duration::from_secs(30);
/// How long one probe query waits for its answer.
pub(super) const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// The private name every Node must resolve through its private resolver.
pub(super) const PRIVATE_NAME: &str = "hub.orbit";
/// The fixed public name the host resolver must resolve.
pub(super) const PUBLIC_NAME: &str = "example.com";
/// The problem of a Node whose host resolver gets no address for [`PRIVATE_NAME`].
const PRIVATE_UNRESOLVED: &str = "dns.private_unresolved";
const WIREGUARD_DIR: &str = "/etc/wireguard";
const MAX_SMALL_FILE_BYTES: u64 = 64 * 1024;

/// Where the probes look for their resolvers and what they ask. Tests inject other files, names and timeouts.
#[derive(Debug, Clone)]
pub(super) struct ProbeTargets {
    /// The filesystem the resolvers are read from (`/etc/wireguard`, `/etc/resolv.conf`).
    pub files: Files,
    /// The agent's state folder, holding the hub's saved private DNS zone (`vpn/dns.json`).
    pub state: PathBuf,
    /// The WireGuard interface whose split DNS link names the private resolver.
    pub interface: String,
    pub private_name: String,
    pub public_name: String,
    pub timeout: Duration,
}

impl ProbeTargets {
    /// The live host's targets for the agent with state folder `state` and WireGuard interface `interface`.
    pub(super) fn system(state: &str, interface: &str) -> Self {
        Self {
            files: Files::system(),
            state: PathBuf::from(state),
            interface: interface.to_owned(),
            private_name: PRIVATE_NAME.to_owned(),
            public_name: PUBLIC_NAME.to_owned(),
            timeout: PROBE_TIMEOUT,
        }
    }
}

/// What one run of the probes found.
#[derive(Debug, Clone)]
pub(super) struct Probed {
    resolution: DnsResolutionObservation,
    /// What the host resolver got for the private name; `None` when it was not asked.
    host_private: Option<DnsProbeOutcome>,
}

impl Probed {
    fn problem(&self) -> Option<&'static str> {
        self.host_private
            .is_some_and(|outcome| outcome != DnsProbeOutcome::Resolved)
            .then_some(PRIVATE_UNRESOLVED)
    }

    /// Adds the probes to a state report: the resolution, and its problem beside the other DNS problems.
    pub(super) fn report(self, state: &mut NodeState) {
        if let (Some(problem), Some(dns)) = (self.problem(), &mut state.dns) {
            dns.problems.push(problem.into());
        }
        state.dns_resolution = Some(self.resolution);
    }
}

/// Runs the probes on [`PROBE_INTERVAL`] and keeps the latest observation.
pub(super) struct Probes {
    targets: ProbeTargets,
    interval: Duration,
    last: Option<(Instant, Probed)>,
}

impl Probes {
    pub(super) fn new(targets: ProbeTargets) -> Self {
        Self {
            targets,
            interval: PROBE_INTERVAL,
            last: None,
        }
    }

    /// Whether a probe is due at `now`: none ran yet, or [`PROBE_INTERVAL`] passed since the last.
    pub(super) fn due(&self, now: Instant) -> bool {
        self.last
            .as_ref()
            .is_none_or(|(at, _)| now.duration_since(*at) >= self.interval)
    }

    /// The targets a due probe asks.
    pub(super) fn targets(&self) -> &ProbeTargets {
        &self.targets
    }

    /// Records the probe started at `at`; whether its facts differ from the previous probe's.
    pub(super) fn record(&mut self, at: Instant, observed: Probed) -> bool {
        let changed = self.last.as_ref().is_none_or(|(_, previous)| {
            previous.problem() != observed.problem()
                || serde_json::to_value(previous.resolution.facts()).ok()
                    != serde_json::to_value(observed.resolution.facts()).ok()
        });
        self.last = Some((at, observed));
        changed
    }

    /// The latest observation, or `None` before the first probe.
    pub(super) fn latest(&self) -> Option<Probed> {
        self.last.as_ref().map(|(_, observed)| observed.clone())
    }
}

/// Asks the private name of the private resolver and the public name of the host resolver, each once. A Node with a
/// private resolver asks its host resolver for the private name too; one without has no private names to resolve.
pub(super) fn probe(targets: &ProbeTargets) -> Probed {
    let private = private_resolver(targets);
    let host = host_resolver(&targets.files);
    let host_private = private
        .and(host)
        .and_then(|_| probe_one(host, &targets.private_name, targets.timeout).outcome);
    Probed {
        resolution: DnsResolutionObservation {
            private: Some(probe_one(private, &targets.private_name, targets.timeout)),
            public: Some(probe_one(host, &targets.public_name, targets.timeout)),
        },
        host_private,
    }
}

fn probe_one(
    resolver: Option<(DnsResolverSource, SocketAddr)>,
    name: &str,
    timeout: Duration,
) -> DnsProbeObservation {
    let observed_at = Some(Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true));
    let Some((source, address)) = resolver else {
        return DnsProbeObservation {
            name: Some(name.to_owned()),
            observed_at,
            ..DnsProbeObservation::default()
        };
    };
    let (outcome, addresses) = match query_a(address, name, timeout) {
        Ok(addresses) if addresses.is_empty() => (DnsProbeOutcome::NoAnswer, None),
        Ok(addresses) => (DnsProbeOutcome::Resolved, Some(addresses)),
        Err(outcome) => (outcome, None),
    };
    DnsProbeObservation {
        source: Some(source),
        resolver: Some(address.to_string()),
        name: Some(name.to_owned()),
        outcome: Some(outcome),
        addresses,
        observed_at,
    }
}

fn read_small(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SMALL_FILE_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

/// The private resolver: the server of the peer's split DNS link marker, else the listen address of the private DNS
/// server this Node runs itself. `None` when the Node has neither.
fn private_resolver(targets: &ProbeTargets) -> Option<(DnsResolverSource, SocketAddr)> {
    let marker = targets
        .files
        .path(&format!("{WIREGUARD_DIR}/{}.dns-link", targets.interface));
    if let Some(text) = read_small(&marker) {
        let mut lines = text.lines();
        if lines.next() == Some(targets.interface.as_str())
            && let Some(server) = lines.next().and_then(|l| l.trim().parse::<IpAddr>().ok())
        {
            return Some((
                DnsResolverSource::PeerLink,
                SocketAddr::new(server, DEFAULT_DNS_PORT),
            ));
        }
    }
    let saved = read_small(&targets.state.join("vpn").join("dns.json"))?;
    let published: orbit_vpn_zone::Published = serde_json::from_str(&saved).ok()?;
    Some((
        DnsResolverSource::HubListener,
        SocketAddr::new(published.listen, DEFAULT_DNS_PORT),
    ))
}

/// The host resolver applications use: the first usable nameserver in `/etc/resolv.conf`, stubs included.
fn host_resolver(files: &Files) -> Option<(DnsResolverSource, SocketAddr)> {
    let text = read_resolv_conf(files)?;
    text.lines()
        .filter_map(|raw| {
            let line = raw.split(['#', ';']).next().unwrap_or_default().trim();
            let mut tokens = line.split_whitespace();
            (tokens.next() == Some("nameserver"))
                .then(|| tokens.next())
                .flatten()
        })
        .filter_map(parse_dns_server_token)
        .find(|(ip, _)| !ip.is_unspecified())
        .map(|(ip, port)| (DnsResolverSource::HostResolver, SocketAddr::new(ip, port)))
}

/// A query id that differs between queries without a random source.
fn query_id() -> u16 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    #[allow(clippy::cast_possible_truncation)]
    let id = (nanos ^ (nanos >> 16) ^ std::process::id()) as u16;
    id
}

/// The wire form of a recursive A query for `name`, or `None` when `name` is not a valid DNS name.
fn encode_query(id: u16, name: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(17 + name.len());
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    let name = name.trim_end_matches('.');
    if name.is_empty() || name.len() > 253 {
        return None;
    }
    for label in name.split('.') {
        let len = u8::try_from(label.len())
            .ok()
            .filter(|l| (1..=63).contains(l))?;
        out.push(len);
        out.extend_from_slice(label.as_bytes());
    }
    out.extend_from_slice(&[0, 0, 1, 0, 1]);
    Some(out)
}

/// Skips one (possibly compressed) name at `pos`; the position after it.
fn skip_name(msg: &[u8], mut pos: usize) -> Option<usize> {
    loop {
        let len = *msg.get(pos)?;
        match len {
            0 => return Some(pos + 1),
            l if l & 0xC0 == 0xC0 => {
                msg.get(pos + 1)?;
                return Some(pos + 2);
            }
            l if l & 0xC0 == 0 => pos += 1 + usize::from(l),
            _ => return None,
        }
    }
}

fn be16(msg: &[u8], pos: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*msg.get(pos)?, *msg.get(pos + 1)?]))
}

/// The sorted A addresses a reply to query `id` carries, or the outcome that is not an answer.
fn decode_reply(id: u16, msg: &[u8]) -> Result<Vec<String>, DnsProbeOutcome> {
    use DnsProbeOutcome::{Malformed, NxDomain, Refused, ServFail};
    if msg.len() < 12 || be16(msg, 0) != Some(id) || msg[2] & 0x80 == 0 {
        return Err(Malformed);
    }
    match msg[3] & 0x0F {
        0 => {}
        2 => return Err(ServFail),
        3 => return Err(NxDomain),
        5 => return Err(Refused),
        _ => return Err(Malformed),
    }
    let questions = be16(msg, 4).ok_or(Malformed)?;
    let answers = be16(msg, 6).ok_or(Malformed)?;
    let mut pos = 12;
    for _ in 0..questions {
        pos = skip_name(msg, pos).ok_or(Malformed)? + 4;
    }
    let mut out = BTreeSet::new();
    for _ in 0..answers {
        pos = skip_name(msg, pos).ok_or(Malformed)?;
        let kind = be16(msg, pos).ok_or(Malformed)?;
        let class = be16(msg, pos + 2).ok_or(Malformed)?;
        let len = usize::from(be16(msg, pos + 8).ok_or(Malformed)?);
        let data = msg.get(pos + 10..pos + 10 + len).ok_or(Malformed)?;
        if kind == 1 && class == 1 && len == 4 {
            out.insert(Ipv4Addr::new(data[0], data[1], data[2], data[3]));
        }
        pos += 10 + len;
    }
    Ok(out.into_iter().map(|ip| ip.to_string()).collect())
}

/// Sends one A query for `name` to `server` over UDP and waits at most `timeout` for its reply. Replies to other
/// queries are ignored.
fn query_a(
    server: SocketAddr,
    name: &str,
    timeout: Duration,
) -> Result<Vec<String>, DnsProbeOutcome> {
    let id = query_id();
    let query = encode_query(id, name).ok_or(DnsProbeOutcome::Malformed)?;
    let local: SocketAddr = if server.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let unreachable = |_| DnsProbeOutcome::Unreachable;
    let socket = UdpSocket::bind(local).map_err(unreachable)?;
    socket.connect(server).map_err(unreachable)?;
    socket.send(&query).map_err(unreachable)?;
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 1500];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(DnsProbeOutcome::Timeout);
        }
        socket.set_read_timeout(Some(left)).map_err(unreachable)?;
        match socket.recv(&mut buf) {
            Ok(n) => {
                if be16(&buf[..n], 0) == Some(id) {
                    return decode_reply(id, &buf[..n]);
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(DnsProbeOutcome::Timeout);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return Err(DnsProbeOutcome::Unreachable),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    struct FakeHost {
        resolved_active: Option<bool>,
        resolvectl_out: Option<String>,
    }

    impl Host for FakeHost {
        fn execute(&mut self, inv: &Invocation) -> Result<CommandOutput, String> {
            let ok = |stdout: String| CommandOutput {
                code: 0,
                stdout,
                stderr: String::new(),
            };
            let fail = || CommandOutput {
                code: 1,
                stdout: String::new(),
                stderr: "unavailable".into(),
            };
            match inv.argv.first().map(String::as_str) {
                Some("systemctl") => Ok(match self.resolved_active {
                    Some(true) => ok("ActiveState=active\n".into()),
                    Some(false) => ok("ActiveState=inactive\n".into()),
                    None => fail(),
                }),
                Some("resolvectl") => Ok(self.resolvectl_out.clone().map_or_else(fail, ok)),
                _ => Ok(fail()),
            }
        }
    }

    fn seed_files(dir: &Path, resolv_conf: Option<&str>) -> Files {
        let files = Files {
            root: dir.to_path_buf(),
            uid: 0,
            gid: 0,
        };
        let range = files.path("/proc/sys/net/ipv4/ip_local_port_range");
        fs::create_dir_all(range.parent().unwrap()).unwrap();
        fs::write(&range, "32768\t60999\n").unwrap();
        if let Some(content) = resolv_conf {
            let p = files.path(RESOLV_CONF_PATH);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, content).unwrap();
        }
        files
    }

    #[test]
    fn systemd_resolved_extracts_public_v4_and_v6_and_excludes_stub_lan_tunnel_and_split_dns() {
        let dir = tempfile::tempdir().unwrap();
        let files = seed_files(dir.path(), Some("nameserver 127.0.0.53\n"));
        let status = "\
Global
         Protocols: -LLMNR -mDNS -DNSOverTLS DNSSEC=no/unsupported
  resolv.conf mode: stub
Fallback DNS Servers: 8.8.8.8 8.8.4.4

Link 2 (eth0)
    Current Scopes: DNS
         Protocols: +DefaultRoute -LLMNR -mDNS -DNSOverTLS DNSSEC=no/unsupported
Current DNS Server: 94.237.127.9
       DNS Servers: 94.237.127.9 94.237.40.9 10.0.0.53 127.0.0.53
                    2a04:3540:53::1 2a04:3544:53::1 fe80::1%eth0 fd00::53
        DNS Domain: ~.

Link 3 (orbit)
    Current Scopes: DNS
         Protocols: -DefaultRoute -LLMNR -mDNS -DNSOverTLS DNSSEC=no/unsupported
Current DNS Server: 10.44.0.1
       DNS Servers: 10.44.0.1 198.51.100.99
        DNS Domain: ~orbit

Link 4 (eth1)
    Current Scopes: DNS
         Protocols: -DefaultRoute -LLMNR -mDNS
       DNS Servers: 203.0.113.77
        DNS Domain: ~corp.internal

Link 5 (incusbr0)
    Current Scopes: DNS
         Protocols: +DefaultRoute -LLMNR -mDNS
       DNS Servers: 198.51.100.88
";
        let mut host = FakeHost {
            resolved_active: Some(true),
            resolvectl_out: Some(status.into()),
        };
        let obs = observe_with(&files, &mut host, Some("orbit"));
        assert_eq!(obs.resolver.as_deref(), Some("systemd-resolved"));
        assert_eq!(obs.local_port_start, Some(32_768));
        assert_eq!(obs.local_port_end, Some(60_999));
        assert!(obs.problems.is_empty());
        assert_eq!(
            obs.public_upstreams,
            Some(vec![
                ObservedUdpEndpoint {
                    address: "2a04:3540:53::1".into(),
                    port: 53,
                },
                ObservedUdpEndpoint {
                    address: "2a04:3544:53::1".into(),
                    port: 53,
                },
                ObservedUdpEndpoint {
                    address: "94.237.127.9".into(),
                    port: 53,
                },
                ObservedUdpEndpoint {
                    address: "94.237.40.9".into(),
                    port: 53,
                },
            ])
        );
    }

    #[test]
    fn systemd_resolved_parses_sni_and_custom_ports_and_handles_lan_only() {
        let dir = tempfile::tempdir().unwrap();
        let files = seed_files(dir.path(), None);
        let status = "\
Global
         Protocols: -LLMNR -mDNS
       DNS Servers: 1.1.1.1#cloudflare-dns.com [2606:4700:4700::1111]:5353#cloudflare-dns.com
";
        let mut host = FakeHost {
            resolved_active: Some(true),
            resolvectl_out: Some(status.into()),
        };
        let obs = observe_with(&files, &mut host, None);
        assert_eq!(
            obs.public_upstreams,
            Some(vec![
                ObservedUdpEndpoint {
                    address: "1.1.1.1".into(),
                    port: 53,
                },
                ObservedUdpEndpoint {
                    address: "2606:4700:4700::1111".into(),
                    port: 5353,
                },
            ])
        );

        // LAN-only DNS produces Some([]) (confirmed zero public upstreams, not unknown).
        host.resolvectl_out = Some(
            "Global\n\nLink 2 (eth0)\n    Current Scopes: DNS\n         Protocols: +DefaultRoute\n       DNS Servers: 10.0.0.2 192.168.1.1\n"
                .into(),
        );
        let lan = observe_with(&files, &mut host, None);
        assert_eq!(lan.public_upstreams, Some(Vec::new()));
        assert!(lan.problems.is_empty());
    }

    #[test]
    fn resolv_conf_direct_and_stub_without_resolver_cases() {
        let dir = tempfile::tempdir().unwrap();
        let files = seed_files(
            dir.path(),
            Some(
                "# static\nnameserver 10.0.0.1\nnameserver 94.237.127.9\nnameserver 2a04:3540:53::1\n",
            ),
        );
        let mut host = FakeHost {
            resolved_active: Some(false),
            resolvectl_out: None,
        };
        let direct = observe_with(&files, &mut host, None);
        assert_eq!(direct.resolver.as_deref(), Some("resolv.conf"));
        assert_eq!(
            direct.public_upstreams,
            Some(vec![
                ObservedUdpEndpoint {
                    address: "2a04:3540:53::1".into(),
                    port: 53,
                },
                ObservedUdpEndpoint {
                    address: "94.237.127.9".into(),
                    port: 53,
                },
            ])
        );
        assert!(direct.problems.is_empty());

        // Loopback stub in /etc/resolv.conf with inactive systemd-resolved must report unknown,
        // never silently claim zero public upstreams.
        let stub_dir = tempfile::tempdir().unwrap();
        let stub_files = seed_files(stub_dir.path(), Some("nameserver 127.0.0.53\n"));
        let stub = observe_with(&stub_files, &mut host, None);
        assert_eq!(stub.resolver.as_deref(), Some("resolv.conf"));
        assert_eq!(stub.public_upstreams, None);
        assert_eq!(stub.problems, vec!["dns.stub_without_resolver"]);

        // resolvectl failure when systemd-resolved is active also leaves public_upstreams unknown.
        let mut broken = FakeHost {
            resolved_active: Some(true),
            resolvectl_out: None,
        };
        let broken_obs = observe_with(&stub_files, &mut broken, None);
        assert_eq!(broken_obs.resolver.as_deref(), Some("systemd-resolved"));
        assert_eq!(broken_obs.public_upstreams, None);
        assert_eq!(broken_obs.problems, vec!["dns.stub_without_resolver"]);
    }

    #[test]
    fn systemd_resolved_column_zero_fallback_v4_v6_continuation_and_dormant_suppression() {
        let dir = tempfile::tempdir().unwrap();
        let files = seed_files(dir.path(), Some("nameserver 127.0.0.53\n"));
        // Real systemd 259 column-0 `Fallback DNS Servers:` with wrapped IPv6 continuation,
        // `Current DNS Server:` pointing at one fallback, and only a split-only tunnel link.
        let fallback_only = "\
Global
         Protocols: -LLMNR -mDNS -DNSOverTLS DNSSEC=no/unsupported
  resolv.conf mode: stub
Current DNS Server: 8.8.8.8
Fallback DNS Servers: 8.8.8.8 8.8.4.4
                      2001:4860:4860::8888 2001:4860:4860::8844
MulticastDNS setting: no

Link 2 (eth0)
    Current Scopes: none
         Protocols: -DefaultRoute -LLMNR -mDNS
     Default Route: no

Link 3 (orbit)
    Current Scopes: DNS
         Protocols: -DefaultRoute -LLMNR -mDNS
       DNS Servers: 10.44.0.1
        DNS Domain: ~orbit
";
        let mut host = FakeHost {
            resolved_active: Some(true),
            resolvectl_out: Some(fallback_only.into()),
        };
        let obs = observe_with(&files, &mut host, Some("orbit"));
        assert_eq!(
            obs.public_upstreams,
            Some(vec![
                ObservedUdpEndpoint {
                    address: "2001:4860:4860::8844".into(),
                    port: 53,
                },
                ObservedUdpEndpoint {
                    address: "2001:4860:4860::8888".into(),
                    port: 53,
                },
                ObservedUdpEndpoint {
                    address: "8.8.4.4".into(),
                    port: 53,
                },
                ObservedUdpEndpoint {
                    address: "8.8.8.8".into(),
                    port: 53,
                },
            ])
        );

        // When an ordinary primary link is active elsewhere, dormant fallbacks (even if Global
        // still displays a Current DNS Server without Global DNS Servers) must NOT be required.
        let with_primary = "\
Global
         Protocols: -LLMNR -mDNS -DNSOverTLS DNSSEC=no/unsupported
  resolv.conf mode: stub
Current DNS Server: 8.8.8.8
Fallback DNS Servers: 8.8.8.8 8.8.4.4
                      2001:4860:4860::8888

Link 2 (eth0)
    Current Scopes: DNS
         Protocols: +DefaultRoute -LLMNR -mDNS
       DNS Servers: 94.237.127.9
";
        host.resolvectl_out = Some(with_primary.into());
        let primary_obs = observe_with(&files, &mut host, None);
        assert_eq!(
            primary_obs.public_upstreams,
            Some(vec![ObservedUdpEndpoint {
                address: "94.237.127.9".into(),
                port: 53,
            }])
        );

        // A general-route LAN or tunnel primary also keeps Global fallbacks dormant.
        let tunnel_general = "\
Global
  resolv.conf mode: stub
Fallback DNS Servers: 8.8.8.8 2001:4860:4860::8888

Link 3 (wg0)
    Current Scopes: DNS
         Protocols: +DefaultRoute -LLMNR -mDNS
       DNS Servers: 10.44.0.1
";
        host.resolvectl_out = Some(tunnel_general.into());
        let tunnel_obs = observe_with(&files, &mut host, None);
        assert_eq!(tunnel_obs.public_upstreams, Some(Vec::new()));
    }

    #[test]
    fn systemd_resolved_foreign_mode_observes_static_resolv_conf_without_stubs_or_dormant() {
        let dir = tempfile::tempdir().unwrap();
        let files = seed_files(
            dir.path(),
            Some("nameserver 10.0.0.53\nnameserver 94.237.127.9\nnameserver 2a04:3540:53::1\n"),
        );
        let foreign_status = "\
Global
         Protocols: -LLMNR -mDNS -DNSOverTLS DNSSEC=no/unsupported
  resolv.conf mode: foreign
Fallback DNS Servers: 8.8.8.8 2001:4860:4860::8888

Link 2 (eth0)
    Current Scopes: none
         Protocols: -DefaultRoute -LLMNR -mDNS
";
        let mut host = FakeHost {
            resolved_active: Some(true),
            resolvectl_out: Some(foreign_status.into()),
        };
        let obs = observe_with(&files, &mut host, None);
        assert_eq!(obs.resolver.as_deref(), Some("systemd-resolved"));
        assert_eq!(
            obs.public_upstreams,
            Some(vec![
                ObservedUdpEndpoint {
                    address: "2a04:3540:53::1".into(),
                    port: 53,
                },
                ObservedUdpEndpoint {
                    address: "94.237.127.9".into(),
                    port: 53,
                },
            ])
        );

        // Foreign mode with a static loopback stub does not count the stub and still surfaces
        // active fallback servers when no primary upstream exists.
        let stub_dir = tempfile::tempdir().unwrap();
        let stub_files = seed_files(stub_dir.path(), Some("nameserver 127.0.0.53\n"));
        let stub_obs = observe_with(&stub_files, &mut host, None);
        assert_eq!(
            stub_obs.public_upstreams,
            Some(vec![
                ObservedUdpEndpoint {
                    address: "2001:4860:4860::8888".into(),
                    port: 53,
                },
                ObservedUdpEndpoint {
                    address: "8.8.8.8".into(),
                    port: 53,
                },
            ])
        );

        // Missing /etc/resolv.conf in foreign mode fails closed (unknown, not empty).
        let missing_dir = tempfile::tempdir().unwrap();
        let missing_files = seed_files(missing_dir.path(), None);
        let missing_obs = observe_with(&missing_files, &mut host, None);
        assert_eq!(missing_obs.public_upstreams, None);
    }

    #[test]
    fn systemd_resolved_general_routes_honor_plus_default_route_with_domain_and_catchall_tilde_dot()
    {
        let dir = tempfile::tempdir().unwrap();
        let files = seed_files(dir.path(), Some("nameserver 127.0.0.53\n"));
        let status = "\
Global
         Protocols: -LLMNR -mDNS -DNSOverTLS DNSSEC=no/unsupported
  resolv.conf mode: stub
Fallback DNS Servers: 8.8.8.8

Link 2 (eth0)
    Current Scopes: DNS
         Protocols: +DefaultRoute -LLMNR -mDNS
       DNS Servers: 94.237.127.9
        DNS Domain: ~example.test

Link 3 (eth1)
    Current Scopes: DNS
         Protocols: -DefaultRoute -LLMNR -mDNS
       DNS Servers: 2a04:3540:53::1
        DNS Domain: ~.

Link 4 (eth2)
    Current Scopes: DNS
         Protocols: -DefaultRoute -LLMNR -mDNS
       DNS Servers: 203.0.113.77
        DNS Domain: ~corp.internal

Link 5 (orbit)
    Current Scopes: DNS
         Protocols: +DefaultRoute -LLMNR -mDNS
       DNS Servers: 198.51.100.99
        DNS Domain: ~.

Link 1 (lo)
    Current Scopes: DNS
         Protocols: +DefaultRoute -LLMNR -mDNS
       DNS Servers: 127.0.0.53
";
        let mut host = FakeHost {
            resolved_active: Some(true),
            resolvectl_out: Some(status.into()),
        };
        let obs = observe_with(&files, &mut host, Some("orbit"));
        assert_eq!(
            obs.public_upstreams,
            Some(vec![
                ObservedUdpEndpoint {
                    address: "2a04:3540:53::1".into(),
                    port: 53,
                },
                ObservedUdpEndpoint {
                    address: "94.237.127.9".into(),
                    port: 53,
                },
            ])
        );
    }

    /// A UDP DNS server on loopback that answers each query with `reply(id, query)`, or nothing when it gives `None`.
    fn fake_server(
        reply: impl Fn(u16, &[u8]) -> Option<Vec<u8>> + Send + 'static,
    ) -> (SocketAddr, std::thread::JoinHandle<()>) {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let address = socket.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            while let Ok((n, from)) = socket.recv_from(&mut buf) {
                let query = &buf[..n];
                if let Some(out) = reply(be16(query, 0).unwrap(), query) {
                    socket.send_to(&out, from).unwrap();
                }
            }
        });
        (address, handle)
    }

    /// A reply echoing the question with `rcode` and one A answer per address (compressed name pointer).
    fn answer(query: &[u8], rcode: u8, addresses: &[[u8; 4]]) -> Vec<u8> {
        let mut out = query.to_vec();
        out[2] = 0x81;
        out[3] = 0x80 | rcode;
        out[6..8].copy_from_slice(&u16::try_from(addresses.len()).unwrap().to_be_bytes());
        for a in addresses {
            out.extend_from_slice(&[0xC0, 12, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4]);
            out.extend_from_slice(a);
        }
        out
    }

    fn targets(dir: &Path, interface: &str) -> ProbeTargets {
        ProbeTargets {
            files: Files {
                root: dir.join("root"),
                uid: 0,
                gid: 0,
            },
            state: dir.join("state"),
            interface: interface.into(),
            private_name: PRIVATE_NAME.into(),
            public_name: "public.example.test".into(),
            timeout: Duration::from_millis(300),
        }
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn query_reads_addresses_and_rcodes() {
        let (addr, _h) = fake_server(|_, q| {
            let asked = String::from_utf8_lossy(q);
            Some(if asked.contains("hub") {
                answer(q, 0, &[[10, 6, 0, 9], [10, 6, 0, 2]])
            } else if asked.contains("missing") {
                answer(q, 3, &[])
            } else if asked.contains("broken") {
                answer(q, 2, &[])
            } else if asked.contains("refused") {
                answer(q, 5, &[])
            } else {
                answer(q, 0, &[])
            })
        });
        let t = Duration::from_secs(2);
        assert_eq!(
            query_a(addr, "hub.orbit", t),
            Ok(vec!["10.6.0.2".into(), "10.6.0.9".into()])
        );
        assert_eq!(
            query_a(addr, "missing.orbit", t),
            Err(DnsProbeOutcome::NxDomain)
        );
        assert_eq!(
            query_a(addr, "broken.orbit", t),
            Err(DnsProbeOutcome::ServFail)
        );
        assert_eq!(
            query_a(addr, "refused.orbit", t),
            Err(DnsProbeOutcome::Refused)
        );
        assert_eq!(query_a(addr, "empty.orbit", t), Ok(vec![]));
        assert_eq!(encode_query(1, "bad..name"), None);
    }

    #[test]
    fn query_is_bounded_by_its_timeout_and_ignores_foreign_replies() {
        // A server that answers only with the wrong id never satisfies the query.
        let (addr, _h) = fake_server(|id, q| {
            let mut out = answer(q, 0, &[[1, 2, 3, 4]]);
            out[..2].copy_from_slice(&id.wrapping_add(1).to_be_bytes());
            Some(out)
        });
        let started = Instant::now();
        assert_eq!(
            query_a(addr, "example.com", Duration::from_millis(200)),
            Err(DnsProbeOutcome::Timeout)
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        let (silent, _h) = fake_server(|_, _| None);
        assert_eq!(
            query_a(silent, "example.com", Duration::from_millis(200)),
            Err(DnsProbeOutcome::Timeout)
        );
        // Nothing listens: loopback refuses the port.
        let closed = UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        assert!(matches!(
            query_a(closed, "example.com", Duration::from_millis(500)),
            Err(DnsProbeOutcome::Unreachable | DnsProbeOutcome::Timeout)
        ));
        assert_eq!(decode_reply(7, &[0; 5]), Err(DnsProbeOutcome::Malformed));
    }

    #[test]
    fn private_resolver_prefers_the_peer_link_then_the_hub_listener() {
        let dir = tempfile::tempdir().unwrap();
        let t = targets(dir.path(), "orbit");
        assert_eq!(private_resolver(&t), None);

        write(
            &t.state.join("vpn/dns.json"),
            r#"{"listen":"10.6.0.1","zone":{"records":{"hub.orbit":"10.6.0.2"},"suffixes":{},"requesters":{},"overrides":{}}}"#,
        );
        assert_eq!(
            private_resolver(&t),
            Some((
                DnsResolverSource::HubListener,
                "10.6.0.1:53".parse().unwrap()
            ))
        );

        let marker = t.files.path("/etc/wireguard/orbit.dns-link");
        write(&marker, "orbit\n10.6.0.7\norbit\ntest\n");
        assert_eq!(
            private_resolver(&t),
            Some((DnsResolverSource::PeerLink, "10.6.0.7:53".parse().unwrap()))
        );
        // A marker for another interface is not this link's.
        write(&marker, "wg9\n10.6.0.7\norbit\n");
        assert_eq!(
            private_resolver(&t).unwrap().0,
            DnsResolverSource::HubListener
        );
    }

    #[test]
    fn host_resolver_is_the_first_host_nameserver_including_stubs() {
        let dir = tempfile::tempdir().unwrap();
        let t = targets(dir.path(), "orbit");
        assert_eq!(host_resolver(&t.files), None);
        write(
            &t.files.path(RESOLV_CONF_PATH),
            "# stub\nsearch lan\nnameserver 0.0.0.0\nnameserver 127.0.0.53\nnameserver 1.1.1.1\n",
        );
        assert_eq!(
            host_resolver(&t.files),
            Some((
                DnsResolverSource::HostResolver,
                "127.0.0.53:53".parse().unwrap()
            ))
        );
    }

    /// The private and public probes read apart: a private DNS outage leaves the public probe resolved, and neither
    /// probe changes a resolver file.
    #[test]
    fn probes_report_private_and_public_independently_without_touching_resolvers() {
        let (private, _hp) = fake_server(|_, q| Some(answer(q, 3, &[])));
        let (public, _hq) = fake_server(|_, q| Some(answer(q, 0, &[[93, 184, 215, 14]])));
        let dir = tempfile::tempdir().unwrap();
        let t = targets(dir.path(), "orbit");
        let resolv = format!("nameserver {}:{}\n", public.ip(), public.port());
        write(&t.files.path(RESOLV_CONF_PATH), &resolv);
        // A private resolver is asked on port 53, which a test cannot bind: ask the fake as `probe` would.
        let obs = DnsResolutionObservation {
            private: Some(probe_one(
                Some((DnsResolverSource::PeerLink, private)),
                &t.private_name,
                t.timeout,
            )),
            public: Some(probe_one(
                host_resolver(&t.files),
                &t.public_name,
                t.timeout,
            )),
        };
        let p = obs.private.as_ref().unwrap();
        assert_eq!(p.outcome, Some(DnsProbeOutcome::NxDomain));
        assert_eq!(p.addresses, None);
        assert_eq!(p.name.as_deref(), Some("hub.orbit"));
        let q = obs.public.as_ref().unwrap();
        assert_eq!(q.source, Some(DnsResolverSource::HostResolver));
        assert_eq!(q.resolver.as_deref(), Some(public.to_string().as_str()));
        assert_eq!(q.outcome, Some(DnsProbeOutcome::Resolved));
        assert_eq!(q.addresses, Some(vec!["93.184.215.14".into()]));
        assert!(q.observed_at.is_some());

        // The composed probe with no private resolver reports it unknown (no query sent), never failed.
        let full = probe(&t);
        assert_eq!(full.problem(), None);
        let full = full.resolution;
        let p = full.private.unwrap();
        assert_eq!((p.source, p.resolver, p.outcome), (None, None, None));
        assert_eq!(
            full.public.unwrap().outcome,
            Some(DnsProbeOutcome::Resolved)
        );
        assert_eq!(
            fs::read_to_string(t.files.path(RESOLV_CONF_PATH)).unwrap(),
            resolv
        );
        assert!(!t.files.path("/etc/wireguard").exists());
        assert!(!t.state.exists());
    }

    /// The `dns` node's own zone answers `hub.orbit`, yet its host resolver never asks it: a problem, and only then.
    #[test]
    fn a_host_that_does_not_resolve_the_private_name_is_a_dns_problem() {
        let problems = |rcode: u8, addresses: &'static [[u8; 4]], private_dns: bool| {
            let (host, _h) = fake_server(move |_, q| {
                Some(if String::from_utf8_lossy(q).contains("hub") {
                    answer(q, rcode, addresses)
                } else {
                    answer(q, 0, &[[93, 184, 215, 14]])
                })
            });
            let dir = tempfile::tempdir().unwrap();
            let t = targets(dir.path(), "orbit");
            write(
                &t.files.path(RESOLV_CONF_PATH),
                &format!("nameserver {host}\n"),
            );
            if private_dns {
                write(
                    &t.state.join("vpn/dns.json"),
                    r#"{"listen":"127.0.0.1","zone":{"records":{"hub.orbit":"10.6.0.2"},"suffixes":{},"requesters":{},"overrides":{}}}"#,
                );
            }
            let mut state: NodeState = serde_json::from_value(serde_json::json!({
                "node": "vpn", "observed_at": Utc::now(), "roles": {}, "tools": {}, "settings": "s",
            }))
            .unwrap();
            state.dns = Some(DnsObservation::default());
            probe(&t).report(&mut state);
            let public = state.dns_resolution.unwrap().public.unwrap();
            assert_eq!(public.outcome, Some(DnsProbeOutcome::Resolved));
            state.dns.unwrap().problems
        };
        assert_eq!(problems(3, &[], true), [PRIVATE_UNRESOLVED]);
        assert_eq!(problems(2, &[], true), [PRIVATE_UNRESOLVED]);
        assert!(problems(0, &[[10, 6, 0, 2]], true).is_empty());
        // A Node outside the VPN has no private names to resolve.
        assert!(problems(3, &[], false).is_empty());
    }

    #[test]
    fn probes_run_on_their_cadence_and_report_only_fact_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut probes = Probes::new(targets(dir.path(), "orbit"));
        let start = Instant::now();
        assert!(probes.due(start));
        assert!(probes.latest().is_none());
        let read = |outcome, at: &str| Probed {
            resolution: DnsResolutionObservation {
                private: Some(DnsProbeObservation {
                    outcome: Some(outcome),
                    observed_at: Some(at.into()),
                    ..DnsProbeObservation::default()
                }),
                public: None,
            },
            host_private: Some(DnsProbeOutcome::Resolved),
        };
        assert!(probes.record(
            start,
            read(DnsProbeOutcome::Resolved, "2026-12-18T00:00:00Z")
        ));
        assert!(!probes.due(start + PROBE_INTERVAL - Duration::from_millis(1)));
        assert!(probes.due(start + PROBE_INTERVAL));
        // A later sample with the same facts is no change; a timeout is.
        let next = start + PROBE_INTERVAL;
        assert!(!probes.record(
            next,
            read(DnsProbeOutcome::Resolved, "2026-12-18T00:00:30Z")
        ));
        assert_eq!(
            probes
                .latest()
                .unwrap()
                .resolution
                .private
                .unwrap()
                .observed_at
                .as_deref(),
            Some("2026-12-18T00:00:30Z")
        );
        assert!(probes.record(next, read(DnsProbeOutcome::Timeout, "2026-12-18T00:01:00Z")));
        // So is a host that stops resolving the private name while everything else reads the same.
        let mut unrouted = read(DnsProbeOutcome::Timeout, "2026-12-18T00:01:30Z");
        unrouted.host_private = Some(DnsProbeOutcome::NxDomain);
        assert!(probes.record(next, unrouted));
        assert!(PROBE_TIMEOUT <= Duration::from_secs(2));
    }
}
