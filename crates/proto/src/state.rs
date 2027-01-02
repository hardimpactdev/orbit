//! The node state digest the agent's observer puts into the node state bucket ([`crate::kv::node_state_subject`]), and
//! the rules the Hub uses to decide which converge items a node still needs.
//!
//! The digest is cheap to compute and carries no secret: role digests are keyed with a key that
//! never leaves the node, so they only compare equal to digests from the same node. Tool versions
//! are package names and versions, which are not secret. See `dev/converge-contract.md`.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
pub use orbit_hub_operations::{
    BrokerConnectionState, BrokerHealth, BrokerObservation, DevicePlatformStatus, DnsObservation,
    DnsProbeHealth, DnsProbeObservation, DnsProbeOutcome, DnsResolutionHealth,
    DnsResolutionObservation, DnsResolverSource, HealthReason, HealthStatus, KernelObservation,
    MAX_HEALTHY_OFFSET_MICROS, NodeDevices, NodeRemoteControlStatus,
    NodeRemoteControlTerminalStatus, ObservedUdpEndpoint, PrivateRouteHealth, TimeObservation,
    TimeSourceKind, WireGuardHealth, WireGuardInterfaceState, WireGuardObservation,
    WireGuardPeerHealth, WireGuardPeerObservation, WireGuardPeerPath,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Whether `ip` is a public routable unicast IPv4 or IPv6 address (excludes loopback/stub,
/// RFC1918 private, CGNAT `100.64.0.0/10`, link-local, ULA, multicast, broadcast, unspecified,
/// and IPv4-mapped IPv6).
#[must_use]
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            !v.is_private()
                && !v.is_link_local()
                && !v.is_loopback()
                && !v.is_multicast()
                && !v.is_broadcast()
                && v.octets()[0] != 0
                && v.octets()[0] < 240
                && !(v.octets()[0] == 100 && (64..128).contains(&v.octets()[1]))
        }
        IpAddr::V6(v) => v.segments()[0] & 0xe000 == 0x2000,
    }
}

/// How often the observer reads the node again and republishes its state when nothing changed.
pub const STATE_INTERVAL_SECS: u64 = 30;

