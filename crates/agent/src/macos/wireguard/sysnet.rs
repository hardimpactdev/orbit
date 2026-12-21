//! The host network setup of a tunnel: addresses, MTU, routes and DNS, through Apple's own tools only.
//!
//! The plan is plain data, so its commands, their order, the rollback after a failed step and the teardown are all
//! tested without root and without touching the host's network.

use std::collections::BTreeSet;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::config::{DnsConfig, WgConfig};
use super::routes::{Cidr, RouteTable};

pub const IFCONFIG: &str = "/sbin/ifconfig";
pub const ROUTE: &str = "/sbin/route";
pub const SCUTIL: &str = "/usr/sbin/scutil";

/// The prefix of the DynamicStore services the agent owns. Nothing else on the Mac uses it.
const DNS_SERVICE_PREFIX: &str = "orbit-wg-";

/// Time limit for one host networking command (`ifconfig`, `route`, `scutil`).
const SYSNET_COMMAND_LIMIT: Duration = Duration::from_secs(15);

/// Maximum stdout or stderr captured from one host networking command.
const SYSNET_OUTPUT_LIMIT: usize = 1024 * 1024;

/// One system command: an absolute program path, its arguments and optional standard input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysCommand {
    pub program: &'static str,
    pub args: Vec<String>,
    pub stdin: Option<String>,
}

impl SysCommand {
    fn new(program: &'static str, args: &[&str]) -> Self {
        Self {
            program,
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            stdin: None,
        }
    }

    fn scutil(script: String) -> Self {
        Self {
            program: SCUTIL,
            args: Vec::new(),
            stdin: Some(script),
        }
    }
}

impl fmt::Display for SysCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.program)?;
        for arg in &self.args {
            write!(f, " {arg}")?;
        }
        Ok(())
    }
}

/// Runs system commands. The real one spawns them; tests record them.
pub trait SysNet: Send + Sync + fmt::Debug {
    /// Runs `cmd` and returns its standard output, or an error naming the command.
    fn run(&self, cmd: &SysCommand) -> Result<String, String>;
}

/// Spawns the commands via `orbit-command`, with an empty environment, mandatory timeout, and bounded output.
#[derive(Debug, Default)]
pub struct HostSysNet;

impl SysNet for HostSysNet {
    fn run(&self, cmd: &SysCommand) -> Result<String, String> {
        let mut command = orbit_command::BoundedCommand::new(cmd.program, SYSNET_COMMAND_LIMIT);
        command
            .args(&cmd.args)
            .env_clear()
            .output_limit(SYSNET_OUTPUT_LIMIT)
            .on_overflow(orbit_command::Overflow::Kill);
        if let Some(input) = &cmd.stdin {
            command.stdin(input.as_bytes());
        }
        match command.run() {
            Ok(out) if out.success() => Ok(out.stdout_lossy()),
            Ok(out) => {
                let stderr = orbit_redact::redact_tail(&out.stderr_lossy(), 5);
                if stderr.is_empty() {
                    Err(format!("{cmd}: exited with {}", out.status))
                } else {
                    Err(format!("{cmd}: exited with {}: {stderr}", out.status))
                }
            }
            Err(orbit_command::Error::TimedOut(partial)) => {
                let stderr = orbit_redact::redact_tail(&partial.stderr_lossy(), 5);
                if stderr.is_empty() {
                    Err(format!(
                        "{cmd}: timed out after {}s",
                        SYSNET_COMMAND_LIMIT.as_secs()
                    ))
                } else {
                    Err(format!(
                        "{cmd}: timed out after {}s: {stderr}",
                        SYSNET_COMMAND_LIMIT.as_secs()
                    ))
                }
            }
            Err(err) => Err(format!("{cmd}: {err}")),
        }
    }
}

/// Recovery commands when a `route add` hits a leftover route (`EEXIST`): try an atomic `route change`
/// first, and if incompatible route flags reject `change`, delete the conflicting destination and retry `add`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteReplace {
    pub change: SysCommand,
    pub delete_existing: SysCommand,
}

/// One setup step and the command that reverses it. Interface addresses and the MTU need no undo: they go with the
/// interface when its socket closes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub up: SysCommand,
    pub replace: Option<RouteReplace>,
    pub undo: Option<SysCommand>,
}

