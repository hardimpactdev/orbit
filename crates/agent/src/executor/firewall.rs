//! `firewall.*`: Orbit's host firewall policy and operator rules in the node's own nftables table (crate
//! `orbit-firewall`).
//!
//! The table is `<prefix>_firewall` in the `inet` family, with `-` in the name prefix written as `_`: `orbit_firewall`,
//! or `orbit_omega_firewall` on a node shared with another Orbit installation. The rules file is in
//! `/var/lib/<prefix>/agent/firewall`. The agent touches no other table.
//!
//! - On pure Orbit nodes (no external active `ufw`), the table enforces default-drop `input` and `forward` with
//!   Orbit's lockout floor, role ports, Incus bridge host services, and Docker DNAT guardrails (keeping WAN locked out
//!   of managed database ports).
//! - On shared hosts where an external active `ufw` owns host policy (such as Beast), the table runs in coexistence
//!   mode (`policy accept`) so only explicit operator rules drop.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use orbit_firewall::kernel::NodeNetfilter;
use orbit_firewall::policy::{HostPolicy, PolicyMode, Protocol, ServicePort};
use orbit_firewall::rules::{self, Verdict};
use orbit_firewall::store::{Firewall, Netfilter};
use orbit_proto::firewall::{
    FirewallState, IdentityInput, Mutation, Report, RuleInput, TransportPorts,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Context, role, roles};

// Serializes node configuration and whole-table updates with rule mutations and observation.
static LOCK: Mutex<()> = Mutex::new(());

/// The `inet` table the agent owns for this name prefix.
pub fn table(prefix: &str) -> String {
    format!("{}_firewall", prefix.replace('-', "_"))
}

/// Parses `Port <n>` directives from an `sshd_config` file.
pub fn parse_sshd_ports(config: &str) -> Vec<u16> {
    let mut ports = Vec::new();
    for raw in config.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        if !key.eq_ignore_ascii_case("port") {
            continue;
        }
        if let Some(port) = parts
            .next()
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|&p| p > 0)
        {
            ports.push(port);
        }
    }
    ports
}

/// Reads SSH ports from `etc_ssh/sshd_config` and `etc_ssh/sshd_config.d/*.conf`, always including port 22.
fn ssh_ports_from_disk(etc_ssh: &Path) -> Vec<u16> {
    let mut ports = BTreeSet::from([22u16]);
    if let Ok(raw) = std::env::var("ORBIT_SSH_PORT")
        && let Ok(port) = raw.parse::<u16>()
        && port > 0
    {
        ports.insert(port);
    }
    if let Ok(text) = fs::read_to_string(etc_ssh.join("sshd_config")) {
        ports.extend(parse_sshd_ports(&text));
    }
    if let Ok(entries) = fs::read_dir(etc_ssh.join("sshd_config.d")) {
        let mut paths: Vec<_> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("conf"))
            .collect();
        paths.sort();
        for path in paths {
            if let Ok(text) = fs::read_to_string(path) {
                ports.extend(parse_sshd_ports(&text));
            }
        }
    }
    ports.into_iter().collect()
}

