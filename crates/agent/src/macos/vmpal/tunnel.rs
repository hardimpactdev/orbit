//! Tunnel admission for macOS private Conn routes.
//!
//! A route listens on the Hub's trusted private IPv4 `conn.listen` only when that address is
//! proven to belong to the Orbit tunnel:
//! - When the agent's own managed WireGuard tunnel runs (`managed_interface()` returns `Some`),
//!   `conn.listen` must be uniquely held by that exact up interface. A mismatch never falls through
//!   to the independent path.
//! - Otherwise (`managed_interface()` returns `None`), `conn.listen` must be uniquely held by an
//!   up, point-to-point `utunN` interface owned by a single connected official macOS WireGuard
//!   NetworkExtension service (`Type: VPN`, `SubType: com.wireguard.macos`,
//!   `NEProviderBundleIdentifier: com.wireguard.macos.network-extension`) whose live `scutil --nc
//!   status` binds that exact `utunN` and `conn.listen`, and the kernel route to every address at
//!   which the agent reaches its Hub now must exit through that same `utunN` (`UP`, neither `REJECT`
//!   nor `BLACKHOLE`). The agent says at each check which those are: they change when it moves to the
//!   message bus and when the bus moves.
//!
//! All system queries go through [`HostProbe`] using absolute Apple binaries with empty
//! environments, bounded timeouts, and bounded output — no shells and no logging of profile
//! contents or secrets. Batch checks share one host observation across all queried addresses and
//! skip subprocesses whenever no candidate address passes the in-process interface check.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::CStr;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs as _};
use std::sync::Arc;
use std::time::Duration;

use super::route::{Admitter, private};

/// Absolute paths to Apple's host network inspection tools (never resolved via `PATH`).
pub(crate) const ROUTE: &str = "/sbin/route";
pub(crate) const SCUTIL: &str = "/usr/sbin/scutil";

/// Time limit for one read-only host inspection command (`scutil`, `route`).
const PROBE_COMMAND_LIMIT: Duration = Duration::from_secs(10);
/// Maximum stdout or stderr captured from one host inspection command.
const PROBE_OUTPUT_LIMIT: usize = 512 * 1024;
/// Maximum nesting depth accepted in `scutil` dictionary/array output.
const MAX_SCUTIL_DEPTH: usize = 16;

/// Official macOS WireGuard app NetworkExtension identifiers in SystemConfiguration.
const WG_INTERFACE_TYPE: &str = "VPN";
const WG_INTERFACE_SUBTYPE: &str = "com.wireguard.macos";
const WG_PROVIDER_BUNDLE_ID: &str = "com.wireguard.macos.network-extension";

/// One IPv4 interface address observed via `getifaddrs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InterfaceAddr {
    pub(crate) name: String,
    pub(crate) addr: Ipv4Addr,
    pub(crate) up: bool,
    pub(crate) point_to_point: bool,
}

/// Read-only host network queries used to verify tunnel ownership and control-plane routing.
pub(crate) trait HostProbe: Send + Sync {
    /// Every IPv4 address currently assigned on this host with interface flags (`getifaddrs`).
    fn interfaces(&self) -> Result<Vec<InterfaceAddr>, String>;
    /// Runs `/usr/sbin/scutil --nc list`.
    fn scutil_nc_list(&self) -> Result<String, String>;
    /// Runs `/usr/sbin/scutil` with `show Setup:/Network/Service/<service_id>/<leaf>\nquit\n`.
    fn scutil_show_setup(&self, service_id: &str, leaf: &str) -> Result<String, String>;
    /// Runs `/usr/sbin/scutil --nc status <service_id>`.
    fn scutil_nc_status(&self, service_id: &str) -> Result<String, String>;
    /// Resolves a configured Orbit control-plane hostname and port to IP addresses.
    fn resolve_host(&self, host: &str, port: u16) -> Result<Vec<IpAddr>, String>;
    /// Runs `/sbin/route -n get -inet <ip>` or `-inet6 <ip>`.
    fn route_get(&self, target: IpAddr) -> Result<String, String>;
}

/// Production host probe using `libc::getifaddrs`, `ToSocketAddrs`, and bounded Apple system tools.
#[derive(Debug, Default)]
pub(crate) struct SystemProbe;

impl HostProbe for SystemProbe {
    fn interfaces(&self) -> Result<Vec<InterfaceAddr>, String> {
        host_interfaces()
    }

    fn scutil_nc_list(&self) -> Result<String, String> {
        run_bounded(SCUTIL, &["--nc", "list"], None, false)
    }

    fn scutil_show_setup(&self, service_id: &str, leaf: &str) -> Result<String, String> {
        if !valid_service_id(service_id) {
            return Err("invalid network service identifier".into());
        }
        if !matches!(leaf, "Interface" | "VPN") {
            return Err("invalid Setup service leaf".into());
        }
        let script = format!("show Setup:/Network/Service/{service_id}/{leaf}\nquit\n");
        run_bounded(SCUTIL, &[], Some(&script), false)
    }

    fn scutil_nc_status(&self, service_id: &str) -> Result<String, String> {
        if !valid_service_id(service_id) {
            return Err("invalid network service identifier".into());
        }
        run_bounded(SCUTIL, &["--nc", "status", service_id], None, false)
    }

    fn resolve_host(&self, host: &str, port: u16) -> Result<Vec<IpAddr>, String> {
        let addrs = (host, port)
            .to_socket_addrs()
            .map_err(|e| format!("cannot resolve {host}: {e}"))?;
        let mut unique = Vec::new();
        for addr in addrs {
            let ip = addr.ip();
            if !unique.contains(&ip) {
                unique.push(ip);
            }
        }
        Ok(unique)
    }

    fn route_get(&self, target: IpAddr) -> Result<String, String> {
        let family = if target.is_ipv4() { "-inet" } else { "-inet6" };
        let ip = target.to_string();
        run_bounded(ROUTE, &["-n", "get", family, &ip], None, true)
    }
}

/// Spawns one bounded read-only system command without a shell or inherited environment.
///
/// Stdout is never included in errors. When `include_redacted_stderr` is false (used for `scutil`),
/// stderr text is omitted too so profile contents can never surface in errors or logs.
fn run_bounded(
    program: &'static str,
    args: &[&str],
    stdin: Option<&str>,
    include_redacted_stderr: bool,
) -> Result<String, String> {
    let mut command = orbit_command::BoundedCommand::new(program, PROBE_COMMAND_LIMIT);
    command
        .args(args)
        .env_clear()
        .output_limit(PROBE_OUTPUT_LIMIT)
        .on_overflow(orbit_command::Overflow::Kill);
    if let Some(input) = stdin {
        command.stdin(input.as_bytes());
    }
    match command.run() {
        Ok(out) if out.success() => Ok(out.stdout_lossy()),
        Ok(out) => {
            if include_redacted_stderr {
                let stderr = orbit_redact::redact_tail(&out.stderr_lossy(), 3);
                if !stderr.is_empty() {
                    return Err(format!("{program} exited with {}: {stderr}", out.status));
                }
            }
            Err(format!("{program} exited with {}", out.status))
        }
        Err(orbit_command::Error::TimedOut(_)) => Err(format!(
            "{program} timed out after {}s",
            PROBE_COMMAND_LIMIT.as_secs()
        )),
        Err(err) => Err(format!("{program} failed: {err}")),
    }
}