/// The DynamicStore key of the tunnel's DNS settings.
pub fn dns_key(ifname: &str) -> String {
    format!("State:/Network/Service/{DNS_SERVICE_PREFIX}{ifname}/DNS")
}

/// Directly connected IPv6 prefixes that `ifconfig <ifname> inet6 <addr>/<prefix> alias` installs
/// automatically in the macOS kernel routing table.
fn connected_v6_prefixes(cfg: &WgConfig) -> Vec<Cidr> {
    cfg.interface
        .addresses
        .iter()
        .filter_map(|(ip, prefix)| match ip {
            IpAddr::V6(_) => Cidr::new(*ip, *prefix).ok(),
            IpAddr::V4(_) => None,
        })
        .collect()
}

/// The routes a config installs on the interface via `route add`, in order: `AllowedIPs` of every peer,
/// deduplicated, with default routes split in halves. Host routes to the interface's own addresses and IPv6
/// routes already covered by a directly connected `ifconfig inet6` prefix are skipped so `route add` never
/// fails with `EEXIST`.
pub fn tunnel_routes(cfg: &WgConfig) -> Vec<Cidr> {
    let own: BTreeSet<IpAddr> = cfg.interface.addresses.iter().map(|(ip, _)| *ip).collect();
    let connected_v6 = connected_v6_prefixes(cfg);
    let mut seen = BTreeSet::new();
    let mut routes = Vec::new();
    for cidr in cfg.peers.iter().flat_map(|p| &p.allowed_ips) {
        let host = cidr.prefix == if cidr.is_ipv4() { 32 } else { 128 };
        if host && own.contains(&cidr.addr) {
            continue;
        }
        for half in cidr.split_default() {
            if !half.is_ipv4()
                && connected_v6
                    .iter()
                    .any(|c| c.contains(half.addr) && half.prefix >= c.prefix)
            {
                continue;
            }
            if seen.insert(half.to_string()) {
                routes.push(half);
            }
        }
    }
    routes
}

/// Endpoints the tunnel's own routes would capture, so their UDP traffic would loop into the tunnel. Each gets a
/// host route through the Mac's default gateway, as `wg-quick` adds.
pub fn captured_endpoints(cfg: &WgConfig, endpoints: &[Option<IpAddr>]) -> Vec<IpAddr> {
    let explicit = tunnel_routes(cfg);
    let connected_v6 = connected_v6_prefixes(cfg);
    let table = RouteTable::new([explicit.as_slice(), connected_v6.as_slice()]);
    let mut out: Vec<IpAddr> = endpoints
        .iter()
        .flatten()
        .copied()
        .filter(|ip| table.lookup(*ip).is_some())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn family(ip: IpAddr) -> &'static str {
    if ip.is_ipv4() { "-inet" } else { "-inet6" }
}