/// Computes the node's [`HostPolicy`] from its effective role settings, installed role marks, and persisted mode.
pub fn host_policy_for(
    settings: &roles::Settings,
    mode: PolicyMode,
    ssh_ports: Vec<u16>,
    ports: TransportPorts,
) -> HostPolicy {
    if mode == PolicyMode::Coexist {
        return HostPolicy::coexist();
    }
    let effective = settings.effective();
    let mut ssh: BTreeSet<u16> = ssh_ports.into_iter().filter(|&p| p > 0).collect();
    if ssh.is_empty() {
        ssh.insert(22);
    }
    let wireguard_interface = orbit_firewall::policy::valid_interface(&effective.prefix)
        .then(|| effective.prefix.clone());
    let incus_bridge = Some(roles::instances::bridge(&effective));
    let bridge_input_ports = vec![
        roles::egress::PORT,
        effective.mailpit_smtp_port,
        roles::access::INSTANCE_REVERB_PORT,
    ];
    let mut role_ports = Vec::new();
    for installed in role::installed_roles(&effective.role_marks()) {
        match installed.as_str() {
            "gateway" => {
                for (label, port) in [
                    ("nats", Some(ports.nats)),
                    ("nats-agent", Some(ports.agent_nats)),
                    ("nats-realtime", ports.realtime),
                ] {
                    if let Some(port) = port {
                        role_ports.push(ServicePort {
                            label: label.into(),
                            protocol: Protocol::Tcp,
                            port: port.get(),
                        });
                    }
                }
            }
            "ingress" | "app-dev" | "app-prod" | "websocket" => {
                role_ports.push(ServicePort {
                    label: "http".into(),
                    protocol: Protocol::Tcp,
                    port: effective.http_port,
                });
                role_ports.push(ServicePort {
                    label: "https".into(),
                    protocol: Protocol::Tcp,
                    port: effective.https_port,
                });
                role_ports.push(ServicePort {
                    label: "https-quic".into(),
                    protocol: Protocol::Udp,
                    port: effective.https_port,
                });
            }
            // `database` ports are never opened to WAN; they are reached via Incus bridge -> Docker
            // (guarded by Incus NIC ACLs), WireGuard -> Docker DNAT, host-local, or explicit operator allow rules.
            _ => {}
        }
    }
    HostPolicy {
        mode: PolicyMode::Enforce,
        ssh_ports: ssh.into_iter().collect(),
        wireguard_interface,
        wireguard_ports: ports.wireguard.into_iter().map(NonZeroU16::get).collect(),
        incus_bridge,
        bridge_input_ports,
        role_ports,
    }
}

fn probe_mode() -> io::Result<PolicyMode> {
    orbit_firewall::ufw_shim::is_active().map(|active| {
        if active {
            PolicyMode::Coexist
        } else {
            PolicyMode::Enforce
        }
    })
}

fn check_mode(probe: impl FnOnce() -> io::Result<PolicyMode>) -> Option<PolicyMode> {
    match probe() {
        Ok(mode) => Some(mode),
        Err(error) => {
            tracing::warn!(%error, "firewall.mode_unknown: cannot check external firewall");
            None
        }
    }
}

/// Before the first node configuration order, honor the local WireGuard ListenPort.
fn initial_ports(settings: &roles::Settings, wg_config: &Path) -> TransportPorts {
    let ports = settings.firewall_ports;
    match wireguard_listen_port(wg_config) {
        Ok(Some(wireguard)) => TransportPorts {
            wireguard: Some(wireguard),
            ..ports
        },
        Ok(None) => ports,
        Err(error) => {
            tracing::warn!(%error, "cannot read the local WireGuard ListenPort");
            ports
        }
    }
}

fn wireguard_listen_port(path: &Path) -> io::Result<Option<NonZeroU16>> {
    let config = match fs::read_to_string(path) {
        Ok(config) => zeroize::Zeroizing::new(config),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    config
        .lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .skip_while(|line| *line != "[Interface]")
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| key.trim() == "ListenPort")
        .map(|(_, value)| {
            value
                .trim()
                .parse::<NonZeroU16>()
                .map_err(|_| io::Error::other("invalid WireGuard ListenPort"))
        })
        .last()
        .transpose()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Configuration {
    mode: PolicyMode,
    transport_ports: Option<TransportPorts>,
}

/// Joins the node's persisted configuration with its rules and netlink table.
struct HostFirewall<'a, N> {
    roles: &'a roles::Settings,
    netfilter: N,
    wg_config: PathBuf,
}

impl<'a> HostFirewall<'a, NodeNetfilter> {
    fn system(roles: &'a roles::Settings) -> Self {
        Self {
            roles,
            netfilter: NodeNetfilter,
            wg_config: super::vpn::Host::system(&roles.prefix).config(),
        }
    }
}

