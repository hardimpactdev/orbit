//! The host network setup of a tunnel: addresses, MTU, routes and DNS, through Apple's own tools only.
//!
//! The plan is plain data, so its commands, their order, the rollback after a failed step and the teardown are all
//! tested without root and without touching the host's network.

use std::collections::BTreeSet;
use std::fmt;
use std::net::IpAddr;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use super::config::{DnsConfig, WgConfig};
use super::routes::{Cidr, RouteTable};

pub const IFCONFIG: &str = "/sbin/ifconfig";
pub const ROUTE: &str = "/sbin/route";
pub const SCUTIL: &str = "/usr/sbin/scutil";

/// The prefix of the DynamicStore services the agent owns. Nothing else on the Mac uses it.
const DNS_SERVICE_PREFIX: &str = "orbit-wg-";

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

/// Spawns the commands, with an empty environment so no `PATH` or library variable reaches them.
#[derive(Debug, Default)]
pub struct HostSysNet;

impl SysNet for HostSysNet {
    fn run(&self, cmd: &SysCommand) -> Result<String, String> {
        use std::io::Write as _;
        let mut child = Command::new(cmd.program)
            .args(&cmd.args)
            .env_clear()
            .stdin(if cmd.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{cmd}: {e}"))?;
        if let (Some(input), Some(mut pipe)) = (&cmd.stdin, child.stdin.take()) {
            pipe.write_all(input.as_bytes())
                .map_err(|e| format!("{cmd}: write stdin: {e}"))?;
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("{cmd}: {e}"))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            Err(format!("{cmd}: exited with {}: {stderr}", out.status))
        }
    }
}

/// One setup step and the command that reverses it. Interface addresses and the MTU need no undo: they go with the
/// interface when its socket closes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub up: SysCommand,
    pub undo: Option<SysCommand>,
}

/// The DynamicStore key of the tunnel's DNS settings.
pub fn dns_key(ifname: &str) -> String {
    format!("State:/Network/Service/{DNS_SERVICE_PREFIX}{ifname}/DNS")
}