/// What the agent observed on its node. Older reports may contain extra fields.
///
/// Every serialized report also carries `known_roles`: the [`crate::ROLES`] of the `orbit-proto` the agent was built
/// with ([`KnownRoles`]). The Hub reads it from the same bytes to send a newer role (`dns`) only to an agent that
/// accepts it; an agent from before the field sends none. `capabilities` ([`crate::CAPABILITIES`]) works the same way
/// for newer orders such as `dns.converge`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct NodeState {
    /// Whether Linux unattended upgrade units are disabled and inactive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apt_auto_upgrades_disabled: Option<bool>,
    /// SHA-256 of the installed Linux Fleet Root CA PEM bytes, or `missing` if no file can be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet_root_ca_sha256: Option<String>,
    /// Whether installed updates require a manual reboot.
    #[serde(default)]
    pub reboot_required: bool,
    /// Kernel observation from an agent that supports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<KernelObservation>,
    /// Linux time synchronization observation from an agent that supports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<TimeObservation>,
    /// Linux public DNS upstream observation from an agent that supports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns: Option<DnsObservation>,
    pub node: String,
    pub observed_at: DateTime<Utc>,
    /// Each role the agent installed (it holds a role mark), by role name.
    pub roles: BTreeMap<String, RoleState>,
    /// Installed packages per Tool Manager: manager (`apt`) → package → version.
    pub tools: BTreeMap<String, BTreeMap<String, String>>,
    /// Optional human-readable display names per manager (`mas` → `"1091189122"` → `"Bear"`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_names: BTreeMap<String, BTreeMap<String, String>>,
    /// Observed upstream update availability per checked Tool Manager (`manager` → `package` → state).
    ///
    /// A manager key is present only when that manager's update check succeeded. Each package that the check covered has
    /// an entry with [`ToolUpdateState::checked_version`]; a package without one was not checked. An agent from before that
    /// field names outdated packages only, and an empty inner map then means that none was outdated ([`covers`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_updates: BTreeMap<String, BTreeMap<String, ToolUpdateState>>,
    /// Every installed version of each package of an observed Tool Manager, the one in use first (`manager` → `package` →
    /// versions), from a macOS agent that reports them. [`Self::tools`] holds what a Tool can be; this also holds what came
    /// along, such as Homebrew's dependencies and older kegs. An observation only, never converge evidence.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub packages: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    /// UTC timestamp of the node's latest upstream Tool update availability check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_updates_checked_at: Option<DateTime<Utc>>,
    /// Keyed digest of the agent settings the role steps read (ports, names, proxy).
    pub settings: String,
    /// The apt packages no Tool may install, update, adopt or remove, each with the refusal's code:
    /// [`ROLE_OWNED`] for a package a role's steps install, [`PROTECTED`] for one the host needs.
    #[serde(default)]
    pub reserved: BTreeMap<String, String>,
    /// Evidence for adoption from managed apt repositories, by repository name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub apt_repositories: BTreeMap<String, AptRepositoryState>,
    /// Canonical SHA-256 digest of the Hub [`crate::RoleSettings`] active on this node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_settings: Option<String>,
    /// The [`crate::pki::NodePki::digest`] of the Caddy PKI the node holds, when it holds one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pki: Option<String>,
    /// The [`crate::runtimes::NodeRuntimes::digest`] of the PHP and Bun minors the node's app roles install.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtimes: Option<String>,
    /// The [`crate::MailTarget`] (`address:port`) an `app-dev` node switched its development mail to, once every running
    /// container uses it and the node's own Mailpit is gone. `None` before that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub development_mail: Option<String>,
    /// The [`crate::conn_server::ConnServerIdentity::digest`] of the active Conn Server installed on this node, when pinned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conn_server: Option<String>,
    /// The host Conn Server install state, its actual active release and each running Instance's reconciliation outcome,
    /// from an Orbit Agent that reports them. [`Self::conn_server`] stays the digest of the verified active release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conn_server_observation: Option<crate::conn_server::ConnServerObservation>,
    /// The provider CLIs this machine holds and runs, from an Agent that takes them from the Hub
    /// ([`crate::provider_cli`]). `None` on an earlier Agent and on a machine that runs no provider CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_clis: Option<crate::provider_cli::Report>,
    /// The IPv4 address of the node's Instance bridge (no prefix length), when the node has one. The Hub compares
    /// it with the bridge address the websocket listener and each database server last bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge_address: Option<String>,
    /// The host firewall policy, its external owner probe, and its transport floor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firewall: Option<crate::firewall::FirewallState>,
    /// The peer tunnel and split DNS currently matching a successful WireGuard converge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard_peer: Option<WireGuardPeerState>,
    /// The WireGuard tunnel's live handshakes and traffic, from an agent that reports it. An observation only: it is
    /// never converge evidence (that is [`Self::wireguard_peer`]) and its counters never trigger a publish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard: Option<WireGuardObservation>,
    /// The agent's NATS broker connection and its credential-free target, from an agent that reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker: Option<BrokerObservation>,
    /// The agent's latest private and public DNS resolution probes, from an agent that reports them. An observation
    /// only, never converge evidence; its sampling times never trigger a publish. Distinct from [`Self::dns`], the
    /// static public upstream configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_resolution: Option<DnsResolutionObservation>,
    /// Power of the routed development Instances and any other Instances the node keeps asleep.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub instance_power: BTreeMap<u64, crate::PowerState>,
    /// The host app's last status, independent of the VM observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_control: Option<NodeRemoteControlStatus>,
    /// What a macOS node learned over each clone's state link ([`crate::vm_link`]), by Instance ID: whether the VM
    /// runs, its address and its Remote Control status. An Instance whose link never opened since the agent started has
    /// none. Linux nodes and older macOS agents report none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vm_observations: BTreeMap<u64, crate::vm_link::VmObservation>,
    /// Whether each device platform of a macOS host can serve devices, from a host with Simulators on. The last report
    /// only: a node without presence offers none of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devices: Option<NodeDevices>,
    /// The [`crate::host_link::DevicesOrder::digest`] of the [`crate::action::DEVICES_CONVERGE`] order a macOS host last
    /// applied: its settings, and the identity its device relay serves under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_settings: Option<String>,
    /// How this node's Remote Control Terminal stands, from an agent that reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_control_terminal: Option<NodeRemoteControlTerminalStatus>,
    /// The [`crate::remote_control::RemoteControlTerminalOrder::digest`] of the
    /// [`crate::action::REMOTE_CONTROL_TERMINAL_CONVERGE`] order the node last applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_control_terminal_digest: Option<String>,
    /// How large the databases on this node are, by the Hub's ID of each: what its servers last said. `None` from an agent that does
    /// not measure them, and before it did so the first time. An observation only, never converge evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_sizes: Option<BTreeMap<i64, crate::database_servers::Size>>,
    /// A macOS node's sealed VM templates: the names of the stopped VMPal VMs that are not Orbit's ephemeral clones,
    /// sorted. Linux nodes and older macOS agents report none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vm_templates: Vec<String>,
    /// Non-ephemeral VMPal VMs on a macOS node that are currently running (or otherwise active and not stopped),
    /// sorted. They cannot be cloned or refreshed until stopped. Linux nodes and older macOS agents report none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub running_vm_templates: Vec<String>,
    /// The approved provider CLI set, by its digest ([`crate::provider_cli::ApprovedSet::digest`]), that a refresh
    /// last verified in each of `vm_templates`. A template no refresh verified, or whose disk was replaced since, is
    /// missing. `None` means unknown: from a Mac whose agent could not read its templates yet, which then lists none in
    /// `vm_templates` either, or predates this evidence. Linux nodes report none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_template_clis: Option<BTreeMap<String, String>>,
    /// Current non-loopback LAN IPv4 addresses assigned to a macOS node's interfaces.
    ///
    /// Hub includes a macOS Cluster member in other members' `lan_peers` only while its latest
    /// reported `lan_addresses` includes its recorded `lan_ip`. Linux nodes and older macOS agents
    /// omit this field (empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan_addresses: Vec<Ipv4Addr>,
    /// Facts about the running agent itself, matching [`crate::Heartbeat`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentState>,
    /// Random UUID generated once per agent process start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<Uuid>,
    /// Monotonic counter starting at 1 and incrementing on every [`NodeState`] put within one boot.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub seq: u64,
    /// Policy-gated capabilities advertised dynamically by this node (merged into the serialized
    /// `capabilities` array alongside [`crate::CAPABILITIES`]).
    #[serde(skip)]
    pub extra_capabilities: Vec<String>,
    /// Apple Developer TeamIdentifier configured in this node's root-owned `apple-signing.toml`,
    /// when `macos.app_sign` is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apple_signing_team_id: Option<String>,
    /// Opaque target IDs supported for macOS release signing on this node (never paths, Team IDs,
    /// entitlements, UDIDs, or profiles).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub apple_signing_targets: Vec<String>,
    /// Opaque target IDs supported for macOS app installation on this node (never paths, Team IDs,
    /// launchd labels, or helper allowlists).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub app_install_targets: Vec<String>,
    /// Opaque iOS delivery targets supported on this node (`app.id` -> sorted opaque
    /// `device_alias`es). Never exposes UDIDs, CoreDevice IDs, device names, Team IDs, or profile
    /// paths.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ios_delivery_targets: BTreeMap<String, Vec<String>>,
}

/// Facts about the running agent itself, matching [`crate::Heartbeat`] so Hub can read them from
/// [`NodeState`] without a separate periodic heartbeat.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentState {
    pub version: String,
    pub started_at: DateTime<Utc>,
    /// The agent folder version the agent runs from (`/opt/<prefix>-agent/<version>`), or
    /// `None` when it runs from elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_version: Option<String>,
    /// The SHA-256 of the running agent binary, as lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// The last swap of the agent Tool on this node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<crate::InstallRecord>,
    /// The public half of the node's seal key (base64 X25519).
    pub seal_key: String,
    /// Whether the node sends its Instances' model requests straight to the AI router now: it holds its own router key and
    /// a router to use it with. False from an agent that does not report it.
    #[serde(default)]
    pub ai_router_direct_ready: bool,
    /// The Hub's ed25519 public key the agent pinned, unpadded base64url ([`crate::Heartbeat::hub_public_key`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_public_key: Option<String>,
    /// The Hub's HTTP origin the agent checked and keeps, as [`crate::hub_url::parse`] writes it. `None` from an agent
    /// that keeps none yet, or cannot ([`crate::HUB_URL_CAPABILITY`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_url: Option<String>,
}

