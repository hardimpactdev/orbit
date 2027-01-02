//! `firewall.*`: Orbit's host firewall policy and operator rules in the node's own nftables table (crate
//! `orbit-firewall`).
//!
//! The table is `<prefix>_firewall` in the `inet` family, with `-` in the name prefix written as `_`: `orbit_firewall`,
//! or `orbit_alt_firewall` on a node shared with another Orbit installation. `/var/lib/<prefix>/agent/firewall` keeps the
//! last table the Hub confirmed: the mode, the Hub's snapshot ([`orbit_proto::firewall::Snapshot`]) and the policy they
//! rendered as. A changed table is kept only once the node reached the Hub with it ([`transaction`]). A second table,
//! `<prefix>_firewall_observe`, only records who reached what over WireGuard
//! ([`orbit_firewall::policy::observe`]), for the read-only `firewall.audit` ([`audit`]). The agent touches no other
//! table.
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
use std::net::Ipv4Addr;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Instant;

use chrono::Utc;
use orbit_firewall::kernel::NodeNetfilter;
use orbit_firewall::nft::Ruleset;
use orbit_firewall::policy::exposure::{Strict, Zones};
use orbit_firewall::policy::observe::{self, Observer};
use orbit_firewall::policy::{HostPolicy, LanDatabase, PolicyMode, Protocol, ServicePort};
use orbit_firewall::rules::{self, FirewallRule};
use orbit_firewall::store::{Admission, Firewall};
use orbit_firewall::ufw_shim::{self, ClusterLanStep, ClusterLanSync, Ufw};
use orbit_proto::ActionError;
use orbit_proto::firewall::exposure::Access;
use orbit_proto::firewall::{
    Applied, Apply, BUS_PORT, ClusterLanAllow, Digest, EmergencyOpen, FirewallState, Report,
    Retire, SNAPSHOT_PARAM, Snapshot, TransportPorts, Unconfirmed,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Context, role, roles};

mod audit;
pub(crate) use audit::docker_serves;
pub(crate) mod boot;
pub(crate) mod confirm;
pub(crate) mod emergency;
mod facts;
pub(crate) mod grants;
mod listeners;
mod retire;
mod revoke;
mod ssh;
#[cfg(test)]
mod strict_tests;
#[cfg(test)]
mod switch_tests;
mod transaction;

use facts::{Facts, Moved, Part};
use revoke::{Ends, Kernel, loaded};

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

fn probe_mode() -> io::Result<PolicyMode> {
    ufw_shim::is_active().map(|active| {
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

/// What the node keeps of its firewall, in `rules.json`: the mode the agent chose, the content of the last snapshot it
/// applied, and the policy both rendered as when the Hub confirmed the table. An agent from before snapshots reads only `rules` there ([`earlier`]), so both always load the same rules.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Stored {
    /// None until the external firewall could be checked once.
    mode: Option<PolicyMode>,
    /// The applied snapshot's revision; 0 before the first one, and after an earlier agent changed the content.
    revision: u64,
    rules: Vec<FirewallRule>,
    /// None on a node that never received any.
    transport_ports: Option<TransportPorts>,
    cluster_lan: Vec<ClusterLanAllow>,
    /// The strict half of the snapshot with its zones as they were when it was applied. None for a legacy one, which uses
    /// none of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    strict: Option<Strict>,
    /// The node's own addresses that its peers dial. They are no part of the table.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    peer_addresses: BTreeSet<Ipv4Addr>,
    /// None before the first start with a build that confirms, and after an earlier agent changed the content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rendered: Option<Rendered>,
}

/// The policy of a confirmed table, as the node's facts gave it then. It holds neither the grants and database listeners,
/// which come and go in files of their own, nor whether the process-port classifier is loaded, which is checked live.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Rendered {
    policy: HostPolicy,
    /// [`HostPolicy::protected_wireguard_ports`], which that type leaves out of its own text and so out of the table's
    /// hash.
    protected_wireguard_ports: Vec<u16>,
    /// The digest of the content the policy was rendered with.
    digest: Option<Digest>,
    /// The node's own half of the policy. Another snapshot is rendered on these, not on what the node says by then.
    facts: Facts,
    /// The Hub's `WireGuard` port when a step took it on and the rest of its snapshot was not confirmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    moved: Option<Moved>,
}

impl Stored {
    /// The snapshot this content comes from, once there is one.
    fn applied(&self) -> Option<Applied> {
        (self.revision > 0).then_some(())?;
        Some(Applied {
            revision: self.revision,
            digest: self.digest()?,
        })
    }

    fn digest(&self) -> Option<Digest> {
        let (rules, lan) = (self.rules.clone(), self.cluster_lan.clone());
        let mut snapshot = Snapshot::new(self.revision, rules, self.transport_ports?, lan);
        if let Some(strict) = self.strict.clone() {
            snapshot.access = Some(Access::Strict);
            snapshot.lan_address = strict.lan_address;
            snapshot.source_sets = strict.source_sets;
            snapshot.exposures = strict.exposures;
        }
        Some(snapshot.digest())
    }

    /// The access this content gives.
    const fn access(&self) -> Access {
        match self.strict {
            Some(_) => Access::Strict,
            None => Access::Legacy,
        }
    }

    /// The policy this content gives on `facts` of the node, of which a step can have `moved` one already.
    fn policy(&self, facts: &Facts, moved: Option<Moved>) -> HostPolicy {
        let mut policy = facts.policy(self.transport_ports, self.strict.as_ref(), moved);
        policy.cluster_lan_allows.clone_from(&self.cluster_lan);
        policy
    }

    /// The identity of the table this renders as, without grants, listeners and the classifier.
    fn table(&self) -> Option<String> {
        let policy = &self.rendered.as_ref()?.policy;
        let (input, forward) = rules::table_rules(&self.rules);
        let hash = orbit_firewall::policy::hash_with_policy(&input, &forward, policy);
        Some(format!("{}:{hash}", policy.mode.as_str()))
    }

    /// Drops a policy that was rendered with another mode or content, which an earlier agent changed since.
    fn checked(mut self) -> Self {
        let digest = self.digest();
        self.rendered = self.rendered.filter(|rendered| {
            Some(rendered.policy.mode) == self.mode && rendered.digest == digest
        });
        self
    }

    /// Whether `snapshot` is newer than what the node holds; false for a repeat of it.
    fn is_older_than(&self, snapshot: &Snapshot) -> Result<bool, ActionError> {
        let sent = snapshot.applied();
        if sent.revision == 0 {
            return Err(input_invalid());
        }
        match self.applied() {
            Some(held) if held == sent => Ok(false),
            Some(held) if held.revision == sent.revision => Err(ActionError::coded(
                "firewall.revision_conflict",
                format_args!(
                    "this node applied revision {} with other content",
                    held.revision
                ),
            )),
            Some(held) if held.revision > sent.revision => Err(ActionError::coded(
                "firewall.revision_stale",
                format_args!(
                    "revision {} is older than the applied {}",
                    sent.revision, held.revision
                ),
            )),
            _ => Ok(true),
        }
    }

    /// This node with the content of `snapshot`, once every rule, peer and exposure in it is one the table can hold. A
    /// strict one looks its zones up with `zones`.
    fn with(&self, snapshot: &Snapshot, zones: ReadZones) -> Result<Self, ActionError> {
        rules::admit(&snapshot.rules).map_err(coded)?;
        if !snapshot
            .cluster_lan
            .iter()
            .all(|allow| allow.source.is_private())
        {
            return Err(coded("firewall.source_invalid"));
        }
        let Snapshot {
            revision,
            rules,
            transport_ports,
            cluster_lan,
            access,
            lan_address,
            source_sets,
            exposures,
            peer_addresses,
        } = snapshot.clone().canonical();
        let own = |ip: &Ipv4Addr| {
            !(ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || ip.is_broadcast())
        };
        if !peer_addresses.iter().all(own) {
            return Err(input_invalid());
        }
        let strict = match access.unwrap_or_default() {
            Access::Legacy => None,
            Access::Strict => {
                let strict = Strict {
                    lan_address,
                    source_sets,
                    exposures,
                    zones: zones(lan_address).map_err(unresolved)?,
                };
                strict.check(&cluster_lan).map_err(failure)?;
                Some(strict)
            }
        };
        Ok(Self {
            mode: self.mode,
            revision,
            rules,
            transport_ports: Some(transport_ports),
            cluster_lan,
            strict,
            peer_addresses,
            rendered: None,
        })
    }
}

/// Looks up the zones of a node with this recorded LAN address ([`orbit_firewall::netread::zones`]).
type ReadZones = fn(Option<Ipv4Addr>) -> Result<Zones, orbit_firewall::Failure>;

/// Looks up the interface that holds one of the node's addresses ([`orbit_firewall::netread::ipv4_address_owner`]).
type Holder = fn(Ipv4Addr) -> Result<Option<String>, orbit_firewall::Failure>;

/// The refusal of a strict snapshot whose zones could not be looked up.
fn unresolved(error: orbit_firewall::Failure) -> ActionError {
    ActionError::coded("firewall.zone_unresolved", error)
}

/// What an order that configures the node says about its firewall.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Sent {
    /// Nothing: the node keeps what it holds.
    Nothing,
    /// The Hub's transport ports alone, from a Hub that has no snapshot for this node. They count until the first
    /// snapshot; a node that applied one takes its ports from there.
    Ports(TransportPorts),
    /// The complete snapshot.
    Snapshot(Box<Snapshot>),
}

impl Sent {
    /// Reads the firewall members of an order's params before anything on the node changes.
    pub(crate) fn of(params: &Value) -> Result<Self, ActionError> {
        if let Some(snapshot) = params.get(SNAPSHOT_PARAM) {
            return Snapshot::deserialize(snapshot)
                .map(|snapshot| Self::Snapshot(Box::new(snapshot)))
                .map_err(|_| input_invalid());
        }
        Option::<TransportPorts>::deserialize(&params["transport_ports"])
            .map(Self::from)
            .map_err(|err| format!("invalid transport_ports: {err}").into())
    }
}

impl From<Option<TransportPorts>> for Sent {
    fn from(ports: Option<TransportPorts>) -> Self {
        ports.map_or(Self::Nothing, Self::Ports)
    }
}

fn coded(code: &'static str) -> ActionError {
    ActionError::from(code).with_code(code)
}

fn input_invalid() -> ActionError {
    coded("firewall.input_invalid")
}

/// The files of an agent from before snapshots. The first start with this build converts them into [`Stored`], which takes
/// the place of its rules file. From then on this agent keeps the other two at what the node holds
/// ([`HostFirewall::keep`]): an agent without snapshots, pinned by an operator or brought back by an update that rolled
/// back, loads its table from all three before it asks anyone. What such an agent changes in them counts when this one
/// starts again ([`HostFirewall::load`]).
mod earlier {
    use super::*;

    #[derive(PartialEq, Serialize, Deserialize)]
    pub(super) struct Configuration {
        pub mode: PolicyMode,
        pub transport_ports: Option<TransportPorts>,
    }

    #[derive(Default, Deserialize)]
    pub(super) struct Rules {
        pub rules: Vec<FirewallRule>,
        /// Older still: the ports the rules file held before `firewall.json`.
        pub ports: Option<Ports>,
    }

    #[derive(Deserialize)]
    pub(super) struct Ports {
        nats: Option<NonZeroU16>,
        agent_nats: NonZeroU16,
        realtime: Option<NonZeroU16>,
        wireguard: Option<NonZeroU16>,
    }