/// The routes a config installs on the interface, in order: `AllowedIPs` of every peer, deduplicated, with default
/// routes split in halves. A host route to one of the interface's own addresses is skipped: the kernel adds it.
pub fn tunnel_routes(cfg: &WgConfig) -> Vec<Cidr> {
    let own: BTreeSet<IpAddr> = cfg.interface.addresses.iter().map(|(ip, _)| *ip).collect();
    let mut seen = BTreeSet::new();
    let mut routes = Vec::new();
    for cidr in cfg.peers.iter().flat_map(|p| &p.allowed_ips) {
        let host = cidr.prefix == if cidr.is_ipv4() { 32 } else { 128 };
        if host && own.contains(&cidr.addr) {
            continue;
        }
        for half in cidr.split_default() {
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
    let table = RouteTable::new([tunnel_routes(cfg).as_slice()]);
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
/// `bypass` holds each captured endpoint with the default gateway of its address family, when the Mac has one.
pub fn up_plan(cfg: &WgConfig, ifname: &str, bypass: &[(IpAddr, IpAddr)]) -> Vec<Step> {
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
        steps.push(Step { up, undo: None });
    }
    let mtu = cfg.interface.mtu.to_string();
    steps.push(Step {
        up: SysCommand::new(IFCONFIG, &[ifname, "mtu", &mtu]),
        undo: None,
    });
    steps.push(Step {
        up: SysCommand::new(IFCONFIG, &[ifname, "up"]),
        undo: None,
    });
    for (endpoint, gateway) in bypass {
        let fam = family(*endpoint);
        let host = endpoint.to_string();
        let gw = gateway.to_string();
        steps.push(Step {
            up: SysCommand::new(ROUTE, &["-q", "-n", "add", fam, "-host", &host, &gw]),
            undo: Some(SysCommand::new(
                ROUTE,
                &["-q", "-n", "delete", fam, "-host", &host, &gw],
            )),
        });
    }
    for cidr in tunnel_routes(cfg) {
        let fam = family(cidr.addr);
        let net = cidr.to_string();
        steps.push(Step {
            up: SysCommand::new(ROUTE, &["-q", "-n", "add", fam, &net, "-interface", ifname]),
            undo: Some(SysCommand::new(
                ROUTE,
                &["-q", "-n", "delete", fam, &net, "-interface", ifname],
            )),
        });
    }
    if let Some(script) = dns_script(&cfg.interface.dns, ifname) {
        steps.push(Step {
            up: SysCommand::scutil(script),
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

/// Runs `steps` in order. When one fails, reverses the steps already done, newest first, and returns the error.
/// On success, returns the undo list, newest first.
pub fn apply(sys: &dyn SysNet, steps: Vec<Step>) -> Result<Vec<SysCommand>, String> {
    let mut undo: Vec<SysCommand> = Vec::new();
    for step in steps {
        if let Err(err) = sys.run(&step.up) {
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

/// The Mac's default gateway for the family of `ip`, from `route -n get`.
pub fn default_gateway(sys: &dyn SysNet, ip: IpAddr) -> Option<IpAddr> {
    let out = sys
        .run(&SysCommand::new(
            ROUTE,
            &["-n", "get", family(ip), "default"],
        ))
        .ok()?;
    out.lines().find_map(|line| {
        let gw = line.trim().strip_prefix("gateway:")?.trim();
        // A link-local IPv6 gateway carries its scope (`fe80::1%en0`); `route` takes that form too, but the agent
        // only passes plain addresses.
        gw.parse::<IpAddr>()
            .ok()
            .filter(|g| g.is_ipv4() == ip.is_ipv4())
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
        pub gateway_v4: Option<String>,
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
                return self
                    .gateway_v4
                    .as_ref()
                    .filter(|_| cmd.args.iter().any(|a| a == "-inet"))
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
             [Peer]\nPublicKey = {KEY_B}\nAllowedIPs = 10.44.0.0/16, fd44::/64, 10.44.0.6/32\nEndpoint = 203.0.113.7:51820\n\
             [Peer]\nPublicKey = {KEY_C}\nAllowedIPs = 0.0.0.0/0, 10.44.0.0/16\nEndpoint = 10.44.9.9:51820\n"
        ))
        .unwrap()
    }

    #[test]
    fn plans_apple_commands_in_order() {
        let cfg = full_config();
        let bypass = [(
            "203.0.113.7".parse().unwrap(),
            "192.168.1.1".parse().unwrap(),
        )];
        let plan: Vec<String> = up_plan(&cfg, "utun7", &bypass)
            .iter()
            .map(|s| match &s.up.stdin {
                Some(stdin) => format!("{} <<{}", s.up, stdin.replace('\n', ";")),
                None => s.up.to_string(),
            })
            .collect();
        assert_eq!(
            plan,
            [
                "/sbin/ifconfig utun7 inet 10.44.0.6/32 10.44.0.6 alias",
                "/sbin/ifconfig utun7 inet6 fd44::6/64 alias",
                "/sbin/ifconfig utun7 mtu 1380",
                "/sbin/ifconfig utun7 up",
                "/sbin/route -q -n add -inet -host 203.0.113.7 192.168.1.1",
                "/sbin/route -q -n add -inet 10.44.0.0/16 -interface utun7",
                "/sbin/route -q -n add -inet6 fd44::/64 -interface utun7",
                "/sbin/route -q -n add -inet 0.0.0.0/1 -interface utun7",
                "/sbin/route -q -n add -inet 128.0.0.0/1 -interface utun7",
                "/usr/sbin/scutil <<d.init;d.add ServerAddresses * 10.44.0.1;d.add SearchDomains * orbit;\
                 d.add SupplementalMatchDomains * orbit;set State:/Network/Service/orbit-wg-utun7/DNS;quit;",
            ]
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
        let failed = cmds
            .iter()
            .position(|c| c.contains("add -inet 128.0.0.0/1"))
            .unwrap();
        assert_eq!(
            &cmds[failed + 1..],
            [
                "/sbin/route -q -n delete -inet 0.0.0.0/1 -interface utun7",
                "/sbin/route -q -n delete -inet6 fd44::/64 -interface utun7",
                "/sbin/route -q -n delete -inet 10.44.0.0/16 -interface utun7",
            ],
            "rollback runs newest first and stops at the failed step"
        );
        assert!(!cmds.iter().any(|c| c.contains("scutil")), "DNS never ran");
    }

    #[test]
    fn tears_down_once_newest_first() {
        let cfg = full_config();
        let sys = Arc::new(MockSysNet::default());
        let bypass = [(
            "203.0.113.7".parse().unwrap(),
            "192.168.1.1".parse().unwrap(),
        )];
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
                "/sbin/route -q -n delete -inet6 fd44::/64 -interface utun7",
                "/sbin/route -q -n delete -inet 10.44.0.0/16 -interface utun7",
                "/sbin/route -q -n delete -inet -host 203.0.113.7 192.168.1.1",
            ]
        );
    }

    #[test]
    fn reads_the_default_gateway() {
        let sys = MockSysNet {
            gateway_v4: Some("192.168.1.1".into()),
            ..MockSysNet::default()
        };
        assert_eq!(
            default_gateway(&sys, "203.0.113.7".parse().unwrap()),
            Some("192.168.1.1".parse().unwrap())
        );
        assert_eq!(default_gateway(&sys, "2001:db8::1".parse().unwrap()), None);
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
        let bypass = [(
            "203.0.113.7".parse().unwrap(),
            "192.168.1.1".parse().unwrap(),
        )];
        for step in up_plan(&cfg, "utun7", &bypass) {
            for cmd in std::iter::once(&step.up).chain(step.undo.as_ref()) {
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