impl<N: Netfilter + Copy> HostFirewall<'_, N> {
    fn config_path(&self) -> PathBuf {
        Path::new(&self.roles.state).join("firewall.json")
    }

    fn load(&self) -> Result<Option<Configuration>, String> {
        let path = self.config_path();
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|err| format!("firewall.store_failed: {}: {err}", path.display())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(format!("firewall.store_failed: {}: {err}", path.display())),
        }
    }

    fn save(&self, config: Configuration) -> Result<(), String> {
        fs::create_dir_all(&self.roles.state)
            .map_err(|err| format!("firewall.store_failed: create {}: {err}", self.roles.state))?;
        let path = self.config_path();
        let data = serde_json::to_vec(&config).expect("firewall configuration serializes");
        orbit_host::file_publish(
            &path,
            &data,
            orbit_host::FileMode {
                owner: None,
                mode: 0o600,
            },
        )
        .map_err(|err| format!("firewall.store_failed: {}: {err}", path.display()))
    }

    fn configured(&self) -> Result<Configuration, String> {
        self.load()?
            .ok_or_else(|| "firewall.store_failed: firewall was not restored".into())
    }

    fn ports(&self, config: Configuration) -> TransportPorts {
        config
            .transport_ports
            .unwrap_or_else(|| initial_ports(self.roles, &self.wg_config))
    }

    fn firewall(&self, mode: PolicyMode, ports: TransportPorts) -> Firewall<N> {
        Firewall {
            netfilter: self.netfilter,
            table: table(&self.roles.prefix),
            dir: Path::new(&self.roles.state).join("firewall"),
            policy: host_policy_for(
                self.roles,
                mode,
                ssh_ports_from_disk(Path::new("/etc/ssh")),
                ports,
            ),
        }
    }

    fn restore(&self, probe: impl FnOnce() -> io::Result<PolicyMode>) -> Result<bool, String> {
        let _guard = LOCK.lock().expect("firewall lock is poisoned");
        let config = match self.load()? {
            Some(config) => config,
            None => {
                let config = Configuration {
                    mode: check_mode(probe).unwrap_or(PolicyMode::Enforce),
                    transport_ports: None,
                };
                self.save(config)?;
                config
            }
        };
        self.firewall(config.mode, self.ports(config))
            .sync()
            .map_err(|err| err.to_string())
    }

    fn configure(
        &self,
        ports: Option<TransportPorts>,
        probe: impl FnOnce() -> Option<PolicyMode>,
    ) -> Result<(), String> {
        let _guard = LOCK.lock().expect("firewall lock is poisoned");
        let current = self.configured()?;
        let next = Configuration {
            mode: probe().unwrap_or(current.mode),
            transport_ports: ports.or(current.transport_ports),
        };
        if next != current {
            self.save(next)?;
        }
        self.firewall(next.mode, self.ports(next))
            .sync()
            .map(drop)
            .map_err(|err| err.to_string())
    }

    fn observe(
        &self,
        probe: impl FnOnce() -> io::Result<PolicyMode>,
    ) -> Result<Option<FirewallState>, String> {
        let _guard = LOCK.lock().expect("firewall lock is poisoned");
        let Some(config) = self.load()? else {
            return Ok(None);
        };
        let observed = check_mode(probe);
        let ports = self.ports(config);
        let in_sync = match self.firewall(config.mode, ports).list() {
            Ok(report) => Some(report.in_sync),
            Err(error) => {
                tracing::warn!(%error, "cannot read firewall table");
                None
            }
        };
        Ok(Some(FirewallState {
            mode: config.mode,
            detected_mode: observed,
            transport_ports: config.transport_ports,
            in_sync,
        }))
    }
}

fn with_firewall<T>(
    roles: &roles::Settings,
    run: impl FnOnce(Firewall<NodeNetfilter>) -> Result<T, orbit_firewall::Failure>,
) -> Result<T, String> {
    let _guard = LOCK.lock().expect("firewall lock is poisoned");
    let host = HostFirewall::system(roles);
    let config = host.configured()?;
    run(host.firewall(config.mode, host.ports(config))).map_err(|err| err.to_string())
}

/// Parses Gateway transport configuration on role changes.
pub(super) fn parse_ports(params: &Value) -> Result<Option<TransportPorts>, String> {
    Option::<TransportPorts>::deserialize(&params["transport_ports"])
        .map_err(|err| format!("invalid transport_ports: {err}"))
}

fn ensure(ctx: &Context, action: Verdict, params: &Value) -> Result<Value, String> {
    let input = Mutation::<RuleInput>::deserialize(params).map_err(|_| "firewall.input_invalid")?;
    let rule = rules::rule_input(action, input.rule)?;
    with_firewall(&ctx.roles, |fw| fw.ensure(rule))
}

/// `firewall.allow`.
pub fn allow(ctx: &Context, params: &Value) -> Result<Value, String> {
    ensure(ctx, Verdict::Allow, params)
}

/// `firewall.deny`.
pub fn deny(ctx: &Context, params: &Value) -> Result<Value, String> {
    ensure(ctx, Verdict::Deny, params)
}