    impl From<Ports> for TransportPorts {
        fn from(ports: Ports) -> Self {
            Self {
                nats: ports.nats.unwrap_or(Self::bootstrap(ports.agent_nats).nats),
                agent_nats: ports.agent_nats,
                realtime: ports.realtime,
                wireguard: ports.wireguard,
                broker_external: false,
                bulk: None,
                bus: None,
            }
        }
    }
}

/// Writes one root-only JSON file, atomically and durably.
fn write_json(path: &Path, content: &impl Serialize) -> Result<(), String> {
    let data = serde_json::to_vec(content).expect("the stored firewall serializes");
    orbit_atomic_file::publish_file(path, &data, 0o600)
        .map_err(|err| format!("firewall.store_failed: {}: {err}", path.display()))?;
    #[cfg(test)]
    retire::tests::step();
    Ok(())
}

/// One JSON file, or `None` when it does not exist.
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    let fail =
        |err: &dyn std::fmt::Display| format!("firewall.store_failed: {}: {err}", path.display());
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|err| fail(&err)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(fail(&err)),
    }
}

/// Syncs Orbit's own Cluster LAN rules in `ufw` ([`orbit_firewall::ufw_shim::sync_cluster_lan`]).
type SyncUfw =
    fn(&str, &[ClusterLanAllow], ClusterLanStep, Option<Instant>) -> Result<ClusterLanSync, String>;

/// This host's own `ufw`.
static HOST_UFW: LazyLock<ufw_shim::Program> = LazyLock::new(ufw_shim::Program::host);

/// Joins the node's persisted configuration with its rules and netlink table.
struct HostFirewall<'a, N> {
    roles: &'a roles::Settings,
    netfilter: N,
    wg_config: PathBuf,
    etc_ssh: PathBuf,
    ssh_port_env: Option<u16>,
    process_ports_ready: fn(&roles::Settings) -> bool,
    sync_ufw_cluster_lan: SyncUfw,
    /// The host's `ufw`, for the order that retires it.
    ufw: &'a (dyn Ufw + Sync),
    zones: ReadZones,
    holder: Holder,
    /// Reads the agent's own connections to the Hub, which no change may end.
    to_hub: &'a (dyn Fn() -> Result<BTreeSet<Ends>, String> + Sync),
    /// Answers once the Hub confirmed the snapshot of the loaded table over a new connection, or when its time is over.
    confirm: &'a (dyn Fn(Applied, Instant) -> Result<(), String> + Sync),
    /// How long a changed table may be loaded without that ([`orbit_proto::firewall::confirm::LIMIT`]).
    limit: std::time::Duration,
    /// How long `ufw` has for its part once the Hub answered ([`transaction::SETTLE`]).
    settle: std::time::Duration,
    /// The systemd that runs the boot unit, for the agent itself. A command on the console leaves the unit alone.
    systemd: Option<boot::Systemd<'a>>,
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
            sync_ufw_cluster_lan: ufw_shim::sync_cluster_lan,
            ufw: &*HOST_UFW,
            zones: orbit_firewall::netread::zones,
            holder: |ip| orbit_firewall::netread::ipv4_address_owner(ip, ""),
            to_hub: &revoke::to_hub,
            confirm: &confirm::ask,
            limit: orbit_proto::firewall::confirm::LIMIT,
            settle: transaction::SETTLE,
            systemd: None,
            wg_config: orbit_agent_vpn::Host::system(roles.wireguard_interface(), &roles.prefix)
                .config(),
            etc_ssh: PathBuf::from("/etc/ssh"),
            ssh_port_env,
        }
    }
}

