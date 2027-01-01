//! Node convergence: the node states agents report, the node locks converges and role changes
//! hold, and the rule that compares a node's reported state with its desired state.
//!
//! The Hub sends a node work only for items whose reported state does not match: a role the
//! node does not report in sync, a Tool not installed at its desired version. A node whose items
//! all match gets no request. The Operation job that sends the work is in
//! [`crate::operations::converge`].
//!
//! The same comparison is the node's drift record: [`items`] compares the newest report with
//! what the node should have now, item by item, and [`health`] sums it up in one word. Node reads
//! show both, so drift is visible whenever a report arrives, not only during a converge. See
//! `dev/converge-contract.md`.

use std::collections::{BTreeSet, HashMap};
use std::net::Ipv4Addr;
use std::ops::Deref;
use std::sync::{Arc, RwLock};

use chrono::{DateTime, TimeDelta, Utc};
use orbit_proto::firewall::switch::Phase;
use orbit_proto::firewall::{
    Applied, BootUnitState, FirewallState, PolicyMode, TransportPorts, Unconfirmed,
};
use orbit_proto::{
    InstallOutcome, ROLES,
    host_link::DevicesOrder,
    remote_control::{REMOTE_CONTROL_TERMINAL_PORT, RemoteControlTerminalOrder},
    state::{
        AgentState, BrokerConnectionState, BrokerHealth, DesiredTool, DnsObservation,
        DnsProbeHealth, DnsProbeObservation, DnsProbeOutcome, DnsResolutionHealth,
        DnsResolutionObservation, HealthReason, HealthStatus, KernelObservation, KnownRoles,
        NodeDevices, NodeRemoteControlTerminalStatus, NodeState, PrivateRouteHealth,
        TimeObservation, WireGuardHealth, WireGuardInterfaceState, WireGuardObservation,
        WireGuardPeerHealth,
    },
    tool_pins::{DEVICE_TOOLS, DeviceTool},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{db, presence::Liveness};

/// A node's state, when the bucket stored it, and its content digest.
#[derive(Clone, Debug)]
struct Received {
    state: Arc<NodeState>,
    at: DateTime<Utc>,
    digest: [u8; 32],
    // Only the pruner reads this. Never fill gaps in the agent's actual observation.
    retained_host: Option<String>,
}

impl Received {
    fn new(state: NodeState, at: DateTime<Utc>, digest: [u8; 32], previous: Option<&Self>) -> Self {
        let retained_host = match &state.conn_server_observation {
            Some(conn_server) if conn_server.host.is_none() => None,
            observation => observation
                .as_ref()
                .and_then(|conn_server| conn_server.host.as_ref())
                .filter(|host| {
                    host.outcome != orbit_proto::conn_server::HostConnServerOutcome::Unknown
                })
                .and_then(|host| host.active.clone())
                .or_else(|| previous?.retained_host.clone()),
        };
        Self {
            digest,
            state: Arc::new(state),
            at,
            retained_host,
        }
    }
}

/// A node report with the Hub transport configuration used when comparing it for drift.
#[derive(Debug)]
pub struct Observation {
    state: Arc<NodeState>,
    transport_ports: Option<TransportPorts>,
    /// Whether the node's agent takes firewall snapshots, so that it should report the wanted one.
    takes_snapshots: bool,
}

impl Deref for Observation {
    type Target = NodeState;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

/// The newest state each node put into the node state bucket, fed by [`crate::presence`].
#[derive(Clone, Debug, Default)]
pub struct NodeStates {
    reports: Arc<RwLock<HashMap<String, Received>>>,
    /// The last report from the node state bucket alone: a converge receipt never replaces it.
    reported: Arc<RwLock<HashMap<String, Received>>>,
    /// The roles each node's agent said it accepts in its last report ([`KnownRoles`]).
    known_roles: Arc<RwLock<HashMap<String, KnownRoles>>>,
    /// Ordering cursor `(boot_id, seq)` from the newest accepted `NodeState` KV put per node.
    order: Arc<RwLock<HashMap<String, (Uuid, u64)>>>,
    transport_ports: Option<TransportPorts>,
}

/// How far a Node's clock can be ahead of the Hub's while both are synchronized.
const CLOCK_SKEW: TimeDelta = TimeDelta::seconds(30);

impl NodeStates {
    /// Creates a report store that compares nodes with the Hub's configured transport ports.
    pub fn with_transport_ports(transport_ports: TransportPorts) -> Self {
        Self {
            transport_ports: Some(transport_ports),
            ..Self::default()
        }
    }

    /// Stores every report, returning whether its content digest changed from the previous state.
    /// Sampling times, traffic counters, `boot_id`, and `seq` alone are no change, so unchanged
    /// keepalive puts return `false` and emit nothing.
    ///
    /// The previous state can be a converge receipt that already held the same content. Reads show a Mac's Screen and
    /// device platform status, and a node's Terminal, from its last report alone ([`Self::reported`]), so a status new to
    /// those reports is a change too: no event went out for the receipt.
    ///
    /// A report that a newer converge receipt holds back is kept as the last report only, so nothing else in it is a
    /// change.
    pub fn record(&self, state: NodeState, received_at: DateTime<Utc>) -> bool {
        let digest = content_digest(&state);
        let mut reports = self
            .reports
            .write()
            .expect("node state write lock is not poisoned");
        let previous = reports.get(&state.node);
        let received = Received::new(state, received_at, digest, previous);
        let mut reported = self
            .reported
            .write()
            .expect("node state write lock is not poisoned");
        let shown = |state: &NodeState| {
            (
                state.remote_control,
                state.devices,
                state.remote_control_terminal,
                state.remote_control_terminal_digest.clone(),
            )
        };
        // A report has the time its reading began, so one that began before a converge can arrive after the receipt
        // of it. A time further ahead of the Hub's than synchronized clocks differ came
        // from a wrong clock and holds nothing back.
        let late = previous.is_some_and(|held| {
            received.state.observed_at < held.state.observed_at
                && held.state.observed_at <= received_at + CLOCK_SKEW
        });
        let changed = (!late && previous.is_none_or(|old| old.digest != received.digest))
            || reported
                .get(&received.state.node)
                .is_none_or(|old| shown(&old.state) != shown(&received.state));
        reported.insert(received.state.node.clone(), received.clone());
        drop(reported);
        if !late {
            reports.insert(received.state.node.clone(), received);
        }
        changed
    }

    /// Checks and records `(boot_id, seq)` ordering for a `NodeState` KV put.
    ///
    /// A put without `boot_id` (an older agent) always applies and leaves stored ordering intact.
    /// A different `boot_id` always wins. For the same `boot_id`, only a strictly greater `seq`
    /// applies.
    #[must_use]
    pub fn accept_order(&self, node: &str, boot_id: Option<Uuid>, seq: u64) -> bool {
        let Some(boot_id) = boot_id else {
            return true;
        };
        let mut order = self
            .order
            .write()
            .expect("node state order write lock is not poisoned");
        if let Some(&(prev_boot, prev_seq)) = order.get(node)
            && prev_boot == boot_id
            && seq <= prev_seq
        {
            return false;
        }
        order.insert(node.to_owned(), (boot_id, seq));
        true
    }

    /// Projects a converge receipt or doctor report without letting a replayed older receipt
    /// overwrite a newer report, and without overwriting agent facts or `(boot_id, seq)` ordering.
    pub fn record_receipt(&self, mut state: NodeState, now: DateTime<Utc>) {
        let seen_at = state.observed_at.min(now);
        let mut reports = self
            .reports
            .write()
            .expect("node state write lock is not poisoned");
        if reports
            .get(&state.node)
            .is_none_or(|current| state.observed_at > current.state.observed_at)
        {
            if let Some(current) = reports.get(&state.node) {
                let current = &current.state;
                if state.agent.is_none() {
                    state.agent = current.agent.clone();
                }
                if state.boot_id.is_none() {
                    state.boot_id = current.boot_id;
                    state.seq = current.seq;
                }
            }
            let previous = reports.get(&state.node);
            let digest = content_digest(&state);
            let received = Received::new(state, seen_at, digest, previous);
            reports.insert(received.state.node.clone(), received);
        }
    }

    /// Keeps the roles `node`'s agent said it accepts in its last report, read beside its [`NodeState`].
    pub fn record_known_roles(&self, node: &str, known: KnownRoles) {
        self.known_roles
            .write()
            .expect("node state write lock is not poisoned")
            .insert(node.to_owned(), known);
    }

    /// The roles `node`'s agent last said it accepts; none when it never said.
    pub fn known_roles(&self, node: &str) -> KnownRoles {
        self.known_roles
            .read()
            .expect("node state read lock is not poisoned")
            .get(node)
            .cloned()
            .unwrap_or_default()
    }

    /// Whether `node`'s agent reported, and its last report did not advertise `capability`. False for a node that has not
    /// reported since the Hub started: nobody knows what that one can do.
    #[must_use]
    pub fn reported_without(&self, node: &str, capability: &str) -> bool {
        self.known_roles
            .read()
            .expect("node state read lock is not poisoned")
            .get(node)
            .is_some_and(|known| !known.supports(capability))
    }

    /// Returns all nodes whose latest state report advertised `capability`, sorted by node name.
    #[must_use]
    pub fn nodes_supporting(&self, capability: &str) -> Vec<String> {
        let mut nodes: Vec<String> = self
            .known_roles
            .read()
            .expect("node state read lock is not poisoned")
            .iter()
            .filter(|(_, known)| known.supports(capability))
            .map(|(node, _)| node.clone())
            .collect();
        nodes.sort();
        nodes
    }

    /// Keeps under `new` what the node called `old` said, as the node has that name now.
    pub(crate) fn rename(&self, old: &str, new: &str) {
        fn move_key<T>(map: &RwLock<HashMap<String, T>>, old: &str, new: &str) {
            let mut map = map.write().expect("node state write lock is not poisoned");
            map.remove(new);
            if let Some(value) = map.remove(old) {
                map.insert(new.to_owned(), value);
            }
        }
        move_key(&self.known_roles, old, new);
        move_key(&self.order, old, new);
        for map in [&self.reports, &self.reported] {
            move_key(map, old, new);
            let mut map = map.write().expect("node state write lock is not poisoned");
            if let Some(received) = map.get_mut(new) {
                new.clone_into(&mut Arc::make_mut(&mut received.state).node);
            }
        }
    }

    pub fn forget(&self, node: &str) {
        self.known_roles
            .write()
            .expect("node state write lock is not poisoned")
            .remove(node);
        self.order
            .write()
            .expect("node state order write lock is not poisoned")
            .remove(node);
        self.reports
            .write()
            .expect("node state write lock is not poisoned")
            .remove(node);
        self.reported
            .write()
            .expect("node state write lock is not poisoned")
            .remove(node);
    }

    /// The node's last report from the node state bucket, whatever converge receipts arrived since.
    pub fn reported(&self, node: &str) -> Option<NodeState> {
        self.reported
            .read()
            .expect("node state read lock is not poisoned")
            .get(node)
            .map(|report| report.state.as_ref().clone())
    }

    /// Whether `node`'s latest state bucket report lists `lan_ip` among its current LAN IPv4 addresses.
    ///
    /// Reads the latest KV bucket report regardless of age (converge receipts never overwrite it),
    /// matching event-driven node state reporting.
    #[must_use]
    pub fn has_lan_address(&self, node: &str, lan_ip: Ipv4Addr) -> bool {
        self.reported
            .read()
            .expect("node state read lock is not poisoned")
            .get(node)
            .is_some_and(|report| report.state.lan_addresses.contains(&lan_ip))
    }

    /// The node's latest state (from the node state bucket or a newer converge/doctor receipt).
    pub fn latest(&self, node: &str) -> Option<NodeState> {
        self.reports
            .read()
            .expect("node state read lock is not poisoned")
            .get(node)
            .map(|report| report.state.as_ref().clone())
    }

    /// Whether `node` last failed to activate its approved provider CLIs, so it takes no new agent work.
    #[must_use]
    pub fn provider_clis_failed(&self, node: &str) -> bool {
        self.latest(node)
            .and_then(|state| state.provider_clis)
            .is_some_and(|report| report.failed.is_some())
    }

    /// The node's newest state and when it arrived, however old.
    pub fn newest(&self, node: &str) -> Option<(Observation, DateTime<Utc>)> {
        let Received { state, at, .. } = self
            .reports
            .read()
            .expect("node state read lock is not poisoned")
            .get(node)
            .cloned()?;
        Some((
            Observation {
                state,
                transport_ports: self.transport_ports,
                takes_snapshots: self
                    .known_roles(node)
                    .supports(orbit_proto::FIREWALL_SNAPSHOT_CAPABILITY),
            },
            at,
        ))
    }

    /// Distinct [`orbit_proto::conn_server::ConnServerIdentity::digest`] values currently reported by
    /// known nodes (including both bucket reports and converge receipts), used by S3 retention
    /// pruning so no active Linux Conn Server revision is deleted while any host still reports it.
    #[must_use]
    pub fn reported_conn_server_digests(&self) -> BTreeSet<String> {
        let mut digests = BTreeSet::new();
        self.for_each_known(|state| {
            if let Some(digest) = state.conn_server.as_ref() {
                digests.insert(digest.clone());
            }
        });
        digests
    }

    /// Distinct host Conn Server release IDs known nodes report actually running
    /// ([`orbit_proto::conn_server::ConnServerObservation::active`]) or last reconciled an Instance's
    /// Conn Server against ([`orbit_proto::conn_server::InstanceConnServer::target`]). A pinned release's
    /// ID is its archive SHA-256, so retention pruning can keep a release a host still runs while
    /// its verified digest ([`Self::reported_conn_server_digests`]) already names another.
    #[must_use]
    pub fn reported_conn_server_releases(&self) -> BTreeSet<String> {
        self.conn_server_retention().0
    }

    /// Collect protection and gaps from the same host snapshot. After a Hub
    /// restart the KV seed may contain only an unreadable observation.
    pub(crate) fn conn_server_retention(&self) -> (BTreeSet<String>, bool) {
        use orbit_proto::conn_server::HostConnServerOutcome;
        let mut releases = BTreeSet::new();
        let mut unresolved = false;
        // A newer receipt can confirm replacement before the next bucket report.
        for report in self
            .reports
            .read()
            .expect("node state read lock is not poisoned")
            .values()
        {
            releases.extend(report.retained_host.iter().cloned());
            if let Some(host) = report
                .state
                .conn_server_observation
                .as_ref()
                .and_then(|s| s.host.as_ref())
            {
                releases.extend(host.active.iter().cloned());
                unresolved |= host.outcome != HostConnServerOutcome::Inactive
                    && host.active.is_none()
                    && report.retained_host.is_none();
            }
        }
        self.for_each_known(|state| {
            let Some(observation) = state.conn_server_observation.as_ref() else {
                return;
            };
            releases.extend(observation.active.iter().cloned());
            releases.extend(
                observation
                    .instances
                    .values()
                    .filter_map(|i| i.target.clone()),
            );
        });
        (releases, unresolved)
    }

    /// Calls `f` with every bucket report and converge receipt held for any node, however old.
    fn for_each_known(&self, mut f: impl FnMut(&NodeState)) {
        for map in [&self.reports, &self.reported] {
            for report in map
                .read()
                .expect("node state read lock is not poisoned")
                .values()
            {
                f(&report.state);
            }
        }
    }
}

/// Whether `report` shows `node`'s current role settings applied: its settings digest is the node's and its `app-dev`
/// role applied its plan.
pub fn settings_applied(report: &NodeState, node: &db::Node) -> bool {
    report.role_settings.as_deref() == Some(node.settings.digest().as_str())
        && report
            .roles
            .get("app-dev")
            .is_some_and(|r| r.applied.as_deref() == Some(r.planned.as_str()))
}

/// Canonical content digest of a [`NodeState`], excluding sampling timestamps, traffic counters,
/// `boot_id`, and `seq`. Used by [`NodeStates::record`] so every applied state change emits
/// `node.updated` while unchanged keepalive puts emit nothing.
fn content_digest(state: &NodeState) -> [u8; 32] {
    #[derive(Serialize)]
    struct DigestInput<'a> {
        apt_auto_upgrades_disabled: Option<bool>,
        fleet_root_ca_sha256: Option<&'a str>,
        reboot_required: bool,
        kernel: Option<serde_json::Value>,
        time: Option<serde_json::Value>,
        dns: Option<serde_json::Value>,
        roles: &'a std::collections::BTreeMap<String, orbit_proto::state::RoleState>,
        tools: &'a std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
        tool_names:
            &'a std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
        tool_updates: &'a std::collections::BTreeMap<
            String,
            std::collections::BTreeMap<String, orbit_proto::state::ToolUpdateState>,
        >,
        settings: &'a str,
        reserved: &'a std::collections::BTreeMap<String, String>,
        apt_repositories:
            &'a std::collections::BTreeMap<String, orbit_proto::state::AptRepositoryState>,
        role_settings: Option<&'a str>,
        pki: Option<&'a str>,
        runtimes: Option<&'a str>,
        development_mail: Option<&'a str>,
        conn_server: Option<&'a str>,
        conn_server_observation: Option<&'a orbit_proto::conn_server::ConnServerObservation>,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_clis: Option<&'a orbit_proto::provider_cli::Report>,
        bridge_address: Option<&'a str>,
        firewall: Option<FirewallState>,
        wireguard_peer: Option<&'a orbit_proto::state::WireGuardPeerState>,
        lan_addresses: &'a [Ipv4Addr],
        wireguard: Option<(Option<serde_json::Value>, Option<Vec<HealthStatus>>)>,
        broker: Option<serde_json::Value>,
        dns_resolution: Option<serde_json::Value>,
        instance_power: &'a std::collections::BTreeMap<u64, orbit_proto::PowerState>,
        #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        vm_observations: &'a std::collections::BTreeMap<u64, orbit_proto::vm_link::VmObservation>,
        remote_control: &'a Option<orbit_proto::state::NodeRemoteControlStatus>,
        #[serde(skip_serializing_if = "Option::is_none")]
        devices: Option<NodeDevices>,
        #[serde(skip_serializing_if = "Option::is_none")]
        device_settings: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        remote_control_terminal: Option<orbit_proto::state::NodeRemoteControlTerminalStatus>,
        #[serde(skip_serializing_if = "Option::is_none")]
        remote_control_terminal_digest: Option<&'a str>,
        vm_templates: &'a [String],
        #[serde(skip_serializing_if = "<[String]>::is_empty")]
        running_vm_templates: &'a [String],
        vm_template_clis: Option<&'a std::collections::BTreeMap<String, String>>,
        agent: Option<&'a AgentState>,
    }

    let NodeState {
        apt_auto_upgrades_disabled,
        fleet_root_ca_sha256,
        reboot_required,
        kernel,
        time,
        dns,
        node: _,
        observed_at: _,
        roles,
        tools,
        tool_names,
        tool_updates,
        tool_updates_checked_at: _,
        // The Tools it says something of are in `tools`. No view of the node shows the rest.
        packages: _,
        settings,
        reserved,
        apt_repositories,
        role_settings,
        pki,
        runtimes,
        development_mail,
        conn_server,
        conn_server_observation,
        provider_clis,
        bridge_address,
        firewall,
        wireguard_peer,
        lan_addresses,
        wireguard,
        broker,
        dns_resolution,
        instance_power,
        remote_control,
        vm_observations,
        devices,
        device_settings,
        remote_control_terminal,
        remote_control_terminal_digest,
        vm_templates,
        running_vm_templates,
        vm_template_clis,
        // An observation of its own. No view of the node shows it.
        database_sizes: _,
        agent,
        boot_id: _,
        seq: _,
        extra_capabilities: _,
        apple_signing_team_id: _,
        apple_signing_targets: _,
        app_install_targets: _,
        ios_delivery_targets: _,
    } = state;

    let input = DigestInput {
        apt_auto_upgrades_disabled: *apt_auto_upgrades_disabled,
        fleet_root_ca_sha256: fleet_root_ca_sha256.as_deref(),
        reboot_required: *reboot_required,
        kernel: kernel
            .as_ref()
            .and_then(|k| serde_json::to_value(k.facts()).ok()),
        time: time
            .as_ref()
            .and_then(|t| serde_json::to_value(t.facts()).ok()),
        dns: dns
            .as_ref()
            .and_then(|d| serde_json::to_value(d.facts()).ok()),
        roles,
        tools,
        tool_names,
        tool_updates,
        settings,
        reserved,
        apt_repositories,
        role_settings: role_settings.as_deref(),
        pki: pki.as_deref(),
        runtimes: runtimes.as_deref(),
        development_mail: development_mail.as_deref(),
        conn_server: conn_server.as_deref(),
        conn_server_observation: conn_server_observation.as_ref(),
        provider_clis: provider_clis.as_ref(),
        bridge_address: bridge_address.as_deref(),
        firewall: firewall.clone(),
        wireguard_peer: wireguard_peer.as_ref(),
        lan_addresses,
        wireguard: wireguard.as_ref().map(wireguard_facts),
        broker: broker
            .as_ref()
            .and_then(|b| serde_json::to_value(b.facts()).ok()),
        dns_resolution: dns_resolution
            .as_ref()
            .and_then(|d| serde_json::to_value(d.facts()).ok()),
        instance_power,
        remote_control,
        devices: *devices,
        device_settings: device_settings.as_deref(),
        remote_control_terminal: *remote_control_terminal,
        remote_control_terminal_digest: remote_control_terminal_digest.as_deref(),
        vm_observations,
        vm_templates,
        running_vm_templates,
        vm_template_clis: vm_template_clis.as_ref(),
        agent: agent.as_ref(),
    };
    let bytes = serde_json::to_vec(&input).expect("NodeState digest input serializes");
    Sha256::digest(bytes).into()
}

/// Which device platforms `node` offers now: its last report while it is online, every platform offline without
/// presence, and none for a node that is no Mac or has Simulators off.
pub fn device_platforms(
    node: &db::Node,
    liveness: Liveness,
    reported: Option<&NodeState>,
) -> Option<NodeDevices> {
    if node.platform != "macos" || !node.settings.offers_devices() {
        return None;
    }
    if !liveness.is_online() {
        return Some(NodeDevices::OFFLINE);
    }
    reported.and_then(|report| report.devices)
}

/// Whether the Mac `node` must still apply its Screen setting: it was ever set, and the Mac reports other role settings.
/// The device switches are in no role settings digest, so they never ask for this: each such order sets Screen up again
/// and ends its viewer.
pub fn mac_screen_pending(node: &db::Node, report: Option<&NodeState>) -> bool {
    node.settings.remote_control.is_some()
        && report.and_then(|report| report.role_settings.as_deref())
            != Some(node.settings.digest().as_str())
}

/// Whether a Mac must still apply its device order `wanted` ([`crate::nats_auth::Keys::devices_order`]): it does not
/// report exactly that order, and its agent said it carries out `devices.converge`.
pub fn mac_devices_pending(
    wanted: Option<&DevicesOrder>,
    report: Option<&NodeState>,
    agent: &KnownRoles,
) -> bool {
    wanted.is_some_and(|wanted| {
        agent.supports(orbit_proto::DEVICES_CONVERGE_CAPABILITY)
            && report.and_then(|report| report.device_settings.as_deref())
                != Some(wanted.digest().as_str())
    })
}

/// The Terminal order `node` should hold now: its login user, its WireGuard address and the addresses of the nodes with a
/// direct grant to it. Off is always [`RemoteControlTerminalOrder::disabled`]. So is a node that lacks its login user or
/// IPv4 address, which the settings refuse while the Terminal is on: it serves nobody.
pub async fn terminal_order(node: &db::Node) -> db::Result<RemoteControlTerminalOrder> {
    let account = node.login_user.as_deref().zip(node.wireguard_ipv4());
    let Some((user, address)) = account.filter(|_| node.settings.serves_terminal()) else {
        return Ok(RemoteControlTerminalOrder::disabled());
    };
    let peers = db::access::granted_addresses(node.id).await?;
    Ok(RemoteControlTerminalOrder::enabled(user, address, peers))
}

/// Whether a node must still apply its Terminal order `wanted` ([`terminal_order`]): it does not report exactly that
/// order, and its agent said it carries out `remote_control_terminal.converge`. The status plays no part: a node that
/// holds the order and reports `not_installed` or `failed` would answer the same again.
pub fn terminal_pending(
    wanted: &RemoteControlTerminalOrder,
    report: Option<&NodeState>,
    agent: &KnownRoles,
) -> bool {
    agent.supports(orbit_proto::REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY)
        && report.and_then(|report| report.remote_control_terminal_digest.as_deref())
            != Some(wanted.digest().as_str())
}

/// Where a node with a direct grant connects to the Terminal of a node that should hold `wanted`: only while that node is
/// online and its last report says that it serves exactly this order.
pub fn rex_url(
    wanted: &RemoteControlTerminalOrder,
    liveness: Liveness,
    reported: Option<&NodeState>,
) -> Option<String> {
    let address = wanted.listen_ip?;
    let serves = liveness.is_online()
        && reported.is_some_and(|report| {
            report.remote_control_terminal == Some(NodeRemoteControlTerminalStatus::Ready)
                && report.remote_control_terminal_digest.as_deref() == Some(&wanted.digest())
        });
    serves.then(|| format!("http://{address}:{REMOTE_CONTROL_TERMINAL_PORT}"))
}

/// The installed version of `tool` when it is the wanted one. The report decides when it covers the manager, unless the
/// Tool record changed after it: an install's receipt is newer than the last report.
pub fn device_tool_version(
    tool: &DeviceTool,
    records: &[db::tools::Tool],
    report: Option<&NodeState>,
) -> Option<String> {
    let record = records.iter().find(|t| {
        t.manager == tool.manager && t.package == tool.package && t.status == "installed"
    });
    let reported = report
        .filter(|report| record.is_none_or(|t| t.updated_at <= report.observed_at))
        .and_then(|report| report.tools.get(tool.manager));
    let installed = match reported {
        Some(packages) => packages.get(tool.package).cloned(),
        None => record.and_then(|t| t.installed_version.clone()),
    }?;
    tool.version
        .is_none_or(|wanted| wanted == installed)
        .then_some(installed)
}

/// Whether the Tool record `record` keeps `tool` as this Hub wants it: installed, owned and asked for at exactly its
/// version. An exact version is also pinned, so nightly maintenance never moves the package past it.
pub fn device_tool_recorded(tool: &DeviceTool, record: &db::tools::Tool) -> bool {
    record.owned
        && record.status == "installed"
        && record.desired_version.as_deref() == tool.version
        && (record.pinned || tool.version.is_none())
}

/// Whether an agent that pins the Hub's public key ([`orbit_proto::HUB_KEY_PIN_CAPABILITY`]) reports in `agent` that it has
/// yet to pin `key`, or that it pinned another: that order fails, so the mismatch shows. An agent that cannot pin gets no
/// order for it, and nothing is known of one that is not online.
pub fn hub_key_pending(key: &str, agent: Option<&AgentState>, known: &KnownRoles) -> bool {
    known.supports(orbit_proto::HUB_KEY_PIN_CAPABILITY)
        && agent.is_some_and(|agent| agent.hub_public_key.as_deref() != Some(key))
}

/// Whether an agent that keeps the Hub's HTTP origin ([`orbit_proto::HUB_URL_CAPABILITY`]) reports in `agent` another one
/// than `url`, or none. A Hub without a configured origin asks nobody, and as for the key ([`hub_key_pending`]) neither an
/// agent that cannot keep it nor one that is not online gets an order for it.
pub fn hub_url_pending(url: Option<&str>, agent: Option<&AgentState>, known: &KnownRoles) -> bool {
    known.supports(orbit_proto::HUB_URL_CAPABILITY)
        && url.is_some()
        && agent.is_some_and(|agent| agent.hub_url.as_deref() != url)
}

/// What every node keeps of its Hub, as the orders that configure it carry it ([`crate::bulk::configure_order`]).
#[derive(Debug, Clone, Copy)]
pub struct HubFacts<'a> {
    /// The Hub's public key ([`db::hub_key`]).
    pub key: &'a str,
    /// The Hub's HTTP origin ([`crate::AppState::hub_url`]).
    pub url: Option<&'a str>,
}