/// Every IPv4 address of this host with its interface name and `UP` / `POINTOPOINT` flags.
pub(crate) fn host_interfaces() -> Result<Vec<InterfaceAddr>, String> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` writes the head of a linked list it allocates into `list`; it is freed once below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Err(format!(
            "getifaddrs failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let up_flag = u32::try_from(libc::IFF_UP).unwrap_or(0);
    let p2p_flag = u32::try_from(libc::IFF_POINTOPOINT).unwrap_or(0);
    let mut found = Vec::new();
    let mut cursor = list;
    while !cursor.is_null() {
        // SAFETY: `cursor` is a node of the list `getifaddrs` returned, valid until `freeifaddrs`.
        let entry = unsafe { &*cursor };
        cursor = entry.ifa_next;
        if entry.ifa_addr.is_null() || entry.ifa_name.is_null() {
            continue;
        }
        // SAFETY: a non-null `ifa_addr` points at a socket address whose `sa_family` names its layout.
        let family = i32::from(unsafe { (*entry.ifa_addr).sa_family });
        if family != libc::AF_INET {
            continue;
        }
        // SAFETY: an `AF_INET` address is a `sockaddr_in`.
        let sin = unsafe { &*entry.ifa_addr.cast::<libc::sockaddr_in>() };
        // SAFETY: `ifa_name` is a NUL-terminated string owned by the `ifaddrs` list.
        let name = unsafe { CStr::from_ptr(entry.ifa_name) };
        let flags = entry.ifa_flags;
        found.push(InterfaceAddr {
            name: name.to_string_lossy().into_owned(),
            addr: Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)),
            up: (flags & up_flag) != 0,
            point_to_point: (flags & p2p_flag) != 0,
        });
    }
    // SAFETY: `list` came from `getifaddrs` and is freed once.
    unsafe { libc::freeifaddrs(list) };
    Ok(found)
}

/// `utun` followed by a numeric unit: the only kernel interface names admitted for independent WireGuard.
pub(crate) fn valid_utun_name(name: &str) -> bool {
    name.strip_prefix("utun").is_some_and(|unit| {
        !unit.is_empty() && unit.len() <= 5 && unit.chars().all(|c| c.is_ascii_digit())
    })
}

/// Validates a SystemConfiguration network service ID before passing it to `scutil`.
pub(crate) fn valid_service_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Where the agent reaches its Hub now, each as [`parse_control_endpoint`] reads it.
type ControlTargets = Box<dyn Fn() -> Vec<String> + Send + Sync>;

/// Production tunnel admitter: validates the managed tunnel when present, otherwise proves an exact
/// connected official macOS WireGuard service, its `utun` interface, and the control-plane routes.
pub(crate) struct TunnelAdmitter {
    managed_interface: Box<dyn Fn() -> Option<String> + Send + Sync>,
    control_targets: ControlTargets,
    probe: Arc<dyn HostProbe>,
}

impl TunnelAdmitter {
    pub(crate) fn new(
        managed_interface: impl Fn() -> Option<String> + Send + Sync + 'static,
        control_targets: impl Fn() -> Vec<String> + Send + Sync + 'static,
    ) -> Self {
        Self::with_probe(managed_interface, control_targets, Arc::new(SystemProbe))
    }

    pub(crate) fn with_probe(
        managed_interface: impl Fn() -> Option<String> + Send + Sync + 'static,
        control_targets: impl Fn() -> Vec<String> + Send + Sync + 'static,
        probe: Arc<dyn HostProbe>,
    ) -> Self {
        Self {
            managed_interface: Box::new(managed_interface),
            control_targets: Box::new(control_targets),
            probe,
        }
    }
}

/// The production admission check of [`super::route::Routes`] and the device relay. Each check asks `control_targets` anew for
/// every address at which the agent reaches its Hub at that moment, and the managed tunnel's check does not ask at all.
pub(crate) fn tunnel_admit(
    managed_interface: impl Fn() -> Option<String> + Send + Sync + 'static,
    control_targets: impl Fn() -> Vec<String> + Send + Sync + 'static,
) -> Box<dyn Admitter> {
    Box::new(TunnelAdmitter::new(managed_interface, control_targets))
}

impl Admitter for TunnelAdmitter {
    fn check(&self, listen: Ipv4Addr) -> Result<(), String> {
        let mut batch = self.check_batch(&[listen]);
        batch.remove(&listen).unwrap_or_else(|| {
            Err(format!(
                "conn.listen_unavailable: no admission result for {listen}"
            ))
        })
    }

    fn check_batch(&self, addrs: &[Ipv4Addr]) -> HashMap<Ipv4Addr, Result<(), String>> {
        let mut results = HashMap::with_capacity(addrs.len());
        let mut private_addrs = Vec::new();
        for &addr in addrs {
            if results.contains_key(&addr) {
                continue;
            }
            match private(addr) {
                Ok(()) => private_addrs.push(addr),
                Err(err) => {
                    results.insert(addr, Err(err));
                }
            }
        }
        if private_addrs.is_empty() {
            return results;
        }

        // Check managed tunnel once. When a managed tunnel runs, NEVER fall through to independent.
        if let Some(managed_ifname) = (self.managed_interface)() {
            let interfaces = match self.probe.interfaces() {
                Ok(interfaces) => interfaces,
                Err(err) => {
                    let msg = format!(
                        "conn.listen_unavailable: cannot inspect host network interfaces: {err}"
                    );
                    for addr in private_addrs {
                        results.insert(addr, Err(msg.clone()));
                    }
                    return results;
                }
            };
            for addr in private_addrs {
                results.insert(addr, check_managed(&interfaces, &managed_ifname, addr));
            }
            return results;
        }

        // No managed tunnel: verify unique up point-to-point `utun` ownership via `getifaddrs` first,
        // avoiding any `scutil`/`route` subprocesses when no candidate address is present on a `utun`.
        let interfaces = match self.probe.interfaces() {
            Ok(interfaces) => interfaces,
            Err(err) => {
                let msg = format!(
                    "conn.listen_unavailable: cannot inspect host network interfaces: {err}"
                );
                for addr in private_addrs {
                    results.insert(addr, Err(msg.clone()));
                }
                return results;
            }
        };

        let mut candidates: Vec<(Ipv4Addr, String)> = Vec::new();
        for addr in private_addrs {
            match check_independent_interface(&interfaces, addr) {
                Ok(utun_name) => candidates.push((addr, utun_name)),
                Err(err) => {
                    results.insert(addr, Err(err));
                }
            }
        }
        if candidates.is_empty() {
            return results;
        }

        // Shared independent official WireGuard service observation across all candidates in this pass.
        let providers = match observe_official_wireguard(self.probe.as_ref()) {
            Ok(providers) => providers,
            Err(err) => {
                for (addr, _) in candidates {
                    results.insert(addr, Err(err.clone()));
                }
                return results;
            }
        };

        // Shared control-plane target resolution and kernel route observation across all candidates.
        let control_targets = (self.control_targets)();
        let control_routes = match observe_control_routes(&control_targets, self.probe.as_ref()) {
            Ok(routes) => routes,
            Err(err) => {
                for (addr, _) in candidates {
                    results.insert(addr, Err(err.clone()));
                }
                return results;
            }
        };

        for (addr, utun_name) in candidates {
            let outcome = verify_official_wg_owner(&providers, &utun_name, addr)
                .and_then(|()| verify_control_routes(&control_routes, &utun_name, addr));
            results.insert(addr, outcome);
        }
        results
    }
}

/// Unique interface ownership for one IPv4 address from `getifaddrs`.
enum Owner<'a> {
    None,
    Multiple(Vec<&'a str>),
    One {
        name: &'a str,
        up: bool,
        point_to_point: bool,
    },
}

fn unique_owner(interfaces: &[InterfaceAddr], addr: Ipv4Addr) -> Owner<'_> {
    let matching: Vec<&InterfaceAddr> = interfaces.iter().filter(|e| e.addr == addr).collect();
    if matching.is_empty() {
        return Owner::None;
    }
    let names: BTreeSet<&str> = matching.iter().map(|e| e.name.as_str()).collect();
    if names.len() > 1 {
        return Owner::Multiple(names.into_iter().collect());
    }
    let name = matching[0].name.as_str();
    Owner::One {
        name,
        up: matching.iter().all(|e| e.up),
        point_to_point: matching.iter().all(|e| e.point_to_point),
    }
}

fn check_managed(
    interfaces: &[InterfaceAddr],
    managed_ifname: &str,
    listen: Ipv4Addr,
) -> Result<(), String> {
    match unique_owner(interfaces, listen) {
        Owner::None => Err(format!(
            "conn.listen_unavailable: {listen} is not an address of this Mac"
        )),
        Owner::Multiple(names) => Err(format!(
            "conn.listen_unsafe: {listen} is held by multiple interfaces ({})",
            names.join(", ")
        )),
        Owner::One { name, .. } if name != managed_ifname => Err(format!(
            "conn.listen_unsafe: {listen} is on {name}, not on the Orbit network's {managed_ifname}"
        )),
        Owner::One { up: false, .. } => Err(format!(
            "conn.listen_unavailable: {listen} is on {managed_ifname}, which is not up"
        )),
        Owner::One { up: true, .. } => Ok(()),
    }
}

fn check_independent_interface(
    interfaces: &[InterfaceAddr],
    listen: Ipv4Addr,
) -> Result<String, String> {
    match unique_owner(interfaces, listen) {
        Owner::None => Err(format!(
            "conn.listen_unavailable: {listen} is not an address of this Mac"
        )),
        Owner::Multiple(names) => Err(format!(
            "conn.listen_unsafe: {listen} is held by multiple interfaces ({})",
            names.join(", ")
        )),
        Owner::One { name, .. } if !valid_utun_name(name) => Err(format!(
            "conn.listen_unsafe: {listen} is on {name}, not on a WireGuard utun interface"
        )),
        Owner::One {
            name,
            point_to_point: false,
            ..
        } => Err(format!(
            "conn.listen_unsafe: {listen} is on {name}, which is not a point-to-point tunnel"
        )),
        Owner::One {
            name, up: false, ..
        } => Err(format!(
            "conn.listen_unavailable: {listen} is on {name}, which is not up"
        )),
        Owner::One {
            name,
            up: true,
            point_to_point: true,
        } => Ok(name.to_owned()),
    }
}

/// One connected official macOS WireGuard NetworkExtension service observed via `scutil`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ConnectedWireGuard {
    service_id: String,
    ipv4: Option<(String, Vec<Ipv4Addr>)>,
    ipv6_interface: Option<String>,
}

fn observe_official_wireguard(probe: &dyn HostProbe) -> Result<Vec<ConnectedWireGuard>, String> {
    let list_out = probe
        .scutil_nc_list()
        .map_err(|e| format!("conn.listen_unavailable: cannot list macOS VPN services: {e}"))?;
    let entries = parse_nc_list(&list_out)
        .map_err(|e| format!("conn.listen_unavailable: malformed macOS VPN service list: {e}"))?;

    let mut connected_wg = Vec::new();
    for entry in entries {
        if !entry.enabled || entry.status != "Connected" {
            continue;
        }
        let iface_out = probe
            .scutil_show_setup(&entry.service_id, "Interface")
            .map_err(|e| {
                format!("conn.listen_unavailable: cannot inspect VPN interface setup: {e}")
            })?;
        let is_wg_iface = is_official_wg_interface(&iface_out)
            .map_err(|e| format!("conn.listen_unavailable: malformed VPN interface setup: {e}"))?;
        if !is_wg_iface {
            continue;
        }

        let vpn_out = probe
            .scutil_show_setup(&entry.service_id, "VPN")
            .map_err(|e| {
                format!("conn.listen_unavailable: cannot inspect WireGuard provider setup: {e}")
            })?;
        let is_wg_provider = is_official_wg_vpn(&vpn_out).map_err(|e| {
            format!("conn.listen_unavailable: malformed WireGuard provider setup: {e}")
        })?;
        if !is_wg_provider {
            continue;
        }

        let status_out = probe.scutil_nc_status(&entry.service_id).map_err(|e| {
            format!("conn.listen_unavailable: cannot inspect WireGuard tunnel status: {e}")
        })?;
        let status = parse_nc_status(&status_out).map_err(|e| {
            format!("conn.listen_unavailable: malformed WireGuard tunnel status: {e}")
        })?;
        if let Some(status) = status {
            connected_wg.push(ConnectedWireGuard {
                service_id: entry.service_id,
                ipv4: status.ipv4,
                ipv6_interface: status.ipv6_interface,
            });
        }
    }
    Ok(connected_wg)
}

fn verify_official_wg_owner(
    providers: &[ConnectedWireGuard],
    utun_name: &str,
    listen: Ipv4Addr,
) -> Result<(), String> {
    let claiming_iface: Vec<&ConnectedWireGuard> = providers
        .iter()
        .filter(|p| {
            p.ipv4.as_ref().is_some_and(|(ifn, _)| ifn == utun_name)
                || p.ipv6_interface.as_deref() == Some(utun_name)
        })
        .collect();
    let claiming_addr: Vec<&ConnectedWireGuard> = providers
        .iter()
        .filter(|p| {
            p.ipv4
                .as_ref()
                .is_some_and(|(_, addrs)| addrs.contains(&listen))
        })
        .collect();

    if claiming_iface.len() > 1 {
        return Err(format!(
            "conn.listen_unavailable: multiple connected WireGuard services claim {utun_name}"
        ));
    }
    if claiming_addr.len() > 1 {
        return Err(format!(
            "conn.listen_unavailable: multiple connected WireGuard services claim {listen}"
        ));
    }
    match (claiming_iface.first(), claiming_addr.first()) {
        (Some(by_iface), Some(by_addr)) if by_iface.service_id == by_addr.service_id => {
            // Confirm the matching service's IPv4 block itself binds both `utun_name` and `listen`.
            if by_iface
                .ipv4
                .as_ref()
                .is_some_and(|(ifn, addrs)| ifn == utun_name && addrs.contains(&listen))
            {
                Ok(())
            } else {
                Err(format!(
                    "conn.listen_unsafe: WireGuard service does not bind IPv4 {listen} to {utun_name}"
                ))
            }
        }
        (Some(_), Some(_)) => Err(format!(
            "conn.listen_unsafe: {listen} and {utun_name} belong to different WireGuard services"
        )),
        _ => Err(format!(
            "conn.listen_unavailable: no connected official WireGuard service owns {listen} on {utun_name}"
        )),
    }
}

/// Resolved control-plane target and its observed kernel egress interface.
struct ControlRoute {
    target: IpAddr,
    egress: Result<String, String>,
}

/// An address of the Hub's control plane: its HTTP origin, its NATS server or a message bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ControlTarget {
    Ip(IpAddr),
    Host { host: String, port: u16 },
}

/// The port of NATS, for a URL that names none.
const NATS_PORT: u16 = 4222;

/// Reads `http(s)://host[:port]`, `nats://` or `tls://` with `host[:port]`, and `quic://host:port` or a plain `host:port`. An IPv6
/// address is in brackets.
///
/// # Errors
/// Anything else, credentials among it. The text is not repeated: it may hold them.
pub(crate) fn parse_control_endpoint(endpoint: &str) -> Result<ControlTarget, String> {
    let invalid =
        || "Orbit control endpoint must be one valid address without credentials".to_owned();
    let text = endpoint.trim();
    let (scheme, authority) = match text.split_once("://") {
        Some((scheme, authority)) => (Some(scheme), authority),
        None => (None, text),
    };
    let default_port = match scheme {
        Some("http") => Some(80),
        Some("https") => Some(443),
        Some("nats" | "tls") => Some(NATS_PORT),
        Some("quic") | None => None,
        Some(_) => return Err(invalid()),
    };
    let authority = match default_port {
        Some(_) => authority.strip_suffix('/').unwrap_or(authority),
        None => authority,
    };
    let (ip, host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (address, port) = rest.split_once(']').ok_or_else(invalid)?;
        let address: Ipv6Addr = address.parse().map_err(|_| invalid())?;
        (Some(IpAddr::V6(address)), address.to_string(), port)
    } else {
        let (host, port) = authority.split_at(authority.find(':').unwrap_or(authority.len()));
        let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_');
        if host.is_empty() || !host.bytes().all(plain) {
            return Err(invalid());
        }
        let ip = host.parse::<Ipv4Addr>().ok().map(IpAddr::V4);
        (ip, host.to_owned(), port)
    };
    let port = match port.strip_prefix(':') {
        None if port.is_empty() => default_port,
        None => None,
        Some(digits) => Some(digits)
            .filter(|digits| digits.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|digits| digits.parse().ok())
            .filter(|port| *port != 0),
    };
    let port = port.ok_or_else(invalid)?;
    Ok(match ip {
        Some(ip) => ControlTarget::Ip(ip),
        None => ControlTarget::Host { host, port },
    })
}

