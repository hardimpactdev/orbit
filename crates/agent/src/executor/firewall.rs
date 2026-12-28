//! `firewall.*`: Orbit's host firewall policy and operator rules in the node's own nftables table (crate
//! `orbit-firewall`).
//!
//! The table is `<prefix>_firewall` in the `inet` family, with `-` in the name prefix written as `_`: `orbit_firewall`,
//! or `orbit_alt_firewall` on a node shared with another Orbit installation. The rules file is in
//! `/var/lib/<prefix>/agent/firewall`. Beside it, `<prefix>_firewall_observe` only records who reached what over
//! WireGuard ([`orbit_firewall::policy::observe`]), for the read-only `firewall.audit` ([`audit`]). The agent touches no
//! other table.
//!
//! - On pure Orbit nodes (no external active `ufw`), the table enforces default-drop `input` and `forward` with
//!   Orbit's lockout floor, role ports, Incus bridge host services, and Docker DNAT guardrails (keeping WAN locked out
//!   of managed database ports).
//! - On shared hosts where an external active `ufw` owns host policy (such as Beast), the table runs in coexistence
//!   mode (`policy accept`) so only explicit operator rules drop.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::Utc;
use orbit_firewall::kernel::NodeNetfilter;
use orbit_firewall::nft::Ruleset;
use orbit_firewall::policy::observe::{self, Observer};
use orbit_firewall::policy::{
    HostPolicy, LanDatabase, LanPeerPort, PolicyMode, Protocol, ServicePort,
};
use orbit_firewall::rules::{self, FirewallRule, Verdict};
use orbit_firewall::store::{Firewall, RULES_FILE};
use orbit_proto::firewall::{
    BUS_PORT, ClusterLanAllow, ClusterLanRules, FirewallState, IdentityInput, Mutation, Report,
    RuleInput, TransportPorts,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Context, role, roles};

mod audit;
mod listeners;

// Serializes node configuration and whole-table updates with rule mutations and observation.
static LOCK: Mutex<()> = Mutex::new(());

/// Key prefix for ephemeral LAN peer grants owned by replica relay sessions.
/// Dropped at agent startup because relay sockets cannot survive a restart.
pub(crate) const REPLICA_LAN_PEER_PREFIX: &str = "replica:";
/// The peers an offered bulk artifact admits to the bulk port, each `bulk:<artifact>:<address>` ([`super::bulk`]).
pub(super) const BULK_LAN_PEER_PREFIX: &str = "bulk:";

/// The `inet` table the agent owns for this name prefix.
pub fn table(prefix: &str) -> String {
    format!("{}_firewall", prefix.replace('-', "_"))
}