/// The setup plan for a tunnel on `ifname`.
///
/// `bypass` holds each captured endpoint with the validated default gateway of its address family, when the Mac has one.
pub fn up_plan(cfg: &WgConfig, ifname: &str, bypass: &[(IpAddr, String)]) -> Vec<Step> {
    let mut steps = Vec::new();
    for (ip, prefix) in &cfg.interface.addresses {
        let up = match ip {
            IpAddr::V4(_) => {
                let addr = format!("{ip}/{prefix}");
                let peer = ip.to_string();
                SysCommand::new(IFCONFIG, &[ifname, "inet", &addr, &peer, "alias"])
            }
            IpAddr::V6(_) => {
                let addr = format!("{ip}/{prefix}");
                SysCommand::new(IFCONFIG, &[ifname, "inet6", &addr, "alias"])
            }
        };
        steps.push(Step {
            up,
            replace: None,
            undo: None,
        });
    }
    let mtu = cfg.interface.mtu.to_string();
    steps.push(Step {
        up: SysCommand::new(IFCONFIG, &[ifname, "mtu", &mtu]),
        replace: None,
        undo: None,
    });
    steps.push(Step {
        up: SysCommand::new(IFCONFIG, &[ifname, "up"]),
        replace: None,
        undo: None,
    });
    for (endpoint, gw) in bypass {
        let fam = family(*endpoint);
        let host = endpoint.to_string();
        steps.push(Step {
            up: SysCommand::new(ROUTE, &["-q", "-n", "add", fam, "-host", &host, gw]),
            replace: Some(RouteReplace {
                change: SysCommand::new(ROUTE, &["-q", "-n", "change", fam, "-host", &host, gw]),
                delete_existing: SysCommand::new(
                    ROUTE,
                    &["-q", "-n", "delete", fam, "-host", &host],
                ),
            }),
            undo: Some(SysCommand::new(
                ROUTE,
                &["-q", "-n", "delete", fam, "-host", &host, gw],
            )),
        });
    }
    for cidr in tunnel_routes(cfg) {
        let fam = family(cidr.addr);
        let net = cidr.to_string();
        steps.push(Step {
            up: SysCommand::new(ROUTE, &["-q", "-n", "add", fam, &net, "-interface", ifname]),
            replace: Some(RouteReplace {
                change: SysCommand::new(
                    ROUTE,
                    &["-q", "-n", "change", fam, &net, "-interface", ifname],
                ),
                delete_existing: SysCommand::new(ROUTE, &["-q", "-n", "delete", fam, &net]),
            }),
            undo: Some(SysCommand::new(
                ROUTE,
                &["-q", "-n", "delete", fam, &net, "-interface", ifname],
            )),
        });
    }
    if let Some(script) = dns_script(&cfg.interface.dns, ifname) {
        steps.push(Step {
            up: SysCommand::scutil(script),
            replace: None,
            undo: Some(SysCommand::scutil(format!(
                "remove {}\nquit\n",
                dns_key(ifname)
            ))),
        });
    }
    steps
}

/// The `scutil` script that publishes the tunnel's resolver.
///
/// The resolver is supplemental: its search domains go to the tunnel's servers and every other name keeps the Mac's
/// resolver, as Orbit's split DNS works on Linux nodes. A config without domains sends every name to the tunnel's
/// servers through the empty match domain, as `wg-quick` would.
fn dns_script(dns: &DnsConfig, ifname: &str) -> Option<String> {
    if dns.servers.is_empty() {
        return None;
    }
    let servers: Vec<String> = dns.servers.iter().map(ToString::to_string).collect();
    let mut script = format!("d.init\nd.add ServerAddresses * {}\n", servers.join(" "));
    if dns.search.is_empty() {
        script.push_str("d.add SupplementalMatchDomains * \"\"\n");
    } else {
        let domains = dns.search.join(" ");
        script.push_str(&format!("d.add SearchDomains * {domains}\n"));
        script.push_str(&format!("d.add SupplementalMatchDomains * {domains}\n"));
    }
    script.push_str(&format!("set {}\nquit\n", dns_key(ifname)));
    Some(script)
}

/// Builds the `route add` / `route change` / `route delete` recovery step for a single promoted
/// Cluster LAN peer `/32` host route on `ifname`.
pub fn host_route_add_step(ip: Ipv4Addr, ifname: &str) -> Step {
    let net = format!("{ip}/32");
    Step {
        up: SysCommand::new(
            ROUTE,
            &["-q", "-n", "add", "-inet", &net, "-interface", ifname],
        ),
        replace: Some(RouteReplace {
            change: SysCommand::new(
                ROUTE,
                &["-q", "-n", "change", "-inet", &net, "-interface", ifname],
            ),
            delete_existing: SysCommand::new(ROUTE, &["-q", "-n", "delete", "-inet", &net]),
        }),
        undo: Some(host_route_delete_cmd(ip, ifname)),
    }
}

/// Builds the `route delete` command for a Cluster LAN peer `/32` host route on `ifname`.
pub fn host_route_delete_cmd(ip: Ipv4Addr, ifname: &str) -> SysCommand {
    let net = format!("{ip}/32");
    SysCommand::new(
        ROUTE,
        &["-q", "-n", "delete", "-inet", &net, "-interface", ifname],
    )
}

/// Installs one `/32` host route to `ifname`, recovering from stale `EEXIST` routes via `change`
/// or `delete` + retry `add`.
pub fn add_host_route(sys: &dyn SysNet, ip: Ipv4Addr, ifname: &str) -> Result<(), String> {
    run_step(sys, &host_route_add_step(ip, ifname))
}

