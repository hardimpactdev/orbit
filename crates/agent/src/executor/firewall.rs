//! `firewall.*`: Orbit's host firewall policy and operator rules in the node's own nftables table (crate
//! `orbit-firewall`).
//!
//! The table is `<prefix>_firewall` in the `inet` family, with `-` in the name prefix written as `_`: `orbit_firewall`,
//! or `orbit_alt_firewall` on a node shared with another Orbit installation. The rules file is in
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
use orbit_firewall::policy::{
    HostPolicy, LanDatabase, LanPeerPort, PolicyMode, Protocol, ServicePort,
};
use orbit_firewall::rules::{self, Verdict};
use orbit_firewall::store::{Firewall, Netfilter, RULES_FILE};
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
    let wg_iface = effective.wireguard_interface();
    let wireguard_interface =
        orbit_firewall::policy::valid_interface(wg_iface).then(|| wg_iface.to_owned());
    let incus_bridge = Some(roles::instances::bridge(&effective));
    let mut bridge_input_ports = vec![
        roles::egress::PORT,
        effective.mailpit_smtp_port,
        roles::access::INSTANCE_REVERB_PORT,
    ];
    let installed_roles = role::installed_roles(&effective.role_marks());
    // The `dns` role answers on the WireGuard interface, which the floor admits whole, and on the LAN address its
    // published zone names: only that address's /24 reaches port 53 there.
    let lan_dns = if installed_roles.iter().any(|role| role == "dns") {
        roles::dns::published_lan(&effective).into_iter().collect()
    } else {
        Vec::new()
    };
    if roles::ai_forwarder::enabled(&effective)
        && installed_roles.iter().any(|role| role == "app-dev")
    {
        bridge_input_ports.push(orbit_ai_forwarder::PORT);
    }
    let mut role_ports = Vec::new();
    // `gateway` keeps the broker transport ports until the broker cutover (`broker_external`), after which the `nats`
    // node owns the agent and WebSocket ports. A node holding both opens each port once.
    let mut transport = BTreeSet::new();
    for installed in installed_roles {
        match installed.as_str() {
            role @ ("gateway" | "nats") => {
                let broker = role == "nats" || !ports.broker_external;
                for (label, port) in [
                    ("nats", Some(ports.nats)),
                    ("nats-agent", broker.then_some(ports.agent_nats)),
                    ("nats-realtime", ports.realtime.filter(|_| broker)),
                ] {
                    if let Some(port) = port.filter(|&p| transport.insert(p)) {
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
        confined_process_ports: false,
        ssh_ports: ssh.into_iter().collect(),
        wireguard_interface,
        wireguard_ports: ports.wireguard.into_iter().map(NonZeroU16::get).collect(),
        incus_bridge,
        bridge_input_ports,
        role_ports,
        lan_databases: Vec::new(),
        lan_peers: Vec::new(),
        lan_dns,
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

#[derive(Deserialize)]
struct LegacyRules {
    ports: Option<LegacyPorts>,
}

#[derive(Deserialize)]
struct LegacyPorts {
    nats: Option<NonZeroU16>,
    agent_nats: NonZeroU16,
    realtime: Option<NonZeroU16>,
    wireguard: Option<NonZeroU16>,
}

/// Joins the node's persisted configuration with its rules and netlink table.
struct HostFirewall<'a, N> {
    roles: &'a roles::Settings,
    netfilter: N,
    wg_config: PathBuf,
    process_ports_ready: fn(&roles::Settings) -> bool,
}

impl<'a> HostFirewall<'a, NodeNetfilter> {
    fn system(roles: &'a roles::Settings) -> Self {
        Self {
            roles,
            netfilter: NodeNetfilter,
            process_ports_ready: |roles| {
                super::processes::egress::descriptor(roles).is_file()
                    && NodeNetfilter::process_ports_ready().unwrap_or(false)
            },
            wg_config: orbit_agent_vpn::Host::system(roles.wireguard_interface(), &roles.prefix)
                .config(),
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

    fn initial_transport_ports(&self) -> Result<Option<TransportPorts>, String> {
        if let Some(ports) = self.roles.firewall_ports {
            return Ok(Some(ports));
        }
        let path = self.rules_dir().join(RULES_FILE);
        let fail = |err: &dyn std::fmt::Display| {
            format!("firewall.store_failed: {}: {err}", path.display())
        };
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(fail(&err)),
        };
        let legacy: LegacyRules = serde_json::from_slice(&bytes).map_err(|err| fail(&err))?;
        Ok(legacy.ports.map(|ports| TransportPorts {
            nats: ports
                .nats
                .unwrap_or(TransportPorts::bootstrap(ports.agent_nats).nats),
            agent_nats: ports.agent_nats,
            realtime: ports.realtime,
            wireguard: ports.wireguard,
            broker_external: false,
        }))
    }

    fn rules_dir(&self) -> PathBuf {
        Path::new(&self.roles.state).join("firewall")
    }

    fn lan_databases_path(&self) -> PathBuf {
        Path::new(&self.roles.state).join("firewall-lan-databases.json")
    }

    fn lan_databases(&self) -> Result<std::collections::BTreeMap<String, LanDatabase>, String> {
        match fs::read(self.lan_databases_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Default::default()),
            Err(error) => Err(error.to_string()),
        }
    }

    fn lan_peers_path(&self) -> PathBuf {
        Path::new(&self.roles.state).join("lan_peers.json")
    }

    fn lan_peers(&self) -> Result<std::collections::BTreeMap<String, LanPeerPort>, String> {
        match fs::read(self.lan_peers_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Default::default()),
            Err(error) => Err(error.to_string()),
        }
    }

    fn firewall(&self, mode: PolicyMode, ports: Option<TransportPorts>) -> Firewall<N> {
        let ports = ports.unwrap_or_else(|| TransportPorts::bootstrap(self.roles.agent_nats_port));
        let mut policy = host_policy_for(
            self.roles,
            mode,
            ssh_ports_from_disk(Path::new("/etc/ssh")),
            ports,
        );
        if mode == PolicyMode::Enforce {
            policy.confined_process_ports = (self.process_ports_ready)(self.roles);
            match self.lan_databases() {
                Ok(records) => policy
                    .lan_databases
                    .extend(records.into_values().collect::<BTreeSet<_>>()),
                Err(error) => tracing::warn!(%error, "cannot read the LAN database policy"),
            }
            match self.lan_peers() {
                Ok(records) => policy
                    .lan_peers
                    .extend(records.into_values().collect::<BTreeSet<_>>()),
                Err(error) => tracing::warn!(%error, "cannot read the LAN peer policy"),
            }
            // The Gateway supplies the fleet port; the node's WireGuard config owns its local listener.
            match wireguard_listen_port(&self.wg_config) {
                Ok(port) => policy.wireguard_ports.extend(port.map(NonZeroU16::get)),
                Err(error) => tracing::warn!(%error, "cannot read the local WireGuard ListenPort"),
            }
        }
        Firewall {
            netfilter: self.netfilter,
            table: table(&self.roles.prefix),
            dir: self.rules_dir(),
            policy,
        }
    }

    #[cfg(test)]
    fn restore(&self, probe: impl FnOnce() -> io::Result<PolicyMode>) -> Result<bool, String> {
        self.restore_with(probe, || Ok(false))
    }

    fn restore_with(
        &self,
        probe: impl FnOnce() -> io::Result<PolicyMode>,
        install: impl FnOnce() -> Result<bool, String>,
    ) -> Result<bool, String> {
        let _guard = LOCK.lock().expect("firewall lock is poisoned");
        let current = self.load()?;
        let mode = if current.is_none() {
            check_mode(probe)
        } else {
            None
        };
        let base = HostFirewall {
            roles: self.roles,
            netfilter: self.netfilter,
            wg_config: self.wg_config.clone(),
            process_ports_ready: |_| false,
        };
        let changed = base.apply(current, mode, None)?;
        if install()? {
            return Ok(self.apply(self.load()?, mode, None)? || changed);
        }
        Ok(changed)
    }

    fn configure(
        &self,
        ports: Option<TransportPorts>,
        probe: impl FnOnce() -> Option<PolicyMode>,
    ) -> Result<(), String> {
        let _guard = LOCK.lock().expect("firewall lock is poisoned");
        self.apply(self.load()?, probe(), ports).map(drop)
    }

    fn apply(
        &self,
        current: Option<Configuration>,
        mode: Option<PolicyMode>,
        ports: Option<TransportPorts>,
    ) -> Result<bool, String> {
        let Some(mode) = mode.or(current.map(|config| config.mode)) else {
            if ports.is_some() {
                return Err("firewall.mode_unknown: cannot apply new transport ports".into());
            }
            let firewall = self.firewall(PolicyMode::Coexist, None);
            if self
                .netfilter
                .read(&firewall.table)
                .map_err(|err| err.to_string())?
                .present
            {
                return Ok(false);
            }
            return firewall.sync().map_err(|err| err.to_string());
        };
        // Docker can keep its LAN listeners across a firewall mode change.
        if mode == PolicyMode::Coexist
            && current.is_none_or(|config| config.mode == PolicyMode::Enforce)
            && !self.lan_databases()?.is_empty()
        {
            return Err("firewall.lan_databases_active: remove managed database LAN binds before switching to coexistence".into());
        }
        let transport_ports = match ports.or(current.and_then(|config| config.transport_ports)) {
            Some(ports) => Some(ports),
            None => self.initial_transport_ports()?,
        };
        let next = Configuration {
            mode,
            transport_ports,
        };
        let changed = self
            .firewall(mode, transport_ports)
            .sync()
            .map_err(|err| err.to_string())?;
        if Some(next) != current {
            self.save(next)?;
        }
        Ok(changed)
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
        let in_sync = match self.firewall(config.mode, config.transport_ports).list() {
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

    fn set_lan_database(
        &self,
        slug: &str,
        listener: Option<LanDatabase>,
    ) -> Result<Option<LanDatabase>, String> {
        let _guard = LOCK.lock().expect("firewall lock is poisoned");
        let mut records = self.lan_databases()?;
        if listener.is_none() && !records.contains_key(slug) {
            return Ok(None);
        }
        let config = self.load()?;
        if listener.is_some() && config.is_none_or(|config| config.mode != PolicyMode::Enforce) {
            return Ok(None);
        }
        let config = config.ok_or("firewall.store_failed: firewall was not restored")?;
        match listener {
            Some(listener) => records.insert(slug.to_owned(), listener),
            None => records.remove(slug),
        };
        let mut firewall = self.firewall(config.mode, config.transport_ports);
        let previous = std::mem::take(&mut firewall.policy.lan_databases);
        if config.mode == PolicyMode::Enforce {
            firewall
                .policy
                .lan_databases
                .extend(records.values().copied().collect::<BTreeSet<_>>());
        }
        firewall.sync().map_err(|error| error.to_string())?;
        let data = serde_json::to_vec(&records).map_err(|error| error.to_string())?;
        let saved = orbit_host::file_publish(
            &self.lan_databases_path(),
            &data,
            orbit_host::FileMode {
                owner: None,
                mode: 0o600,
            },
        );
        if let Err(error) = saved {
            firewall.policy.lan_databases = previous;
            firewall.sync().map_err(|rollback| {
                format!("save LAN database policy: {error}; restore: {rollback}")
            })?;
            return Err(format!("save LAN database policy: {error}"));
        }
        Ok(listener)
    }

    fn set_lan_peer(
        &self,
        key: &str,
        peer: Option<LanPeerPort>,
    ) -> Result<Option<LanPeerPort>, String> {
        let _guard = LOCK.lock().expect("firewall lock is poisoned");
        let mut records = self.lan_peers()?;
        if peer.is_none() && !records.contains_key(key) {
            return Ok(None);
        }
        let config = self.load()?;
        if peer.is_some() && config.is_none_or(|config| config.mode != PolicyMode::Enforce) {
            return Ok(None);
        }
        let config = config.ok_or("firewall.store_failed: firewall was not restored")?;
        match peer {
            Some(peer) => records.insert(key.to_owned(), peer),
            None => records.remove(key),
        };
        let mut firewall = self.firewall(config.mode, config.transport_ports);
        let previous = std::mem::take(&mut firewall.policy.lan_peers);
        if config.mode == PolicyMode::Enforce {
            firewall
                .policy
                .lan_peers
                .extend(records.values().copied().collect::<BTreeSet<_>>());
        }
        firewall.sync().map_err(|error| error.to_string())?;
        let data = serde_json::to_vec(&records).map_err(|error| error.to_string())?;
        let saved = orbit_host::file_publish(
            &self.lan_peers_path(),
            &data,
            orbit_host::FileMode {
                owner: None,
                mode: 0o600,
            },
        );
        if let Err(error) = saved {
            firewall.policy.lan_peers = previous;
            firewall.sync().map_err(|rollback| {
                format!("save LAN peer policy: {error}; restore: {rollback}")
            })?;
            return Err(format!("save LAN peer policy: {error}"));
        }
        Ok(peer)
    }

    fn remove_lan_peers_with_prefix(&self, prefix: &str) -> Result<usize, String> {
        let _guard = LOCK.lock().expect("firewall lock is poisoned");
        let mut records = self.lan_peers()?;
        let before = records.len();
        records.retain(|key, _| !key.starts_with(prefix));
        let removed = before - records.len();
        if removed == 0 {
            return Ok(0);
        }
        let config = self.load()?;
        if let Some(config) = config {
            let mut firewall = self.firewall(config.mode, config.transport_ports);
            let previous = std::mem::take(&mut firewall.policy.lan_peers);
            if config.mode == PolicyMode::Enforce {
                firewall
                    .policy
                    .lan_peers
                    .extend(records.values().copied().collect::<BTreeSet<_>>());
            }
            firewall.sync().map_err(|error| error.to_string())?;
            let data = serde_json::to_vec(&records).map_err(|error| error.to_string())?;
            let saved = orbit_host::file_publish(
                &self.lan_peers_path(),
                &data,
                orbit_host::FileMode {
                    owner: None,
                    mode: 0o600,
                },
            );
            if let Err(error) = saved {
                firewall.policy.lan_peers = previous;
                firewall.sync().map_err(|rollback| {
                    format!("save LAN peer policy: {error}; restore: {rollback}")
                })?;
                return Err(format!("save LAN peer policy: {error}"));
            }
        } else {
            let data = serde_json::to_vec(&records).map_err(|error| error.to_string())?;
            orbit_host::file_publish(
                &self.lan_peers_path(),
                &data,
                orbit_host::FileMode {
                    owner: None,
                    mode: 0o600,
                },
            )
            .map_err(|error| format!("save LAN peer policy: {error}"))?;
        }
        Ok(removed)
    }
}

/// Installs the scoped LAN policy before returning a listener the database can publish.
pub(super) fn set_lan_database(
    settings: &roles::Settings,
    slug: &str,
    listener: Option<LanDatabase>,
) -> Result<Option<LanDatabase>, String> {
    HostFirewall::system(settings).set_lan_database(slug, listener)
}

/// Installs a scoped private-LAN `/32` input rule for `key` -> `peer`.
pub(super) fn set_lan_peer(
    settings: &roles::Settings,
    key: &str,
    peer: LanPeerPort,
) -> Result<Option<LanPeerPort>, String> {
    HostFirewall::system(settings).set_lan_peer(key, Some(peer))
}

/// Removes a previously registered private-LAN peer rule for `key`.
pub(super) fn remove_lan_peer(settings: &roles::Settings, key: &str) -> Result<(), String> {
    HostFirewall::system(settings)
        .set_lan_peer(key, None)
        .map(drop)
}

/// Removes all registered private-LAN peer rules whose key starts with `prefix`.
pub(super) fn remove_lan_peers_with_prefix(
    settings: &roles::Settings,
    prefix: &str,
) -> Result<usize, String> {
    HostFirewall::system(settings).remove_lan_peers_with_prefix(prefix)
}

fn failure(error: orbit_firewall::Failure) -> orbit_proto::ActionError {
    orbit_proto::ActionError::from(error.to_string()).with_code(error.code)
}

fn with_firewall<T>(
    roles: &roles::Settings,
    run: impl FnOnce(Firewall<NodeNetfilter>) -> Result<T, orbit_firewall::Failure>,
) -> Result<T, orbit_proto::ActionError> {
    let _guard = LOCK.lock().expect("firewall lock is poisoned");
    let host = HostFirewall::system(roles);
    let config = host.configured()?;
    run(host.firewall(config.mode, config.transport_ports)).map_err(failure)
}

/// Parses Gateway transport configuration on role changes.
pub(super) fn parse_ports(params: &Value) -> Result<Option<TransportPorts>, String> {
    Option::<TransportPorts>::deserialize(&params["transport_ports"])
        .map_err(|err| format!("invalid transport_ports: {err}"))
}

fn ensure(
    ctx: &Context,
    action: Verdict,
    params: &Value,
) -> Result<Value, orbit_proto::ActionError> {
    let input = Mutation::<RuleInput>::deserialize(params).map_err(|_| {
        orbit_proto::ActionError::from("firewall.input_invalid").with_code("firewall.input_invalid")
    })?;
    let rule = rules::rule_input(action, input.rule)
        .map_err(|code| orbit_proto::ActionError::from(code).with_code(code))?;
    with_firewall(&ctx.roles, |fw| fw.ensure(rule))
}

/// `firewall.allow`.
pub fn allow(ctx: &Context, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    ensure(ctx, Verdict::Allow, params)
}

/// `firewall.deny`.
pub fn deny(ctx: &Context, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    ensure(ctx, Verdict::Deny, params)
}

/// `firewall.remove`.
pub fn remove(ctx: &Context, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    let input = Mutation::<IdentityInput>::deserialize(params).map_err(|_| {
        orbit_proto::ActionError::from("firewall.input_invalid").with_code("firewall.input_invalid")
    })?;
    let identity = rules::identity_input(input.rule)
        .map_err(|code| orbit_proto::ActionError::from(code).with_code(code))?;
    with_firewall(&ctx.roles, |fw| fw.remove(&identity))
}

/// `firewall.list`.
pub fn list(ctx: &Context) -> Result<Report, String> {
    with_firewall(&ctx.roles, |fw| fw.list()).map_err(|error| error.to_string())
}

/// Loads the persisted policy and rules before connecting to NATS.
pub fn restore(roles: &roles::Settings) -> Result<(), String> {
    // Replica relays are process-owned. Their sockets cannot survive an agent restart.
    remove_lan_peers_with_prefix(roles, "replica:")?;
    let changed = HostFirewall::system(roles).restore_with(probe_mode, || {
        if !super::processes::egress::descriptor(roles)
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            return Ok(false);
        }
        super::processes::egress::install_hook(roles).map_err(|e| e.to_string())?;
        NodeNetfilter::classify_process_ports().map_err(|e| e.to_string())?;
        Ok(true)
    })?;
    tracing::info!(changed, "firewall rules restored");
    Ok(())
}

/// Prepare private forwarding before accepting a confined Process. A missing or damaged
/// classifier first withdraws mark admission, including permissions from a previous agent.
pub(super) fn prepare_process_ports(roles: &roles::Settings) -> Result<(), String> {
    let host = HostFirewall::system(roles);
    if (host.process_ports_ready)(roles) {
        return host.configure(None, || None);
    }
    host.restore_with(probe_mode, || {
        NodeNetfilter::classify_process_ports().map_err(|e| e.to_string())?;
        Ok(true)
    })
    .map(drop)
}

/// Persists Gateway transport configuration and projects it with the current role marks and rules.
pub(crate) fn sync(roles: &roles::Settings, ports: Option<TransportPorts>) -> Result<(), String> {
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
    use orbit_firewall::store::Live;

    use super::*;

    #[derive(Default)]
    pub(crate) struct TestKernel {
        table: RefCell<Option<Ruleset>>,
        fail_replace: Cell<bool>,
        wg_config: Option<PathBuf>,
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
                    chains: table.chains.clone(),
                    rules: table.rules.clone(),
                })
                .unwrap_or_default())
        }
    }

    impl TestKernel {
        pub(crate) fn with_wireguard_config(path: PathBuf) -> Self {
            Self {
                wg_config: Some(path),
                ..Self::default()
            }
        }

        fn host<'a>(&'a self, roles: &'a roles::Settings) -> HostFirewall<'a, &'a Self> {
            HostFirewall {
                roles,
                netfilter: self,
                process_ports_ready: |_| false,
                wg_config: self
                    .wg_config
                    .clone()
                    .unwrap_or_else(|| Path::new(&roles.state).join("wireguard.conf")),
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

        pub(crate) fn set_lan_peer(
            &self,
            roles: &roles::Settings,
            key: &str,
            peer: Option<LanPeerPort>,
        ) -> Result<Option<LanPeerPort>, String> {
            self.host(roles).set_lan_peer(key, peer)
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
            host.firewall(config.mode, config.transport_ports)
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
    fn classifier_failure_leaves_the_host_floor_and_withdraws_stale_mark_admission() {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        let kernel = TestKernel::default();
        let mut host = kernel.host(&roles);
        host.process_ports_ready = |_| true;
        host.restore_with(|| Ok(PolicyMode::Enforce), || Ok(true))
            .unwrap();
        let has = |label| {
            kernel
                .table
                .borrow()
                .as_ref()
                .unwrap()
                .rules
                .iter()
                .any(|r| r.comment == label)
        };
        assert!(has("floor:process-private"));
        host.process_ports_ready = |_| false;
        let failure = host.restore_with(failing_probe, || {
            assert!(has("floor:docker-private"));
            assert!(!has("floor:process-private"));
            Err("classifier failed".into())
        });
        assert!(failure.is_err());
        host.configure(None, || None).unwrap();
        assert!(has("floor:docker-private"));
        assert!(!has("floor:process-private"));
    }

    #[test]
    fn a_database_can_publish_its_lan_address_only_with_scoped_firewall_rules() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        let listener = LanDatabase {
            address: "10.20.30.40".parse().unwrap(),
            port: NonZeroU16::new(5432).unwrap(),
        };
        let has_lan_rule = || {
            kernel.table.borrow().as_ref().is_some_and(|table| {
                table
                    .rules
                    .iter()
                    .any(|rule| rule.chain == "forward" && rule.comment == "floor:lan-database")
            })
        };

        host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
        assert_eq!(host.set_lan_database("pg", Some(listener)).unwrap(), None);
        assert!(!has_lan_rule());

        host.configure(None, || Some(PolicyMode::Enforce)).unwrap();
        assert_eq!(
            host.set_lan_database("pg", Some(listener)).unwrap(),
            Some(listener)
        );
        assert!(has_lan_rule());
        assert!(host.configure(None, || Some(PolicyMode::Coexist)).is_err());
        assert!(has_lan_rule());

        host.set_lan_database("pg", None).unwrap();
        host.configure(None, || Some(PolicyMode::Coexist)).unwrap();
        assert!(!has_lan_rule());
    }

    #[test]
    fn lan_peer_rules_apply_persist_converge_and_remove_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        let peer = LanPeerPort {
            source: "192.168.6.11".parse().unwrap(),
            port: NonZeroU16::new(8444).unwrap(),
        };
        let has_peer_rule = || {
            kernel.table.borrow().as_ref().is_some_and(|table| {
                table
                    .rules
                    .iter()
                    .any(|rule| rule.chain == "input" && rule.comment == "floor:lan-peer")
            })
        };

        // Coexist mode leaves the table unchanged and does not fail.
        host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
        assert_eq!(
            host.set_lan_peer("incus-peer:worker-1", Some(peer))
                .unwrap(),
            None
        );
        assert!(!has_peer_rule());

        // Enforce mode installs the input rule and persists lan_peers.json.
        host.configure(None, || Some(PolicyMode::Enforce)).unwrap();
        assert_eq!(
            host.set_lan_peer("incus-peer:worker-1", Some(peer))
                .unwrap(),
            Some(peer)
        );
        assert!(has_peer_rule());
        assert!(host.lan_peers_path().exists());

        // Agent restart invalidates both temporary receivers but leaves the independent peer.
        host.set_lan_peer("replica:first", Some(peer)).unwrap();
        host.set_lan_peer("replica:second", Some(peer)).unwrap();
        assert_eq!(host.remove_lan_peers_with_prefix("replica:").unwrap(), 2);
        assert_eq!(host.remove_lan_peers_with_prefix("replica:").unwrap(), 0);
        let remaining = host.lan_peers().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining["incus-peer:worker-1"], peer);

        // A later firewall converge reloads lan_peers.json and retains the rule.
        host.configure(None, || None).unwrap();
        assert!(has_peer_rule());

        // A failing netfilter replace must not write the new peer to disk.
        let other = LanPeerPort {
            source: "192.168.6.12".parse().unwrap(),
            port: NonZeroU16::new(8444).unwrap(),
        };
        kernel.fail_replace.set(true);
        assert!(
            host.set_lan_peer("incus-peer:worker-2", Some(other))
                .is_err()
        );
        kernel.fail_replace.set(false);
        assert!(
            !host
                .lan_peers()
                .unwrap()
                .contains_key("incus-peer:worker-2")
        );

        // Removing the peer withdraws the rule and clears it from disk.
        host.set_lan_peer("incus-peer:worker-1", None).unwrap();
        assert!(!has_peer_rule());
        assert!(host.lan_peers().unwrap().is_empty());
    }

    #[test]
    fn remove_lan_peers_with_prefix_clears_only_matching_instance_rules() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        host.configure(None, || Some(PolicyMode::Enforce)).unwrap();

        let peer = |port| LanPeerPort {
            source: "192.168.6.12".parse().unwrap(),
            port: NonZeroU16::new(port).unwrap(),
        };
        host.set_lan_peer("incus-peer:worker-1", Some(peer(8444)))
            .unwrap();
        host.set_lan_peer("split-svc:42:ssr:20084", Some(peer(20_084)))
            .unwrap();
        host.set_lan_peer("split-svc:42:nightwatch:24084", Some(peer(24_084)))
            .unwrap();
        host.set_lan_peer("split-svc:99:ssr:20198", Some(peer(20_198)))
            .unwrap();

        assert_eq!(
            host.remove_lan_peers_with_prefix("split-svc:42:").unwrap(),
            2
        );
        // Repeat is a clean no-op.
        assert_eq!(
            host.remove_lan_peers_with_prefix("split-svc:42:").unwrap(),
            0
        );

        let remaining = host.lan_peers().unwrap();
        assert!(remaining.contains_key("incus-peer:worker-1"));
        assert!(remaining.contains_key("split-svc:99:ssr:20198"));
        assert_eq!(remaining.len(), 2);

        let lan_peer_rules: Vec<String> = kernel
            .ruleset()
            .rules
            .iter()
            .filter(|r| r.chain == "input" && r.comment == "floor:lan-peer")
            .map(|r| format!("{r:?}"))
            .collect();
        assert_eq!(lan_peer_rules.len(), 2, "{lan_peer_rules:?}");
        let be = |port: u16| format!("{:?}", port.to_be_bytes());
        assert!(lan_peer_rules.iter().any(|r| r.contains(&be(8_444))));
        assert!(lan_peer_rules.iter().any(|r| r.contains(&be(20_198))));
        assert!(!lan_peer_rules.iter().any(|r| r.contains(&be(20_084))));
        assert!(!lan_peer_rules.iter().any(|r| r.contains(&be(24_084))));
    }

    #[test]
    fn first_boot_with_failed_probe_uses_coexistence_until_retry_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        let rules = dir.path().join("firewall/rules.json");
        fs::create_dir(rules.parent().unwrap()).unwrap();
        fs::write(&rules, br#"{"rules":[{"id":1,"action":"deny","port":"5432","protocol":"tcp","source":"any"}]}"#)
            .unwrap();
        assert!(host.restore(failing_probe).unwrap());
        assert_default_drop(&kernel.ruleset(), false);
        kernel.assert_deny();
        assert!(!host.config_path().exists());
        assert!(host.observe(failing_probe).unwrap().is_none());

        host.configure(None, || check_mode(failing_probe)).unwrap();
        assert!(!host.config_path().exists());
        host.configure(None, || Some(PolicyMode::Coexist)).unwrap();
        assert_eq!(host.configured().unwrap().mode, PolicyMode::Coexist);
        assert_default_drop(&kernel.ruleset(), false);
        kernel.assert_deny();
    }

    #[test]
    fn first_boot_with_failed_probe_keeps_the_existing_table() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        host.firewall(PolicyMode::Enforce, Some(test_ports()))
            .sync()
            .unwrap();
        let previous = kernel.ruleset();

        assert!(!host.restore(failing_probe).unwrap());
        assert_eq!(kernel.ruleset(), previous);
        assert!(!host.config_path().exists());

        host.configure(None, || Some(PolicyMode::Enforce)).unwrap();
        assert_eq!(host.configured().unwrap().mode, PolicyMode::Enforce);
    }

    #[test]
    fn first_boot_migrates_gateway_transport_ports_and_keeps_operator_rules() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        fs::create_dir_all(settings.role_marks()).unwrap();
        fs::write(
            Path::new(&settings.role_marks()).join("gateway"),
            "installed",
        )
        .unwrap();
        fs::create_dir(dir.path().join("firewall")).unwrap();
        let rules_path = dir.path().join("firewall/rules.json");
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);

        // The original transport format had no realtime field. An operator allow for it still applies.
        for realtime in [Some(4254), None] {
            let mut ports =
                serde_json::json!({"nats": 4252, "agent_nats": 4253, "wireguard": 51821});
            let rules = if let Some(port) = realtime {
                ports["realtime"] = serde_json::json!(port);
                serde_json::json!([])
            } else {
                serde_json::json!([{"id": 1, "action": "allow", "port": "4254", "protocol": "tcp", "source": "any"}])
            };
            let legacy =
                serde_json::to_vec(&serde_json::json!({"rules": rules, "ports": ports})).unwrap();
            fs::write(&rules_path, &legacy).unwrap();
            host.restore(|| Ok(PolicyMode::Enforce)).unwrap();
            let expected = TransportPorts {
                realtime: realtime.and_then(NonZeroU16::new),
                ..test_ports()
            };
            let stored = host.configured().unwrap();
            assert_eq!(stored.transport_ports, Some(expected));
            let applied = kernel.ruleset();
            assert!(
                applied
                    .rules
                    .iter()
                    .any(|rule| rule.comment == "floor:role-nats")
            );
            assert!(applied.rules.iter().any(|rule| rule.comment
                == if realtime.is_some() {
                    "floor:role-nats-realtime"
                } else {
                    "orbit:rule-1"
                }));
            assert_eq!(fs::read(&rules_path).unwrap(), legacy);

            kernel.reboot();
            host.restore(|| panic!("boot must use the migrated configuration"))
                .unwrap();
            assert_eq!(kernel.ruleset(), applied);
            fs::remove_file(host.config_path()).unwrap();
        }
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
        assert_eq!(host.configured().unwrap().mode, PolicyMode::Coexist);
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
            broker_external: false,
        }
    }

    #[test]
    fn first_boot_uses_local_nats_and_wireguard_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        fs::create_dir_all(settings.role_marks()).unwrap();
        fs::write(
            Path::new(&settings.role_marks()).join("gateway"),
            "installed",
        )
        .unwrap();
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        assert!(
            host.firewall(PolicyMode::Enforce, None)
                .policy
                .wireguard_ports
                .is_empty()
        );
        fs::write(
            &host.wg_config,
            "[Interface]\nListenPort = 51821 # configured\n[Peer]\n",
        )
        .unwrap();
        let policy = host.firewall(PolicyMode::Enforce, None).policy;
        assert_eq!(policy.wireguard_ports, [51821]);
        assert!(
            policy
                .role_ports
                .iter()
                .any(|port| port.label == "nats-agent" && port.port == 4253)
        );
    }

    #[test]
    fn gateway_drops_the_broker_agent_and_websocket_ports_after_the_broker_cutover() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        fs::create_dir_all(settings.role_marks()).unwrap();
        let mark = |role: &str| {
            fs::write(Path::new(&settings.role_marks()).join(role), "installed").unwrap();
        };
        mark("gateway");
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        let labels = |ports: TransportPorts| {
            let mut labels: Vec<(String, u16)> = host
                .firewall(PolicyMode::Enforce, Some(ports))
                .policy
                .role_ports
                .iter()
                .filter(|p| p.label.starts_with("nats"))
                .map(|p| (p.label.clone(), p.port))
                .collect();
            labels.sort();
            labels
        };
        let all = vec![
            ("nats".to_owned(), 4252),
            ("nats-agent".to_owned(), 4253),
            ("nats-realtime".to_owned(), 4254),
        ];
        assert_eq!(labels(test_ports()), all);
        let cut_over = TransportPorts {
            broker_external: true,
            ..test_ports()
        };
        assert_eq!(labels(cut_over), [("nats".to_owned(), 4252)]);
        // The `nats` node itself keeps every broker port.
        mark("nats");
        assert_eq!(labels(cut_over), all);
    }

    #[test]
    fn the_table_follows_the_name_prefix() {
        assert_eq!(table("orbit"), "orbit_firewall");
        assert_eq!(table("orbit-alt"), "orbit_alt_firewall");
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
        for r in ["gateway", "app-dev", "database", "vpn", "nats"] {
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

    #[test]
    fn a_standalone_nats_node_opens_only_the_broker_transport_ports() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = roles::tests::settings("orbit");
        s.state = dir.path().to_string_lossy().into_owned();
        let marks = s.role_marks();
        fs::create_dir_all(&marks).unwrap();
        fs::write(format!("{marks}/nats"), "digest").unwrap();

        let policy = host_policy_for(&s, PolicyMode::Enforce, vec![22], test_ports());
        let ports: Vec<_> = policy
            .role_ports
            .iter()
            .map(|p| (p.label.as_str(), p.protocol, p.port))
            .collect();
        assert_eq!(
            ports,
            [
                ("nats", Protocol::Tcp, 4252),
                ("nats-agent", Protocol::Tcp, 4253),
                ("nats-realtime", Protocol::Tcp, 4254),
            ]
        );
    }

    #[test]
    fn the_dns_role_never_opens_port_53_to_wan() {
        // Private DNS answers only on the WireGuard interface, which the floor admits whole: `dns` alone, `vpn` alone
        // and both together add no WAN role port, and `vpn` keeps WireGuard on its transport port.
        for held in [&["dns"][..], &["vpn"], &["vpn", "dns"]] {
            let dir = tempfile::tempdir().unwrap();
            let mut s = roles::tests::settings("orbit");
            s.state = dir.path().to_string_lossy().into_owned();
            let marks = s.role_marks();
            fs::create_dir_all(&marks).unwrap();
            for r in held {
                fs::write(format!("{marks}/{r}"), "digest").unwrap();
            }
            let policy = host_policy_for(&s, PolicyMode::Enforce, vec![22], test_ports());
            assert_eq!(policy.role_ports, Vec::new(), "{held:?}");
            assert!(!policy.role_ports.iter().any(|p| p.port == 53), "{held:?}");
            assert_eq!(policy.wireguard_interface.as_deref(), Some("orbit"));
            assert_eq!(policy.wireguard_ports, vec![51821]);
            assert_eq!(
                policy.lan_dns,
                Vec::<std::net::Ipv4Addr>::new(),
                "no LAN listener published"
            );

            // A zone published with a LAN address opens port 53 there for its subnet only, still no WAN role port;
            // `vpn` alone never does.
            fs::create_dir_all(dir.path().join("vpn")).unwrap();
            fs::write(
                dir.path().join("vpn/dns.json"),
                r#"{"listen":"10.6.0.1","lan":"192.168.6.10","zone":{}}"#,
            )
            .unwrap();
            let policy = host_policy_for(&s, PolicyMode::Enforce, vec![22], test_ports());
            assert_eq!(policy.role_ports, Vec::new(), "{held:?}");
            let expected: Vec<std::net::Ipv4Addr> = if held.contains(&"dns") {
                vec!["192.168.6.10".parse().unwrap()]
            } else {
                Vec::new()
            };
            assert_eq!(policy.lan_dns, expected, "{held:?}");
            let input = orbit_firewall::policy::floor_after("input", &policy);
            assert!(
                input
                    .iter()
                    .filter(|(comment, _, _)| comment.starts_with("floor:role"))
                    .all(|(_, exprs, _)| !exprs.iter().any(|e| matches!(
                        e,
                        orbit_firewall::nft::Expr::Cmp { data, .. } if data == &53u16.to_be_bytes()
                    ))),
                "{held:?}"
            );

            // LAN removal: a zone without `lan` closes it again.
            fs::write(
                dir.path().join("vpn/dns.json"),
                r#"{"listen":"10.6.0.1","zone":{}}"#,
            )
            .unwrap();
            let policy = host_policy_for(&s, PolicyMode::Enforce, vec![22], test_ports());
            assert_eq!(policy.lan_dns, Vec::<std::net::Ipv4Addr>::new(), "{held:?}");
        }
    }
}