impl Serialize for NodeState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        fn fields<S: serde::Serializer>(
            state: &&NodeState,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            NodeState::serialize(state, serializer)
        }
        #[derive(Serialize)]
        struct Report<'a> {
            #[serde(flatten, serialize_with = "fields")]
            state: &'a NodeState,
            known_roles: &'static [&'static str],
            capabilities: Vec<&'a str>,
        }
        let mut capabilities: Vec<&str> = crate::CAPABILITIES.to_vec();
        for cap in &self.extra_capabilities {
            if !capabilities.contains(&cap.as_str()) {
                capabilities.push(cap.as_str());
            }
        }
        Report {
            state: self,
            known_roles: crate::ROLES,
            capabilities,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for NodeState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        NodeState::deserialize(deserializer)
    }
}

/// Numbers the reports of one run of an agent, by which the Hub tells a newer one from an older one. Clones share the numbers:
/// a node that reports over another transport, or over a new connection, goes on where it was, and never begins anew.
#[derive(Debug, Clone)]
pub struct Sequence {
    boot_id: Uuid,
    last: Arc<AtomicU64>,
}

impl Default for Sequence {
    fn default() -> Self {
        Self {
            boot_id: Uuid::new_v4(),
            last: Arc::default(),
        }
    }
}

impl Sequence {
    /// Makes `state` the newest report of this run. Each send takes a number of its own, also one that fails: the Hub may have
    /// taken a report whose answer was lost.
    pub fn stamp(&self, state: &mut NodeState) {
        state.boot_id = Some(self.boot_id);
        state.seq = self.last.fetch_add(1, Ordering::SeqCst) + 1;
    }
}

/// The roles a node state report says its agent accepts, read from the report's bytes beside [`NodeState`]. `None`
/// for an agent built before reports carried them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct KnownRoles {
    #[serde(default)]
    pub known_roles: Option<Vec<String>>,
    /// The agent's [`crate::CAPABILITIES`] plus any policy-gated dynamic node capabilities; empty
    /// for an agent built before reports carried them.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Apple Developer TeamIdentifier advertised by a macOS node with `macos.app_sign` enabled.
    #[serde(default)]
    pub apple_signing_team_id: Option<String>,
    /// Opaque target IDs advertised by a macOS node with `macos.app_sign` enabled.
    #[serde(default)]
    pub apple_signing_targets: Vec<String>,
    /// Opaque target IDs advertised by a macOS node with `macos.app_install` enabled.
    #[serde(default)]
    pub app_install_targets: Vec<String>,
    /// Opaque iOS delivery targets (`app.id` -> sorted opaque `device_alias`es) advertised by a
    /// macOS node with `macos.ios_delivery` enabled.
    #[serde(default)]
    pub ios_delivery_targets: BTreeMap<String, Vec<String>>,
}

impl KnownRoles {
    /// Whether the agent said it can do `capability` ([`crate::CAPABILITIES`]).
    #[must_use]
    pub fn supports(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|c| c == capability)
    }

    /// Whether the agent said it accepts `role`.
    #[must_use]
    pub fn knows(&self, role: &str) -> bool {
        self.known_roles
            .as_ref()
            .is_some_and(|roles| roles.iter().any(|r| r == role))
    }
}

/// Observed upstream update availability for one installed package.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolUpdateState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_version: Option<String>,
    #[serde(default)]
    pub needs_quit: bool,
    /// The installed version that the check looked at, from an agent that reports it. Without an
    /// [`Self::available_version`] the check confirmed it as the newest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_version: Option<String>,
}

impl ToolUpdateState {
    /// What this check, made at `at`, says of the package now that `installed` is installed. Nothing when the package
    /// changed since to a version that the check neither looked at nor offered.
    #[must_use]
    pub fn candidate(
        &self,
        installed: &str,
        at: DateTime<Utc>,
    ) -> Option<crate::packages::Candidate> {
        let offered = self.available_version.as_deref();
        let version = match self.checked_version.as_deref() {
            Some(checked) if checked == installed => offered.unwrap_or(installed),
            None => offered?,
            Some(_) => offered.filter(|offered| *offered == installed)?,
        };
        Some(crate::packages::Candidate {
            version: version.to_owned(),
            checked_at: Some(at),
            provenance: Vec::new(),
        })
    }
}

/// Whether a manager's successful check says anything of `package`, installed at `installed`.
#[must_use]
pub fn covers(updates: &BTreeMap<String, ToolUpdateState>, package: &str, installed: &str) -> bool {
    match updates.get(package) {
        Some(update) => update.candidate(installed, DateTime::UNIX_EPOCH).is_some(),
        None => updates
            .values()
            .all(|update| update.checked_version.is_none()),
    }
}

/// Evidence that this node is running the WireGuard peer input it last applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireGuardPeerState {
    /// SHA-256 of the canonical order parameters.
    pub input_digest: String,
    /// The public key on the active peer interface.
    pub public_key: String,
}

/// Hashes the WireGuard peer order parameters independent of JSON object key order.
///
/// # Errors
///
/// Returns the serialization error if the parameters cannot be encoded as JSON.
pub fn wireguard_peer_input_digest(input: &serde_json::Value) -> Result<String, serde_json::Error> {
    let mut input = input.clone();
    input.sort_all_objects();
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(&input)?)))
}

/// Observed source and signing key for a managed apt repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AptRepositoryState {
    pub sources_sha256: String,
    pub primary_fingerprint: String,
}

/// The refusal of a Tool write to a package a node role installs.
pub const ROLE_OWNED: &str = "tool.package_role_owned";
/// The refusal of a Tool write to a package the host needs.
pub const PROTECTED: &str = "tool.package_protected";

/// One installed role as the observer sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleState {
    /// Keyed digest of the steps the role would run now (this agent's code and settings).
    pub planned: String,
    /// Keyed digest of the steps of the role's last successful apply; `None` when it has none
    /// (never applied by this rule, or the last apply failed).
    pub applied: Option<String>,
    /// Steps whose result is no longer in place (a changed file, a stopped unit), by description.
    pub drift: Vec<String>,
}

impl RoleState {
    /// The role needs no work: it was applied with the current steps and nothing drifted.
    pub fn in_sync(&self) -> bool {
        self.applied.as_deref() == Some(self.planned.as_str()) && self.drift.is_empty()
    }
}

/// A Tool the Hub wants on a node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesiredTool {
    pub manager: String,
    pub package: String,
    /// An exact version, or `None` for any installed version.
    pub desired_version: Option<String>,
    /// A constraint the installed version must meet ([`crate::version::Constraint`]).
    pub version_constraint: Option<String>,
}