/// `firewall.remove`.
pub fn remove(ctx: &Context, params: &Value) -> Result<Value, String> {
    let input =
        Mutation::<IdentityInput>::deserialize(params).map_err(|_| "firewall.input_invalid")?;
    let identity = rules::identity_input(input.rule)?;
    with_firewall(&ctx.roles, |fw| fw.remove(identity))
}

/// `firewall.list`.
pub fn list(ctx: &Context) -> Result<Report, String> {
    with_firewall(&ctx.roles, |fw| fw.list())
}

/// Loads the persisted policy and rules before connecting to NATS.
pub fn restore(roles: &roles::Settings) -> Result<(), String> {
    let changed = HostFirewall::system(roles).restore(probe_mode)?;
    tracing::info!(changed, "firewall rules restored");
    Ok(())
}

/// Persists Gateway transport configuration and projects it with the current role marks and rules.
pub(super) fn sync(roles: &roles::Settings, ports: Option<TransportPorts>) -> Result<(), String> {
    configure(roles, ports, || None)
}

/// Rechecks the external firewall and projects the confirmed mode, transport configuration and rules.
pub(crate) fn reconcile(
    roles: &roles::Settings,
    ports: Option<TransportPorts>,
) -> Result<(), String> {
    configure(roles, ports, || check_mode(probe_mode))
}

fn configure(
    roles: &roles::Settings,
    ports: Option<TransportPorts>,
    probe: impl FnOnce() -> Option<PolicyMode>,
) -> Result<(), String> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        tracing::debug!("skipping firewall sync without root privileges");
        return Ok(());
    }
    HostFirewall::system(roles).configure(ports, probe)
}