/// Removes one `/32` host route from `ifname`.
pub fn remove_host_route(sys: &dyn SysNet, ip: Ipv4Addr, ifname: &str) -> Result<(), String> {
    sys.run(&host_route_delete_cmd(ip, ifname)).map(|_| ())
}

/// Runs a single setup step, recovering cleanly from leftover route `EEXIST` via `route change` or
/// `route delete` + retry `add`.
fn run_step(sys: &dyn SysNet, step: &Step) -> Result<(), String> {
    let Err(err) = sys.run(&step.up) else {
        return Ok(());
    };
    let Some(replace) = &step.replace else {
        return Err(err);
    };
    if sys.run(&replace.change).is_ok() {
        return Ok(());
    }
    if sys.run(&replace.delete_existing).is_ok() {
        return sys.run(&step.up).map(|_| ());
    }
    Err(err)
}

/// Runs `steps` in order. When one fails, reverses the steps already done, newest first, and returns the error.
/// On success, returns the undo list, newest first.
pub fn apply(sys: &dyn SysNet, steps: Vec<Step>) -> Result<Vec<SysCommand>, String> {
    let mut undo: Vec<SysCommand> = Vec::new();
    for step in steps {
        if let Err(err) = run_step(sys, &step) {
            run_undo(sys, &undo);
            return Err(err);
        }
        if let Some(cmd) = step.undo {
            undo.insert(0, cmd);
        }
    }
    Ok(undo)
}

/// Runs each undo command, newest first. A failure is logged and the rest still run.
pub fn run_undo(sys: &dyn SysNet, undo: &[SysCommand]) {
    for cmd in undo {
        if let Err(err) = sys.run(cmd) {
            tracing::warn!(%err, "WireGuard teardown step failed");
        }
    }
}

/// Validates a gateway token from `route -n get`: plain IPv4/IPv6, or macOS scoped IPv6 link-local (`fe80::1%en0`).
fn parse_gateway(raw: &str, ipv4: bool) -> Option<String> {
    if ipv4 {
        return raw.parse::<Ipv4Addr>().ok().map(|ip| ip.to_string());
    }
    if let Some((addr, scope)) = raw.split_once('%') {
        let v6 = addr.parse::<Ipv6Addr>().ok()?;
        let valid_scope = !scope.is_empty()
            && scope.len() <= 64
            && !scope.starts_with('-')
            && scope
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
        return (v6.is_unicast_link_local() && valid_scope).then(|| format!("{v6}%{scope}"));
    }
    let v6 = raw.parse::<Ipv6Addr>().ok()?;
    (!v6.is_unicast_link_local()).then(|| v6.to_string())
}

/// The Mac's default gateway for the family of `ip`, from `route -n get`.
pub fn default_gateway(sys: &dyn SysNet, ip: IpAddr) -> Option<String> {
    let out = sys
        .run(&SysCommand::new(
            ROUTE,
            &["-n", "get", family(ip), "default"],
        ))
        .ok()?;
    out.lines().find_map(|line| {
        let gw = line.trim().strip_prefix("gateway:")?.trim();
        parse_gateway(gw, ip.is_ipv4())
    })
}

/// Removes every Orbit DNS key a crashed agent may have left behind. Only keys under the agent's own prefix are
/// touched.
pub fn remove_stale_dns(sys: &dyn SysNet) {
    let pattern = format!("list State:/Network/Service/{DNS_SERVICE_PREFIX}[^/]+/DNS\nquit\n");
    let Ok(out) = sys.run(&SysCommand::scutil(pattern)) else {
        return;
    };
    let prefix = format!("State:/Network/Service/{DNS_SERVICE_PREFIX}");
    for line in out.lines() {
        let Some((_, key)) = line.split_once(" = ") else {
            continue;
        };
        let key = key.trim();
        let Some(ifname) = key
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix("/DNS"))
        else {
            continue;
        };
        if super::utun::valid_utun_name(ifname)
            && let Err(err) = sys.run(&SysCommand::scutil(format!("remove {key}\nquit\n")))
        {
            tracing::warn!(%err, %key, "could not remove a stale Orbit DNS key");
        }
    }
}

