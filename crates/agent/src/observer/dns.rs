//! Read-only Linux public DNS upstream observation for Node state, Doctor, and UpCloud
//! UDP-return validation. Excludes loopback stubs, LAN/private addresses, and tunnel or
//! split-DNS-only links.

use std::{
    collections::BTreeSet,
    fs,
    net::{IpAddr, SocketAddr},
};

use chrono::{SecondsFormat, Utc};
use orbit_proto::state::{DnsObservation, ObservedUdpEndpoint, is_public_ip};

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
}