/// The kernel's route to every address of every one of `endpoints`, each address once.
///
/// # Errors
/// There is no endpoint, or one of them cannot be read or resolved: the others prove nothing about it.
fn observe_control_routes(
    endpoints: &[String],
    probe: &dyn HostProbe,
) -> Result<Vec<ControlRoute>, String> {
    if endpoints.is_empty() {
        return Err("conn.listen_unavailable: this Mac knows no Orbit control endpoint".into());
    }
    let mut targets = Vec::new();
    for endpoint in endpoints {
        let resolved = match parse_control_endpoint(endpoint)
            .map_err(|e| format!("conn.listen_unavailable: {e}"))?
        {
            ControlTarget::Ip(ip) => vec![ip],
            ControlTarget::Host { host, port } => {
                let resolved = probe.resolve_host(&host, port).map_err(|e| {
                    format!("conn.listen_unavailable: cannot resolve Orbit control endpoint: {e}")
                })?;
                if resolved.is_empty() {
                    return Err(
                        "conn.listen_unavailable: Orbit control endpoint resolved to no address"
                            .into(),
                    );
                }
                resolved
            }
        };
        for target in resolved {
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
    }

    let mut routes = Vec::with_capacity(targets.len());
    for target in targets {
        let egress = probe
            .route_get(target)
            .and_then(|out| parse_route_get(&out, target));
        routes.push(ControlRoute { target, egress });
    }
    Ok(routes)
}

fn valid_control_target(target: IpAddr, listen: Ipv4Addr) -> bool {
    if target.is_loopback() || target.is_unspecified() || target.is_multicast() {
        return false;
    }
    match target {
        IpAddr::V4(v4) => v4 != Ipv4Addr::BROADCAST && v4 != listen,
        IpAddr::V6(_) => true,
    }
}

fn verify_control_routes(
    routes: &[ControlRoute],
    utun_name: &str,
    listen: Ipv4Addr,
) -> Result<(), String> {
    if routes.is_empty() {
        return Err("conn.listen_unavailable: Orbit control endpoint has no route target".into());
    }
    for route in routes {
        if !valid_control_target(route.target, listen) {
            return Err(format!(
                "conn.listen_unsafe: Orbit control endpoint target {} is not a valid tunnel destination",
                route.target
            ));
        }
        match &route.egress {
            Ok(iface) if iface == utun_name => {}
            Ok(iface) => {
                return Err(format!(
                    "conn.listen_unsafe: Orbit control endpoint {} routes via {iface}, not {utun_name}",
                    route.target
                ));
            }
            Err(err) => {
                return Err(format!(
                    "conn.listen_unavailable: cannot verify route to Orbit control endpoint {}: {err}",
                    route.target
                ));
            }
        }
    }
    Ok(())
}

/// One service row parsed from `/usr/sbin/scutil --nc list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NcListEntry {
    pub(crate) enabled: bool,
    pub(crate) status: String,
    pub(crate) service_id: String,
}

/// Parses `/usr/sbin/scutil --nc list` strictly.
pub(crate) fn parse_nc_list(output: &str) -> Result<Vec<NcListEntry>, String> {
    let mut lines = output.lines().filter(|line| !line.trim().is_empty());
    let Some(header) = lines.next() else {
        return Err("empty scutil --nc list output".into());
    };
    if !header
        .trim_start()
        .starts_with("Available network connection services")
    {
        return Err("missing scutil --nc list header".into());
    }

    let mut entries = Vec::new();
    let mut seen_ids = BTreeSet::new();
    for line in lines {
        let (enabled, rest) = if let Some(after) = line.strip_prefix('*') {
            (true, after.trim_start())
        } else if let Some(after) = line.strip_prefix(' ') {
            (false, after.trim_start())
        } else {
            return Err("unexpected service flag prefix".into());
        };
        let Some(after_open) = rest.strip_prefix('(') else {
            return Err("missing service status parenthesis".into());
        };
        let Some((status, after_close)) = after_open.split_once(')') else {
            return Err("unclosed service status parenthesis".into());
        };
        if status.is_empty() || !status.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err("malformed service status token".into());
        }
        let after_status = after_close.trim_start();
        let Some((service_id, trailing)) = split_first_token(after_status) else {
            return Err("missing service id or description".into());
        };
        if trailing.trim().is_empty() {
            return Err("missing service description".into());
        }
        if !valid_service_id(service_id) {
            return Err("invalid service id".into());
        }
        if !seen_ids.insert(service_id.to_owned()) {
            return Err("duplicate service id in scutil --nc list".into());
        }
        entries.push(NcListEntry {
            enabled,
            status: status.to_owned(),
            service_id: service_id.to_owned(),
        });
    }
    Ok(entries)
}

fn split_first_token(s: &str) -> Option<(&str, &str)> {
    let idx = s.find(|c: char| c.is_ascii_whitespace())?;
    let (head, tail) = s.split_at(idx);
    (!head.is_empty()).then_some((head, tail))
}

/// Structured representation of Apple `scutil` dictionary/array output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScValue {
    Scalar(String),
    Dict(BTreeMap<String, ScValue>),
    Array(Vec<ScValue>),
}