impl<'a> HostFirewall<'a, NodeNetfilter> {
    fn system(roles: &'a roles::Settings) -> Self {
        let ssh_port_env = std::env::var("ORBIT_SSH_PORT")
            .ok()
            .and_then(|raw| raw.parse::<u16>().ok())
            .filter(|&p| p > 0);
        Self {
            systemd: boot::Systemd::system(),
            ..Self::system_with(roles, NodeNetfilter, ssh_port_env)
        }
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
    pub replica_grants_dropped: usize,
    /// Each as `<interface> <source> -> <destination>:<port>/tcp`, with the time left.
    pub grants: Vec<String>,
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

/// The lines of a preview about who reaches the node, beside its operator rules.
fn write_access(out: &mut String, policy: &HostPolicy) {
    let forwards = if policy.isolates_peers { "no" } else { "yes" };
    let _ = writeln!(out, "# wireguard_forward: {forwards}");
    let Some(strict) = &policy.strict else {
        let _ = writeln!(out, "# access: legacy");
        return;
    };
    let zones = &strict.zones;
    let _ = writeln!(
        out,
        "# access: strict\n# zones: cluster_lan={}, wan_ipv4={}, wan_ipv6={}",
        csv(zones.cluster_lan.clone()),
        csv(zones.wan_ipv4.iter().cloned()),
        csv(zones.wan_ipv6.iter().cloned()),
    );
    for (name, members) in &strict.source_sets {
        let members = csv(members.iter().map(ToString::to_string));
        let _ = writeln!(out, "# source_set {name}: {members}");
    }
    let names = strict
        .exposures
        .iter()
        .map(|exposure| exposure.name.clone());
    let _ = writeln!(out, "# exposures: {}", csv(names));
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
            opt_line("grants", self.grants.clone());
            if p.confined_process_ports {
                let _ = writeln!(out, "# confined_process_ports: enabled");
            }
            write_access(&mut out, p);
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
        if self.replica_grants_dropped > 0 {
            let _ = writeln!(
                out,
                "# replica grants dropped at agent start: {}",
                self.replica_grants_dropped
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
            "# note: the Hub's next snapshot replaces the operator rules, transport ports and Cluster LAN peers"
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
    /// What the node holds. Its folder is root-only.
    fn stored_path(&self) -> PathBuf {
        self.earlier_paths()[1].clone()
    }

    /// What the node holds. An agent from before snapshots that ran since leaves its own content: it writes the rules
    /// file without a revision, and the peers or ports in their files. The node then holds no snapshot, and what that
    /// agent enforced is converted as at the first start. While an attempt to retire `ufw` is marked, the node holds what it
    /// did before, whatever part of the files that attempt wrote.
    fn load(&self) -> Result<Stored, String> {
        let candidates = self.candidates()?;
        if let Some(attempt) = candidates.attempt {
            return Ok(attempt.former);
        }
        let [config, rules, lan] = self.earlier_paths();
        let numbered = read_json::<Value>(&rules)?.filter(|held| held.get("revision").is_some());
        let Some(held) = numbered else {
            return self.convert();
        };
        let mut stored = Stored::deserialize(held)
            .map_err(|err| format!("firewall.store_failed: {}: {err}", rules.display()))?;
        // A save that was cut off changed the others first. This file is still the whole of the policy before it.
        if candidates.keeping {
            return Ok(stored.checked());
        }
        // A file that does not read says nothing. The next write puts it right.
        let lan = read_json::<Vec<ClusterLanAllow>>(&lan).map(Option::unwrap_or_default);
        let config = read_json::<earlier::Configuration>(&config).ok().flatten();
        let peers_changed = lan.is_ok_and(|lan| lan != stored.cluster_lan);
        let ports_changed = config
            .as_ref()
            .is_some_and(|config| config.transport_ports != stored.transport_ports);
        if peers_changed || ports_changed {
            return self.convert();
        }
        stored.mode = config.map(|config| config.mode).or(stored.mode);
        Ok(stored.checked())
    }

    /// What the node holds, for a reader that takes no turn: one file, which every change replaces last and whole. Without
    /// it no start has restored the firewall yet, and there is no mode either. A marked attempt counts as in [`Self::load`].
    fn held(&self) -> Result<Stored, String> {
        if let Some(attempt) = self.candidates()?.attempt {
            return Ok(attempt.former);
        }
        let held = read_json::<Stored>(&self.stored_path())?;
        Ok(held.map(Stored::checked).unwrap_or_default())
    }

    /// The mode and ports, the rules, and the Cluster LAN peers of an agent from before snapshots.
    fn earlier_paths(&self) -> [PathBuf; 3] {
        [
            "firewall.json",
            "firewall/rules.json",
            "cluster-lan-allows.json",
        ]
        .map(|name| Path::new(&self.roles.state).join(name))
    }

    /// Reads the files of an agent from before snapshots, so that they render the same table.
    fn convert(&self) -> Result<Stored, String> {
        let [config, rules, lan] = self.earlier_paths();
        let config: Option<earlier::Configuration> = read_json(&config)?;
        let earlier::Rules { rules, ports } = read_json(&rules)?.unwrap_or_default();
        // An agent from before snapshots rendered its table without a list it could not read.
        let mut cluster_lan: Vec<ClusterLanAllow> = read_json(&lan)
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "cannot read the Cluster LAN firewall policy");
                None
            })
            .unwrap_or_default();
        cluster_lan.retain(|allow| allow.source.is_private());
        cluster_lan.sort_unstable();
        cluster_lan.dedup();
        Ok(Stored {
            mode: config.as_ref().map(|config| config.mode),
            revision: 0,
            rules,
            transport_ports: config
                .and_then(|config| config.transport_ports)
                .or(self.roles.firewall_ports)
                .or(ports.map(Into::into)),
            cluster_lan,
            strict: None,
            peer_addresses: BTreeSet::new(),
            rendered: None,
        })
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

    fn local_wireguard_port(&self) -> Option<NonZeroU16> {
        match wireguard_listen_port(&self.wg_config) {
            Ok(port) => port,
            Err(error) => {
                tracing::warn!(%error, "cannot read the local WireGuard ListenPort");
                None
            }
        }
    }

    /// What the node says about its policy now.
    fn facts(&self, mode: PolicyMode) -> Facts {
        let listen_port = (mode == PolicyMode::Enforce)
            .then(|| self.local_wireguard_port())
            .flatten();
        let ssh_ports = ssh::floor_ports(&self.etc_ssh, self.ssh_port_env);
        Facts::read(self.roles, mode, ssh_ports, listen_port)
    }

    /// The table that `stored` and the node's facts give now.
    fn firewall(&self, mode: PolicyMode, stored: &Stored) -> Firewall<N> {
        let moved = stored.rendered.as_ref().and_then(|held| held.moved);
        self.table_of(stored.policy(&self.facts(mode), moved), stored)
    }

    /// The table of `policy` with everything that needs no confirmation: the grants, the database listeners, the
    /// classifier's permission and what is left of an emergency opening.
    fn table_of(&self, mut policy: HostPolicy, stored: &Stored) -> Firewall<N> {
        if policy.mode == PolicyMode::Enforce {
            policy.confined_process_ports = (self.process_ports_ready)(self.roles);
            match self.lan_databases() {
                Ok(records) => policy
                    .lan_databases
                    .extend(records.into_values().collect::<BTreeSet<_>>()),
                Err(error) => tracing::warn!(%error, "cannot read the LAN database policy"),
            }
        }
        let held = if policy.mode == PolicyMode::Enforce {
            self.held_grants().unwrap_or_else(|error| {
                tracing::warn!(%error, "cannot read the temporary grants");
                grants::Held::default()
            })
        } else {
            grants::Held::default()
        };
        Firewall {
            netfilter: self.netfilter,
            table: table(&self.roles.prefix),
            rules: stored.rules.clone(),
            policy,
            emergency: self.opening(),
            grants: self.grants(&held),
        }
    }

    /// Builds the exact table `restore` / `apply` would install without modifying the kernel, files, or services.
    fn render(
        &self,
        mode_override: Option<PolicyMode>,
        probe: impl FnOnce() -> io::Result<PolicyMode>,
    ) -> Result<(RenderReport, Option<Ruleset>), String> {
        let mut stored = self.load()?;
        // The zones a converge would find now.
        if let Some(strict) = &mut stored.strict {
            strict.zones =
                (self.zones)(strict.lan_address).map_err(|error| unresolved(error).to_string())?;
        }
        let (mode, mode_reason) = match (mode_override, stored.mode) {
            (Some(mode), persisted) => {
                let mut reason = format!("override via --mode {}", mode.as_str());
                if let Some(persisted) = persisted {
                    let _ = write!(reason, "; persisted: {}", persisted.as_str());
                }
                (mode, reason)
            }
            (None, Some(persisted)) => {
                let mut reason = format!("persisted in {}", self.stored_path().display());
                if let Ok(probed) = probe() {
                    if probed == persisted {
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
                (persisted, reason)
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

        // Validate optional inputs strictly before building through the shared `firewall()` path.
        let ssh_port_sources = ssh::floor(&self.etc_ssh, self.ssh_port_env, |path, err| {
            Err(format!(
                "cannot read {}: {err} (apply ignores unreadable sshd config files and continues)",
                path.display()
            ))
        })?;
        let mut held = self
            .held_grants()
            .map_err(|e| format!("{e} (apply warns and continues without the temporary grants)"))?;
        let replicas = held.release(|owner| owner.starts_with(grants::REPLICA));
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
        let mut fw = self.firewall(mode, &stored);
        if mode == PolicyMode::Enforce {
            fw.grants = self.grants(&held);
        }
        let grants = fw.grants.iter().map(|grant| {
            let left = grant.end.map_or("stays".into(), |end| {
                format!("{}s left", end.left.as_secs())
            });
            let interface = grant.interface.as_deref().unwrap_or("(unknown)");
            let source = grant.source;
            let (destination, port) = (grant.destination, grant.port);
            format!("{interface} {source} -> {destination}:{port}/tcp ({left})")
        });
        let grants = grants.collect();
        let (ruleset, operator_rules) = fw.plan().map_err(|e| e.to_string())?;

        let rules_path = self.stored_path();
        let table_comment = ruleset.as_ref().map(|r| r.comment.clone());
        let nft = ruleset.as_ref().map(orbit_firewall::format::ruleset);
        let report = RenderReport {
            table: fw.table,
            mode,
            mode_reason,
            roles_dir: roles_dir.clone(),
            roles: role::installed_roles(&roles_dir),
            ssh_port_sources,
            replica_grants_dropped: replicas.len(),
            grants,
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

impl<N: Kernel + Copy> HostFirewall<'_, N> {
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

    /// Keeps what stands beside the policy table as the node's mode asks: the observation table and the boot unit.
    fn settle_beside(&self) {
        self.install_observation();
        self.settle_boot_unit();
    }

    /// Saves `stored` for this agent and one from before snapshots, and writes only what differs. The rules and the
    /// revision are one file, which comes last: until it is written, the node reports no revision it does not hold.
    fn keep(&self, stored: &Stored) -> Result<(), String> {
        let [config, rules, lan] = self.earlier_paths();
        let peers = read_json::<Vec<ClusterLanAllow>>(&lan)
            .is_ok_and(|held| held.unwrap_or_default() == stored.cluster_lan);
        // Without a mode an earlier agent probes for one, as this one does.
        let wanted = stored.mode.map(|mode| earlier::Configuration {
            mode,
            transport_ports: stored.transport_ports,
        });
        let configured = wanted.is_none() || read_json(&config).is_ok_and(|held| held == wanted);
        if !(peers && configured) {
            self.record(|candidates| candidates.keeping = true)?;
        }
        if !peers {
            write_json(&lan, &stored.cluster_lan)?;
        }
        if let Some(wanted) = wanted.filter(|_| !configured) {
            write_json(&config, &wanted)?;
        }
        if !read_json(&rules).is_ok_and(|held| held.as_ref() == Some(stored)) {
            write_json(&rules, stored)?;
            grants::kept();
        }
        self.record(|candidates| candidates.keeping = false)
    }

    /// The mode and what the node holds, once a start restored them.
    fn configured(&self) -> Result<(PolicyMode, Stored), String> {
        let stored = self.settled(None)?;
        let mode = stored
            .mode
            .ok_or("firewall.store_failed: firewall was not restored")?;
        Ok((mode, stored))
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
        self.take_over_grants()?;
        self.restore_with(probe, install)
    }

    /// Loads the confirmed table, whatever the kernel holds and the node's facts say now. It needs no Hub.
    fn restore_with(
        &self,
        probe: impl FnOnce() -> io::Result<PolicyMode>,
        install: impl FnOnce() -> Result<bool, String>,
    ) -> Result<bool, String> {
        let _turn = self.turn(confirm::TURN)?;
        let restored = self.restore_in_turn(probe, install);
        self.settle_beside();
        restored
    }

    fn restore_in_turn(
        &self,
        probe: impl FnOnce() -> io::Result<PolicyMode>,
        install: impl FnOnce() -> Result<bool, String>,
    ) -> Result<bool, String> {
        let mode = if self.load()?.mode.is_none() {
            check_mode(probe)
        } else {
            None
        };
        // Without the classifier's permission first: a failed install must not leave it in the table.
        let base = HostFirewall {
            roles: self.roles,
            netfilter: self.netfilter,
            wg_config: self.wg_config.clone(),
            etc_ssh: self.etc_ssh.clone(),
            ssh_port_env: self.ssh_port_env,
            process_ports_ready: |_| false,
            sync_ufw_cluster_lan: self.sync_ufw_cluster_lan,
            ufw: self.ufw,
            zones: self.zones,
            holder: self.holder,
            to_hub: self.to_hub,
            confirm: self.confirm,
            limit: self.limit,
            settle: self.settle,
            systemd: self.systemd.clone(),
        };
        // An attempt to retire `ufw` that cannot be undone keeps its table. The agent starts all the same, to say so.
        let protection = match base.settle_retirement() {
            Ok(()) => None,
            Err(error) => {
                let protection = self.protection()?;
                if protection.is_none() {
                    return Err(error);
                }
                tracing::warn!(%error, "cannot undo the retirement of ufw; the enforced table stays");
                protection
            }
        };
        let load = |host: &Self| {
            if let Some(protection) = &protection {
                return host.load_kernel(protection);
            }
            let confirmed = host.settled(mode)?;
            if confirmed.mode.is_none() {
                return host.wait_for_mode(&confirmed);
            }
            // Rules that `ufw` does not delete must not keep the agent from starting: it reports them and goes on.
            let loaded = host.hold(&confirmed)?;
            host.revoke(&confirmed);
            Ok(loaded.changed)
        };
        let changed = load(&base)?;
        if install()? {
            return Ok(load(self)? || changed);
        }
        Ok(changed)
    }

    /// Loads the confirmed table with what is checked live.
    fn reload(&self) -> Result<(), String> {
        let _turn = self.turn(confirm::TURN)?;
        let confirmed = match (self.settled(None), self.protection()?) {
            (Err(_), Some(protection)) => return self.load_kernel(&protection).map(drop),
            (confirmed, _) => confirmed?,
        };
        if confirmed.mode.is_none() {
            return self.wait_for_mode(&confirmed).map(drop);
        }
        self.load_confirmed(&confirmed).map(drop)
    }

    /// Carries out what an order `sent`, with `part` of the node's facts. The order is about something else than the
    /// snapshot, so rules that `ufw` still has to delete do not fail it: the node reports that it did not apply the
    /// snapshot yet, and goes on with its next repair.
    fn configure(
        &self,
        sent: &Sent,
        mode: Option<PolicyMode>,
        part: Part<'_>,
    ) -> Result<(), String> {
        self.configure_probed(sent, || mode, part)
    }

    /// [`Self::configure`] in the mode that `probe` finds.
    fn configure_probed(
        &self,
        sent: &Sent,
        probe: impl Fn() -> Option<PolicyMode>,
        part: Part<'_>,
    ) -> Result<(), String> {
        let probed = probe();
        let _turn = self.turn(confirm::TURN)?;
        let changed = self
            .detected(probed, probe)
            .and_then(|mode| self.change(sent, mode, part));
        self.settle_beside();
        changed.map(drop)
    }

    /// The mode that was `probed` before this turn began, or what `probe` says now when that would change the confirmed one:
    /// the change ahead of this turn can have switched `ufw` off, or on again.
    fn detected(
        &self,
        probed: Option<PolicyMode>,
        probe: impl Fn() -> Option<PolicyMode>,
    ) -> Result<Option<PolicyMode>, String> {
        self.settle_retirement()?;
        Ok(if probed.is_some() && probed != self.load()?.mode {
            probe()
        } else {
            probed
        })
    }

    /// The agent's own upkeep. While another change has its turn this one leaves, since that change settles the table.
    fn repair(&self, probe: impl Fn() -> Option<PolicyMode>) -> Result<(), String> {
        let probed = probe();
        let _turn = match self.turn(std::time::Duration::ZERO) {
            Err(error) if error.starts_with("firewall.busy") => return Ok(()),
            turn => turn?,
        };
        let repaired = self
            .detected(probed, probe)
            .and_then(|mode| self.upkeep(mode));
        self.settle_beside();
        repaired
    }

    /// Whether the node's own policy opens what an operator adds with `rule` anyway, now and once the snapshot `sent` with
    /// it is applied. Without the rule the Hub sends the rest of the snapshot again, so both have to.
    ///
    /// The whole snapshot is checked first, and each of these policies can refuse the rule: the node as it is now, the
    /// table that is loaded, and the one this order would load.
    fn makes_unnecessary(
        &self,
        mode: PolicyMode,
        confirmed: &Stored,
        sent: &Sent,
        rule: &FirewallRule,
    ) -> Result<bool, ActionError> {
        let mut next = self.content(confirmed, sent)?;
        next.rules.retain(|other| other.id != rule.id);
        let facts = match &confirmed.rendered {
            Some(held) => held.facts.clone(),
            None => self.facts(mode),
        };
        let planned = self.confirmed_firewall(&transaction::render(next, facts, None));
        planned.policy.check_strict().map_err(failure)?;
        let mut unnecessary = true;
        for firewall in [
            self.firewall(mode, confirmed),
            self.confirmed_firewall(confirmed),
            planned,
        ] {
            unnecessary &= firewall.admission(rule).map_err(failure)? == Admission::Protected;
        }
        Ok(unnecessary)
    }

    /// `firewall.apply`: applies a newer snapshot. A repeat of the applied one changes nothing.
    fn apply_snapshot(&self, input: &Apply) -> Result<Value, ActionError> {
        let order = input.switch.as_deref();
        let turn = self.turn_of(order)?;
        let apply = || self.apply_in_turn(input, turn.mode, &turn.confirmed);
        match order {
            Some(order) => self.switch(order, &input.snapshot, apply),
            None => apply(),
        }
    }

    fn apply_in_turn(
        &self,
        input: &Apply,
        mode: PolicyMode,
        confirmed: &Stored,
    ) -> Result<Value, ActionError> {
        let answer = |held: &Stored, changed: bool| {
            json!({
                "table": table(&self.roles.prefix),
                "changed": changed,
                "rules": held.rules.len(),
                "revision": held.revision,
            })
        };
        if !confirmed.is_older_than(&input.snapshot)? {
            // It is not applied while `ufw` still holds rules that it takes away.
            if self.applied(confirmed).map_err(store_failure)? != confirmed.applied() {
                let loaded = self.load_confirmed(confirmed).map_err(store_failure)?;
                finished(loaded.unfinished)?;
            }
            return Ok(answer(confirmed, false));
        }
        let sent = Sent::Snapshot(Box::new(input.snapshot.clone()));
        if let Some(id) = input.adds {
            let rule = input
                .snapshot
                .rules
                .iter()
                .find(|rule| rule.id == id)
                .ok_or_else(input_invalid)?;
            rules::check(rule).map_err(coded)?;
            if self.makes_unnecessary(mode, confirmed, &sent, rule)? {
                let mut out = answer(confirmed, false);
                out["protected"] = true.into();
                return Ok(out);
            }
        }
        // On the facts the Hub confirmed: what a failed order left of the node's roles is no part of this one.
        let transaction::Changed {
            changed,
            diagnostics,
            unfinished,
        } = self
            .change_from(confirmed, &sent, None, Part::Nothing)
            .map_err(store_failure)?;
        finished(unfinished)?;
        let mut out = answer(&self.held().map_err(store_failure)?, changed);
        if !diagnostics.is_empty() {
            out["diagnostics"] = json!(diagnostics);
        }
        Ok(out)
    }

    /// The node's firewall as it is now, also while a change waits for the Hub.
    fn observe(
        &self,
        probe: impl Fn() -> io::Result<PolicyMode>,
    ) -> Result<Option<FirewallState>, String> {
        let before = self.candidates()?;
        let state = self.look(check_mode(&probe))?;
        // A change can land between the reads of its file and its table, and one can have switched `ufw` meanwhile.
        if state.as_ref().is_some_and(|state| {
            state.in_sync == Some(false) && state.unconfirmed != Some(Unconfirmed::Waiting)
        }) || self.candidates()? != before
        {
            return self.look(check_mode(&probe));
        }
        Ok(state)
    }

    fn look(&self, detected: Option<PolicyMode>) -> Result<Option<FirewallState>, String> {
        let is_retiring = self.candidates()?.attempt.is_some();
        let stored = self.held()?;
        let Some(mode) = stored.mode else {
            return Ok(None);
        };
        // `ufw` is off on purpose then, and says nothing about the mode.
        let detected = if is_retiring { Some(mode) } else { detected };
        let firewall = self.confirmed_firewall(&stored);
        let live = match firewall.observe() {
            Ok(live) => Some(live),
            Err(error) => {
                tracing::warn!(%error, "cannot read firewall table");
                None
            }
        };
        let emergency_open = live.filter(|live| live.emergency).map(|_| EmergencyOpen {
            until: self
                .emergency()
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "cannot read the emergency opening");
                    None
                })
                .map(|record| record.until),
        });
        let candidates = self.candidates()?;
        Ok(Some(FirewallState {
            mode,
            detected_mode: detected,
            transport_ports: stored.transport_ports,
            in_sync: live.map(|live| live.in_sync),
            wireguard_listen_port: self.local_wireguard_port(),
            applied: self.applied(&stored)?,
            unconfirmed: self.standing(&stored, detected.unwrap_or(mode)),
            emergency_open,
            unsettled: self.held_grants()?.unsettled(),
            revoking: self.is_revoking(),
            ssh_ports: Some(firewall.policy.ssh_ports.iter().copied().collect()),
            boot: (mode == PolicyMode::Enforce).then(|| self.boot_unit()),
            access: Some(stored.access()),
            switch: candidates.switch,
            retirement: candidates.retirement,
        }))
    }

    /// The node's rules, its table and its snapshot. It answers before the external firewall could be checked too, with
    /// the coexistence table such a node runs: the Hub needs the rules to build the first snapshot.
    ///
    /// All of it is read in one turn, so that it fits together. While another change has the turn it is read all the same and
    /// says so: that change can wait for this very Hub, which must not wait for it.
    fn list(&self) -> Result<Report, String> {
        let turn = match self.turn(std::time::Duration::ZERO) {
            Err(error) if error.starts_with("firewall.busy") => None,
            turn => Some(turn?),
        };
        let stored = self.held()?;
        let candidates = self.candidates()?;
        let listed = self
            .confirmed_firewall(&stored)
            .list(self.applied(&stored)?)
            .map_err(|error| error.to_string())?;
        Ok(Report {
            unconfirmed: stored.mode.and_then(|mode| self.standing(&stored, mode)),
            mode: stored.mode,
            access: Some(stored.access()),
            pending: candidates.is_pending(),
            switch: candidates.switch,
            retirement: candidates.retirement,
            busy: turn.is_none(),
            ..listed
        })
    }

    fn set_lan_database(
        &self,
        slug: &str,
        listener: Option<LanDatabase>,
    ) -> Result<Option<LanDatabase>, String> {
        let _turn = self.turn(confirm::TURN)?;
        let mut records = self.lan_databases()?;
        if listener.is_none() && !records.contains_key(slug) {
            return Ok(None);
        }
        if listener.is_some() && self.load()?.mode != Some(PolicyMode::Enforce) {
            return Ok(None);
        }
        let (mode, stored) = self.configured()?;
        match listener {
            Some(listener) => records.insert(slug.to_owned(), listener),
            None => records.remove(slug),
        };
        let before = self.live(&stored)?;
        let mut firewall = self.confirmed_firewall(&stored);
        let previous = std::mem::take(&mut firewall.policy.lan_databases);
        if mode == PolicyMode::Enforce {
            firewall
                .policy
                .lan_databases
                .extend(records.values().copied().collect::<BTreeSet<_>>());
        }
        firewall.sync().map_err(|error| error.to_string())?;
        if listener.is_none() && mode == PolicyMode::Enforce {
            self.start_replacing(before, loaded(&firewall)?)?;
        }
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
        self.revoke(&stored);
        Ok(listener)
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

/// The port this node serves its staged artifacts on: the one of the Hub's transport ports, as this node holds them.
pub(super) fn bulk_port(settings: &roles::Settings) -> NonZeroU16 {
    HostFirewall::system(settings)
        .held()
        .ok()
        .and_then(|stored| stored.transport_ports)
        .or(settings.firewall_ports)
        .and_then(|ports| ports.bulk)
        .unwrap_or(orbit_proto::firewall::BULK_PEER_PORT)
}

fn failure(error: orbit_firewall::Failure) -> ActionError {
    ActionError::from(error.to_string()).with_code(error.code)
}

/// An error whose text starts with its `firewall.*` code. One without is a failed apply.
/// Refuses to call a snapshot applied while `ufw` still holds rules that it takes away, which are `unfinished`.
fn finished(unfinished: Option<String>) -> Result<(), ActionError> {
    unfinished.map_or(Ok(()), |error| {
        Err(ActionError::coded(
            "firewall.apply_failed",
            format_args!("the Hub confirmed the firewall, and ufw still admits addresses that it takes away until a repair deletes them: {error}"),
        ))
    })
}

fn store_failure(error: String) -> ActionError {
    let code = error
        .split(':')
        .next()
        .filter(|code| code.starts_with("firewall."))
        .unwrap_or("firewall.apply_failed")
        .to_owned();
    ActionError::from(error).with_code(code)
}

/// `firewall.apply`.
pub fn apply(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let input = Apply::deserialize(params).map_err(|_| input_invalid())?;
    HostFirewall::system(&ctx.roles).apply_snapshot(&input)
}

/// `firewall.ufw.retire`.
pub fn retire(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let input = Retire::deserialize(params).map_err(|_| input_invalid())?;
    HostFirewall::system(&ctx.roles).retire(&input)
}

/// `firewall.ufw.preflight`: changes nothing, and takes no turn.
pub(super) fn preflight(ctx: &Context) -> Result<orbit_proto::firewall::ufw::Preflight, String> {
    HostFirewall::system(&ctx.roles).preflight()
}

/// An order from a Hub before snapshots, still queued when this agent started. It changed one part of the firewall, and
/// only a whole snapshot does now: the Hub settles the change from what this node reports.
pub fn retired(kind: &str) -> ActionError {
    ActionError::coded(
        "firewall.order_retired",
        format_args!("{kind} is no longer carried out: this agent takes firewall.apply"),
    )
}

/// `firewall.list`.
pub fn list(ctx: &Context) -> Result<Report, String> {
    HostFirewall::system(&ctx.roles).list()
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
/// The table stays the confirmed one: whether the classifier is loaded is no part of it.
pub(super) fn prepare_process_ports(roles: &roles::Settings) -> Result<(), String> {
    let host = HostFirewall::system(roles);
    if (host.process_ports_ready)(roles) {
        return host.reload();
    }
    host.restore_with(probe_mode, || {
        NodeNetfilter::classify_process_ports().map_err(|e| e.to_string())?;
        Ok(true)
    })
    .map(drop)
}

/// Loads the confirmed table for work that needs no change of it.
pub(crate) fn reload(roles: &roles::Settings) -> Result<(), String> {
    as_root(roles, |host| host.reload())
}

/// Keeps what an order about `role` sent and projects it with the current role marks, once the Hub confirmed the table.
pub(crate) fn sync(roles: &roles::Settings, sent: &Sent, role: &str) -> Result<(), ActionError> {
    as_root(roles, |host| host.configure(sent, None, Part::Role(role))).map_err(store_failure)
}

/// Keeps what an operator's converge sent and projects it with everything the node says now, after it checked the
/// external firewall again.
pub(crate) fn reconcile(roles: &roles::Settings, sent: &Sent) -> Result<(), ActionError> {
    as_root(roles, |host| {
        host.configure_probed(sent, || check_mode(probe_mode), Part::All)
    })
    .map_err(store_failure)
}

/// [`reconcile`] for an order no operator asked for: facts of the node that were put back stay so.
pub(crate) fn reconcile_unasked(roles: &roles::Settings, sent: &Sent) -> Result<(), ActionError> {
    as_root(roles, |host| {
        host.configure_probed(sent, || check_mode(probe_mode), Part::New)
    })
    .map_err(store_failure)
}

/// Keeps what an order sent, and nothing that changed on the node.
pub(crate) fn take(roles: &roles::Settings, sent: &Sent) -> Result<(), ActionError> {
    as_root(roles, |host| host.configure(sent, None, Part::Nothing)).map_err(store_failure)
}

/// Follows the LAN address that private DNS answers on, and nothing else that changed on the node.
pub(crate) fn publish_dns(roles: &roles::Settings) -> Result<(), ActionError> {
    as_root(roles, |host| {
        host.configure(&Sent::Nothing, None, Part::Dns)
    })
    .map_err(store_failure)
}

/// The observer's repair ([`HostFirewall::repair`]). It can wait for the Hub, so the caller goes on meanwhile.
pub(crate) fn repair(roles: &roles::Settings) -> Result<(), String> {
    as_root(roles, |host| host.repair(|| check_mode(probe_mode)))
}

/// An order that changes the node's roles, from its start to its end under the role lock. Unless it is [`Self::done`], it
/// failed ([`HostFirewall::end_order`]).
pub(crate) struct RoleOrder(Option<roles::Settings>);

impl RoleOrder {
    pub(crate) fn begin(roles: &roles::Settings) -> Result<Self, ActionError> {
        if !root() {
            return Ok(Self(None));
        }
        HostFirewall::system(roles)
            .begin_order()
            .map_err(store_failure)?;
        Ok(Self(Some(roles.clone())))
    }

    pub(crate) fn done(mut self) {
        self.end(false);
    }

    fn end(&mut self, failed: bool) {
        let Some(roles) = self.0.take() else { return };
        if let Err(error) = HostFirewall::system(&roles).end_order(failed) {
            // The next repair finds the order's mark, and takes it for one that was cut off.
            tracing::warn!(%error, "cannot record how a role order ended for the firewall");
        }
    }
}

impl Drop for RoleOrder {
    fn drop(&mut self) {
        self.end(true);
    }
}

/// Whether the observer has to run [`repair`] although the node reports nothing for it to do.
pub(crate) fn outdated(roles: &roles::Settings) -> bool {
    let host = HostFirewall::system(roles);
    let lacks_grants = || host.lacks_grants();
    host.outdated(None)
        .and_then(|outdated| Ok(outdated || lacks_grants()?))
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot tell whether the firewall needs a repair");
            false
        })
}

/// Runs a step that moves the node's own transport ([`HostFirewall::moving`]). It calls for the firewall where it needs
/// it.
pub(crate) fn moving<T>(
    roles: &roles::Settings,
    sent: &Sent,
    step: impl FnOnce(&mut dyn FnMut() -> Result<(), String>) -> Result<T, String>,
) -> Result<T, String> {
    if !root() {
        return step(&mut || Ok(()));
    }
    HostFirewall::system(roles).moving(sent, step)
}

/// A step's error with the firewall's code when the firewall failed it.
pub(crate) fn step_failure(error: String) -> ActionError {
    if error.starts_with("firewall.") {
        store_failure(error)
    } else {
        error.into()
    }
}

fn root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

fn as_root(
    roles: &roles::Settings,
    change: impl FnOnce(&HostFirewall<'_, NodeNetfilter>) -> Result<(), String>,
) -> Result<(), String> {
    if !root() {
        tracing::debug!("skipping firewall sync without root privileges");
        return Ok(());
    }
    change(&HostFirewall::system(roles))
}

/// The files whose change is news about the firewall, for the observer.
pub(crate) fn watched(roles: &roles::Settings) -> Vec<String> {
    let kept = [
        "rules.json",
        "candidates.json",
        "emergency.json",
        "grants.json",
        "revoking.json",
    ]
    .map(|name| format!("{}/firewall/{name}", roles.state));
    kept.into_iter()
        .chain(boot::watched(&roles.prefix))
        .collect()
}

/// Whether the recorded emergency opening has time left. No file changes when it ends.
pub(crate) fn emergency_open(roles: &roles::Settings) -> bool {
    HostFirewall::system(roles).opening().is_some()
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

/// The environment and base settings the agent's service starts with, read from this host without it.
fn load_agent_settings<'a>(
    etc_root: &Path,
    state_root: &Path,
    process_env: impl Fn(&str) -> Option<String> + 'a,
) -> Result<(roles::Settings, impl Fn(&str) -> Option<String> + 'a), String> {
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

    let env = move |key: &str| {
        process_env(key)
            .filter(|v| !v.is_empty())
            .or_else(|| file_env.get(key).cloned())
    };

    let roles = roles::Settings::from_env_in(state_root, &env).map_err(|e| format!("{e:#}"))?;
    Ok((roles, env))
}

fn load_render_settings(
    etc_root: &Path,
    state_root: &Path,
    process_env: impl Fn(&str) -> Option<String>,
) -> Result<(roles::Settings, Option<u16>), String> {
    let (mut roles, env) = load_agent_settings(etc_root, state_root, process_env)?;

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
            roles = roles.with_role_settings(&role::role_settings_from_env(&env)?);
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
    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

    use orbit_firewall::Failure;
    use orbit_firewall::conntrack::{Connections, Flow, Paths};
    use orbit_firewall::nft::{Element, Expr, Ruleset, Verdict as NftVerdict};
    use orbit_firewall::policy::grants::SET as GRANTS;
    use orbit_firewall::store::{Live, Netfilter};
    use orbit_proto::firewall::{ClusterLanProtocol, Transport, Verdict};

    use super::grants::{End, Tuple};
    use super::*;

    /// A value that threads share: the kernel serves the agent and the console at once.
    #[derive(Default)]
    pub(crate) struct Shared<T>(Mutex<T>);

    impl<T> Shared<T> {
        pub(in crate::executor) fn borrow(&self) -> MutexGuard<'_, T> {
            self.0.lock().unwrap_or_else(PoisonError::into_inner)
        }

        pub(in crate::executor) fn borrow_mut(&self) -> MutexGuard<'_, T> {
            self.borrow()
        }

        pub(super) fn replace(&self, value: T) -> T {
            std::mem::replace(&mut *self.borrow(), value)
        }

        pub(super) fn set(&self, value: T) {
            self.replace(value);
        }
    }

    impl<T: Copy> Shared<T> {
        pub(super) fn get(&self) -> T {
            *self.borrow()
        }
    }

    type Confirm = Box<dyn Fn(Applied, Instant) -> Result<(), String> + Send + Sync>;

    /// The policy the node's facts give with the Hub's `ports`.
    fn host_policy_for(
        settings: &roles::Settings,
        mode: PolicyMode,
        ssh_ports: Vec<u16>,
        ports: TransportPorts,
        local_wg: Option<NonZeroU16>,
    ) -> HostPolicy {
        Facts::read(settings, mode, ssh_ports, local_wg).policy(Some(ports), None, None)
    }

    pub(crate) struct TestKernel {
        pub(super) table: Shared<Option<Ruleset>>,
        pub(super) observation: Shared<Option<Ruleset>>,
        pub(super) elements: Shared<Vec<(&'static str, Element)>>,
        /// What each rule of the policy table counted; 0 where the list ends.
        pub(super) packets: Shared<Vec<u64>>,
        pub(super) replaces: Shared<usize>,
        /// The elements that came or went without a new table.
        pub(super) changes: Shared<usize>,
        /// The connections that run.
        pub(super) flows: Shared<Vec<Flow>>,
        pub(super) fail_end: Shared<bool>,
        pub(super) fail_flows: Shared<bool>,
        /// How many of the next reads of the policy table fail.
        pub(super) failing_reads: Arc<AtomicUsize>,
        pub(super) holder: Holder,
        /// The agent's own connections to its Hub.
        pub(super) to_hub: Box<dyn Fn() -> Result<BTreeSet<Ends>, String> + Send + Sync>,
        pub(super) fail_replace: Shared<bool>,
        pub(super) fail_read: Shared<bool>,
        pub(super) fail_observation: Shared<bool>,
        /// The Hub, which confirms everything unless a test says otherwise.
        pub(super) confirm: Confirm,
        wg_config: Option<PathBuf>,
        etc_ssh: Option<PathBuf>,
        ssh_port_env: Option<u16>,
    }

    impl Default for TestKernel {
        fn default() -> Self {
            Self::confirmed_by(|_| Ok(()))
        }
    }

    impl Netfilter for &TestKernel {
        fn replace(&self, ruleset: &Ruleset) -> Result<(), Failure> {
            retire::tests::step();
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
            retire::tests::step();
            Ok(())
        }

        fn change_elements(
            &self,
            table: &str,
            set: &str,
            add: &[Element],
            remove: &[Element],
        ) -> Result<(), Failure> {
            if self.fail_replace.get() {
                return Err(Failure::from("firewall.apply_failed"));
            }
            self.changes
                .set(self.changes.get() + add.len() + remove.len());
            let mut table = self.slot(table).borrow_mut();
            let elements = &mut table.as_mut().expect("a loaded table").elements;
            elements.retain(|(name, held)| {
                name != set
                    || !add
                        .iter()
                        .chain(remove)
                        .any(|changed| changed.key == held.key)
            });
            elements.extend(add.iter().map(|element| (set.to_owned(), element.clone())));
            Ok(())
        }

        fn remove(&self, table: &str) -> Result<(), Failure> {
            retire::tests::step();
            self.slot(table).replace(None);
            retire::tests::step();
            Ok(())
        }

        fn read(&self, table: &str) -> Result<Live, Failure> {
            let fail = if observes(table) {
                &self.fail_observation
            } else {
                &self.fail_read
            };
            let one_fails = || {
                let less = |left: usize| left.checked_sub(1);
                let failing = &self.failing_reads;
                failing
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, less)
                    .is_ok()
            };
            if fail.get() || (!observes(table) && one_fails()) {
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
                    sets: table.sets.clone(),
                    elements: table.elements.clone(),
                    chains: table.chains.clone(),
                    rules: table.rules.clone(),
                    packets: packets.take(table.rules.len()).map(Some).collect(),
                })
                .unwrap_or_default())
        }
    }

    impl Observer for &TestKernel {
        fn elements(&self, _: &str, set: &str) -> Result<Vec<Element>, Failure> {
            let elements = self.elements.borrow();
            let of_set = elements.iter().filter(|(name, _)| *name == set);
            Ok(of_set.map(|(_, element)| element.clone()).collect())
        }
    }

    impl Connections for &TestKernel {
        fn flows(&self) -> Result<Vec<Flow>, Failure> {
            if self.fail_flows.get() {
                return Err(Failure::from("firewall.read_failed"));
            }
            Ok(self.flows.borrow().clone())
        }

        fn paths(&self) -> Result<Box<dyn Paths>, Failure> {
            Ok(Box::new(TestPaths(BTreeSet::from(
                OWN.map(std::net::IpAddr::from),
            ))))
        }

        fn end(&self, flows: &[Flow]) -> Result<(), Failure> {
            if self.fail_end.get() {
                return Err(Failure::from("firewall.revoke_failed"));
            }
            self.flows.borrow_mut().retain(|flow| !flows.contains(flow));
            Ok(())
        }
    }

    /// What the Hub sends the node this test runs on, whose kernel takes it for real. With `blind`, no lookup of an
    /// interface answers meanwhile.
    pub(crate) fn send_for_real(roles: &roles::Settings, snapshot: Snapshot, blind: bool) {
        let system = HostFirewall::system_with(roles, NodeNetfilter, None).holder;
        let host = HostFirewall {
            holder: if blind {
                |_| Err(Failure::from("network.read_failed"))
            } else {
                system
            },
            confirm: &|_, _| Ok(()),
            ..HostFirewall::system_with(roles, NodeNetfilter, None)
        };
        host.restore(|| Ok(PolicyMode::Enforce)).unwrap();
        host.apply_snapshot(&only(snapshot)).unwrap();
    }

    /// Ends for real what `owner` was granted.
    pub(crate) fn release_for_real(roles: &roles::Settings, owner: &str) {
        let host = HostFirewall {
            to_hub: &|| Ok(BTreeSet::new()),
            ..HostFirewall::system_with(roles, NodeNetfilter, None)
        };
        host.release_grants(|name| name == owner).unwrap();
        assert!(!host.is_revoking());
    }

    /// The addresses of a test node: on `wg0`, on its LAN and public.
    pub(crate) const OWN: [[u8; 4]; 3] = [[10, 44, 0, 1], [192, 168, 6, 10], [192, 0, 2, 1]];

    struct TestPaths(BTreeSet<std::net::IpAddr>);

    impl Paths for TestPaths {
        fn local(&self) -> &BTreeSet<std::net::IpAddr> {
            &self.0
        }

        fn towards(
            &mut self,
            _: Option<std::net::IpAddr>,
            to: std::net::IpAddr,
        ) -> Result<Option<String>, Failure> {
            Ok(Some(
                match to.to_string() {
                    ip if ip.starts_with("10.44.") => "wg0",
                    ip if ip.starts_with("172.17.") => "docker0",
                    _ => "eth0",
                }
                .to_owned(),
            ))
        }
    }

    /// 203.0.113.0/24 is on no interface yet.
    fn holder(ip: Ipv4Addr) -> Result<Option<String>, Failure> {
        Ok(match ip.octets() {
            [10, 44, ..] => Some("wg0".into()),
            [203, 0, 113, _] => None,
            _ => Some("eth0".into()),
        })
    }

    fn observes(table: &str) -> bool {
        table.ends_with("_observe")
    }

    impl TestKernel {
        /// A node whose changed tables `confirm` decides about, where the Hub does.
        pub(crate) fn confirmed_by(
            confirm: impl Fn(Applied) -> Result<(), String> + Send + Sync + 'static,
        ) -> Self {
            Self::confirmed_until(move |applied, _| confirm(applied))
        }

        /// [`Self::confirmed_by`], told by when it has to answer.
        pub(crate) fn confirmed_until(
            confirm: impl Fn(Applied, Instant) -> Result<(), String> + Send + Sync + 'static,
        ) -> Self {
            Self {
                table: Shared::default(),
                observation: Shared::default(),
                elements: Shared::default(),
                packets: Shared::default(),
                replaces: Shared::default(),
                changes: Shared::default(),
                flows: Shared::default(),
                fail_end: Shared::default(),
                fail_flows: Shared::default(),
                failing_reads: Arc::default(),
                holder,
                to_hub: Box::new(|| Ok(BTreeSet::new())),
                fail_replace: Shared::default(),
                fail_read: Shared::default(),
                fail_observation: Shared::default(),
                confirm: Box::new(confirm),
                wg_config: None,
                etc_ssh: None,
                ssh_port_env: None,
            }
        }

        fn slot(&self, table: &str) -> &Shared<Option<Ruleset>> {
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
                sync_ufw_cluster_lan: |_, _, _, _| Ok(ClusterLanSync::default()),
                ufw: &retire::tests::Untouched,
                zones: |_| panic!("only strict access needs zones"),
                holder: self.holder,
                to_hub: &*self.to_hub,
                confirm: &*self.confirm,
                limit: orbit_proto::firewall::confirm::LIMIT,
                settle: transaction::SETTLE,
                systemd: None,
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

        /// An order with the node's facts alone or, with `ports`, the Hub's next snapshot that names them.
        pub(crate) fn configure(
            &self,
            roles: &roles::Settings,
            ports: Option<TransportPorts>,
        ) -> Result<(), String> {
            self.send(
                roles,
                &ports.map_or(Sent::Nothing, |ports| self.next(roles, ports)),
            )
        }

        /// The Hub's next snapshot, which changes the transport ports alone.
        pub(crate) fn next(&self, roles: &roles::Settings, ports: TransportPorts) -> Sent {
            let held = self.host(roles).held().unwrap();
            let snapshot = Snapshot::new(held.revision + 1, held.rules, ports, held.cluster_lan);
            Sent::Snapshot(Box::new(snapshot))
        }

        /// A step that moves the node's own transport.
        pub(crate) fn moving<T>(
            &self,
            roles: &roles::Settings,
            sent: &Sent,
            step: impl FnOnce(&mut dyn FnMut() -> Result<(), String>) -> Result<T, String>,
        ) -> Result<T, String> {
            self.host(roles).moving(sent, step)
        }

        pub(crate) fn send(&self, roles: &roles::Settings, sent: &Sent) -> Result<(), String> {
            self.host(roles).configure(sent, None, Part::All)
        }

        /// The snapshot the node reports.
        pub(crate) fn applied(&self, roles: &roles::Settings) -> Option<Applied> {
            self.host(roles).load().unwrap().applied()
        }

        pub(crate) fn grant(
            &self,
            roles: &roles::Settings,
            owner: &str,
            tuples: &[Tuple],
            end: End,
        ) -> Result<(), String> {
            self.host(roles).grant(owner, tuples, end)
        }

        pub(crate) fn release(&self, roles: &roles::Settings, owner: &str) -> Result<(), String> {
            self.host(roles).release_grants(|name| name == owner)
        }

        /// What each owner on record holds.
        pub(crate) fn owners(&self, roles: &roles::Settings) -> BTreeMap<String, Vec<Tuple>> {
            self.host(roles).held_grants().unwrap().by_owner()
        }

        /// The grants in the kernel, with the time each has left.
        pub(crate) fn grants(&self) -> Vec<(Tuple, Option<std::time::Duration>)> {
            let table = self.ruleset();
            let of_set = table.elements.iter().filter(|(set, _)| set == GRANTS);
            let mut out: Vec<_> = of_set
                .map(|(_, element)| {
                    let ip = |at: usize| {
                        Ipv4Addr::from(<[u8; 4]>::try_from(&element.key[at..at + 4]).unwrap())
                    };
                    let port = u16::from_be_bytes([element.key[24], element.key[25]]);
                    let tuple = Tuple {
                        source: ip(16),
                        destination: ip(20),
                        port: NonZeroU16::new(port).unwrap(),
                    };
                    (
                        tuple,
                        element.expires_ms.map(std::time::Duration::from_millis),
                    )
                })
                .collect();
            out.sort_unstable();
            out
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
            let (mode, held) = host.configured().unwrap();
            let next = Stored {
                rules: vec![rule(1, Verdict::Deny, "5432")],
                ..held
            };
            host.hold(&transaction::render(next, host.facts(mode), None))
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

    pub(super) fn rule(id: u64, action: Verdict, port: &str) -> FirewallRule {
        FirewallRule {
            id,
            action,
            port: port.into(),
            protocol: Transport::Tcp,
            source: "any".into(),
        }
    }

    pub(super) fn lan(last: u8, protocol: ClusterLanProtocol, port: u16) -> ClusterLanAllow {
        ClusterLanAllow {
            source: [192, 168, 6, last].into(),
            protocol,
            port: NonZeroU16::new(port).unwrap(),
        }
    }

    pub(in crate::executor) fn snapshot(
        revision: u64,
        rules: Vec<FirewallRule>,
        cluster_lan: Vec<ClusterLanAllow>,
    ) -> Snapshot {
        Snapshot::new(revision, rules, test_ports(), cluster_lan)
    }

    pub(super) fn only(snapshot: Snapshot) -> Apply {
        Apply {
            snapshot,
            adds: None,
            switch: None,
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
            packets: Some(1),
            expires_ms: Some(1000),
            comment: None,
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
        let peer = Tuple {
            source: [192, 168, 6, 11].into(),
            destination: OWN[1].into(),
            port: NonZeroU16::new(8444).unwrap(),
        };
        kernel
            .grant(&roles, "bulk:1", &[peer], End::Unsettled)
            .unwrap();
        assert_eq!(kernel.replaces.get(), replaces + 1);
        assert_eq!(kernel.changes.get(), 1, "the grant is one element");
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
                host.configure(&Sent::Nothing, None, Part::All).unwrap();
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
        host.configure(&Sent::Nothing, None, Part::All).unwrap();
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
        kernel.configure(&settings, Some(test_ports())).unwrap();
        assert_eq!(host.set_lan_database("pg", Some(listener)).unwrap(), None);
        assert!(!has_lan_rule());

        host.configure(&Sent::Nothing, Some(PolicyMode::Enforce), Part::All)
            .unwrap();
        assert_eq!(
            host.set_lan_database("pg", Some(listener)).unwrap(),
            Some(listener)
        );
        assert!(has_lan_rule());
        assert!(
            host.configure(&Sent::Nothing, Some(PolicyMode::Coexist), Part::All)
                .is_err()
        );
        assert!(has_lan_rule());

        host.set_lan_database("pg", None).unwrap();
        host.configure(&Sent::Nothing, Some(PolicyMode::Coexist), Part::All)
            .unwrap();
        assert!(!has_lan_rule());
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
        assert_eq!(host.load().unwrap().mode, None);
        assert!(host.observe(failing_probe).unwrap().is_none());
        let listed = host.list().unwrap();
        assert!(listed.in_sync);
        assert_eq!(listed.rules[0].id, 1);

        host.configure(&Sent::Nothing, check_mode(failing_probe), Part::All)
            .unwrap();
        assert_eq!(host.load().unwrap().mode, None);
        host.configure(&Sent::Nothing, Some(PolicyMode::Coexist), Part::All)
            .unwrap();
        assert_eq!(host.configured().unwrap().0, PolicyMode::Coexist);
        assert_default_drop(&kernel.ruleset(), false);
        kernel.assert_deny();
    }

    #[test]
    fn first_boot_with_failed_probe_keeps_the_existing_table() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        host.firewall(PolicyMode::Enforce, &with_ports(test_ports()))
            .sync()
            .unwrap();
        let previous = kernel.ruleset();

        assert!(!host.restore(failing_probe).unwrap());
        assert_eq!(kernel.ruleset(), previous);
        assert_eq!(host.load().unwrap().mode, None);

        host.configure(&Sent::Nothing, Some(PolicyMode::Enforce), Part::All)
            .unwrap();
        assert_eq!(host.configured().unwrap().0, PolicyMode::Enforce);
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
            let (_, stored) = host.configured().unwrap();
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
            let kept: Value = serde_json::from_slice(&fs::read(&rules_path).unwrap()).unwrap();
            assert_eq!(kept["rules"], rules);
            assert!(kept.get("ports").is_none());

            kernel.reboot();
            host.restore(|| panic!("boot must use the migrated configuration"))
                .unwrap();
            assert_eq!(kernel.ruleset(), applied);
            fs::remove_file(host.stored_path()).unwrap();
            fs::remove_file(dir.path().join("firewall.json")).unwrap();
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
        kernel.configure(&settings, Some(test_ports())).unwrap();
        kernel.save_deny(&settings);
        let probe = || Ok(PolicyMode::Enforce);
        let observed = host.observe(probe).unwrap().unwrap();
        assert_eq!(observed.mode, PolicyMode::Coexist);
        assert_eq!(observed.detected_mode, Some(PolicyMode::Enforce));
        assert!(observed.needs_reconcile());

        kernel.fail_replace.set(true);
        assert!(
            host.configure(&Sent::Nothing, check_mode(probe), Part::All)
                .is_err()
        );
        assert_eq!(host.configured().unwrap().0, PolicyMode::Coexist);
        assert_default_drop(&kernel.ruleset(), false);
        kernel.assert_deny();
        assert!(host.observe(probe).unwrap().unwrap().needs_reconcile());

        kernel.fail_replace.set(false);
        host.configure(&Sent::Nothing, check_mode(probe), Part::All)
            .unwrap();
        assert_default_drop(&kernel.ruleset(), true);
        kernel.assert_deny();
        assert!(!host.observe(probe).unwrap().unwrap().needs_reconcile());

        kernel.reboot();
        host.restore(failing_probe).unwrap();
        assert_default_drop(&kernel.ruleset(), true);
        kernel.assert_deny();
    }

    fn with_ports(ports: TransportPorts) -> Stored {
        Stored {
            transport_ports: Some(ports),
            ..Stored::default()
        }
    }

    pub(super) fn test_ports() -> TransportPorts {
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
            let stored = Stored {
                transport_ports: Some(ports),
                ..Stored::default()
            };
            host.firewall(PolicyMode::Enforce, &stored).policy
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
            let peers = vec![lan(40, ClusterLanProtocol::Udp, local)];
            host.apply_snapshot(&only(snapshot(u64::from(local), Vec::new(), peers)))
                .unwrap();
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
        host.restore(|| Ok(PolicyMode::Enforce)).unwrap();
        kernel.configure(&settings, Some(test_ports())).unwrap();
        let held = (kernel.ruleset(), kernel.applied(&settings));
        for port in ["51821", "51822"] {
            let refused = host.apply_snapshot(&Apply {
                switch: None,
                snapshot: snapshot(2, vec![rule(1, Verdict::Deny, port)], Vec::new()),
                adds: Some(1),
            });
            assert_eq!(refused.unwrap_err().code(), "firewall.protected_port");
        }
        assert_eq!((kernel.ruleset(), kernel.applied(&settings)), held);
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
            host.firewall(PolicyMode::Enforce, &Stored::default())
                .policy
                .wireguard_ports
                .is_empty()
        );
        fs::write(
            &host.wg_config,
            "[Interface]\nListenPort = 51821 # configured\n[Peer]\n",
        )
        .unwrap();
        let policy = host
            .firewall(PolicyMode::Enforce, &Stored::default())
            .policy;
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
                .firewall(PolicyMode::Enforce, &with_ports(ports))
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
                    .firewall(PolicyMode::Enforce, &with_ports(test_ports()))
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
        fn change_elements(
            &self,
            _: &str,
            _: &str,
            _: &[Element],
            _: &[Element],
        ) -> Result<(), Failure> {
            panic!("render changes nothing")
        }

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
        fs::create_dir_all(dir.path().join("firewall")).unwrap();
        fs::write(
            dir.path().join("firewall/grants.json"),
            r#"{"grants":[{"source":"192.168.6.11","destination":"192.168.6.10","port":20084,
                "owners":{"split-svc:7:a:ssr":"settled"}}]}"#,
        )
        .unwrap();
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
        fs::write(
            etc_ssh.join("sshd_config"),
            "Include sshd_config.d/*.conf\nPort 2222\n",
        )
        .unwrap();
        fs::write(etc_ssh.join("sshd_config.d/99-extra.conf"), "Port 2200\n").unwrap();
        let wg_config = dir.path().join("wireguard.conf");
        fs::write(&wg_config, "[Interface]\nListenPort = 51822\n").unwrap();

        let before = dir_snapshot(dir.path());
        let ro_host = HostFirewall {
            systemd: None,
            roles: &s,
            netfilter: PanicNetfilter,
            wg_config: wg_config.clone(),
            etc_ssh: etc_ssh.clone(),
            ssh_port_env: Some(2223),
            process_ports_ready: |_| false,
            sync_ufw_cluster_lan: |_, _, _, _| Ok(ClusterLanSync::default()),
            ufw: &retire::tests::Untouched,
            zones: |_| panic!("only strict access needs zones"),
            holder,
            to_hub: &|| panic!("a preview ends nothing"),
            confirm: &|_, _| panic!("a preview asks nobody"),
            limit: std::time::Duration::ZERO,
            settle: transaction::SETTLE,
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
        assert!(text.contains("the Hub's next snapshot replaces the operator rules"));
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
    fn render_drops_replica_grants_to_match_restore() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings(&dir);
        s.firewall_ports = Some(test_ports());
        let kernel = TestKernel::default();
        kernel.restore(&s, || Ok(PolicyMode::Enforce)).unwrap();
        for (owner, last) in [("split-svc:4:a:ssr", 11), ("replica:x", 99)] {
            let tuple = Tuple {
                source: [192, 168, 6, last].into(),
                destination: OWN[1].into(),
                port: NonZeroU16::new(8444).unwrap(),
            };
            kernel.grant(&s, owner, &[tuple], End::Unsettled).unwrap();
        }

        let before = dir_snapshot(dir.path());
        let ro_host = HostFirewall {
            systemd: None,
            roles: &s,
            netfilter: PanicNetfilter,
            wg_config: dir.path().join("wireguard.conf"),
            etc_ssh: dir.path().join("etc_ssh"),
            ssh_port_env: None,
            process_ports_ready: |_| false,
            sync_ufw_cluster_lan: |_, _, _, _| Ok(ClusterLanSync::default()),
            ufw: &retire::tests::Untouched,
            zones: |_| panic!("only strict access needs zones"),
            holder,
            to_hub: &|| panic!("a preview ends nothing"),
            confirm: &|_, _| panic!("a preview asks nobody"),
            limit: std::time::Duration::ZERO,
            settle: transaction::SETTLE,
        };
        let (report, rendered) = ro_host.render(None, || Ok(PolicyMode::Enforce)).unwrap();
        assert_eq!(dir_snapshot(dir.path()), before);
        let text = report.format_text();
        assert!(text.contains("# replica grants dropped at agent start: 1"));
        let grant = "# grants: eth0 192.168.6.11 -> 192.168.6.10:8444/tcp (stays)\n";
        assert!(text.contains(grant), "{text}");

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
            systemd: None,
            roles: &roles,
            netfilter: PanicNetfilter,
            wg_config: root.path().join("wg.conf"),
            etc_ssh: root.path().join("etc_ssh"),
            ssh_port_env,
            process_ports_ready: |_| false,
            sync_ufw_cluster_lan: |_, _, _, _| Ok(ClusterLanSync::default()),
            ufw: &retire::tests::Untouched,
            zones: |_| panic!("only strict access needs zones"),
            holder,
            to_hub: &|| panic!("a preview ends nothing"),
            confirm: &|_, _| panic!("a preview asks nobody"),
            limit: std::time::Duration::ZERO,
            settle: transaction::SETTLE,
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
            systemd: None,
            roles: &s,
            netfilter: PanicNetfilter,
            wg_config: dir.path().join("wireguard.conf"),
            etc_ssh: dir.path().join("etc_ssh"),
            ssh_port_env: None,
            process_ports_ready: |_| false,
            sync_ufw_cluster_lan: |_, _, _, _| Ok(ClusterLanSync::default()),
            ufw: &retire::tests::Untouched,
            zones: |_| panic!("only strict access needs zones"),
            holder,
            to_hub: &|| panic!("a preview ends nothing"),
            confirm: &|_, _| panic!("a preview asks nobody"),
            limit: std::time::Duration::ZERO,
            settle: transaction::SETTLE,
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

        // Even when the node already runs in coexist, --mode enforce previews enforce without writing.
        let coexist = Stored {
            mode: Some(PolicyMode::Coexist),
            ..with_ports(test_ports())
        };
        kernel.host(&s).keep(&coexist).unwrap();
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
            systemd: None,
            roles: &roles,
            netfilter: PanicNetfilter,
            wg_config: wg_config.clone(),
            etc_ssh: root.path().join("etc_ssh"),
            ssh_port_env,
            process_ports_ready: |_| false,
            sync_ufw_cluster_lan: |_, _, _, _| Ok(ClusterLanSync::default()),
            ufw: &retire::tests::Untouched,
            zones: |_| panic!("only strict access needs zones"),
            holder,
            to_hub: &|| panic!("a preview ends nothing"),
            confirm: &|_, _| panic!("a preview asks nobody"),
            limit: std::time::Duration::ZERO,
            settle: transaction::SETTLE,
        };
        let err = ro_host
            .render(None, || Ok(PolicyMode::Enforce))
            .unwrap_err();
        assert!(err.contains("apply warns and continues"), "{err}");
        fs::remove_file(&wg_config).unwrap();

        fs::create_dir_all(state.join("orbit/agent/firewall")).unwrap();
        fs::write(state.join("orbit/agent/firewall/grants.json"), "{bad").unwrap();
        let err = ro_host
            .render(None, || Ok(PolicyMode::Enforce))
            .unwrap_err();
        assert!(
            err.contains("grants.json") && err.contains("apply warns and continues"),
            "{err}"
        );
        fs::remove_file(state.join("orbit/agent/firewall/grants.json")).unwrap();

        // Failing ufw probe without a persisted mode and without --mode fails clearly.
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
        use std::sync::Mutex as StdMutex;

        static UFW_CALLS: StdMutex<Vec<(String, Vec<ClusterLanAllow>)>> = StdMutex::new(Vec::new());
        fn record_ufw(
            prefix: &str,
            allows: &[ClusterLanAllow],
            _: ClusterLanStep,
            _: Option<Instant>,
        ) -> Result<ClusterLanSync, String> {
            UFW_CALLS
                .lock()
                .unwrap()
                .push((prefix.to_owned(), allows.to_vec()));
            Ok(ClusterLanSync {
                changed: !allows.is_empty(),
                ..ClusterLanSync::default()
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

        let wg = lan(40, ClusterLanProtocol::Udp, 51820);
        let caddy_https = lan(20, ClusterLanProtocol::Tcp, 8443);

        let sent = snapshot(1, Vec::new(), vec![wg, caddy_https]);
        let out = host.apply_snapshot(&only(sent)).unwrap();
        assert_eq!(out["changed"], true);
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
        host.apply_snapshot(&only(snapshot(2, Vec::new(), Vec::new())))
            .unwrap();
        assert!(kernel.table.borrow().is_none());
        let cleared = UFW_CALLS.lock().unwrap().last().unwrap().clone();
        assert!(cleared.1.is_empty());
    }
    #[test]
    fn stale_or_conflicting_revision_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        host.restore(|| Ok(PolicyMode::Enforce)).unwrap();
        let applied = snapshot(5, vec![rule(1, Verdict::Deny, "25")], Vec::new());
        host.apply_snapshot(&only(applied.clone())).unwrap();
        let held = (kernel.ruleset(), host.load().unwrap());

        let other = |revision| snapshot(revision, vec![rule(2, Verdict::Allow, "25")], Vec::new());
        for (sent, code) in [
            (other(4), "firewall.revision_stale"),
            (other(5), "firewall.revision_conflict"),
            (other(0), "firewall.input_invalid"),
            // An older number with the content the node holds is no repeat either.
            (
                Snapshot {
                    revision: 4,
                    ..applied.clone()
                },
                "firewall.revision_stale",
            ),
        ] {
            let error = host.apply_snapshot(&only(sent.clone())).unwrap_err();
            assert_eq!(error.code(), code);
            // The same content inside a converge is refused as well.
            let error = kernel
                .send(&settings, &Sent::Snapshot(Box::new(sent)))
                .unwrap_err();
            assert!(error.starts_with(code), "{error}");
        }
        assert_eq!((kernel.ruleset(), host.load().unwrap()), held);
        let state = host.observe(|| Ok(PolicyMode::Enforce)).unwrap().unwrap();
        assert_eq!(state.applied, Some(applied.applied()));
    }

    #[test]
    fn repeating_the_applied_revision_changes_nothing() {
        for mode in [PolicyMode::Enforce, PolicyMode::Coexist] {
            let dir = tempfile::tempdir().unwrap();
            let settings = settings(&dir);
            let kernel = TestKernel::default();
            let host = kernel.host(&settings);
            host.restore(|| Ok(mode)).unwrap();
            let sent = only(snapshot(
                1,
                vec![rule(1, Verdict::Deny, "25")],
                vec![lan(40, ClusterLanProtocol::Udp, 51820)],
            ));
            assert_eq!(host.apply_snapshot(&sent).unwrap()["changed"], true);
            let (replaces, files) = (kernel.replaces.get(), dir_snapshot(dir.path()));
            // Not even the kernel is read: a table it could not read stays out of the answer.
            kernel.fail_read.set(true);
            let again = host.apply_snapshot(&sent).unwrap();
            assert_eq!(
                again,
                json!({"table": "orbit_firewall", "changed": false, "rules": 1, "revision": 1})
            );
            assert_eq!(kernel.replaces.get(), replaces);
            assert_eq!(dir_snapshot(dir.path()), files);
        }
    }

    #[test]
    fn a_refused_or_protected_addition_leaves_the_applied_revision() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        fs::create_dir_all(settings.role_marks()).unwrap();
        fs::write(Path::new(&settings.role_marks()).join("nats"), "installed").unwrap();
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        host.restore(|| Ok(PolicyMode::Enforce)).unwrap();
        let first = snapshot(1, vec![rule(1, Verdict::Allow, "8080")], Vec::new());
        host.apply_snapshot(&only(first.clone())).unwrap();
        let add = |revision, added: FirewallRule| Apply {
            switch: None,
            adds: Some(added.id),
            snapshot: snapshot(
                revision,
                vec![rule(1, Verdict::Allow, "8080"), added],
                Vec::new(),
            ),
        };

        // The node's floor already opens its broker port.
        let protected = host
            .apply_snapshot(&add(2, rule(2, Verdict::Allow, "4252")))
            .unwrap();
        assert_eq!(protected["protected"], true);
        assert_eq!(protected["revision"], 1);
        assert_eq!(kernel.applied(&settings), Some(first.applied()));

        // On a shared host a new allow is refused, and the one the node held stays with any later snapshot.
        host.configure(&Sent::Nothing, Some(PolicyMode::Coexist), Part::All)
            .unwrap();
        let error = host
            .apply_snapshot(&add(3, rule(3, Verdict::Allow, "9000")))
            .unwrap_err();
        assert_eq!(error.code(), "firewall.allow_unavailable");
        assert_eq!(kernel.applied(&settings), Some(first.applied()));
        host.apply_snapshot(&add(4, rule(4, Verdict::Deny, "9001")))
            .unwrap();
        let comments: Vec<_> = kernel
            .ruleset()
            .rules
            .iter()
            .filter(|rule| rule.chain == "input" && rule.comment.starts_with("orbit:"))
            .map(|rule| rule.comment.clone())
            .collect();
        assert_eq!(comments, ["orbit:rule-1", "orbit:rule-4"]);
    }

    #[test]
    fn a_snapshot_that_fails_midway_brings_the_former_table_back() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        let mut host = kernel.host(&settings);
        host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
        let first = snapshot(1, vec![rule(1, Verdict::Deny, "25")], Vec::new());
        host.apply_snapshot(&only(first.clone())).unwrap();
        let held = kernel.ruleset();
        // The external firewall refuses the new peer after the kernel took the table.
        host.sync_ufw_cluster_lan = |_, allows, _, _| {
            if allows.is_empty() {
                Ok(Default::default())
            } else {
                Err("ufw refused".into())
            }
        };
        let next = snapshot(2, Vec::new(), vec![lan(40, ClusterLanProtocol::Udp, 51820)]);
        let error = host.apply_snapshot(&only(next)).unwrap_err();
        assert_eq!(error.code(), "firewall.apply_failed");
        assert_eq!(kernel.ruleset(), held);
        assert_eq!(kernel.applied(&settings), Some(first.applied()));
    }

    #[test]
    fn the_files_of_an_earlier_agent_convert_once_to_the_same_table() {
        for mode in [PolicyMode::Enforce, PolicyMode::Coexist] {
            let dir = tempfile::tempdir().unwrap();
            let settings = settings(&dir);
            fs::create_dir_all(settings.role_marks()).unwrap();
            fs::write(Path::new(&settings.role_marks()).join("nats"), "installed").unwrap();
            let wg = lan(40, ClusterLanProtocol::Udp, 51820);
            let rules = [
                rule(7, Verdict::Allow, "8080"),
                rule(3, Verdict::Deny, "5432"),
            ];
            let earlier = [
                (
                    "firewall.json",
                    json!({"mode": mode, "transport_ports": test_ports()}),
                ),
                ("firewall/rules.json", json!({"rules": rules})),
                ("cluster-lan-allows.json", json!([wg])),
            ];
            fs::create_dir_all(dir.path().join("firewall")).unwrap();
            for (name, content) in &earlier {
                fs::write(dir.path().join(name), content.to_string()).unwrap();
            }
            let kernel = TestKernel::default();
            let host = kernel.host(&settings);
            // The table the earlier agent loaded: its policy with the peers of its file, and the rules of its file.
            let mut policy = host_policy_for(&settings, mode, vec![22], test_ports(), None);
            policy.cluster_lan_allows = vec![wg];
            let (input, forward) = rules::table_rules(&rules);
            let before = orbit_firewall::policy::render_with_policy(
                "orbit_firewall",
                &input,
                &forward,
                &policy,
            )
            .unwrap();
            (&kernel).replace(&before).unwrap();
            let replaces = kernel.replaces.get();

            host.restore(|| panic!("the mode is known")).unwrap();
            assert_eq!(kernel.replaces.get(), replaces, "{mode:?}: the same table");
            assert_eq!(kernel.applied(&settings), None, "no snapshot applied yet");
            assert_eq!(table_of_an_earlier_agent(&host), before, "{mode:?}");

            // They count once: the next start loads what this agent keeps, and puts a damaged file right.
            fs::write(dir.path().join("cluster-lan-allows.json"), "damaged").unwrap();
            kernel.reboot();
            host.restore(|| panic!("the mode is known")).unwrap();
            assert_eq!(kernel.ruleset(), before, "{mode:?}");
            assert_eq!(table_of_an_earlier_agent(&host), before, "{mode:?}");
        }
    }

    /// The table an agent from before snapshots loads when it starts, from its own files alone: that release's
    /// `Configuration`, `rules.json` and `cluster-lan-allows.json`, and its policy.
    fn table_of_an_earlier_agent(host: &HostFirewall<'_, &TestKernel>) -> Ruleset {
        let read = |name: &str| -> Value {
            let path = Path::new(&host.roles.state).join(name);
            serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
        };
        let config = read("firewall.json");
        let mode = PolicyMode::deserialize(&config["mode"]).unwrap();
        let ports = TransportPorts::deserialize(&config["transport_ports"]).unwrap();
        let rules =
            Vec::<FirewallRule>::deserialize(&read("firewall/rules.json")["rules"]).unwrap();
        let mut policy = host_policy_for(host.roles, mode, vec![22], ports, None);
        policy.cluster_lan_allows =
            serde_json::from_value(read("cluster-lan-allows.json")).unwrap();
        let (input, forward) = rules::table_rules(&rules);
        orbit_firewall::policy::render_with_policy("orbit_firewall", &input, &forward, &policy)
            .unwrap()
    }

    /// An operator pins the agent back to a release from before snapshots, or its update rolls back, after the rules
    /// changed: that agent loads the node's current table.
    #[test]
    fn an_agent_switched_back_to_an_earlier_release_loads_the_current_rules() {
        for mode in [PolicyMode::Enforce, PolicyMode::Coexist] {
            let dir = tempfile::tempdir().unwrap();
            let settings = settings(&dir);
            fs::create_dir_all(dir.path().join("firewall")).unwrap();
            let allow = rule(1, Verdict::Allow, "8080");
            for (name, content) in [
                (
                    "firewall.json",
                    json!({"mode": mode, "transport_ports": test_ports()}),
                ),
                ("firewall/rules.json", json!({"rules": [allow]})),
                (
                    "cluster-lan-allows.json",
                    json!([lan(40, ClusterLanProtocol::Udp, 51820)]),
                ),
            ] {
                fs::write(dir.path().join(name), content.to_string()).unwrap();
            }
            let kernel = TestKernel::default();
            let mut host = kernel.host(&settings);
            host.restore(|| panic!("the mode is known")).unwrap();
            let comments = |ruleset: &Ruleset| -> Vec<String> {
                let input = ruleset.rules.iter().filter(|rule| rule.chain == "input");
                input
                    .map(|rule| rule.comment.clone())
                    .filter(|comment| comment.starts_with("orbit:"))
                    .collect()
            };
            assert_eq!(
                comments(&table_of_an_earlier_agent(&host)),
                ["orbit:rule-1"]
            );

            // The allow is revoked, a deny added, and another peer admitted.
            let deny = rule(2, Verdict::Deny, "5432");
            let peers = vec![lan(41, ClusterLanProtocol::Udp, 51820)];
            let next = snapshot(1, vec![deny.clone()], peers.clone());
            host.apply_snapshot(&only(next)).unwrap();
            let current = kernel.ruleset();
            assert_eq!(comments(&current), ["orbit:rule-2"]);
            assert_eq!(table_of_an_earlier_agent(&host), current, "{mode:?}");

            // A snapshot that is not applied leaves that agent the former table too.
            host.sync_ufw_cluster_lan = |_, _, step, _| match step {
                ClusterLanStep::Add => Err("ufw refused".into()),
                _ => Ok(Default::default()),
            };
            if mode == PolicyMode::Coexist {
                host.apply_snapshot(&only(snapshot(2, Vec::new(), Vec::new())))
                    .unwrap_err();
            }
            assert_eq!(table_of_an_earlier_agent(&host), current, "{mode:?}");
        }
    }

    /// The agent is updated again after an earlier release ran: it goes on with what that one enforced.
    #[test]
    fn an_agent_updated_again_keeps_what_the_earlier_release_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        host.restore(|| Ok(PolicyMode::Enforce)).unwrap();
        let (allow, deny) = (
            rule(1, Verdict::Allow, "8080"),
            rule(2, Verdict::Deny, "5432"),
        );
        let peers = vec![lan(40, ClusterLanProtocol::Udp, 51820)];
        let sent = snapshot(4, vec![allow, deny.clone()], peers);
        let write = |name: &str, content: Value| {
            fs::write(dir.path().join(name), content.to_string()).unwrap();
        };
        let config = |mode: PolicyMode| json!({"mode": mode, "transport_ports": test_ports()});
        // Each time from the applied snapshot, on to the table the earlier agent loads from what it leaves.
        let update_after = |leave: &dyn Fn()| {
            host.apply_snapshot(&only(sent.clone())).unwrap();
            leave();
            let enforced = table_of_an_earlier_agent(&host);
            kernel.reboot();
            host.restore(|| panic!("the mode is known")).unwrap();
            assert_eq!(kernel.ruleset(), enforced);
            let applied = kernel.applied(&settings);
            // For the next round.
            host.keep(&Stored {
                revision: 0,
                ..host.load().unwrap()
            })
            .unwrap();
            applied
        };
        assert_eq!(update_after(&|| {}), Some(sent.applied()));
        // It found another external firewall, which is no part of the snapshot.
        let coexist = || write("firewall.json", config(PolicyMode::Coexist));
        assert_eq!(update_after(&coexist), Some(sent.applied()));
        let enforce = || write("firewall.json", config(PolicyMode::Enforce));
        assert_eq!(update_after(&enforce), Some(sent.applied()));
        // A Hub from before snapshots had it change the rules, or the peers. That is no snapshot any more.
        let revoked = || write("firewall/rules.json", json!({"rules": [deny]}));
        assert_eq!(update_after(&revoked), None);
        assert_eq!(
            update_after(&|| write("cluster-lan-allows.json", json!([]))),
            None
        );
    }

    #[test]
    fn ports_without_a_snapshot_count_only_until_the_first_one() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        let host = kernel.host(&settings);
        host.restore(|| Ok(PolicyMode::Enforce)).unwrap();
        let ports = |nats| TransportPorts {
            nats: NonZeroU16::new(nats).unwrap(),
            ..test_ports()
        };
        let held = || host.load().unwrap().transport_ports.unwrap().nats.get();
        let alone = |nats| Sent::Ports(ports(nats));
        kernel.send(&settings, &alone(4300)).unwrap();
        assert_eq!(held(), 4300);

        // The order of a new Hub carries both; the snapshot's ports count.
        let sent = Sent::of(&json!({
            "transport_ports": ports(4301),
            SNAPSHOT_PARAM: snapshot(1, Vec::new(), Vec::new()),
        }))
        .unwrap();
        kernel.send(&settings, &sent).unwrap();
        assert_eq!(held(), 4252);
        kernel.send(&settings, &alone(4302)).unwrap();
        assert_eq!(held(), 4252);

        let later = json!({SNAPSHOT_PARAM: {"revision": 2, "added_later": true}});
        assert_eq!(
            Sent::of(&later).unwrap_err().code(),
            "firewall.input_invalid"
        );
    }
}
