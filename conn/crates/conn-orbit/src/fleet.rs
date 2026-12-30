//! Omega Fleet discovery, Instance lifecycle and held Conn Server sessions.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use conn_hub_api::contract::device_relay::{self, DeviceScope};

use super::held_session::{HeldSessionError, HeldSessionRequest, read_held_session};
use super::hub::{HubRequest, HubTransport, OrbitHub, contract_request};
use super::profile::{ProfileError, ProfileResult};
use super::projects::list_rows;
use super::tasks::PowerState;
use super::thread_start::{decode_operation, poll_operation, response_data};

/// Registration status of an Orbit Node or Instance on the Hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrbitTargetStatus {
    Registered,
    SessionExpired,
}

/// Distinguishes a host Orbit Node from a per-project Orbit Instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OrbitTargetKind {
    /// Host `conn-server` running directly on an Orbit Node (e.g. `beast`, `nick`, `mini`).
    Node {
        node_name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        roles: Vec<String>,
        /// The Hub's `is_primary_agent`: this Node is the fleet's primary Conn entry point.
        #[serde(default)]
        is_primary_agent: bool,
    },
    /// Isolated Orbit Instance for a project branch on a Node.
    Instance {
        instance_id: i64,
        instance_name: String,
        project_id: Option<i64>,
        project_name: Option<String>,
        project_slug: Option<String>,
        node_name: Option<String>,
        instance_url: Option<String>,
        power_state: Option<PowerState>,
    },
}

/// One registered Orbit `conn-server` target — either a Node or an Instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitServerTarget {
    /// Hub wire identifier (`environment_id` on the wire).
    pub server_id: String,
    pub label: String,
    pub url: String,
    pub server_version: Option<String>,
    pub registered_by: Option<String>,
    pub status: OrbitTargetStatus,
    pub cleanup_pending: bool,
    pub kind: OrbitTargetKind,
}

impl OrbitServerTarget {
    /// True when this target is an Orbit Node (`instance_id == None`).
    #[must_use]
    pub fn is_node(&self) -> bool {
        matches!(self.kind, OrbitTargetKind::Node { .. })
    }

    /// True when this target is an Orbit Instance (`instance_id == Some(_)`).
    #[must_use]
    pub fn is_instance(&self) -> bool {
        matches!(self.kind, OrbitTargetKind::Instance { .. })
    }

    /// Instance numeric id when this target is an Orbit Instance.
    #[must_use]
    pub fn instance_id(&self) -> Option<i64> {
        match &self.kind {
            OrbitTargetKind::Node { .. } => None,
            OrbitTargetKind::Instance { instance_id, .. } => Some(*instance_id),
        }
    }

    /// Power state for an Instance, or `None` for a host Node.
    #[must_use]
    pub fn power_state(&self) -> Option<PowerState> {
        match &self.kind {
            OrbitTargetKind::Node { .. } => None,
            OrbitTargetKind::Instance { power_state, .. } => *power_state,
        }
    }

    /// True for Nodes (always considered awake) and for running Instances.
    #[must_use]
    pub fn is_awake(&self) -> bool {
        match &self.kind {
            OrbitTargetKind::Node { .. } => true,
            OrbitTargetKind::Instance { power_state, .. } => {
                !matches!(power_state, Some(PowerState::Stopped))
            }
        }
    }

    /// Host node name (`beast`, `nick`, …) for both Nodes and Instances.
    #[must_use]
    pub fn node_name(&self) -> Option<&str> {
        match &self.kind {
            OrbitTargetKind::Node { node_name, .. } => Some(node_name.as_str()),
            OrbitTargetKind::Instance { node_name, .. } => {
                node_name.as_deref().or(self.registered_by.as_deref())
            }
        }
    }

    /// Orbit roles attached to this Node (empty for Instances or nodes without roles).
    #[must_use]
    pub fn roles(&self) -> &[String] {
        match &self.kind {
            OrbitTargetKind::Node { roles, .. } => roles.as_slice(),
            OrbitTargetKind::Instance { .. } => &[],
        }
    }

    /// True when this target is an Orbit Node carrying the `"agent"` role.
    #[must_use]
    pub fn has_agent_role(&self) -> bool {
        match &self.kind {
            OrbitTargetKind::Node { roles, .. } => {
                roles.iter().any(|r| r.eq_ignore_ascii_case("agent"))
            }
            OrbitTargetKind::Instance { .. } => false,
        }
    }

    /// True when the Hub marks this Node as the primary agent (`is_primary_agent`).
    #[must_use]
    pub fn is_primary_agent(&self) -> bool {
        matches!(
            self.kind,
            OrbitTargetKind::Node {
                is_primary_agent: true,
                ..
            }
        )
    }

    /// Human-readable primary title (`beast` for a Node; `dlf-leden / task-6169` for an Instance).
    #[must_use]
    pub fn display_title(&self) -> String {
        match &self.kind {
            OrbitTargetKind::Node { .. } => self.label.clone(),
            OrbitTargetKind::Instance {
                instance_name,
                project_name,
                project_slug,
                ..
            } => {
                let project = project_name
                    .as_deref()
                    .or(project_slug.as_deref())
                    .filter(|s| !s.is_empty());
                match project {
                    Some(proj) => format!("{proj} / {instance_name}"),
                    None => self.label.clone(),
                }
            }
        }
    }

    /// Compact secondary description (`10.44.0.7:3773 · v0.1.6` or `on beast · running`).
    #[must_use]
    pub fn display_subtitle(&self) -> String {
        let short_url = self
            .url
            .strip_prefix("https://")
            .or_else(|| self.url.strip_prefix("http://"))
            .unwrap_or(&self.url);
        match &self.kind {
            OrbitTargetKind::Node { .. } => match &self.server_version {
                Some(ver) if !ver.is_empty() => format!("{short_url} · {ver}"),
                _ => short_url.to_owned(),
            },
            OrbitTargetKind::Instance {
                node_name,
                power_state,
                instance_url,
                ..
            } => {
                let mut parts = Vec::with_capacity(3);
                if let Some(node) = node_name.as_deref().or(self.registered_by.as_deref()) {
                    parts.push(format!("on {node}"));
                }
                if let Some(state) = power_state {
                    parts.push(match state {
                        PowerState::Running => "running".to_owned(),
                        PowerState::Stopped => "stopped".to_owned(),
                    });
                }
                if let Some(host) = instance_url.as_deref().and_then(|u| {
                    u.strip_prefix("https://")
                        .or_else(|| u.strip_prefix("http://"))
                }) {
                    parts.push(host.to_owned());
                } else {
                    parts.push(short_url.to_owned());
                }
                parts.join(" · ")
            }
        }
    }
}

/// A core Orbit Node record. Its addresses identify the Node itself.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "NodeRow")]
pub struct OrbitFleetNode {
    pub name: String,
    pub host: String,
    pub wireguard_ip: Option<String>,
    pub online: bool,
    /// Only an explicit offline report should suppress automatic phone connections.
    pub confirmed_offline: bool,
    pub version: Option<String>,
    /// Operating system reported by the Hub (`"macos"`, `"linux"`, `"ipados"`).
    pub platform: Option<String>,
    /// Effective host opt-in. Absent settings mean off.
    pub remote_control_enabled: bool,
    /// Whether the Mac offers its simulators, whatever [`Self::remote_control_enabled`] is.
    pub devices_enabled: bool,
    /// Whether agents may use the devices this Mac offers.
    pub devices_allow_agents: bool,
    /// Last host report. Check `online` before using it.
    pub remote_control: Option<String>,
    /// What each device platform offers now, as Hub decided it: a Mac without presence is
    /// [`DevicePlatformStatus::Offline`] on both. Empty with Simulators off, before the Mac's first
    /// report and from an older Hub.
    pub devices: OrbitNodeDevices,
    /// When the Hub last heard from the node, or since when it knows it offline (RFC 3339).
    pub last_seen: Option<String>,
    /// Whether an Orbit Agent runs the node, so its Mac switches can apply. An operator device has none.
    pub managed: bool,
    roles: Vec<NodeRole>,
}

/// Each device platform's status on a Mac. A platform nobody reported is `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub struct OrbitNodeDevices {
    #[serde(default)]
    pub ios: Option<DevicePlatformStatus>,
    #[serde(default)]
    pub android: Option<DevicePlatformStatus>,
}

/// Whether one device platform can serve devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DevicePlatformStatus {
    Starting,
    Ready,
    XcodeMissing,
    AndroidSdkMissing,
    Offline,
    /// A status a newer Hub added. Not ready.
    #[serde(other)]
    Unknown,
}

/// The Hub's Node row, before its settings become switches.
#[derive(Deserialize)]
struct NodeRow {
    name: String,
    host: String,
    wireguard_ip: Option<String>,
    #[serde(default)]
    online: Option<bool>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    settings: Value,
    #[serde(default)]
    remote_control: Option<String>,
    #[serde(default)]
    devices: Option<OrbitNodeDevices>,
    #[serde(default)]
    last_seen: Option<String>,
    #[serde(default)]
    agent: Option<NodeAgentRow>,
    #[serde(default)]
    roles: Vec<NodeRole>,
}

#[derive(Deserialize)]
struct NodeAgentRow {
    state: String,
    #[serde(default)]
    since: Option<String>,
}

impl From<NodeRow> for OrbitFleetNode {
    fn from(row: NodeRow) -> Self {
        let on = |switch: &str| row.settings[switch] == true;
        Self {
            remote_control_enabled: on("remote_control"),
            devices_enabled: on("devices"),
            devices_allow_agents: on("devices_allow_agents"),
            name: row.name,
            host: row.host,
            wireguard_ip: row.wireguard_ip,
            online: row.online.unwrap_or(false),
            confirmed_offline: row.online == Some(false),
            version: row.version,
            platform: row.platform,
            remote_control: row.remote_control,
            devices: row.devices.unwrap_or_default(),
            managed: row
                .agent
                .as_ref()
                .is_none_or(|agent| agent.state != "agentless"),
            // The Hub forgets `last_seen` when it restarts and keeps the time the node went offline.
            last_seen: row
                .last_seen
                .or_else(|| row.agent.and_then(|agent| agent.since)),
            roles: row.roles,
        }
    }
}

/// The Mac switches to change. `None` keeps a switch as it is; at least one must be set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct NodeSwitches {
    /// Share the Mac's screen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_control: Option<bool>,
    /// Offer the Mac's simulators.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub devices: Option<bool>,
    /// Let agents use the devices this Mac offers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub devices_allow_agents: Option<bool>,
}

/// A Tool the Hub records for a node (`tool:list`), as far as Devices shows it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct OrbitNodeTool {
    pub manager: String,
    pub package: String,
    /// `pending`, `installing`, `installed`, `updating`, `removing` or `failed`.
    pub status: String,
    #[serde(default)]
    pub installed_version: Option<String>,
    /// The code of the last failure, such as `tool.manager_failed`.
    #[serde(default)]
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct NodeRole {
    role: String,
    status: String,
}

/// Recognizes an untagged Instance session saved on Orbit's default Conn proxy port range.
#[must_use]
pub fn is_legacy_instance_url(raw: &str) -> bool {
    server_url(raw)
        .and_then(|url| url.port())
        .is_some_and(|port| (3800..=3999).contains(&port))
}

/// What a Hub Instance record says about reaching it right now. Fleet shows this; it never
/// changes the record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrbitInstanceAvailability {
    /// Active, with a Conn Server, and awake (or with no power report).
    Awake,
    /// Active, with a Conn Server, and asleep. Opening it would need an explicit wake.
    Sleeping,
    /// Not active on the Hub (provisioning, failed, archived, …).
    Unavailable,
    /// Active, but the Hub lists no Conn Server (`conn` environment) for it.
    NoConnServer,
}

impl OrbitInstanceAvailability {
    /// Short human label (`awake`, `sleeping`, `unavailable`, `no Conn Server`).
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Awake => "awake",
            Self::Sleeping => "sleeping",
            Self::Unavailable => "unavailable",
            Self::NoConnServer => "no Conn Server",
        }
    }
}