/// Parses one `scutil` `show <key>` output into a dictionary, or `Ok(None)` for `No such key`.
pub(crate) fn parse_scutil_dict(output: &str) -> Result<Option<BTreeMap<String, ScValue>>, String> {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let Some(&first) = lines.first() else {
        return Err("empty scutil output".into());
    };
    if first == "No such key" && lines.len() == 1 {
        return Ok(None);
    }
    let mut index = 0;
    let dict = parse_dict_at(&lines, &mut index, 0)?;
    if index != lines.len() {
        return Err("trailing content after scutil dictionary".into());
    }
    Ok(Some(dict))
}

fn parse_dict_body(
    lines: &[&str],
    index: &mut usize,
    depth: usize,
) -> Result<BTreeMap<String, ScValue>, String> {
    if depth >= MAX_SCUTIL_DEPTH {
        return Err("scutil dictionary nesting limit exceeded".into());
    }
    let mut map = BTreeMap::new();
    while let Some(&line) = lines.get(*index) {
        if line == "}" {
            *index += 1;
            return Ok(map);
        }
        let Some((key, val_raw)) = split_scutil_kv(line) else {
            return Err("malformed scutil dictionary entry".into());
        };
        if key.is_empty() {
            return Err("empty scutil dictionary key".into());
        }
        let value = parse_scutil_value(val_raw, lines, index, depth + 1)?;
        if map.insert(key.to_owned(), value).is_some() {
            return Err("duplicate key in scutil dictionary".into());
        }
    }
    Err("unclosed scutil dictionary".into())
}

fn parse_dict_at(
    lines: &[&str],
    index: &mut usize,
    depth: usize,
) -> Result<BTreeMap<String, ScValue>, String> {
    let Some(&header) = lines.get(*index) else {
        return Err("unexpected end of scutil dictionary".into());
    };
    if header == "<dictionary> {}" {
        *index += 1;
        return Ok(BTreeMap::new());
    }
    if header != "<dictionary> {" {
        return Err("expected <dictionary> {".into());
    }
    *index += 1;
    parse_dict_body(lines, index, depth)
}

fn parse_array_body(
    lines: &[&str],
    index: &mut usize,
    depth: usize,
) -> Result<Vec<ScValue>, String> {
    if depth >= MAX_SCUTIL_DEPTH {
        return Err("scutil array nesting limit exceeded".into());
    }
    let mut items = Vec::new();
    while let Some(&line) = lines.get(*index) {
        if line == "}" {
            *index += 1;
            return Ok(items);
        }
        let Some((idx_str, val_raw)) = split_scutil_kv(line) else {
            return Err("malformed scutil array entry".into());
        };
        if idx_str.parse::<usize>().is_err() {
            return Err("non-numeric scutil array index".into());
        }
        let value = parse_scutil_value(val_raw, lines, index, depth + 1)?;
        items.push(value);
    }
    Err("unclosed scutil array".into())
}

fn parse_scutil_value(
    val_raw: &str,
    lines: &[&str],
    index: &mut usize,
    depth: usize,
) -> Result<ScValue, String> {
    match val_raw {
        "<dictionary> {}" => {
            *index += 1;
            Ok(ScValue::Dict(BTreeMap::new()))
        }
        "<dictionary> {" => {
            *index += 1;
            parse_dict_body(lines, index, depth).map(ScValue::Dict)
        }
        "<array> {}" => {
            *index += 1;
            Ok(ScValue::Array(Vec::new()))
        }
        "<array> {" => {
            *index += 1;
            parse_array_body(lines, index, depth).map(ScValue::Array)
        }
        scalar => {
            *index += 1;
            Ok(ScValue::Scalar(scalar.to_owned()))
        }
    }
}

fn split_scutil_kv(line: &str) -> Option<(&str, &str)> {
    if let Some((k, v)) = line.split_once(" : ") {
        Some((k.trim(), v.trim()))
    } else if let Some(k) = line.strip_suffix(" :") {
        Some((k.trim(), ""))
    } else {
        None
    }
}

fn dict_scalar<'a>(dict: &'a BTreeMap<String, ScValue>, key: &str) -> Option<&'a str> {
    match dict.get(key) {
        Some(ScValue::Scalar(val)) => Some(val.as_str()),
        _ => None,
    }
}

/// Checks `Setup:/Network/Service/<id>/Interface` for `Type == VPN` and `SubType == com.wireguard.macos`.
pub(crate) fn is_official_wg_interface(output: &str) -> Result<bool, String> {
    let Some(dict) = parse_scutil_dict(output)? else {
        return Ok(false);
    };
    Ok(dict_scalar(&dict, "Type") == Some(WG_INTERFACE_TYPE)
        && dict_scalar(&dict, "SubType") == Some(WG_INTERFACE_SUBTYPE))
}

/// Checks `Setup:/Network/Service/<id>/VPN` for exact `NEProviderBundleIdentifier == com.wireguard.macos.network-extension`.
pub(crate) fn is_official_wg_vpn(output: &str) -> Result<bool, String> {
    let Some(dict) = parse_scutil_dict(output)? else {
        return Ok(false);
    };
    Ok(dict_scalar(&dict, "NEProviderBundleIdentifier") == Some(WG_PROVIDER_BUNDLE_ID))
}

/// Parsed live state from `/usr/sbin/scutil --nc status <service_id>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NcStatus {
    pub(crate) ipv4: Option<(String, Vec<Ipv4Addr>)>,
    pub(crate) ipv6_interface: Option<String>,
}

/// Parses `/usr/sbin/scutil --nc status <service_id>`.
///
/// Returns `Ok(None)` when the service is in a known non-connected state (`Disconnected`,
/// `Connecting`, `Disconnecting`, `Invalid`), `Ok(Some(_))` when `Connected` with a valid
/// `Extended Status` dictionary, and `Err` on malformed output.
pub(crate) fn parse_nc_status(output: &str) -> Result<Option<NcStatus>, String> {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let Some(&state) = lines.first() else {
        return Err("empty scutil --nc status output".into());
    };
    match state {
        "Disconnected" | "Connecting" | "Disconnecting" | "Invalid" => return Ok(None),
        "Connected" => {}
        _ => return Err("unexpected scutil --nc status state line".into()),
    }
    let Some(&ext_header) = lines.get(1) else {
        return Err("missing Extended Status block".into());
    };
    let rest_header = ext_header
        .strip_prefix("Extended Status")
        .map(str::trim_start)
        .map(|s| s.strip_prefix(':').map_or(s, str::trim_start))
        .ok_or_else(|| "missing Extended Status prefix".to_owned())?;
    let mut synthetic = Vec::with_capacity(lines.len().saturating_sub(1));
    synthetic.push(rest_header);
    synthetic.extend_from_slice(&lines[2..]);

    let mut index = 0;
    let ext = parse_dict_at(&synthetic, &mut index, 0)?;
    if index != synthetic.len() {
        return Err("trailing content after Extended Status dictionary".into());
    }

    let ipv4 = match ext.get("IPv4") {
        None => None,
        Some(ScValue::Dict(v4)) => {
            let ifname = dict_scalar(v4, "InterfaceName")
                .ok_or_else(|| "IPv4 status missing InterfaceName".to_owned())?;
            if !valid_utun_name(ifname) {
                return Err("IPv4 status InterfaceName is not a valid utun".into());
            }
            let Some(ScValue::Array(raw_addrs)) = v4.get("Addresses") else {
                return Err("IPv4 status missing Addresses array".into());
            };
            if raw_addrs.is_empty() {
                return Err("IPv4 status Addresses array is empty".into());
            }
            let mut addrs = Vec::with_capacity(raw_addrs.len());
            for item in raw_addrs {
                let ScValue::Scalar(raw) = item else {
                    return Err("IPv4 status Addresses contains non-scalar entry".into());
                };
                let parsed: Ipv4Addr = raw
                    .parse()
                    .map_err(|_| "IPv4 status Addresses contains invalid IPv4".to_owned())?;
                addrs.push(parsed);
            }
            Some((ifname.to_owned(), addrs))
        }
        Some(_) => return Err("IPv4 status is not a dictionary".into()),
    };

    let ipv6_interface = match ext.get("IPv6") {
        Some(ScValue::Dict(v6)) => dict_scalar(v6, "InterfaceName").map(str::to_owned),
        _ => None,
    };

    Ok(Some(NcStatus {
        ipv4,
        ipv6_interface,
    }))
}