/// Checks for mode and table drift on the existing node-state observation cadence.
pub(crate) fn observe(roles: &roles::Settings) -> Option<FirewallState> {
    match HostFirewall::system(roles).observe(probe_mode) {
        Ok(state) => state,
        Err(error) => {
            tracing::warn!(%error, "cannot read firewall configuration");
            None
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::{Cell, RefCell};

    use orbit_firewall::Failure;
    use orbit_firewall::nft::{Expr, Ruleset, Verdict as NftVerdict};
    use orbit_firewall::store::{Live, LiveRule};

    use super::*;

    #[derive(Default)]
    pub(crate) struct TestKernel {
        table: RefCell<Option<Ruleset>>,
        fail_replace: Cell<bool>,
    }

    impl Netfilter for &TestKernel {
        fn replace(&self, ruleset: &Ruleset) -> Result<(), Failure> {
            if self.fail_replace.get() {
                return Err(Failure::from("firewall.apply_failed"));
            }
            self.table.replace(Some(ruleset.clone()));
            Ok(())
        }

        fn remove(&self, _: &str) -> Result<(), Failure> {
            self.reboot();
            Ok(())
        }

        fn read(&self, _: &str) -> Result<Live, Failure> {
            Ok(self
                .table
                .borrow()
                .as_ref()
                .map(|table| Live {
                    present: true,
                    comment: Some(table.comment.clone()),
                    rules: table
                        .rules
                        .iter()
                        .map(|r| LiveRule {
                            chain: r.chain.clone(),
                            comment: r.comment.clone(),
                            exprs: r.exprs.clone(),
                        })
                        .collect(),
                })
                .unwrap_or_default())
        }
    }

    impl TestKernel {
        fn host<'a>(&'a self, roles: &'a roles::Settings) -> HostFirewall<'a, &'a Self> {
            HostFirewall {
                roles,
                netfilter: self,
                wg_config: Path::new(&roles.state).join("wireguard.conf"),
            }
        }

        pub(crate) fn restore(
            &self,
            roles: &roles::Settings,
            probe: impl FnOnce() -> io::Result<PolicyMode>,
        ) -> Result<(), String> {
            self.host(roles).restore(probe).map(drop)
        }

        pub(crate) fn configure(
            &self,
            roles: &roles::Settings,
            ports: Option<TransportPorts>,
        ) -> Result<(), String> {
            self.host(roles).configure(ports, || None)
        }

        pub(crate) fn reboot(&self) {
            self.table.replace(None);
        }

        pub(crate) fn ruleset(&self) -> Ruleset {
            self.table.borrow().clone().expect("firewall table loaded")
        }

        pub(crate) fn save_deny(&self, roles: &roles::Settings) {
            let host = self.host(roles);
            let config = host.configured().unwrap();
            let rule = rules::rule_input(
                Verdict::Deny,
                RuleInput {
                    id: 1,
                    port: "5432".into(),
                    protocol: "tcp".into(),
                    source: "any".into(),
                },
            )
            .unwrap();
            host.firewall(config.mode, host.ports(config))
                .ensure(rule)
                .unwrap();
        }

        pub(crate) fn assert_deny(&self) {
            assert!(self.ruleset().rules.iter().any(|rule| {
                rule.chain == "input"
                    && rule.comment == "orbit:rule-1"
                    && rule.exprs.last() == Some(&Expr::Verdict(NftVerdict::Drop))
            }));
        }
    }

    fn assert_default_drop(ruleset: &Ruleset, drop: bool) {
        for name in ["input", "forward"] {
            assert!(
                ruleset.chains.iter().any(|chain| {
                    chain.name == name && chain.base.is_some_and(|(_, _, policy)| policy == drop)
                }),
                "chain {name} has the wrong policy"
            );
        }
    }

    fn settings(dir: &tempfile::TempDir) -> roles::Settings {
        let mut settings = roles::tests::settings("orbit");
        settings.state = dir.path().to_str().unwrap().into();
        settings
    }

    fn failing_probe() -> io::Result<PolicyMode> {
        Err(io::Error::other("ufw status failed"))
    }

    #[test]
    fn first_boot_with_failed_probe_enforces_default_drop() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        assert!(host.restore(failing_probe).unwrap());
        assert_default_drop(&kernel.ruleset(), true);
        let observed = host.observe(failing_probe).unwrap().unwrap();
        assert_eq!(observed.mode, PolicyMode::Enforce);
        assert_eq!(observed.detected_mode, None);
        assert_eq!(observed.in_sync, Some(true));
    }

    #[test]
    fn boot_restores_coexistence_and_saved_denies_without_probing() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        kernel
            .restore(&settings, || Ok(PolicyMode::Coexist))
            .unwrap();
        kernel.save_deny(&settings);
        kernel.reboot();

        let probes = Cell::new(0);
        kernel
            .restore(&settings, || {
                probes.set(probes.get() + 1);
                failing_probe()
            })
            .unwrap();
        assert_eq!(probes.get(), 0);
        assert_default_drop(&kernel.ruleset(), false);
        kernel.assert_deny();
    }

    #[test]
    fn mode_drift_is_observed_and_retried_without_removing_the_table() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
        kernel.save_deny(&settings);
        let probe = || Ok(PolicyMode::Enforce);
        let observed = host.observe(probe).unwrap().unwrap();
        assert_eq!(observed.mode, PolicyMode::Coexist);
        assert_eq!(observed.detected_mode, Some(PolicyMode::Enforce));
        assert!(observed.needs_reconcile());

        kernel.fail_replace.set(true);
        assert!(host.configure(None, || check_mode(probe)).is_err());
        assert_default_drop(&kernel.ruleset(), false);
        kernel.assert_deny();
        assert!(host.observe(probe).unwrap().unwrap().needs_reconcile());

        kernel.fail_replace.set(false);
        host.configure(None, || check_mode(probe)).unwrap();
        assert_default_drop(&kernel.ruleset(), true);
        kernel.assert_deny();
        assert!(!host.observe(probe).unwrap().unwrap().needs_reconcile());

        kernel.reboot();
        host.restore(failing_probe).unwrap();
        assert_default_drop(&kernel.ruleset(), true);
        kernel.assert_deny();
    }

    fn test_ports() -> TransportPorts {
        TransportPorts {
            nats: NonZeroU16::new(4252).unwrap(),
            agent_nats: NonZeroU16::new(4253).unwrap(),
            realtime: NonZeroU16::new(4254),
            wireguard: NonZeroU16::new(51821),
        }
    }

    #[test]
    fn first_boot_uses_local_nats_and_wireguard_configuration() {
        let mut settings = roles::tests::settings("orbit");
        settings.firewall_ports.agent_nats = NonZeroU16::new(4253).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("orbit.conf");
        assert_eq!(initial_ports(&settings, &config).wireguard, None);
        fs::write(
            &config,
            "[Interface]\nListenPort = 51821 # configured\n[Peer]\n",
        )
        .unwrap();
        let ports = initial_ports(&settings, &config);
        assert_eq!(ports.agent_nats.get(), 4253);
        assert_eq!(ports.wireguard.unwrap().get(), 51821);
    }

    #[test]
    fn the_table_follows_the_name_prefix() {
        assert_eq!(table("orbit"), "orbit_firewall");
        assert_eq!(table("orbit-omega"), "orbit_omega_firewall");
        assert!(orbit_firewall::policy::table_name(&table(&"a-".repeat(13))));
    }

    #[test]
    fn parse_sshd_ports_reads_directives_and_ignores_comments() {
        let cfg = "\
# Port 9999
Port 2222
  port   2200 # custom
PermitRootLogin no
Port 0
Port invalid
";
        assert_eq!(parse_sshd_ports(cfg), vec![2222, 2200]);
    }

    #[test]
    fn ingress_opens_its_configured_caddy_ports() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = roles::tests::settings("orbit");
        settings.state = dir.path().to_string_lossy().into_owned();
        fs::create_dir_all(settings.role_marks()).unwrap();
        fs::write(format!("{}/ingress", settings.role_marks()), "digest").unwrap();
        let settings = settings.with_role_settings(&orbit_proto::RoleSettings {
            caddy_http_port: Some(8081),
            caddy_https_port: Some(8444),
            ..Default::default()
        });

        let policy = host_policy_for(&settings, PolicyMode::Enforce, vec![22], test_ports());
        let ports: Vec<_> = policy
            .role_ports
            .iter()
            .map(|p| (p.protocol, p.port))
            .collect();
        assert_eq!(
            ports,
            [
                (Protocol::Tcp, 8081),
                (Protocol::Tcp, 8444),
                (Protocol::Udp, 8444)
            ]
        );
    }

    #[test]
    fn host_policy_maps_installed_roles_without_exposing_database_ports_to_wan() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = roles::tests::settings("orbit");
        s.state = dir.path().to_string_lossy().into_owned();
        s.http_port = 80;
        s.https_port = 443;
        s.mailpit_smtp_port = 1125;
        let marks = s.role_marks();
        fs::create_dir_all(&marks).unwrap();
        for r in ["gateway", "app-dev", "database", "vpn"] {
            fs::write(format!("{marks}/{r}"), "digest").unwrap();
        }

        let policy = host_policy_for(&s, PolicyMode::Enforce, vec![22, 2222], test_ports());
        assert_eq!(policy.mode, PolicyMode::Enforce);
        assert_eq!(policy.ssh_ports, vec![22, 2222]);
        assert_eq!(policy.wireguard_interface.as_deref(), Some("orbit"));
        assert_eq!(policy.wireguard_ports, vec![51821]);
        assert_eq!(policy.incus_bridge.as_deref(), Some("orbitinst0"));
        assert_eq!(policy.bridge_input_ports, vec![3128, 1125, 8443]);
        assert_eq!(
            policy.role_ports,
            vec![
                ServicePort {
                    label: "http".into(),
                    protocol: Protocol::Tcp,
                    port: 80,
                },
                ServicePort {
                    label: "https".into(),
                    protocol: Protocol::Tcp,
                    port: 443,
                },
                ServicePort {
                    label: "https-quic".into(),
                    protocol: Protocol::Udp,
                    port: 443,
                },
                ServicePort {
                    label: "nats".into(),
                    protocol: Protocol::Tcp,
                    port: 4252,
                },
                ServicePort {
                    label: "nats-agent".into(),
                    protocol: Protocol::Tcp,
                    port: 4253,
                },
                ServicePort {
                    label: "nats-realtime".into(),
                    protocol: Protocol::Tcp,
                    port: 4254,
                },
            ]
        );
        assert!(
            !policy
                .role_ports
                .iter()
                .any(|p| p.port == 5432 || p.port == 3306 || p.port == 6379),
            "database ports must never be exposed via public role ports"
        );
        assert!(
            !policy.role_ports.iter().any(|p| p.port == 53),
            "private DNS must stay on WireGuard interface, never WAN"
        );

        let coexist = host_policy_for(&s, PolicyMode::Coexist, vec![22], test_ports());
        assert_eq!(coexist, HostPolicy::coexist());
    }
}