/// One authorized Hub Instance record for the Fleet inventory, whatever its state.
///
/// Unlike [`OrbitServerTarget`] (connection targets only), every Instance row the Hub lists for
/// this caller becomes one record, keyed by its stable Hub `instance_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitFleetInstance {
    /// Stable, positive Hub Instance ID.
    pub instance_id: i64,
    pub name: String,
    pub project_id: Option<i64>,
    pub project_name: Option<String>,
    pub project_slug: Option<String>,
    pub node_name: Option<String>,
    /// The Hub's lifecycle `status` (`active`, `provisioning`, `failed`, …).
    pub status: String,
    pub power_state: Option<PowerState>,
    /// Only an explicit ready report from the Hub permits screen discovery.
    #[serde(default)]
    pub remote_control_ready: bool,
    /// The Conn environment ID of its Conn Server, when the Hub lists one.
    pub environment_id: Option<String>,
    pub availability: OrbitInstanceAvailability,
}

impl OrbitFleetInstance {
    /// `Project / name`, or the bare name without a project.
    #[must_use]
    pub fn display_title(&self) -> String {
        match self
            .project_name
            .as_deref()
            .or(self.project_slug.as_deref())
            .filter(|s| !s.is_empty())
        {
            Some(project) => format!("{project} / {}", self.name),
            None => self.name.clone(),
        }
    }
}

/// Harmonized view of Orbit Nodes and Orbit Instances available to this caller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrbitFleet {
    /// Conn environment IDs from a complete core Instance inventory, including inactive records.
    pub instance_environment_ids: Option<std::collections::HashSet<String>>,
    /// Orbit Nodes visible in the registry, including those without a Conn Server.
    pub registry_nodes: Vec<OrbitFleetNode>,
    /// Every authorized Hub Instance record (sleeping, unavailable and Conn Server-less included),
    /// sorted by Node, then title, then ID. Display only: connection targets stay in
    /// [`Self::instances`].
    pub inventory: Vec<OrbitFleetInstance>,
    pub nodes: Vec<OrbitServerTarget>,
    pub instances: Vec<OrbitServerTarget>,
    /// The local Node's name given to [`Self::from_targets`], for [`Self::primary_agent_node`].
    pub local_node_name: Option<String>,
}

impl OrbitFleet {
    /// Splits raw Hub targets into sorted `nodes` (local node first) and `instances`
    /// (running instances first, then alphabetical by title).
    #[must_use]
    pub fn from_targets(targets: Vec<OrbitServerTarget>, local_node_name: Option<&str>) -> Self {
        let mut nodes = Vec::new();
        let mut instances = Vec::new();
        for target in targets {
            if target.cleanup_pending {
                continue;
            }
            if target.is_node() {
                nodes.push(target);
            } else {
                instances.push(target);
            }
        }

        nodes.sort_by(|a, b| {
            let a_local = local_node_name.is_some_and(|n| a.label.eq_ignore_ascii_case(n));
            let b_local = local_node_name.is_some_and(|n| b.label.eq_ignore_ascii_case(n));
            b_local.cmp(&a_local).then_with(|| {
                a.label
                    .to_ascii_lowercase()
                    .cmp(&b.label.to_ascii_lowercase())
            })
        });

        instances.sort_by(|a, b| {
            let a_running = matches!(a.power_state(), Some(PowerState::Running));
            let b_running = matches!(b.power_state(), Some(PowerState::Running));
            b_running.cmp(&a_running).then_with(|| {
                a.display_title()
                    .to_ascii_lowercase()
                    .cmp(&b.display_title().to_ascii_lowercase())
            })
        });

        Self {
            instance_environment_ids: None,
            registry_nodes: Vec::new(),
            inventory: Vec::new(),
            nodes,
            instances,
            local_node_name: local_node_name.map(str::to_owned),
        }
    }

    /// Re-associates a saved standalone Conn Server with a core Node by name and address.
    /// The saved URL and environment ID remain authoritative for that connection.
    pub fn include_saved_node(&mut self, id: &str, label: &str, url: &str) {
        if self.find_by_server_id(id).is_some() {
            return;
        }
        let Some(url) = server_url(url) else {
            return;
        };
        let Some(node) = self.registry_nodes.iter().find(|node| {
            (node.name == label || node.name == id)
                && url.host_str().is_some_and(|host| {
                    host.eq_ignore_ascii_case(&node.host)
                        || node.wireguard_ip.as_deref() == Some(host)
                })
        }) else {
            return;
        };
        self.nodes.push(OrbitServerTarget {
            server_id: id.to_owned(),
            label: node.name.clone(),
            url: url.to_string(),
            server_version: None,
            registered_by: Some(node.name.clone()),
            status: OrbitTargetStatus::Registered,
            cleanup_pending: false,
            kind: OrbitTargetKind::Node {
                node_name: node.name.clone(),
                roles: node
                    .roles
                    .iter()
                    .filter(|role| role.status == "active")
                    .map(|role| role.role.clone())
                    .collect(),
                is_primary_agent: false,
            },
        });
        let local = self.local_node_name.as_deref();
        self.nodes.sort_by(|a, b| {
            deterministic_node_order(a, local).cmp(&deterministic_node_order(b, local))
        });
    }

    /// The inventory record of Hub Instance `instance_id`, whatever its state.
    #[must_use]
    pub fn inventory_instance(&self, instance_id: i64) -> Option<&OrbitFleetInstance> {
        self.inventory
            .iter()
            .find(|record| record.instance_id == instance_id)
    }

    /// Looks up any Node or Instance by its Hub `server_id`.
    #[must_use]
    pub fn find_by_server_id(&self, server_id: &str) -> Option<&OrbitServerTarget> {
        self.nodes
            .iter()
            .chain(self.instances.iter())
            .find(|t| t.server_id == server_id)
    }

    /// Looks up any Node or Instance matching `url` (ignoring trailing slashes).
    #[must_use]
    pub fn find_by_url(&self, url: &str) -> Option<&OrbitServerTarget> {
        let needle = url.trim_end_matches('/');
        self.nodes
            .iter()
            .chain(self.instances.iter())
            .find(|t| t.url.trim_end_matches('/') == needle)
    }

    /// Platform reported by the Hub registry for `node_name` (`"macos"`, `"linux"`, ...).
    #[must_use]
    pub fn node_platform(&self, node_name: &str) -> Option<&str> {
        self.registry_nodes
            .iter()
            .find(|node| node.name.eq_ignore_ascii_case(node_name))
            .and_then(|node| node.platform.as_deref())
    }

    /// True when `node_name` is a granted host Node in [`Self::nodes`]. The Hub's
    /// `GET /api/v1/nodes` populates `conn` only for nodes this device has an Orbit grant to
    /// (or itself), so [`Self::nodes`] is the set of granted host nodes in Conn's fleet.
    #[must_use]
    pub fn has_granted_node(&self, node_name: &str) -> bool {
        self.nodes.iter().any(|node| {
            node.node_name()
                .is_some_and(|name| name.eq_ignore_ascii_case(node_name))
        })
    }

    /// Running Mac VMs accepting viewers, independent of any Conn Server registration.
    /// A stopped VM can still carry the previous readiness observation.
    pub fn screen_discovery_instances(&self) -> impl Iterator<Item = &OrbitFleetInstance> {
        self.inventory.iter().filter(|vm| {
            vm.status == "active"
                && vm.power_state == Some(PowerState::Running)
                && vm.remote_control_ready
                && vm
                    .node_name
                    .as_deref()
                    .and_then(|node| self.node_platform(node))
                    .is_some_and(|platform| platform.eq_ignore_ascii_case("macos"))
        })
    }

    /// Number of running Instances.
    #[must_use]
    pub fn running_instance_count(&self) -> usize {
        self.instances
            .iter()
            .filter(|t| matches!(t.power_state(), Some(PowerState::Running)))
            .count()
    }

    /// All Orbit Nodes carrying the `"agent"` role.
    #[must_use]
    pub fn agent_nodes(&self) -> Vec<&OrbitServerTarget> {
        self.nodes
            .iter()
            .filter(|node| node.has_agent_role())
            .collect()
    }

    /// Preferred default Orbit Node entry point: [`select_primary_agent_node`] with the local
    /// Node this fleet was built with.
    #[must_use]
    pub fn primary_agent_node(&self) -> Option<&OrbitServerTarget> {
        select_primary_agent_node(&self.nodes, self.local_node_name.as_deref())
    }

    /// Selects the primary `agent`-role Node from this fleet, falling back only to
    /// `local_node_name` when that local host Node is registered (otherwise `None`, e.g. on iOS).
    ///
    /// Delegates to [`select_primary_agent_node`]; see its docs for the full selection order and
    /// the Hub pairing + token-exchange flow needed to connect to the selected node.
    #[must_use]
    pub fn select_primary_agent_node(
        &self,
        local_node_name: Option<&str>,
    ) -> Option<&OrbitServerTarget> {
        select_primary_agent_node(&self.nodes, local_node_name)
    }
}

fn matches_local_node(target: &OrbitServerTarget, local_node_name: Option<&str>) -> bool {
    let Some(needle) = local_node_name.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    target
        .node_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(needle))
        || target.label.eq_ignore_ascii_case(needle)
}

fn deterministic_node_order<'a>(
    target: &'a OrbitServerTarget,
    local_node_name: Option<&str>,
) -> (bool, String, &'a str) {
    (
        !matches_local_node(target, local_node_name),
        target.label.to_ascii_lowercase(),
        target.server_id.as_str(),
    )
}

/// Selects the primary agent among connectable Nodes, falling back to the local Node.
#[must_use]
pub fn select_primary_agent_node<'a>(
    targets: &'a [OrbitServerTarget],
    local_node_name: Option<&str>,
) -> Option<&'a OrbitServerTarget> {
    agent_entry_node(targets, local_node_name).or_else(|| {
        eligible_nodes(targets)
            .filter(|node| matches_local_node(node, local_node_name))
            .min_by_key(|node| deterministic_node_order(node, local_node_name))
    })
}

/// The agent entry point among registered host Nodes: the Node the Hub marks
/// `is_primary_agent`, else the only Node with the `"agent"` role. `None` when no Node is primary
/// and zero or several Nodes carry the role. `local_node_name` only breaks ties.
fn agent_entry_node<'a>(
    targets: &'a [OrbitServerTarget],
    local_node_name: Option<&str>,
) -> Option<&'a OrbitServerTarget> {
    if let Some(primary) = eligible_nodes(targets)
        .filter(|node| node.is_primary_agent())
        .min_by_key(|node| deterministic_node_order(node, local_node_name))
    {
        return Some(primary);
    }
    let mut agents = eligible_nodes(targets).filter(|node| node.has_agent_role());
    match (agents.next(), agents.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

fn eligible_nodes(targets: &[OrbitServerTarget]) -> impl Iterator<Item = &OrbitServerTarget> {
    targets.iter().filter(|target| {
        target.is_node()
            && !target.cleanup_pending
            && target.status == OrbitTargetStatus::Registered
    })
}

/// One-time pairing link minted by Orbit Hub for a Node or Instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitPairingTicket {
    pub server_id: String,
    pub pairing_url: String,
    pub expires_at: String,
}

impl OrbitPairingTicket {
    /// Extracts the `#token=<code>` pairing code from `pairing_url`.
    #[must_use]
    pub fn pairing_code(&self) -> Option<String> {
        let parsed = url::Url::parse(&self.pairing_url).ok()?;
        let code = parsed.fragment()?.strip_prefix("token=")?;
        if code.is_empty() {
            None
        } else {
            Some(code.to_owned())
        }
    }

    /// Extracts the normalized HTTP base URL (`http://host:port/`) from `pairing_url`.
    #[must_use]
    pub fn http_base_url(&self) -> Option<url::Url> {
        let mut parsed = url::Url::parse(&self.pairing_url).ok()?;
        parsed.set_path("/");
        parsed.set_query(None);
        parsed.set_fragment(None);
        Some(parsed)
    }
}

/// A connection the Hub confirmed: the held session it holds for one environment, read just now.
///
/// Only [`OrbitFleetClient::resolve_environment_connect_for`] builds one, from a held session the
/// Hub confirmed for the requested environment. A saved session, a cached bearer or an old
/// link cannot become one, so a client that connects only with a plan never reuses a bearer the
/// Hub did not confirm.
#[derive(Clone, PartialEq, Eq)]
pub struct EnvironmentConnectPlan {
    environment_id: String,
    server_url: url::Url,
    bearer: String,
}