impl HubFacts<'_> {
    /// Whether `agent` has yet to report one of them ([`hub_key_pending`], [`hub_url_pending`]).
    #[must_use]
    pub fn pending(self, agent: Option<&AgentState>, known: &KnownRoles) -> bool {
        hub_key_pending(self.key, agent, known) || hub_url_pending(self.url, agent, known)
    }
}

/// Whether the Mac `node` needs a converge: to keep what it lacks of `hub` ([`HubFacts::pending`]), which every Mac does, for
/// its host settings, or for the Tools its devices run on. A Tool that is installed but not recorded as wanted
/// ([`device_tool_recorded`]) needs one too, which adopts it without an install.
pub fn mac_pending(
    node: &db::Node,
    hub: HubFacts<'_>,
    devices: Option<&DevicesOrder>,
    records: &[db::tools::Tool],
    report: Option<&NodeState>,
    agent: Option<&AgentState>,
    known: &KnownRoles,
) -> bool {
    hub.pending(agent, known)
        || mac_screen_pending(node, report)
        || mac_devices_pending(devices, report, known)
        || (node.settings.offers_devices()
            && DEVICE_TOOLS.iter().any(|tool| {
                device_tool_version(tool, records, report).is_none()
                    || !records.iter().any(|t| {
                        t.manager == tool.manager
                            && t.package == tool.package
                            && device_tool_recorded(tool, t)
                    })
            }))
}

/// Only a managed Linux node can supply kernel facts for a node view or receipt.
pub fn kernel_observation<'a>(
    node: &db::Node,
    report: &'a NodeState,
) -> Option<&'a KernelObservation> {
    report
        .kernel
        .as_ref()
        .filter(|_| node.agent && node.platform == "linux")
}

/// Only a managed Linux node can supply time synchronization facts for a node view or Doctor read.
pub fn time_observation<'a>(node: &db::Node, report: &'a NodeState) -> Option<&'a TimeObservation> {
    report
        .time
        .as_ref()
        .filter(|_| node.agent && node.platform == "linux")
}

/// Only a managed Linux node can supply public DNS upstream facts for a node view or Doctor read.
pub fn dns_observation<'a>(node: &db::Node, report: &'a NodeState) -> Option<&'a DnsObservation> {
    report
        .dns
        .as_ref()
        .filter(|_| node.agent && node.platform == "linux")
}

/// The WireGuard facts that move `node.updated`: the agent's facts and each peer's handshake reading, so a handshake
/// that expires is a change while one that renews is not.
fn wireguard_facts(
    observation: &WireGuardObservation,
) -> (Option<serde_json::Value>, Option<Vec<HealthStatus>>) {
    let statuses: Option<Vec<HealthStatus>> = observation.peers.as_ref().map(|peers| {
        let at = parse_rfc3339(observation.observed_at.as_deref());
        peers
            .iter()
            .map(|peer| peer_handshake(peer.last_handshake_at.as_deref(), at).0)
            .collect()
    });
    (serde_json::to_value(observation.facts()).ok(), statuses)
}

// Observed health signals: WireGuard, the NATS broker, DNS resolution and the active private route.
//
// Every signal reads the same way, through [`evidence`]: `unknown` whenever the Hub lacks live evidence (an agentless
// Node, an offline Node, no report stored yet, an observation the report lacks, or one sampled well before its report),
// and `failing` only for a failure the agent measured while online. A signal is an observation: it never enters
// [`items`] or [`health`], so it never marks a Node out of sync and never starts a repair.

/// Maximum lag between a network probe's sampling time and the [`NodeState`] report that carries it.
const OBSERVATION_MAX_LAG_SECS: i64 = 75;

/// How long WireGuard keeps a session after its handshake (`REJECT_AFTER_TIME`). A peer that keeps its tunnel alive
/// renews it every two minutes, so a handshake older than this means no session.
pub const HANDSHAKE_LIFETIME_SECS: i64 = 180;

/// The live evidence for one observed signal of `node`, or why there is none. `report` is the node's last report
/// from the node state bucket ([`NodeStates::reported`]); `pick` takes the signal's observation and its sampling time
/// from it.
pub fn evidence<'a, T>(
    node: &db::Node,
    liveness: Liveness,
    report: Option<&'a NodeState>,
    pick: impl FnOnce(&'a NodeState) -> Option<(&'a T, Option<&'a str>)>,
) -> Result<(&'a T, DateTime<Utc>), HealthReason> {
    if !node.agent || liveness == Liveness::Agentless {
        return Err(HealthReason::Agentless);
    }
    if !liveness.is_online() {
        return Err(HealthReason::Offline);
    }
    let report = report.ok_or(HealthReason::NoReport)?;
    let (observation, observed_at) = pick(report).ok_or(HealthReason::NotReported)?;
    // Both times come from the agent's clock, so clock skew to the Hub does not matter.
    let observed_at = parse_rfc3339(observed_at)
        .filter(|at| report.observed_at - *at < TimeDelta::seconds(OBSERVATION_MAX_LAG_SECS))
        .ok_or(HealthReason::StaleObservation)?;
    Ok((observation, observed_at))
}

fn parse_rfc3339(at: Option<&str>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(at?)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

fn status(reason: Option<HealthReason>) -> HealthStatus {
    match reason {
        None => HealthStatus::Ok,
        Some(
            HealthReason::HandshakeExpired
            | HealthReason::Disconnected
            | HealthReason::Pending
            | HealthReason::ResolutionFailed
            | HealthReason::RouteMismatch,
        ) => HealthStatus::Failing,
        Some(_) => HealthStatus::Unknown,
    }
}

/// A peer's handshake read at the observation time `at`.
fn peer_handshake(
    last_handshake_at: Option<&str>,
    at: Option<DateTime<Utc>>,
) -> (HealthStatus, Option<HealthReason>) {
    let reason = match (last_handshake_at, at) {
        (None, _) => Some(HealthReason::NoHandshake),
        (Some(handshake), Some(at)) => match parse_rfc3339(Some(handshake)) {
            Some(handshake) if at - handshake <= TimeDelta::seconds(HANDSHAKE_LIFETIME_SECS) => {
                None
            }
            Some(_) => Some(HealthReason::HandshakeExpired),
            None => Some(HealthReason::StaleObservation),
        },
        (Some(_), None) => Some(HealthReason::StaleObservation),
    };
    (status(reason), reason)
}

/// The WireGuard tunnel health of `node` from its last bucket report `report`.
pub fn wireguard_health(
    node: &db::Node,
    liveness: Liveness,
    report: Option<&NodeState>,
) -> WireGuardHealth {
    let (observation, at) = match evidence(node, liveness, report, |r| {
        r.wireguard.as_ref().map(|w| (w, w.observed_at.as_deref()))
    }) {
        Ok(found) => found,
        Err(reason) => {
            return WireGuardHealth {
                status: status(Some(reason)),
                reason: Some(reason),
                observed_at: None,
                interface: None,
                interface_state: None,
                peers: None,
            };
        }
    };
    let peers: Option<Vec<WireGuardPeerHealth>> = observation.peers.as_ref().map(|peers| {
        peers
            .iter()
            .map(|peer| {
                let (status, reason) = peer_handshake(peer.last_handshake_at.as_deref(), Some(at));
                WireGuardPeerHealth {
                    public_key: peer.public_key.clone(),
                    status,
                    reason,
                    last_handshake_at: peer.last_handshake_at.clone(),
                    rx_bytes: peer.rx_bytes,
                    tx_bytes: peer.tx_bytes,
                    path: peer.path,
                }
            })
            .collect()
    });
    let reason = match (observation.interface_state, peers.as_deref()) {
        (Some(WireGuardInterfaceState::Up), Some([])) => Some(HealthReason::NoPeers),
        (Some(WireGuardInterfaceState::Up), Some(peers)) => {
            if peers.iter().any(|p| p.status == HealthStatus::Ok) {
                None
            } else if peers.iter().any(|p| p.status == HealthStatus::Failing) {
                // Every handshake a peer completed has expired: that is measured.
                Some(HealthReason::HandshakeExpired)
            } else {
                Some(HealthReason::NoHandshake)
            }
        }
        _ => Some(HealthReason::InterfaceUnavailable),
    };
    WireGuardHealth {
        status: status(reason),
        reason,
        observed_at: observation.observed_at.clone(),
        interface: observation.interface.clone(),
        interface_state: observation.interface_state,
        peers,
    }
}

/// A NATS server list as `scheme://host:port`, comma separated, without credentials, paths or queries: the form a
/// Orbit Agent reports its broker target in. `None` when nothing in `urls` parses.
pub fn broker_target(urls: &str) -> Option<String> {
    let servers: Vec<String> = urls
        .split(',')
        .map(str::trim)
        .filter(|server| !server.is_empty())
        .filter_map(|server| server.parse::<async_nats::ServerAddr>().ok())
        .filter(|server| !server.host().is_empty())
        .map(|server| {
            let host = server.host();
            let host = if host.contains(':') {
                format!("[{host}]")
            } else {
                host.to_owned()
            };
            format!("{}://{host}:{}", server.scheme(), server.port())
        })
        .collect();
    (!servers.is_empty()).then(|| servers.join(","))
}

/// The broker connection health of `node` from its last bucket report `report`, compared with `configured_url`, the
/// broker URL the Hub tells agents to dial. Only the connection state decides the status: a target that differs (as
/// during a hub switch) shows in `target_matches` and is never reported as a failure.
pub fn broker_health(
    node: &db::Node,
    liveness: Liveness,
    report: Option<&NodeState>,
    configured_url: &str,
) -> BrokerHealth {
    let configured_target = broker_target(configured_url);
    let (observation, reason) = match evidence(node, liveness, report, |r| {
        r.broker.as_ref().map(|b| (b, b.observed_at.as_deref()))
    }) {
        Ok((observation, _)) => {
            let reason = match observation.state {
                Some(BrokerConnectionState::Connected) => None,
                Some(BrokerConnectionState::Disconnected) => Some(HealthReason::Disconnected),
                Some(BrokerConnectionState::Pending) => Some(HealthReason::Pending),
                None => Some(HealthReason::NotReported),
            };
            (Some(observation), reason)
        }
        Err(reason) => (None, Some(reason)),
    };
    // Re-sanitize what the agent sent, so an Orbit Agent that got it wrong still never shows credentials.
    let target = observation
        .and_then(|o| o.target.as_deref())
        .and_then(broker_target);
    let servers = |t: &str| t.split(',').map(str::to_owned).collect::<BTreeSet<_>>();
    BrokerHealth {
        status: status(reason),
        reason,
        observed_at: observation.and_then(|o| o.observed_at.clone()),
        state: observation.and_then(|o| o.state),
        target_matches: target
            .as_deref()
            .zip(configured_target.as_deref())
            .map(|(t, c)| servers(t) == servers(c)),
        target,
        configured_target,
    }
}

/// The private name whose resolution is the Node's active private route.
pub const PRIVATE_ROUTE_NAME: &str = crate::vpn_zone::HUB_NAME;

/// One DNS probe of `node`, picked from its last bucket report `report` by `pick`. Only the probe's own outcome
/// decides the status, so a broker outage never reads as a DNS failure and the private and public probes never
/// read each other.
fn dns_probe_health(
    node: &db::Node,
    liveness: Liveness,
    report: Option<&NodeState>,
    pick: impl FnOnce(&DnsResolutionObservation) -> Option<&DnsProbeObservation>,
) -> DnsProbeHealth {
    let (probe, reason) = match evidence(node, liveness, report, |r| {
        let probe = pick(r.dns_resolution.as_ref()?)?;
        Some((probe, probe.observed_at.as_deref()))
    }) {
        Ok((probe, _)) => (Some(probe), probe_reason(probe)),
        Err(reason) => (None, Some(reason)),
    };
    DnsProbeHealth {
        status: status(reason),
        reason,
        observed_at: probe.and_then(|p| p.observed_at.clone()),
        source: probe.and_then(|p| p.source),
        resolver: probe.and_then(|p| p.resolver.clone()),
        name: probe.and_then(|p| p.name.clone()),
        outcome: probe.and_then(|p| p.outcome),
        addresses: probe.and_then(|p| p.addresses.clone()),
    }
}

/// Why a fresh probe is not `ok`: no resolver to ask is unknown, any outcome but an address a measured failure.
fn probe_reason(probe: &DnsProbeObservation) -> Option<HealthReason> {
    match probe.outcome {
        _ if probe.source.is_none() || probe.resolver.is_none() => Some(HealthReason::NoResolver),
        None => Some(HealthReason::NotReported),
        Some(DnsProbeOutcome::Resolved) => None,
        Some(_) => Some(HealthReason::ResolutionFailed),
    }
}

/// The private (`hub.orbit`, or its former name from an older agent, through the private resolver) and public (a fixed
/// name through the host resolver) DNS resolution of `node` from its last bucket report `report`, each read on its own.
pub fn dns_resolution_health(
    node: &db::Node,
    liveness: Liveness,
    report: Option<&NodeState>,
) -> DnsResolutionHealth {
    DnsResolutionHealth {
        private: dns_probe_health(node, liveness, report, |d| d.private.as_ref()),
        public: dns_probe_health(node, liveness, report, |d| d.public.as_ref()),
    }
}

/// The active private route of `node`: the destination its private DNS probe got for [`PRIVATE_ROUTE_NAME`] (an older
/// agent still asks the Hub's older name, [`crate::vpn_zone::HUB_NAMES`], which answers alike), compared with
/// `intended`, the address the Hub's zone answers for it ([`crate::vpn_zone::hub_answer`]).
/// Verified only from fresh evidence of exactly the intended address; a failed private probe leaves the route
/// unobserved (`unknown`), since `dns_resolution.private` already reports that failure.
pub fn private_route_health(
    node: &db::Node,
    liveness: Liveness,
    report: Option<&NodeState>,
    intended: Option<std::net::Ipv4Addr>,
) -> PrivateRouteHealth {
    let probe = evidence(node, liveness, report, |r| {
        let probe = r.dns_resolution.as_ref()?.private.as_ref()?;
        Some((probe, probe.observed_at.as_deref()))
    });
    let (probe, reason) = match probe {
        Err(reason) => (None, Some(reason)),
        Ok((probe, _)) => {
            let observed = probe
                .addresses
                .as_deref()
                .filter(|_| probe_reason(probe).is_none())
                .filter(|addresses| !addresses.is_empty())
                .filter(|_| hub_name(probe).is_some());
            let reason = match (observed, intended) {
                (None, _) => Some(HealthReason::RouteUnobserved),
                (Some(_), None) => Some(HealthReason::NoIntendedRoute),
                (Some(observed), Some(intended)) => {
                    let exact = observed.len() == 1
                        && observed[0].parse::<std::net::Ipv4Addr>().ok() == Some(intended);
                    (!exact).then_some(HealthReason::RouteMismatch)
                }
            };
            (Some(probe), reason)
        }
    };
    PrivateRouteHealth {
        status: status(reason),
        reason,
        observed_at: probe.and_then(|p| p.observed_at.clone()),
        name: probe
            .and_then(hub_name)
            .unwrap_or(PRIVATE_ROUTE_NAME)
            .to_owned(),
        resolver: probe.and_then(|p| p.resolver.clone()),
        observed: probe
            .filter(|p| p.outcome == Some(DnsProbeOutcome::Resolved))
            .and_then(|p| p.addresses.clone()),
        intended: intended.map(|a| a.to_string()),
        verified: reason.is_none(),
    }
}

/// The Hub's private name `probe` asked for, if it asked for one.
fn hub_name(probe: &DnsProbeObservation) -> Option<&'static str> {
    crate::vpn_zone::HUB_NAMES
        .into_iter()
        .find(|name| probe.name.as_deref() == Some(name))
}

/// A recorded Tool and whether Orbit can use observed state to settle it.
#[derive(Debug, Clone)]
pub struct WantedTool {
    id: i64,
    spec: DesiredTool,
    owned: bool,
    binary_sha256: Option<String>,
}

impl WantedTool {
    fn is_agent(&self) -> bool {
        db::tools::is_core_tool(&self.spec.manager, &self.spec.package)
    }