/// Every `inet` table the agent owns for this name prefix: the policy table and the observation table.
pub(super) fn tables(prefix: &str) -> [String; 2] {
    let policy = table(prefix);
    let observation = observe::table(&policy);
    [policy, observation]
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

/// Reads SSH ports and their sources from `etc_ssh/sshd_config`, `etc_ssh/sshd_config.d/*.conf`,
/// and an optional `ORBIT_SSH_PORT` value, always including port 22.
fn collect_ssh_ports<E>(
    etc_ssh: &Path,
    ssh_port_env: Option<u16>,
    mut on_err: impl FnMut(&Path, io::Error) -> Result<(), E>,
) -> Result<BTreeMap<u16, Vec<String>>, E> {
    let mut ports: BTreeMap<u16, Vec<String>> = BTreeMap::new();
    let mut record = |port: u16, source: String| {
        let entry = ports.entry(port).or_default();
        if !entry.contains(&source) {
            entry.push(source);
        }
    };
    record(22, "default".into());
    if let Some(port) = ssh_port_env.filter(|&p| p > 0) {
        record(port, "ORBIT_SSH_PORT".into());
    }
    let mut read_file = |path: &Path| -> Result<Option<String>, E> {
        match fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => {
                on_err(path, err)?;
                Ok(None)
            }
        }
    };
    let main_cfg = etc_ssh.join("sshd_config");
    if let Some(text) = read_file(&main_cfg)? {
        let src = main_cfg.display().to_string();
        for port in parse_sshd_ports(&text) {
            record(port, src.clone());
        }
    }
    let drop_in = etc_ssh.join("sshd_config.d");
    match fs::read_dir(&drop_in) {
        Ok(entries) => {
            let mut paths: Vec<_> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("conf"))
                .collect();
            paths.sort();
            for path in paths {
                if let Some(text) = read_file(&path)? {
                    let src = path.display().to_string();
                    for port in parse_sshd_ports(&text) {
                        record(port, src.clone());
                    }
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => on_err(&drop_in, err)?,
    }
    Ok(ports)
}

/// Reads SSH ports from `etc_ssh/sshd_config` and `etc_ssh/sshd_config.d/*.conf`, always including port 22.
fn ssh_ports_from_disk(etc_ssh: &Path, ssh_port_env: Option<u16>) -> Vec<u16> {
    let Ok(ports) =
        collect_ssh_ports::<std::convert::Infallible>(etc_ssh, ssh_port_env, |_, _| Ok(()));
    ports.into_keys().collect()
}

/// Computes the node's [`HostPolicy`] from its effective role settings, installed role marks, and persisted mode.
pub fn host_policy_for(
    settings: &roles::Settings,
    mode: PolicyMode,
    ssh_ports: Vec<u16>,
    ports: TransportPorts,
    local_wg: Option<NonZeroU16>,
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
    let mut bridge_input_ports = vec![roles::egress::PORT, roles::access::INSTANCE_REVERB_PORT];
    let installed_roles = role::installed_roles(&effective.role_marks());
    // Members reserve both ports against denies. During relocation only the switched
    // destination's authorized local listener needs handshakes before role installation.
    let vpn = installed_roles.iter().any(|role| role == "vpn");
    let switching_listener = local_wg.filter(|port| {
        !vpn && crate::hub_switch::Store::in_state_dir(&effective.state)
            .authorizes_hub_listener(wg_iface, port.get())
    });
    let (wireguard_ports, protected_wireguard_ports) = ports
        .wireguard
        .into_iter()
        .chain(local_wg)
        .map(NonZeroU16::get)
        .partition(|port| vpn || switching_listener.map(NonZeroU16::get) == Some(*port));
    // The `dns` role answers on the WireGuard interface, which the floor admits whole, and on the LAN address its
    // published zone names: only that address's /24 reaches port 53 there.
    let lan_dns = if installed_roles.iter().any(|role| role == "dns") {
        roles::dns::published_lan(&effective).into_iter().collect()
    } else {
        Vec::new()
    };
    // The fleet reaches the bus over WireGuard alone, whatever an operator's rules say.
    let bus_port = installed_roles
        .iter()
        .any(|role| role == orbit_proto::BUS_ROLE)
        .then(|| ports.bus.unwrap_or(BUS_PORT).get());
    if installed_roles.iter().any(|role| role == "app-dev") {
        bridge_input_ports.push(orbit_ai_forwarder::PORT);
        // The mail listener on this node itself: its own Mailpit until it switches, and the fleet's when it
        // holds `mail-dev` too. A holder elsewhere is forwarded over WireGuard. The guard ACL admits the one in use.
        let mail = roles::mailpit::Files::of(&effective);
        bridge_input_ports.extend(mail.own().map(|own| own.port));
        if mail.holds() && !bridge_input_ports.contains(&orbit_proto::MAILPIT_SMTP_PORT) {
            bridge_input_ports.push(orbit_proto::MAILPIT_SMTP_PORT);
        }
    }
    let mut role_ports = Vec::new();
    // The Hub's role keeps the broker transport ports until the broker cutover (`broker_external`), after which the `nats`
    // node owns the agent and WebSocket ports. A node holding both opens each port once.
    let mut transport = BTreeSet::new();
    for installed in installed_roles {
        match installed.as_str() {
            role @ (orbit_proto::HUB_ROLE | orbit_proto::LEGACY_HUB_ROLE | "nats") => {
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
            // `mail-dev` opens nothing: SMTP and the UI's private Route are reached over WireGuard only.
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
        wireguard_ports,
        protected_wireguard_ports,
        bus_port,
        incus_bridge,
        bridge_input_ports,
        role_ports,
        lan_databases: Vec::new(),
        lan_peers: Vec::new(),
        lan_dns,
        cluster_lan_allows: Vec::new(),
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
    etc_ssh: PathBuf,
    ssh_port_env: Option<u16>,
    process_ports_ready: fn(&roles::Settings) -> bool,
    sync_ufw_cluster_lan:
        fn(&str, &[ClusterLanAllow]) -> Result<orbit_firewall::ufw_shim::ClusterLanSync, String>,
}

impl<'a, N> HostFirewall<'a, N> {
    fn system_with(roles: &'a roles::Settings, netfilter: N, ssh_port_env: Option<u16>) -> Self {
        Self {
            roles,
            netfilter,
            process_ports_ready: |roles| {
                super::processes::egress::descriptor(roles).is_file()
                    && NodeNetfilter::process_ports_ready().unwrap_or(false)
            },
            sync_ufw_cluster_lan: orbit_firewall::ufw_shim::sync_cluster_lan,
            wg_config: orbit_agent_vpn::Host::system(roles.wireguard_interface(), &roles.prefix)
                .config(),
            etc_ssh: PathBuf::from("/etc/ssh"),
            ssh_port_env,
        }
    }
}

impl<'a> HostFirewall<'a, NodeNetfilter> {
    fn system(roles: &'a roles::Settings) -> Self {
        Self::system_with(
            roles,
            NodeNetfilter,
            std::env::var("ORBIT_SSH_PORT")
                .ok()
                .and_then(|raw| raw.parse::<u16>().ok())
                .filter(|&p| p > 0),
        )
    }
}

/// Marker type for read-only firewall planning; never implements [`Netfilter`].
#[derive(Clone, Copy)]
struct NoNetfilter;

/// Read-only preview of the exact `inet` nftables table Orbit Agent would apply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct RenderReport {
    pub table: String,
    pub mode: PolicyMode,
    pub mode_reason: String,
    pub roles_dir: String,
    pub roles: Vec<String>,
    pub ssh_port_sources: BTreeMap<u16, Vec<String>>,
    pub replica_peers_dropped: usize,
    pub operator_rules_path: String,
    pub operator_rules_file_present: bool,
    pub operator_rules_count: usize,
    pub policy: HostPolicy,
    pub operator_rules: Vec<FirewallRule>,
    pub table_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table_comment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nft: Option<String>,
}

fn csv(items: impl IntoIterator<Item = String>) -> String {
    let list: Vec<String> = items.into_iter().collect();
    if list.is_empty() {
        "(none)".to_owned()
    } else {
        list.join(", ")
    }
}

impl RenderReport {
    /// Formats the human-readable header and `nft`-style table preview.
    pub(crate) fn format_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# table: inet {}", self.table);
        let _ = writeln!(out, "# mode: {} ({})", self.mode.as_str(), self.mode_reason);
        let _ = writeln!(
            out,
            "# roles: {} ({})",
            csv(self.roles.iter().cloned()),
            self.roles_dir
        );
        if self.mode == PolicyMode::Enforce {
            let p = &self.policy;
            let _ = writeln!(
                out,
                "# interfaces: wireguard={}, incus_bridge={}",
                p.wireguard_interface.as_deref().unwrap_or("(none)"),
                p.incus_bridge.as_deref().unwrap_or("(none)"),
            );
            let _ = writeln!(
                out,
                "# ssh_ports: {}",
                csv(p.ssh_ports.iter().map(|port| {
                    match self.ssh_port_sources.get(port) {
                        Some(srcs) if !srcs.is_empty() => {
                            format!("{port}/tcp ({})", srcs.join(", "))
                        }
                        _ => format!("{port}/tcp"),
                    }
                }))
            );
            let _ = writeln!(
                out,
                "# wireguard_ports: {}",
                csv(p
                    .wireguard_ports
                    .iter()
                    .copied()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .map(|port| format!("{port}/udp")))
            );
            let mut seen = BTreeSet::new();
            let _ = writeln!(
                out,
                "# role_ports: {}",
                csv(p
                    .role_ports
                    .iter()
                    .filter(|svc| seen.insert((svc.protocol, svc.port)))
                    .map(|svc| {
                        let proto = match svc.protocol {
                            Protocol::Tcp => "tcp",
                            Protocol::Udp => "udp",
                            _ => "unknown",
                        };
                        format!("{}/{proto} [{}]", svc.port, svc.label)
                    }))
            );
            let _ = writeln!(
                out,
                "# bridge_input_ports: {}",
                csv(p
                    .bridge_input_ports
                    .iter()
                    .copied()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .map(|port| format!("{port}/tcp")))
            );
            let mut opt_line = |label: &str, items: Vec<String>| {
                if !items.is_empty() {
                    let _ = writeln!(out, "# {label}: {}", items.join(", "));
                }
            };
            opt_line(
                "lan_dns",
                p.lan_dns
                    .iter()
                    .map(|ip| format!("{ip}:53/udp,tcp"))
                    .collect(),
            );
            opt_line(
                "lan_databases",
                p.lan_databases
                    .iter()
                    .map(|db| format!("{}:{}/tcp", db.address, db.port))
                    .collect(),
            );
            opt_line(
                "lan_peers",
                p.lan_peers
                    .iter()
                    .map(|peer| format!("{} -> {}/tcp", peer.source, peer.port))
                    .collect(),
            );
            if p.confined_process_ports {
                let _ = writeln!(out, "# confined_process_ports: enabled");
            }
        } else {
            let _ = writeln!(
                out,
                "# note: coexist mode leaves host floor and role ports to the external firewall"
            );
        }
        if !self.policy.cluster_lan_allows.is_empty() {
            let _ = writeln!(
                out,
                "# cluster_lan_allows: {}",
                csv(self.policy.cluster_lan_allows.iter().map(|rule| format!(
                    "{} -> {}/{}",
                    rule.source,
                    rule.port,
                    rule.protocol.as_str()
                )))
            );
        }
        if self.replica_peers_dropped > 0 {
            let _ = writeln!(
                out,
                "# replica peers dropped at agent start: {}",
                self.replica_peers_dropped
            );
        }
        let rules_source = if self.operator_rules_file_present {
            self.operator_rules_path.as_str()
        } else {
            &format!("{} absent", self.operator_rules_path)
        };
        let _ = writeln!(
            out,
            "# operator_rules: {} ({rules_source})",
            self.operator_rules_count
        );
        if let Some(comment) = &self.table_comment {
            let _ = writeln!(out, "# table_comment: {comment}");
        }
        let _ = writeln!(
            out,
            "# note: a later Hub converge sending different transport_ports would override the persisted ones"
        );
        out.push('\n');
        match &self.nft {
            Some(nft) => {
                out.push_str(nft);
                out.push('\n');
            }
            None => {
                let _ = writeln!(
                    out,
                    "# No table would be installed (coexist mode with 0 operator rules)."
                );
            }
        }
        out
    }
}

impl<N: Copy> HostFirewall<'_, N> {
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
            bulk: None,
            bus: None,
        }))
    }

    fn rules_dir(&self) -> PathBuf {
        Path::new(&self.roles.state).join("firewall")
    }

    fn lan_databases_path(&self) -> PathBuf {
        Path::new(&self.roles.state).join("firewall-lan-databases.json")
    }

    fn lan_databases(&self) -> Result<BTreeMap<String, LanDatabase>, String> {
        match fs::read(self.lan_databases_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Default::default()),
            Err(error) => Err(error.to_string()),
        }
    }

    fn lan_peers_path(&self) -> PathBuf {
        Path::new(&self.roles.state).join("lan_peers.json")
    }

    fn lan_peers(&self) -> Result<BTreeMap<String, LanPeerPort>, String> {
        match fs::read(self.lan_peers_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Default::default()),
            Err(error) => Err(error.to_string()),
        }
    }

    fn cluster_lan_allows_path(&self) -> PathBuf {
        Path::new(&self.roles.state).join("cluster-lan-allows.json")
    }

    fn cluster_lan_allows(&self) -> Result<Vec<ClusterLanAllow>, String> {
        match fs::read(self.cluster_lan_allows_path()) {
            Ok(bytes) => {
                let rules: Vec<ClusterLanAllow> =
                    serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
                Ok(rules
                    .into_iter()
                    .filter(|rule| rule.source.is_private())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error.to_string()),
        }
    }

    fn local_wireguard_port(&self) -> Option<NonZeroU16> {
        match wireguard_listen_port(&self.wg_config) {
            Ok(port) => port,
            Err(error) => {
                tracing::warn!(%error, "cannot read the local WireGuard ListenPort");
                None
            }
        }
    }

    fn firewall(&self, mode: PolicyMode, ports: Option<TransportPorts>) -> Firewall<N> {
        let local_wg = (mode == PolicyMode::Enforce)
            .then(|| self.local_wireguard_port())
            .flatten();
        self.firewall_with_wireguard(mode, ports, local_wg)
    }

    fn firewall_with_wireguard(
        &self,
        mode: PolicyMode,
        ports: Option<TransportPorts>,
        local_wg: Option<NonZeroU16>,
    ) -> Firewall<N> {
        let ports = ports.unwrap_or_else(|| TransportPorts::bootstrap(self.roles.agent_nats_port));
        let mut policy = host_policy_for(
            self.roles,
            mode,
            ssh_ports_from_disk(&self.etc_ssh, self.ssh_port_env),
            ports,
            local_wg,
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
        }
        match self.cluster_lan_allows() {
            Ok(records) => policy.cluster_lan_allows = records,
            Err(error) => tracing::warn!(%error, "cannot read the Cluster LAN firewall policy"),
        }
        Firewall {
            netfilter: self.netfilter,
            table: table(&self.roles.prefix),
            dir: self.rules_dir(),
            policy,
        }
    }

    /// Builds the exact table `restore` / `apply` would install without modifying the kernel, files, or services.
    fn render(
        &self,
        mode_override: Option<PolicyMode>,
        probe: impl FnOnce() -> io::Result<PolicyMode>,
    ) -> Result<(RenderReport, Option<Ruleset>), String> {
        let current = self.load()?;
        let (mode, mode_reason) = match (mode_override, current) {
            (Some(mode), persisted) => {
                let mut reason = format!("override via --mode {}", mode.as_str());
                if let Some(cfg) = persisted {
                    let _ = write!(reason, "; persisted: {}", cfg.mode.as_str());
                }
                (mode, reason)
            }
            (None, Some(cfg)) => {
                let mut reason = format!("persisted in {}", self.config_path().display());
                if let Ok(probed) = probe() {
                    if probed == cfg.mode {
                        let _ = write!(
                            reason,
                            "; ufw probe: {}",
                            if probed == PolicyMode::Coexist {
                                "active"
                            } else {
                                "inactive"
                            }
                        );
                    } else {
                        let _ = write!(
                            reason,
                            "; ufw probe detects {} (reconcile would switch)",
                            probed.as_str()
                        );
                    }
                }
                (cfg.mode, reason)
            }
            (None, None) => match probe() {
                Ok(mode) => {
                    let reason = if mode == PolicyMode::Coexist {
                        "probed (external ufw is active)"
                    } else {
                        "probed (no active external ufw)"
                    };
                    (mode, reason.into())
                }
                Err(err) => {
                    return Err(format!(
                        "cannot determine firewall mode: {err} (run as root or pass --mode enforce|coexist)"
                    ));
                }
            },
        };

        let transport_ports = match current.and_then(|c| c.transport_ports) {
            Some(ports) => Some(ports),
            None => self.initial_transport_ports()?,
        };

        // Validate optional inputs strictly before building through the shared `firewall()` path.
        let ssh_port_sources = collect_ssh_ports(&self.etc_ssh, self.ssh_port_env, |path, err| {
            Err(format!(
                "cannot read {}: {err} (apply ignores unreadable sshd config files and continues)",
                path.display()
            ))
        })?;
        let mut lan_peers = self.lan_peers().map_err(|e| {
            format!(
                "{}: {e} (apply warns and continues without LAN peer rules)",
                self.lan_peers_path().display()
            )
        })?;
        let before_peers = lan_peers.len();
        lan_peers.retain(|key, _| !key.starts_with(REPLICA_LAN_PEER_PREFIX));
        let replica_peers_dropped = before_peers - lan_peers.len();
        self.cluster_lan_allows().map_err(|e| {
            format!(
                "{}: {e} (apply warns and continues without Cluster LAN rules)",
                self.cluster_lan_allows_path().display()
            )
        })?;
        if mode == PolicyMode::Enforce {
            self.lan_databases().map_err(|e| {
                format!(
                    "{}: {e} (apply warns and continues without LAN database rules)",
                    self.lan_databases_path().display()
                )
            })?;
            wireguard_listen_port(&self.wg_config).map_err(|e| {
                format!(
                    "{}: {e} (apply warns and continues without local WireGuard ListenPort)",
                    self.wg_config.display()
                )
            })?;
        }

        let roles_dir = self.roles.role_marks();
        if let Err(err) = fs::read_dir(&roles_dir)
            && err.kind() != io::ErrorKind::NotFound
        {
            return Err(format!("cannot read {roles_dir}: {err}"));
        }

        // Exact same builder path as `restore()` / `apply()` -> `Firewall::sync()`.
        let mut fw = self.firewall(mode, transport_ports);
        if mode == PolicyMode::Enforce && replica_peers_dropped > 0 {
            fw.policy.lan_peers = lan_peers
                .into_values()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
        }
        let (ruleset, operator_rules) = fw.plan().map_err(|e| e.to_string())?;

        let rules_path = self.rules_dir().join(RULES_FILE);
        let table_comment = ruleset.as_ref().map(|r| r.comment.clone());
        let nft = ruleset.as_ref().map(orbit_firewall::format::ruleset);
        let report = RenderReport {
            table: fw.table,
            mode,
            mode_reason,
            roles_dir: roles_dir.clone(),
            roles: role::installed_roles(&roles_dir),
            ssh_port_sources,
            replica_peers_dropped,
            operator_rules_path: rules_path.display().to_string(),
            operator_rules_file_present: rules_path.is_file(),
            operator_rules_count: operator_rules.len(),
            policy: fw.policy,
            operator_rules,
            table_present: ruleset.is_some(),
            table_comment,
            nft,
        };
        Ok((report, ruleset))
    }
}