impl EnvironmentConnectPlan {
    /// The environment the Hub confirmed.
    #[must_use]
    pub fn environment_id(&self) -> &str {
        &self.environment_id
    }

    /// The confirmed Conn Server origin.
    #[must_use]
    pub fn server_url(&self) -> &url::Url {
        &self.server_url
    }

    /// The held session's bearer for [`Self::server_url`].
    #[must_use]
    pub fn bearer(&self) -> &str {
        &self.bearer
    }

    /// The server URL and bearer, to open the connection with.
    #[must_use]
    pub fn into_parts(self) -> (url::Url, String) {
        (self.server_url, self.bearer)
    }
}

impl std::fmt::Debug for EnvironmentConnectPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnvironmentConnectPlan")
            .field("environment_id", &self.environment_id)
            .field("server_url", &self.server_url.as_str())
            .field("bearer", &"<redacted>")
            .finish()
    }
}

/// A single-use Remote Control grant. Never log the token or cache it between attempts.
pub struct RemoteControlGrant {
    pub url: url::Url,
    pub token: String,
}

impl std::fmt::Debug for RemoteControlGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteControlGrant")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

/// A Hub refusal ends automatic attempts: access, sign-in, platform and availability will not
/// change by asking again. Transport failures, Hub outages and an Instance that is not awake yet
/// can be retried. Messages name the reason without echoing the Hub's body.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RemoteControlError {
    /// `403`: no grant to the node.
    #[error("access removed")]
    AccessRemoved,
    /// `401`: the Hub refused Conn's credentials.
    #[error("the Hub refused this Mac's sign-in")]
    Unauthorized,
    /// `409 node.unsupported_platform`: not a macOS `VMPal` Instance.
    #[error("not a macOS VM, so it has no Remote Control")]
    UnsupportedPlatform,
    /// `404`, `409 remote_control.unavailable` or an invalid node name.
    #[error("not available")]
    Unavailable,
    /// Worth asking again after a backoff.
    #[error("{0}")]
    Retry(RemoteControlRetry),
    #[error("invalid Remote Control grant")]
    InvalidGrant,
}

/// Why a Remote Control token request may succeed on a later attempt.
#[derive(Clone, Copy, Debug, thiserror::Error, PartialEq, Eq)]
pub enum RemoteControlRetry {
    /// The request did not reach the Hub or its answer was lost.
    #[error("could not reach the Hub")]
    Transport,
    /// `409 instance.lifecycle_conflict`: the Instance is not active and awake yet.
    #[error("the VM is not awake yet")]
    NotAwake,
    /// Another status, such as `500` or `503`.
    #[error("the Hub answered HTTP {0}")]
    Status(u16),
}

impl RemoteControlError {
    /// Whether another attempt may succeed.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::Retry(_))
    }

    /// A fixed token for logs: never error text.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::AccessRemoved => "access_removed".to_owned(),
            Self::Unauthorized => "hub_unauthorized".to_owned(),
            Self::UnsupportedPlatform => "unsupported_platform".to_owned(),
            Self::Unavailable => "unavailable".to_owned(),
            Self::Retry(RemoteControlRetry::Transport) => "hub_unreachable".to_owned(),
            Self::Retry(RemoteControlRetry::NotAwake) => "not_awake".to_owned(),
            Self::Retry(RemoteControlRetry::Status(status)) => format!("hub_http_{status}"),
            Self::InvalidGrant => "invalid_grant".to_owned(),
        }
    }
}

/// What a device connection may do. Agents are not Conn's to connect: Hub issues their tokens to
/// authenticated Instances only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceAccess {
    /// List devices and watch one that runs.
    Read,
    /// Also start and control devices.
    Operate,
}

impl DeviceAccess {
    const fn scope(self) -> DeviceScope {
        match self {
            Self::Read => DeviceScope::Read,
            Self::Operate => DeviceScope::Operate,
        }
    }
}

/// A single-use grant for one connection to a Mac's device relay. Never log the token or cache it.
pub struct DeviceGrant {
    pub url: url::Url,
    pub token: String,
}

impl std::fmt::Debug for DeviceGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceGrant")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

/// Why Hub gave no device grant.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DeviceGrantError {
    #[error("access removed")]
    AccessRemoved,
    /// Simulators are off, or the node offers none.
    #[error("not available")]
    Unavailable,
    /// The Mac is offline. Ask again when the registry shows it online.
    #[error("the Mac is offline")]
    Offline,
    #[error("could not reach the Hub")]
    Retry,
    #[error("invalid device grant")]
    InvalidGrant,
}

/// Client for Orbit Node & Instance discovery, pairing, and waking.
#[derive(Clone)]
pub struct OrbitFleetClient {
    transport: Arc<dyn HubTransport>,
}

impl std::fmt::Debug for OrbitFleetClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrbitFleetClient").finish_non_exhaustive()
    }
}

impl OrbitFleetClient {
    /// Builds a fleet client backed by the live macOS `OrbitHub`.
    pub fn live() -> Result<Self, super::hub::HubError> {
        Ok(Self::new(Arc::new(OrbitHub::new()?)))
    }

    /// Builds a fleet client backed by an arbitrary [`HubTransport`] (live or mock).
    #[must_use]
    pub fn new(transport: Arc<dyn HubTransport>) -> Self {
        Self { transport }
    }

    /// Lists connectable targets from the core fleet registries. A Node with a registered host
    /// Conn Server (`conn` object) appears in `fleet.nodes`; every Node appears in
    /// `fleet.registry_nodes`.
    ///
    /// The three reads all finish. `/nodes` decides first: its error is returned before any
    /// `/instances` or `/projects` error, so a sibling's outage never hides a Node-registry denial.
    pub async fn list_fleet(&self, local_node_name: Option<&str>) -> ProfileResult<OrbitFleet> {
        let (nodes, instances, projects) = tokio::join!(
            self.node_rows(),
            list_rows(&*self.transport, HubRequest::get("/instances").at_root()),
            list_rows(&*self.transport, HubRequest::get("/projects").at_root()),
        );
        let nodes = nodes?;
        let (instances, projects) = (instances?, projects?);
        let project_names: std::collections::HashMap<_, _> = projects
            .iter()
            .filter_map(|row| Some((row["id"].as_i64()?, row["name"].as_str()?)))
            .collect();
        let mut targets: Vec<OrbitServerTarget> =
            nodes.iter().filter_map(decode_node_target).collect();
        targets.extend(instances.iter().filter_map(|row| {
            let project_name = row["project_id"]
                .as_i64()
                .and_then(|id| project_names.get(&id).copied());
            decode_instance_target(row, project_name)
        }));
        let mut fleet = OrbitFleet::from_targets(targets, local_node_name);
        fleet.inventory = decode_instance_inventory(&instances, &project_names);
        fleet.instance_environment_ids = Some(
            instances
                .iter()
                .filter_map(|row| row["conn"]["environment_id"].as_str().map(str::to_owned))
                .collect(),
        );
        fleet.registry_nodes = nodes
            .into_iter()
            .filter_map(|row| serde_json::from_value(row).ok())
            .collect();
        Ok(fleet)
    }

    /// The Node registry alone (`GET /nodes`): the host Nodes, with their Conn Servers, granted to
    /// this device. `fleet.nodes` and `fleet.registry_nodes` are filled; Instances are not read.
    ///
    /// This is what decides whether a saved host Node is still this device's: an outage of the
    /// Instance or Project registries can neither hide its answer nor stand in for it.
    pub async fn list_nodes(&self, local_node_name: Option<&str>) -> ProfileResult<OrbitFleet> {
        let nodes = self.node_rows().await?;
        let targets = nodes.iter().filter_map(decode_node_target).collect();
        let mut fleet = OrbitFleet::from_targets(targets, local_node_name);
        fleet.registry_nodes = nodes
            .into_iter()
            .filter_map(|row| serde_json::from_value(row).ok())
            .collect();
        Ok(fleet)
    }

    /// Every row of the Node registry (`GET /nodes`).
    async fn node_rows(&self) -> ProfileResult<Vec<Value>> {
        list_rows(&*self.transport, HubRequest::get("/nodes").at_root()).await
    }

    /// Asks the Hub for one connection to this VM. The response never enters the session store.
    pub async fn remote_control_token(
        &self,
        instance: i64,
    ) -> Result<RemoteControlGrant, RemoteControlError> {
        use conn_hub_api::{HubOperation, ops::RemoteControlToken};
        let request =
            HubRequest::post(format!("/instances/{instance}/remote-control/token")).at_root();
        self.request_remote_control(request, |status, body| {
            RemoteControlToken::decode_success(status, body)
                .ok()
                .map(|reply| reply.data)
        })
        .await
    }

    /// Requests one connection to the Mac itself. Never store this grant in a session.
    pub async fn node_remote_control_token(
        &self,
        node: &str,
    ) -> Result<RemoteControlGrant, RemoteControlError> {
        use conn_hub_api::{HubOperation, ops::RemoteControlNodeToken};
        if !super::hub::is_node_name(node) {
            return Err(RemoteControlError::Unavailable);
        }
        let request = HubRequest::post(format!("/nodes/{node}/remote-control/token")).at_root();
        self.request_remote_control(request, |status, body| {
            RemoteControlNodeToken::decode_success(status, body)
                .ok()
                .map(|reply| reply.data)
        })
        .await
    }

    /// Requests one connection to the Mac's device relay, whether its screen is shared or not. Ask
    /// again for every connection: Hub signs each token for one use within 60 seconds.
    pub async fn node_device_token(
        &self,
        node: &str,
        access: DeviceAccess,
    ) -> Result<DeviceGrant, DeviceGrantError> {
        use conn_hub_api::{HubOperation, ops::DevicesNodeToken};
        if !super::hub::is_node_name(node) {
            return Err(DeviceGrantError::Unavailable);
        }
        let request = HubRequest::post(format!("/nodes/{node}/devices/token"))
            .at_root()
            .with_query("scope", access.scope().as_str());
        let reply = self
            .transport
            .send(request)
            .await
            .map_err(|_| DeviceGrantError::Retry)?;
        let code = || {
            serde_json::from_str::<Value>(&reply.body)
                .ok()
                .and_then(|body| Some(body["error"]["code"].as_str()?.to_owned()))
        };
        match reply.status {
            200 => {}
            403 => return Err(DeviceGrantError::AccessRemoved),
            404 => return Err(DeviceGrantError::Unavailable),
            409 => {
                return Err(match code().as_deref() {
                    Some("devices.unavailable" | "node.unsupported_platform") => {
                        DeviceGrantError::Unavailable
                    }
                    Some("node.offline") => DeviceGrantError::Offline,
                    _ => DeviceGrantError::Retry,
                });
            }
            _ => return Err(DeviceGrantError::Retry),
        }
        let grant = DevicesNodeToken::decode_success(reply.status, reply.body.as_bytes())
            .map_err(|_| DeviceGrantError::InvalidGrant)?
            .data;
        // The token must reach the relay only, never another service on that Mac.
        let url = server_url(&grant.url)
            .filter(|url| url.path() == "/" && url.port() == Some(device_relay::PORT))
            .filter(|_| !grant.token.trim().is_empty())
            .ok_or(DeviceGrantError::InvalidGrant)?;
        Ok(DeviceGrant {
            url,
            token: grant.token,
        })
    }

    /// The Tools the Hub records for `node`. Reads Hub records only and contacts no node.
    pub async fn node_tools(&self, node: &str) -> ProfileResult<Vec<OrbitNodeTool>> {
        const PATH: &str = "/tools";
        let request = HubRequest::get("/tools").at_root().with_query("node", node);
        let reply = self
            .transport
            .send(request)
            .await
            .map_err(|error| ProfileError::Unreachable(error.to_string()))?;
        serde_json::from_value(response_data(PATH, reply)?).map_err(|_| {
            ProfileError::InvalidResponse {
                path: PATH.to_owned(),
            }
        })
    }