    fn observe<'a>(
        &self,
        state: Option<&'a NodeState>,
        agent: Option<&'a AgentState>,
    ) -> ToolObservation<'a> {
        let version = if self.is_agent() {
            let Some(agent) = agent.filter(|agent| {
                agent
                    .install
                    .as_ref()
                    .is_none_or(|install| install.outcome != InstallOutcome::Swapping)
                    && (agent.runtime_version.is_some() || agent.sha256.is_some())
            }) else {
                return ToolObservation::default();
            };
            if let Some(version) = agent.runtime_version.as_deref()
                && self.spec.accepts_version(version)
            {
                return match (self.binary_sha256.as_deref(), agent.sha256.as_deref()) {
                    (Some(expected), Some(actual)) => ToolObservation {
                        version: Some(version),
                        matches: self.owned && expected == actual,
                        verified: true,
                        binary_drift: expected != actual,
                    },
                    _ => ToolObservation {
                        version: Some(version),
                        ..ToolObservation::default()
                    },
                };
            }
            agent.runtime_version.as_deref()
        } else {
            let Some(packages) = state.and_then(|s| s.tools.get(&self.spec.manager)) else {
                return ToolObservation::default();
            };
            packages.get(&self.spec.package).map(String::as_str)
        };
        ToolObservation {
            version: version.or(Some("absent")),
            matches: self.owned && version.is_some_and(|v| self.spec.accepts_version(v)),
            verified: true,
            binary_drift: false,
        }
    }
}

#[derive(Default)]
struct ToolObservation<'a> {
    version: Option<&'a str>,
    matches: bool,
    verified: bool,
    binary_drift: bool,
}

/// Whether the node already runs its desired and verified agent binary.
pub fn agent_in_sync(desired: &Desired, agent: Option<&AgentState>) -> bool {
    desired
        .tools
        .iter()
        .any(|wanted| wanted.is_agent() && wanted.observe(None, agent).matches)
}

/// What a node should have.
#[derive(Debug, Clone)]
pub struct Desired {
    /// Roles to converge, in any order.
    pub roles: Vec<String>,
    /// Tools to check or converge.
    pub tools: Vec<WantedTool>,
    /// Canonical SHA-256 digest of the node's [`orbit_proto::RoleSettings`] (including the empty
    /// default set). A node whose reported `role_settings` digest differs needs its roles
    /// converged.
    pub role_settings: String,
    /// The [`orbit_proto::pki::NodePki::digest`] the node should report, for a node that serves sites. A node whose
    /// reported `pki` differs needs its roles converged. `None` compares nothing.
    pub pki: Option<String>,
    /// The [`orbit_proto::runtimes::NodeRuntimes::digest`] the node should report, for a node with an app role
    /// ([`runtimes`]). A node whose reported `runtimes` differs needs its app roles ([`APP_ROLES`]) converged, and only
    /// those: no other role installs from the runtime set. `None` compares nothing, and
    /// neither does an agent that reports no runtime set: it predates versioned runtimes and cannot serve one.
    pub runtimes: Option<String>,
    /// Where the fleet's development mail goes ([`crate::development_mail::target`]). An `app-dev` node that reports
    /// another [`NodeState::development_mail`] needs that role converged. `None` (no active `mail-dev` holder) compares
    /// nothing, and neither does an agent that does not know the `mail-dev` role: it cannot switch over.
    pub mail: Option<orbit_proto::MailTarget>,
    /// The [`orbit_proto::conn_server::ConnServerIdentity::digest`] an `app-dev` node should report when
    /// Hub has an active S3-published Linux Conn Server. `None` compares nothing.
    pub conn_server: Option<String>,
    /// Archive SHA-256 of that same pin for the independent host service.
    pub host_conn_server: Option<String>,
    /// The provider CLI releases the machine should hold and run ([`db::provider_approval`]). A
    /// machine reporting another set needs it: its app roles converge, and a host Conn service gets provider work.
    /// `None` compares nothing, and neither does an Agent that reports no provider CLIs.
    pub provider_clis: Option<orbit_proto::provider_cli::ApprovedSet>,
    /// The public Fleet Root CA PEM Linux nodes should trust.
    pub fleet_root_ca: Option<String>,
    /// The Hub's public key the node should have pinned ([`db::hub_key`]), when planning a converge. `None` compares
    /// nothing, and neither does an agent that pins none ([`orbit_proto::HUB_KEY_PIN_CAPABILITY`]).
    pub hub_key: Option<String>,
    /// The Hub's HTTP origin the node should keep ([`crate::AppState::hub_url`]), when planning a converge. `None` compares
    /// nothing, and neither does an agent that keeps none ([`orbit_proto::HUB_URL_CAPABILITY`]).
    pub hub_url: Option<String>,
    /// Hub transport configuration, when planning a converge.
    pub transport_ports: Option<TransportPorts>,
    /// The last firewall snapshot the Hub numbered for the node ([`crate::firewall::snapshot`]), which it should report.
    pub firewall: Option<Applied>,
    /// Whether the Hub wants other content than that by now, so that no report is in sync.
    pub firewall_stale: bool,
    /// Whether the node said it holds something this Hub never sent it, whatever its last report says.
    pub firewall_conflict: bool,
    /// The roles the node's agent said it accepts ([`NodeStates::known_roles`]).
    pub agent_roles: KnownRoles,
}

impl Default for Desired {
    fn default() -> Self {
        Self {
            roles: Vec::new(),
            tools: Vec::new(),
            role_settings: orbit_proto::RoleSettings::default().digest(),
            pki: None,
            runtimes: None,
            mail: None,
            conn_server: None,
            host_conn_server: None,
            provider_clis: None,
            fleet_root_ca: None,
            hub_key: None,
            hub_url: None,
            transport_ports: None,
            firewall: None,
            firewall_stale: false,
            firewall_conflict: false,
            agent_roles: KnownRoles::default(),
        }
    }
}

impl Desired {
    /// Whether the node's reported role settings and PKI, the inputs every role installs from, are the desired ones.
    fn settings_match(&self, s: &NodeState) -> bool {
        s.role_settings.as_deref() == Some(self.role_settings.as_str())
            && self.pki.as_ref().is_none_or(|d| s.pki.as_ref() == Some(d))
    }

    /// Whether `role` matches its own inputs as the node reports them: the role settings and PKI every role
    /// installs from, the runtime set for an app role ([`APP_ROLES`]) only, and (for `app-dev`) the active Linux
    /// Conn Server: a converge cannot advance a node whose Conn Server is [`ConnServerRollout::Deferred`] or
    /// [`ConnServerRollout::Unknown`] ([`ConnServerRollout::needs_converge`]). An input another role installs from never
    /// drifts this one, so a change that only one role consumes reconciles only that role.
    fn role_matches(&self, role: &str, s: &NodeState) -> bool {
        self.settings_match(s)
            && (!APP_ROLES.contains(&role)
                || (runtimes_match(self.runtimes.as_deref(), s.runtimes.as_deref())
                    && !self.provider_clis_outdated(s)))
            && (role != "app-dev" || self.mail_matches(s))
            && (role != "app-dev"
                || self.conn_server.as_deref().is_none_or(|expected| {
                    !conn_server_rollout(expected, Some(s)).needs_converge()
                }))
    }

    /// Whether the node switched its development mail to the fleet's Mailpit, when there is one to switch to.
    fn mail_matches(&self, s: &NodeState) -> bool {
        !self.agent_roles.knows("mail-dev")
            || self
                .mail
                .is_none_or(|mail| crate::development_mail::switched(Some(s), mail))
    }

    /// Whether the node reports provider CLIs and holds a set other than the approved one.
    #[must_use]
    pub fn provider_clis_outdated(&self, s: &NodeState) -> bool {
        match (&self.provider_clis, &s.provider_clis) {
            (Some(set), Some(report)) => report.approved.as_deref() != Some(set.digest().as_str()),
            _ => false,
        }
    }

    fn fleet_root_ca_hashes<'a>(
        &self,
        observed: Option<&'a NodeState>,
    ) -> Option<(String, &'a str)> {
        let actual = observed?.fleet_root_ca_sha256.as_deref()?;
        let expected = orbit_proto::pki::sha256_hex(self.fleet_root_ca.as_ref()?.as_bytes());
        Some((expected, actual))
    }
}

/// Whether a node that reports runtime set digest `reported` serves `desired`. Nothing desired, or an agent that reports
/// no set (it predates versioned runtimes), compares nothing.
pub fn runtimes_match(desired: Option<&str>, reported: Option<&str>) -> bool {
    match (desired, reported) {
        (Some(desired), Some(reported)) => desired == reported,
        _ => true,
    }
}

/// The roles whose install serves Instances, and so the node's PHP and Bun minors.
pub const APP_ROLES: [&str; 2] = ["app-dev", "app-prod"];

/// The PHP and Bun minors `node` should serve, when it holds an app role that is not being removed: the default PHP
/// minor and every minor its Instances run ([`db::instances::node_runtimes`]). `role.add` and `node.converge` send it,
/// and drift compares its digest.
pub async fn runtimes(node: &db::Node) -> db::Result<Option<orbit_proto::runtimes::NodeRuntimes>> {
    let app = node
        .roles
        .iter()
        .any(|r| r.status != "removing" && APP_ROLES.contains(&r.role.as_str()));
    if !app {
        return Ok(None);
    }
    db::instances::node_runtimes(&node.name).await.map(Some)
}

/// The digest of [`runtimes`], as [`Desired::runtimes`] compares it.
pub async fn runtimes_digest(node: &db::Node) -> db::Result<Option<String>> {
    Ok(runtimes(node).await?.map(|r| r.digest()))
}

/// Provider file repair can make a running service observable again after a
/// failed daemon-reload. This signal never authorizes a Conn Server cutover.
#[must_use]
pub fn host_provider_pending(state: &NodeState) -> bool {
    state.conn_server_observation.as_ref().is_some_and(|s| {
        s.provider_cli_pending
            && s.host.as_ref().is_some_and(|host| {
                host.active.is_some()
                    && host.outcome != orbit_proto::conn_server::HostConnServerOutcome::Inactive
            })
    })
}

fn actionable_host(
    state: &NodeState,
) -> Option<&orbit_proto::conn_server::HostConnServerObservation> {
    use orbit_proto::conn_server::HostConnServerOutcome as H;
    state
        .conn_server_observation
        .as_ref()?
        .host
        .as_ref()
        .filter(|host| {
            host.healthy
                && host.active.is_some()
                && matches!(host.outcome, H::Ready | H::Deferred | H::Failed)
        })
}

/// A connection may predate the first usable host observation. Compare KV
/// reports so a newer receipt cannot hide the transition from automation.
pub(crate) fn host_conn_server_wake(previous: Option<&NodeState>, now: &NodeState) -> bool {
    (host_provider_pending(now) && !previous.is_some_and(host_provider_pending))
        || actionable_host(now).is_some_and(|host| previous.and_then(actionable_host) != Some(host))
}

/// Only a positively identified running service is a rollout destination.
/// Unlike deferred Instances, deferred hosts need another Hub order.
pub fn host_conn_server_rollout(
    target: &str,
    observed: Option<&NodeState>,
) -> Option<ConnServerRollout> {
    use orbit_proto::conn_server::HostConnServerOutcome as H;
    let state = observed?;
    let Some(host) = actionable_host(state) else {
        let host = state.conn_server_observation.as_ref()?.host.as_ref()?;
        return (host.outcome != H::Inactive).then_some(ConnServerRollout::Unknown);
    };
    Some(match host.outcome {
        H::Failed => ConnServerRollout::Failed,
        H::Ready if host.active.as_deref() == Some(target) => ConnServerRollout::Current,
        _ => ConnServerRollout::Outdated,
    })
}

/// Where one `app-dev` node stands against Hub's active Linux Conn Server, from its fresh report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnServerRollout {
    /// No fresh report, or the report cannot show the Conn Server: the host install could not be read,
    /// or a newer Orbit Agent reported a state this build does not know.
    Unknown,
    /// No Conn Server is installed on the host.
    Missing,
    /// The host verified, installed or runs a Conn Server other than the active one, or a running
    /// Instance's Conn Server was last reconciled against another host release.
    Outdated,
    /// The host install is corrupt, or reconciling a running Instance's Conn Server failed.
    Failed,
    /// The host runs the active Conn Server, but a running Instance's Conn Server waits for its
    /// active turns to end (or for a working turn probe) before an idle restart onto it.
    Deferred,
    /// The host verified and runs the active Conn Server, and no running Instance waits on it. A
    /// Orbit Agent that reports no [`orbit_proto::conn_server::ConnServerObservation`] is current once its
    /// verified digest matches.
    Current,
}

impl ConnServerRollout {
    /// The word the rollout report and logs use.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Missing => "missing",
            Self::Outdated => "outdated",
            Self::Failed => "failed",
            Self::Deferred => "deferred",
            Self::Current => "current",
        }
    }

    /// Whether a scoped `app-dev` converge can advance the node. A deferred Conn Server restarts
    /// on the Orbit Agent's own idle sweep, never on a converge, and an unreadable install gives a
    /// converge nothing to compare.
    #[must_use]
    pub fn needs_converge(self) -> bool {
        matches!(self, Self::Missing | Self::Outdated | Self::Failed)
    }
}

/// Classifies `observed` (a fresh report, or `None`) against the active Conn Server digest `target`
/// ([`orbit_proto::conn_server::ConnServerIdentity::digest`]).
///
/// [`NodeState::conn_server`] stays the source of the verified identity; the optional
/// [`NodeState::conn_server_observation`] adds what the host actually runs and each running
/// Instance's outcome. An older Orbit Agent omits it and is judged by the digest alone.
#[must_use]
pub fn conn_server_rollout(target: &str, observed: Option<&NodeState>) -> ConnServerRollout {
    use orbit_proto::conn_server::{ConnServerInstall, InstanceConnServerState};

    let Some(state) = observed else {
        return ConnServerRollout::Unknown;
    };
    let verified = state.conn_server.as_deref() == Some(target);
    let Some(observation) = state.conn_server_observation.as_ref() else {
        return if verified {
            ConnServerRollout::Current
        } else if state.conn_server.is_none() {
            ConnServerRollout::Missing
        } else {
            ConnServerRollout::Outdated
        };
    };
    match observation.install {
        ConnServerInstall::Missing => return ConnServerRollout::Missing,
        ConnServerInstall::Corrupt => return ConnServerRollout::Failed,
        _ if !verified => return ConnServerRollout::Outdated,
        ConnServerInstall::Unavailable | ConnServerInstall::Unknown => {
            return ConnServerRollout::Unknown;
        }
        ConnServerInstall::Mismatched => return ConnServerRollout::Outdated,
        ConnServerInstall::Current => {}
    }
    let instances = observation.instances.values();
    if instances
        .clone()
        .any(|i| i.state == InstanceConnServerState::Failed)
    {
        return ConnServerRollout::Failed;
    }
    // An outcome recorded against another host release predates the active Conn Server.
    if instances.clone().any(|i| {
        i.target
            .as_ref()
            .is_some_and(|t| observation.active.as_ref() != Some(t))
    }) {
        return ConnServerRollout::Outdated;
    }
    if instances.clone().any(|i| i.state.is_deferred()) {
        return ConnServerRollout::Deferred;
    }
    if instances
        .clone()
        .any(|i| i.state == InstanceConnServerState::Unknown)
    {
        return ConnServerRollout::Unknown;
    }
    ConnServerRollout::Current
}

/// What a node should have now: every assigned role that is not being removed, and every Tool
/// it records. The PKI is compared only by a converge, which can issue it. `provider_clis` is the set the Hub approves
/// for this node now ([`db::provider_approval::Approval::of`]).
pub fn desired(
    node: &db::Node,
    tools: &[db::tools::Tool],
    fleet_root_ca: Option<&str>,
    provider_clis: Option<&orbit_proto::provider_cli::ApprovedSet>,
) -> Desired {
    Desired {
        roles: node
            .roles
            .iter()
            .filter(|r| r.status != "removing")
            .map(|r| r.role.clone())
            .collect(),
        tools: desired_tools(tools),
        role_settings: node.settings.digest(),
        pki: None,
        runtimes: None,
        mail: None,
        conn_server: None,
        host_conn_server: None,
        provider_clis: provider_clis.cloned(),
        fleet_root_ca: fleet_root_ca.map(str::to_owned),
        hub_key: None,
        hub_url: None,
        transport_ports: None,
        firewall: node.firewall.wanted,
        firewall_stale: node.firewall.stale,
        firewall_conflict: node.firewall.conflict,
        agent_roles: KnownRoles::default(),
    }
}

/// Builds the Tools to compare from the node's Tool records.
pub fn desired_tools(tools: &[db::tools::Tool]) -> Vec<WantedTool> {
    tools
        .iter()
        .filter_map(|tool| {
            desired_tool(tool).map(|spec| WantedTool {
                id: tool.id,
                spec,
                owned: tool.owned,
                binary_sha256: tool.confirmed_agent_binary().map(str::to_owned),
            })
        })
        .collect()
}

/// What converge compares for a Tool: none for a Tool being removed, for one that rests while the
/// Mac's Simulators are off ([`db::tools::Tool::resting`]), for the agent Tool before its version is
/// pinned (there is nothing to send it), or for non-core `orbit`-managed apps
/// delivered through release pipelines rather than `tool.converge`.
pub fn desired_tool(tool: &db::tools::Tool) -> Option<DesiredTool> {
    if tool.is_removing()
        || tool.resting
        || (tool.is_core() && tool.release.is_none())
        || (db::tools::is_orbit_or_agent_manager(&tool.manager) && !tool.is_core())
    {
        return None;
    }
    Some(DesiredTool {
        manager: tool.manager.clone(),
        package: tool.package.clone(),
        desired_version: tool.desired_version.clone(),
        version_constraint: tool.version_constraint.clone(),
    })
}

/// One item of a node in its drift record.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Item {
    /// `role` or `tool`.
    pub family: &'static str,
    /// The role name, or `<manager>/<package>`.
    pub resource: String,
    /// `in_sync` or `absent` for a role; the desired version or `any` for a Tool.
    pub expected: String,
    /// `in_sync`, `drifted`, `changed` (its steps changed since the last apply), `not_applied` or
    /// `absent` for a role; the installed version or `absent` for a Tool; `null` when unknown.
    pub observed: Option<String>,
    pub matches: bool,
    /// The newest report cannot show this item: there is no fresh report, or it does not cover
    /// the item's Tool Manager.
    pub unverifiable: bool,
    /// The steps that drifted, for a role.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub drift: Vec<String>,
}

/// Compares `desired` with `observed` (a fresh report, or `None`) item by item. A role the node
/// reports but should not have is an item that expects it `absent`.
pub fn items(
    desired: &Desired,
    observed: Option<&Observation>,
    agent: Option<&AgentState>,
) -> Vec<Item> {
    let ports = desired
        .transport_ports
        .or_else(|| observed.and_then(|report| report.transport_ports));
    let takes_snapshots = observed.is_some_and(|report| report.takes_snapshots);
    compare_items(
        desired,
        observed.map(Observation::deref),
        agent,
        ports,
        takes_snapshots,
    )
}

fn compare_items(
    desired: &Desired,
    observed: Option<&NodeState>,
    agent: Option<&AgentState>,
    ports: Option<TransportPorts>,
    takes_snapshots: bool,
) -> Vec<Item> {
    let mut out = Vec::new();
    for role in ROLES {
        let wanted = desired.roles.iter().any(|d| d == role);
        let reported = observed.and_then(|s| s.roles.get(*role));
        if !wanted && reported.is_none() {
            continue;
        }
        let seen = match (observed, reported) {
            (None, _) => None,
            (Some(_), None) => Some("absent"),
            (Some(s), Some(r)) if r.in_sync() && (!wanted || desired.role_matches(role, s)) => {
                Some("in_sync")
            }
            (Some(_), Some(r)) if r.applied.is_none() => Some("not_applied"),
            (Some(s), Some(r))
                if r.applied.as_deref() != Some(r.planned.as_str())
                    || (wanted && !desired.role_matches(role, s)) =>
            {
                Some("changed")
            }
            (Some(_), Some(_)) => Some("drifted"),
        };
        let expected = if wanted { "in_sync" } else { "absent" };
        out.push(Item {
            family: "role",
            resource: orbit_proto::ownership_name(role).to_owned(),
            expected: expected.into(),
            observed: seen.map(Into::into),
            matches: seen == Some(expected),
            unverifiable: observed.is_none(),
            drift: reported.map(|r| r.drift.clone()).unwrap_or_default(),
        });
    }
    if let Some(firewall) = observed.and_then(|state| state.firewall.as_ref()) {
        let snapshot = snapshot_drift(firewall.applied, &desired.wanted(), takes_snapshots);
        out.push(firewall_item(firewall, ports, snapshot));
    }
    if let Some(disabled) = observed.and_then(|state| state.apt_auto_upgrades_disabled) {
        out.push(Item {
            family: "host",
            resource: "apt_auto_upgrades".into(),
            expected: "disabled".into(),
            observed: Some(if disabled { "disabled" } else { "drifted" }.into()),
            matches: disabled,
            unverifiable: false,
            drift: Vec::new(),
        });
    }
    if let (Some(set), Some(report)) = (
        &desired.provider_clis,
        observed.and_then(|state| state.provider_clis.as_ref()),
    ) {
        let rollout = report.rollout(set);
        out.push(Item {
            family: "host",
            resource: "provider_clis".into(),
            expected: "current".into(),
            observed: Some(
                match rollout {
                    orbit_proto::provider_cli::Rollout::Current => "current",
                    orbit_proto::provider_cli::Rollout::Pending => "pending",
                    orbit_proto::provider_cli::Rollout::Failed => "failed",
                }
                .into(),
            ),
            matches: rollout == orbit_proto::provider_cli::Rollout::Current,
            unverifiable: false,
            drift: report.failed.iter().cloned().collect(),
        });
    }
    if let Some((expected, observed)) = desired.fleet_root_ca_hashes(observed) {
        out.push(Item {
            family: "host",
            resource: "fleet_root_ca".into(),
            matches: observed == expected,
            expected,
            observed: Some(observed.into()),
            unverifiable: false,
            drift: Vec::new(),
        });
    }
    for wanted in &desired.tools {
        let tool = &wanted.spec;
        let actual = wanted.observe(observed, agent);
        out.push(Item {
            family: "tool",
            resource: format!("{}/{}", tool.manager, tool.package),
            expected: tool
                .desired_version
                .as_ref()
                .or(tool.version_constraint.as_ref())
                .cloned()
                .unwrap_or_else(|| "any".into()),
            observed: actual.version.map(str::to_owned),
            matches: actual.matches,
            unverifiable: !actual.verified,
            drift: if actual.binary_drift {
                vec!["tool.agent_binary_mismatch".into()]
            } else {
                Vec::new()
            },
        });
    }
    out
}