impl<N: Observer + Copy> HostFirewall<'_, N> {
    /// Keeps the observation table installed, in both modes. It decides about no packet, so a failure is logged and
    /// costs only the audit's flows, never the policy table or the agent's start.
    fn install_observation(&self) {
        let settings = self.roles.effective();
        let installed = observe::ensure(
            &self.netfilter,
            &observe::table(&table(&settings.prefix)),
            settings.wireguard_interface(),
            u64::try_from(Utc::now().timestamp()).unwrap_or_default(),
        );
        match installed {
            Ok(true) => tracing::info!("WireGuard flow observation installed"),
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, "cannot install WireGuard flow observation"),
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

    #[cfg(test)]
    fn restore(&self, probe: impl FnOnce() -> io::Result<PolicyMode>) -> Result<bool, String> {
        self.restore_on_start(probe, || Ok(false))
    }

    fn restore_on_start(
        &self,
        probe: impl FnOnce() -> io::Result<PolicyMode>,
        install: impl FnOnce() -> Result<bool, String>,
    ) -> Result<bool, String> {
        // Replica relays are process-owned. Their sockets cannot survive an agent restart.
        self.remove_lan_peers_with_prefix(REPLICA_LAN_PEER_PREFIX)?;
        self.restore_with(probe, install)
    }

    fn restore_with(
        &self,
        probe: impl FnOnce() -> io::Result<PolicyMode>,
        install: impl FnOnce() -> Result<bool, String>,
    ) -> Result<bool, String> {
        let _guard = LOCK.lock().expect("firewall lock is poisoned");
        let restored = self.restore_locked(probe, install);
        self.install_observation();
        restored
    }

    fn restore_locked(
        &self,
        probe: impl FnOnce() -> io::Result<PolicyMode>,
        install: impl FnOnce() -> Result<bool, String>,
    ) -> Result<bool, String> {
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
            etc_ssh: self.etc_ssh.clone(),
            ssh_port_env: self.ssh_port_env,
            process_ports_ready: |_| false,
            sync_ufw_cluster_lan: self.sync_ufw_cluster_lan,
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
        let applied = self
            .load()
            .and_then(|current| self.apply(current, probe(), ports));
        self.install_observation();
        applied.map(drop)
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
        let firewall = self.firewall(mode, transport_ports);
        let mut changed = firewall.sync().map_err(|err| err.to_string())?;
        if mode == PolicyMode::Coexist {
            let ufw = (self.sync_ufw_cluster_lan)(
                &self.roles.prefix,
                &firewall.policy.cluster_lan_allows,
            )?;
            for diagnostic in &ufw.diagnostics {
                tracing::warn!("{diagnostic}");
            }
            changed |= ufw.changed;
        }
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
        let wireguard_listen_port = self.local_wireguard_port();
        let in_sync = match self
            .firewall_with_wireguard(config.mode, config.transport_ports, wireguard_listen_port)
            .list()
        {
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
            wireguard_listen_port,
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

    fn set_cluster_lan_allows(&self, allows: Vec<ClusterLanAllow>) -> Result<Value, String> {
        let _guard = LOCK.lock().expect("firewall lock is poisoned");
        let config = self.configured()?;
        let normalized: Vec<ClusterLanAllow> = allows
            .into_iter()
            .filter(|rule| rule.source.is_private())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut firewall = self.firewall(config.mode, config.transport_ports);
        let previous =
            std::mem::replace(&mut firewall.policy.cluster_lan_allows, normalized.clone());
        let mut changed = firewall.sync().map_err(|error| error.to_string())?;
        let mut diagnostics = Vec::new();
        if config.mode == PolicyMode::Coexist {
            match (self.sync_ufw_cluster_lan)(&self.roles.prefix, &normalized) {
                Ok(ufw) => {
                    for diagnostic in &ufw.diagnostics {
                        tracing::warn!("{diagnostic}");
                    }
                    changed |= ufw.changed;
                    diagnostics = ufw.diagnostics;
                }
                Err(error) => {
                    firewall.policy.cluster_lan_allows = previous;
                    let _ = firewall.sync();
                    return Err(error);
                }
            }
        }
        let data = serde_json::to_vec(&normalized).map_err(|error| error.to_string())?;
        let saved = orbit_host::file_publish(
            &self.cluster_lan_allows_path(),
            &data,
            orbit_host::FileMode {
                owner: None,
                mode: 0o600,
            },
        );
        if let Err(error) = saved {
            firewall.policy.cluster_lan_allows = previous.clone();
            let rollback = firewall.sync();
            let ufw_rollback = if config.mode == PolicyMode::Coexist {
                (self.sync_ufw_cluster_lan)(&self.roles.prefix, &previous).map(drop)
            } else {
                Ok(())
            };
            if let Err(err) = rollback {
                return Err(format!(
                    "save Cluster LAN firewall policy: {error}; restore: {err}"
                ));
            }
            if let Err(err) = ufw_rollback {
                return Err(format!(
                    "save Cluster LAN firewall policy: {error}; ufw restore: {err}"
                ));
            }
            return Err(format!("save Cluster LAN firewall policy: {error}"));
        }
        let mut out = json!({
            "table": firewall.table,
            "changed": changed,
            "rules": normalized.len(),
        });
        if !diagnostics.is_empty() {
            out["diagnostics"] = json!(diagnostics);
        }
        Ok(out)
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

/// The port this node serves its staged artifacts on: the one of the Hub's transport ports, as this node holds them.
pub(super) fn bulk_port(settings: &roles::Settings) -> NonZeroU16 {
    HostFirewall::system(settings)
        .load()
        .ok()
        .flatten()
        .and_then(|config| config.transport_ports)
        .or(settings.firewall_ports)
        .and_then(|ports| ports.bulk)
        .unwrap_or(orbit_proto::firewall::BULK_PEER_PORT)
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

/// Parses Hub transport configuration on role changes.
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

/// `firewall.cluster_lan`: applies Orbit's Cluster LAN allow rules in every mode (`enforce` and `coexist`).
pub fn cluster_lan(ctx: &Context, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    let input = ClusterLanRules::deserialize(params).map_err(|_| {
        orbit_proto::ActionError::from("firewall.input_invalid").with_code("firewall.input_invalid")
    })?;
    HostFirewall::system(&ctx.roles)
        .set_cluster_lan_allows(input.allows)
        .map_err(|error| orbit_proto::ActionError::from(error).with_code("firewall.apply_failed"))
}

/// `firewall.list`.
pub fn list(ctx: &Context) -> Result<Report, String> {
    with_firewall(&ctx.roles, |fw| fw.list()).map_err(|error| error.to_string())
}

/// `firewall.audit`: changes nothing, and reports what it cannot read section by section.
pub(super) fn audit(ctx: &Context) -> orbit_proto::firewall::audit::Audit {
    audit::read(&ctx.roles)
}

/// Loads the persisted policy and rules before connecting to NATS.
pub fn restore(roles: &roles::Settings) -> Result<(), String> {
    let changed = HostFirewall::system(roles).restore_on_start(probe_mode, || {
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

/// Persists Hub transport configuration and projects it with the current role marks and rules.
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

fn load_render_settings(
    etc_root: &Path,
    state_root: &Path,
    process_env: impl Fn(&str) -> Option<String>,
) -> Result<(roles::Settings, Option<u16>), String> {
    let prefix = process_env("ORBIT_NAME_PREFIX")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| orbit_proto::DEFAULT_NAME_PREFIX.to_owned());
    if !orbit_proto::is_name_prefix(&prefix) {
        return Err(
            "ORBIT_NAME_PREFIX must be 1-26 lowercase letters, digits or hyphens, starting with a letter"
                .into(),
        );
    }

    let agent_env_path = etc_root.join(&prefix).join("agent.env");
    let (file_env, has_agent_env) = match fs::read_to_string(&agent_env_path) {
        Ok(text) => (role::parse_env_file(&text), true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => (BTreeMap::new(), false),
        Err(err) => return Err(format!("cannot read {}: {err}", agent_env_path.display())),
    };

    let state_dir = state_root.join(&prefix).join("agent");
    if !has_agent_env
        && !state_dir.is_dir()
        && process_env("ORBIT_FIREWALL_PORTS").is_none()
        && process_env("ORBIT_NATS_URL").is_none()
    {
        return Err(format!(
            "no Orbit agent configuration found: neither {} nor {} exists",
            agent_env_path.display(),
            state_dir.display()
        ));
    }

    let env = |key: &str| {
        process_env(key)
            .filter(|v| !v.is_empty())
            .or_else(|| file_env.get(key).cloned())
    };

    let mut roles = roles::Settings::from_env_in(state_root, env).map_err(|e| format!("{e:#}"))?;

    // Match `serve()`'s hub-switch broker resolution read-only (never calls `startup()`, which writes).
    let bootstrap_nats_url =
        env("ORBIT_NATS_URL").unwrap_or_else(|| roles::DEFAULT_NATS_URL.to_owned());
    let switch_store = crate::hub_switch::Store::in_state_dir(&roles.state);
    let switch_state = switch_store.load().map_err(|err| {
        format!(
            "invalid {}: {err:#} (agent startup ignores unreadable hub-switch state and falls back to ORBIT_NATS_URL)",
            switch_store.path().display()
        )
    })?;
    let effective_nats =
        crate::hub_switch::effective_nats_url(&bootstrap_nats_url, switch_state.as_ref());
    if effective_nats != bootstrap_nats_url {
        roles.agent_nats_port = crate::nats_port(effective_nats).ok_or_else(|| {
            format!("hub switch NATS URL must name a valid NATS server address: {effective_nats}")
        })?;
    }

    // Validate `role-settings.json` strictly when present (letting `effective()` read it as apply does);
    // when absent, compute the same seed `serve()` would write without creating any file.
    let rs_path = PathBuf::from(roles.role_settings_path());
    let rs_err = |what: &str, err: &dyn std::fmt::Display| {
        format!(
            "{what} {}: {err} (apply ignores invalid or unreadable role-settings.json and continues with defaults)",
            rs_path.display()
        )
    };
    match fs::read(&rs_path) {
        Ok(bytes) => {
            let rs: orbit_proto::RoleSettings =
                serde_json::from_slice(&bytes).map_err(|e| rs_err("invalid", &e))?;
            rs.validate().map_err(|e| rs_err("invalid", &e))?;
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            roles = roles.with_role_settings(&role::role_settings_from_env(env)?);
        }
        Err(err) => return Err(rs_err("cannot read", &err)),
    }

    let ssh_port_env = env("ORBIT_SSH_PORT")
        .filter(|v| !v.is_empty())
        .map(|raw| {
            raw.parse::<u16>().ok().filter(|&p| p > 0).ok_or_else(|| {
                "ORBIT_SSH_PORT must be a port number (1-65535); apply ignores invalid values and continues"
                    .to_owned()
            })
        })
        .transpose()?;

    Ok((roles, ssh_port_env))
}

/// Runs `orbit-agent firewall render [--mode <enforce|coexist>] [--json]` read-only on this host.
pub(crate) fn render_command(
    mode_override: Option<PolicyMode>,
    json: bool,
) -> Result<String, String> {
    let (roles, ssh_port_env) =
        load_render_settings(Path::new("/etc"), Path::new("/var/lib"), |k| {
            std::env::var(k).ok()
        })?;
    let host = HostFirewall::system_with(&roles, NoNetfilter, ssh_port_env);
    let (report, _) = host.render(mode_override, probe_mode)?;
    if json {
        serde_json::to_string_pretty(&report)
            .map(|mut s| {
                s.push('\n');
                s
            })
            .map_err(|err| format!("failed to encode JSON: {err}"))
    } else {
        Ok(report.format_text())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::{Cell, RefCell};

    use orbit_firewall::Failure;
    use orbit_firewall::nft::{Element, Expr, Ruleset, Set, Verdict as NftVerdict};
    use orbit_firewall::store::{Live, Netfilter};
    use orbit_proto::firewall::ClusterLanProtocol;

    use super::*;

    #[derive(Default)]
    pub(crate) struct TestKernel {
        table: RefCell<Option<Ruleset>>,
        pub(super) observation: RefCell<Option<Ruleset>>,
        pub(super) elements: RefCell<Vec<(&'static str, Element)>>,
        /// What each rule of the policy table counted; 0 where the list ends.
        pub(super) packets: RefCell<Vec<u64>>,
        replaces: Cell<usize>,
        fail_replace: Cell<bool>,
        pub(super) fail_read: Cell<bool>,
        pub(super) fail_observation: Cell<bool>,
        wg_config: Option<PathBuf>,
        etc_ssh: Option<PathBuf>,
        ssh_port_env: Option<u16>,
    }

    impl Netfilter for &TestKernel {
        fn replace(&self, ruleset: &Ruleset) -> Result<(), Failure> {
            if observes(&ruleset.table) {
                if self.fail_observation.get() {
                    return Err(Failure::from("firewall.apply_failed"));
                }
                self.elements.borrow_mut().clear();
                self.observation.replace(Some(ruleset.clone()));
                return Ok(());
            }
            if self.fail_replace.get() {
                return Err(Failure::from("firewall.apply_failed"));
            }
            self.replaces.set(self.replaces.get() + 1);
            self.table.replace(Some(ruleset.clone()));
            Ok(())
        }

        fn remove(&self, table: &str) -> Result<(), Failure> {
            self.slot(table).replace(None);
            Ok(())
        }

        fn read(&self, table: &str) -> Result<Live, Failure> {
            let fail = if observes(table) {
                &self.fail_observation
            } else {
                &self.fail_read
            };
            if fail.get() {
                return Err(Failure::from("firewall.read_failed"));
            }
            let packets = self.packets.borrow();
            let packets = packets.iter().copied().chain(std::iter::repeat(0));
            Ok(self
                .slot(table)
                .borrow()
                .as_ref()
                .map(|table| Live {
                    present: true,
                    comment: Some(table.comment.clone()),
                    chains: table.chains.clone(),
                    rules: table.rules.clone(),
                    packets: packets.take(table.rules.len()).map(Some).collect(),
                })
                .unwrap_or_default())
        }
    }

    impl Observer for &TestKernel {
        fn sets(&self, table: &str) -> Result<Vec<Set>, Failure> {
            let table = self.slot(table).borrow();
            Ok(table.as_ref().map_or_default(|table| table.sets.clone()))
        }

        fn elements(&self, _: &str, set: &str) -> Result<Vec<Element>, Failure> {
            let elements = self.elements.borrow();
            let of_set = elements.iter().filter(|(name, _)| *name == set);
            Ok(of_set.map(|(_, element)| element.clone()).collect())
        }
    }

    fn observes(table: &str) -> bool {
        table.ends_with("_observe")
    }

    impl TestKernel {
        fn slot(&self, table: &str) -> &RefCell<Option<Ruleset>> {
            if observes(table) {
                &self.observation
            } else {
                &self.table
            }
        }

        pub(crate) fn install_vpn(roles: &roles::Settings) {
            fs::create_dir_all(roles.role_marks()).unwrap();
            fs::write(Path::new(&roles.role_marks()).join("vpn"), "installed").unwrap();
        }

        pub(crate) fn with_wireguard_config(path: PathBuf) -> Self {
            Self {
                wg_config: Some(path),
                ..Self::default()
            }
        }

        pub(super) fn host<'a>(&'a self, roles: &'a roles::Settings) -> HostFirewall<'a, &'a Self> {
            HostFirewall {
                roles,
                netfilter: self,
                process_ports_ready: |_| false,
                sync_ufw_cluster_lan: |_, _| Ok(orbit_firewall::ufw_shim::ClusterLanSync::default()),
                wg_config: self
                    .wg_config
                    .clone()
                    .unwrap_or_else(|| Path::new(&roles.state).join("wireguard.conf")),
                etc_ssh: self
                    .etc_ssh
                    .clone()
                    .unwrap_or_else(|| Path::new(&roles.state).join("etc_ssh")),
                ssh_port_env: self.ssh_port_env,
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
            self.observation.replace(None);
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

    pub(super) fn settings(dir: &tempfile::TempDir) -> roles::Settings {
        let mut settings = roles::tests::settings("orbit");
        settings.state = dir.path().to_str().unwrap().into();
        settings
    }

    fn failing_probe() -> io::Result<PolicyMode> {
        Err(io::Error::other("ufw status failed"))
    }

    /// The Unix seconds in the observation table's comment.
    fn observed_since(kernel: &TestKernel) -> u64 {
        let table = kernel.observation.borrow();
        let comment = &table.as_ref().expect("observation table").comment;
        comment.rsplit('=').next().unwrap().parse().unwrap()
    }

    fn a_flow() -> (&'static str, Element) {
        let element = Element {
            key: vec![10, 44, 0, 2, 10, 44, 0, 1, 6, 0, 0, 0, 0x1f, 0x90, 0, 0],
            packets: 1,
            expires_ms: 1000,
        };
        ("host_flows", element)
    }

    #[test]
    fn observe_table_survives_main_table_replace_and_agent_restart() {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        let kernel = TestKernel::default();
        kernel.restore(&roles, || Ok(PolicyMode::Enforce)).unwrap();
        // As if it had been installed a while ago.
        let (table, interface) = (tables("orbit")[1].clone(), roles.wireguard_interface());
        kernel
            .observation
            .replace(Some(observe::ruleset(&table, interface, 1000).unwrap()));
        kernel.elements.borrow_mut().push(a_flow());

        let replaces = kernel.replaces.get();
        kernel.save_deny(&roles);
        let peer = LanPeerPort {
            source: "192.168.6.11".parse().unwrap(),
            port: NonZeroU16::new(8444).unwrap(),
        };
        kernel.set_lan_peer(&roles, "bulk:1:a", Some(peer)).unwrap();
        assert_eq!(kernel.replaces.get(), replaces + 2);
        kernel.restore(&roles, failing_probe).unwrap();
        kernel.configure(&roles, None).unwrap();
        assert_eq!(observed_since(&kernel), 1000);
        assert_eq!(kernel.elements.borrow().len(), 1);

        // A reboot clears it, and the next start installs it again.
        kernel.reboot();
        kernel.restore(&roles, failing_probe).unwrap();
        assert!(observed_since(&kernel) > 1000);
    }

    #[test]
    fn observe_uses_the_effective_wireguard_interface_in_both_modes() {
        for mode in [PolicyMode::Enforce, PolicyMode::Coexist] {
            let dir = tempfile::tempdir().unwrap();
            let mut roles = settings(&dir);
            let kernel = TestKernel::default();
            let installed = |interface: &str| {
                let table = tables("orbit")[1].clone();
                let wanted = observe::ruleset(&table, interface, observed_since(&kernel));
                *kernel.observation.borrow() == Some(wanted.unwrap())
            };
            kernel.restore(&roles, || Ok(mode)).unwrap();
            assert!(installed("orbit"), "{mode:?}: named after the prefix");
            roles.wireguard_interface = Some("wg-shared".into());
            kernel.elements.borrow_mut().push(a_flow());
            kernel.restore(&roles, failing_probe).unwrap();
            assert!(installed("wg-shared"), "{mode:?}");
            assert!(kernel.elements.borrow().is_empty(), "flows of another one");
            // A shared host without rules has no policy table, and is observed all the same.
            assert_eq!(kernel.table.borrow().is_some(), mode == PolicyMode::Enforce);
        }
    }

    #[test]
    fn observe_install_adds_no_main_table_replacement() {
        // The same start, change and restart, with the observation table refused and installed.
        let [without, with] = [true, false].map(|refused| {
            let dir = tempfile::tempdir().unwrap();
            let roles = settings(&dir);
            let kernel = TestKernel::default();
            kernel.fail_observation.set(refused);
            let mut host = kernel.host(&roles);
            host.process_ports_ready = |_| true;
            let mut replaces = Vec::new();
            for _ in 0..2 {
                // Agent start reapplies the table around the process-port classifier.
                host.restore_on_start(|| Ok(PolicyMode::Enforce), || Ok(true))
                    .unwrap();
                replaces.push(kernel.replaces.get());
                host.configure(None, || None).unwrap();
                replaces.push(kernel.replaces.get());
            }
            assert_eq!(kernel.observation.borrow().is_none(), refused);
            (replaces, kernel.ruleset())
        });
        assert_eq!(without, with);
    }

    #[test]
    fn observe_install_failure_does_not_fail_firewall_restore() {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        let kernel = TestKernel::default();
        kernel.fail_observation.set(true);
        kernel.restore(&roles, || Ok(PolicyMode::Enforce)).unwrap();
        kernel.configure(&roles, None).unwrap();
        assert_default_drop(&kernel.ruleset(), true);
        assert!(kernel.observation.borrow().is_none());
        // The next converge tries again.
        kernel.fail_observation.set(false);
        kernel.configure(&roles, None).unwrap();
        assert!(kernel.observation.borrow().is_some());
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
    fn first_boot_migrates_hub_transport_ports_and_keeps_operator_rules() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        fs::create_dir_all(settings.role_marks()).unwrap();
        fs::write(Path::new(&settings.role_marks()).join("hub"), "installed").unwrap();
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
            bulk: None,
            bus: None,
        }
    }

    /// Every role but `bus` leaves the bus's port to the floor's default drop, and `bus` opens it to nobody outside the
    /// fleet's network. The broker's ports stay as they are beside it.
    #[test]
    fn only_the_bus_role_opens_the_message_bus_and_only_on_wireguard() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        fs::create_dir_all(settings.role_marks()).unwrap();
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        let policy = |bus| {
            let ports = TransportPorts {
                bus,
                ..test_ports()
            };
            host.firewall(PolicyMode::Enforce, Some(ports)).policy
        };
        let mark = Path::new(&settings.role_marks()).join("bus");
        for other in ["hub", "nats", "vpn", "dns"] {
            fs::write(mark.with_file_name(other), "digest").unwrap();
        }
        let before = policy(Some(BUS_PORT));
        assert_eq!(before.bus_port, None);
        fs::write(mark, "digest").unwrap();
        assert_eq!(policy(NonZeroU16::new(4471)).bus_port, Some(4471));
        // A Hub from before the message bus names no port: the default counts.
        assert_eq!(policy(None).bus_port, Some(4470));
        assert_eq!(policy(None).role_ports, before.role_ports);
        host.restore(|| Ok(PolicyMode::Enforce)).unwrap();
        let text = orbit_firewall::format::ruleset(&kernel.ruleset());
        let rules: Vec<_> = text.lines().filter(|l| l.contains("floor:bus")).collect();
        let [rule] = rules[..] else {
            panic!("expected one rule, found {rules:?}")
        };
        assert!(rule.contains("iifname") && rule.contains("orbit"), "{rule}");
        assert!(rule.contains("udp dport 4470"), "{rule}");
    }

    #[test]
    fn enforce_wireguard_port_vpn_opens_each_distinct_port() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        TestKernel::install_vpn(&settings);
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        host.restore(|| Ok(PolicyMode::Enforce)).unwrap();
        for local in [51821, 51822] {
            fs::write(
                &host.wg_config,
                format!("[Interface]\nListenPort = {local}\n"),
            )
            .unwrap();
            kernel.configure(&settings, Some(test_ports())).unwrap();
            let text = orbit_firewall::format::ruleset(&kernel.ruleset());
            let expected = BTreeSet::from([51821, local]);
            assert_eq!(
                text.matches(r#"comment "floor:wireguard""#).count(),
                expected.len()
            );
            for port in expected {
                assert!(
                    text.contains(&format!(
                        r#"udp dport {port} counter accept comment "floor:wireguard""#
                    )),
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn enforce_wireguard_port_member_keeps_lan_and_replies_without_public_access() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        host.restore(|| Ok(PolicyMode::Enforce)).unwrap();
        for local in [51821, 51822] {
            fs::write(
                &host.wg_config,
                format!("[Interface]\nListenPort = {local}\n"),
            )
            .unwrap();
            host.set_cluster_lan_allows(vec![ClusterLanAllow {
                source: "192.168.6.40".parse().unwrap(),
                protocol: ClusterLanProtocol::Udp,
                port: NonZeroU16::new(local).unwrap(),
            }])
            .unwrap();
            kernel.configure(&settings, Some(test_ports())).unwrap();
            let table = kernel.ruleset();
            let text = orbit_firewall::format::ruleset(&table);
            assert!(!text.contains(r#"comment "floor:wireguard""#), "{text}");
            let lan = format!(
                r#"ip saddr 192.168.6.40 udp dport {local} counter accept comment "floor:cluster-lan""#
            );
            assert!(text.contains(&lan), "{text}");
            assert!(table.rules.iter().any(|r| r.chain == "input"
                && r.comment == "floor:established"
                && r.exprs.last() == Some(&Expr::Verdict(NftVerdict::Accept))));
        }
    }

    #[test]
    fn enforce_wireguard_port_member_still_rejects_denies_on_both_ports() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        fs::write(&host.wg_config, "[Interface]\nListenPort = 51822\n").unwrap();
        let firewall = host.firewall(PolicyMode::Enforce, Some(test_ports()));
        for port in ["51821", "51822"] {
            let rule = rules::rule_input(
                Verdict::Deny,
                RuleInput {
                    id: 1,
                    port: port.into(),
                    protocol: "udp".into(),
                    source: "any".into(),
                },
            )
            .unwrap();
            assert_eq!(
                firewall.ensure(rule).unwrap_err().code,
                "firewall.protected_port"
            );
        }
    }

    #[test]
    fn first_boot_uses_local_nats_and_wireguard_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        fs::create_dir_all(settings.role_marks()).unwrap();
        fs::write(Path::new(&settings.role_marks()).join("hub"), "installed").unwrap();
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
        assert!(policy.wireguard_ports.is_empty());
        assert_eq!(policy.protected_wireguard_ports, [51821]);
        assert!(
            policy
                .role_ports
                .iter()
                .any(|port| port.label == "nats-agent" && port.port == 4253)
        );
    }

    #[test]
    fn hub_drops_the_broker_agent_and_websocket_ports_after_the_broker_cutover() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        fs::create_dir_all(settings.role_marks()).unwrap();
        let mark = |role: &str| {
            fs::write(Path::new(&settings.role_marks()).join(role), "installed").unwrap();
        };
        mark(orbit_proto::LEGACY_HUB_ROLE);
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
        // The role under its newer name opens the same ports.
        fs::remove_file(Path::new(&settings.role_marks()).join(orbit_proto::LEGACY_HUB_ROLE))
            .unwrap();
        mark("hub");
        assert_eq!(labels(test_ports()), all);
        assert_eq!(labels(cut_over), [("nats".to_owned(), 4252)]);
        // The `nats` node itself keeps every broker port.
        mark("nats");
        assert_eq!(labels(cut_over), all);
    }

    /// A Hub restart loses the answer to a rename the node carried out: the Hub keeps the former name while the node holds
    /// the new one. Removing the role by the Hub's name, in either direction, leaves no record and no broker port.
    #[test]
    fn removing_the_hub_role_after_an_interrupted_rename_closes_its_broker_ports() {
        use crate::executor::role;
        use orbit_proto::{HUB_ROLE, LEGACY_HUB_ROLE};
        use serde_json::json;

        for (held, renamed) in [(LEGACY_HUB_ROLE, HUB_ROLE), (HUB_ROLE, LEGACY_HUB_ROLE)] {
            let ctx = crate::executor::tests::ctx();
            let kernel = TestKernel::default();
            let ports = || {
                kernel
                    .host(&ctx.roles)
                    .firewall(PolicyMode::Enforce, Some(test_ports()))
                    .policy
                    .role_ports
                    .len()
            };
            role::add(&ctx, &json!({"role": held})).unwrap();
            role::add(&ctx, &json!({"role": renamed})).unwrap();
            assert_eq!(role::installed_roles(&ctx.roles.role_marks()), [renamed]);
            assert_eq!(ports(), 3, "a rename keeps the broker ports open");

            let removed = role::remove(&ctx, &json!({"role": held})).unwrap();
            assert_eq!(removed["kept_for"], json!([]), "{held}");
            assert!(
                role::installed_roles(&ctx.roles.role_marks()).is_empty(),
                "{held}"
            );
            assert_eq!(ports(), 0, "{held}");
            fs::remove_dir_all(&ctx.roles.state).unwrap();
        }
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

        let policy = host_policy_for(&settings, PolicyMode::Enforce, vec![22], test_ports(), None);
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
        let marks = s.role_marks();
        fs::create_dir_all(&marks).unwrap();
        for r in ["hub", "app-dev", "database", "vpn", "nats"] {
            fs::write(format!("{marks}/{r}"), "digest").unwrap();
        }

        let policy = host_policy_for(&s, PolicyMode::Enforce, vec![22, 2222], test_ports(), None);
        assert_eq!(policy.mode, PolicyMode::Enforce);
        assert_eq!(policy.ssh_ports, vec![22, 2222]);
        assert_eq!(policy.wireguard_interface.as_deref(), Some("orbit"));
        assert_eq!(policy.wireguard_ports, vec![51821]);
        assert_eq!(policy.incus_bridge.as_deref(), Some("orbitinst0"));
        assert_eq!(policy.bridge_input_ports, vec![3128, 8443, 8319]);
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

        let coexist = host_policy_for(&s, PolicyMode::Coexist, vec![22], test_ports(), None);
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

        let policy = host_policy_for(&s, PolicyMode::Enforce, vec![22], test_ports(), None);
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
            let policy = host_policy_for(&s, PolicyMode::Enforce, vec![22], test_ports(), None);
            assert_eq!(policy.role_ports, Vec::new(), "{held:?}");
            assert!(!policy.role_ports.iter().any(|p| p.port == 53), "{held:?}");
            assert_eq!(policy.wireguard_interface.as_deref(), Some("orbit"));
            assert_eq!(
                policy.wireguard_ports,
                if held.contains(&"vpn") {
                    vec![51821]
                } else {
                    vec![]
                }
            );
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
            let policy = host_policy_for(&s, PolicyMode::Enforce, vec![22], test_ports(), None);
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
            let policy = host_policy_for(&s, PolicyMode::Enforce, vec![22], test_ports(), None);
            assert_eq!(policy.lan_dns, Vec::<std::net::Ipv4Addr>::new(), "{held:?}");
        }
    }

    #[derive(Clone, Copy)]
    struct PanicNetfilter;

    impl Netfilter for PanicNetfilter {
        fn replace(&self, _: &Ruleset) -> Result<(), Failure> {
            panic!("render must never call netfilter.replace");
        }
        fn remove(&self, _: &str) -> Result<(), Failure> {
            panic!("render must never call netfilter.remove");
        }
        fn read(&self, _: &str) -> Result<Live, Failure> {
            panic!("render must never call netfilter.read");
        }
    }

    fn dir_snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if let Ok(bytes) = fs::read(&path) {
                    files.insert(path, bytes);
                }
            }
        }
        files
    }

    #[test]
    fn render_matches_apply_ruleset_and_performs_no_writes() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings(&dir);
        s.firewall_ports = Some(test_ports());
        fs::create_dir_all(s.role_marks()).unwrap();
        for r in ["hub", "ingress", "dns"] {
            fs::write(Path::new(&s.role_marks()).join(r), "installed").unwrap();
        }
        fs::write(
            s.role_settings_path(),
            r#"{"caddy_http_port":8080,"caddy_https_port":8443}"#,
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("vpn")).unwrap();
        fs::write(
            dir.path().join("vpn/dns.json"),
            r#"{"listen":"10.6.0.1","lan":"192.168.6.10","zone":{}}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("firewall-lan-databases.json"),
            r#"{"pg":{"address":"10.20.30.40","port":5432}}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("lan_peers.json"),
            r#"{"incus-peer:worker-1":{"source":"192.168.6.11","port":8444}}"#,
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("firewall")).unwrap();
        fs::write(
            dir.path().join("firewall/rules.json"),
            r#"{"rules":[
                {"id":2,"action":"allow","port":"8000:8100","protocol":"tcp","source":"203.0.113.0/24"},
                {"id":1,"action":"deny","port":"5432","protocol":"tcp","source":"any"}
            ]}"#,
        )
        .unwrap();
        let etc_ssh = dir.path().join("etc_ssh");
        fs::create_dir_all(etc_ssh.join("sshd_config.d")).unwrap();
        fs::write(etc_ssh.join("sshd_config"), "Port 2222\n").unwrap();
        fs::write(etc_ssh.join("sshd_config.d/99-extra.conf"), "Port 2200\n").unwrap();
        let wg_config = dir.path().join("wireguard.conf");
        fs::write(&wg_config, "[Interface]\nListenPort = 51822\n").unwrap();

        let before = dir_snapshot(dir.path());
        let ro_host = HostFirewall {
            roles: &s,
            netfilter: PanicNetfilter,
            wg_config: wg_config.clone(),
            etc_ssh: etc_ssh.clone(),
            ssh_port_env: Some(2223),
            process_ports_ready: |_| false,
            sync_ufw_cluster_lan: |_, _| Ok(orbit_firewall::ufw_shim::ClusterLanSync::default()),
        };
        let (report, rendered) = ro_host.render(None, || Ok(PolicyMode::Enforce)).unwrap();
        assert_eq!(
            dir_snapshot(dir.path()),
            before,
            "render must not create, modify, or delete any file"
        );

        let rendered_ruleset = rendered.expect("enforce mode always produces a table");
        let text = report.format_text();
        assert!(text.contains("# table: inet orbit_firewall"));
        assert!(text.contains("# mode: enforce (probed (no active external ufw))"));
        assert!(text.contains("# roles: dns, hub, ingress"));
        assert!(text.contains("22/tcp (default)"));
        assert!(text.contains("2200/tcp ("));
        assert!(text.contains("2222/tcp ("));
        assert!(text.contains("2223/tcp (ORBIT_SSH_PORT)"));
        assert!(text.contains("# wireguard_ports: (none)"));
        assert!(text.contains("8080/tcp [http]"));
        assert!(text.contains("4252/tcp [nats]"));
        assert!(text.contains("# operator_rules: 2 ("));
        assert!(text.contains(&format!("# table_comment: {}", rendered_ruleset.comment)));
        assert!(text.contains("Hub converge sending different transport_ports"));
        assert!(text.contains("table inet orbit_firewall {"));
        assert!(text.contains(&format!("comment \"{}\"", rendered_ruleset.comment)));

        // Apply on the exact same inputs through TestKernel and assert structural equality.
        let kernel = TestKernel {
            wg_config: Some(wg_config),
            etc_ssh: Some(etc_ssh),
            ssh_port_env: Some(2223),
            ..TestKernel::default()
        };
        kernel.restore(&s, || Ok(PolicyMode::Enforce)).unwrap();
        assert_eq!(rendered_ruleset, kernel.ruleset());
    }

    #[test]
    fn render_drops_replica_lan_peers_to_match_restore() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings(&dir);
        s.firewall_ports = Some(test_ports());
        fs::write(
            dir.path().join("lan_peers.json"),
            r#"{
                "incus-peer:worker-1":{"source":"192.168.6.11","port":8444},
                "replica:x":{"source":"192.168.6.99","port":19443}
            }"#,
        )
        .unwrap();

        let before = dir_snapshot(dir.path());
        let ro_host = HostFirewall {
            roles: &s,
            netfilter: PanicNetfilter,
            wg_config: dir.path().join("wireguard.conf"),
            etc_ssh: dir.path().join("etc_ssh"),
            ssh_port_env: None,
            process_ports_ready: |_| false,
            sync_ufw_cluster_lan: |_, _| Ok(orbit_firewall::ufw_shim::ClusterLanSync::default()),
        };
        let (report, rendered) = ro_host.render(None, || Ok(PolicyMode::Enforce)).unwrap();
        assert_eq!(
            dir_snapshot(dir.path()),
            before,
            "render must leave lan_peers.json untouched on disk"
        );
        assert_eq!(report.replica_peers_dropped, 1);
        assert!(
            report
                .format_text()
                .contains("# replica peers dropped at agent start: 1")
        );
        assert_eq!(
            report.policy.lan_peers,
            vec![LanPeerPort {
                source: "192.168.6.11".parse().unwrap(),
                port: NonZeroU16::new(8444).unwrap(),
            }]
        );

        let kernel = TestKernel::default();
        kernel.restore(&s, || Ok(PolicyMode::Enforce)).unwrap();
        assert_eq!(rendered.unwrap(), kernel.ruleset());
    }

    #[test]
    fn render_uses_active_hub_switch_broker_port_without_transport_ports() {
        use chrono::{DateTime, Duration};
        use orbit_proto::hub_switch::{
            HubEndpoints, HubSwitchPhase, HubSwitchPrepare, HubSwitchState,
        };

        let root = tempfile::tempdir().unwrap();
        let etc = root.path().join("etc");
        let state = root.path().join("var/lib");
        let agent_state = state.join("orbit/agent");
        fs::create_dir_all(etc.join("orbit")).unwrap();
        fs::create_dir_all(agent_state.join("roles")).unwrap();
        fs::write(agent_state.join("roles/hub"), "installed").unwrap();
        fs::write(
            etc.join("orbit/agent.env"),
            "ORBIT_NATS_URL=nats://10.9.0.1:4222\n",
        )
        .unwrap();

        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let mut switch = HubSwitchState::new(
            HubSwitchPrepare {
                operation_id: uuid::Uuid::from_u128(7),
                step_id: "relocate-nats".into(),
                destination: HubEndpoints::nats("nats://10.9.0.2:4299"),
                deadline: now + Duration::seconds(300),
                wireguard_hub: None,
            },
            HubEndpoints::nats("nats://10.9.0.1:4222"),
            now,
        );
        switch.phase = HubSwitchPhase::Switched;
        fs::write(
            agent_state.join(crate::hub_switch::STATE_FILE),
            serde_json::to_vec(&switch).unwrap(),
        )
        .unwrap();

        let before = dir_snapshot(root.path());
        let (roles, ssh_port_env) = load_render_settings(&etc, &state, |_| None).unwrap();
        let ro_host = HostFirewall {
            roles: &roles,
            netfilter: PanicNetfilter,
            wg_config: root.path().join("wg.conf"),
            etc_ssh: root.path().join("etc_ssh"),
            ssh_port_env,
            process_ports_ready: |_| false,
            sync_ufw_cluster_lan: |_, _| Ok(orbit_firewall::ufw_shim::ClusterLanSync::default()),
        };
        let (report, _) = ro_host.render(None, || Ok(PolicyMode::Enforce)).unwrap();
        assert_eq!(
            dir_snapshot(root.path()),
            before,
            "render must never mutate hub-switch.json"
        );
        assert!(
            report
                .policy
                .role_ports
                .iter()
                .any(|p| p.label == "nats-agent" && p.port == 4299),
            "expected nats-agent port 4299 from active hub switch, got {:?}",
            report.policy.role_ports
        );
    }

    #[test]
    fn settings_from_env_matches_between_daemon_config_and_render() {
        let root = tempfile::tempdir().unwrap();
        let etc = root.path().join("etc");
        let state = root.path().join("var/lib");
        let env_map = BTreeMap::from([
            ("ORBIT_NAME_PREFIX", "orbit-alt"),
            ("ORBIT_NATS_URL", "nats://10.0.0.5:4253"),
            (
                "ORBIT_FIREWALL_PORTS",
                r#"{"nats":4252,"agent_nats":4253,"realtime":4254,"wireguard":51821}"#,
            ),
            ("ORBIT_WIREGUARD_INTERFACE", "orbit"),
            ("ORBIT_WEBSOCKET_PORT", "8795"),
            ("ORBIT_POSTGRES_PORT", "5439"),
            ("ORBIT_INSTANCE_PROXY", "http://10.253.0.1:3128"),
            ("ORBIT_NODE", "node-1"),
            ("ORBIT_NATS_CREDENTIALS", "/etc/orbit-alt/nats.nkey"),
        ]);

        let daemon = crate::Config::from_env_with(|k| env_map.get(k).map(|v| (*v).to_owned()))
            .unwrap()
            .roles;

        fs::create_dir_all(etc.join("orbit-alt")).unwrap();
        let env_file: String = env_map
            .iter()
            .map(|(k, v)| format!("{k}='{v}'\n"))
            .collect();
        fs::write(etc.join("orbit-alt/agent.env"), env_file).unwrap();

        // Empty process-env values must fall back to agent.env, matching startup seeding.
        let (rendered, _) = load_render_settings(&etc, &state, |k| match k {
            "ORBIT_NAME_PREFIX" => Some("orbit-alt".into()),
            "ORBIT_NATS_URL" | "ORBIT_WEBSOCKET_PORT" => Some(String::new()),
            _ => None,
        })
        .unwrap();

        assert_eq!(rendered.prefix, daemon.prefix);
        assert_eq!(rendered.wireguard_interface, daemon.wireguard_interface);
        assert_eq!(rendered.agent_nats_port, daemon.agent_nats_port);
        assert_eq!(rendered.firewall_ports, daemon.firewall_ports);
        assert_eq!(rendered.http_port, daemon.http_port);
        assert_eq!(rendered.https_port, daemon.https_port);
        assert_eq!(rendered.websocket_port, daemon.websocket_port);
        assert_eq!(rendered.postgres_port, daemon.postgres_port);
        assert_eq!(rendered.instance_proxy, daemon.instance_proxy);
    }

    #[test]
    fn render_mode_override_produces_enforce_table_on_ufw_active_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings(&dir);
        s.firewall_ports = Some(test_ports());
        fs::create_dir_all(s.role_marks()).unwrap();
        fs::write(Path::new(&s.role_marks()).join("hub"), "installed").unwrap();

        let ufw_active = || Ok(PolicyMode::Coexist);
        let ro_host = HostFirewall {
            roles: &s,
            netfilter: PanicNetfilter,
            wg_config: dir.path().join("wireguard.conf"),
            etc_ssh: dir.path().join("etc_ssh"),
            ssh_port_env: None,
            process_ports_ready: |_| false,
            sync_ufw_cluster_lan: |_, _| Ok(orbit_firewall::ufw_shim::ClusterLanSync::default()),
        };

        // Without --mode on a ufw-active fixture: coexist mode, no table with 0 operator rules.
        let (coexist_report, coexist_ruleset) = ro_host.render(None, ufw_active).unwrap();
        assert_eq!(coexist_report.mode, PolicyMode::Coexist);
        assert!(coexist_ruleset.is_none());
        assert!(
            coexist_report
                .format_text()
                .contains("external ufw is active")
        );
        assert!(
            coexist_report
                .format_text()
                .contains("No table would be installed")
        );

        // With --mode enforce on the same ufw-active fixture: exact enforce table.
        let (enforce_report, enforce_ruleset) = ro_host
            .render(Some(PolicyMode::Enforce), ufw_active)
            .unwrap();
        assert_eq!(enforce_report.mode, PolicyMode::Enforce);
        let enforce_ruleset = enforce_ruleset.expect("enforce mode builds a table");
        assert_default_drop(&enforce_ruleset, true);
        assert!(
            enforce_report
                .format_text()
                .contains("override via --mode enforce")
        );

        let kernel = TestKernel::default();
        kernel.restore(&s, || Ok(PolicyMode::Enforce)).unwrap();
        assert_eq!(enforce_ruleset, kernel.ruleset());

        // Even when firewall.json already persists coexist, --mode enforce previews enforce without writing.
        fs::write(
            dir.path().join("firewall.json"),
            r#"{"mode":"coexist","transport_ports":null}"#,
        )
        .unwrap();
        let before = dir_snapshot(dir.path());
        let (override_report, override_ruleset) = ro_host
            .render(Some(PolicyMode::Enforce), ufw_active)
            .unwrap();
        assert_eq!(override_report.mode, PolicyMode::Enforce);
        assert!(override_report.mode_reason.contains("persisted: coexist"));
        assert_eq!(override_ruleset.unwrap(), kernel.ruleset());
        assert_eq!(dir_snapshot(dir.path()), before);
    }

    #[test]
    fn load_render_settings_handles_env_only_and_strict_error_honesty() {
        let root = tempfile::tempdir().unwrap();
        let etc = root.path().join("etc");
        let state = root.path().join("var/lib");
        let no_env = |_: &str| None;

        // Missing both agent.env and state dir fails clearly.
        let err =
            load_render_settings(&etc, &state, no_env).expect_err("missing config must error");
        assert!(err.contains("no Orbit agent configuration found"), "{err}");

        // Works with only agent.env present (no NATS credentials, no ORBIT_NODE, no state dir).
        fs::create_dir_all(etc.join("orbit")).unwrap();
        fs::write(
            etc.join("orbit/agent.env"),
            "ORBIT_FIREWALL_PORTS='{\"nats\":4222,\"agent_nats\":4222,\"realtime\":8443,\"wireguard\":51820}'\n\
             ORBIT_NATS_URL=nats://10.0.0.1:4222\n\
             ORBIT_SSH_PORT=2222\n\
             ORBIT_HTTP_PORT=8080\n",
        )
        .unwrap();
        let (roles, ssh_port_env) = load_render_settings(&etc, &state, no_env).unwrap();
        assert_eq!(ssh_port_env, Some(2222));
        assert_eq!(roles.http_port, 8080);
        assert_eq!(roles.firewall_ports.unwrap().nats.get(), 4222);
        assert!(
            !state.join("orbit/agent/role-settings.json").exists(),
            "loading env for render must never write role-settings.json"
        );

        // Invalid ORBIT_FIREWALL_PORTS fails clearly.
        let err = load_render_settings(&etc, &state, |k| {
            (k == "ORBIT_FIREWALL_PORTS").then(|| "{bad".into())
        })
        .expect_err("invalid JSON must error");
        assert!(err.contains("ORBIT_FIREWALL_PORTS"), "{err}");

        // Invalid ORBIT_SSH_PORT fails clearly and notes apply's more permissive behavior.
        let err = load_render_settings(&etc, &state, |k| {
            (k == "ORBIT_SSH_PORT").then(|| "notaport".into())
        })
        .expect_err("invalid ssh port must error");
        assert!(
            err.contains("ORBIT_SSH_PORT") && err.contains("apply ignores"),
            "{err}"
        );

        // Invalid role-settings.json fails clearly and notes apply's fallback.
        fs::create_dir_all(state.join("orbit/agent")).unwrap();
        fs::write(state.join("orbit/agent/role-settings.json"), "{bad").unwrap();
        let err = load_render_settings(&etc, &state, no_env)
            .expect_err("invalid role-settings.json must error");
        assert!(
            err.contains("role-settings.json") && err.contains("apply ignores"),
            "{err}"
        );
        fs::remove_file(state.join("orbit/agent/role-settings.json")).unwrap();

        // Invalid WireGuard config and LAN files fail clearly and note apply warns and continues.
        let wg_config = root.path().join("wg.conf");
        fs::write(&wg_config, "[Interface]\nListenPort = notaport\n").unwrap();
        let ro_host = HostFirewall {
            roles: &roles,
            netfilter: PanicNetfilter,
            wg_config: wg_config.clone(),
            etc_ssh: root.path().join("etc_ssh"),
            ssh_port_env,
            process_ports_ready: |_| false,
            sync_ufw_cluster_lan: |_, _| Ok(orbit_firewall::ufw_shim::ClusterLanSync::default()),
        };
        let err = ro_host
            .render(None, || Ok(PolicyMode::Enforce))
            .unwrap_err();
        assert!(err.contains("apply warns and continues"), "{err}");
        fs::remove_file(&wg_config).unwrap();

        fs::write(state.join("orbit/agent/lan_peers.json"), "{bad").unwrap();
        let err = ro_host
            .render(None, || Ok(PolicyMode::Enforce))
            .unwrap_err();
        assert!(
            err.contains("lan_peers.json") && err.contains("apply warns and continues"),
            "{err}"
        );
        fs::remove_file(state.join("orbit/agent/lan_peers.json")).unwrap();

        // Failing ufw probe without firewall.json and without --mode fails clearly.
        let err = ro_host.render(None, failing_probe).unwrap_err();
        assert!(err.contains("cannot determine firewall mode"), "{err}");
    }

    #[test]
    fn observe_reports_local_wireguard_listen_port_in_enforce_and_coexist_modes() {
        for mode in [PolicyMode::Enforce, PolicyMode::Coexist] {
            let dir = tempfile::tempdir().unwrap();
            let settings = settings(&dir);
            let kernel = TestKernel::default();
            let host = kernel.host(&settings);
            host.restore(|| Ok(mode)).unwrap();

            let state = host.observe(|| Ok(mode)).unwrap().unwrap();
            assert_eq!(state.wireguard_listen_port, None, "{mode:?}");

            fs::write(&host.wg_config, "[Interface]\nListenPort = 34106\n[Peer]\n").unwrap();
            let state = host.observe(|| Ok(mode)).unwrap().unwrap();
            assert_eq!(
                state.wireguard_listen_port,
                NonZeroU16::new(34106),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn cluster_lan_allows_apply_in_coexist_mode_sync_ufw_and_survive_restore() {
        use std::net::Ipv4Addr;
        use std::sync::Mutex as StdMutex;

        static UFW_CALLS: StdMutex<Vec<(String, Vec<ClusterLanAllow>)>> = StdMutex::new(Vec::new());
        fn record_ufw(
            prefix: &str,
            allows: &[ClusterLanAllow],
        ) -> Result<orbit_firewall::ufw_shim::ClusterLanSync, String> {
            UFW_CALLS
                .lock()
                .unwrap()
                .push((prefix.to_owned(), allows.to_vec()));
            Ok(orbit_firewall::ufw_shim::ClusterLanSync {
                changed: !allows.is_empty(),
                diagnostics: Vec::new(),
            })
        }

        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        let mut host = kernel.host(&settings);
        host.sync_ufw_cluster_lan = record_ufw;

        UFW_CALLS.lock().unwrap().clear();
        host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
        assert!(kernel.table.borrow().is_none(), "no rules -> no table yet");

        let wg = ClusterLanAllow {
            source: Ipv4Addr::new(192, 168, 6, 40),
            protocol: ClusterLanProtocol::Udp,
            port: NonZeroU16::new(51820).unwrap(),
        };
        let caddy_https = ClusterLanAllow {
            source: Ipv4Addr::new(192, 168, 6, 20),
            protocol: ClusterLanProtocol::Tcp,
            port: NonZeroU16::new(8443).unwrap(),
        };

        let out = host.set_cluster_lan_allows(vec![wg, caddy_https]).unwrap();
        assert_eq!(out["changed"], true);
        assert_eq!(out["rules"], 2);
        let ruleset = kernel.ruleset();
        assert_default_drop(&ruleset, false);
        assert_eq!(
            ruleset
                .rules
                .iter()
                .filter(|r| r.chain == "input" && r.comment == "floor:cluster-lan")
                .count(),
            2
        );
        let recorded = UFW_CALLS.lock().unwrap().last().unwrap().clone();
        assert_eq!(recorded.0, "orbit");
        assert_eq!(recorded.1, vec![caddy_https, wg]);

        // Render preview in coexist mode includes the cluster LAN rules.
        let (report, rendered) = host
            .render(Some(PolicyMode::Coexist), || Ok(PolicyMode::Coexist))
            .unwrap();
        assert!(rendered.is_some());
        let text = report.format_text();
        assert!(
            text.contains(
                "# cluster_lan_allows: 192.168.6.20 -> 8443/tcp, 192.168.6.40 -> 51820/udp"
            ),
            "{text}"
        );

        // Survives reboot + restore in coexist mode.
        kernel.reboot();
        host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
        assert_eq!(
            kernel
                .ruleset()
                .rules
                .iter()
                .filter(|r| r.chain == "input" && r.comment == "floor:cluster-lan")
                .count(),
            2
        );

        // Clearing removes the coexist table and clears UFW.
        host.set_cluster_lan_allows(Vec::new()).unwrap();
        assert!(kernel.table.borrow().is_none());
        let cleared = UFW_CALLS.lock().unwrap().last().unwrap().clone();
        assert!(cleared.1.is_empty());
    }
}