    /// Changes a Mac's Screen and Simulators switches and answers its new record. Hub takes this
    /// from a device with Hub authority only, and applies the change to the Mac by itself.
    pub async fn update_node_switches(
        &self,
        node: &str,
        switches: NodeSwitches,
    ) -> ProfileResult<OrbitFleetNode> {
        const PATH: &str = "/nodes/{node}/settings";
        let invalid = || ProfileError::InvalidResponse {
            path: PATH.to_owned(),
        };
        let body = serde_json::to_string(&switches).map_err(|_| invalid())?;
        let request = HubRequest::patch(format!("/nodes/{node}/settings"))
            .at_root()
            .with_body(body);
        let reply = self
            .transport
            .send(request)
            .await
            .map_err(|error| ProfileError::Unreachable(error.to_string()))?;
        serde_json::from_value(response_data(PATH, reply)?).map_err(|_| invalid())
    }

    async fn request_remote_control(
        &self,
        request: HubRequest,
        decode: impl FnOnce(u16, &[u8]) -> Option<conn_hub_api::types::RemoteControlToken>,
    ) -> Result<RemoteControlGrant, RemoteControlError> {
        let reply = self
            .transport
            .send(request)
            .await
            .map_err(|_| RemoteControlError::Retry(RemoteControlRetry::Transport))?;
        match reply.status {
            200 => {}
            401 => return Err(RemoteControlError::Unauthorized),
            403 => return Err(RemoteControlError::AccessRemoved),
            404 => return Err(RemoteControlError::Unavailable),
            409 => {
                // Three refusals share 409: branch on the code (`remote_control_token.rs`).
                let code = serde_json::from_str::<Value>(&reply.body)
                    .ok()
                    .and_then(|v| v["error"]["code"].as_str().map(str::to_owned));
                return Err(match code.as_deref() {
                    Some("remote_control.unavailable") => RemoteControlError::Unavailable,
                    Some("node.unsupported_platform") => RemoteControlError::UnsupportedPlatform,
                    Some("instance.lifecycle_conflict") => {
                        RemoteControlError::Retry(RemoteControlRetry::NotAwake)
                    }
                    _ => RemoteControlError::Retry(RemoteControlRetry::Status(409)),
                });
            }
            status => {
                return Err(RemoteControlError::Retry(RemoteControlRetry::Status(
                    status,
                )));
            }
        }
        let grant =
            decode(reply.status, reply.body.as_bytes()).ok_or(RemoteControlError::InvalidGrant)?;
        let url = server_url(&grant.url)
            .filter(|url| url.path() == "/" && !grant.token.trim().is_empty())
            .ok_or(RemoteControlError::InvalidGrant)?;
        Ok(RemoteControlGrant {
            url,
            token: grant.token,
        })
    }

    /// Retained for callers with pre-cutover pairing state.
    pub async fn mint_pairing(&self, _server_id: &str) -> ProfileResult<OrbitPairingTicket> {
        Err(ProfileError::Unsupported)
    }

    /// Reads the environment's held session within 60 s, following a hold Operation when the
    /// Hub starts one. See [`crate::held_session`] for the rules; errors keep the Hub's
    /// status and code.
    pub async fn held_session(&self, server_id: &str) -> ProfileResult<OrbitHeldSession> {
        self.read_held_session(&HeldSessionRequest::new(server_id))
            .await
            .map_err(ProfileError::from)
    }

    /// Reads a held session with its typed errors: the known Instance, a shorter limit.
    pub async fn read_held_session(
        &self,
        request: &HeldSessionRequest,
    ) -> Result<OrbitHeldSession, HeldSessionError> {
        read_held_session(&*self.transport, request, std::future::pending()).await
    }

    /// [`Self::read_held_session`] that ends with [`HeldSessionError::Cancelled`] once `cancel`
    /// completes. Dropping the returned future also stops the read.
    pub async fn read_held_session_until<C>(
        &self,
        request: &HeldSessionRequest,
        cancel: C,
    ) -> Result<OrbitHeldSession, HeldSessionError>
    where
        C: Future<Output = ()>,
    {
        read_held_session(&*self.transport, request, cancel).await
    }

    async fn start_wake(
        &self,
        instance_id: i64,
    ) -> ProfileResult<super::thread_start::OrbitOperation> {
        use conn_hub_api::contract::{Reply, instance_wake};
        let request = contract_request(&instance_wake::OPERATION, &[&instance_id.to_string()])
            .map_err(|err| ProfileError::Unreachable(err.to_string()))?;
        let path = request.path.clone();
        let response = self
            .transport
            .send(request)
            .await
            .map_err(|err| ProfileError::Unreachable(err.to_string()))?;
        match instance_wake::decode(response.status, response.body.as_bytes()) {
            // The running Operation, read with its definition. The fields Conn follows come from
            // the record the definition decoded.
            Ok(Reply::Answer(op)) => {
                decode_operation(&serde_json::to_value(&op).unwrap_or(Value::Null), &path)
            }
            Ok(Reply::Refusal(code, body)) => Err(ProfileError::Hub {
                code: code.code.to_owned(),
                message: body.error.message,
                status: response.status,
            }),
            // An answer the definition does not document: another 2xx, an Operation state or
            // shape an older or newer Hub sends, a code it does not list, a body that is not
            // the Hub's. Read exactly as before; nothing is sent again.
            Err(_) => decode_operation(&response_data(&path, response)?, &path),
        }
    }

    /// Requests Orbit to wake a stopped Instance and returns the Operation UUID.
    pub async fn wake_instance(&self, instance_id: i64) -> ProfileResult<Option<String>> {
        Ok(Some(self.start_wake(instance_id).await?.id))
    }

    /// Requests Orbit to wake a stopped Instance and waits for the Operation to finish.
    pub async fn wake_and_wait_instance(&self, instance_id: i64) -> ProfileResult<()> {
        let op = self.start_wake(instance_id).await?;
        poll_operation(&*self.transport, op, Duration::from_secs(60)).await?;
        Ok(())
    }

    /// The connection plan for `server_id`, once the Hub confirms its held session.
    ///
    /// This is the one rule for every saved Orbit remote session on Mac and iPhone: a new
    /// connection opens only with the held session the Hub confirms now for this environment
    /// (`GET /api/v1/conn/environments/{id}/session`, following a `202` hold Operation and
    /// `409 conn.session_pending`). Any other end (a refusal, a missing environment, an
    /// unavailable Hub, a malformed or unknown answer, another environment's session) is an
    /// error, and no saved bearer stands in for it.
    pub async fn resolve_environment_connect(
        &self,
        server_id: &str,
    ) -> ProfileResult<EnvironmentConnectPlan> {
        self.resolve_environment_connect_for(HeldSessionRequest::new(server_id))
            .await
    }

    /// [`Self::resolve_environment_connect`] for a held-session read the caller describes: the
    /// Instance it expects and a shorter limit.
    pub async fn resolve_environment_connect_for(
        &self,
        request: HeldSessionRequest,
    ) -> ProfileResult<EnvironmentConnectPlan> {
        self.resolve_environment_connect_until(request, std::future::pending())
            .await
    }

    /// [`Self::resolve_environment_connect_for`] that ends without a plan once `cancel`
    /// completes.
    pub async fn resolve_environment_connect_until<C>(
        &self,
        request: HeldSessionRequest,
        cancel: C,
    ) -> ProfileResult<EnvironmentConnectPlan>
    where
        C: Future<Output = ()>,
    {
        let session = self
            .read_held_session_until(&request, cancel)
            .await
            .map_err(ProfileError::from)?;
        confirmed_plan(&request, session)
    }

    /// Reads unpushed git work directly from the Instance's Conn Server using the held session.
    pub async fn instance_work(&self, environment_id: &str) -> ProfileResult<Value> {
        let client = reqwest::Client::builder()
            .use_preconfigured_tls(
                super::hub::http_tls_config()
                    .map_err(|error| ProfileError::Unreachable(error.to_string()))?,
            )
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|error| ProfileError::Unreachable(error.to_string()))?;
        for retry in [false, true] {
            let session = self.held_session(environment_id).await?;
            let url = session
                .url
                .join("/api/orbit/work")
                .map_err(|_| invalid("/api/orbit/work"))?;
            let response = client
                .get(url)
                .bearer_auth(session.access_token)
                .send()
                .await
                .map_err(|error| ProfileError::Unreachable(error.to_string()))?;
            if response.status().as_u16() == 401 && !retry {
                continue;
            }
            if !response.status().is_success() {
                return Err(ProfileError::Hub {
                    code: "conn.work_read_failed".to_owned(),
                    message: format!(
                        "Conn Server answered {} while reading unpushed work.",
                        response.status()
                    ),
                    status: response.status().as_u16(),
                });
            }
            return response
                .json()
                .await
                .map_err(|_| invalid("/api/orbit/work"));
        }
        Err(invalid("/api/orbit/work"))
    }
}

/// The plan for a held session read for `request`. The shared read already refuses another
/// environment's session; this repeats the check where the plan is built.
fn confirmed_plan(
    request: &HeldSessionRequest,
    session: OrbitHeldSession,
) -> ProfileResult<EnvironmentConnectPlan> {
    if session.environment_id != request.environment_id {
        return Err(ProfileError::Hub {
            code: "conn.session_mismatch".to_owned(),
            message: "The Hub confirmed a session for another environment.".to_owned(),
            status: 200,
        });
    }
    Ok(EnvironmentConnectPlan {
        environment_id: session.environment_id,
        server_url: session.url,
        bearer: session.access_token,
    })
}

/// A bearer session held by Omega for a single Conn environment.
#[derive(Clone, PartialEq, Eq)]
pub struct OrbitHeldSession {
    pub environment_id: String,
    pub url: url::Url,
    pub access_token: String,
    pub expires_at: Option<String>,
}

impl std::fmt::Debug for OrbitHeldSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrbitHeldSession")
            .field("environment_id", &self.environment_id)
            .field("url", &self.url)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