fn transport_ports_mismatch(firewall: &FirewallState, ports: TransportPorts) -> bool {
    !firewall
        .transport_ports
        .is_some_and(|reported| ports.held_as(reported))
}

/// The snapshot a node should hold, as its row has it.
pub(crate) struct Wanted {
    pub applied: Option<Applied>,
    pub stale: bool,
    pub conflict: bool,
}

impl Desired {
    fn wanted(&self) -> Wanted {
        Wanted {
            applied: self.firewall,
            stale: self.firewall_stale,
            conflict: self.firewall_conflict,
        }
    }
}

/// How the snapshot a node `applied` differs from the `wanted` one. An agent that takes none, and was never sent any, is
/// compared by its table and ports alone.
pub(crate) fn snapshot_drift(
    applied: Option<Applied>,
    wanted: &Wanted,
    takes_snapshots: bool,
) -> Option<&'static str> {
    use crate::firewall::snapshot::{REVISION_CONFLICT, REVISION_MISMATCH};

    let last = wanted.applied;
    if wanted.conflict || applied.is_some_and(|held| held.conflicts_with(last)) {
        return Some(REVISION_CONFLICT);
    }
    let settled = last.is_some() && applied == last && !wanted.stale;
    (!settled && (takes_snapshots || last.is_some())).then_some(REVISION_MISMATCH)
}

/// The node could not bring `ufw` back after a retirement that was not kept, so Orbit's own table stays loaded.
const UFW_RESTORE_FAILED: &str = "firewall.ufw_restore_failed";

/// What is wrong with the firewall a node reported, beside its `snapshot`.
pub(crate) struct FirewallDrift {
    pub codes: Vec<&'static str>,
    /// The report leaves out whether anything is.
    pub unverifiable: bool,
}

pub(crate) fn firewall_drift(
    firewall: &FirewallState,
    ports: Option<TransportPorts>,
    snapshot: Option<&'static str>,
) -> FirewallDrift {
    let mut drift = Vec::new();
    if firewall
        .detected_mode
        .is_some_and(|mode| mode != firewall.mode)
    {
        drift.push("firewall.mode_mismatch");
    }
    // While a changed table waits for this Hub, the loaded one is not the confirmed one on purpose.
    if firewall.in_sync == Some(false) && firewall.unconfirmed != Some(Unconfirmed::Waiting) {
        drift.push("firewall.table_drifted");
    }
    if firewall.unconfirmed.is_some() {
        drift.push("firewall.unconfirmed");
    }
    if firewall.emergency_open.is_some() {
        drift.push("firewall.emergency_open");
    }
    if firewall.revoking {
        drift.push("firewall.revoking");
    }
    // The node retired `ufw` without an end, and cannot tell that `ufw` protects it again. It tries that by itself.
    if firewall.retirement.as_ref().is_some_and(|told| {
        told.phase == Phase::Pending
            && told
                .failure
                .as_ref()
                .is_some_and(|f| f.code == UFW_RESTORE_FAILED)
    }) {
        drift.push(UFW_RESTORE_FAILED);
    }
    if ports.is_some_and(|ports| transport_ports_mismatch(firewall, ports)) {
        drift.push("firewall.transport_ports_mismatch");
    }
    drift.extend(snapshot);
    let mut boot_unknown = false;
    // `ufw` decides on a shared host, which has no such unit. No converge is due for one that lacks it: its agent
    // installs it by itself.
    if firewall.mode == PolicyMode::Enforce {
        let boot = firewall.boot.as_ref();
        match boot.map_or(BootUnitState::Missing, |unit| unit.state) {
            BootUnitState::Enabled => {}
            BootUnitState::Disabled => drift.push("firewall.boot_unit_disabled"),
            BootUnitState::Missing => drift.push("firewall.boot_unit_missing"),
            BootUnitState::Unknown => boot_unknown = true,
        }
        if boot.is_some_and(|unit| unit.failure.is_some()) {
            drift.push("firewall.boot_unit_failed");
        }
    }
    let unverifiable = drift.is_empty()
        && (firewall.detected_mode.is_none() || firewall.in_sync.is_none() || boot_unknown);
    if firewall.detected_mode.is_none() {
        drift.push("firewall.mode_unknown");
    }
    if boot_unknown {
        drift.push("firewall.boot_unit_unknown");
    }
    FirewallDrift {
        codes: drift,
        unverifiable,
    }
}

fn firewall_item(
    firewall: &FirewallState,
    ports: Option<TransportPorts>,
    snapshot: Option<&'static str>,
) -> Item {
    let FirewallDrift {
        codes,
        unverifiable,
    } = firewall_drift(firewall, ports, snapshot);
    Item {
        family: "firewall",
        resource: "host".to_owned(),
        expected: firewall
            .detected_mode
            .unwrap_or(firewall.mode)
            .as_str()
            .into(),
        observed: Some(firewall.mode.as_str().into()),
        matches: codes.is_empty() && !unverifiable,
        unverifiable,
        drift: codes.into_iter().map(str::to_owned).collect(),
    }
}

/// Summarizes node liveness and drift.
pub fn health(liveness: Liveness, items: &[Item]) -> &'static str {
    match liveness {
        Liveness::Agentless => "agentless",
        Liveness::Offline { .. } | Liveness::NotSeen => "offline",
        Liveness::Online => {
            if items.iter().any(|i| !i.matches && !i.unverifiable) {
                "drifted"
            } else if items.iter().any(|i| i.unverifiable) {
                "unverified"
            } else {
                "healthy"
            }
        }
    }
}

/// The work a node still needs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    /// A single managed Mac applies settings without any Linux host or role work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub macos_settings: Option<Box<orbit_proto::RoleSettings>>,
    /// Host Conn provider maintenance is independent of assigned roles.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub provider_cli: bool,
    /// Update the already running standalone service.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub host_conn_server: bool,
    /// Roles to send, in [`ROLES`] order.
    pub roles: Vec<String>,
    /// `tool.converge` inputs of the Tools to send.
    pub tools: Vec<PlannedTool>,
    /// Whether host firewall configuration or the live table needs converge.
    #[serde(default)]
    pub firewall: bool,
    /// Whether the unattended apt units need to be disabled.
    #[serde(default)]
    pub unattended_apt: bool,
    /// The public Fleet Root CA PEM to install in the host trust store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet_root_ca: Option<String>,
    /// Whether the node has yet to pin the Hub's public key, which every `node.converge` order carries.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hub_key: bool,
    /// Whether the node has yet to keep the Hub's HTTP origin, which every `node.converge` order to it carries.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hub_url: bool,
    /// Items that match and get no work (`role:<name>`, `tool:<manager>/<package>`).
    pub unchanged: Vec<String>,
    /// Owned Tools already at an accepted version, to settle from the observation.
    #[serde(default)]
    pub met_tools: Vec<MetTool>,
    /// Assigned roles held back because the node's agent has not said it accepts them ([`AGENT_ANNOUNCED_ROLES`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<String>,
}

/// Roles an agent built before them refuses (`unknown role`), failing the whole `node.converge` and with it the
/// Tool update that would bring a newer agent. The Hub sends such a role only to an agent whose report lists it
/// in `known_roles` (every agent built with the role in [`orbit_proto::ROLES`] does), or that already reports it
/// installed.
pub const AGENT_ANNOUNCED_ROLES: &[&str] = &[
    "mail-dev",
    "dns",
    orbit_proto::HUB_ROLE,
    orbit_proto::BUS_ROLE,
];

/// A Tool to load and send in the node's converge order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedTool {
    pub id: i64,
    pub manager: String,
}

/// A matching Tool and the version that the agent observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetTool {
    pub id: i64,
    pub version: String,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        !self.has_node_work() && self.tools.is_empty()
    }

    /// Whether this plan needs a `node.converge` order, independent of Tools.
    pub fn has_node_work(&self) -> bool {
        self.macos_settings.is_some()
            || self.host_conn_server
            || self.provider_cli
            || !self.roles.is_empty()
            || self.firewall
            || self.unattended_apt
            || self.fleet_root_ca.is_some()
            || self.hub_key
            || self.hub_url
    }
}