/// Parses `/sbin/route -n get -inet|-inet6 <target>` strictly, returning the egress interface.
///
/// Requires `route to:` matching `expected_target`, a single non-empty `interface:`, and `flags:`
/// containing `UP` and neither `REJECT` nor `BLACKHOLE`.
pub(crate) fn parse_route_get(output: &str, expected_target: IpAddr) -> Result<String, String> {
    let mut route_to: Option<IpAddr> = None;
    let mut interface: Option<String> = None;
    let mut flags_up: Option<bool> = None;

    for raw in output.lines() {
        let line = raw.trim();
        if let Some(val) = line.strip_prefix("route to:") {
            if route_to.is_some() {
                return Err("duplicate route to line".into());
            }
            let ip: IpAddr = val
                .trim()
                .parse()
                .map_err(|_| "malformed route to address".to_owned())?;
            route_to = Some(ip);
        } else if let Some(val) = line.strip_prefix("interface:") {
            if interface.is_some() {
                return Err("duplicate interface line".into());
            }
            let name = val.trim();
            if name.is_empty() || name.chars().any(char::is_whitespace) {
                return Err("malformed interface name".into());
            }
            interface = Some(name.to_owned());
        } else if let Some(val) = line.strip_prefix("flags:") {
            if flags_up.is_some() {
                return Err("duplicate flags line".into());
            }
            let inner = val
                .trim()
                .strip_prefix('<')
                .and_then(|s| s.strip_suffix('>'))
                .ok_or_else(|| "malformed route flags".to_owned())?;
            let tokens: Vec<&str> = inner
                .split(',')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .collect();
            if tokens.iter().any(|t| *t == "REJECT" || *t == "BLACKHOLE") {
                return Err("route is REJECT or BLACKHOLE".into());
            }
            flags_up = Some(tokens.contains(&"UP"));
        }
    }

    match route_to {
        Some(actual) if actual == expected_target => {}
        Some(_) => return Err("route to address does not match target".into()),
        None => return Err("missing route to line".into()),
    }
    if flags_up != Some(true) {
        return Err("route is missing UP flag".into());
    }
    interface.ok_or_else(|| "missing interface line".into())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// Sanitized fixture matching observed macOS 27.2 official WireGuard output shapes.
    pub(crate) const SERVICE_ACTIVE: &str = "11111111-2222-3333-4444-555555555555";
    pub(crate) const SERVICE_DISCONNECTED_A: &str = "AAAAAAAA-BBBB-CCCC-DDDD-111111111111";
    pub(crate) const SERVICE_DISCONNECTED_B: &str = "AAAAAAAA-BBBB-CCCC-DDDD-222222222222";
    pub(crate) const SERVICE_OTHER_VPN: &str = "99999999-8888-7777-6666-555555555555";
    pub(crate) const SERVICE_SECOND_WG: &str = "22222222-3333-4444-5555-666666666666";

    /// The control targets of an agent whose Hub's NATS server is at `ip`.
    pub(crate) fn nats(ip: Ipv4Addr) -> impl Fn() -> Vec<String> + Send + Sync + 'static {
        move || vec![format!("nats://{ip}:4222")]
    }

    pub(crate) fn nc_list_fixture(connected_id: &str) -> String {
        format!(
            "\
Available network connection services in the current set (*=enabled):
* (Connected)      {connected_id} VPN (com.wireguard.macos) \"Orbit\"                         [VPN:com.wireguard.macos]
* (Disconnected)   {SERVICE_DISCONNECTED_A} VPN (com.wireguard.macos) \"Orbit Backup\"                  [VPN:com.wireguard.macos]
* (Disconnected)   {SERVICE_DISCONNECTED_B} VPN (com.wireguard.macos) \"Lab WG\"                        [VPN:com.wireguard.macos]
* (Connected)      {SERVICE_OTHER_VPN} VPN (com.other.vpn) \"Corporate\"                        [VPN:com.other.vpn]
"
        )
    }

    pub(crate) fn setup_wg_interface() -> String {
        "\
<dictionary> {
  SubType : com.wireguard.macos
  Type : VPN
  UserDefinedName : Orbit
}
"
        .into()
    }

    pub(crate) fn setup_other_interface() -> String {
        "\
<dictionary> {
  SubType : com.other.vpn
  Type : VPN
  UserDefinedName : Corporate
}
"
        .into()
    }

    pub(crate) fn setup_wg_vpn() -> String {
        "\
<dictionary> {
  NEProviderBundleIdentifier : com.wireguard.macos.network-extension
  OnDemandEnabled : 0
  ProviderType : packet-tunnel
}
"
        .into()
    }

    pub(crate) fn nc_status_connected(ifname: &str, addr: Ipv4Addr) -> String {
        format!(
            "\
Connected
Extended Status <dictionary> {{
  IPv4 : <dictionary> {{
    Addresses : <array> {{
      0 : {addr}
    }}
    InterfaceName : {ifname}
  }}
}}
"
        )
    }

    pub(crate) fn route_get_fixture(target: IpAddr, ifname: &str, flags: &str) -> String {
        format!(
            "\
   route to: {target}
destination: {target}
    gateway: 10.200.0.1
  interface: {ifname}
      flags: <{flags}>
 recvpipe  sendpipe  ssthresh  rtt,msec    rttvar  hopcount      mtu     expire
       0         0         0         0         0         0      1420         0
"
        )
    }

    pub(crate) struct FakeProbeState {
        pub(crate) interfaces: Result<Vec<InterfaceAddr>, String>,
        pub(crate) nc_list: Result<String, String>,
        pub(crate) setup: HashMap<(String, String), Result<String, String>>,
        pub(crate) nc_status: HashMap<String, Result<String, String>>,
        pub(crate) resolved: HashMap<(String, u16), Result<Vec<IpAddr>, String>>,
        pub(crate) routes: HashMap<IpAddr, Result<String, String>>,
    }

    impl Default for FakeProbeState {
        fn default() -> Self {
            Self {
                interfaces: Ok(Vec::new()),
                nc_list: Ok(
                    "Available network connection services in the current set (*=enabled):\n"
                        .into(),
                ),
                setup: HashMap::new(),
                nc_status: HashMap::new(),
                resolved: HashMap::new(),
                routes: HashMap::new(),
            }
        }
    }

    pub(crate) struct FakeProbe {
        pub(crate) state: Mutex<FakeProbeState>,
        pub(crate) scutil_calls: AtomicUsize,
        pub(crate) route_calls: AtomicUsize,
        pub(crate) interface_calls: AtomicUsize,
    }

    impl FakeProbe {
        pub(crate) fn healthy(listen: Ipv4Addr, utun: &str, control_ip: Ipv4Addr) -> Self {
            let mut state = FakeProbeState {
                interfaces: Ok(vec![
                    InterfaceAddr {
                        name: "en0".into(),
                        addr: Ipv4Addr::new(192, 168, 1, 20),
                        up: true,
                        point_to_point: false,
                    },
                    // Extra utuns as observed on macOS (7 utuns total on nick).
                    InterfaceAddr {
                        name: "utun0".into(),
                        addr: Ipv4Addr::new(169, 254, 10, 1),
                        up: true,
                        point_to_point: true,
                    },
                    InterfaceAddr {
                        name: "utun1".into(),
                        addr: Ipv4Addr::new(10, 250, 0, 2),
                        up: true,
                        point_to_point: true,
                    },
                    InterfaceAddr {
                        name: utun.into(),
                        addr: listen,
                        up: true,
                        point_to_point: true,
                    },
                ]),
                nc_list: Ok(nc_list_fixture(SERVICE_ACTIVE)),
                ..FakeProbeState::default()
            };
            state.setup.insert(
                (SERVICE_ACTIVE.into(), "Interface".into()),
                Ok(setup_wg_interface()),
            );
            state
                .setup
                .insert((SERVICE_ACTIVE.into(), "VPN".into()), Ok(setup_wg_vpn()));
            state.setup.insert(
                (SERVICE_OTHER_VPN.into(), "Interface".into()),
                Ok(setup_other_interface()),
            );
            state
                .nc_status
                .insert(SERVICE_ACTIVE.into(), Ok(nc_status_connected(utun, listen)));
            state.routes.insert(
                IpAddr::V4(control_ip),
                Ok(route_get_fixture(
                    IpAddr::V4(control_ip),
                    utun,
                    "UP,GATEWAY,HOST,DONE,WASCLONED,IFSCOPE,IFREF",
                )),
            );
            Self {
                state: Mutex::new(state),
                scutil_calls: AtomicUsize::new(0),
                route_calls: AtomicUsize::new(0),
                interface_calls: AtomicUsize::new(0),
            }
        }
    }

    impl HostProbe for FakeProbe {
        fn interfaces(&self) -> Result<Vec<InterfaceAddr>, String> {
            self.interface_calls.fetch_add(1, Ordering::SeqCst);
            self.state.lock().unwrap().interfaces.clone()
        }

        fn scutil_nc_list(&self) -> Result<String, String> {
            self.scutil_calls.fetch_add(1, Ordering::SeqCst);
            self.state.lock().unwrap().nc_list.clone()
        }

        fn scutil_show_setup(&self, service_id: &str, leaf: &str) -> Result<String, String> {
            self.scutil_calls.fetch_add(1, Ordering::SeqCst);
            self.state
                .lock()
                .unwrap()
                .setup
                .get(&(service_id.to_owned(), leaf.to_owned()))
                .cloned()
                .unwrap_or_else(|| Ok("  No such key\n".into()))
        }

        fn scutil_nc_status(&self, service_id: &str) -> Result<String, String> {
            self.scutil_calls.fetch_add(1, Ordering::SeqCst);
            self.state
                .lock()
                .unwrap()
                .nc_status
                .get(service_id)
                .cloned()
                .unwrap_or_else(|| Ok("Disconnected\n".into()))
        }

        fn resolve_host(&self, host: &str, port: u16) -> Result<Vec<IpAddr>, String> {
            self.state
                .lock()
                .unwrap()
                .resolved
                .get(&(host.to_owned(), port))
                .cloned()
                .unwrap_or_else(|| Err(format!("unknown test host {host}:{port}")))
        }

        fn route_get(&self, target: IpAddr) -> Result<String, String> {
            self.route_calls.fetch_add(1, Ordering::SeqCst);
            self.state
                .lock()
                .unwrap()
                .routes
                .get(&target)
                .cloned()
                .unwrap_or_else(|| Err("route: writing to routing socket: not in table".into()))
        }
    }

    #[test]
    fn parses_real_macos_scutil_and_route_shapes_and_rejects_malformed() {
        let entries = parse_nc_list(&nc_list_fixture(SERVICE_ACTIVE)).unwrap();
        assert_eq!(entries.len(), 4);
        assert!(entries[0].enabled);
        assert_eq!(entries[0].status, "Connected");
        assert_eq!(entries[0].service_id, SERVICE_ACTIVE);
        assert_eq!(entries[1].status, "Disconnected");

        // Disabled service line is parsed with enabled=false.
        let disabled = parse_nc_list(
            "Available network connection services in the current set (*=enabled):\n  (Connected)      11111111-2222-3333-4444-555555555555 VPN (com.wireguard.macos) \"Off\" [VPN:com.wireguard.macos]\n",
        )
        .unwrap();
        assert!(!disabled[0].enabled);

        // Malformed list outputs fail closed.
        for bad in [
            "",
            "no header\n* (Connected) id VPN\n",
            "Available network connection services in the current set (*=enabled):\n! (Connected) ABC VPN\n",
            "Available network connection services in the current set (*=enabled):\n* (Connected) -bad-flag VPN\n",
            "Available network connection services in the current set (*=enabled):\n* (Connected) bad/path VPN\n",
            "Available network connection services in the current set (*=enabled):\n* (Connected) 11111111 VPN \"a\"\n* (Disconnected) 11111111 VPN \"dup\"\n",
        ] {
            assert!(parse_nc_list(bad).is_err(), "accepted {bad:?}");
        }

        // Setup Interface & VPN exact checks (including NEProviderBundleIdentifier vs ProviderBundleIdentifier).
        assert!(is_official_wg_interface(&setup_wg_interface()).unwrap());
        assert!(!is_official_wg_interface(&setup_other_interface()).unwrap());
        assert!(!is_official_wg_interface("  No such key\n").unwrap());
        assert!(is_official_wg_vpn(&setup_wg_vpn()).unwrap());
        assert!(
            !is_official_wg_vpn(
                "<dictionary> {\n  ProviderBundleIdentifier : com.wireguard.macos.network-extension\n}\n"
            )
            .unwrap(),
            "must require NEProviderBundleIdentifier, not ProviderBundleIdentifier"
        );
        assert!(
            !is_official_wg_vpn(
                "<dictionary> {\n  NEProviderBundleIdentifier : com.other.network-extension\n}\n"
            )
            .unwrap()
        );
        // Nested dictionaries/arrays inside VPN dict parse cleanly.
        assert!(
            is_official_wg_vpn(
                "\
<dictionary> {
  NEProviderBundleIdentifier : com.wireguard.macos.network-extension
  OnDemandRules : <array> {
    0 : <dictionary> {
      Action : Connect
    }
  }
  EmptyNote : 
}
"
            )
            .unwrap()
        );
        assert!(parse_scutil_dict("<dictionary> {\n  Type : VPN\n").is_err());
        assert!(
            parse_scutil_dict("<dictionary> {\n  Type : VPN\n  Type : VPN\n}\n").is_err(),
            "duplicate keys rejected"
        );

        // Status text matches sanitized observed macOS shape.
        let status = parse_nc_status(&nc_status_connected("utun7", Ipv4Addr::new(192, 0, 2, 10)))
            .unwrap()
            .unwrap();
        assert_eq!(
            status.ipv4,
            Some(("utun7".into(), vec![Ipv4Addr::new(192, 0, 2, 10)]))
        );
        assert_eq!(parse_nc_status("Disconnected\n").unwrap(), None);
        assert_eq!(parse_nc_status("Connecting\n").unwrap(), None);
        assert_eq!(parse_nc_status("Disconnecting\n").unwrap(), None);
        assert!(parse_nc_status("Connected\n").is_err());
        assert!(
            parse_nc_status(&nc_status_connected("en0", Ipv4Addr::new(10, 200, 0, 6))).is_err(),
            "non-utun InterfaceName rejected"
        );

        // Route parsing matches real macOS flags and rejects REJECT/BLACKHOLE/mismatch.
        let target = IpAddr::V4(Ipv4Addr::new(10, 200, 0, 2));
        let iface = parse_route_get(
            &route_get_fixture(
                target,
                "utun4",
                "UP,GATEWAY,HOST,DONE,WASCLONED,IFSCOPE,IFREF",
            ),
            target,
        )
        .unwrap();
        assert_eq!(iface, "utun4");
        assert!(
            parse_route_get(
                &route_get_fixture(target, "utun4", "UP,REJECT,STATIC"),
                target
            )
            .is_err()
        );
        assert!(
            parse_route_get(
                &route_get_fixture(target, "utun4", "UP,BLACKHOLE,STATIC"),
                target
            )
            .is_err()
        );
        assert!(
            parse_route_get(&route_get_fixture(target, "utun4", "GATEWAY,DONE"), target).is_err()
        );
        assert!(
            parse_route_get(
                &route_get_fixture(IpAddr::V4(Ipv4Addr::new(10, 200, 0, 9)), "utun4", "UP"),
                target
            )
            .is_err()
        );
    }

    #[test]
    fn admits_verified_independent_official_wireguard_and_shares_observation_across_batch() {
        let listen = Ipv4Addr::new(10, 200, 0, 6);
        let control = Ipv4Addr::new(10, 200, 0, 2);
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        let admitter = TunnelAdmitter::with_probe(
            || None,
            nats(control),
            Arc::clone(&probe) as Arc<dyn HostProbe>,
        );

        // Multiple identical or mixed addresses in one batch share ONE observation.
        let results = admitter.check_batch(&[listen, listen, Ipv4Addr::new(192, 168, 1, 20)]);
        assert_eq!(results.get(&listen), Some(&Ok(())));
        assert!(
            results
                .get(&Ipv4Addr::new(192, 168, 1, 20))
                .unwrap()
                .as_ref()
                .unwrap_err()
                .starts_with("conn.listen_unsafe")
        );
        // 1 getifaddrs, 1 nc list + 1 other-vpn Interface (skipped before VPN/status) +
        // 1 active Interface + 1 active VPN + 1 active status = 5 scutil calls, 1 route call.
        assert_eq!(probe.interface_calls.load(Ordering::SeqCst), 1);
        assert_eq!(probe.scutil_calls.load(Ordering::SeqCst), 5);
        assert_eq!(probe.route_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn resolves_hostname_control_endpoint_without_hardcoded_ips() {
        let listen = Ipv4Addr::new(10, 200, 0, 6);
        let control_ip = Ipv4Addr::new(10, 200, 0, 99);
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control_ip));
        probe.state.lock().unwrap().resolved.insert(
            ("hub.internal.test".into(), 4222),
            Ok(vec![IpAddr::V4(control_ip)]),
        );
        let admitter = TunnelAdmitter::with_probe(
            || None,
            || vec!["nats://hub.internal.test:4222".into()],
            Arc::clone(&probe) as Arc<dyn HostProbe>,
        );
        assert_eq!(admitter.check(listen), Ok(()));

        // If a hostname resolves to a second IP routed via en0, fail closed.
        let lan_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5));
        {
            let mut st = probe.state.lock().unwrap();
            st.resolved.insert(
                ("hub.internal.test".into(), 4222),
                Ok(vec![IpAddr::V4(control_ip), lan_ip]),
            );
            st.routes
                .insert(lan_ip, Ok(route_get_fixture(lan_ip, "en0", "UP,GATEWAY")));
        }
        let err = admitter.check(listen).unwrap_err();
        assert!(err.starts_with("conn.listen_unsafe"), "{err}");
    }

    /// Every address that the agent goes to has to be reached through the tunnel. Each is looked at once, and a check asks for them
    /// anew.
    #[test]
    fn every_control_target_must_route_over_the_verified_tunnel() {
        let listen = Ipv4Addr::new(10, 200, 0, 6);
        let [hub, one] = [2, 7].map(|last| Ipv4Addr::new(10, 200, 0, last));
        let six: IpAddr = "fd44::7".parse().unwrap();
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", hub));
        let route = |ip: IpAddr, interface: &str| {
            let fixture = route_get_fixture(ip, interface, "UP,HOST,DONE");
            probe.state.lock().unwrap().routes.insert(ip, Ok(fixture));
        };
        route(one.into(), "utun4");
        route(six, "utun4");
        let targets = Arc::new(Mutex::new(Vec::<String>::new()));
        let now = Arc::clone(&targets);
        let admitter = TunnelAdmitter::with_probe(
            || None,
            move || now.lock().unwrap().clone(),
            Arc::clone(&probe) as Arc<dyn HostProbe>,
        );
        let check = |to: &[&str]| {
            *targets.lock().unwrap() = to.iter().map(|to| (*to).to_owned()).collect();
            admitter.check(listen)
        };

        let error = check(&[]).unwrap_err();
        assert!(error.starts_with("conn.listen_unavailable"), "{error}");
        let all = [
            "http://10.200.0.2:8080",
            "quic://10.200.0.7:4470",
            "10.200.0.7:4471",
            "quic://[fd44::7]:4470",
        ];
        assert_eq!(probe.route_calls.load(Ordering::SeqCst), 0);
        assert_eq!(check(&all), Ok(()));
        assert_eq!(probe.route_calls.load(Ordering::SeqCst), 3, "each once");

        // One that leads elsewhere, that has no route, that is unreadable or that nobody can resolve spoils the rest.
        route(six, "en0");
        let error = check(&all).unwrap_err();
        assert!(error.contains("fd44::7 routes via en0"), "{error}");
        assert_eq!(check(&all[..3]), Ok(()));
        for (bad, code) in [
            ("quic://10.200.0.99:4470", "conn.listen_unavailable"),
            ("quic://127.0.0.1:4470", "conn.listen_unsafe"),
            ("https://elsewhere.test", "conn.listen_unavailable"),
            ("", "conn.listen_unavailable"),
            (
                "https://user:synthetic-hunter2@10.200.0.2",
                "conn.listen_unavailable",
            ),
            ("10.200.0.2:4470,10.200.0.7:4470", "conn.listen_unavailable"),
        ] {
            let error = check(&[all[0], bad]).unwrap_err();
            assert!(error.starts_with(code), "{bad}: {error}");
            assert!(!error.contains("synthetic"), "{error}");
        }
    }

    #[test]
    fn managed_tunnel_never_falls_through_on_mismatch_and_runs_zero_subprocesses() {
        let listen = Ipv4Addr::new(10, 200, 0, 6);
        let control = Ipv4Addr::new(10, 200, 0, 2);
        // Even though independent WireGuard is fully healthy on utun4, managed says utun9!
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        let admitter = TunnelAdmitter::with_probe(
            || Some("utun9".into()),
            nats(control),
            Arc::clone(&probe) as Arc<dyn HostProbe>,
        );
        let err = admitter.check(listen).unwrap_err();
        assert!(err.starts_with("conn.listen_unsafe"), "{err}");
        assert!(err.contains("utun4") && err.contains("utun9"), "{err}");
        assert_eq!(probe.scutil_calls.load(Ordering::SeqCst), 0);
        assert_eq!(probe.route_calls.load(Ordering::SeqCst), 0);

        // Managed interface matching succeeds with zero subprocesses.
        let matching = TunnelAdmitter::with_probe(
            || Some("utun4".into()),
            || panic!("the managed tunnel needs no control target"),
            Arc::clone(&probe) as Arc<dyn HostProbe>,
        );
        assert_eq!(matching.check(listen), Ok(()));
        assert_eq!(probe.scutil_calls.load(Ordering::SeqCst), 0);
        assert_eq!(probe.route_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn rejects_wrong_absent_stale_duplicate_unrelated_and_route_mismatched_evidence() {
        let listen = Ipv4Addr::new(10, 200, 0, 6);
        let control = Ipv4Addr::new(10, 200, 0, 2);
        let make = |probe: Arc<FakeProbe>| {
            TunnelAdmitter::with_probe(|| None, nats(control), probe as Arc<dyn HostProbe>)
        };

        // 1. Address absent from host interfaces: fails closed with zero subprocesses.
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        probe
            .state
            .lock()
            .unwrap()
            .interfaces
            .as_mut()
            .unwrap()
            .retain(|i| i.addr != listen);
        let err = make(Arc::clone(&probe)).check(listen).unwrap_err();
        assert!(err.starts_with("conn.listen_unavailable"), "{err}");
        assert_eq!(probe.scutil_calls.load(Ordering::SeqCst), 0);

        // 2. Duplicate interface owners for `listen` (`utun4` + `utun5`).
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        probe
            .state
            .lock()
            .unwrap()
            .interfaces
            .as_mut()
            .unwrap()
            .push(InterfaceAddr {
                name: "utun5".into(),
                addr: listen,
                up: true,
                point_to_point: true,
            });
        let err = make(Arc::clone(&probe)).check(listen).unwrap_err();
        assert!(err.starts_with("conn.listen_unsafe"), "{err}");
        assert_eq!(probe.scutil_calls.load(Ordering::SeqCst), 0);

        // 3. Stale/down utun interface (`up: false`).
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        probe
            .state
            .lock()
            .unwrap()
            .interfaces
            .as_mut()
            .unwrap()
            .iter_mut()
            .find(|i| i.addr == listen)
            .unwrap()
            .up = false;
        let err = make(Arc::clone(&probe)).check(listen).unwrap_err();
        assert!(err.starts_with("conn.listen_unavailable"), "{err}");
        assert_eq!(probe.scutil_calls.load(Ordering::SeqCst), 0);

        // 4. Non-point-to-point interface (`point_to_point: false`).
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        probe
            .state
            .lock()
            .unwrap()
            .interfaces
            .as_mut()
            .unwrap()
            .iter_mut()
            .find(|i| i.addr == listen)
            .unwrap()
            .point_to_point = false;
        let err = make(Arc::clone(&probe)).check(listen).unwrap_err();
        assert!(err.starts_with("conn.listen_unsafe"), "{err}");
        assert_eq!(probe.scutil_calls.load(Ordering::SeqCst), 0);

        // 5. Disconnected WireGuard providers only (no connected official provider).
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        probe.state.lock().unwrap().nc_list = Ok(format!(
            "Available network connection services in the current set (*=enabled):\n\
             * (Disconnected)   {SERVICE_DISCONNECTED_A} VPN (com.wireguard.macos) \"Orbit\" [VPN:com.wireguard.macos]\n"
        ));
        let err = make(probe).check(listen).unwrap_err();
        assert!(err.starts_with("conn.listen_unavailable"), "{err}");

        // 6. Wrong NEProviderBundleIdentifier (unrelated VPN spoofing SubType or missing NE key).
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        probe.state.lock().unwrap().setup.insert(
            (SERVICE_ACTIVE.into(), "VPN".into()),
            Ok("<dictionary> {\n  ProviderBundleIdentifier : com.wireguard.macos.network-extension\n}\n".into()),
        );
        let err = make(probe).check(listen).unwrap_err();
        assert!(err.starts_with("conn.listen_unavailable"), "{err}");

        // 7. Duplicate connected official WireGuard services claiming the same utun/address.
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        {
            let mut st = probe.state.lock().unwrap();
            st.nc_list = Ok(format!(
                "Available network connection services in the current set (*=enabled):\n\
                 * (Connected)      {SERVICE_ACTIVE} VPN (com.wireguard.macos) \"Orbit 1\" [VPN:com.wireguard.macos]\n\
                 * (Connected)      {SERVICE_SECOND_WG} VPN (com.wireguard.macos) \"Orbit 2\" [VPN:com.wireguard.macos]\n"
            ));
            st.setup.insert(
                (SERVICE_SECOND_WG.into(), "Interface".into()),
                Ok(setup_wg_interface()),
            );
            st.setup
                .insert((SERVICE_SECOND_WG.into(), "VPN".into()), Ok(setup_wg_vpn()));
            st.nc_status.insert(
                SERVICE_SECOND_WG.into(),
                Ok(nc_status_connected("utun4", listen)),
            );
        }
        let err = make(probe).check(listen).unwrap_err();
        assert!(err.starts_with("conn.listen_unavailable"), "{err}");

        // 8. Connected service's status reports wrong interface (`utun5` instead of `utun4`).
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        probe.state.lock().unwrap().nc_status.insert(
            SERVICE_ACTIVE.into(),
            Ok(nc_status_connected("utun5", listen)),
        );
        let err = make(probe).check(listen).unwrap_err();
        assert!(err.starts_with("conn.listen_unavailable"), "{err}");

        // 9. Connected service's status reports different IPv4 address.
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        probe.state.lock().unwrap().nc_status.insert(
            SERVICE_ACTIVE.into(),
            Ok(nc_status_connected("utun4", Ipv4Addr::new(10, 200, 0, 99))),
        );
        let err = make(probe).check(listen).unwrap_err();
        assert!(err.starts_with("conn.listen_unavailable"), "{err}");

        // 10. Kernel route toward Orbit Hub exits via a different interface (`en0`).
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        probe.state.lock().unwrap().routes.insert(
            IpAddr::V4(control),
            Ok(route_get_fixture(IpAddr::V4(control), "en0", "UP,GATEWAY")),
        );
        let err = make(probe).check(listen).unwrap_err();
        assert!(err.starts_with("conn.listen_unsafe"), "{err}");

        // 11. Kernel route toward Orbit Hub is REJECT / BLACKHOLE.
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        probe.state.lock().unwrap().routes.insert(
            IpAddr::V4(control),
            Ok(route_get_fixture(
                IpAddr::V4(control),
                "utun4",
                "UP,REJECT,STATIC",
            )),
        );
        let err = make(probe).check(listen).unwrap_err();
        assert!(err.starts_with("conn.listen_unavailable"), "{err}");

        // 12. Wildcard / loopback / public / CGNAT addresses rejected with zero probe calls.
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        for unsafe_addr in [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::BROADCAST,
            Ipv4Addr::new(169, 254, 1, 1),
            Ipv4Addr::new(100, 64, 0, 1),
            Ipv4Addr::new(8, 8, 8, 8),
        ] {
            let err = make(Arc::clone(&probe)).check(unsafe_addr).unwrap_err();
            assert!(
                err.starts_with("conn.listen_unsafe"),
                "{unsafe_addr}: {err}"
            );
        }
        assert_eq!(probe.interface_calls.load(Ordering::SeqCst), 0);
        assert_eq!(probe.scutil_calls.load(Ordering::SeqCst), 0);
        assert_eq!(probe.route_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn handles_seven_utuns_two_disconnected_providers_separate_wg_and_split_owners() {
        let listen = Ipv4Addr::new(10, 200, 0, 6);
        let control = Ipv4Addr::new(10, 200, 0, 2);
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        {
            let mut st = probe.state.lock().unwrap();
            // 7 utun interfaces total (utun0..=utun6) plus en0, mirroring nick macOS 27.2.
            st.interfaces = Ok(vec![
                InterfaceAddr {
                    name: "en0".into(),
                    addr: Ipv4Addr::new(192, 168, 1, 20),
                    up: true,
                    point_to_point: false,
                },
                InterfaceAddr {
                    name: "utun0".into(),
                    addr: Ipv4Addr::new(169, 254, 10, 1),
                    up: true,
                    point_to_point: true,
                },
                InterfaceAddr {
                    name: "utun1".into(),
                    addr: Ipv4Addr::new(169, 254, 10, 2),
                    up: true,
                    point_to_point: true,
                },
                InterfaceAddr {
                    name: "utun2".into(),
                    addr: Ipv4Addr::new(169, 254, 10, 3),
                    up: true,
                    point_to_point: true,
                },
                InterfaceAddr {
                    name: "utun3".into(),
                    addr: Ipv4Addr::new(10, 250, 0, 3),
                    up: true,
                    point_to_point: true,
                },
                InterfaceAddr {
                    name: "utun4".into(),
                    addr: listen,
                    up: true,
                    point_to_point: true,
                },
                InterfaceAddr {
                    name: "utun5".into(),
                    addr: Ipv4Addr::new(10, 201, 0, 9),
                    up: true,
                    point_to_point: true,
                },
                InterfaceAddr {
                    name: "utun6".into(),
                    addr: Ipv4Addr::new(169, 254, 10, 6),
                    up: true,
                    point_to_point: true,
                },
            ]);
            // Add a second unrelated connected official WireGuard service on utun5 (different network).
            st.nc_list = Ok(format!(
                "Available network connection services in the current set (*=enabled):\n\
                 * (Connected)      {SERVICE_ACTIVE} VPN (com.wireguard.macos) \"Orbit\"                         [VPN:com.wireguard.macos]\n\
                 * (Disconnected)   {SERVICE_DISCONNECTED_A} VPN (com.wireguard.macos) \"Orbit Old\"                     [VPN:com.wireguard.macos]\n\
                 * (Disconnected)   {SERVICE_DISCONNECTED_B} VPN (com.wireguard.macos) \"Lab\"                           [VPN:com.wireguard.macos]\n\
                 * (Connected)      {SERVICE_SECOND_WG} VPN (com.wireguard.macos) \"Work\"                          [VPN:com.wireguard.macos]\n"
            ));
            st.setup.insert(
                (SERVICE_SECOND_WG.into(), "Interface".into()),
                Ok(setup_wg_interface()),
            );
            st.setup
                .insert((SERVICE_SECOND_WG.into(), "VPN".into()), Ok(setup_wg_vpn()));
            st.nc_status.insert(
                SERVICE_SECOND_WG.into(),
                Ok(nc_status_connected("utun5", Ipv4Addr::new(10, 201, 0, 9))),
            );
        }
        let admitter = TunnelAdmitter::with_probe(
            || None,
            nats(control),
            Arc::clone(&probe) as Arc<dyn HostProbe>,
        );
        // Unique owner on utun4 with matching control route succeeds; utun5 fails route check!
        assert_eq!(admitter.check(listen), Ok(()));
        let other_err = admitter.check(Ipv4Addr::new(10, 201, 0, 9)).unwrap_err();
        assert!(other_err.starts_with("conn.listen_unsafe"), "{other_err}");

        // Split ownership: SERVICE_SECOND_WG claims utun4 (via IPv6) while SERVICE_ACTIVE claims listen on utun5.
        {
            let mut st = probe.state.lock().unwrap();
            st.nc_status.insert(
                SERVICE_ACTIVE.into(),
                Ok(nc_status_connected("utun5", listen)),
            );
            st.nc_status.insert(
                SERVICE_SECOND_WG.into(),
                Ok(
                    "Connected\nExtended Status <dictionary> {\n  IPv6 : <dictionary> {\n    InterfaceName : utun4\n  }\n}\n"
                        .into(),
                ),
            );
        }
        let split_err = admitter.check(listen).unwrap_err();
        assert!(split_err.starts_with("conn.listen_unsafe"), "{split_err}");
    }

    #[test]
    fn parses_control_endpoints_and_never_leaks_scutil_profile_contents() {
        assert_eq!(
            parse_control_endpoint("nats://10.200.0.2:4222").unwrap(),
            ControlTarget::Ip(IpAddr::V4(Ipv4Addr::new(10, 200, 0, 2)))
        );
        assert_eq!(
            parse_control_endpoint("tls://[fd44::2]:4222").unwrap(),
            ControlTarget::Ip("fd44::2".parse().unwrap())
        );
        assert_eq!(
            parse_control_endpoint("nats://hub.orbit").unwrap(),
            ControlTarget::Host {
                host: "hub.orbit".into(),
                port: 4222,
            }
        );
        let host = |host: &str, port| ControlTarget::Host {
            host: host.into(),
            port,
        };
        for (text, target) in [
            ("http://hub.orbit", host("hub.orbit", 80)),
            ("https://hub.orbit/", host("hub.orbit", 443)),
            ("https://hub.orbit:8443", host("hub.orbit", 8443)),
            (
                "http://10.200.0.2:8080",
                ControlTarget::Ip("10.200.0.2".parse().unwrap()),
            ),
            (
                "https://[fd44::2]",
                ControlTarget::Ip("fd44::2".parse().unwrap()),
            ),
            (
                "quic://10.200.0.2:4470",
                ControlTarget::Ip("10.200.0.2".parse().unwrap()),
            ),
            (
                "quic://[fd44::2]:4470",
                ControlTarget::Ip("fd44::2".parse().unwrap()),
            ),
            ("quic://bus.orbit:4470", host("bus.orbit", 4470)),
            ("bus.orbit:4470", host("bus.orbit", 4470)),
            (
                "10.200.0.2:4470",
                ControlTarget::Ip("10.200.0.2".parse().unwrap()),
            ),
            (
                "[fd44::2]:4470",
                ControlTarget::Ip("fd44::2".parse().unwrap()),
            ),
        ] {
            assert_eq!(parse_control_endpoint(text), Ok(target), "{text}");
        }
        for bad in [
            "",
            "  ",
            "nats://10.200.0.2:4222,nats://10.200.0.3:4222",
            "10.200.0.2:4470,10.200.0.3:4470",
            "://bad",
            "nats://",
            "nats://user:synthetic-hunter2@10.200.0.2:4222",
            "https://user:synthetic-hunter2@hub.orbit",
            "quic://synthetic-hunter2@10.200.0.2:4470",
            "https://hub.orbit/synthetic-hunter2",
            "https://hub.orbit?token=synthetic-hunter2",
            "ftp://10.200.0.2:21",
            "quic://10.200.0.2",
            "10.200.0.2",
            "fd44::2",
            "fd44::2:4470",
            "[fd44::2",
            "[hub]:4470",
            "quic://10.200.0.2:0",
            "https://hub.orbit:",
            "https://hub.orbit:+443",
            "https://hub.orbit:65536",
        ] {
            let refused = parse_control_endpoint(bad).expect_err(bad);
            assert!(!refused.contains("synthetic"), "{refused}");
        }

        // Loopback or self-IP control target is refused even when route_get would match.
        let listen = Ipv4Addr::new(10, 200, 0, 6);
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", listen));
        let self_admitter = TunnelAdmitter::with_probe(
            || None,
            nats(listen),
            Arc::clone(&probe) as Arc<dyn HostProbe>,
        );
        assert!(
            self_admitter
                .check(listen)
                .unwrap_err()
                .starts_with("conn.listen_unsafe")
        );

        // Secret-like profile text in malformed scutil output must never appear in errors.
        let secret = "PRIVATE_KEY_SUPER_SECRET_MATERIAL_9999";
        probe.state.lock().unwrap().setup.insert(
            (SERVICE_ACTIVE.into(), "VPN".into()),
            Ok(format!("malformed {secret}\n")),
        );
        let control = Ipv4Addr::new(10, 200, 0, 2);
        let admitter =
            TunnelAdmitter::with_probe(|| None, nats(control), probe as Arc<dyn HostProbe>);
        let err = admitter.check(listen).unwrap_err();
        assert!(err.starts_with("conn.listen_unavailable"), "{err}");
        assert!(!err.contains(secret), "leaked profile contents: {err}");

        // run_bounded clears environment and omits stderr when include_redacted_stderr is false.
        let env_out = run_bounded("/usr/bin/env", &[], None, false).unwrap();
        assert!(env_out.trim().is_empty());
        let err = run_bounded(
            "/bin/sh",
            &["-c", "echo SECRET_STDERR_TOKEN >&2; exit 1"],
            None,
            false,
        )
        .unwrap_err();
        assert!(!err.contains("SECRET_STDERR_TOKEN"), "{err}");
    }

    #[test]
    fn parses_empty_match_all_dns_scalar_while_refusing_empty_owner_interface_or_address() {
        // Exact cleared-env `scutil --nc status` shape observed on macOS 27.2, including an
        // unrelated DNSSupplementalMatchDomains array containing the empty match-all line `      0 : `.
        let status_with_empty_dns = "\
Connected
Extended Status <dictionary> {
  DNS : <dictionary> {
    ServerAddresses : <array> {
      0 : 192.0.2.1
    }
    SupplementalMatchDomains : <array> {
      0 : 
    }
  }
  DNSSupplementalMatchDomains : <array> {
      0 : 
  }
  IPv4 : <dictionary> {
    Addresses : <array> {
      0 : 192.0.2.10
    }
    InterfaceName : utun7
  }
}
";
        let parsed = parse_nc_status(status_with_empty_dns)
            .expect("empty match-all DNS scalar parses cleanly")
            .expect("Connected status");
        assert_eq!(
            parsed.ipv4,
            Some(("utun7".into(), vec![Ipv4Addr::new(192, 0, 2, 10)]))
        );

        // End-to-end admission accepts this exact status shape when all evidence matches.
        let listen = Ipv4Addr::new(10, 200, 0, 6);
        let control = Ipv4Addr::new(10, 200, 0, 2);
        let probe = Arc::new(FakeProbe::healthy(listen, "utun4", control));
        probe.state.lock().unwrap().nc_status.insert(
            SERVICE_ACTIVE.into(),
            Ok(format!(
                "\
Connected
Extended Status <dictionary> {{
  DNSSupplementalMatchDomains : <array> {{
      0 : 
  }}
  IPv4 : <dictionary> {{
    Addresses : <array> {{
      0 : {listen}
    }}
    InterfaceName : utun4
  }}
}}
"
            )),
        );
        let admitter = TunnelAdmitter::with_probe(
            || None,
            nats(control),
            Arc::clone(&probe) as Arc<dyn HostProbe>,
        );
        assert_eq!(admitter.check(listen), Ok(()));

        // Empty IPv4.InterfaceName, empty IPv4.Addresses entry, or empty Setup owner fields MUST fail closed.
        let empty_iface = "\
Connected
Extended Status <dictionary> {
  IPv4 : <dictionary> {
    Addresses : <array> {
      0 : 192.0.2.10
    }
    InterfaceName : 
  }
}
";
        assert!(parse_nc_status(empty_iface).is_err());

        let empty_addr = "\
Connected
Extended Status <dictionary> {
  IPv4 : <dictionary> {
    Addresses : <array> {
      0 : 
    }
    InterfaceName : utun7
  }
}
";
        assert!(parse_nc_status(empty_addr).is_err());

        assert!(
            !is_official_wg_interface("<dictionary> {\n  SubType : \n  Type : VPN\n}\n").unwrap()
        );
        assert!(
            !is_official_wg_vpn("<dictionary> {\n  NEProviderBundleIdentifier : \n}\n").unwrap()
        );
    }
}