pub(crate) fn server_url(raw: &str) -> Option<url::Url> {
    let url = url::Url::parse(raw).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

pub(crate) fn decode_node_target(row: &Value) -> Option<OrbitServerTarget> {
    // A Node's `id` is a UUID string, an Instance's is a number. Only Nodes have a `host`.
    if row.get("id").is_some_and(|id| !id.is_string())
        || row.get("host").and_then(Value::as_str).is_none()
    {
        return None;
    }
    let conn = row.get("conn")?.as_object()?;
    let server_id = conn.get("environment_id")?.as_str()?.trim().to_owned();
    if server_id.is_empty() {
        return None;
    }
    let url = server_url(conn.get("url")?.as_str()?)?.to_string();
    let node_name = row.get("name")?.as_str()?.to_owned();
    let label = conn
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&node_name)
        .to_owned();
    let is_primary_agent = conn
        .get("is_primary_agent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let roles = row
        .get("roles")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| item["status"] == "active")
                .filter_map(|item| item["role"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    Some(OrbitServerTarget {
        server_id,
        label,
        url,
        server_version: None,
        registered_by: Some(node_name.clone()),
        status: OrbitTargetStatus::Registered,
        cleanup_pending: false,
        kind: OrbitTargetKind::Node {
            node_name,
            roles,
            is_primary_agent,
        },
    })
}

pub(crate) fn decode_instance_target(
    row: &Value,
    project_name: Option<&str>,
) -> Option<OrbitServerTarget> {
    if row["status"] != "active" {
        return None;
    }
    let id = row["id"].as_i64()?;
    let name = row["name"].as_str()?.to_owned();
    let node = row["node"].as_str().map(str::to_owned);
    let server_id = row["conn"]["environment_id"].as_str()?.to_owned();
    let url = server_url(row["conn"]["url"].as_str()?)?.to_string();
    let power_state = match row["power"].as_str() {
        Some("awake") => Some(PowerState::Running),
        Some("asleep") => Some(PowerState::Stopped),
        _ => None,
    };
    Some(OrbitServerTarget {
        server_id,
        label: name.clone(),
        url,
        server_version: None,
        registered_by: node.clone(),
        status: OrbitTargetStatus::Registered,
        cleanup_pending: false,
        kind: OrbitTargetKind::Instance {
            instance_id: id,
            instance_name: name,
            project_id: row["project_id"].as_i64(),
            project_name: project_name.map(str::to_owned),
            project_slug: row["project"].as_str().map(str::to_owned),
            node_name: node,
            instance_url: row["url"].as_str().map(str::to_owned),
            power_state,
        },
    })
}

/// One Fleet inventory record for any authorized Instance row with a positive ID and a name.
/// [`decode_instance_target`] keeps the stricter rule for what may be connected to.
pub(crate) fn decode_instance_record(
    row: &Value,
    project_name: Option<&str>,
) -> Option<OrbitFleetInstance> {
    let instance_id = row["id"].as_i64().filter(|id| *id > 0)?;
    let name = row["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let status = row["status"].as_str().unwrap_or("unknown").to_owned();
    let power_state = match row["power"].as_str() {
        Some("awake") => Some(PowerState::Running),
        Some("asleep") => Some(PowerState::Stopped),
        _ => None,
    };
    let environment_id = row["conn"]["environment_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let has_conn_server =
        environment_id.is_some() && row["conn"]["url"].as_str().and_then(server_url).is_some();
    let availability = if status != "active" {
        OrbitInstanceAvailability::Unavailable
    } else if !has_conn_server {
        OrbitInstanceAvailability::NoConnServer
    } else if power_state == Some(PowerState::Stopped) {
        OrbitInstanceAvailability::Sleeping
    } else {
        OrbitInstanceAvailability::Awake
    };
    Some(OrbitFleetInstance {
        instance_id,
        name,
        project_id: row["project_id"].as_i64(),
        project_name: project_name.map(str::to_owned),
        project_slug: row["project"].as_str().map(str::to_owned),
        node_name: row["node"].as_str().map(str::to_owned),
        status,
        power_state,
        remote_control_ready: row["remote_control"] == "ready",
        environment_id,
        availability,
    })
}

/// The Fleet inventory of `rows`, one record per Hub Instance ID, sorted by Node, title and ID.
pub(crate) fn decode_instance_inventory(
    rows: &[Value],
    project_names: &std::collections::HashMap<i64, &str>,
) -> Vec<OrbitFleetInstance> {
    let mut seen = std::collections::HashSet::new();
    let mut records: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            let project_name = row["project_id"]
                .as_i64()
                .and_then(|id| project_names.get(&id).copied());
            decode_instance_record(row, project_name)
        })
        .filter(|record| seen.insert(record.instance_id))
        .collect();
    records.sort_by(|a, b| {
        let key = |r: &OrbitFleetInstance| {
            (
                r.node_name.as_deref().unwrap_or("").to_ascii_lowercase(),
                r.display_title().to_ascii_lowercase(),
                r.instance_id,
            )
        };
        key(a).cmp(&key(b))
    });
    records
}

fn invalid(path: &str) -> ProfileError {
    ProfileError::InvalidResponse {
        path: path.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::hub::{BoxFuture, HubError, HubResponse};

    struct MockHub {
        handler: Mutex<Box<dyn FnMut(HubRequest) -> Result<HubResponse, HubError> + Send>>,
    }

    impl MockHub {
        fn new(
            f: impl FnMut(HubRequest) -> Result<HubResponse, HubError> + Send + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                handler: Mutex::new(Box::new(f)),
            })
        }
    }

    impl HubTransport for MockHub {
        fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            let res = (self.handler.lock().unwrap_or_else(|e| e.into_inner()))(request);
            Box::pin(async move { res })
        }
    }

    fn rows(data: serde_json::Value) -> Result<HubResponse, HubError> {
        Ok(HubResponse {
            status: 200,
            body: serde_json::json!({"data": data, "meta": {"next_cursor": null}}).to_string(),
        })
    }

    fn refusal(status: u16, code: &str) -> Result<HubResponse, HubError> {
        Ok(HubResponse {
            status,
            body: serde_json::json!({"error": {"code": code, "message": code}}).to_string(),
        })
    }

    /// A Node-registry denial wins over an outage of its sibling registries, whichever answers
    /// first, so a `503` from `/projects` never hides it.
    #[tokio::test]
    async fn a_node_registry_denial_wins_over_a_sibling_outage() {
        let transport = MockHub::new(|request| match request.path.as_str() {
            "/nodes" => refusal(403, "node_access.required"),
            "/projects" | "/instances" => refusal(503, "http.503"),
            other => panic!("unexpected path: {other}"),
        });
        let client = OrbitFleetClient::new(transport);
        let err = client.list_fleet(None).await.expect_err("denied");
        assert!(
            matches!(&err, ProfileError::Hub { status: 403, code, .. } if code == "node_access.required"),
            "the /nodes denial is the answer: {err:?}"
        );
        let err = client.list_nodes(None).await.expect_err("denied");
        assert!(matches!(err, ProfileError::Hub { status: 403, .. }));
    }

    /// The Node registry alone answers which host Nodes this device holds: a `/projects` outage
    /// neither hides an empty grant nor reaches `list_nodes`.
    #[tokio::test]
    async fn list_nodes_reads_only_the_node_registry() {
        let transport = MockHub::new(|request| match request.path.as_str() {
            "/nodes" => rows(serde_json::json!([])),
            "/projects" | "/instances" => refusal(503, "http.503"),
            other => panic!("unexpected path: {other}"),
        });
        let client = OrbitFleetClient::new(transport);
        let fleet = client.list_nodes(None).await.expect("nodes answered");
        assert!(fleet.nodes.is_empty(), "no Node is granted");
        assert!(fleet.instances.is_empty());
        let err = client
            .list_fleet(None)
            .await
            .expect_err("a sibling is down");
        assert!(
            matches!(err, ProfileError::Hub { status: 503, .. }),
            "{err:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn held_session_polls_uuid_then_rereads_session() {
        let session_path = "/environments/env-demo/session";
        let id = "9e0ca5d8-da15-4f2c-a30a-5e11629c94ec";
        let mut calls = 0;
        let transport = MockHub::new(move |request| {
            assert!(super::super::hub::checked_url(&request).is_ok());
            let (path, status, data) = match calls {
                0 => (
                    session_path,
                    202,
                    // The Hub's Operation shape (`contracts/conn-session.json`, `pending`).
                    serde_json::json!({
                        "id": id, "node": "dev", "kind": "conn.session_hold",
                        "input": {"held_id": 7, "instance_id": 42, "consumer": "phone"},
                        "status": "running", "result": null, "error": null, "error_code": null,
                        "created_at": "2026-01-01T00:00:00+00:00", "finished_at": null,
                        "poll_after_seconds": 2
                    }),
                ),
                1 => {
                    assert!(request.root);
                    assert_eq!(request.path, format!("/operations/{id}"));
                    (
                        "/operations/9e0ca5d8-da15-4f2c-a30a-5e11629c94ec",
                        200,
                        serde_json::json!({
                            "id": id, "node": "dev", "kind": "conn.session_hold",
                            "input": {"held_id": 7, "instance_id": 42, "consumer": "phone"},
                            "status": "succeeded",
                            "result": {"instance_id": 42, "consumer": "phone"},
                            "error": null, "error_code": null,
                            "created_at": "2026-01-01T00:00:00+00:00",
                            "finished_at": "2026-01-01T00:00:01+00:00",
                            "poll_after_seconds": null, "progress": []
                        }),
                    )
                }
                2 => (
                    session_path,
                    200,
                    serde_json::json!({
                        "environment_id":"env-demo","url":"http://10.44.0.5:3800","token_type":"Bearer",
                        "access_token":"fixture-secret","expires_at":null
                    }),
                ),
                _ => panic!("unexpected call"),
            };
            calls += 1;
            assert_eq!(request.path, path);
            Ok(HubResponse {
                status,
                body: serde_json::json!({"data":data}).to_string(),
            })
        });
        let start = tokio::time::Instant::now();
        let held = OrbitFleetClient::new(transport)
            .held_session("env-demo")
            .await
            .expect("held");
        assert!(start.elapsed() >= Duration::from_secs(2));
        assert_eq!(held.access_token, "fixture-secret");
        assert!(!format!("{held:?}").contains("fixture-secret"));
    }

    #[test]
    fn deserializes_legacy_orbit_targets_without_agent_fields() {
        let legacy_target_json = serde_json::json!({
            "server_id": "node-nick",
            "label": "nick",
            "url": "http://10.44.0.6:3773",
            "server_version": "0.1.7",
            "registered_by": "nick",
            "status": "registered",
            "cleanup_pending": false,
            "kind": {
                "kind": "node",
                "node_name": "nick"
            }
        })
        .to_string();
        let target: OrbitServerTarget =
            serde_json::from_str(&legacy_target_json).expect("legacy OrbitServerTarget");
        assert!(target.is_node());
        assert!(target.roles().is_empty());
        assert!(!target.has_agent_role());
    }

    fn make_node(
        server_id: &str,
        label: &str,
        node_name: &str,
        roles: &[&str],
        status: OrbitTargetStatus,
        cleanup_pending: bool,
    ) -> OrbitServerTarget {
        OrbitServerTarget {
            server_id: server_id.to_owned(),
            label: label.to_owned(),
            url: format!("http://10.44.0.10:3773/{server_id}"),
            server_version: Some("0.1.7".to_owned()),
            registered_by: Some(node_name.to_owned()),
            status,
            cleanup_pending,
            kind: OrbitTargetKind::Node {
                node_name: node_name.to_owned(),
                roles: roles.iter().map(|r| (*r).to_owned()).collect(),
                is_primary_agent: false,
            },
        }
    }

    fn as_primary(mut node: OrbitServerTarget) -> OrbitServerTarget {
        if let OrbitTargetKind::Node {
            is_primary_agent, ..
        } = &mut node.kind
        {
            *is_primary_agent = true;
        }
        node
    }

    fn make_instance(server_id: &str, label: &str, instance_id: i64) -> OrbitServerTarget {
        OrbitServerTarget {
            server_id: server_id.to_owned(),
            label: label.to_owned(),
            url: format!("http://10.44.0.10:3800/{server_id}"),
            server_version: Some("0.1.7".to_owned()),
            registered_by: Some("beast".to_owned()),
            status: OrbitTargetStatus::Registered,
            cleanup_pending: false,
            kind: OrbitTargetKind::Instance {
                instance_id,
                instance_name: label.to_owned(),
                project_id: Some(1),
                project_name: Some("Orbit".to_owned()),
                project_slug: Some("orbit".to_owned()),
                node_name: Some("beast".to_owned()),
                instance_url: None,
                power_state: Some(PowerState::Running),
            },
        }
    }

    #[test]
    fn select_primary_agent_node_prefers_primary_then_sole_agent_then_local() {
        let nick = make_node(
            "node-nick",
            "nick",
            "nick",
            &[],
            OrbitTargetStatus::Registered,
            false,
        );
        let beast_agent = make_node(
            "node-beast",
            "beast",
            "beast",
            &["router", "agent"],
            OrbitTargetStatus::Registered,
            false,
        );
        let mini_agent = make_node(
            "node-mini",
            "mini",
            "mini",
            &["agent"],
            OrbitTargetStatus::Registered,
            false,
        );
        let instance = make_instance("inst-1", "orbit / main", 42);

        // 1. The Hub's primary agent wins over the local node and the alphabetical order.
        let targets = vec![
            instance.clone(),
            nick.clone(),
            beast_agent.clone(),
            as_primary(mini_agent.clone()),
        ];
        assert_eq!(
            select_primary_agent_node(&targets, Some("nick")).map(|n| n.server_id.as_str()),
            Some("node-mini"),
            "is_primary_agent wins over the local node and the other agent node"
        );
        assert_eq!(
            select_primary_agent_node(&targets, None).map(|n| n.server_id.as_str()),
            Some("node-mini"),
            "iOS caller (no local_node_name) picks the primary agent node"
        );

        // 2. No primary and exactly one agent-role node: that node.
        let one_agent = vec![instance.clone(), nick.clone(), beast_agent.clone()];
        assert_eq!(
            select_primary_agent_node(&one_agent, Some("nick")).map(|n| n.server_id.as_str()),
            Some("node-beast"),
            "the only agent-role node wins over the local node"
        );

        // No primary and several agent-role nodes: no guess, only the local fallback.
        let two_agents = vec![beast_agent, mini_agent, nick.clone()];
        assert_eq!(
            select_primary_agent_node(&two_agents, Some("nick")).map(|n| n.server_id.as_str()),
            Some("node-nick"),
            "several agent nodes without a primary fall back to the local node"
        );
        assert_eq!(
            select_primary_agent_node(&two_agents, None),
            None,
            "several agent nodes without a primary and no local node: None"
        );

        // 3. No `"agent"`-role node: desktop falls back to local registered node; iOS gets None.
        let no_agents = vec![
            instance,
            make_node(
                "node-beast",
                "beast",
                "beast",
                &["router"],
                OrbitTargetStatus::Registered,
                false,
            ),
            nick,
        ];
        assert_eq!(
            select_primary_agent_node(&no_agents, Some("NICK")).map(|n| n.server_id.as_str()),
            Some("node-nick"),
            "desktop falls back to matching local node case-insensitively"
        );
        assert_eq!(
            select_primary_agent_node(&no_agents, Some("iphone")),
            None,
            "iOS node name not hosting conn-server returns None when no agent-role node exists"
        );
        assert_eq!(
            select_primary_agent_node(&no_agents, None),
            None,
            "unset local_node_name returns None when no agent-role node exists"
        );
        assert_eq!(
            select_primary_agent_node(&no_agents, Some("   ")),
            None,
            "whitespace-only local_node_name is treated as unset"
        );
        assert_eq!(
            select_primary_agent_node(&[], Some("nick")),
            None,
            "empty target list returns None"
        );
    }

    #[test]
    fn select_primary_agent_node_skips_expired_cleanup_and_instances() {
        let expired_agent = make_node(
            "node-mini",
            "mini",
            "mini",
            &["agent"],
            OrbitTargetStatus::SessionExpired,
            false,
        );
        let cleaning_agent = make_node(
            "node-old",
            "old",
            "old",
            &["agent"],
            OrbitTargetStatus::Registered,
            true,
        );
        let healthy_agent = make_node(
            "node-beast",
            "beast",
            "beast",
            &["agent"],
            OrbitTargetStatus::Registered,
            false,
        );
        let instance = make_instance("inst-99", "orbit / task", 99);

        let targets = vec![
            expired_agent.clone(),
            cleaning_agent.clone(),
            instance.clone(),
            healthy_agent.clone(),
        ];
        assert_eq!(
            select_primary_agent_node(&targets, None).map(|n| n.server_id.as_str()),
            Some("node-beast"),
            "expired and cleanup_pending agent nodes are skipped"
        );

        let only_unusable = vec![expired_agent, cleaning_agent, instance];
        assert_eq!(
            select_primary_agent_node(&only_unusable, Some("mini")),
            None,
            "expired local node is not selected"
        );

        let other_agent = make_node(
            "node-zed",
            "zed",
            "zed",
            &["agent"],
            OrbitTargetStatus::Registered,
            false,
        );
        let remote_agents =
            OrbitFleet::from_targets(vec![healthy_agent.clone(), other_agent], Some("nick"));
        assert_eq!(
            remote_agents.primary_agent_node(),
            None,
            "two unmarked remote agent nodes and no local node: no guess"
        );
        assert_eq!(
            select_primary_agent_node(&remote_agents.nodes, Some("nick")),
            None,
            "the standalone selector agrees"
        );

        let fleet = OrbitFleet::from_targets(vec![healthy_agent], Some("nick"));
        assert_eq!(
            fleet
                .select_primary_agent_node(Some("nick"))
                .map(|n| n.server_id.as_str()),
            Some("node-beast"),
            "OrbitFleet::select_primary_agent_node delegates consistently"
        );
    }

    #[tokio::test]
    async fn list_fleet_decodes_granted_host_nodes_and_instances() {
        let transport = MockHub::new(|request| {
            let data = match request.path.as_str() {
                "/nodes" => serde_json::json!([
                    {
                        "name": "agent",
                        "host": "10.44.0.17",
                        "wireguard_ip": "10.44.0.17",
                        "online": false,
                        "roles": [],
                        "conn": {
                            "environment_id": "env-agent",
                            "label": "agent",
                            "url": "http://10.44.0.17:3773",
                            "is_primary_agent": true
                        }
                    },
                    {
                        "name": "nick",
                        "host": "10.44.0.6",
                        "wireguard_ip": "10.44.0.6",
                        "online": false,
                        "roles": [],
                        "conn": {
                            "environment_id": "env-nick",
                            "label": "nick",
                            "url": "http://10.44.0.6:3773",
                            "is_primary_agent": false
                        }
                    },
                    {
                        "name": "vpn",
                        "host": "10.44.0.1",
                        "wireguard_ip": "10.44.0.1",
                        "online": true,
                        "roles": [{"role": "vpn", "status": "active"}],
                        "conn": null
                    }
                ]),
                "/instances" => serde_json::json!([
                    {
                        "id": 42,
                        "project_id": 7,
                        "project": "orbit",
                        "node": "beast",
                        "name": "default",
                        "status": "active",
                        "power": "awake",
                        "conn": {
                            "environment_id": "env-inst-42",
                            "url": "http://10.44.0.7:3800"
                        }
                    },
                    {
                        "id": 43, "project_id": 7, "project": "orbit", "node": "beast",
                        "name": "task-43", "status": "active", "power": "asleep",
                        "conn": {"environment_id": "env-inst-43", "url": "http://10.44.0.7:3801"}
                    },
                    {
                        "id": 44, "project_id": 7, "project": "orbit", "node": "beast",
                        "name": "task-44", "status": "failed", "power": "asleep",
                        "conn": {"environment_id": "env-inst-44", "url": "http://10.44.0.7:3802"}
                    },
                    {
                        "id": 45, "project_id": 7, "project": "orbit", "node": "mini",
                        "name": "task-45", "status": "active", "power": "awake", "conn": null
                    },
                    {"id": 0, "name": "bogus", "status": "active"},
                    {"id": 46, "name": "  ", "status": "active"}
                ]),
                "/projects" => serde_json::json!([{"id": 7, "name": "Orbit"}]),
                other => panic!("unexpected path: {other}"),
            };
            Ok(HubResponse {
                status: 200,
                body: serde_json::json!({"data": data}).to_string(),
            })
        });
        let fleet = OrbitFleetClient::new(transport)
            .list_fleet(None)
            .await
            .expect("fleet");
        assert_eq!(fleet.nodes.len(), 2);
        // Connection targets keep the strict rule: active with a Conn Server (awake or asleep).
        let mut targets: Vec<_> = fleet
            .instances
            .iter()
            .filter_map(|t| t.instance_id())
            .collect();
        targets.sort_unstable();
        assert_eq!(targets, [42, 43]);
        // The inventory holds every authorized record with a positive ID and a name.
        let inventory: Vec<_> = fleet
            .inventory
            .iter()
            .map(|r| (r.instance_id, r.availability))
            .collect();
        assert_eq!(
            inventory,
            [
                (42, OrbitInstanceAvailability::Awake),
                (43, OrbitInstanceAvailability::Sleeping),
                (44, OrbitInstanceAvailability::Unavailable),
                (45, OrbitInstanceAvailability::NoConnServer),
            ]
        );
        let conn_server_less = fleet
            .inventory_instance(45)
            .expect("Conn Server-less record");
        assert_eq!(conn_server_less.environment_id, None);
        assert_eq!(conn_server_less.node_name.as_deref(), Some("mini"));
        assert_eq!(conn_server_less.display_title(), "Orbit / task-45");
        assert_eq!(
            fleet.inventory_instance(44).map(|r| r.status.as_str()),
            Some("failed")
        );
        assert!(fleet.inventory_instance(0).is_none());
        assert_eq!(
            fleet
                .select_primary_agent_node(None)
                .map(|n| n.server_id.as_str()),
            Some("env-agent")
        );
        assert!(
            fleet
                .find_by_server_id("env-nick")
                .is_some_and(|t| t.is_node())
        );
        assert!(
            fleet
                .find_by_server_id("env-inst-42")
                .is_some_and(|t| t.is_instance())
        );
    }

    #[tokio::test]
    async fn screen_discovery_requires_running_and_ready_without_factory() {
        let mut stopped = false;
        let transport = MockHub::new(move |request| match request.path.as_str() {
            "/nodes" => rows(serde_json::json!([
                {"name":"studio","host":"studio","platform":"macos","online":true,"wireguard_ip":"10.44.0.18"},
                {"name":"other","host":"other","platform":"linux","online":true,"wireguard_ip":"10.44.0.19"}
            ])),
            "/projects" => rows(serde_json::json!([])),
            "/instances" => {
                let power = if stopped { "asleep" } else { "awake" };
                stopped = true;
                rows(serde_json::json!([
                    {"id":1,"name":"vm","node":"studio","status":"active","power":power,"remote_control":"ready"},
                    {"id":2,"name":"off","node":"studio","status":"active","power":"awake","remote_control":"not_ready"},
                    {"id":3,"name":"old","node":"studio","status":"active","power":"awake","remote_control":"stale"},
                    {"id":4,"name":"other","node":"other","status":"active","power":"awake","remote_control":"ready"},
                    {"id":5,"name":"unknown","node":"studio","status":"active","remote_control":"ready"},
                    {"id":6,"name":"gone","node":"studio","status":"destroying","power":"awake","remote_control":"ready"}
                ]))
            }
            path => panic!("unexpected discovery request {path}"),
        });
        let client = OrbitFleetClient::new(transport);
        let fleet = client.list_fleet(None).await.unwrap();
        assert!(fleet.instances.is_empty());
        assert_eq!(
            fleet
                .screen_discovery_instances()
                .map(|vm| vm.instance_id)
                .collect::<Vec<_>>(),
            [1]
        );
        let updated = client.list_fleet(None).await.unwrap();
        assert!(updated.screen_discovery_instances().next().is_none());
    }

    /// The Hub gives every Node a UUID string `id`. Both fleet reads offer a registered host once,
    /// and still refuse Instance rows, unusable URLs and hosts without a registration.
    #[tokio::test]
    async fn both_fleet_reads_accept_registered_nodes_with_uuids() {
        let client = OrbitFleetClient::new(MockHub::new(|request| {
            let conn = |environment: &str, url: &str| {
                serde_json::json!({"environment_id": environment, "label": null, "url": url,
                                   "is_primary_agent": false})
            };
            match request.path.as_str() {
                "/nodes" => rows(serde_json::json!([
                    {"id": "00000000-0000-4000-8000-000000000001", "name": "studio",
                     "host": "10.44.0.17", "roles": [],
                     "conn": conn("env-studio", "http://10.44.0.17:3773")},
                    {"id": 42, "name": "numeric", "host": "10.44.0.18", "roles": [],
                     "conn": conn("env-numeric", "http://10.44.0.18:3773")},
                    {"id": "00000000-0000-4000-8000-000000000003", "name": "bad-url",
                     "host": "10.44.0.19", "roles": [],
                     "conn": conn("env-bad-url", "ftp://10.44.0.19:3773")},
                    {"id": "00000000-0000-4000-8000-000000000004", "name": "no-environment",
                     "host": "10.44.0.20", "roles": [],
                     "conn": conn(" ", "http://10.44.0.20:3773")},
                    {"id": "00000000-0000-4000-8000-000000000005", "name": "not-granted",
                     "host": "10.44.0.21", "roles": [], "conn": null},
                    {"id": "00000000-0000-4000-8000-000000000006", "name": "unregistered",
                     "host": "10.44.0.22", "roles": []}
                ])),
                "/instances" => rows(serde_json::json!([
                    {"id": 43, "name": "task-43", "node": "studio", "status": "active",
                     "power": "awake",
                     "conn": {"environment_id": "env-inst-43", "url": "http://10.44.0.17:3801"}}
                ])),
                "/projects" => rows(serde_json::json!([])),
                other => panic!("unexpected path: {other}"),
            }
        }));
        let ids = |targets: &[OrbitServerTarget]| -> Vec<String> {
            targets.iter().map(|t| t.server_id.clone()).collect()
        };

        let nodes = client.list_nodes(None).await.expect("nodes");
        assert_eq!(ids(&nodes.nodes), ["env-studio"]);
        assert!(nodes.instances.is_empty());

        let fleet = client.list_fleet(None).await.expect("fleet");
        assert_eq!(ids(&fleet.nodes), ["env-studio"]);
        assert_eq!(ids(&fleet.instances), ["env-inst-43"]);
        assert_eq!(fleet.nodes, nodes.nodes);
        assert_eq!(fleet.nodes[0].node_name(), Some("studio"));
        assert_eq!(fleet.nodes[0].url, "http://10.44.0.17:3773/");
    }

    #[tokio::test]
    async fn node_remote_control_reads_reports_and_requests_a_host_grant() {
        let client = OrbitFleetClient::new(MockHub::new(|request| match request.path.as_str() {
            "/nodes" => rows(serde_json::json!([
                {"name":"old","host":"old"},
                {"name":"mini","host":"mini","settings":{"remote_control":true},"remote_control":"needs_permissions"}
            ])),
            _ => {
                assert_eq!(
                    request,
                    HubRequest::post("/nodes/mini/remote-control/token").at_root()
                );
                answer(
                    200,
                    serde_json::json!({"data":{"token":"synthetic","expires_at":1766000060,"url":"http://10.44.0.9:3780"}}),
                )
            }
        }));
        let nodes = client.list_nodes(None).await.unwrap().registry_nodes;
        assert!(!nodes[0].remote_control_enabled);
        assert!(nodes[0].remote_control.is_none());
        assert!(nodes[1].remote_control_enabled);
        assert_eq!(
            nodes[1].remote_control.as_deref(),
            Some("needs_permissions")
        );
        let grant = client.node_remote_control_token("mini").await.unwrap();
        assert_eq!(grant.url.as_str(), "http://10.44.0.9:3780/");
        assert!(grant.token == "synthetic");
        assert!(!format!("{grant:?}").contains(&grant.token));
    }

    #[tokio::test]
    async fn devices_registry_refresh_reads_switches_and_effective_platforms() {
        // Each refresh reads what Hub decided then: Simulators on and starting, ready, then offline.
        let mut reads = 0;
        let client = OrbitFleetClient::new(MockHub::new(move |request| {
            assert_eq!(
                request,
                HubRequest::get("/nodes")
                    .at_root()
                    .with_query("limit", "200")
            );
            reads += 1;
            let (online, devices) = match reads {
                1 => (true, serde_json::json!({"ios": "starting"})),
                2 => (
                    true,
                    serde_json::json!({"ios": "ready", "android": "android_sdk_missing"}),
                ),
                3 => (
                    false,
                    serde_json::json!({"ios": "offline", "android": "offline"}),
                ),
                _ => (true, serde_json::json!({"ios": "from_a_newer_hub"})),
            };
            rows(serde_json::json!([
                {"name": "old", "host": "old"},
                {"name": "mini", "host": "mini", "online": online, "platform": "macos",
                 "settings": {"remote_control": false, "devices": true, "devices_allow_agents": false},
                 "devices": devices}
            ]))
        }));
        use DevicePlatformStatus as Status;
        for (online, ios, android) in [
            (true, Status::Starting, None),
            (true, Status::Ready, Some(Status::AndroidSdkMissing)),
            (false, Status::Offline, Some(Status::Offline)),
            (true, Status::Unknown, None),
        ] {
            let nodes = client.list_nodes(None).await.unwrap().registry_nodes;
            assert!(!nodes[0].devices_enabled);
            assert_eq!(nodes[0].devices, OrbitNodeDevices::default());
            let mini = &nodes[1];
            assert!(mini.devices_enabled);
            assert!(!mini.remote_control_enabled && !mini.devices_allow_agents);
            assert_eq!(mini.online, online);
            assert_eq!(
                mini.devices,
                OrbitNodeDevices {
                    ios: Some(ios),
                    android
                }
            );
        }
    }

    #[tokio::test]
    async fn devices_token_requests_one_scoped_grant_for_the_relay() {
        for (access, scope) in [
            (DeviceAccess::Read, "read"),
            (DeviceAccess::Operate, "operate"),
        ] {
            let client = OrbitFleetClient::new(MockHub::new(move |request| {
                assert_eq!(
                    request,
                    HubRequest::post("/nodes/mini/devices/token")
                        .at_root()
                        .with_query("scope", scope)
                );
                answer(
                    200,
                    serde_json::json!({"data": {"token": "synthetic", "expires_at": 1766000060, "url": "http://10.44.0.9:3790"}}),
                )
            }));
            let grant = client.node_device_token("mini", access).await.unwrap();
            assert_eq!(grant.url.as_str(), "http://10.44.0.9:3790/");
            assert!(grant.token == "synthetic");
            assert!(!format!("{grant:?}").contains(&grant.token));
        }
        // The Screen port, and any path, is no device relay.
        for url in ["http://10.44.0.9:3780", "http://10.44.0.9:3790/proxy"] {
            let client = OrbitFleetClient::new(MockHub::new(move |_| {
                answer(
                    200,
                    serde_json::json!({"data": {"token": "synthetic", "expires_at": 1766000060, "url": url}}),
                )
            }));
            assert_eq!(
                client
                    .node_device_token("mini", DeviceAccess::Read)
                    .await
                    .unwrap_err(),
                DeviceGrantError::InvalidGrant
            );
        }
    }

    #[tokio::test]
    async fn devices_token_refusals_keep_their_meaning() {
        for (status, code, error) in [
            (403, "node_access.required", DeviceGrantError::AccessRemoved),
            (404, "not_found", DeviceGrantError::Unavailable),
            (409, "devices.unavailable", DeviceGrantError::Unavailable),
            (
                409,
                "node.unsupported_platform",
                DeviceGrantError::Unavailable,
            ),
            (409, "node.offline", DeviceGrantError::Offline),
            (503, "busy", DeviceGrantError::Retry),
        ] {
            let client = OrbitFleetClient::new(MockHub::new(move |_| refusal(status, code)));
            assert_eq!(
                client
                    .node_device_token("mini", DeviceAccess::Operate)
                    .await
                    .unwrap_err(),
                error
            );
        }
    }

    #[tokio::test]
    async fn devices_switch_changes_alone_and_reads_the_new_record() {
        let client = OrbitFleetClient::new(MockHub::new(|request| {
            assert_eq!(
                request,
                HubRequest::patch("/nodes/mini/settings")
                    .at_root()
                    .with_body(r#"{"devices":true}"#)
            );
            answer(
                200,
                serde_json::json!({"data": {"name": "mini", "host": "mini", "online": true,
                    "settings": {"remote_control": false, "devices": true, "devices_allow_agents": false}}}),
            )
        }));
        let node = client
            .update_node_switches(
                "mini",
                NodeSwitches {
                    devices: Some(true),
                    ..NodeSwitches::default()
                },
            )
            .await
            .unwrap();
        assert!(node.devices_enabled && !node.remote_control_enabled);
    }

    #[tokio::test]
    async fn devices_tools_and_reachability_come_from_hub_records() {
        let client = OrbitFleetClient::new(MockHub::new(|request| {
            if request.path == "/nodes" {
                return rows(serde_json::json!([
                    {"name": "seen", "host": "a", "last_seen": "2026-12-26T09:00:00Z",
                     "agent": {"state": "online", "since": null}},
                    {"name": "away", "host": "b", "last_seen": null,
                     "agent": {"state": "offline", "since": "2026-12-26T08:00:00Z"}},
                    {"name": "operator", "host": "c", "agent": {"state": "agentless", "since": null}}
                ]));
            }
            assert_eq!(
                request,
                HubRequest::get("/tools")
                    .at_root()
                    .with_query("node", "mini")
            );
            rows(serde_json::json!([
                {"id": 1, "manager": "npm", "package": "agent-device", "status": "failed",
                 "installed_version": null, "error_code": "tool.manager_failed"}
            ]))
        }));
        let nodes = client.list_nodes(None).await.unwrap().registry_nodes;
        assert_eq!(nodes[0].last_seen.as_deref(), Some("2026-12-26T09:00:00Z"));
        assert_eq!(nodes[1].last_seen.as_deref(), Some("2026-12-26T08:00:00Z"));
        assert_eq!(
            nodes.iter().map(|node| node.managed).collect::<Vec<_>>(),
            [true, true, false]
        );
        let tools = client.node_tools("mini").await.unwrap();
        assert_eq!(tools[0].package, "agent-device");
        assert_eq!(tools[0].error_code.as_deref(), Some("tool.manager_failed"));
    }

    #[tokio::test]
    async fn remote_control_token_classifies_only_hub_denials_as_terminal() {
        use RemoteControlRetry::{NotAwake, Status};
        for (status, code, error, label) in [
            (
                401,
                "auth.unauthorized",
                RemoteControlError::Unauthorized,
                "hub_unauthorized",
            ),
            (
                403,
                "node_access.required",
                RemoteControlError::AccessRemoved,
                "access_removed",
            ),
            (
                404,
                "not_found",
                RemoteControlError::Unavailable,
                "unavailable",
            ),
            (
                409,
                "remote_control.unavailable",
                RemoteControlError::Unavailable,
                "unavailable",
            ),
            (
                409,
                "node.unsupported_platform",
                RemoteControlError::UnsupportedPlatform,
                "unsupported_platform",
            ),
            (
                409,
                "instance.lifecycle_conflict",
                RemoteControlError::Retry(NotAwake),
                "not_awake",
            ),
            (
                409,
                "other",
                RemoteControlError::Retry(Status(409)),
                "hub_http_409",
            ),
            (
                500,
                "internal",
                RemoteControlError::Retry(Status(500)),
                "hub_http_500",
            ),
            (
                503,
                "busy",
                RemoteControlError::Retry(Status(503)),
                "hub_http_503",
            ),
        ] {
            let client = OrbitFleetClient::new(MockHub::new(move |request| {
                assert_eq!(
                    request,
                    HubRequest::post("/instances/12/remote-control/token").at_root()
                );
                refusal(status, code)
            }));
            let refused = client.remote_control_token(12).await.unwrap_err();
            assert_eq!(refused, error, "{status} {code}");
            assert_eq!(refused.label(), label);
            assert_eq!(
                refused.is_retryable(),
                matches!(error, RemoteControlError::Retry(_)),
                "{status} {code}"
            );
            // The Hub's body (here its code as the message) never reaches the reason.
            assert!(!refused.to_string().contains(code), "{refused}");
        }
        let unreachable = OrbitFleetClient::new(MockHub::new(|_| {
            Err(HubError::Network("synthetic outage".to_owned()))
        }));
        let refused = unreachable.remote_control_token(12).await.unwrap_err();
        assert_eq!(
            refused,
            RemoteControlError::Retry(RemoteControlRetry::Transport)
        );
        assert!(refused.is_retryable());
        assert_eq!(refused.to_string(), "could not reach the Hub");
    }

    #[test]
    fn decode_instance_record_reports_availability_without_changing_targets() {
        let row = |status: &str, power: &str, conn: Value| {
            serde_json::json!({
                "id": 7, "name": "main", "status": status, "power": power, "conn": conn
            })
        };
        let conn_server =
            serde_json::json!({"environment_id": "env-7", "url": "http://10.0.0.1:3800"});
        let cases = [
            (
                row("active", "awake", conn_server.clone()),
                OrbitInstanceAvailability::Awake,
                true,
            ),
            (
                row("active", "asleep", conn_server.clone()),
                OrbitInstanceAvailability::Sleeping,
                true,
            ),
            (
                row("archived", "awake", conn_server),
                OrbitInstanceAvailability::Unavailable,
                false,
            ),
            (
                row("active", "awake", Value::Null),
                OrbitInstanceAvailability::NoConnServer,
                false,
            ),
            (
                row(
                    "active",
                    "awake",
                    serde_json::json!({"environment_id": "env-7", "url": "not a url"}),
                ),
                OrbitInstanceAvailability::NoConnServer,
                false,
            ),
        ];
        for (row, availability, connectable) in cases {
            let record = decode_instance_record(&row, None).expect("record");
            assert_eq!(record.availability, availability, "{row}");
            assert_eq!(record.instance_id, 7);
            assert_eq!(record.display_title(), "main");
            assert_eq!(
                decode_instance_target(&row, None).is_some(),
                connectable,
                "{row}"
            );
        }
        assert!(
            decode_instance_record(&serde_json::json!({"id": -3, "name": "x"}), None).is_none()
        );
    }

    #[test]
    fn decode_instance_inventory_dedupes_ids_and_sorts_by_node_then_title() {
        let rows = vec![
            serde_json::json!({"id": 3, "name": "b", "node": "mini", "status": "active"}),
            serde_json::json!({"id": 2, "name": "z", "node": "beast", "status": "active"}),
            serde_json::json!({"id": 1, "name": "a", "node": "mini", "status": "active"}),
            serde_json::json!({"id": 2, "name": "dup", "node": "beast", "status": "active"}),
        ];
        let ids: Vec<_> = decode_instance_inventory(&rows, &Default::default())
            .into_iter()
            .map(|r| (r.instance_id, r.name))
            .collect();
        assert_eq!(
            ids,
            [
                (2, "z".to_owned()),
                (1, "a".to_owned()),
                (3, "b".to_owned())
            ]
        );
    }

    /// Every request a wake sends, recorded with the URL the allowlist resolves it to.
    type Sent = Arc<Mutex<Vec<(HubRequest, String)>>>;

    /// A Hub that records each request and answers from `answers` in order.
    fn wake_hub(answers: Vec<Result<HubResponse, HubError>>) -> (Arc<MockHub>, Sent) {
        let sent: Sent = Arc::default();
        let log = Arc::clone(&sent);
        let mut answers = answers.into_iter();
        let transport = MockHub::new(move |request| {
            let url = super::super::hub::checked_url(&request)
                .expect("the allowlist admits every request a wake sends")
                .to_string();
            log.lock().unwrap().push((request, url));
            answers
                .next()
                .expect("no request after the scripted answers")
        });
        (transport, sent)
    }

    fn answer(status: u16, body: serde_json::Value) -> Result<HubResponse, HubError> {
        Ok(HubResponse {
            status,
            body: body.to_string(),
        })
    }

    const WAKE_ID: &str = "9e0ca5d8-da15-4f2c-a30a-5e11629c94ec";

    /// The Hub's running `instance.wake` Operation (`OperationEnvelope`), with `extra` merged in.
    fn wake_operation(status: &str, extra: serde_json::Value) -> serde_json::Value {
        let mut data = serde_json::json!({
            "id": WAKE_ID, "node": "dev", "kind": "instance.wake",
            "input": {"instance_id": 42}, "status": status, "result": null,
            "error": null, "error_code": null,
            "created_at": "2026-12-01T09:30:00+00:00", "finished_at": null,
            "poll_after_seconds": 2
        });
        for (key, value) in extra.as_object().cloned().unwrap_or_default() {
            data[key] = value;
        }
        serde_json::json!({ "data": data })
    }

    #[tokio::test]
    async fn wake_posts_once_to_the_instance_and_returns_the_operation_id() {
        for status in [202, 200] {
            let (transport, sent) = wake_hub(vec![answer(
                status,
                wake_operation("running", serde_json::json!({})),
            )]);
            let id = OrbitFleetClient::new(transport)
                .wake_instance(42)
                .await
                .expect("a running wake");
            assert_eq!(id.as_deref(), Some(WAKE_ID), "{status}");
            let sent = sent.lock().unwrap().clone();
            assert_eq!(sent.len(), 1, "one request, never polled: {status}");
            let (request, url) = &sent[0];
            assert_eq!(url, "https://hub.orbit/api/v1/instances/42/wake");
            assert_eq!(
                (
                    request.method,
                    request.root,
                    request.body.as_deref(),
                    request.timeout,
                    request.idempotency_key.as_deref(),
                    request.query.is_empty(),
                ),
                (crate::hub::HubMethod::Post, true, None, None, None, true),
                "no body, default timeout, no idempotency key, no query"
            );
        }
    }

    /// Older and newer Hubs answer more or fewer Operation fields, and states this Conn reads
    /// as their own (`waiting`, `interrupted`); a wake still starts.
    #[tokio::test]
    async fn wake_reads_tolerant_operation_answers() {
        let minimal = serde_json::json!({"data": {"id": WAKE_ID, "status": "queued"}});
        let cases = [
            minimal,
            wake_operation("waiting", serde_json::json!({"future_field": {"x": 1}})),
            wake_operation(
                "interrupted",
                serde_json::json!({"progress": [], "error": "interrupted: restart"}),
            ),
            wake_operation(
                "succeeded",
                serde_json::json!({"kind": null, "poll_after_seconds": null}),
            ),
        ];
        for body in cases {
            let (transport, sent) = wake_hub(vec![answer(202, body.clone())]);
            let id = OrbitFleetClient::new(transport).wake_instance(42).await;
            assert_eq!(id.ok().flatten().as_deref(), Some(WAKE_ID), "{body}");
            assert_eq!(sent.lock().unwrap().len(), 1, "{body}");
        }
    }

    /// Refusals keep their status, code and message; an undocumented status or a body that is not
    /// an Operation is never read as a started wake, and nothing is sent again.
    #[tokio::test]
    async fn wake_refusals_and_unknown_answers_are_not_retried() {
        let refusal = |status: u16, code: &str| {
            answer(
                status,
                serde_json::json!({"error": {"code": code, "message": format!("{code} message")}}),
            )
        };
        let cases: Vec<(Result<HubResponse, HubError>, ProfileError)> = vec![
            (
                refusal(403, "node_access.required"),
                ProfileError::Hub {
                    code: "node_access.required".to_owned(),
                    message: "node_access.required message".to_owned(),
                    status: 403,
                },
            ),
            (
                refusal(404, "not_found"),
                ProfileError::Hub {
                    code: "not_found".to_owned(),
                    message: "not_found message".to_owned(),
                    status: 404,
                },
            ),
            (
                refusal(409, "instance.lifecycle_busy"),
                ProfileError::Hub {
                    code: "instance.lifecycle_busy".to_owned(),
                    message: "instance.lifecycle_busy message".to_owned(),
                    status: 409,
                },
            ),
            (
                refusal(409, "instance.some_future_code"),
                ProfileError::Hub {
                    code: "instance.some_future_code".to_owned(),
                    message: "instance.some_future_code message".to_owned(),
                    status: 409,
                },
            ),
            (
                refusal(422, "validation.failed"),
                ProfileError::Hub {
                    code: "validation.failed".to_owned(),
                    message: "validation.failed message".to_owned(),
                    status: 422,
                },
            ),
            (
                Ok(HubResponse {
                    status: 500,
                    body: "<html>upstream</html>".to_owned(),
                }),
                ProfileError::Hub {
                    code: "hub.request_failed".to_owned(),
                    message: "The Orbit Hub answered 500.".to_owned(),
                    status: 500,
                },
            ),
            (
                refusal(503, "hub.unavailable"),
                ProfileError::Hub {
                    code: "hub.unavailable".to_owned(),
                    message: "hub.unavailable message".to_owned(),
                    status: 503,
                },
            ),
            (
                answer(
                    202,
                    serde_json::json!({"data": {"id": WAKE_ID, "status": "paused"}}),
                ),
                ProfileError::InvalidResponse {
                    path: "/instances/42/wake".to_owned(),
                },
            ),
            (
                answer(202, serde_json::json!({"data": {"status": "running"}})),
                ProfileError::InvalidResponse {
                    path: "/instances/42/wake".to_owned(),
                },
            ),
            (
                answer(202, serde_json::json!({"operation": {"id": WAKE_ID}})),
                ProfileError::InvalidResponse {
                    path: "/instances/42/wake".to_owned(),
                },
            ),
            (
                Ok(HubResponse {
                    status: 202,
                    body: "not json".to_owned(),
                }),
                ProfileError::InvalidResponse {
                    path: "/instances/42/wake".to_owned(),
                },
            ),
            (
                Err(HubError::Timeout),
                ProfileError::Unreachable(HubError::Timeout.to_string()),
            ),
        ];
        for (reply, expected) in cases {
            let (transport, sent) = wake_hub(vec![reply]);
            let client = OrbitFleetClient::new(transport);
            assert_eq!(
                client.wake_instance(42).await.unwrap_err(),
                expected,
                "wake_instance"
            );
            assert_eq!(
                sent.lock().unwrap().len(),
                1,
                "never sent again: {expected:?}"
            );
        }
    }

    /// `wake_and_wait_instance` follows the started Operation with `operation:show` until it ends.
    #[tokio::test(start_paused = true)]
    async fn wake_and_wait_follows_the_operation_until_it_ends() {
        let finished =
            |status: &str, extra: serde_json::Value| answer(200, wake_operation(status, extra));
        let (transport, sent) = wake_hub(vec![
            answer(202, wake_operation("queued", serde_json::json!({}))),
            finished("running", serde_json::json!({"progress": []})),
            finished(
                "succeeded",
                serde_json::json!({"finished_at": "2026-12-01T09:30:05+00:00", "poll_after_seconds": null, "progress": []}),
            ),
        ]);
        OrbitFleetClient::new(transport)
            .wake_and_wait_instance(42)
            .await
            .expect("the wake succeeded");
        let urls: Vec<String> = sent
            .lock()
            .unwrap()
            .iter()
            .map(|(_, url)| url.clone())
            .collect();
        let show = format!("https://hub.orbit/api/v1/operations/{WAKE_ID}");
        assert_eq!(
            urls,
            [
                "https://hub.orbit/api/v1/instances/42/wake".to_owned(),
                show.clone(),
                show
            ]
        );

        let (transport, _) = wake_hub(vec![
            answer(202, wake_operation("running", serde_json::json!({}))),
            finished(
                "failed",
                serde_json::json!({"error": "asleep", "error_code": "instance.release_unavailable", "poll_after_seconds": null}),
            ),
        ]);
        assert_eq!(
            OrbitFleetClient::new(transport)
                .wake_and_wait_instance(42)
                .await
                .unwrap_err(),
            ProfileError::Hub {
                code: "instance.release_unavailable".to_owned(),
                message: "asleep".to_owned(),
                status: 500,
            },
            "a failed wake ends with its code"
        );
    }

    /// The wake answers in `contracts/hub-shared-operations/tests/instance-wake.json` (synthetic),
    /// sent through `wake_instance`: the running Operation and every documented refusal, each read
    /// with the `instance_wake` definition, one request each.
    #[tokio::test]
    async fn wake_reads_the_shared_instance_wake_answers() {
        use conn_hub_api::contract::{Reply, instance_wake};
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../contracts/hub-shared-operations/tests/instance-wake.json"
        ))
        .unwrap();
        let reply = |case: &str| {
            let status = u16::try_from(fixture[case]["status"].as_u64().unwrap()).unwrap();
            (status, fixture[case]["answer"].clone())
        };

        let (status, body) = reply("accepted");
        assert!(matches!(
            instance_wake::decode(status, body.to_string().as_bytes()),
            Ok(Reply::Answer(_))
        ));
        let (transport, sent) = wake_hub(vec![answer(status, body.clone())]);
        let id = OrbitFleetClient::new(transport).wake_instance(12).await;
        assert_eq!(id.ok().flatten().as_deref(), body["data"]["id"].as_str());
        assert_eq!(
            sent.lock().unwrap()[0].1,
            "https://hub.orbit/api/v1/instances/12/wake"
        );

        for case in [
            "lifecycle_busy",
            "lifecycle_conflict",
            "release_unavailable",
            "idempotency_conflict",
            "invalid_key",
        ] {
            let (status, body) = reply(case);
            assert!(
                matches!(
                    instance_wake::decode(status, body.to_string().as_bytes()),
                    Ok(Reply::Refusal(..))
                ),
                "{case} is documented"
            );
            let (transport, sent) = wake_hub(vec![answer(status, body.clone())]);
            assert_eq!(
                OrbitFleetClient::new(transport)
                    .wake_instance(12)
                    .await
                    .unwrap_err(),
                ProfileError::Hub {
                    code: body["error"]["code"].as_str().unwrap().to_owned(),
                    message: body["error"]["message"].as_str().unwrap().to_owned(),
                    status,
                },
                "{case}"
            );
            assert_eq!(sent.lock().unwrap().len(), 1, "{case}: never sent again");
        }
    }
}