/// Compares `desired` with the node's fresh `observed` state. Without a state (none reported,
/// or too old) every item needs work; with `full` too.
pub fn plan(
    desired: &Desired,
    observed: Option<&NodeState>,
    agent: Option<&AgentState>,
    full: bool,
) -> Plan {
    let fleet_root_ca = desired
        .fleet_root_ca_hashes(observed)
        .filter(|(expected, actual)| full || expected != actual)
        .and(desired.fleet_root_ca.as_ref())
        .cloned();
    let hub_key = desired
        .hub_key
        .as_deref()
        .is_some_and(|key| hub_key_pending(key, agent, &desired.agent_roles));
    let hub_url = hub_url_pending(desired.hub_url.as_deref(), agent, &desired.agent_roles);
    let reported = observed;
    let observed = observed.filter(|_| !full);
    let agent = agent.filter(|_| !full);
    let firewall = desired.transport_ports.is_some_and(|ports| {
        observed
            .and_then(|state| state.firewall.as_ref())
            .is_none_or(|firewall| {
                transport_ports_mismatch(firewall, ports)
                    || (desired
                        .agent_roles
                        .supports(orbit_proto::FIREWALL_SNAPSHOT_CAPABILITY)
                        && snapshot_drift(firewall.applied, &desired.wanted(), true).is_some())
                    || firewall.detected_mode.is_none()
                    || firewall.needs_reconcile()
            })
    });
    let mut out = Plan {
        host_conn_server: desired
            .host_conn_server
            .as_deref()
            .and_then(|sha| host_conn_server_rollout(sha, reported))
            .is_some_and(ConnServerRollout::needs_converge),
        // A host Conn service asks for provider work, or its machine holds another approved set than the Hub's. Its
        // own report says it has one: the service need not be a Conn Server the Hub can replace.
        provider_cli: reported.is_some_and(|s| {
            s.conn_server_observation
                .as_ref()
                .is_some_and(|o| o.provider_cli_pending)
                || (s.provider_clis.as_ref().is_some_and(|r| r.host.is_some())
                    && desired.provider_clis_outdated(s))
        }),
        unattended_apt: observed.is_some_and(|s| s.apt_auto_upgrades_disabled == Some(false)),
        fleet_root_ca,
        hub_key,
        hub_url,
        firewall,
        ..Plan::default()
    };
    for role in ROLES
        .iter()
        .filter(|r| desired.roles.iter().any(|d| d == *r))
    {
        if AGENT_ANNOUNCED_ROLES.contains(role)
            && !desired.agent_roles.knows(role)
            && !reported.is_some_and(|state| state.roles.contains_key(*role))
        {
            out.held.push((*role).to_string());
            continue;
        }
        let in_sync = observed
            .filter(|s| desired.role_matches(role, s))
            .and_then(|s| s.roles.get(*role))
            .is_some_and(|r| r.in_sync());
        if in_sync {
            out.unchanged.push(format!("role:{role}"));
        } else {
            out.roles.push((*role).to_string());
        }
    }
    for wanted in &desired.tools {
        let tool = &wanted.spec;
        let actual = wanted.observe(observed, agent);
        if let Some(version) = actual.version.filter(|_| actual.matches) {
            out.unchanged
                .push(format!("tool:{}/{}", tool.manager, tool.package));
            if !wanted.is_agent() {
                out.met_tools.push(MetTool {
                    id: wanted.id,
                    version: version.to_owned(),
                });
            }
        } else {
            out.tools.push(PlannedTool {
                id: wanted.id,
                manager: tool.manager.clone(),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use orbit_proto::state::BrokerObservation;

    use super::*;
    use orbit_proto::state::RoleState;
    use std::collections::BTreeMap;

    fn items(desired: &Desired, observed: Option<&NodeState>) -> Vec<Item> {
        compare_items(desired, observed, None, desired.transport_ports, false)
    }

    fn role(in_sync: bool) -> RoleState {
        RoleState {
            planned: "p".into(),
            applied: Some(if in_sync { "p" } else { "q" }.into()),
            drift: vec![],
        }
    }

    /// An `app-dev` node is in sync only once it switched to the fleet's Mailpit, and only an agent that can switch is
    /// asked to.
    #[test]
    fn a_new_mail_holder_converges_app_dev_until_the_node_switched() {
        let known = |roles: &[&str]| KnownRoles {
            known_roles: Some(roles.iter().map(|&r| r.to_owned()).collect()),
            ..KnownRoles::default()
        };
        let mut desired = Desired {
            roles: vec!["app-dev".into(), "database".into()],
            agent_roles: known(orbit_proto::ROLES),
            ..Default::default()
        };
        let mut state = observed();
        state.roles = BTreeMap::from([
            ("app-dev".into(), role(true)),
            ("database".into(), role(true)),
        ]);
        let work = |desired: &Desired, state: &NodeState| plan(desired, Some(state), None, false);
        assert!(work(&desired, &state).is_empty(), "no holder: untouched");

        desired.mail = crate::development_mail::at("10.44.0.17");
        assert_eq!(work(&desired, &state).roles, ["app-dev"]);
        state.development_mail = Some("10.44.0.17:1025".into());
        assert!(work(&desired, &state).is_empty(), "switched");
        desired.mail = crate::development_mail::at("10.44.0.21");
        assert_eq!(work(&desired, &state).roles, ["app-dev"], "reassigned");
        desired.agent_roles = known(&["app-dev", "database"]);
        assert!(work(&desired, &state).is_empty(), "an older agent");

        // Such an agent does not get the new role either.
        desired.roles.push("mail-dev".into());
        assert_eq!(work(&desired, &state).held, ["mail-dev"]);
    }

    #[test]
    fn a_machine_holding_another_provider_set_gets_the_approved_one() {
        use orbit_proto::provider_cli::{INSTALL_FAILED, Report};
        let approved = orbit_proto::provider_cli::ApprovedSet::core();
        let desired = Desired {
            roles: vec!["app-dev".into(), "database".into()],
            provider_clis: Some(approved.clone()),
            ..Default::default()
        };
        let mut state = observed();
        state.roles = BTreeMap::from([
            ("app-dev".into(), role(true)),
            ("database".into(), role(true)),
        ]);
        // An Agent that reports no provider CLIs predates the approved set: nothing to compare.
        assert!(plan(&desired, Some(&state), None, false).is_empty());

        // An earlier set (a rollback, or a machine that never heard from the Hub) converges the app roles only.
        let mut earlier = approved.clone();
        earlier.claude.version = "0.0.1".into();
        for held in [None, Some(earlier.digest())] {
            state.provider_clis = Some(Report {
                approved: held,
                held: None,
                ..Report::default()
            });
            let work = plan(&desired, Some(&state), None, false);
            assert_eq!(work.roles, ["app-dev"]);
            assert!(!work.provider_cli);
        }
        let current = Report {
            approved: Some(approved.digest()),
            held: None,
            active: approved.versions(),
            failed: None,
            host: None,
        };
        state.provider_clis = Some(current.clone());
        assert!(plan(&desired, Some(&state), None, false).is_empty());
        let item = |state: &NodeState| {
            items(&desired, Some(state))
                .into_iter()
                .find(|item| item.resource == "provider_clis")
                .unwrap()
        };
        assert!(item(&state).matches);

        // A failed activation is visible on the machine, never as current, and leaves its roles in sync.
        state.provider_clis = Some(Report {
            failed: Some(INSTALL_FAILED.into()),
            ..current
        });
        let failed = item(&state);
        assert_eq!(
            (failed.observed.as_deref(), failed.matches),
            (Some("failed"), false)
        );
        assert_eq!(failed.drift, [INSTALL_FAILED]);
        assert!(plan(&desired, Some(&state), None, false).roles.is_empty());

        // A standalone host Conn service holding another set gets provider work without roles.
        let host_only = Desired {
            provider_clis: Some(approved),
            ..Default::default()
        };
        state.roles.clear();
        // It runs outside the Conn Server release tree, so the Conn Server observation names no host.
        state.provider_clis = Some(Report {
            approved: Some(earlier.digest()),
            held: None,
            host: Some(orbit_proto::provider_cli::HostUse::Managed),
            ..Report::default()
        });
        assert!(plan(&host_only, Some(&state), None, false).provider_cli);
        // Without a service of its own the machine has nothing to refresh, so no such order goes out.
        state.provider_clis.as_mut().unwrap().host = None;
        assert!(!plan(&host_only, Some(&state), None, false).provider_cli);
    }

    #[test]
    fn app_download_drift_alone_dispatches_one_ordinary_order_without_provider_work() {
        for app in ["app-dev", "app-prod"] {
            let desired = Desired {
                roles: vec![app.into()],
                ..Default::default()
            };
            let mut state = observed();
            state.roles = BTreeMap::from([(app.into(), role(true))]);
            state
                .roles
                .get_mut(app)
                .unwrap()
                .drift
                .push("reclaim runtime downloads".into());
            let work = plan(&desired, Some(&state), None, false);
            assert!(work.has_node_work());
            assert_eq!(work.roles, [app]);
            assert!(!work.provider_cli);

            state.roles.get_mut(app).unwrap().drift.clear();
            assert!(plan(&desired, Some(&state), None, false).is_empty());
        }
    }

    #[test]
    fn host_conn_server_rollout_plans_independent_host_and_instance_work() {
        use orbit_proto::conn_server::{
            ConnServerInstall, ConnServerObservation, HostConnServerObservation,
            HostConnServerOutcome as H,
        };
        let mut state = observed();
        state.roles.clear();
        let mut wanted = Desired {
            host_conn_server: Some("new".into()),
            conn_server: Some("target".into()),
            ..Default::default()
        };
        let report = |active: &str, outcome| ConnServerObservation {
            host: Some(HostConnServerObservation {
                active: Some(active.into()),
                healthy: true,
                outcome,
            }),
            problem: None,
            provider_cli_pending: false,
            install: ConnServerInstall::Current,
            active: Some("new".into()),
            instances: BTreeMap::new(),
        };
        assert!(plan(&wanted, None, None, false).is_empty());
        assert!(plan(&wanted, Some(&state), None, false).is_empty());
        for outcome in [H::Unknown, H::Unverified, H::Inactive, H::Ready] {
            state.conn_server_observation = Some(report("new", outcome));
            assert!(plan(&wanted, Some(&state), None, false).is_empty());
        }
        for outcome in [H::Ready, H::Deferred, H::Failed] {
            state.conn_server_observation = Some(report("old", outcome));
            let work = plan(&wanted, Some(&state), None, false);
            assert!(work.has_node_work() && work.host_conn_server && work.roles.is_empty());
        }
        wanted.roles.push("app-dev".into());
        state.roles.insert("app-dev".into(), role(true));
        for (host, runtime, update_host, update_app) in [
            ("old", "target", true, false),
            ("new", "old", false, true),
            ("old", "old", true, true),
            ("new", "target", false, false),
        ] {
            state.conn_server_observation = Some(report(host, H::Ready));
            state.conn_server = Some(runtime.into());
            let work = plan(&wanted, Some(&state), None, false);
            assert_eq!(work.host_conn_server, update_host);
            assert_eq!(!work.roles.is_empty(), update_app);
        }
        state.conn_server_observation.as_mut().unwrap().host = None;
        state.conn_server = None;
        let work = plan(&wanted, Some(&state), None, false);
        assert_eq!(work.roles, ["app-dev"]);
        assert!(!work.host_conn_server);
    }

    #[test]
    fn host_conn_server_rollout_newly_actionable_report_and_pending_reload_are_independent() {
        let mut state = observed();
        state.roles.clear();
        let wanted = Desired {
            host_conn_server: Some("new".into()),
            ..Default::default()
        };
        let report = |outcome: &str, healthy: bool, pending: bool| {
            let mut s = state.clone();
            s.conn_server_observation = Some(
                serde_json::from_value(serde_json::json!({
                    "install":"missing", "provider_cli_pending":pending,
                    "host":{"active":"old","healthy":healthy,"outcome":outcome}
                }))
                .unwrap(),
            );
            s
        };
        let inactive = report("inactive", false, false);
        let unknown = report("unknown", false, false);
        let reload = report("unknown", false, true);
        let ready = report("ready", true, false);
        for before in [&state, &inactive, &unknown, &reload] {
            assert!(host_conn_server_wake(Some(before), &ready));
        }
        assert!(!host_conn_server_wake(Some(&ready), &ready));
        assert!(!host_conn_server_wake(Some(&state), &unknown));
        assert!(host_conn_server_wake(Some(&unknown), &reload));
        assert!(!host_conn_server_wake(Some(&reload), &reload));
        let repair = plan(&wanted, Some(&reload), None, false);
        assert!(repair.provider_cli && repair.has_node_work() && !repair.host_conn_server);
        assert!(plan(&wanted, Some(&ready), None, false).host_conn_server);
    }

    #[test]
    fn provider_cli_host_dispatches_only_pending_nodes_without_roles() {
        let mut state = observed();
        let wanted = Desired::default();
        for pending in [false, true, false] {
            state.conn_server_observation = Some(orbit_proto::conn_server::ConnServerObservation {
                host: None,
                problem: None,
                provider_cli_pending: pending,
                install: orbit_proto::conn_server::ConnServerInstall::Missing,
                active: None,
                instances: BTreeMap::new(),
            });
            let work = plan(&wanted, Some(&state), None, false);
            assert_eq!(work.has_node_work(), pending);
            assert!(work.roles.is_empty() && work.tools.is_empty());
        }
    }

    fn observed() -> NodeState {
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
            instance_power: Default::default(),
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
            node: "n1".into(),
            observed_at: Utc::now(),
            tool_names: BTreeMap::new(),
            tool_updates: BTreeMap::new(),
            tool_updates_checked_at: None,
            packages: Default::default(),
            roles: BTreeMap::from([
                ("websocket".into(), role(true)),
                ("database".into(), role(false)),
            ]),
            tools: BTreeMap::from([("apt".into(), BTreeMap::from([("jq".into(), "1.7".into())]))]),
            settings: "s".into(),
            role_settings: Some(orbit_proto::RoleSettings::default().digest()),
            pki: None,
            runtimes: None,
            development_mail: None,
            conn_server: None,
            conn_server_observation: None,
            bridge_address: None,
            apt_repositories: Default::default(),
            firewall: None,
            reserved: BTreeMap::new(),
            extra_capabilities: Vec::new(),
            apple_signing_team_id: None,
            apple_signing_targets: Vec::new(),
            app_install_targets: Vec::new(),
            ios_delivery_targets: Default::default(),
        }
    }

    fn tool(package: &str, version: Option<&str>) -> WantedTool {
        WantedTool {
            id: if package == "jq" { 1 } else { 2 },
            spec: DesiredTool {
                manager: "apt".into(),
                package: package.into(),
                desired_version: version.map(Into::into),
                version_constraint: None,
            },
            owned: true,
            binary_sha256: None,
        }
    }

    fn desired() -> Desired {
        Desired {
            roles: vec!["websocket".into(), "database".into(), "app-dev".into()],
            tools: vec![tool("jq", Some("1.7")), tool("ripgrep", None)],
            ..Default::default()
        }
    }

    #[test]
    fn dns_waits_until_the_agent_says_it_knows_the_role() {
        let desired = Desired {
            roles: vec!["vpn".into(), "dns".into()],
            ..Default::default()
        };
        // An agent from before `dns` announces no `known_roles` and reports only `vpn`: `dns` is held back, `vpn`
        // work still goes out.
        let mut state = observed();
        state.roles = BTreeMap::from([("vpn".into(), role(false))]);
        for full in [false, true] {
            let p = plan(&desired, Some(&state), None, full);
            assert_eq!(p.roles, ["vpn"], "full={full}");
            assert_eq!(p.held, ["dns"], "full={full}");
        }
        // Without a report nothing proves the agent knows `dns`.
        let p = plan(&desired, None, None, false);
        assert_eq!(p.roles, ["vpn"]);
        assert_eq!(p.held, ["dns"]);
        // An agent that says it knows `dns` gets it though only `vpn` is installed: the adopted hub.
        let knowing = Desired {
            agent_roles: KnownRoles {
                known_roles: Some(vec!["vpn".into(), "dns".into()]),
                capabilities: Vec::new(),
                apple_signing_team_id: None,
                apple_signing_targets: Vec::new(),
                app_install_targets: Vec::new(),
                ios_delivery_targets: Default::default(),
            },
            ..desired.clone()
        };
        for full in [false, true] {
            let p = plan(&knowing, Some(&state), None, full);
            assert_eq!(p.roles, ["vpn", "dns"], "full={full}");
            assert!(p.held.is_empty(), "full={full}");
        }
        // An agent that reports `dns` installed gets it like any role, also on a full converge.
        state.roles.insert("dns".into(), role(false));
        assert_eq!(
            plan(&desired, Some(&state), None, false).roles,
            ["vpn", "dns"]
        );
        assert_eq!(
            plan(&desired, Some(&state), None, true).roles,
            ["vpn", "dns"]
        );
        state.roles.insert("dns".into(), role(true));
        let p = plan(&desired, Some(&state), None, false);
        assert_eq!(p.roles, ["vpn"]);
        assert!(p.held.is_empty());
        assert!(p.unchanged.contains(&"role:dns".to_owned()));
    }

    #[test]
    fn firewall_mode_drift_or_changed_ports_schedule_converge_without_roles() {
        use std::num::NonZeroU16;

        use orbit_proto::firewall::PolicyMode;

        let ports = TransportPorts::bootstrap(NonZeroU16::new(4253).unwrap());
        let desired = Desired {
            transport_ports: Some(ports),
            ..Default::default()
        };
        let mut state = observed();
        state.roles.clear();
        let healthy = FirewallState {
            mode: PolicyMode::Enforce,
            detected_mode: Some(PolicyMode::Enforce),
            transport_ports: Some(ports),
            in_sync: Some(true),
            unconfirmed: None,
            emergency_open: None,
            unsettled: Default::default(),
            revoking: false,
            ssh_ports: None,
            boot: Some(BootUnitState::Enabled.into()),
            access: None,
            switch: None,
            retirement: None,
            wireguard_listen_port: None,
            applied: None,
        };
        state.firewall = Some(healthy.clone());
        assert!(plan(&desired, Some(&state), None, false).is_empty());

        state.firewall = Some(FirewallState {
            detected_mode: Some(PolicyMode::Coexist),
            ..healthy.clone()
        });
        let drift = items(&desired, Some(&state));
        assert_eq!(drift[0].family, "firewall");
        assert_eq!(drift[0].expected, "coexist");
        assert_eq!(drift[0].observed.as_deref(), Some("enforce"));
        assert_eq!(drift[0].drift, ["firewall.mode_mismatch"]);
        assert!(plan(&desired, Some(&state), None, false).firewall);

        state.firewall = Some(FirewallState {
            transport_ports: Some(TransportPorts::bootstrap(NonZeroU16::new(4254).unwrap())),
            ..healthy.clone()
        });
        let work = plan(&desired, Some(&state), None, false);
        assert!(work.firewall);
        assert!(work.roles.is_empty());
    }

    #[test]
    fn an_unconfirmed_table_and_an_emergency_opening_show_as_drift() {
        use orbit_proto::firewall::{EmergencyOpen, PolicyMode};

        let healthy = FirewallState {
            mode: PolicyMode::Enforce,
            detected_mode: Some(PolicyMode::Enforce),
            transport_ports: None,
            in_sync: Some(true),
            unconfirmed: None,
            emergency_open: None,
            unsettled: Default::default(),
            revoking: false,
            ssh_ports: None,
            boot: Some(BootUnitState::Enabled.into()),
            access: None,
            switch: None,
            retirement: None,
            wireguard_listen_port: None,
            applied: None,
        };
        let shown = |firewall: FirewallState| {
            let item = firewall_item(&firewall, None, None);
            assert!(!item.matches && !item.unverifiable);
            item.drift
        };
        for (unconfirmed, in_sync) in [
            (Unconfirmed::Untried, true),
            (Unconfirmed::Waiting, false),
            (Unconfirmed::Reverted, true),
        ] {
            let drift = shown(FirewallState {
                unconfirmed: Some(unconfirmed),
                in_sync: Some(in_sync),
                ..healthy.clone()
            });
            assert_eq!(drift, ["firewall.unconfirmed"], "{unconfirmed:?}");
        }
        let open = FirewallState {
            emergency_open: Some(EmergencyOpen {
                until: Some(chrono::Utc::now()),
            }),
            ..healthy.clone()
        };
        assert_eq!(shown(open.clone()), ["firewall.emergency_open"]);
        let revoking = FirewallState {
            revoking: true,
            ..healthy.clone()
        };
        assert_eq!(shown(revoking), ["firewall.revoking"]);
        // Only `ufw` that does not come back needs somebody. A retirement on its way, or one that ended, is no drift.
        let retiring = |phase, code: Option<&str>| FirewallState {
            retirement: Some(orbit_proto::firewall::switch::Retirement {
                order: "ufw-retire-1".into(),
                candidate: Applied {
                    revision: 5,
                    digest: "ab".repeat(32).parse().unwrap(),
                },
                phase,
                failure: code.map(|code| orbit_proto::firewall::switch::Failure {
                    code: code.into(),
                    reason: "synthetic".into(),
                }),
            }),
            ..healthy.clone()
        };
        let stuck = retiring(Phase::Pending, Some(UFW_RESTORE_FAILED));
        assert_eq!(shown(stuck), ["firewall.ufw_restore_failed"]);
        for quiet in [
            retiring(Phase::Pending, None),
            retiring(Phase::Confirmed, None),
            retiring(Phase::Reverted, Some(UFW_RESTORE_FAILED)),
        ] {
            assert!(firewall_item(&quiet, None, None).matches, "{quiet:?}");
        }
        // A converge tries an unconfirmed table again. Only its time or the console ends an opening.
        assert!(!open.needs_reconcile());
    }

    /// `node:show` says what is wrong with the unit, also for an agent from before it. None of it asks for a converge.
    #[test]
    fn a_node_that_boots_without_its_firewall_shows_as_drift_and_asks_for_no_converge() {
        use std::num::NonZeroU16;

        use orbit_proto::firewall::BootUnit;

        let ports = TransportPorts::bootstrap(NonZeroU16::new(4253).unwrap());
        let desired = Desired {
            transport_ports: Some(ports),
            ..Default::default()
        };
        // An agent from before the unit reports only this.
        let earlier: FirewallState = serde_json::from_value(serde_json::json!({
            "mode": "enforce", "detected_mode": "enforce", "transport_ports": ports, "in_sync": true
        }))
        .unwrap();
        let mut state = observed();
        state.roles.clear();
        let mut check = |mode, boot: Option<BootUnit>| {
            let firewall = FirewallState {
                mode,
                detected_mode: Some(mode),
                boot,
                ..earlier.clone()
            };
            assert!(!firewall.needs_reconcile());
            state.firewall = Some(firewall);
            assert!(plan(&desired, Some(&state), None, false).is_empty());
            let [item] = items(&desired, Some(&state)).try_into().unwrap();
            assert_eq!((item.family, item.resource.as_str()), ("firewall", "host"));
            assert_eq!(item.matches, item.drift.is_empty());
            (item.drift, item.unverifiable)
        };
        let failed = |state| {
            let failure = Some("firewall.store_failed: synthetic".into());
            Some(BootUnit { state, failure })
        };
        use BootUnitState::{Disabled, Enabled, Missing, Unknown};
        for (boot, drift, unverifiable) in [
            (Some(Enabled.into()), &[][..], false),
            (None, &["firewall.boot_unit_missing"], false),
            (Some(Missing.into()), &["firewall.boot_unit_missing"], false),
            (
                Some(Disabled.into()),
                &["firewall.boot_unit_disabled"],
                false,
            ),
            (failed(Enabled), &["firewall.boot_unit_failed"], false),
            (
                failed(Disabled),
                &["firewall.boot_unit_disabled", "firewall.boot_unit_failed"],
                false,
            ),
            // The Hub cannot tell, which is no drift by itself.
            (Some(Unknown.into()), &["firewall.boot_unit_unknown"], true),
            (
                failed(Unknown),
                &["firewall.boot_unit_failed", "firewall.boot_unit_unknown"],
                false,
            ),
        ] {
            let shown = check(PolicyMode::Enforce, boot.clone());
            assert_eq!(shown.0, drift, "{boot:?}");
            assert_eq!(shown.1, unverifiable, "{boot:?}");
            assert_eq!(
                check(PolicyMode::Coexist, boot),
                (Vec::new(), false),
                "a shared host needs no unit"
            );
        }
    }

    #[test]
    fn a_node_on_an_older_revision_is_not_in_sync() {
        use std::num::NonZeroU16;

        use orbit_proto::firewall::{PolicyMode, Snapshot};

        let ports = TransportPorts::bootstrap(NonZeroU16::new(4253).unwrap());
        let snapshot = |revision| Snapshot::new(revision, Vec::new(), ports, Vec::new()).applied();
        let mut state = observed();
        state.roles.clear();
        // Its own table matches what it holds, whatever the Hub wants.
        let mut check = |applied, wanted, capable: bool, stale: bool| {
            let desired = Desired {
                transport_ports: Some(ports),
                firewall: wanted,
                firewall_stale: stale,
                agent_roles: KnownRoles {
                    capabilities: capable
                        .then(|| orbit_proto::FIREWALL_SNAPSHOT_CAPABILITY.to_owned())
                        .into_iter()
                        .collect(),
                    ..Default::default()
                },
                ..Default::default()
            };
            state.firewall = Some(FirewallState {
                mode: PolicyMode::Enforce,
                detected_mode: Some(PolicyMode::Enforce),
                transport_ports: Some(ports),
                in_sync: Some(true),
                unconfirmed: None,
                emergency_open: None,
                unsettled: Default::default(),
                revoking: false,
                ssh_ports: None,
                boot: Some(BootUnitState::Enabled.into()),
                access: None,
                switch: None,
                retirement: None,
                wireguard_listen_port: None,
                applied,
            });
            let shown = compare_items(&desired, Some(&state), None, None, capable);
            let [item] = shown.try_into().unwrap();
            (
                item.matches,
                item.drift,
                plan(&desired, Some(&state), None, false).firewall,
            )
        };
        let drifts = |code: &str| (false, vec![code.to_owned()], true);
        let in_sync = (true, Vec::new(), false);
        assert_eq!(
            check(Some(snapshot(4)), Some(snapshot(4)), true, false),
            in_sync
        );
        // The Hub wants other content by now, though it has numbered none yet.
        assert_eq!(
            check(Some(snapshot(4)), Some(snapshot(4)), true, true),
            drifts("firewall.revision_mismatch")
        );
        for (applied, wanted) in [
            (Some(snapshot(3)), Some(snapshot(4))),
            (None, Some(snapshot(4))),
            (None, None),
        ] {
            assert_eq!(
                check(applied, wanted, true, false),
                drifts("firewall.revision_mismatch")
            );
        }
        // A Hub restored from a backup.
        for wanted in [Some(snapshot(4)), None] {
            assert_eq!(
                check(Some(snapshot(5)), wanted, true, false),
                drifts("firewall.revision_conflict")
            );
        }
        // An agent from before snapshots is compared by its table and ports.
        assert_eq!(check(None, None, false, false), in_sync);
    }

    /// An agent from before the bulk lane reports its ports without that one: it is in sync, not adrift for good.
    #[test]
    fn an_agent_that_knows_no_bulk_port_plans_no_converge() {
        use std::num::NonZeroU16;

        use orbit_proto::firewall::{BULK_PEER_PORT, PolicyMode};

        let ports = TransportPorts {
            bulk: Some(BULK_PEER_PORT),
            ..TransportPorts::bootstrap(NonZeroU16::new(4253).unwrap())
        };
        let desired = Desired {
            transport_ports: Some(ports),
            ..Default::default()
        };
        let mut state = observed();
        state.roles.clear();
        for (reported, in_sync) in [
            (ports, true),
            (
                TransportPorts {
                    bulk: None,
                    ..ports
                },
                true,
            ),
            (
                TransportPorts {
                    bulk: NonZeroU16::new(4470),
                    ..ports
                },
                false,
            ),
        ] {
            state.firewall = Some(FirewallState {
                mode: PolicyMode::Enforce,
                detected_mode: Some(PolicyMode::Enforce),
                transport_ports: Some(reported),
                in_sync: Some(true),
                unconfirmed: None,
                emergency_open: None,
                unsettled: Default::default(),
                revoking: false,
                ssh_ports: None,
                boot: Some(BootUnitState::Enabled.into()),
                access: None,
                switch: None,
                retirement: None,
                wireguard_listen_port: None,
                applied: None,
            });
            assert_eq!(
                plan(&desired, Some(&state), None, false).is_empty(),
                in_sync,
                "{reported:?}"
            );
            assert_eq!(
                items(&desired, Some(&state))[0].matches,
                in_sync,
                "{reported:?}"
            );
        }
    }

    #[test]
    fn an_unpinned_hub_key_plans_work_only_for_an_agent_that_pins_it() {
        let (key, other) = ("A".repeat(43), "B".repeat(43));
        let mut desired = Desired {
            hub_key: Some(key.clone()),
            ..Default::default()
        };
        let mut state = observed();
        state.roles.clear();
        let mut agent = crate::presence::test_agent_state("seal".into());
        // An agent from before the pin gets no order for it, however often the node converges.
        assert!(plan(&desired, Some(&state), Some(&agent), false).is_empty());

        desired.agent_roles.capabilities = vec![orbit_proto::HUB_KEY_PIN_CAPABILITY.into()];
        for (pinned, due) in [(None, true), (Some(other), true), (Some(key), false)] {
            agent.hub_public_key = pinned;
            let work = plan(&desired, Some(&state), Some(&agent), false);
            assert_eq!(
                (work.hub_key, work.has_node_work(), work.is_empty()),
                (due, due, !due)
            );
            assert!(work.roles.is_empty() && work.tools.is_empty());
        }
        // Nothing is known of an agent that is not online.
        assert!(plan(&desired, Some(&state), None, false).is_empty());
    }

    #[test]
    fn a_hub_url_plans_work_only_for_an_agent_that_takes_it_until_it_reports_it() {
        const URL: &str = "https://hub.example.com:8443";
        let mut desired = Desired {
            hub_url: Some(URL.into()),
            ..Default::default()
        };
        let mut state = observed();
        state.roles.clear();
        let mut agent = crate::presence::test_agent_state("seal".into());
        desired.agent_roles.capabilities = orbit_proto::CAPABILITIES
            .iter()
            .map(|&c| c.to_owned())
            .collect();
        for full in [false, true] {
            let work = plan(&desired, Some(&state), Some(&agent), full);
            assert!(!work.hub_url && !work.has_node_work(), "{work:?}");
        }

        desired.agent_roles.capabilities = vec![orbit_proto::HUB_URL_CAPABILITY.into()];
        for (kept, due) in [
            (None, true),
            (Some("https://hub.example.com"), true),
            (Some(URL), false),
        ] {
            agent.hub_url = kept.map(str::to_owned);
            let work = plan(&desired, Some(&state), Some(&agent), false);
            assert_eq!(
                (work.hub_url, work.has_node_work(), work.is_empty()),
                (due, due, !due)
            );
            assert!(work.roles.is_empty() && work.tools.is_empty() && !work.hub_key);
        }
        agent.hub_url = None;
        assert!(plan(&desired, Some(&state), None, false).is_empty());
        // A Hub that is told no origin asks for none.
        desired.hub_url = None;
        assert!(plan(&desired, Some(&state), Some(&agent), false).is_empty());
    }

    #[test]
    fn fleet_root_ca_plans_work_without_roles_only_when_the_agent_reports_it() {
        let pem = "Fleet Root CA PEM";
        let expected = orbit_proto::pki::sha256_hex(pem.as_bytes());
        let desired = Desired {
            fleet_root_ca: Some(pem.into()),
            ..Default::default()
        };
        let mut state = observed();
        state.roles.clear();

        assert!(items(&desired, Some(&state)).is_empty());
        assert!(plan(&desired, Some(&state), None, false).is_empty());
        assert!(plan(&desired, Some(&state), None, true).is_empty());
        assert!(plan(&desired, None, None, true).is_empty());

        for actual in ["missing", "old certificate digest", &expected] {
            state.fleet_root_ca_sha256 = Some(actual.into());
            let item = &items(&desired, Some(&state))[0];
            assert_eq!(item.family, "host");
            assert_eq!(item.resource, "fleet_root_ca");
            assert_eq!(item.expected, expected);
            assert_eq!(item.observed.as_deref(), Some(actual));
            assert_eq!(item.matches, actual == expected);
            assert!(!item.unverifiable);

            let work = plan(&desired, Some(&state), None, false);
            assert!(work.roles.is_empty());
            assert_eq!(work.is_empty(), item.matches);
            assert_eq!(
                work.fleet_root_ca.as_deref(),
                (!item.matches).then_some(pem)
            );
            let full = plan(&desired, Some(&state), None, true);
            assert_eq!(full.fleet_root_ca.as_deref(), Some(pem));
        }

        assert!(items(&Desired::default(), Some(&state)).is_empty());
        assert!(plan(&Desired::default(), Some(&state), None, true).is_empty());
    }

    #[test]
    fn only_items_that_differ_get_work() {
        let p = plan(&desired(), Some(&observed()), None, false);
        // database drifted, app-dev is not installed; both in ROLES order.
        assert_eq!(p.roles, ["app-dev", "database"]);
        assert_eq!(
            p.tools,
            [PlannedTool {
                id: 2,
                manager: "apt".into()
            }]
        );
        assert_eq!(
            p.met_tools,
            [MetTool {
                id: 1,
                version: "1.7".into()
            }]
        );
        assert_eq!(p.unchanged, ["role:websocket", "tool:apt/jq"]);
    }

    #[test]
    fn a_node_without_the_desired_pki_converges_its_roles() {
        let mut desired = Desired {
            roles: vec!["websocket".into()],
            pki: Some("new".into()),
            ..Default::default()
        };
        let mut state = observed();
        state.pki = Some("old".into());
        assert_eq!(
            plan(&desired, Some(&state), None, false).roles,
            ["websocket"]
        );
        assert!(!items(&desired, Some(&state))[0].matches);
        state.pki = Some("new".into());
        assert!(plan(&desired, Some(&state), None, false).is_empty());
        // A node that serves no sites is not compared.
        desired.pki = None;
        state.pki = None;
        assert!(plan(&desired, Some(&state), None, false).is_empty());
    }

    #[test]
    fn a_node_serving_other_runtimes_converges_its_app_roles_and_an_equal_set_does_not() {
        use orbit_proto::runtimes::{NodeRuntimes, Selection};
        let wanted = NodeRuntimes::serving(&[Selection {
            php: Some("8.5".into()),
            bun: Some(orbit_proto::runtimes::bun().default.into()),
        }]);
        let mut desired = Desired {
            roles: vec!["app-prod".into(), "websocket".into()],
            runtimes: Some(wanted.digest()),
            ..Default::default()
        };
        let mut state = observed();
        state.roles.insert("app-prod".into(), role(true));
        // An agent that serves another set drifts its app role, and only that role.
        state.runtimes = Some(NodeRuntimes::default().digest());
        let p = plan(&desired, Some(&state), None, false);
        assert_eq!(p.roles, ["app-prod"]);
        assert_eq!(p.unchanged, ["role:websocket"]);
        let items = items(&desired, Some(&state));
        let matches = |name: &str| items.iter().find(|i| i.resource == name).unwrap().matches;
        assert!(!matches("app-prod") && matches("websocket"));
        // An agent that reports no set predates versioned runtimes: converging cannot change it, so it does not drift.
        state.runtimes = None;
        assert!(plan(&desired, Some(&state), None, false).is_empty());
        // The same set, however it was summed, matches: no false drift.
        state.runtimes = Some(
            NodeRuntimes::serving(&[Selection {
                php: None,
                bun: Some(orbit_proto::runtimes::bun().default.into()),
            }])
            .digest(),
        );
        assert!(plan(&desired, Some(&state), None, false).is_empty());
        // A node without an app role is not compared.
        desired.runtimes = None;
        state.runtimes = None;
        assert!(plan(&desired, Some(&state), None, false).is_empty());
    }

    #[test]
    fn one_drifted_role_gets_its_work_and_matching_roles_get_no_order() {
        // Every role in sync: an unrelated promotion, or a carried artifact at an older revision that the node already
        // runs, changes no input a role compares, so the node gets no order at all.
        let desired = Desired {
            roles: ["hub", "app-prod", "database", "websocket", "nats"]
                .map(String::from)
                .to_vec(),
            ..Default::default()
        };
        let mut state = observed();
        state.roles = desired
            .roles
            .iter()
            .map(|r| (r.clone(), role(true)))
            .collect();
        let p = plan(&desired, Some(&state), None, false);
        assert!(p.is_empty() && !p.has_node_work());
        assert_eq!(p.unchanged.len(), desired.roles.len());

        // One role's own steps drift: only it is sent, every other role stays unchanged.
        state.roles.insert("database".into(), role(false));
        let p = plan(&desired, Some(&state), None, false);
        assert_eq!(p.roles, ["database"]);
        assert_eq!(
            p.unchanged,
            ["role:hub", "role:app-prod", "role:websocket", "role:nats"]
        );
        assert!(!p.firewall && !p.unattended_apt && p.fleet_root_ca.is_none());

        // Once it reports in sync again, a second pass sends nothing.
        state.roles.insert("database".into(), role(true));
        assert!(!plan(&desired, Some(&state), None, false).has_node_work());
    }

    #[test]
    fn a_node_that_matches_needs_no_work() {
        let desired = Desired {
            roles: vec!["websocket".into()],
            tools: vec![tool("jq", None)],
            ..Default::default()
        };
        let p = plan(&desired, Some(&observed()), None, false);
        assert!(p.is_empty());
        assert_eq!(p.unchanged, ["role:websocket", "tool:apt/jq"]);
    }

    #[test]
    fn without_a_state_or_with_full_everything_runs() {
        for p in [
            plan(&desired(), None, None, false),
            plan(&desired(), Some(&observed()), None, true),
        ] {
            assert_eq!(p.roles, ["app-dev", "database", "websocket"]);
            assert_eq!(p.tools.len(), 2);
            assert!(p.unchanged.is_empty());
        }
    }

    #[test]
    fn items_record_each_role_and_tool_with_what_was_seen() {
        let mut state = observed();
        state.roles.insert(
            "app-prod".into(),
            RoleState {
                planned: "p".into(),
                applied: None,
                drift: vec![],
            },
        );
        state.roles.get_mut("database").unwrap().applied = Some("p".into());
        state
            .roles
            .get_mut("database")
            .unwrap()
            .drift
            .push("service docker.service".into());
        let desired = Desired {
            roles: vec!["websocket".into(), "database".into(), "app-dev".into()],
            tools: vec![tool("jq", Some("1.8")), tool("ripgrep", None)],
            ..Default::default()
        };
        let items = items(&desired, Some(&state));
        let view: Vec<(&str, &str, &str, Option<&str>, bool)> = items
            .iter()
            .map(|i| {
                let seen = i.observed.as_deref();
                (
                    i.family,
                    i.resource.as_str(),
                    i.expected.as_str(),
                    seen,
                    i.matches,
                )
            })
            .collect();
        assert_eq!(
            view,
            [
                ("role", "app-dev", "in_sync", Some("absent"), false),
                ("role", "app-prod", "absent", Some("not_applied"), false),
                ("role", "database", "in_sync", Some("drifted"), false),
                ("role", "websocket", "in_sync", Some("in_sync"), true),
                ("tool", "apt/jq", "1.8", Some("1.7"), false),
                ("tool", "apt/ripgrep", "any", Some("absent"), false),
            ]
        );
        assert_eq!(items[2].drift, ["service docker.service"]);
        assert_eq!(health(Liveness::Online, &items), "drifted");
        assert_eq!(health(Liveness::NotSeen, &items), "offline");
    }

    #[test]
    fn without_a_fresh_report_items_are_unverifiable() {
        let desired = Desired {
            roles: vec!["websocket".into()],
            tools: vec![tool("jq", None)],
            ..Default::default()
        };
        let none = items(&desired, None);
        assert!(
            none.iter()
                .all(|i| i.unverifiable && !i.matches && i.observed.is_none())
        );
        assert_eq!(health(Liveness::Online, &none), "unverified");

        // A report without the Tool's manager cannot show that Tool.
        let mut state = observed();
        state.tools.clear();
        state.roles.remove("database");
        let desired = Desired {
            roles: vec!["websocket".into()],
            tools: vec![tool("jq", None)],
            ..Default::default()
        };
        let partial = items(&desired, Some(&state));
        assert!(partial[0].matches, "{partial:?}");
        assert!(partial[1].unverifiable);
        assert_eq!(health(Liveness::Online, &partial), "unverified");

        let healthy = items(
            &Desired {
                roles: vec!["websocket".into()],
                tools: vec![],
                ..Default::default()
            },
            Some(&observed()),
        );
        // database is reported but no longer wanted.
        assert_eq!(health(Liveness::Online, &healthy), "drifted");
        let mut only_ws = observed();
        only_ws.roles.remove("database");
        let healthy = items(
            &Desired {
                roles: vec!["websocket".into()],
                tools: vec![],
                ..Default::default()
            },
            Some(&only_ws),
        );
        assert_eq!(health(Liveness::Online, &healthy), "healthy");
    }

    #[test]
    fn kernel_changes_trigger_updates_and_keepalives_only_refresh_the_report() {
        let states = NodeStates::default();
        let now = Utc::now();
        let mut report = observed();
        report.kernel = Some(KernelObservation {
            running_release: Some("6.8.0-85-generic".into()),
            ..Default::default()
        });
        assert!(states.record(report.clone(), now));
        report.kernel.as_mut().unwrap().observed_at = Some(now.to_rfc3339());
        assert!(!states.record(report.clone(), now));
        assert_eq!(states.latest("n1").unwrap().kernel, report.kernel);
        report.kernel.as_mut().unwrap().installed_version = Some("6.8.0-86.87".into());
        assert!(states.record(report.clone(), now));
        report.reboot_required = true;
        assert!(states.record(report.clone(), now));
        let kernel = report.kernel.take();
        assert!(states.record(report.clone(), now));
        report.kernel = kernel;
        assert!(states.record(report.clone(), now));
        // An unchanged keepalive arriving much later emits no update.
        assert!(!states.record(report, now + TimeDelta::seconds(120)));
    }

    #[test]
    fn states_stay_current_past_75s() {
        let states = NodeStates::default();
        let now = Utc::now();
        let old = now - TimeDelta::minutes(10);
        states.record(observed(), old);
        assert!(states.latest("n1").is_some());
        assert!(states.reported("n1").is_some());
        assert!(states.newest("n1").is_some());
        assert!(states.latest("n2").is_none());
        assert!(states.reported("n2").is_none());
    }

    #[test]
    fn record_emits_for_roles_tools_firewall_vm_templates_instance_power_and_vm_observations_but_not_keepalive()
     {
        let states = NodeStates::default();
        let now = Utc::now();
        let mut report = observed();
        report.boot_id = Some(Uuid::new_v4());
        report.seq = 1;
        assert!(states.record(report.clone(), now), "first report emits");

        // Unchanged keepalive with newer timestamp and incremented seq emits nothing.
        let mut keepalive = report.clone();
        keepalive.observed_at = now + TimeDelta::minutes(5);
        keepalive.seq = 2;
        assert!(
            !states.record(keepalive.clone(), now + TimeDelta::minutes(5)),
            "unchanged keepalive must not emit"
        );

        // Roles change emits.
        let mut changed = keepalive.clone();
        changed.roles.insert("app-dev".into(), role(true));
        changed.seq = 3;
        assert!(states.record(changed.clone(), now + TimeDelta::minutes(6)));
        assert!(!states.record(changed.clone(), now + TimeDelta::minutes(7)));

        // Tools change emits.
        changed
            .tools
            .entry("apt".into())
            .or_default()
            .insert("ripgrep".into(), "14.1.0".into());
        changed.seq = 4;
        assert!(states.record(changed.clone(), now + TimeDelta::minutes(8)));
        assert!(!states.record(changed.clone(), now + TimeDelta::minutes(9)));

        // Firewall change emits.
        changed.firewall = Some(FirewallState {
            mode: orbit_proto::firewall::PolicyMode::Enforce,
            detected_mode: Some(orbit_proto::firewall::PolicyMode::Enforce),
            transport_ports: None,
            in_sync: Some(false),
            unconfirmed: None,
            emergency_open: None,
            unsettled: Default::default(),
            revoking: false,
            ssh_ports: None,
            boot: Some(BootUnitState::Enabled.into()),
            access: None,
            switch: None,
            retirement: None,
            wireguard_listen_port: None,
            applied: None,
        });
        changed.seq = 5;
        assert!(states.record(changed.clone(), now + TimeDelta::minutes(10)));
        assert!(!states.record(changed.clone(), now + TimeDelta::minutes(11)));

        // vm_templates change emits.
        changed.vm_templates = vec!["orbit-macos-base".into()];
        changed.seq = 6;
        assert!(states.record(changed.clone(), now + TimeDelta::minutes(12)));
        assert!(!states.record(changed.clone(), now + TimeDelta::minutes(13)));

        // running_vm_templates change emits.
        changed.running_vm_templates = vec!["studio-vm".into()];
        changed.seq = 7;
        assert!(states.record(changed.clone(), now + TimeDelta::minutes(14)));
        assert!(!states.record(changed.clone(), now + TimeDelta::minutes(15)));

        // instance_power change emits.
        changed
            .instance_power
            .insert(42, orbit_proto::PowerState::Asleep);
        changed.seq = 8;
        assert!(states.record(changed.clone(), now + TimeDelta::minutes(16)));
        assert!(!states.record(changed.clone(), now + TimeDelta::minutes(17)));

        // vm_observations changes emit, including an IP-only or readiness-only change.
        use orbit_proto::vm_link::{RemoteControlStatus, VmObservation};
        let mut vm = VmObservation {
            running: true,
            ip: None,
            remote_control: RemoteControlStatus::NotReady,
        };
        changed.vm_observations.insert(42, vm.clone());
        changed.seq = 8;
        assert!(states.record(changed.clone(), now + TimeDelta::minutes(16)));
        assert!(!states.record(changed.clone(), now + TimeDelta::minutes(17)));
        vm.ip = Some(std::net::Ipv4Addr::new(192, 168, 64, 5));
        changed.vm_observations.insert(42, vm.clone());
        assert!(states.record(changed.clone(), now + TimeDelta::minutes(18)));
        vm.remote_control = RemoteControlStatus::Ready;
        changed.vm_observations.insert(42, vm);
        assert!(states.record(changed.clone(), now + TimeDelta::minutes(19)));
        assert!(!states.record(changed, now + TimeDelta::minutes(20)));
    }

    #[test]
    fn devices_platform_changes_emit_once_each() {
        use orbit_proto::state::DevicePlatformStatus as Status;
        let states = NodeStates::default();
        let now = Utc::now();
        let mut report = observed();
        assert!(states.record(report.clone(), now));
        for status in [Status::Starting, Status::XcodeMissing, Status::Ready] {
            report.devices = Some(NodeDevices {
                ios: Some(status),
                android: Some(Status::AndroidSdkMissing),
            });
            assert!(states.record(report.clone(), now), "{status:?} emits");
            assert!(!states.record(report.clone(), now), "{status:?} repeats");
        }
        report.devices = None;
        assert!(states.record(report, now));
    }

    /// A converge receipt never hides the report that first shows its status to readers.
    #[test]
    fn devices_status_a_receipt_saw_first_still_emits_with_its_report() {
        use orbit_proto::state::{DevicePlatformStatus as Status, NodeRemoteControlStatus};
        let states = NodeStates::default();
        let start = Utc::now() - TimeDelta::minutes(1);
        let at = |seconds: i64| start + TimeDelta::seconds(seconds);
        let ios = |status| {
            Some(NodeDevices {
                ios: Some(status),
                android: None,
            })
        };
        let mut report = observed();
        report.observed_at = at(0);
        report.devices = ios(Status::Starting);
        assert!(states.record(report.clone(), at(0)));

        for (seconds, change) in [
            (10, (ios(Status::Ready), None)),
            (
                20,
                (ios(Status::Ready), Some(NodeRemoteControlStatus::Ready)),
            ),
        ] {
            (report.devices, report.remote_control) = change;
            report.observed_at = at(seconds);
            states.record_receipt(report.clone(), at(seconds));
            assert_ne!(
                states.reported("n1").map(|s| (s.devices, s.remote_control)),
                Some(change),
                "readers do not see the receipt"
            );
            report.observed_at = at(seconds + 1);
            report.seq += 1;
            assert!(states.record(report.clone(), at(seconds + 1)));
            report.observed_at = at(seconds + 2);
            report.seq += 1;
            assert!(
                !states.record(report.clone(), at(seconds + 2)),
                "a keepalive repeats nothing"
            );
        }
    }

    /// A managed Mac with `settings`.
    fn mac(settings: orbit_proto::RoleSettings) -> db::Node {
        db::Node {
            platform: "macos".into(),
            wireguard_ip: Some("10.44.0.9".into()),
            settings,
            ..managed_node()
        }
    }

    #[test]
    fn devices_platforms_follow_the_switch_and_presence() {
        use orbit_proto::state::DevicePlatformStatus as Status;
        let ready = NodeDevices {
            ios: Some(Status::Ready),
            android: None,
        };
        let mut report = observed();
        report.devices = Some(ready);
        let on = mac(orbit_proto::RoleSettings {
            devices: Some(true),
            ..Default::default()
        });
        assert_eq!(
            device_platforms(&on, Liveness::Online, Some(&report)),
            Some(ready)
        );
        // Lost presence wins over the last report, and over no report.
        for liveness in [Liveness::NotSeen, Liveness::Offline { since: None }] {
            for report in [Some(&report), None] {
                assert_eq!(
                    device_platforms(&on, liveness, report),
                    Some(NodeDevices::OFFLINE)
                );
            }
        }
        // Screen, or the agents permission, offers no device.
        let off = mac(orbit_proto::RoleSettings {
            remote_control: Some(true),
            devices_allow_agents: Some(true),
            ..Default::default()
        });
        assert_eq!(
            device_platforms(&off, Liveness::Online, Some(&report)),
            None
        );
    }

    /// Only direct grants count: Hub authority admits nobody, and a node reaches its own Terminal with a grant to itself.
    #[laravel::test(app = crate::testing::testing)]
    async fn terminal_order_holds_the_login_user_the_address_and_the_direct_grants(
        _app: laravel::Application,
    ) {
        use crate::testing::SERVING_NODE;
        crate::testing::record_serving().await;
        let now = Utc::now();
        for (name, ip) in [
            ("beast", "10.44.0.20"),
            ("phone", "10.44.0.30"),
            ("laptop", "10.44.0.9"),
            ("admin", "10.44.0.41"),
        ] {
            db::access::insert_operator_node(name, ip, "linux", now)
                .await
                .unwrap();
        }
        for (consumer, serving) in [
            ("phone", "beast"),
            ("laptop", "beast"),
            ("admin", SERVING_NODE),
            ("beast", "phone"),
        ] {
            db::access::add_grant(consumer, serving, now).await.unwrap();
        }
        let order = async |change: &dyn Fn(&mut db::Node)| {
            let mut node = db::get_node("beast").await.unwrap().unwrap();
            node.login_user = Some("nick".into());
            node.settings.remote_control_terminal = Some(true);
            change(&mut node);
            terminal_order(&node).await.unwrap()
        };
        let peers = |last: &[u8]| {
            let ip = |last: &u8| Ipv4Addr::new(10, 44, 0, *last);
            RemoteControlTerminalOrder::enabled(
                "nick",
                Ipv4Addr::new(10, 44, 0, 20),
                last.iter().map(ip),
            )
        };
        let on = order(&|_| {}).await;
        assert_eq!(on, peers(&[9, 30]));
        assert_eq!(on.validate(), Ok(()));
        db::access::add_grant("beast", "beast", now).await.unwrap();
        assert_eq!(order(&|_| {}).await, peers(&[9, 20, 30]));

        // Off needs neither account nor address, and one without them serves nobody.
        type Change<'a> = &'a dyn Fn(&mut db::Node);
        let changes: [Change<'_>; 5] = [
            &|n| n.settings.remote_control_terminal = Some(false),
            &|n| {
                n.settings.remote_control_terminal = None;
                (n.login_user, n.wireguard_ip) = (None, None);
            },
            &|n| n.login_user = None,
            &|n| n.wireguard_ip = None,
            &|n| n.wireguard_ip = Some("fd00::7".into()),
        ];
        for change in changes {
            assert_eq!(order(change).await, RemoteControlTerminalOrder::disabled());
        }
    }

    #[test]
    fn terminal_is_pending_only_for_an_able_agent_with_another_digest() {
        use NodeRemoteControlTerminalStatus as Status;
        let able = KnownRoles {
            capabilities: vec![orbit_proto::REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY.into()],
            ..KnownRoles::default()
        };
        let wanted = RemoteControlTerminalOrder::enabled("nick", Ipv4Addr::new(10, 44, 0, 2), []);
        let mut report = observed();
        for off in [None, Some(&report)] {
            assert!(terminal_pending(&wanted, off, &able), "no digest");
            let disabled = RemoteControlTerminalOrder::disabled();
            assert!(terminal_pending(&disabled, off, &able));
            assert!(!terminal_pending(&wanted, off, &KnownRoles::default()));
        }
        for status in [Status::Ready, Status::NotInstalled, Status::Failed] {
            report.remote_control_terminal = Some(status);
            report.remote_control_terminal_digest = Some(wanted.digest());
            assert!(!terminal_pending(&wanted, Some(&report), &able));
            report.remote_control_terminal_digest =
                Some(RemoteControlTerminalOrder::disabled().digest());
            assert!(terminal_pending(&wanted, Some(&report), &able));
        }
    }

    #[test]
    fn terminal_url_needs_an_online_ready_node_with_the_wanted_digest() {
        use NodeRemoteControlTerminalStatus as Status;
        let wanted = RemoteControlTerminalOrder::enabled("nick", Ipv4Addr::new(10, 44, 0, 2), []);
        let report = |status, digest| {
            let mut report = observed();
            report.remote_control_terminal = status;
            report.remote_control_terminal_digest = digest;
            report
        };
        let ready = report(Some(Status::Ready), Some(wanted.digest()));
        assert_eq!(
            rex_url(&wanted, Liveness::Online, Some(&ready)).as_deref(),
            Some("http://10.44.0.2:7297")
        );
        for away in [
            Liveness::Agentless,
            Liveness::NotSeen,
            Liveness::Offline { since: None },
        ] {
            assert_eq!(rex_url(&wanted, away, Some(&ready)), None);
        }
        assert_eq!(rex_url(&wanted, Liveness::Online, None), None);
        for status in [
            None,
            Some(Status::Off),
            Some(Status::Starting),
            Some(Status::NotInstalled),
            Some(Status::Failed),
        ] {
            let report = report(status, Some(wanted.digest()));
            assert_eq!(rex_url(&wanted, Liveness::Online, Some(&report)), None);
        }
        let off = RemoteControlTerminalOrder::disabled();
        for digest in [None, Some(off.digest())] {
            let report = report(Some(Status::Ready), digest);
            assert_eq!(rex_url(&wanted, Liveness::Online, Some(&report)), None);
        }
        let stopped = report(Some(Status::Ready), Some(off.digest()));
        assert_eq!(rex_url(&off, Liveness::Online, Some(&stopped)), None);
    }

    /// Readers see the Terminal of the last report alone, so the report after a receipt that said the same tells them.
    #[test]
    fn terminal_status_a_receipt_saw_first_still_emits_with_its_report() {
        let states = NodeStates::default();
        let start = Utc::now() - TimeDelta::minutes(1);
        let at = |seconds: i64| start + TimeDelta::seconds(seconds);
        let mut report = observed();
        report.observed_at = at(0);
        assert!(states.record(report.clone(), at(0)));
        for (seconds, digest) in [(10, "one"), (20, "two")] {
            report.remote_control_terminal = Some(NodeRemoteControlTerminalStatus::Ready);
            report.remote_control_terminal_digest = Some(digest.into());
            report.observed_at = at(seconds);
            states.record_receipt(report.clone(), at(seconds));
            for (later, changed) in [(1, true), (2, false)] {
                report.observed_at = at(seconds + later);
                report.seq += 1;
                assert_eq!(states.record(report.clone(), at(seconds + later)), changed);
            }
        }
    }

    /// An agent that carries out `devices.converge`.
    fn device_agent() -> KnownRoles {
        KnownRoles {
            capabilities: vec![orbit_proto::DEVICES_CONVERGE_CAPABILITY.into()],
            ..KnownRoles::default()
        }
    }

    /// The Hub's device order for `node`.
    fn device_order(node: &db::Node) -> Option<DevicesOrder> {
        crate::nats_auth::tests::keys().devices_order(node)
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn devices_and_screen_settings_are_pending_apart(_app: laravel::Application) {
        let screen = mac(orbit_proto::RoleSettings {
            remote_control: Some(true),
            ..Default::default()
        });
        let on = mac(orbit_proto::RoleSettings {
            devices: Some(true),
            devices_allow_agents: Some(true),
            ..screen.settings.clone()
        });
        let mut report = observed();
        report.role_settings = Some(screen.settings.digest());
        // Screen is applied and stays so, whatever the device switches do.
        for mac in [&screen, &on] {
            assert!(!mac_screen_pending(mac, Some(&report)));
        }
        let agent = device_agent();
        let pending = |node: &db::Node, report: Option<&NodeState>, agent: &KnownRoles| {
            mac_devices_pending(device_order(node).as_ref(), report, agent)
        };
        assert!(!pending(&screen, Some(&report), &agent));
        assert!(pending(&on, Some(&report), &agent));
        assert!(pending(&on, None, &agent));
        // An agent from before the order is asked for nothing it would refuse.
        assert!(!pending(&on, Some(&report), &KnownRoles::default()));
        report.device_settings = device_order(&on).map(|order| order.digest());
        assert!(!pending(&on, Some(&report), &agent));
        // Agents off alone is a device change, and still none for Screen.
        let closed = mac(orbit_proto::RoleSettings {
            devices_allow_agents: Some(false),
            ..on.settings.clone()
        });
        assert!(!mac_screen_pending(&closed, Some(&report)));
        assert!(pending(&closed, Some(&report), &agent));
        // So is a new address with the same switches.
        let at = |node: &db::Node, address: Option<&str>| db::Node {
            wireguard_ip: address.map(str::to_owned),
            ..node.clone()
        };
        let moved = at(&on, Some("10.44.0.19"));
        assert!(pending(&moved, Some(&report), &agent));
        // Switched off, the relay serves no address; switched on, it needs one.
        let off = mac(orbit_proto::RoleSettings {
            devices: Some(false),
            ..Default::default()
        });
        report.device_settings = device_order(&off).map(|order| order.digest());
        assert!(!pending(&at(&off, None), Some(&report), &agent));
        assert_eq!(device_order(&at(&on, None)), None);
        // Simulators alone never ask for Screen, and nobody configured the last Mac.
        let alone = mac(orbit_proto::RoleSettings {
            devices: Some(true),
            ..Default::default()
        });
        assert!(!mac_screen_pending(&alone, None));
        assert!(mac_screen_pending(&screen, None));
        assert!(!pending(&mac(Default::default()), None, &agent));
    }

    /// The record a converge leaves for `tool`.
    fn device_record(tool: &DeviceTool, at: DateTime<Utc>) -> db::tools::Tool {
        db::tools::Tool {
            id: 1,
            pinned: tool.version.is_some(),
            node: "n1".into(),
            manager: tool.manager.into(),
            package: tool.package.into(),
            display_name: None,
            desired_version: tool.version.map(str::to_owned),
            version_constraint: None,
            apt_repository_id: None,
            repository: None,
            release: None,
            status: "installed".into(),
            installed_version: Some(tool.version.unwrap_or("25.2.1").into()),
            previous_version: None,
            managed: true,
            observation: None,
            installed_at: None,
            delivery_attempts: 0,
            available_version: None,
            needs_quit: false,
            updates_checked_at: None,
            failed_operation: None,
            error_code: None,
            owned: true,
            for_devices: false,
            resting: false,
            confirmed_intent: None,
            created_at: at,
            updated_at: at,
        }
    }

    /// [`mac_pending`] of a Mac whose agent pinned the Hub's key.
    fn tools_pending(
        node: &db::Node,
        devices: Option<&DevicesOrder>,
        records: &[db::tools::Tool],
        report: &NodeState,
        known: &KnownRoles,
    ) -> bool {
        let mut agent = crate::presence::test_agent_state("seal".into());
        agent.hub_public_key = Some("KEY".into());
        let hub = HubFacts {
            key: "KEY",
            url: None,
        };
        mac_pending(
            node,
            hub,
            devices,
            records,
            Some(report),
            Some(&agent),
            known,
        )
    }

    /// Every Mac pins the Hub's key, also one nobody configured. Only an agent that says it can is asked to, until it
    /// reports that very key.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_mac_without_settings_is_pending_until_it_reports_the_hub_key(
        _app: laravel::Application,
    ) {
        let (key, other) = ("A".repeat(43), "B".repeat(43));
        let bare = mac(orbit_proto::RoleSettings::default());
        assert!(!bare.settings.configures_mac_host());
        let report = observed();
        let mut agent = crate::presence::test_agent_state("seal".into());
        let pending = |agent: Option<&AgentState>, known: &KnownRoles| {
            let hub = HubFacts {
                key: &key,
                url: None,
            };
            mac_pending(&bare, hub, None, &[], Some(&report), agent, known)
        };
        let former = KnownRoles {
            capabilities: vec![orbit_proto::PRESENT_NAMES_CAPABILITY.into()],
            ..Default::default()
        };
        let pins = KnownRoles {
            capabilities: vec![orbit_proto::HUB_KEY_PIN_CAPABILITY.into()],
            ..Default::default()
        };
        for (pinned, due) in [
            (None, true),
            (Some(other), true),
            (Some(key.clone()), false),
        ] {
            agent.hub_public_key = pinned;
            assert_eq!(pending(Some(&agent), &pins), due, "{agent:?}");
            assert!(!pending(Some(&agent), &former), "{agent:?}");
        }
        assert!(!pending(None, &pins), "nothing is known of its agent");
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn devices_tools_need_the_exact_pins_and_any_homebrew_node(_app: laravel::Application) {
        let on = mac(orbit_proto::RoleSettings {
            devices: Some(true),
            ..Default::default()
        });
        let mut report = observed();
        let order = device_order(&on);
        report.device_settings = order.as_ref().map(DevicesOrder::digest);
        let agent = device_agent();
        let before = report.observed_at - TimeDelta::seconds(1);
        let records = DEVICE_TOOLS.map(|tool| device_record(&tool, before));
        // The Mac's report covers each manager, so a missing or other version counts whatever the records say.
        for tool in &DEVICE_TOOLS {
            report.tools.entry(tool.manager.into()).or_default();
        }
        for tool in &DEVICE_TOOLS {
            assert!(
                tools_pending(&on, order.as_ref(), &records, &report, &agent),
                "without {tool:?}"
            );
            report.tools.entry(tool.manager.into()).or_default().insert(
                tool.package.into(),
                tool.version.unwrap_or("25.2.1").to_owned(),
            );
        }
        assert!(!tools_pending(
            &on,
            order.as_ref(),
            &records,
            &report,
            &agent
        ));
        let hub = DEVICE_TOOLS[1];
        report
            .tools
            .get_mut(hub.manager)
            .unwrap()
            .insert(hub.package.into(), "0.0.1".into());
        assert_eq!(device_tool_version(&hub, &records, Some(&report)), None);
        assert!(tools_pending(
            &on,
            order.as_ref(),
            &records,
            &report,
            &agent
        ));
        // Off needs no Tool.
        let off = mac(orbit_proto::RoleSettings {
            devices: Some(false),
            ..Default::default()
        });
        let order = device_order(&off);
        report.device_settings = order.as_ref().map(DevicesOrder::digest);
        assert!(!tools_pending(&off, order.as_ref(), &[], &report, &agent));
    }

    /// The right versions are not enough: a record another caller left would let nightly maintenance move them.
    #[laravel::test(app = crate::testing::testing)]
    async fn devices_tools_at_the_right_version_still_need_their_pins_recorded(
        _app: laravel::Application,
    ) {
        let on = mac(orbit_proto::RoleSettings {
            devices: Some(true),
            ..Default::default()
        });
        let mut report = observed();
        let order = device_order(&on);
        report.device_settings = order.as_ref().map(DevicesOrder::digest);
        let agent = device_agent();
        let records = DEVICE_TOOLS.map(|tool| device_record(&tool, report.observed_at));
        assert!(!tools_pending(
            &on,
            order.as_ref(),
            &records,
            &report,
            &agent
        ));
        let changes: [fn(&mut db::tools::Tool); 3] = [
            |t| t.pinned = false,
            |t| t.desired_version = None,
            |t| t.owned = false,
        ];
        for change in changes {
            let mut records = records.clone();
            change(&mut records[2]);
            assert!(
                tools_pending(&on, order.as_ref(), &records, &report, &agent),
                "{:?}",
                records[2]
            );
        }
        // Homebrew's Node has no exact version to pin.
        assert!(!records[0].pinned);
    }

    #[test]
    fn a_replayed_receipt_cannot_replace_a_new_report() {
        let states = NodeStates::default();
        let now = Utc::now();
        let mut newest = observed();
        newest.observed_at = now - TimeDelta::seconds(1);
        states.record(newest.clone(), now);

        let mut receipt = observed();
        receipt.observed_at = now - TimeDelta::seconds(120);
        receipt.settings = "old-receipt".into();
        states.record_receipt(receipt, now);
        assert_eq!(states.latest("n1"), Some(newest));

        let mut newer_receipt = observed();
        newer_receipt.observed_at = now;
        newer_receipt.settings = "newer-receipt".into();
        states.record_receipt(newer_receipt.clone(), now);
        assert_eq!(states.latest("n1"), Some(newer_receipt));
    }

    #[test]
    fn a_report_that_began_before_a_receipt_cannot_replace_it() {
        let states = NodeStates::default();
        let now = Utc::now();
        let at = |seconds| now + TimeDelta::seconds(seconds);
        let state = |seconds, settings: &str| {
            let mut state = observed();
            state.observed_at = at(seconds);
            state.settings = settings.into();
            state
        };
        states.record_receipt(state(5, "converged"), at(6));
        let late = state(1, "before");
        states.record(late.clone(), at(7));
        assert_eq!(states.latest("n1").unwrap().settings, "converged");
        // The report itself is kept as what the bucket said last.
        assert_eq!(states.reported("n1"), Some(late));
        states.record(state(8, "next"), at(9));
        assert_eq!(states.latest("n1").unwrap().settings, "next");

        // The clock was an hour ahead and is right again.
        states.record(state(3600, "ahead"), at(10));
        states.record(state(11, "corrected"), at(12));
        assert_eq!(states.latest("n1").unwrap().settings, "corrected");
    }

    #[test]
    fn a_held_back_report_is_no_change_and_a_clock_slightly_ahead_still_holds_it_back() {
        let now = Utc::now();
        let at = |seconds| now + TimeDelta::seconds(seconds);
        let state = |seconds, settings: &str| {
            let mut state = observed();
            state.observed_at = at(seconds);
            state.settings = settings.into();
            state
        };
        // The Hub reads the late report at second 5. The receipt's time is from the Node's clock.
        for (receipt, held) in [(5, true), (6, true), (35, true), (36, false)] {
            let states = NodeStates::default();
            assert!(states.record(state(0, "before"), at(0)));
            states.record_receipt(state(receipt, "converged"), at(4));
            assert_eq!(
                states.record(state(receipt - 2, "before"), at(5)),
                !held,
                "{receipt}"
            );
            let expected = if held { "converged" } else { "before" };
            assert_eq!(states.latest("n1").unwrap().settings, expected, "{receipt}");
        }

        // Reads show a Mac's Screen and device status from the last report, so a new one there still counts.
        let states = NodeStates::default();
        states.record(state(0, "before"), at(0));
        states.record_receipt(state(4, "converged"), at(4));
        let mut late = state(2, "before");
        late.devices = Some(NodeDevices {
            ios: Some(orbit_proto::state::DevicePlatformStatus::Ready),
            android: None,
        });
        assert!(states.record(late.clone(), at(5)));
        assert!(!states.record(late, at(6)));
        assert_eq!(states.latest("n1").unwrap().settings, "converged");
    }

    #[test]
    fn conn_server_digest_drift_scopes_only_to_app_dev_and_ignores_when_unconfigured() {
        let mut state = observed();
        state.roles = BTreeMap::from([
            ("database".into(), role(true)),
            ("app-dev".into(), role(true)),
            ("app-prod".into(), role(true)),
        ]);
        let desired_digest = orbit_proto::conn_server::ConnServerIdentity {
            commit: "a".repeat(40),
            sha256: "1".repeat(64),
            bytes: 4096,
        }
        .digest();
        let older_digest = orbit_proto::conn_server::ConnServerIdentity {
            commit: "b".repeat(40),
            sha256: "2".repeat(64),
            bytes: 4096,
        }
        .digest();

        // 1. No active S3 Conn Server (`desired.conn_server = None`) -> zero false drift whether
        //    observed.conn_server is None or Some(...).
        let unconfigured = Desired {
            roles: vec!["database".into(), "app-dev".into(), "app-prod".into()],
            conn_server: None,
            ..Default::default()
        };
        assert!(plan(&unconfigured, Some(&state), None, false).is_empty());
        assert!(
            items(&unconfigured, Some(&state))
                .iter()
                .all(|item| item.matches)
        );
        state.conn_server = Some(older_digest.clone());
        assert!(plan(&unconfigured, Some(&state), None, false).is_empty());

        // 2. Active S3 Conn Server configured (`desired.conn_server = Some(desired_digest)`), node reports
        //    older digest or None -> ONLY `app-dev` is drifted/planned; `database` & `app-prod`
        //    stay in_sync/unchanged.
        let with_conn_server = Desired {
            roles: vec!["database".into(), "app-dev".into(), "app-prod".into()],
            conn_server: Some(desired_digest.clone()),
            ..Default::default()
        };
        for observed_conn_server in [None, Some(older_digest)] {
            state.conn_server = observed_conn_server;
            let p = plan(&with_conn_server, Some(&state), None, false);
            assert_eq!(p.roles, vec!["app-dev"]);
            assert!(p.unchanged.contains(&"role:database".to_owned()));
            assert!(p.unchanged.contains(&"role:app-prod".to_owned()));

            let drift_items = items(&with_conn_server, Some(&state));
            let by_role: HashMap<&str, &Item> = drift_items
                .iter()
                .map(|i| (i.resource.as_str(), i))
                .collect();
            assert!(by_role["database"].matches);
            assert!(by_role["app-prod"].matches);
            assert!(!by_role["app-dev"].matches);
            assert_eq!(by_role["app-dev"].observed.as_deref(), Some("changed"));
        }

        // 3. Node reports matching Conn Server digest -> everything in sync / unchanged.
        state.conn_server = Some(desired_digest.clone());
        assert!(plan(&with_conn_server, Some(&state), None, false).is_empty());
        assert!(
            items(&with_conn_server, Some(&state))
                .iter()
                .all(|item| item.matches)
        );

        // 4. A matching digest with a deferred Instance needs no converge: the Orbit Agent restarts
        //    it when idle. A failed Instance restart or a host running another release does.
        use orbit_proto::conn_server::{
            ConnServerInstall, ConnServerObservation, InstanceConnServer, InstanceConnServerState,
        };
        let release = "1".repeat(64);
        let older_release = "2".repeat(64);
        let with_instance = |install, active: &str, state, target: &str| ConnServerObservation {
            host: None,
            problem: None,
            provider_cli_pending: false,
            install,
            active: Some(active.to_owned()),
            instances: BTreeMap::from([(
                7,
                InstanceConnServer {
                    state,
                    target: Some(target.to_owned()),
                },
            )]),
        };
        state.conn_server_observation = Some(with_instance(
            ConnServerInstall::Current,
            &release,
            InstanceConnServerState::DeferredBusy,
            &release,
        ));
        assert!(plan(&with_conn_server, Some(&state), None, false).is_empty());
        for drifted in [
            with_instance(
                ConnServerInstall::Current,
                &release,
                InstanceConnServerState::Failed,
                &release,
            ),
            with_instance(
                ConnServerInstall::Mismatched,
                &older_release,
                InstanceConnServerState::Current,
                &older_release,
            ),
        ] {
            state.conn_server_observation = Some(drifted);
            assert_eq!(
                plan(&with_conn_server, Some(&state), None, false).roles,
                vec!["app-dev"]
            );
        }

        // 5. NodeStates collects digests and actual host releases across known nodes.
        state.conn_server_observation = Some(with_instance(
            ConnServerInstall::Current,
            &release,
            InstanceConnServerState::DeferredBusy,
            &older_release,
        ));
        let states = NodeStates::default();
        states.record(state, Utc::now());
        assert_eq!(
            states.reported_conn_server_digests(),
            BTreeSet::from([desired_digest])
        );
        assert_eq!(
            states.reported_conn_server_releases(),
            BTreeSet::from([release, older_release])
        );
    }

    #[test]
    fn conn_server_rollout_separates_missing_outdated_deferred_failed_current_and_unknown() {
        use orbit_proto::conn_server::{
            ConnServerInstall as H, ConnServerObservation, InstanceConnServer,
            InstanceConnServerState as I,
        };

        let target = "t".repeat(64);
        let release = "1".repeat(64);
        let older = "2".repeat(64);
        let classify = |conn_server: Option<&str>, observation: Option<ConnServerObservation>| {
            let mut state = observed();
            state.conn_server = conn_server.map(str::to_owned);
            state.conn_server_observation = observation;
            conn_server_rollout(&target, Some(&state))
        };
        let host = |install, active: Option<&str>, instances: &[(I, Option<&str>)]| {
            Some(ConnServerObservation {
                host: None,
                problem: None,
                provider_cli_pending: false,
                install,
                active: active.map(str::to_owned),
                instances: instances
                    .iter()
                    .enumerate()
                    .map(|(id, (state, t))| {
                        (
                            id as u64,
                            InstanceConnServer {
                                state: *state,
                                target: t.map(str::to_owned),
                            },
                        )
                    })
                    .collect(),
            })
        };
        let t = Some(target.as_str());
        let r = Some(release.as_str());

        // No fresh report.
        assert_eq!(
            conn_server_rollout(&target, None),
            ConnServerRollout::Unknown
        );
        // Older Orbit Agents: the verified digest alone.
        assert_eq!(classify(t, None), ConnServerRollout::Current);
        assert_eq!(classify(None, None), ConnServerRollout::Missing);
        assert_eq!(classify(Some("other"), None), ConnServerRollout::Outdated);
        // Host install states.
        assert_eq!(
            classify(None, host(H::Missing, None, &[])),
            ConnServerRollout::Missing
        );
        assert_eq!(
            classify(t, host(H::Corrupt, None, &[])),
            ConnServerRollout::Failed
        );
        assert_eq!(
            classify(t, host(H::Mismatched, r, &[])),
            ConnServerRollout::Outdated
        );
        assert_eq!(
            classify(Some("other"), host(H::Current, r, &[])),
            ConnServerRollout::Outdated
        );
        assert_eq!(
            classify(t, host(H::Unavailable, None, &[])),
            ConnServerRollout::Unknown
        );
        assert_eq!(
            classify(t, host(H::Unknown, r, &[])),
            ConnServerRollout::Unknown
        );
        // An unreadable host whose verified digest is not the target still needs a converge.
        assert_eq!(
            classify(Some("other"), host(H::Unavailable, None, &[])),
            ConnServerRollout::Outdated
        );
        assert_eq!(
            classify(t, host(H::Current, r, &[])),
            ConnServerRollout::Current
        );
        // Instances.
        assert_eq!(
            classify(
                t,
                host(H::Current, r, &[(I::Current, r), (I::DeferredBusy, r)])
            ),
            ConnServerRollout::Deferred
        );
        assert_eq!(
            classify(t, host(H::Current, r, &[(I::DeferredProbeFailed, r)])),
            ConnServerRollout::Deferred
        );
        assert_eq!(
            classify(
                t,
                host(H::Current, r, &[(I::DeferredBusy, r), (I::Failed, r)])
            ),
            ConnServerRollout::Failed
        );
        assert_eq!(
            classify(
                t,
                host(H::Current, r, &[(I::Current, Some(older.as_str()))])
            ),
            ConnServerRollout::Outdated
        );
        assert_eq!(
            classify(t, host(H::Current, r, &[(I::Unknown, r)])),
            ConnServerRollout::Unknown
        );
        assert_eq!(
            classify(
                t,
                host(H::Current, r, &[(I::Current, r), (I::Current, None)])
            ),
            ConnServerRollout::Current
        );

        assert!(ConnServerRollout::Missing.needs_converge());
        assert!(ConnServerRollout::Outdated.needs_converge());
        assert!(ConnServerRollout::Failed.needs_converge());
        assert!(!ConnServerRollout::Deferred.needs_converge());
        assert!(!ConnServerRollout::Unknown.needs_converge());
        assert!(!ConnServerRollout::Current.needs_converge());
    }

    fn managed_node() -> db::Node {
        db::Node {
            id: crate::node_id::NodeId::new(),
            name: "n1".into(),
            host: "n1".into(),
            version: None,
            created_at: Utc::now(),
            roles: vec![],
            nats_key: None,
            seal_key: Some("seal".into()),
            platform: "linux".into(),
            wireguard_public_key: None,
            wireguard_ip: None,
            lan_ip: None,
            dns_server_override: None,
            login_user: None,
            agent: true,
            settings: Default::default(),
            offline_since: None,
            tags: Vec::new(),
            firewall: Default::default(),
        }
    }

    fn rfc3339(at: DateTime<Utc>) -> String {
        at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    /// A report sampled at `now` with a hub-like WireGuard device (one live peer, one expired, one that never
    /// completed a handshake) and a connected broker.
    fn network_report(now: DateTime<Utc>) -> NodeState {
        use orbit_proto::state::WireGuardPeerObservation;
        let peer =
            |key: &str, handshake: Option<DateTime<Utc>>, rx: u64| WireGuardPeerObservation {
                public_key: key.into(),
                last_handshake_at: handshake.map(rfc3339),
                rx_bytes: Some(rx),
                tx_bytes: Some(rx * 2),
                path: None,
            };
        let mut report = observed();
        report.observed_at = now;
        report.wireguard = Some(WireGuardObservation {
            interface: Some("orbit".into()),
            interface_state: Some(WireGuardInterfaceState::Up),
            peers: Some(vec![
                peer("AAAA", Some(now - TimeDelta::seconds(30)), 10),
                peer("BBBB", Some(now - TimeDelta::seconds(600)), 20),
                peer("CCCC", None, 0),
            ]),
            observed_at: Some(rfc3339(now)),
        });
        report.broker = Some(BrokerObservation {
            state: Some(BrokerConnectionState::Connected),
            target: Some("nats://10.6.0.1:4222".into()),
            observed_at: Some(rfc3339(now)),
        });
        report
    }

    const CONFIGURED: &str = "nats://10.6.0.1:4222";

    #[test]
    fn wireguard_health_reads_every_peer_and_the_tunnel() {
        let now = Utc::now();
        let node = managed_node();
        let mut report = network_report(now);
        let health = wireguard_health(&node, Liveness::Online, Some(&report));
        assert_eq!((health.status, health.reason), (HealthStatus::Ok, None));
        let peers = health.peers.unwrap();
        let read: Vec<_> = peers.iter().map(|p| (p.status, p.reason)).collect();
        assert_eq!(
            read,
            [
                (HealthStatus::Ok, None),
                (HealthStatus::Failing, Some(HealthReason::HandshakeExpired)),
                (HealthStatus::Unknown, Some(HealthReason::NoHandshake)),
            ]
        );
        assert_eq!(peers[0].rx_bytes, Some(10));
        assert_eq!(peers[0].path, None);

        // LAN peer path propagates into WireGuardPeerHealth; a LAN peer on the hub fallback keeps
        // the tunnel healthy while the hub peer has a live handshake.
        {
            use orbit_proto::state::WireGuardPeerPath;
            let mut lan_report = network_report(now);
            let obs_peers = lan_report
                .wireguard
                .as_mut()
                .unwrap()
                .peers
                .as_mut()
                .unwrap();
            obs_peers[1].path = Some(WireGuardPeerPath::Lan);
            obs_peers[1].last_handshake_at = Some(rfc3339(now - TimeDelta::seconds(5)));
            obs_peers[2].path = Some(WireGuardPeerPath::Hub);
            obs_peers[2].rx_bytes = None;
            obs_peers[2].tx_bytes = None;
            let lan_health = wireguard_health(&node, Liveness::Online, Some(&lan_report));
            assert_eq!(lan_health.status, HealthStatus::Ok);
            let lan_peers = lan_health.peers.unwrap();
            assert_eq!(lan_peers[0].path, None);
            assert_eq!(lan_peers[1].path, Some(WireGuardPeerPath::Lan));
            assert_eq!(lan_peers[2].path, Some(WireGuardPeerPath::Hub));
        }

        // Every completed handshake expired: measured. No handshake at all: unknown.
        let wg = report.wireguard.as_mut().unwrap();
        wg.peers.as_mut().unwrap().remove(0);
        let health = wireguard_health(&node, Liveness::Online, Some(&report));
        assert_eq!(
            (health.status, health.reason),
            (HealthStatus::Failing, Some(HealthReason::HandshakeExpired))
        );
        let wg = report.wireguard.as_mut().unwrap();
        wg.peers.as_mut().unwrap().remove(0);
        let health = wireguard_health(&node, Liveness::Online, Some(&report));
        assert_eq!(
            (health.status, health.reason),
            (HealthStatus::Unknown, Some(HealthReason::NoHandshake))
        );
        report.wireguard.as_mut().unwrap().peers = Some(vec![]);
        let health = wireguard_health(&node, Liveness::Online, Some(&report));
        assert_eq!(health.reason, Some(HealthReason::NoPeers));
        assert_eq!(health.status, HealthStatus::Unknown);

        // An interface that is missing, down or unreadable is unknown, never a failure.
        for state in [
            Some(WireGuardInterfaceState::Missing),
            Some(WireGuardInterfaceState::Down),
            None,
        ] {
            let wg = report.wireguard.as_mut().unwrap();
            wg.interface_state = state;
            wg.peers = None;
            let health = wireguard_health(&node, Liveness::Online, Some(&report));
            assert_eq!(
                (health.status, health.reason),
                (
                    HealthStatus::Unknown,
                    Some(HealthReason::InterfaceUnavailable)
                ),
                "{state:?}"
            );
            assert_eq!(health.interface_state, state);
        }
    }

    #[test]
    fn missing_or_expired_evidence_is_unknown_not_failure() {
        let now = Utc::now();
        let node = managed_node();
        let mut disconnected = network_report(now);
        disconnected.broker.as_mut().unwrap().state = Some(BrokerConnectionState::Disconnected);
        disconnected
            .wireguard
            .as_mut()
            .unwrap()
            .peers
            .as_mut()
            .unwrap()
            .remove(0);

        // Fresh evidence of a lost broker and expired handshakes is measured.
        let broker = broker_health(&node, Liveness::Online, Some(&disconnected), CONFIGURED);
        assert_eq!(
            (broker.status, broker.reason),
            (HealthStatus::Failing, Some(HealthReason::Disconnected))
        );
        let mut pending = disconnected.clone();
        pending.broker.as_mut().unwrap().state = Some(BrokerConnectionState::Pending);
        let broker = broker_health(&node, Liveness::Online, Some(&pending), CONFIGURED);
        assert_eq!(broker.reason, Some(HealthReason::Pending));
        assert_eq!(broker.status, HealthStatus::Failing);

        // The same report behind an expired heartbeat, a missing report or an agentless node is unknown.
        let mut agentless = node.clone();
        agentless.agent = false;
        let offline = Liveness::Offline { since: Some(now) };
        for (node, liveness, report, reason) in [
            (&node, offline, Some(&disconnected), HealthReason::Offline),
            (
                &node,
                Liveness::NotSeen,
                Some(&disconnected),
                HealthReason::Offline,
            ),
            (&node, Liveness::Online, None, HealthReason::NoReport),
            (
                &agentless,
                Liveness::Agentless,
                Some(&disconnected),
                HealthReason::Agentless,
            ),
        ] {
            let broker = broker_health(node, liveness, report, CONFIGURED);
            let wireguard = wireguard_health(node, liveness, report);
            for (status, got, observed_at) in [
                (broker.status, broker.reason, broker.observed_at.clone()),
                (
                    wireguard.status,
                    wireguard.reason,
                    wireguard.observed_at.clone(),
                ),
            ] {
                assert_eq!(
                    (status, got),
                    (HealthStatus::Unknown, Some(reason)),
                    "{liveness:?}"
                );
                assert_eq!(observed_at, None);
            }
            assert_eq!(
                broker.state, None,
                "a stale state is never shown as current"
            );
            assert_eq!(wireguard.peers, None);
            assert_eq!(broker.configured_target.as_deref(), Some(CONFIGURED));
        }

        // An observation sampled long before its report is stale: unknown.
        let mut stale = disconnected.clone();
        let old = rfc3339(now - TimeDelta::seconds(OBSERVATION_MAX_LAG_SECS));
        stale.broker.as_mut().unwrap().observed_at = Some(old.clone());
        stale.wireguard.as_mut().unwrap().observed_at = Some(old);
        let broker = broker_health(&node, Liveness::Online, Some(&stale), CONFIGURED);
        let wireguard = wireguard_health(&node, Liveness::Online, Some(&stale));
        assert_eq!(broker.reason, Some(HealthReason::StaleObservation));
        assert_eq!(wireguard.reason, Some(HealthReason::StaleObservation));
        assert_eq!(broker.status, HealthStatus::Unknown);
        assert_eq!(wireguard.status, HealthStatus::Unknown);
    }

    #[test]
    fn reports_from_older_agents_are_unknown() {
        let node = managed_node();
        let legacy: NodeState = serde_json::from_value(serde_json::json!({
            "node": "n1", "observed_at": Utc::now(), "roles": {}, "tools": {}, "settings": ""
        }))
        .unwrap();
        let broker = broker_health(&node, Liveness::Online, Some(&legacy), CONFIGURED);
        let wireguard = wireguard_health(&node, Liveness::Online, Some(&legacy));
        assert_eq!(broker.reason, Some(HealthReason::NotReported));
        assert_eq!(wireguard.reason, Some(HealthReason::NotReported));
        assert_eq!(broker.status, HealthStatus::Unknown);
        assert_eq!(wireguard.status, HealthStatus::Unknown);
        assert_eq!(broker.target_matches, None);
        // The wire spelling the Node API uses.
        assert_eq!(
            serde_json::to_value(&broker).unwrap()["reason"],
            "not_reported"
        );
    }

    #[test]
    fn broker_targets_compare_without_credentials() {
        let now = Utc::now();
        let node = managed_node();
        let mut report = network_report(now);
        let configured = "nats://hub:sekret-pass@10.6.0.1:4222/sekret?token=sekret";
        let health = broker_health(&node, Liveness::Online, Some(&report), configured);
        assert_eq!((health.status, health.reason), (HealthStatus::Ok, None));
        assert_eq!(health.configured_target.as_deref(), Some(CONFIGURED));
        assert_eq!(health.target_matches, Some(true));

        // An Orbit Agent that sent credentials anyway never gets them shown.
        report.broker.as_mut().unwrap().target =
            Some("tls://node:SUAsekretseed@10.9.0.2:4443, nats://10.6.0.1:4222".into());
        let health = broker_health(&node, Liveness::Online, Some(&report), configured);
        assert_eq!(
            health.target.as_deref(),
            Some("tls://10.9.0.2:4443,nats://10.6.0.1:4222")
        );
        let wire = serde_json::to_string(&health).unwrap();
        assert!(!wire.contains("sekret"), "{wire}");
        // Another broker, as during a hub switch, is shown but is not a failure.
        assert_eq!(health.target_matches, Some(false));
        assert_eq!(health.status, HealthStatus::Ok);
        // The same servers in another order match.
        report.broker.as_mut().unwrap().target = Some("nats://b:4222,nats://a:4222".into());
        let health = broker_health(
            &node,
            Liveness::Online,
            Some(&report),
            "nats://a:4222,nats://b:4222",
        );
        assert_eq!(health.target_matches, Some(true));
        assert_eq!(broker_target("http://sekret@x:1"), None);
    }

    #[test]
    fn network_health_never_enters_drift_and_only_facts_move_updates() {
        let now = Utc::now();
        let desired = desired();
        let mut failing = network_report(now);
        failing.broker.as_mut().unwrap().state = Some(BrokerConnectionState::Disconnected);
        let wg = failing.wireguard.as_mut().unwrap();
        wg.interface_state = Some(WireGuardInterfaceState::Down);
        wg.peers = None;
        let mut without = failing.clone();
        without.broker = None;
        without.wireguard = None;
        let with_items = items(&desired, Some(&failing));
        assert_eq!(
            serde_json::to_value(&with_items).unwrap(),
            serde_json::to_value(items(&desired, Some(&without))).unwrap()
        );
        assert_eq!(
            health(Liveness::Online, &with_items),
            health(Liveness::Online, &items(&desired, Some(&without)))
        );
        assert_eq!(
            serde_json::to_value(plan(&desired, Some(&failing), None, false)).unwrap(),
            serde_json::to_value(plan(&desired, Some(&without), None, false)).unwrap()
        );

        let states = NodeStates::default();
        let report = network_report(now);
        assert!(states.record(report.clone(), now));
        // Advancing counters, renewed handshakes and sampling times are no change.
        let later = now + TimeDelta::seconds(30);
        let mut keepalive = network_report(later);
        keepalive
            .wireguard
            .as_mut()
            .unwrap()
            .peers
            .as_mut()
            .unwrap()[0]
            .rx_bytes = Some(99_000);
        keepalive
            .wireguard
            .as_mut()
            .unwrap()
            .peers
            .as_mut()
            .unwrap()[1]
            .last_handshake_at = report.wireguard.as_ref().unwrap().peers.as_ref().unwrap()[1]
            .last_handshake_at
            .clone();
        assert!(!states.record(keepalive.clone(), later));
        // A live handshake that expires, or a broker that disconnects, is.
        let much_later = later + TimeDelta::seconds(HANDSHAKE_LIFETIME_SECS);
        let mut expired = keepalive.clone();
        expired.observed_at = much_later;
        expired.wireguard.as_mut().unwrap().observed_at = Some(rfc3339(much_later));
        assert!(states.record(expired.clone(), much_later));
        let mut lost = expired;
        lost.broker.as_mut().unwrap().state = Some(BrokerConnectionState::Disconnected);
        assert!(states.record(lost, much_later));
    }

    /// A fresh private probe of `hub.orbit` answering `addresses`, and a resolved public probe.
    fn dns_report(now: DateTime<Utc>, addresses: &[&str]) -> NodeState {
        use orbit_proto::state::DnsResolverSource;
        let probe =
            |source, name: &str, outcome, addresses: Option<Vec<String>>| DnsProbeObservation {
                source: Some(source),
                resolver: Some("10.6.0.1:53".into()),
                name: Some(name.into()),
                outcome: Some(outcome),
                addresses,
                observed_at: Some(rfc3339(now)),
            };
        let mut report = network_report(now);
        report.dns_resolution = Some(DnsResolutionObservation {
            private: Some(probe(
                DnsResolverSource::PeerLink,
                PRIVATE_ROUTE_NAME,
                DnsProbeOutcome::Resolved,
                Some(addresses.iter().map(|a| (*a).to_owned()).collect()),
            )),
            public: Some(probe(
                DnsResolverSource::HostResolver,
                "example.com",
                DnsProbeOutcome::Resolved,
                Some(vec!["93.184.215.14".into()]),
            )),
        });
        report
    }

    const INTENDED: std::net::Ipv4Addr = std::net::Ipv4Addr::new(10, 6, 0, 2);

    fn private_probe(report: &mut NodeState) -> &mut DnsProbeObservation {
        report
            .dns_resolution
            .as_mut()
            .unwrap()
            .private
            .as_mut()
            .unwrap()
    }

    #[test]
    fn dns_probes_read_apart_from_each_other_and_from_the_broker() {
        let now = Utc::now();
        let node = managed_node();
        let mut report = dns_report(now, &["10.6.0.2"]);
        report.broker.as_mut().unwrap().state = Some(BrokerConnectionState::Disconnected);
        let dns = dns_resolution_health(&node, Liveness::Online, Some(&report));
        assert_eq!(
            (dns.private.status, dns.private.reason),
            (HealthStatus::Ok, None)
        );
        assert_eq!(
            (dns.public.status, dns.public.reason),
            (HealthStatus::Ok, None)
        );
        assert_eq!(dns.private.resolver.as_deref(), Some("10.6.0.1:53"));

        // Every outcome but an address is a measured failure of that probe alone.
        for outcome in [
            DnsProbeOutcome::NoAnswer,
            DnsProbeOutcome::NxDomain,
            DnsProbeOutcome::ServFail,
            DnsProbeOutcome::Refused,
            DnsProbeOutcome::Timeout,
            DnsProbeOutcome::Unreachable,
            DnsProbeOutcome::Malformed,
        ] {
            let mut failed = report.clone();
            let public = failed
                .dns_resolution
                .as_mut()
                .unwrap()
                .public
                .as_mut()
                .unwrap();
            public.outcome = Some(outcome);
            public.addresses = None;
            let dns = dns_resolution_health(&node, Liveness::Online, Some(&failed));
            assert_eq!(
                (dns.public.status, dns.public.reason),
                (HealthStatus::Failing, Some(HealthReason::ResolutionFailed)),
                "{outcome:?}"
            );
            assert_eq!(dns.public.outcome, Some(outcome));
            assert_eq!(dns.private.status, HealthStatus::Ok, "{outcome:?}");
        }

        // No resolver to ask, or no query sent, is unknown.
        let mut unasked = report.clone();
        let probe = private_probe(&mut unasked);
        probe.source = None;
        probe.resolver = None;
        probe.outcome = None;
        let dns = dns_resolution_health(&node, Liveness::Online, Some(&unasked));
        assert_eq!(
            (dns.private.status, dns.private.reason),
            (HealthStatus::Unknown, Some(HealthReason::NoResolver))
        );
        private_probe(&mut unasked).resolver = Some("10.6.0.1:53".into());
        private_probe(&mut unasked).source = Some(orbit_proto::state::DnsResolverSource::PeerLink);
        let dns = dns_resolution_health(&node, Liveness::Online, Some(&unasked));
        assert_eq!(dns.private.reason, Some(HealthReason::NotReported));
        assert_eq!(dns.private.status, HealthStatus::Unknown);
    }

    #[test]
    fn dns_and_route_evidence_follow_the_shared_freshness_rules() {
        let now = Utc::now();
        let node = managed_node();
        let report = dns_report(now, &["10.6.0.2"]);
        let mut agentless = node.clone();
        agentless.agent = false;
        let mut stale = report.clone();
        let old = rfc3339(now - TimeDelta::seconds(OBSERVATION_MAX_LAG_SECS));
        private_probe(&mut stale).observed_at = Some(old.clone());
        stale
            .dns_resolution
            .as_mut()
            .unwrap()
            .public
            .as_mut()
            .unwrap()
            .observed_at = Some(old);
        let mut legacy = report.clone();
        legacy.dns_resolution = None;
        let offline = Liveness::Offline { since: Some(now) };
        for (node, liveness, report, reason) in [
            (&node, offline, Some(&report), HealthReason::Offline),
            (&node, Liveness::Online, None, HealthReason::NoReport),
            (
                &agentless,
                Liveness::Agentless,
                Some(&report),
                HealthReason::Agentless,
            ),
            (
                &node,
                Liveness::Online,
                Some(&stale),
                HealthReason::StaleObservation,
            ),
            (
                &node,
                Liveness::Online,
                Some(&legacy),
                HealthReason::NotReported,
            ),
        ] {
            let dns = dns_resolution_health(node, liveness, report);
            let route = private_route_health(node, liveness, report, Some(INTENDED));
            for (status, got, observed_at) in [
                (
                    dns.private.status,
                    dns.private.reason,
                    &dns.private.observed_at,
                ),
                (
                    dns.public.status,
                    dns.public.reason,
                    &dns.public.observed_at,
                ),
                (route.status, route.reason, &route.observed_at),
            ] {
                assert_eq!(
                    (status, got),
                    (HealthStatus::Unknown, Some(reason)),
                    "{reason:?}"
                );
                assert_eq!(observed_at, &None, "{reason:?}");
            }
            assert_eq!((dns.private.outcome, dns.private.addresses), (None, None));
            assert!(!route.verified, "{reason:?}");
            assert_eq!(route.observed, None);
            assert_eq!(route.intended.as_deref(), Some("10.6.0.2"));
        }
    }

    #[test]
    fn private_route_is_verified_only_for_exactly_the_intended_destination() {
        let now = Utc::now();
        let node = managed_node();
        let read = |report: &NodeState, intended| {
            let route = private_route_health(&node, Liveness::Online, Some(report), intended);
            assert_eq!(route.verified, route.status == HealthStatus::Ok);
            (route.status, route.reason)
        };
        let verified = dns_report(now, &["10.6.0.2"]);
        assert_eq!(read(&verified, Some(INTENDED)), (HealthStatus::Ok, None));
        let route = private_route_health(&node, Liveness::Online, Some(&verified), Some(INTENDED));
        assert_eq!(route.observed, Some(vec!["10.6.0.2".to_owned()]));
        assert_eq!(route.name, "hub.orbit");

        // An agent from before the Hub's name changed asks its former name, which the zone answers alike.
        let mut older = verified.clone();
        private_probe(&mut older).name = Some(crate::vpn_zone::LEGACY_HUB_NAME.into());
        assert_eq!(read(&older, Some(INTENDED)), (HealthStatus::Ok, None));
        let route = private_route_health(&node, Liveness::Online, Some(&older), Some(INTENDED));
        assert_eq!(route.name, crate::vpn_zone::LEGACY_HUB_NAME);

        let mismatch = (HealthStatus::Failing, Some(HealthReason::RouteMismatch));
        assert_eq!(
            read(&dns_report(now, &["10.6.0.9"]), Some(INTENDED)),
            mismatch
        );
        assert_eq!(
            read(&dns_report(now, &["10.6.0.2", "10.6.0.9"]), Some(INTENDED)),
            mismatch
        );
        assert_eq!(
            read(&dns_report(now, &["not-an-ip"]), Some(INTENDED)),
            mismatch
        );
        assert_eq!(
            read(&verified, None),
            (HealthStatus::Unknown, Some(HealthReason::NoIntendedRoute))
        );

        // A failed private probe, an empty answer or another name observes no route.
        let unobserved = (HealthStatus::Unknown, Some(HealthReason::RouteUnobserved));
        let mut failed = verified.clone();
        private_probe(&mut failed).outcome = Some(DnsProbeOutcome::Timeout);
        assert_eq!(read(&failed, Some(INTENDED)), unobserved);
        assert_eq!(read(&dns_report(now, &[]), Some(INTENDED)), unobserved);
        let mut other = verified.clone();
        private_probe(&mut other).name = Some("other.orbit".into());
        assert_eq!(read(&other, Some(INTENDED)), unobserved);
    }

    #[test]
    fn dns_health_never_enters_drift_and_only_facts_move_updates() {
        let now = Utc::now();
        let desired = desired();
        let mut failing = dns_report(now, &["10.6.0.9"]);
        private_probe(&mut failing).outcome = Some(DnsProbeOutcome::ServFail);
        let mut without = failing.clone();
        without.dns_resolution = None;
        assert_eq!(
            serde_json::to_value(items(&desired, Some(&failing))).unwrap(),
            serde_json::to_value(items(&desired, Some(&without))).unwrap()
        );
        assert_eq!(
            serde_json::to_value(plan(&desired, Some(&failing), None, false)).unwrap(),
            serde_json::to_value(plan(&desired, Some(&without), None, false)).unwrap()
        );

        let states = NodeStates::default();
        assert!(states.record(dns_report(now, &["10.6.0.2"]), now));
        let later = now + TimeDelta::seconds(30);
        let mut resampled = dns_report(later, &["10.6.0.2"]);
        resampled.wireguard = dns_report(now, &[]).wireguard;
        resampled.wireguard.as_mut().unwrap().observed_at = Some(rfc3339(later));
        assert!(!states.record(resampled.clone(), later));
        let mut moved = resampled.clone();
        private_probe(&mut moved).addresses = Some(vec!["10.6.0.9".into()]);
        assert!(states.record(moved.clone(), later));
        let mut public_down = moved;
        let public = public_down
            .dns_resolution
            .as_mut()
            .unwrap()
            .public
            .as_mut()
            .unwrap();
        public.outcome = Some(DnsProbeOutcome::Timeout);
        public.addresses = None;
        assert!(states.record(public_down, later));
    }
}