impl DesiredTool {
    /// Whether `state` shows this Tool installed at a version it accepts.
    pub fn met_by(&self, state: &NodeState) -> bool {
        state
            .tools
            .get(&self.manager)
            .and_then(|packages| packages.get(&self.package))
            .is_some_and(|version| self.accepts_version(version))
    }

    /// Whether this Tool accepts the observed installed version.
    pub fn accepts_version(&self, have: &str) -> bool {
        match &self.desired_version {
            None => self.version_constraint.as_deref().is_none_or(|raw| {
                let constraint = crate::version::Constraint::parse(raw);
                let version = crate::version::normalize_debian(have);
                matches!((constraint, version), (Ok(c), Some(v)) if c.allows(&v))
            }),
            Some(want) => have == want,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> NodeState {
        NodeState {
            provider_clis: None,
            apt_auto_upgrades_disabled: None,
            fleet_root_ca_sha256: None,
            reboot_required: false,
            kernel: None,
            time: None,
            dns: None,
            wireguard_peer: None,
            wireguard: None,
            broker: None,
            dns_resolution: None,
            node: "n1".into(),
            observed_at: Utc::now(),
            roles: BTreeMap::new(),
            tool_names: BTreeMap::new(),
            tool_updates: BTreeMap::new(),
            tool_updates_checked_at: None,
            packages: Default::default(),
            tools: BTreeMap::from([(
                "apt".into(),
                BTreeMap::from([("jq".into(), "1.7.1-3".into())]),
            )]),
            settings: "s".into(),
            reserved: BTreeMap::new(),
            apt_repositories: BTreeMap::new(),
            role_settings: None,
            pki: None,
            runtimes: None,
            development_mail: None,
            conn_server: None,
            conn_server_observation: None,
            bridge_address: None,
            firewall: None,
            instance_power: BTreeMap::new(),
            remote_control: None,
            vm_observations: Default::default(),
            devices: None,
            device_settings: None,
            remote_control_terminal: None,
            remote_control_terminal_digest: None,
            vm_templates: Vec::new(),
            database_sizes: None,
            running_vm_templates: Vec::new(),
            vm_template_clis: None,
            lan_addresses: Vec::new(),
            agent: None,
            boot_id: None,
            seq: 0,
            extra_capabilities: Vec::new(),
            apple_signing_team_id: None,
            apple_signing_targets: Vec::new(),
            app_install_targets: Vec::new(),
            ios_delivery_targets: BTreeMap::new(),
        }
    }

    #[test]
    fn devices_reports_are_optional_and_round_trip_per_platform() {
        let mut report = serde_json::to_value(state()).unwrap();
        assert!(report.get("devices").is_none());
        let decode = |value| serde_json::from_value::<NodeState>(value).unwrap();
        assert_eq!(decode(report.clone()).devices, None);
        report["devices"] = serde_json::json!({"android": "android_sdk_missing"});
        let observed = decode(report.clone());
        assert_eq!(
            observed.devices,
            Some(NodeDevices {
                ios: None,
                android: Some(DevicePlatformStatus::AndroidSdkMissing),
            })
        );
        assert_eq!(
            serde_json::to_value(&observed).unwrap()["devices"],
            report["devices"]
        );
    }

    #[test]
    fn terminal_reports_are_optional_and_round_trip() {
        const CAPABILITY: &str = crate::REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY;
        assert_eq!(CAPABILITY, "remote_control_terminal.converge");
        assert_eq!(crate::action::REMOTE_CONTROL_TERMINAL_CONVERGE, CAPABILITY);
        assert!(crate::action::ALL.contains(&crate::action::REMOTE_CONTROL_TERMINAL_CONVERGE));
        assert!(!crate::CAPABILITIES.contains(&CAPABILITY));

        // An agent that knows no Terminal says nothing of it, and its report reads as before.
        let without = state();
        let plain = serde_json::to_value(&without).unwrap();
        assert!(plain.get("remote_control_terminal").is_none());
        assert!(plain.get("remote_control_terminal_digest").is_none());
        assert_eq!(
            serde_json::from_value::<NodeState>(plain.clone()).unwrap(),
            without
        );
        let supports = |report: &serde_json::Value| {
            let known: KnownRoles = serde_json::from_value(report.clone()).unwrap();
            known.supports(CAPABILITY)
        };
        assert!(!supports(&plain));

        // The capability alone changes nothing else in the report.
        let mut able = without.clone();
        able.extra_capabilities = vec![CAPABILITY.into()];
        let mut announced = serde_json::to_value(&able).unwrap();
        assert!(supports(&announced));
        let capabilities = announced["capabilities"].as_array_mut().unwrap();
        assert_eq!(capabilities.pop(), Some(serde_json::json!(CAPABILITY)));
        assert_eq!(announced, plain);

        use NodeRemoteControlTerminalStatus as Status;
        let digest = crate::remote_control::RemoteControlTerminalOrder::disabled().digest();
        for (status, name) in [
            (Status::Off, "off"),
            (Status::NotInstalled, "not_installed"),
            (Status::Starting, "starting"),
            (Status::Ready, "ready"),
            (Status::Failed, "failed"),
        ] {
            let mut reported = without.clone();
            reported.remote_control_terminal = Some(status);
            reported.remote_control_terminal_digest = Some(digest.clone());
            let json = serde_json::to_value(&reported).unwrap();
            assert_eq!(json["remote_control_terminal"], name);
            assert_eq!(json["remote_control_terminal_digest"], digest);
            assert_eq!(serde_json::from_value::<NodeState>(json).unwrap(), reported);
        }
    }

    /// Only a Linux agent has the two handlers. Every agent reports the shared list, a Mac's too.
    #[test]
    fn only_an_agent_that_adds_it_announces_that_it_retires_ufw() {
        const CAPABILITY: &str = crate::FIREWALL_UFW_RETIRE_CAPABILITY;
        let supports = |state: &NodeState| {
            let report = serde_json::to_value(state).unwrap();
            let known: KnownRoles = serde_json::from_value(report).unwrap();
            known.supports(CAPABILITY)
        };
        let mut report = state();
        assert!(!supports(&report));
        report.extra_capabilities = vec![CAPABILITY.into()];
        assert!(supports(&report));
    }

    #[test]
    fn vm_observations_are_optional_and_round_trip() {
        use crate::vm_link::{RemoteControlStatus, VmObservation};
        // A report from an agent before the state link carries none.
        let mut report = serde_json::to_value(state()).unwrap();
        assert!(report.get("vm_observations").is_none());
        let decode = |value| serde_json::from_value::<NodeState>(value).unwrap();
        assert!(decode(report.clone()).vm_observations.is_empty());
        report["vm_observations"] = serde_json::json!({
            "7": {"running": true, "ip": "192.168.64.5", "remote_control": "ready"},
            "8": {"running": false, "remote_control": "not_ready"},
        });
        let observed = decode(report.clone());
        assert_eq!(
            observed.vm_observations,
            BTreeMap::from([
                (
                    7,
                    VmObservation {
                        running: true,
                        ip: Some(std::net::Ipv4Addr::new(192, 168, 64, 5)),
                        remote_control: RemoteControlStatus::Ready,
                    }
                ),
                (8, VmObservation::stopped()),
            ])
        );
        assert_eq!(
            serde_json::to_value(&observed).unwrap()["vm_observations"],
            report["vm_observations"]
        );
    }

    #[test]
    fn kernel_is_optional_and_partial_reports_preserve_unknowns() {
        let mut report = serde_json::to_value(state()).unwrap();
        assert!(report.get("kernel").is_none());
        let decode = |value| serde_json::from_value::<NodeState>(value).unwrap();
        assert_eq!(decode(report.clone()).kernel, None);
        report["kernel"] = serde_json::Value::Null;
        assert_eq!(decode(report.clone()).kernel, None);
        report["kernel"] = serde_json::json!({
            "running_release": "6.8.0-85-generic",
            "security_update_available": false,
        });
        let state = decode(report);
        assert_eq!(
            serde_json::to_value(state).unwrap()["kernel"],
            serde_json::json!({
                "running_release": "6.8.0-85-generic",
                "installed_release": null,
                "installed_version": null,
                "security_update_available": false,
                "security_update_version": null,
                "observed_at": null,
                "security_checked_at": null,
            })
        );
    }

    #[test]
    fn reports_announce_the_roles_the_agent_knows() {
        let original = state();
        let report = serde_json::to_value(&original).unwrap();
        assert_eq!(report["known_roles"], serde_json::json!(crate::ROLES));
        let known: KnownRoles = serde_json::from_value(report.clone()).unwrap();
        assert!(known.knows("dns") && known.knows("vpn") && !known.knows("relay"));
        assert_eq!(
            serde_json::from_value::<NodeState>(report).unwrap(),
            original
        );
        // A report from an agent built before `known_roles` announces nothing.
        let mut legacy = serde_json::to_value(&original).unwrap();
        legacy.as_object_mut().unwrap().remove("known_roles");
        let known: KnownRoles = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(known.known_roles, None);
        assert!(!known.knows("dns"));
        assert_eq!(
            serde_json::from_value::<NodeState>(legacy).unwrap(),
            original
        );
    }

    #[test]
    fn reports_announce_dns_converge_and_an_older_agent_does_not() {
        let mut s = state();
        s.extra_capabilities = vec![
            crate::MACOS_APP_SIGN_CAPABILITY.into(),
            crate::MACOS_APP_INSTALL_CAPABILITY.into(),
            crate::MACOS_APP_INSTALL_TEAM_ANCHOR_CAPABILITY.into(),
            crate::MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY.into(),
            crate::MACOS_IOS_DELIVERY_CAPABILITY.into(),
        ];
        s.apple_signing_team_id = Some("TEAMID1234".into());
        let report = serde_json::to_value(s).unwrap();
        let known: KnownRoles = serde_json::from_value(report.clone()).unwrap();
        assert!(known.supports(crate::DNS_CONVERGE_CAPABILITY));
        assert!(known.supports(crate::MACOS_APP_SIGN_CAPABILITY));
        assert!(known.supports(crate::MACOS_APP_INSTALL_CAPABILITY));
        assert!(known.supports(crate::MACOS_APP_INSTALL_TEAM_ANCHOR_CAPABILITY));
        assert!(known.supports(crate::MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY));
        assert!(known.supports(crate::MACOS_IOS_DELIVERY_CAPABILITY));
        assert_eq!(known.apple_signing_team_id.as_deref(), Some("TEAMID1234"));
        let mut legacy = report;
        legacy.as_object_mut().unwrap().remove("capabilities");
        legacy
            .as_object_mut()
            .unwrap()
            .remove("apple_signing_team_id");
        let known: KnownRoles = serde_json::from_value(legacy).unwrap();
        assert!(!known.supports(crate::DNS_CONVERGE_CAPABILITY));
        assert!(!known.supports(crate::MACOS_APP_SIGN_CAPABILITY));
        assert!(!known.supports(crate::MACOS_APP_INSTALL_TEAM_ANCHOR_CAPABILITY));
        assert!(!known.supports(crate::MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY));
        assert!(!known.supports(crate::MACOS_IOS_DELIVERY_CAPABILITY));
        assert_eq!(known.apple_signing_team_id, None);
        assert!(known.knows("dns"), "roles and capabilities are read apart");
    }

    #[test]
    fn node_state_accepts_a_legacy_metrics_field() {
        let state = state();
        let mut report = serde_json::to_value(&state).unwrap();
        report["metrics"] = serde_json::json!({"uptime_seconds": 3600, "cores": [0.25]});
        assert_eq!(serde_json::from_value::<NodeState>(report).unwrap(), state);
    }

    #[test]
    fn vm_templates_are_optional_in_node_state() {
        let mut state = state();
        let older = serde_json::to_value(&state).unwrap();
        assert!(
            older.get("vm_templates").is_none()
                && older.get("running_vm_templates").is_none()
                && older.get("vm_template_clis").is_none()
        );
        assert_eq!(serde_json::from_value::<NodeState>(older).unwrap(), state);

        state.vm_templates = vec!["mac-base".into(), "orbit-macos-abc123".into()];
        state.running_vm_templates = vec!["studio-vm".into()];
        // An agent that verified nothing yet still tells the Hub that it keeps this evidence.
        state.vm_template_clis = Some(BTreeMap::new());
        let report = serde_json::to_value(&state).unwrap();
        assert_eq!(
            report["vm_templates"],
            serde_json::json!(["mac-base", "orbit-macos-abc123"])
        );
        assert_eq!(
            report["running_vm_templates"],
            serde_json::json!(["studio-vm"])
        );
        assert_eq!(report["vm_template_clis"], serde_json::json!({}));
        assert_eq!(serde_json::from_value::<NodeState>(report).unwrap(), state);
    }

    #[test]
    fn fleet_root_ca_observation_is_optional_in_node_state() {
        let mut state = state();
        let older = serde_json::to_value(&state).unwrap();
        assert!(older.get("fleet_root_ca_sha256").is_none());
        assert_eq!(serde_json::from_value::<NodeState>(older).unwrap(), state);

        state.fleet_root_ca_sha256 = Some("missing".into());
        let report = serde_json::to_value(&state).unwrap();
        assert_eq!(report["fleet_root_ca_sha256"], "missing");
        assert_eq!(serde_json::from_value::<NodeState>(report).unwrap(), state);
    }

    #[test]
    fn role_in_sync_needs_the_current_steps_and_no_drift() {
        let mut role = RoleState {
            planned: "a".into(),
            applied: Some("a".into()),
            drift: vec![],
        };
        assert!(role.in_sync());
        role.drift.push("file /etc/x".into());
        assert!(!role.in_sync());
        role.drift.clear();
        role.applied = Some("b".into());
        assert!(!role.in_sync());
        role.applied = None;
        assert!(!role.in_sync());
    }

    #[test]
    fn tool_matches_any_or_exact_version() {
        let s = state();
        let tool = |package: &str, version: Option<&str>| DesiredTool {
            manager: "apt".into(),
            package: package.into(),
            desired_version: version.map(Into::into),
            version_constraint: None,
        };
        assert!(tool("jq", None).met_by(&s));
        assert!(tool("jq", Some("1.7.1-3")).met_by(&s));
        assert!(!tool("jq", Some("1.8.0-1")).met_by(&s));
        assert!(!tool("ripgrep", None).met_by(&s));
        let other_manager = DesiredTool {
            manager: "composer".into(),
            ..tool("jq", None)
        };
        assert!(!other_manager.met_by(&s));
    }

    #[test]
    fn a_tool_with_a_constraint_is_met_only_inside_it() {
        let s = state();
        let tool = |constraint: &str| DesiredTool {
            manager: "apt".into(),
            package: "jq".into(),
            desired_version: None,
            version_constraint: Some(constraint.into()),
        };
        assert!(tool("^1.7").met_by(&s));
        assert!(!tool("^1.8").met_by(&s));
    }

    #[test]
    fn state_round_trip() {
        let mut s = state();
        s.roles.insert(
            "websocket".into(),
            RoleState {
                planned: "a".into(),
                applied: None,
                drift: vec!["service x".into()],
            },
        );
        let back: NodeState = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert_eq!(s, back);
    }

    #[test]
    fn tool_updates_are_optional_and_preserve_empty_checked_managers() {
        let mut s = state();
        let older = serde_json::to_value(&s).unwrap();
        assert!(older.get("tool_updates").is_none());
        assert!(older.get("tool_updates_checked_at").is_none());
        assert_eq!(serde_json::from_value::<NodeState>(older).unwrap(), s);

        let checked_at = Utc::now();
        s.tool_updates_checked_at = Some(checked_at);
        s.tool_updates.insert("brew".into(), BTreeMap::new());
        s.tool_updates.insert(
            "brew-cask".into(),
            BTreeMap::from([(
                "ghostty".into(),
                ToolUpdateState {
                    available_version: Some("1.4.0".into()),
                    needs_quit: true,
                    ..Default::default()
                },
            )]),
        );
        let back: NodeState = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        assert!(back.tool_updates.contains_key("brew"));
        assert!(back.tool_updates["brew"].is_empty());
    }

    #[test]
    fn conn_server_digest_is_optional_in_node_state() {
        let mut s = state();
        let older = serde_json::to_value(&s).unwrap();
        assert!(older.get("conn_server").is_none());
        assert_eq!(serde_json::from_value::<NodeState>(older).unwrap(), s);

        let id = crate::conn_server::ConnServerIdentity {
            commit: "a".repeat(40),
            sha256: "b".repeat(64),
            bytes: 1024,
        };
        s.conn_server = Some(id.digest());
        let report = serde_json::to_value(&s).unwrap();
        assert_eq!(report["conn_server"], id.digest());
        assert!(report.get("conn_server_observation").is_none());
        assert_eq!(serde_json::from_value::<NodeState>(report).unwrap(), s);

        // An older Orbit Agent's report: no `conn_server_observation`, `known_roles` or `capabilities`.
        let older: NodeState = serde_json::from_value(serde_json::json!({
            "node": "n1",
            "observed_at": "2026-01-01T00:00:00Z",
            "roles": {},
            "tools": {},
            "settings": "s",
            "conn_server": id.digest(),
        }))
        .unwrap();
        assert_eq!(older.conn_server.as_deref(), Some(id.digest().as_str()));
        assert_eq!(older.conn_server_observation, None);
    }

    /// The Conn Server has one name in a report. A member under any other name is unknown and sets nothing.
    #[test]
    fn a_report_names_the_conn_server_once() {
        let mut s = state();
        s.conn_server = Some("d".repeat(64));
        s.conn_server_observation =
            Some(serde_json::from_value(serde_json::json!({"install": "current"})).unwrap());
        let mut report = serde_json::to_value(&s).unwrap();
        let members = report.as_object_mut().unwrap();
        let named: Vec<&String> = members
            .iter()
            .filter(|(_, value)| {
                **value == serde_json::json!("d".repeat(64)) || value["install"] == "current"
            })
            .map(|(name, _)| name)
            .collect();
        assert_eq!(named, ["conn_server", "conn_server_observation"]);

        for (name, retired) in [
            ("conn_server", "station"),
            ("conn_server_observation", "station_observation"),
        ] {
            let value = members.remove(name).unwrap();
            members.insert(retired.into(), value);
        }
        let read: NodeState = serde_json::from_value(report).unwrap();
        assert_eq!(
            (read.conn_server, read.conn_server_observation),
            (None, None)
        );
    }

    #[test]
    fn conn_server_observation_round_trips_and_tolerates_newer_states() {
        use crate::conn_server::{
            ConnServerInstall, ConnServerObservation, InstanceConnServer, InstanceConnServerState,
        };

        let mut s = state();
        s.conn_server_observation = Some(ConnServerObservation {
            host: None,
            problem: Some(crate::conn_server::HostConnServerProblem::PermissionDenied),
            provider_cli_pending: false,
            install: ConnServerInstall::Mismatched,
            active: Some("0.7.7".into()),
            instances: BTreeMap::from([
                (
                    7,
                    InstanceConnServer {
                        state: InstanceConnServerState::DeferredBusy,
                        target: Some("0.7.7".into()),
                    },
                ),
                (
                    8,
                    InstanceConnServer {
                        state: InstanceConnServerState::Failed,
                        target: None,
                    },
                ),
            ]),
        });
        let mut report = serde_json::to_value(&s).unwrap();
        assert_eq!(report["conn_server_observation"]["install"], "mismatched");
        assert_eq!(
            report["conn_server_observation"]["problem"],
            "permission_denied"
        );
        assert_eq!(
            report["conn_server_observation"]["instances"]["7"],
            serde_json::json!({"state": "deferred_busy", "target": "0.7.7"})
        );
        assert_eq!(
            serde_json::from_value::<NodeState>(report.clone()).unwrap(),
            s
        );

        // States a newer Orbit Agent adds decode as unknown instead of failing the whole report.
        report["conn_server_observation"]["install"] = "quarantined".into();
        report["conn_server_observation"]["instances"]["7"]["state"] = "draining".into();
        let back = serde_json::from_value::<NodeState>(report).unwrap();
        let observation = back.conn_server_observation.unwrap();
        assert_eq!(observation.install, ConnServerInstall::Unknown);
        assert_eq!(
            observation.instances[&7].state,
            InstanceConnServerState::Unknown
        );
    }

    fn network_health() -> (WireGuardObservation, BrokerObservation) {
        (
            WireGuardObservation {
                interface: Some("orbit".into()),
                interface_state: Some(WireGuardInterfaceState::Up),
                peers: Some(vec![
                    WireGuardPeerObservation {
                        public_key: "EEEE".into(),
                        last_handshake_at: Some("2026-12-18T00:00:00Z".into()),
                        rx_bytes: Some(10),
                        tx_bytes: Some(20),
                        path: Some(WireGuardPeerPath::Lan),
                    },
                    WireGuardPeerObservation {
                        public_key: "FFFF".into(),
                        last_handshake_at: None,
                        rx_bytes: Some(0),
                        tx_bytes: Some(0),
                        path: None,
                    },
                ]),
                observed_at: Some("2026-12-18T00:00:01Z".into()),
            },
            BrokerObservation {
                state: Some(BrokerConnectionState::Connected),
                target: Some("nats://10.6.0.1:4222".into()),
                observed_at: Some("2026-12-18T00:00:01Z".into()),
            },
        )
    }

    #[test]
    fn network_health_is_absent_in_reports_from_older_agents() {
        let s = state();
        let older = serde_json::to_value(&s).unwrap();
        assert!(older.get("wireguard").is_none());
        assert!(older.get("broker").is_none());
        assert!(older.get("dns_resolution").is_none());
        let decoded = serde_json::from_value::<NodeState>(older).unwrap();
        assert_eq!(decoded.wireguard, None);
        assert_eq!(decoded.broker, None);
        assert_eq!(decoded.dns_resolution, None);
        assert_eq!(decoded, s);
    }

    #[test]
    fn network_health_round_trips_and_older_hubs_ignore_it() {
        let mut s = state();
        let (wireguard, broker) = network_health();
        s.wireguard = Some(wireguard);
        s.broker = Some(broker);
        let report = serde_json::to_value(&s).unwrap();
        assert_eq!(report["wireguard"]["peers"][0]["rx_bytes"], 10);
        assert_eq!(report["wireguard"]["peers"][0]["path"], "lan");
        assert!(report["wireguard"]["peers"][1].get("path").is_none());
        assert_eq!(report["broker"]["state"], "connected");
        assert_eq!(
            serde_json::from_value::<NodeState>(report.clone()).unwrap(),
            s
        );

        // A Hub built before these fields decodes the same bytes into its own NodeState, which has no such
        // fields; serde drops unknown keys, so the report still decodes and the older fields are intact.
        #[derive(Deserialize)]
        struct OlderHubState {
            node: String,
            observed_at: DateTime<Utc>,
            roles: BTreeMap<String, RoleState>,
            tools: BTreeMap<String, BTreeMap<String, String>>,
            settings: String,
            #[serde(default)]
            wireguard_peer: Option<WireGuardPeerState>,
        }
        let older: OlderHubState = serde_json::from_value(report).unwrap();
        assert_eq!(older.node, s.node);
        assert_eq!(older.observed_at, s.observed_at);
        assert_eq!(older.roles, s.roles);
        assert_eq!(older.tools, s.tools);
        assert_eq!(older.settings, s.settings);
        assert_eq!(older.wireguard_peer, None);
    }

    #[test]
    fn partial_network_health_decodes_unknowns_as_null() {
        let mut report = serde_json::to_value(state()).unwrap();
        report["wireguard"] = serde_json::json!({"interface": "orbit"});
        report["broker"] = serde_json::json!({});
        let decoded = serde_json::from_value::<NodeState>(report).unwrap();
        let wireguard = decoded.wireguard.unwrap();
        assert_eq!(wireguard.interface.as_deref(), Some("orbit"));
        assert_eq!(wireguard.interface_state, None);
        assert_eq!(wireguard.peers, None);
        assert_eq!(decoded.broker.unwrap(), BrokerObservation::default());
    }

    #[test]
    fn dns_resolution_round_trips_and_partial_probes_decode_as_unknown() {
        let mut s = state();
        s.dns_resolution = Some(DnsResolutionObservation {
            private: Some(DnsProbeObservation {
                source: Some(DnsResolverSource::PeerLink),
                resolver: Some("10.6.0.1:53".into()),
                name: Some("hub.orbit".into()),
                outcome: Some(DnsProbeOutcome::Resolved),
                addresses: Some(vec!["10.6.0.2".into()]),
                observed_at: Some("2026-12-18T00:00:01Z".into()),
            }),
            public: Some(DnsProbeObservation {
                source: Some(DnsResolverSource::HostResolver),
                resolver: Some("127.0.0.53:53".into()),
                name: Some("example.com".into()),
                outcome: Some(DnsProbeOutcome::NxDomain),
                addresses: None,
                observed_at: Some("2026-12-18T00:00:01Z".into()),
            }),
        });
        let report = serde_json::to_value(&s).unwrap();
        assert_eq!(report["dns_resolution"]["private"]["source"], "peer_link");
        assert_eq!(
            report["dns_resolution"]["private"]["addresses"][0],
            "10.6.0.2"
        );
        assert_eq!(report["dns_resolution"]["public"]["outcome"], "nx_domain");
        assert_eq!(serde_json::from_value::<NodeState>(report).unwrap(), s);

        let mut report = serde_json::to_value(state()).unwrap();
        report["dns_resolution"] = serde_json::json!({"public": {"name": "example.com"}});
        let decoded = serde_json::from_value::<NodeState>(report)
            .unwrap()
            .dns_resolution
            .unwrap();
        assert_eq!(decoded.private, None);
        let public = decoded.public.unwrap();
        assert_eq!(
            (public.source, public.outcome, public.addresses),
            (None, None, None)
        );
    }

    #[test]
    fn agent_boot_id_and_seq_default_on_old_json_and_round_trip() {
        let legacy: NodeState = serde_json::from_value(serde_json::json!({
            "node": "n1",
            "observed_at": "2026-12-20T00:00:00Z",
            "roles": {},
            "tools": {},
            "settings": "s",
        }))
        .unwrap();
        assert_eq!(legacy.agent, None);
        assert_eq!(legacy.boot_id, None);
        assert_eq!(legacy.seq, 0);

        let older = serde_json::to_value(state()).unwrap();
        assert!(older.get("agent").is_none());
        assert!(older.get("boot_id").is_none());
        assert!(older.get("seq").is_none());

        let mut s = state();
        let boot_id = Uuid::new_v4();
        let started_at = Utc::now();
        s.agent = Some(AgentState {
            version: "0.1.0".into(),
            started_at,
            runtime_version: Some("v42".into()),
            sha256: Some("a".repeat(64)),
            install: Some(crate::InstallRecord {
                id: Uuid::new_v4(),
                version: "v42".into(),
                previous: "v41".into(),
                outcome: crate::InstallOutcome::Installed,
                error: None,
                error_code: None,
                busy_reason: None,
                at: started_at,
            }),
            seal_key: "base64-seal-key".into(),
            ai_router_direct_ready: true,
            hub_public_key: Some("A".repeat(43)),
            hub_url: Some("https://hub.example.com:8443".into()),
        });
        s.boot_id = Some(boot_id);
        s.seq = 7;

        let report = serde_json::to_value(&s).unwrap();
        assert_eq!(report["boot_id"], boot_id.to_string());
        assert_eq!(report["seq"], 7);
        assert_eq!(report["agent"]["version"], "0.1.0");
        assert_eq!(report["agent"]["runtime_version"], "v42");
        assert_eq!(report["agent"]["seal_key"], "base64-seal-key");
        assert_eq!(report["agent"]["hub_public_key"], "A".repeat(43));
        assert_eq!(report["agent"]["hub_url"], "https://hub.example.com:8443");
        let mut older = report.clone();
        let facts = older["agent"].as_object_mut().unwrap();
        facts.remove("hub_public_key");
        facts.remove("hub_url");
        let older: NodeState = serde_json::from_value(older).unwrap();
        let facts = older.agent.unwrap();
        assert_eq!((&facts.hub_public_key, &facts.hub_url), (&None, &None));
        let again = serde_json::to_value(facts).unwrap();
        assert!(again.get("hub_url").is_none(), "{again}");
        assert_eq!(serde_json::from_value::<NodeState>(report).unwrap(), s);
    }

    #[test]
    fn lan_addresses_are_optional_and_round_trip() {
        let older = serde_json::to_value(state()).unwrap();
        assert!(older.get("lan_addresses").is_none());
        let decoded: NodeState = serde_json::from_value(older).unwrap();
        assert!(decoded.lan_addresses.is_empty());

        let mut s = state();
        s.lan_addresses = vec!["192.168.6.50".parse().unwrap(), "10.0.0.5".parse().unwrap()];
        let report = serde_json::to_value(&s).unwrap();
        assert_eq!(
            report["lan_addresses"],
            serde_json::json!(["192.168.6.50", "10.0.0.5"])
        );
        assert_eq!(serde_json::from_value::<NodeState>(report).unwrap(), s);
    }

    #[test]
    fn apple_signing_and_app_install_targets_are_optional_and_round_trip() {
        let older = serde_json::to_value(state()).unwrap();
        assert!(older.get("apple_signing_targets").is_none());
        assert!(older.get("app_install_targets").is_none());
        let decoded: NodeState = serde_json::from_value(older.clone()).unwrap();
        assert!(decoded.apple_signing_targets.is_empty());
        assert!(decoded.app_install_targets.is_empty());
        let known_old: KnownRoles = serde_json::from_value(older).unwrap();
        assert!(known_old.apple_signing_targets.is_empty());
        assert!(known_old.app_install_targets.is_empty());

        let mut s = state();
        s.apple_signing_targets = vec!["acme-app".into(), "acme-cli".into()];
        s.app_install_targets = vec!["acme-app".into()];
        let report = serde_json::to_value(&s).unwrap();
        assert_eq!(
            report["apple_signing_targets"],
            serde_json::json!(["acme-app", "acme-cli"])
        );
        assert_eq!(
            report["app_install_targets"],
            serde_json::json!(["acme-app"])
        );
        assert_eq!(
            serde_json::from_value::<NodeState>(report.clone()).unwrap(),
            s
        );
        let known: KnownRoles = serde_json::from_value(report).unwrap();
        assert_eq!(known.apple_signing_targets, vec!["acme-app", "acme-cli"]);
        assert_eq!(known.app_install_targets, vec!["acme-app"]);
    }

    #[test]
    fn ios_delivery_targets_are_optional_and_round_trip() {
        let older = serde_json::to_value(state()).unwrap();
        assert!(older.get("ios_delivery_targets").is_none());
        let decoded: NodeState = serde_json::from_value(older.clone()).unwrap();
        assert!(decoded.ios_delivery_targets.is_empty());
        let known_old: KnownRoles = serde_json::from_value(older).unwrap();
        assert!(known_old.ios_delivery_targets.is_empty());

        let mut s = state();
        s.ios_delivery_targets.insert(
            "acme-ios".into(),
            vec!["primary-phone".into(), "qa-phone".into()],
        );
        let report = serde_json::to_value(&s).unwrap();
        assert_eq!(
            report["ios_delivery_targets"],
            serde_json::json!({
                "acme-ios": ["primary-phone", "qa-phone"]
            })
        );
        assert_eq!(
            serde_json::from_value::<NodeState>(report.clone()).unwrap(),
            s
        );
        let known: KnownRoles = serde_json::from_value(report).unwrap();
        assert_eq!(
            known.ios_delivery_targets,
            BTreeMap::from([(
                "acme-ios".into(),
                vec!["primary-phone".into(), "qa-phone".into()],
            )])
        );
    }
}