/// The undo list of a running tunnel. The first caller runs it; any later call does nothing, so a fatal engine
/// error, `disconnect` and `Drop` never tear down twice.
#[derive(Debug)]
pub struct Teardown {
    sys: Arc<dyn SysNet>,
    undo: Mutex<Option<Vec<SysCommand>>>,
}

impl Teardown {
    pub fn new(sys: Arc<dyn SysNet>, undo: Vec<SysCommand>) -> Self {
        Self {
            sys,
            undo: Mutex::new(Some(undo)),
        }
    }

    pub fn run_once(&self) {
        let taken = match self.undo.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(undo) = taken {
            run_undo(self.sys.as_ref(), &undo);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::config::parse_config;
    use super::super::config::tests::{KEY_A, KEY_B, KEY_C};
    use super::*;

    /// Records every command, answers `route -n get` and `scutil list`, and fails the commands it is told to.
    #[derive(Debug, Default)]
    pub(crate) struct MockSysNet {
        pub log: Mutex<Vec<SysCommand>>,
        pub fail_on: Mutex<Vec<String>>,
        pub fail_once: Mutex<Vec<String>>,
        pub gateway_v4: Option<String>,
        pub gateway_v6: Option<String>,
        pub stale_keys: Vec<String>,
    }

    impl MockSysNet {
        pub(crate) fn commands(&self) -> Vec<String> {
            self.log
                .lock()
                .unwrap()
                .iter()
                .map(|c| match &c.stdin {
                    Some(stdin) => format!("{c} <<{}", stdin.replace('\n', ";")),
                    None => c.to_string(),
                })
                .collect()
        }
    }

    impl SysNet for MockSysNet {
        fn run(&self, cmd: &SysCommand) -> Result<String, String> {
            self.log.lock().unwrap().push(cmd.clone());
            let line = cmd.to_string();
            let stdin = cmd.stdin.clone().unwrap_or_default();
            {
                let mut once = self.fail_once.lock().unwrap();
                if let Some(pos) = once
                    .iter()
                    .position(|f| line.contains(f.as_str()) || stdin.contains(f.as_str()))
                {
                    once.remove(pos);
                    return Err(format!("{line}: mock once failure"));
                }
            }
            if self
                .fail_on
                .lock()
                .unwrap()
                .iter()
                .any(|f| line.contains(f.as_str()) || stdin.contains(f.as_str()))
            {
                return Err(format!("{line}: mock failure"));
            }
            if cmd.program == ROUTE && cmd.args.iter().any(|a| a == "get") {
                let gw = if cmd.args.iter().any(|a| a == "-inet") {
                    self.gateway_v4.as_deref()
                } else if cmd.args.iter().any(|a| a == "-inet6") {
                    self.gateway_v6.as_deref()
                } else {
                    None
                };
                return gw
                    .map(|gw| {
                        format!("   route to: default\n    gateway: {gw}\n  interface: en0\n")
                    })
                    .ok_or_else(|| "not in table".to_owned());
            }
            if cmd.program == SCUTIL && stdin.starts_with("list ") {
                return Ok(self
                    .stale_keys
                    .iter()
                    .enumerate()
                    .map(|(i, k)| format!("  subKey [{i}] = {k}\n"))
                    .collect());
            }
            Ok(String::new())
        }
    }

    pub(crate) fn full_config() -> WgConfig {
        parse_config(&format!(
            "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.6/32, fd44::6/64\nDNS = 10.44.0.1, orbit\nMTU = 1380\n\
             [Peer]\nPublicKey = {KEY_B}\nAllowedIPs = 10.44.0.0/16, fd44::/64, fd45::/64, 10.44.0.6/32\nEndpoint = 203.0.113.7:51820\n\
             [Peer]\nPublicKey = {KEY_C}\nAllowedIPs = 0.0.0.0/0, 10.44.0.0/16\nEndpoint = 10.44.9.9:51820\n"
        ))
        .unwrap()
    }

    #[test]
    fn plans_apple_commands_in_order() {
        let cfg = full_config();
        let bypass = [("203.0.113.7".parse().unwrap(), "192.168.1.1".to_owned())];
        let plan: Vec<String> = up_plan(&cfg, "utun7", &bypass)
            .iter()
            .map(|s| match &s.up.stdin {
                Some(stdin) => format!("{} <<{}", s.up, stdin.replace('\n', ";")),
                None => s.up.to_string(),
            })
            .collect();
        // `fd44::/64` is skipped because `ifconfig utun7 inet6 fd44::6/64 alias` installs it as a
        // directly connected prefix; `fd45::/64` is outside that prefix and is still installed.
        assert_eq!(
            plan,
            [
                "/sbin/ifconfig utun7 inet 10.44.0.6/32 10.44.0.6 alias",
                "/sbin/ifconfig utun7 inet6 fd44::6/64 alias",
                "/sbin/ifconfig utun7 mtu 1380",
                "/sbin/ifconfig utun7 up",
                "/sbin/route -q -n add -inet -host 203.0.113.7 192.168.1.1",
                "/sbin/route -q -n add -inet 10.44.0.0/16 -interface utun7",
                "/sbin/route -q -n add -inet6 fd45::/64 -interface utun7",
                "/sbin/route -q -n add -inet 0.0.0.0/1 -interface utun7",
                "/sbin/route -q -n add -inet 128.0.0.0/1 -interface utun7",
                "/usr/sbin/scutil <<d.init;d.add ServerAddresses * 10.44.0.1;d.add SearchDomains * orbit;\
                 d.add SupplementalMatchDomains * orbit;set State:/Network/Service/orbit-wg-utun7/DNS;quit;",
            ]
        );
    }

    #[test]
    fn skips_connected_ipv6_prefixes_and_keeps_others() {
        let cfg = parse_config(&format!(
            "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.6/24, fd44::6/64\n\
             [Peer]\nPublicKey = {KEY_B}\nAllowedIPs = 10.44.0.0/24, fd44::/64, fd44::1/128, fd44::/48, fd45::/64, ::/0\n"
        ))
        .unwrap();
        let routes: Vec<String> = tunnel_routes(&cfg)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            routes,
            ["10.44.0.0/24", "fd44::/48", "fd45::/64", "::/1", "8000::/1"]
        );

        let host_v6 = parse_config(&format!(
            "[Interface]\nPrivateKey = {KEY_A}\nAddress = fd44::6/128\n\
             [Peer]\nPublicKey = {KEY_B}\nAllowedIPs = fd44::/64, fd44::6/128\n"
        ))
        .unwrap();
        assert_eq!(
            tunnel_routes(&host_v6)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["fd44::/64"]
        );

        let connected_only = parse_config(&format!(
            "[Interface]\nPrivateKey = {KEY_A}\nAddress = fd44::6/64\n\
             [Peer]\nPublicKey = {KEY_B}\nAllowedIPs = fd44::/64\n"
        ))
        .unwrap();
        assert!(tunnel_routes(&connected_only).is_empty());
        assert_eq!(
            captured_endpoints(&connected_only, &[Some("fd44::1".parse().unwrap())]),
            ["fd44::1".parse::<IpAddr>().unwrap()]
        );
    }

    #[test]
    fn a_resolver_without_domains_takes_every_name() {
        let mut cfg = full_config();
        cfg.interface.dns.search.clear();
        let script = dns_script(&cfg.interface.dns, "utun3").unwrap();
        assert!(
            script.contains("d.add SupplementalMatchDomains * \"\"\n"),
            "{script}"
        );
        cfg.interface.dns.servers.clear();
        assert_eq!(dns_script(&cfg.interface.dns, "utun3"), None);
    }

    #[test]
    fn finds_endpoints_the_tunnel_would_capture() {
        let cfg = full_config();
        let endpoints = [
            Some("203.0.113.7".parse().unwrap()),
            Some("10.44.9.9".parse().unwrap()),
            None,
            Some("2001:db8::1".parse().unwrap()),
        ];
        // The default route captures both IPv4 endpoints; no IPv6 default exists here.
        assert_eq!(
            captured_endpoints(&cfg, &endpoints),
            [
                "10.44.9.9".parse::<IpAddr>().unwrap(),
                "203.0.113.7".parse().unwrap()
            ]
        );
    }

    #[test]
    fn rolls_back_finished_steps_when_one_fails() {
        let cfg = full_config();
        let sys = MockSysNet::default();
        sys.fail_on.lock().unwrap().push("128.0.0.0/1".into());
        let err = apply(&sys, up_plan(&cfg, "utun7", &[])).unwrap_err();
        assert!(err.contains("mock failure"), "{err}");
        let cmds = sys.commands();
        let failed_delete = cmds
            .iter()
            .position(|c| c == "/sbin/route -q -n delete -inet 128.0.0.0/1")
            .unwrap();
        assert_eq!(
            &cmds[failed_delete + 1..],
            [
                "/sbin/route -q -n delete -inet 0.0.0.0/1 -interface utun7",
                "/sbin/route -q -n delete -inet6 fd45::/64 -interface utun7",
                "/sbin/route -q -n delete -inet 10.44.0.0/16 -interface utun7",
            ],
            "rollback runs newest first after add/change/delete fallback fails"
        );
        assert!(!cmds.iter().any(|c| c.contains("scutil")), "DNS never ran");
    }

    #[test]
    fn recovers_from_stale_eexist_routes_via_change_or_delete_and_readd() {
        let cfg = full_config();
        let bypass = [("203.0.113.7".parse().unwrap(), "192.168.1.1".to_owned())];

        // Case 1: leftover bypass & tunnel routes fail `add` (`EEXIST`), `change` succeeds.
        let sys = MockSysNet::default();
        sys.fail_on
            .lock()
            .unwrap()
            .push("add -inet -host 203.0.113.7".into());
        sys.fail_on
            .lock()
            .unwrap()
            .push("add -inet 0.0.0.0/1".into());
        let undo = apply(&sys, up_plan(&cfg, "utun7", &bypass)).unwrap();
        assert!(!undo.is_empty());
        let cmds = sys.commands();
        assert!(
            cmds.contains(&"/sbin/route -q -n change -inet -host 203.0.113.7 192.168.1.1".into()),
            "{cmds:?}"
        );
        assert!(
            cmds.contains(&"/sbin/route -q -n change -inet 0.0.0.0/1 -interface utun7".into()),
            "{cmds:?}"
        );

        // Case 2: incompatible leftover route rejects `add` and `change`; `delete` + retry `add` succeeds.
        let sys = MockSysNet::default();
        sys.fail_once
            .lock()
            .unwrap()
            .push("add -inet -host 203.0.113.7".into());
        sys.fail_on
            .lock()
            .unwrap()
            .push("change -inet -host 203.0.113.7".into());
        apply(&sys, up_plan(&cfg, "utun7", &bypass)).unwrap();
        let cmds = sys.commands();
        let del = cmds
            .iter()
            .position(|c| c == "/sbin/route -q -n delete -inet -host 203.0.113.7")
            .expect("conflicting destination deleted");
        assert_eq!(
            cmds[del + 1],
            "/sbin/route -q -n add -inet -host 203.0.113.7 192.168.1.1"
        );
    }

    #[test]
    fn tears_down_once_newest_first() {
        let cfg = full_config();
        let sys = Arc::new(MockSysNet::default());
        let bypass = [("203.0.113.7".parse().unwrap(), "192.168.1.1".to_owned())];
        let undo = apply(sys.as_ref(), up_plan(&cfg, "utun7", &bypass)).unwrap();
        let ups = sys.commands().len();
        let teardown = Teardown::new(Arc::clone(&sys) as Arc<dyn SysNet>, undo);
        teardown.run_once();
        teardown.run_once();
        let cmds = sys.commands();
        assert_eq!(
            &cmds[ups..],
            [
                "/usr/sbin/scutil <<remove State:/Network/Service/orbit-wg-utun7/DNS;quit;",
                "/sbin/route -q -n delete -inet 128.0.0.0/1 -interface utun7",
                "/sbin/route -q -n delete -inet 0.0.0.0/1 -interface utun7",
                "/sbin/route -q -n delete -inet6 fd45::/64 -interface utun7",
                "/sbin/route -q -n delete -inet 10.44.0.0/16 -interface utun7",
                "/sbin/route -q -n delete -inet -host 203.0.113.7 192.168.1.1",
            ]
        );
    }

    #[test]
    fn reads_ipv4_and_scoped_ipv6_default_gateways_and_rejects_malformed_scopes() {
        let sys = MockSysNet {
            gateway_v4: Some("192.168.1.1".into()),
            gateway_v6: Some("fe80::1%en0".into()),
            ..MockSysNet::default()
        };
        assert_eq!(
            default_gateway(&sys, "203.0.113.7".parse().unwrap()).as_deref(),
            Some("192.168.1.1")
        );
        assert_eq!(
            default_gateway(&sys, "2001:db8::1".parse().unwrap()).as_deref(),
            Some("fe80::1%en0")
        );
        assert_eq!(
            parse_gateway("2001:db8::1", false).as_deref(),
            Some("2001:db8::1")
        );
        assert_eq!(
            parse_gateway("fe80::a1b2%en0.10-vlan_1", false).as_deref(),
            Some("fe80::a1b2%en0.10-vlan_1")
        );

        for bad in [
            "fe80::1%-en0",
            "fe80::1%",
            "fe80::1%en0;id",
            "fe80::1%en0/bad",
            "fe80::1%en0%en1",
            "fe80::1%en0 bad",
            "fe80::1",
            "2001:db8::1%en0",
            "not-an-ip%en0",
            "192.168.1.1",
        ] {
            assert_eq!(parse_gateway(bad, false), None, "accepted v6 {bad:?}");
        }
        for bad_v4 in ["192.168.1.1%en0", "fe80::1%en0", "2001:db8::1"] {
            assert_eq!(parse_gateway(bad_v4, true), None, "accepted v4 {bad_v4:?}");
        }
    }

    #[test]
    fn host_sysnet_runs_bounded_commands_with_stdin_env_clear_and_redaction() {
        let host = HostSysNet;
        let cat = SysCommand {
            program: "/bin/cat",
            args: Vec::new(),
            stdin: Some("hello-sysnet\n".into()),
        };
        assert_eq!(host.run(&cat).unwrap(), "hello-sysnet\n");

        let env = SysCommand::new("/usr/bin/env", &[]);
        assert!(host.run(&env).unwrap().trim().is_empty());

        let fail = SysCommand {
            program: "/bin/sh",
            args: Vec::new(),
            stdin: Some("echo 'Bearer supersecrettoken1234' >&2; exit 1\n".into()),
        };
        let err = host.run(&fail).unwrap_err();
        assert!(err.contains(orbit_redact::REDACTED), "{err}");
        assert!(!err.contains("supersecrettoken1234"), "{err}");
    }

    #[test]
    fn removes_only_stale_orbit_dns_keys() {
        let sys = MockSysNet {
            stale_keys: vec![
                "State:/Network/Service/orbit-wg-utun4/DNS".into(),
                "State:/Network/Service/orbit-wg-evil;x/DNS".into(),
                "State:/Network/Service/0F2A-UUID/DNS".into(),
            ],
            ..MockSysNet::default()
        };
        remove_stale_dns(&sys);
        let cmds = sys.commands();
        assert_eq!(cmds.len(), 2, "{cmds:?}");
        assert_eq!(
            cmds[1],
            "/usr/sbin/scutil <<remove State:/Network/Service/orbit-wg-utun4/DNS;quit;"
        );
    }

    #[test]
    fn uses_only_apple_system_binaries() {
        let cfg = full_config();
        let bypass = [
            ("203.0.113.7".parse().unwrap(), "192.168.1.1".to_owned()),
            ("2001:db8::7".parse().unwrap(), "fe80::1%en0".to_owned()),
        ];
        for step in up_plan(&cfg, "utun7", &bypass) {
            let replace_cmds = step
                .replace
                .as_ref()
                .into_iter()
                .flat_map(|r| [&r.change, &r.delete_existing]);
            for cmd in std::iter::once(&step.up)
                .chain(step.undo.as_ref())
                .chain(replace_cmds)
            {
                assert!(
                    [IFCONFIG, ROUTE, SCUTIL].contains(&cmd.program),
                    "unexpected program {}",
                    cmd.program
                );
                let text = format!("{cmd} {}", cmd.stdin.clone().unwrap_or_default());
                for banned in [
                    "brew",
                    "homebrew",
                    "wg-quick",
                    "/usr/local",
                    "/opt/",
                    "wireguard-tools",
                ] {
                    assert!(!text.to_lowercase().contains(banned), "{text}");
                }
            }
        }
    }
}
