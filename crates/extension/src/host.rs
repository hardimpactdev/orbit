//! Typed access to the Hub services that extensions build on.

use std::{collections::BTreeMap, fmt, net::Ipv4Addr, time::Duration};

use futures::future::BoxFuture;
use laravel::db::Connection;

use orbit_proto::{HealthCheck, docker::DockerStartup, instance::AgentHomeFile};
use uuid::Uuid;

use crate::{
    CaddyMetricsListener, CaddyMetricsTargets, CadvisorConverge, ExporterConverge,
    ExporterConverged, Refusal,
    counters::{BOUNDS, Bounds, EndedTask, EventCounters, ModelLabel, ReviewVerdict},
    live::PendingEvent,
    task_groups::TaskEnd,
};

/// The result of a Host call, including the core family's refusal.
pub type HostResult<T> = Result<T, Refusal>;

/// A value that must be explicitly exposed and is always redacted in Debug output.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wraps a secret for storage or transport by the receiving service.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Borrows the secret for the service that consumes it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([REDACTED])")
    }
}

/// The bounds of [`BusCallDurationHistogram`]: a millisecond to 30 seconds.
pub const BUS_CALL_BOUNDS: Bounds = [1, 2, 5, 10, 25, 50, 100, 250, 500, 1000, 5000, 30_000];

/// The message bus as the Hub sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "Metrics renders both sides of the link"
)]
pub struct BusMetrics {
    /// The Hub's end of the link. Always there.
    pub hub: BusHubMetrics,
    /// What the bus said of itself just now. None while the Hub is not on the bus, and when the bus did not answer in time:
    /// never an older report.
    pub broker: Option<orbit_bus_proto::inspect::Report>,
}

/// What the Hub counted on its link to the message bus. Every count starts at zero with the Hub's process.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "Metrics renders every field of it"
)]
pub struct BusHubMetrics {
    /// Whether the Hub has a connection to the bus now.
    pub connected: bool,
    /// The connections that the Hub got to the bus.
    pub connections_total: u64,
    /// The Hub's calls that are open now.
    pub in_flight_calls: u64,
    /// The Hub's calls that ended.
    pub calls: BusCallCounts,
    /// How long the completed ones took.
    pub call_durations: BusCallDurationHistogram,
}

/// The Hub's calls over the message bus by how they ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "Metrics renders a series for every outcome"
)]
pub struct BusCallCounts {
    /// They were answered.
    pub ok: u64,
    /// Nobody answered in the time the Hub gave them.
    pub timeout: u64,
    /// The bus or who serves the subject refused them for any other reason.
    pub refused: u64,
    /// The Hub was not on the bus, or lost it meanwhile.
    pub lost: u64,
    /// A frame could not be read or written.
    pub frame: u64,
    /// The Hub gave them up before they ended.
    pub cancelled: u64,
}

/// The time that the Hub's completed calls took, whatever came of them. One that the Hub gave up is not in it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "Metrics renders every part of the histogram"
)]
pub struct BusCallDurationHistogram {
    /// Calls up to each of [`BUS_CALL_BOUNDS`], and then of every length. Each count includes the ones before it.
    pub cumulative: [u64; BOUNDS + 1],
    /// The sum of their times.
    pub sum: Duration,
    /// How many there are, the same as the last of `cumulative`.
    pub count: u64,
}

/// A node's placement facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeFacts {
    /// Who the node is: the identity the Hub gave it, which a rename keeps and no other node ever has.
    pub id: String,
    /// The node's name.
    pub name: String,
    /// Its operating system.
    pub platform: String,
    /// Whether its presence is current.
    pub online: bool,
    /// Its private IPv4 address, if registered.
    pub private_address: Option<Ipv4Addr>,
    /// Whether this node has a registered `WireGuard` identity.
    pub wireguard_peer: bool,
    /// The IPv4 address assigned to this node on the `WireGuard` network.
    pub wireguard_address: Option<Ipv4Addr>,
    /// Whether the node has an active role that can serve a Route.
    pub serves_routes: bool,
    /// Its active core roles.
    pub roles: Vec<String>,
    /// Exact VM template names from the last accepted report (stopped, cloneable templates only).
    pub vm_templates: Vec<String>,
    /// Non-ephemeral VM template names currently running (or otherwise not stopped) on this Mac.
    /// These cannot be cloned or refreshed until stopped.
    pub running_vm_templates: Vec<String>,
    /// Those of `vm_templates` a refresh verified with the provider CLIs the Hub approves now: only these take new
    /// work. `None` while no rollout reached the templates, and on a Mac outside the task pool, which gets no refresh.
    pub ready_templates: Option<Vec<String>>,
    /// Higher priorities fill first in the Mac pool.
    pub task_priority: i32,
    /// Number of active or creating non-production `VMPal` clones on this Mac.
    pub task_vm_count: usize,
    /// The most task VMs it runs at once, from its `max_concurrent_vms` setting (default `2`). Only a macOS node's cap
    /// is read.
    pub max_concurrent_vms: u8,
    /// Whether this macOS or Linux `app-dev` node is opted into running Orbit task Instances (`true` = eligible, `false` =
    /// disabled, `None` = unset).
    pub task_instances: Option<bool>,
    /// Maximum number of awake or creating task Instances on this node before new Linux task Instances stop admitting
    /// onto it (`None` = unset). Feature Instances and defaults never count.
    pub task_slots: Option<u16>,
}

impl NodeFacts {
    /// Whether this Mac's settings opt it into the shared task pool, whether it is online or not. Only
    /// a pool Mac refreshes its VM templates; a Mac that only a runner's node hint names does not.
    #[must_use]
    pub fn in_mac_task_pool(&self) -> bool {
        self.platform == "macos"
            && self.task_instances == Some(true)
            && (1..=orbit_proto::role_settings::MAX_CONCURRENT_VMS_LIMIT)
                .contains(&self.max_concurrent_vms)
    }
}

/// Credentials and network address for a managed database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseConnection {
    /// The connection's slug.
    pub slug: String,
    /// Its driver, such as `pgsql` or `redis`.
    pub driver: String,
    /// The connection's lifecycle state.
    pub status: String,
    /// The database name on the server.
    pub database: String,
    /// The node that runs the server.
    pub node: String,
    /// The server's published address, when available.
    pub host: Option<String>,
    /// The server's port.
    pub port: u16,
    /// The database login.
    pub username: String,
    /// The database password.
    pub password: Secret,
}

/// The stable identity of a credential on a managed database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DatabaseCredentialKind {
    /// The connection's own login.
    Owner,
    /// An additional login on the connection.
    User,
}

/// One active SQL database credential that can be shared with an extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseCredential {
    /// The parent connection's stable ID.
    pub connection_id: i64,
    /// The parent connection's slug.
    pub slug: String,
    /// Whether this credential belongs to the connection or an additional user.
    pub kind: DatabaseCredentialKind,
    /// The database driver.
    pub driver: String,
    /// The server's published address.
    pub host: String,
    /// The server's port.
    pub port: u16,
    /// The database name.
    pub database: String,
    /// The login name.
    pub username: String,
    /// The login password.
    pub password: Secret,
}

/// Identifies a database credential without carrying its password.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum DatabaseCredentialTarget {
    /// The connection's own login.
    Owner {
        /// The connection's stable ID.
        connection_id: i64,
    },
    /// An additional login on the connection.
    User {
        /// The parent connection's stable ID.
        connection_id: i64,
        /// The additional login name.
        username: String,
    },
}

/// A Project's identity and source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectFacts {
    /// The Project's stable ID.
    pub id: i64,
    /// The Project's API slug.
    pub slug: String,
    /// Its display name.
    pub name: String,
    /// Its repository URL, if it has one.
    pub repository_url: Option<String>,
    /// Its GitHub App repository in owner/name form, if it uses the App.
    pub github_repository: Option<String>,
    /// Its configured source branch, if any.
    pub default_branch: Option<String>,
    /// Whether its Instances serve web pages (every type but `laravel-package` and `node-package`), so a copy can
    /// have a Route.
    pub serves_web: bool,
}

/// What one page of task reads asks of the fleet.
#[derive(Debug, Default)]
pub struct TaskPageAsk {
    /// The node that reads the page, for the Conn environments it may use.
    pub consumer: Option<String>,
    /// The Instances the page's tasks are bound to.
    pub instances: Vec<i64>,
    /// The Project and name of copies whose IDs their tasks have not recorded yet.
    pub reserved: Vec<(i64, String)>,
    /// Operations whose running state the page shows.
    pub operations: Vec<Uuid>,
    /// The Projects whose task starts the page judges.
    pub projects: Vec<i64>,
    /// The domains of interactive previews.
    pub domains: Vec<String>,
}

/// The answer to a [`TaskPageAsk`]. A record that does not exist is left out.
#[derive(Debug, Default)]
pub struct TaskPageFacts {
    /// The bound and the reserved Instances.
    pub instances: Vec<InstanceFacts>,
    /// By Instance, the current relay environment on its online node, only where the consumer may use it.
    pub environments: std::collections::HashMap<i64, String>,
    /// The asked Operations that still run.
    pub running: std::collections::HashSet<Uuid>,
    /// The asked Projects.
    pub projects: Vec<ProjectFacts>,
    /// Every node, for the macOS runners of those starts.
    pub nodes: Vec<NodeFacts>,
    /// The Routes of the asked domains.
    pub routes: Vec<RouteFacts>,
}

/// Access to the GitHub merge queue for one Project's source repository.
#[derive(Debug)]
pub struct GitHubQueueAccess {
    /// The Hub's GitHub API base.
    pub api: String,
    /// The Project's GitHub repository in owner/name form.
    pub repository: String,
    /// The installed Orbit GitHub App's slug.
    pub app_slug: String,
    /// A short-lived token scoped to this repository.
    pub token: Secret,
}

/// Read-only access to one Project's source repository through the Hub's GitHub App.
#[derive(Debug)]
pub struct GitHubContentsAccess {
    /// The Hub's GitHub API base.
    pub api: String,
    /// The Project's GitHub repository in owner/name form.
    pub repository: String,
    /// A short-lived token scoped to this repository with contents read access.
    pub token: Secret,
}

/// A runner registered with a GitHub App repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GitHubRunner {
    /// GitHub's runner ID.
    pub id: i64,
    /// Whether GitHub assigned a job to this runner.
    pub busy: bool,
}

/// An Instance's placement and lifecycle facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceFacts {
    /// The Instance's stable ID.
    pub id: i64,
    /// Its owning Project.
    pub project_id: i64,
    /// Its serving node.
    pub node: String,
    /// Its name within the Project.
    pub name: String,
    /// Its source branch, once resolved.
    pub branch: Option<String>,
    /// Its published domain, if any.
    pub domain: Option<String>,
    /// Whether this Instance serves a production deployment.
    pub production: bool,
    /// Whether the guest is restricted to node-mediated services.
    pub restricted: bool,
    /// Its lifecycle state.
    pub status: String,
    /// Its power state.
    pub power: String,
    /// Whether a lifecycle Operation (a sleep, a wake, a deploy) holds it now, so its power may be about to change.
    pub busy: bool,
    /// The commit its checkout started from, once the node reported it.
    pub starting_commit: Option<String>,
    /// The `VMPal` template a macOS VM Instance was cloned from, if it runs in one.
    pub vm_template: Option<String>,
}

/// What one more Linux task Instance asks of a node's `task_slots`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskSlots {
    /// The slots already taken on the node.
    pub used: usize,
    /// The slots the task Instance needs: `2` when its Project has a `nested_fleet`, else `1`.
    pub needed: usize,
}

impl TaskSlots {
    /// Whether a node with `task_slots` takes it. Every admission asks this.
    pub fn fit(self, task_slots: u16) -> bool {
        self.used.saturating_add(self.needed) <= usize::from(task_slots)
    }
}

/// A confirmed node or provisioning failure of a restricted Linux Instance's latest create, after core finished the
/// create's rollback. No route or MCP tool has a field for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateFailure {
    /// The failed `instance.create` Operation.
    pub operation: Uuid,
    /// The node it ran on.
    pub node: String,
    /// The typed cause, such as `incus.operation_failed`.
    pub cause: String,
    /// When the Operation was recorded.
    pub started_at: chrono::DateTime<chrono::Utc>,
}

/// The Conn conversation and run that accepted an Orbit agent prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedTaskTurn {
    /// The Conn environment ID used to link to the conversation.
    pub environment_id: String,
    /// The Conn conversation ID.
    pub thread_id: String,
    /// The accepted run, used to identify its observations.
    pub run_id: String,
}

/// Live state of an active Orbit-managed Conn thread/run, queried during active-turn reconciliation.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum TaskTurnStatus {
    /// The turn is still active in Conn, carrying any freshly pulled usage and line diff so
    /// reconciliation can detect live progress without a second RPC.
    Active {
        /// Latest thread usage reported by Conn, if available.
        usage: Option<orbit_proto::conn::Usage>,
        /// Latest thread line diff reported by Conn, if available.
        line_diff: Option<orbit_proto::conn::LineDiff>,
        /// Live run, item and delegated-work activity, if the agent and Conn reported it.
        activity: Option<Box<orbit_proto::conn::ThreadActivity>>,
    },
    /// The thread (HTTP 404), Conn environment, or task Instance failed or no longer exists.
    Failed {
        /// Safe diagnostic message explaining why the turn cannot finish.
        message: String,
    },
    /// Live status could not be inspected right now (node offline, instance asleep, or transient
    /// transport/HTTP error). Reconciliation never fails turns on `Unknown`.
    Unknown,
}

/// The task placement setting of one managed Linux `app-dev` node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxTaskNode {
    /// The node's name.
    pub name: String,
    /// Whether this Linux `app-dev` node is opted into running Orbit task Instances.
    pub task_instances: Option<bool>,
}

/// A development Instance cloned from its Project's default seed, with guest GitHub credentials disabled.
#[derive(Debug, Clone)]
pub struct RestrictedClone {
    /// The owning Project.
    pub project: i64,
    /// A unique name that the caller keeps for retries and cleanup.
    pub name: String,
    /// Files to install in the agent user's home before workspace setup.
    pub files: Vec<AgentHomeFile>,
    /// The macOS node and `VMPal` template that run the Instance instead of a clone of the Project's default.
    /// `None` clones the default onto the Linux node core places it on.
    pub runner: Option<MacRunner>,
    /// Whether the copy serves a private HTTPS preview at `{name}.{domain suffix}`: core reserves it as the copy's
    /// own private Route with the Instance and withdraws it with the Instance. Only for a Linux copy of a web-serving
    /// Project.
    pub preview: bool,
    /// Set for the one other copy of a start that failed on a Linux node.
    pub elsewhere: Option<Elsewhere>,
}

/// Commits, inside the transaction that records a fresh copy, what the caller spends on it. A refusal rolls the copy
/// back: core then never admitted it.
pub type AdmitCopy =
    std::sync::Arc<dyn Fn() -> BoxFuture<'static, HostResult<()>> + Send + Sync + 'static>;

/// A fresh copy that must not go back to the Linux node its start failed on.
#[derive(Clone)]
pub struct Elsewhere {
    /// The node placement passes over.
    pub node: String,
    /// Runs once, as core admits the copy. A replay of an admitted copy does not run it.
    pub admitted: AdmitCopy,
}

impl fmt::Debug for Elsewhere {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Elsewhere")
            .field("node", &self.node)
            .finish_non_exhaustive()
    }
}

/// A macOS node and the typed `VMPal` template its Instance clones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacRunner {
    /// The macOS node that hosts the VM.
    pub node: String,
    /// The `VMPal` template on that node; the order carries it as the typed `vm_template` param.
    pub vm_template: orbit_proto::instance::VmTemplate,
}

impl MacRunner {
    /// The most characters a template name holds.
    pub const TEMPLATE_MAX: usize = 64;

    /// The one rule for a `VMPal` template name: 1 to 64 ASCII letters, digits, `.`, `_` or `-`, not starting with `-`,
    /// and neither `.` nor `..`, so a name is never a path and the `VMPal` CLI never reads it as a flag.
    #[must_use]
    pub fn valid_template(name: &str) -> bool {
        (1..=Self::TEMPLATE_MAX).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            && !name.starts_with('-')
            && name != "."
            && name != ".."
    }
}

/// A node-owned Process, with its lifecycle facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessFacts {
    /// The Process ID.
    pub id: i64,
    /// Its node.
    pub node: String,
    /// Its name on the node.
    pub name: String,
    /// Its lifecycle state.
    pub status: String,
    /// The latest runtime state reported through the Process family.
    pub runtime_status: Option<String>,
    /// The arguments that its extension starts the container with.
    pub arguments: Vec<String>,
}

/// What becomes of the unit of a native exporter that is removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExporterUnit {
    /// It stops.
    Stop,
    /// One that ran before Orbit took it over runs again as it was. Any other one stops.
    GiveBack,
}

/// A TCP port a Docker Process publishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DockerPort {
    /// The IPv4 address to bind on the node.
    pub host: Ipv4Addr,
    /// The port on the node.
    pub published: u16,
    /// The port inside the container.
    pub container: u16,
}

/// A named volume or absolute bind mount on a Docker Process.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DockerVolume {
    /// A volume name or absolute path on the node.
    pub source: String,
    /// The absolute path in the container.
    pub target: String,
    /// Whether the container may only read the volume.
    pub read_only: bool,
}

/// How Docker restarts a Process after it exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum DockerRestart {
    /// Leaves the Process stopped.
    Never,
    /// Restarts even after an explicit stop when the Docker daemon restarts.
    Always,
    /// Restarts unless explicitly stopped.
    UnlessStopped,
}

/// Whether to start a Process as part of creating it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StartProcess {
    /// Creates and starts the Process.
    Running,
    /// Creates the Process in the stopped state.
    Stopped,
}

/// A node-owned Docker workload created through the Process family.
#[derive(Debug, Clone)]
pub struct DockerProcess {
    /// The node to place it on.
    pub node: String,
    /// The Process name on that node.
    pub name: String,
    /// The digest-pinned image to run.
    pub image: String,
    /// Environment supplied to the container.
    pub environment: BTreeMap<String, Secret>,
    /// Published TCP ports.
    pub ports: Vec<DockerPort>,
    /// Named volumes and bind mounts.
    pub volumes: Vec<DockerVolume>,
    /// An optional Docker restart policy.
    pub restart_policy: Option<DockerRestart>,
    /// An optional health check using the shared Process rules.
    pub health_check: Option<HealthCheck>,
    /// Extension-supplied startup configuration.
    pub startup: Option<DockerStartup>,
    /// The desired state at creation.
    pub start: StartProcess,
}

/// A Route's record and current state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteFacts {
    /// The Route ID.
    pub id: i64,
    /// The domain it serves.
    pub domain: String,
    /// Its serving node.
    pub node: String,
    /// Its external upstream, if any.
    pub upstream: Option<String>,
    /// Whether it is published on public ingress or the private fleet network.
    pub publication: String,
    /// The Instance the Route serves, when it is an app Route.
    pub instance_id: Option<i64>,
    /// The policy for a restricted proxy, if this Route is one.
    pub restricted_proxy: Option<crate::RestrictedProxy>,
    /// Its lifecycle state.
    pub status: String,
}

/// What a node's Tool Manager last told of one package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedPackage {
    /// The ID of its record, which `tool:show` takes.
    pub tool_id: i64,
    /// The identity of its node.
    pub node_id: String,
    /// The Tool Manager.
    pub manager: String,
    /// The name that the manager has for it.
    pub name: String,
    /// When the node was asked.
    pub observed_at: chrono::DateTime<chrono::Utc>,
    /// Each installed version. Empty once a complete scan no longer found it.
    pub installed: Vec<orbit_proto::packages::Installed>,
}

/// What serves an Instance, and the public Routes that are verified to end there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstanceReach {
    /// Whether it is a production Instance.
    pub production: bool,
    /// Whether it is active and awake.
    pub running: bool,
    /// The commit of the live release. `None` before the first one.
    pub live_commit: Option<String>,
    /// The active public Routes that serve it, directly or through one public proxy.
    pub routes: Vec<PublicRoute>,
    /// Whether another Route may serve it: a change of that Route runs now, or more than one answers for its domain.
    pub ambiguous: bool,
}

/// One active public Route that serves an Instance.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PublicRoute {
    /// The Route that the public reaches.
    pub route_id: i64,
    /// Its domain.
    pub domain: String,
    /// `direct` or `public_proxy`.
    pub via: &'static str,
}

/// The trusted HTTPS listener and Fleet Root CA for a private Route.
#[derive(Debug, Clone)]
pub struct PrivateRouteTls {
    /// The address to dial while using the Route domain for TLS verification.
    pub destination: std::net::SocketAddr,
    /// The Hub `WireGuard` address to dial from.
    pub source: std::net::IpAddr,
    /// The public Fleet Root CA certificate in PEM format.
    pub certificate: String,
}

/// Where a Route sends requests.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "each target must map explicitly to core Route admission"
)]
pub enum RouteTarget {
    /// An Instance's app server.
    Instance(i64),
    /// A URL proxied by the named node.
    RestrictedProxy {
        /// The serving node.
        node: String,
        /// The HTTPS upstream URL.
        upstream: String,
        /// The paths and TLS identity of the upstream.
        policy: crate::RestrictedProxy,
    },
    /// A URL proxied by the named node without path restrictions.
    Proxy {
        /// The serving node.
        node: String,
        /// The upstream URL.
        upstream: String,
    },
}

/// Who can reach a Route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "each audience must map explicitly to core Route admission"
)]
pub enum RoutePublication {
    /// A private Route under the fleet domain suffix.
    Private,
    /// A private Route reserved for the named extension's fleet service.
    ExtensionPrivate(&'static str),
    /// A Route published on public ingress.
    Public,
}

/// A Route requested through the core Route family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteCreate {
    /// The requested DNS name.
    pub domain: String,
    /// Whether the Route is private or public.
    pub publication: RoutePublication,
    /// The destination to proxy.
    pub target: RouteTarget,
}

/// The lifecycle state of an Operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OperationStatus {
    /// The Hub is still running the job.
    Running,
    /// The job finished successfully.
    Succeeded,
    /// The job failed or was interrupted.
    Failed,
}

/// An Operation's public identity and outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationFacts {
    /// The Operation ID.
    pub id: Uuid,
    /// The Operation kind, such as `process.create`.
    pub kind: String,
    /// Its target node.
    pub node: String,
    /// Its lifecycle state.
    pub status: OperationStatus,
    /// The redacted failure message, if it failed.
    pub error: Option<String>,
    /// The failure's machine-readable code, if it failed, such as `instance.vm_limit_reached`.
    pub error_code: Option<String>,
    /// The input the Operation recorded. An Operation's input never holds a secret.
    pub input: serde_json::Value,
}

/// A serialized public result for a successful extension Operation.
#[derive(Debug, Default)]
pub struct OperationOutput(serde_json::Value);

/// The admission step of [`Host::start_admitted_operation`]: given the recorded Operation's ID, it commits the work
/// that the Operation's job then carries out.
pub type AdmitOperation = Box<dyn FnOnce(Uuid) -> BoxFuture<'static, HostResult<()>> + Send>;

impl OperationOutput {
    /// Encodes the result for use in the Operation response.
    ///
    /// # Errors
    ///
    /// Returns a refusal if serialization fails.
    pub fn new(result: impl serde::Serialize) -> HostResult<Self> {
        serde_json::to_value(result).map(Self).map_err(|_| {
            Refusal::new(
                500,
                "operation.result_invalid",
                "The Operation result could not be encoded.",
            )
        })
    }

    /// Returns the JSON value to store and render in the Operation response.
    pub fn into_json(self) -> serde_json::Value {
        self.0
    }
}

/// The turn on some nodes, before their next switch to strict access, of whoever opened ports there ([`Host::open_node_exposures`]). It
/// ends when this is dropped.
#[must_use = "a node can get strict access before the ports are used as soon as this is dropped"]
pub struct OpenPorts {
    _guard: Box<dyn std::any::Any + Send + Sync>,
}

impl OpenPorts {
    /// Wraps the Hub's admission and takes ownership of its lifetime.
    pub fn new(guard: impl Send + Sync + 'static) -> Self {
        Self {
            _guard: Box::new(guard),
        }
    }
}

impl std::fmt::Debug for OpenPorts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenPorts").finish_non_exhaustive()
    }
}

/// Holds an extension-scoped claim until dropped.
pub struct HostLock {
    guard: Box<dyn std::any::Any + Send + Sync>,
}

impl HostLock {
    /// Wraps the Hub's lock guard and takes ownership of its lifetime.
    pub fn new(guard: impl Send + Sync + 'static) -> Self {
        Self {
            guard: Box::new(guard),
        }
    }

    /// Extracts the concrete host guard if it matches `T`, allowing the Hub to
    /// bind an extension claim's release atomically to an Operation's terminal commit.
    ///
    /// # Errors
    ///
    /// Returns `Err(self)` unchanged if the wrapped guard is not of type `T`.
    pub fn into_inner<T: Send + Sync + 'static>(self) -> Result<T, Self> {
        match self.guard.downcast::<T>() {
            Ok(inner) => Ok(*inner),
            Err(guard) => Err(Self { guard }),
        }
    }
}

impl fmt::Debug for HostLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostLock").finish_non_exhaustive()
    }
}

/// Whether a registered Conn environment exists and is visible to a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnEnvironmentAccess {
    /// There is no registered environment with this ID.
    Missing,
    /// The environment exists, but the consumer cannot reach its serving node.
    Denied,
    /// The environment exists and the access check passed or was not requested.
    Allowed,
}

fn actions_unavailable() -> Refusal {
    Refusal::conflict(
        "github.unavailable",
        "GitHub Actions evidence is unavailable.",
    )
}

/// A completed GitHub Actions check to match against the current workflow attempt.
#[derive(Debug)]
pub struct ActionCheck {
    /// The branch requires this job specifically, so sibling jobs can still be running.
    pub required: bool,
    /// Workflow run ID.
    pub run: u64,
    /// Job ID from the check run.
    pub job: u64,
    /// Terminal conclusion reported by Checks.
    pub conclusion: String,
}

/// Approved pull request text and the commit it applies to.
#[derive(Debug)]
pub struct ReviewedPullRequest {
    /// Automated candidates open as drafts until the independent review and CI agree.
    pub draft: bool,
    /// The exact commit approved by the reviewer.
    pub commit: orbit_proto::instance_check::Commit,
    /// The title from the approved receipt.
    pub title: String,
    /// The body from the approved receipt.
    pub body: String,
    /// Skip the body update on an existing open pull request. Opening still uses both title and body,
    /// and ownership, head and draft checks and any Ready transition still apply.
    pub preserve_body: bool,
    /// The task's recorded pull request, when it has one: only that pull request, still open, may carry the commit.
    /// Its publication fails rather than open another pull request when it closed or was replaced.
    pub pull_request: Option<u64>,
}

/// A GitHub pull request for a task branch.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TaskPullRequest {
    /// The pull request number in the Project's repository.
    pub number: u64,
    /// The link returned by GitHub.
    pub url: String,
    /// The reviewed commit published on the pull request.
    pub commit: orbit_proto::instance_check::Commit,
}

/// A pull request the Hub opened or updated for a task, with the repository GitHub reported it in.
#[derive(Debug, Clone)]
pub struct PublishedPullRequest {
    /// The pull request Tasks records.
    pub pull_request: TaskPullRequest,
    /// GitHub's ID for the pull request's base repository, when GitHub named it.
    pub repository_id: Option<i64>,
}

/// A task branch the Hub exported from its Instance as a Git bundle, and proved to restore: a fresh clone of
/// `repository` with `base_branch` takes the bundle and then holds the whole branch. The bundle leaves out only what
/// `base` holds, a commit on `base_branch` itself.
#[derive(Clone)]
pub struct TaskBranchBundle {
    /// The repository to clone, as an HTTPS URL without credentials.
    pub repository: String,
    /// The one branch the bundle names, at the exported commit.
    pub branch: String,
    /// The Project's default branch.
    pub base_branch: String,
    /// The commit of `base_branch` the task Instance was cloned from.
    pub base: orbit_proto::instance_check::Commit,
    /// The Git bundle.
    pub bundle: Vec<u8>,
}

impl std::fmt::Debug for TaskBranchBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskBranchBundle")
            .field("repository", &self.repository)
            .field("branch", &self.branch)
            .field("base_branch", &self.base_branch)
            .field("base", &self.base)
            .field("bytes", &self.bundle.len())
            .finish()
    }
}

/// Opens the Hub's SQLite transactions. The Hub database has one connection, so the Host marks each open
/// transaction: a [`Host`] call that waits for a lock, NATS or an Operation refuses inside it instead of holding the
/// connection. Extensions call [`crate::transaction`], which resolves this from the container.
pub trait Transactions: Send + Sync + 'static {
    /// Runs `work` in a transaction on the default connection, marked open for the Host's transaction checks. The
    /// transaction commits when `work` returns `Ok` and rolls back when it returns an error. Inside an open
    /// transaction, `work` runs in a savepoint.
    fn transaction<'a>(
        &'a self,
        work: BoxFuture<'a, laravel::Result<()>>,
    ) -> BoxFuture<'a, laravel::Result<()>>;
}

/// Commands for one candidate check. Recovery preflight uses the empty default.
#[derive(Default)]
pub struct CheckCommands {
    /// The configured Project check, run in the application folder.
    pub project: Option<String>,
    /// Saved objective commands in position order, including checked items.
    pub objectives: Vec<orbit_proto::instance_check::ObjectiveCommand>,
}

impl fmt::Debug for CheckCommands {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CheckCommands")
            .field("project_configured", &self.project.is_some())
            .field("objectives", &self.objectives.len())
            .finish()
    }
}

/// The Hub services available through HTTP injection and MCP tool calls.
///
/// Route and Process mutations run the core family's admission and start its usual Operation.
/// Run mutations and NATS I/O outside SQLite transactions. Open a transaction with
/// [`crate::transaction`] so these calls can tell. Use [`crate::live::publish`] within a
/// transaction to enqueue a client event for its commit.
pub trait Host: Transactions {
    /// The Hub database, joining the caller's transaction. Query only extension-owned tables. Open
    /// transactions with [`crate::transaction`], never on this connection.
    ///
    /// # Errors
    ///
    /// Returns a refusal if the Hub database is unavailable.
    fn database(&self) -> HostResult<Connection>;
    /// The Hub's NATS client for extension-owned subjects and KV.
    ///
    /// # Errors
    ///
    /// Refuses while a Hub database transaction is open.
    fn nats(&self) -> HostResult<async_nats::Client>;
    /// Tells `node`, or every node, over the message bus that something changed: what a change published on NATS says to the
    /// nodes there. Call it after the commit. It waits for no answer, and tells nobody while the bus is away: a node reads
    /// everything again once it is back.
    fn notify<'a>(&'a self, node: Option<&'a str>, notice: crate::Notice) -> BoxFuture<'a, ()>;
    /// The Hub HTTP address on the private fleet network, when configured.
    fn node_http_address(&self) -> Option<std::net::SocketAddr>;
    /// Resolves an original `WireGuard` peer address attested by a private Route's serving node.
    fn wireguard_caller(
        &self,
        address: std::net::IpAddr,
    ) -> BoxFuture<'_, HostResult<Option<crate::Caller>>>;
    /// Checks the same Hub authority used to admit operator API calls.
    fn hub_access<'a>(&'a self, caller: &'a crate::Caller) -> BoxFuture<'a, HostResult<bool>>;
    /// Finds the private Route's HTTPS listener, selecting its Cluster Router when applicable.
    fn private_route_tls<'a>(&'a self, node: &'a str)
    -> BoxFuture<'a, HostResult<PrivateRouteTls>>;
    /// Runs Route convergence on an online node and reports when the projection is installed.
    fn refresh_routes<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>>;
    /// The prefix of subjects for this fleet.
    fn subject_prefix(&self) -> &str;
    /// The prefix for fleet-owned files, units and Docker resources.
    fn name_prefix(&self) -> &str;
    /// The DNS suffix used by private Routes in this fleet.
    fn domain_suffix(&self) -> &str;
    /// A node by name.
    fn node<'a>(&'a self, name: &'a str) -> BoxFuture<'a, HostResult<Option<NodeFacts>>>;

    /// Mac candidates including legacy nodes without an explicit opt-in.
    fn mac_task_nodes(&self) -> BoxFuture<'_, HostResult<Vec<NodeFacts>>>;

    /// Looks up a registered Conn environment and checks the consumer's access to its serving node.
    /// With no consumer, only the environment's existence is checked.
    fn conn_environment_access<'a>(
        &'a self,
        environment: &'a str,
        consumer: Option<&'a str>,
    ) -> BoxFuture<'a, HostResult<ConnEnvironmentAccess>>;
    /// A managed database connection by slug.
    fn database_connection<'a>(
        &'a self,
        slug: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<DatabaseConnection>>>;
    /// Takes a snapshot of active, complete SQL database and user credentials.
    fn database_credentials(&self) -> BoxFuture<'_, HostResult<Vec<DatabaseCredential>>>;
    /// Reads the current credential for a target, if it still exists and is complete.
    fn database_credential<'a>(
        &'a self,
        target: &'a DatabaseCredentialTarget,
    ) -> BoxFuture<'a, HostResult<Option<DatabaseCredential>>>;
    /// A Project by slug.
    fn project<'a>(&'a self, slug: &'a str) -> BoxFuture<'a, HostResult<Option<ProjectFacts>>>;
    /// A Project by its stable ID.
    fn project_by_id(&self, id: i64) -> BoxFuture<'_, HostResult<Option<ProjectFacts>>>;
    /// Returns the Hub's shared rate-limit-aware GitHub API service when available so extension
    /// callers share the same installation quota ledger, priority reservation, and conditional `ETag`
    /// cache as core Hub GitHub callers.
    fn github_api(&self) -> Option<orbit_github_api::GitHubApi> {
        None
    }

    /// Mints access to enqueue on a Project's GitHub App repository.
    fn github_queue_access(&self, project: i64) -> BoxFuture<'_, HostResult<GitHubQueueAccess>>;
    /// [`Host::github_queue_access`] after GitHub refused its token: the cached access is dropped and minted again.
    fn refresh_github_queue_access(
        &self,
        project: i64,
    ) -> BoxFuture<'_, HostResult<GitHubQueueAccess>> {
        self.github_queue_access(project)
    }
    /// Mints read-only access to a Project's GitHub App repository contents.
    /// Refuses with `source.github_app_required` for a Project without an App repository, and with `source.protected` for one
    /// whose repository is not known to be public, before anybody outside the fleet hears its name.
    fn github_contents_access(
        &self,
        project: i64,
    ) -> BoxFuture<'_, HostResult<GitHubContentsAccess>>;
    /// Read hosted evidence for the checked commit with Hub-only Actions access.
    fn github_review_evidence(
        &self,
        _project: i64,
        _repository_id: u64,
        _head: orbit_proto::instance_check::Commit,
        _checks: Vec<ActionCheck>,
    ) -> BoxFuture<'_, HostResult<String>> {
        Box::pin(async {
            Err(Refusal::conflict(
                "github.unavailable",
                "Hosted evidence is unavailable.",
            ))
        })
    }
    /// Reads what failed in the named jobs of `run`'s latest attempt on `head`, with the planner's scope when `run`
    /// published one. Every job must belong to that attempt; a changed attempt or an incomplete read is an error.
    fn github_failed_attempt(
        &self,
        _project: i64,
        _repository_id: u64,
        _head: orbit_proto::instance_check::Commit,
        _run: u64,
        _checks: Vec<crate::ci::FailedCheckRun>,
    ) -> BoxFuture<'_, HostResult<crate::ci::FailedAttempt>> {
        Box::pin(async { Err(actions_unavailable()) })
    }
    /// Looks for the same failures in the recent runs of other work, on demand and within the query's window.
    fn github_failure_history(
        &self,
        _project: i64,
        _repository_id: u64,
        _query: crate::ci::FailureHistoryQuery,
    ) -> BoxFuture<'_, HostResult<crate::ci::FailureHistory>> {
        Box::pin(async { Err(actions_unavailable()) })
    }
    /// Asks GitHub once to run the failed jobs of one attempt again, with an `actions: write` token for this one
    /// repository. An error means that nothing was sent; the caller never repeats a request GitHub may have taken.
    fn github_rerun_failed_jobs(
        &self,
        _project: i64,
        _repository_id: u64,
        _rerun: crate::ci::FailedJobsRerun,
    ) -> BoxFuture<'_, HostResult<crate::ci::RerunOutcome>> {
        Box::pin(async { Err(actions_unavailable()) })
    }
    /// Reads the redacted end, at most `max_bytes`, of GitHub Actions job `job`'s log on the Project's GitHub App
    /// repository, whose GitHub repository ID is `repository_id`, with an `actions: read` token.
    fn github_job_log_tail(
        &self,
        project: i64,
        repository_id: u64,
        job: u64,
        max_bytes: usize,
    ) -> BoxFuture<'_, HostResult<String>>;
    /// Whether commit `ancestor` is `descendant` or one of its ancestors in the Project's GitHub App repository.
    /// `Some(false)` only when GitHub answers that it is not; `None` when it cannot tell (no App, the repository is not
    /// read through it, GitHub did not answer), so a caller never acts on a failed lookup.
    fn commit_is_ancestor<'a>(
        &'a self,
        project: i64,
        ancestor: &'a str,
        descendant: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<bool>>>;
    /// The Projects on the Hub's configured release repository (`ORBIT_HUB_RELEASE_REPOSITORY`): their live
    /// release is the Hub itself, so a `hub.release`, not their default Instance, deploys their commits.
    fn hub_release_projects(&self) -> BoxFuture<'_, HostResult<Vec<i64>>>;
    /// Whether the fleet runs everything besides the Hub that merged commit `commit` of Project `project`, on the Hub's
    /// release repository, needs: its Agent build, and what a node converge brings. Returns
    /// [`crate::HubReleaseRollout::Untracked`] when the commit changed only runtimes the Hub does not deploy, and
    /// [`crate::HubReleaseRollout::Waiting`] when a Hub-managed rollout is still pending or the commit's needs cannot
    /// be read.
    fn hub_release_rolled_out<'a>(
        &'a self,
        project: i64,
        commit: &'a str,
    ) -> BoxFuture<'a, HostResult<crate::HubReleaseRollout>>;
    /// The settled live releases a reader replays after a restart, per source (the Hub, and each Project's live
    /// Instance; see [`crate::DeploymentSource`]) in the order they settled: its latest verified deploy, every rollback
    /// after it, and the latest failed deploy after it.
    fn recent_settled_deployments(
        &self,
    ) -> BoxFuture<'_, HostResult<Vec<crate::DeploymentSettled>>>;
    /// The last deploy or rollback that succeeded of Instance `id`, if that is a production one or a default.
    fn deployed_instance(
        &self,
        id: i64,
    ) -> BoxFuture<'_, HostResult<Option<crate::InstanceDeployed>>>;
    /// The last deploy or rollback that succeeded of every production Instance and every default, from the deployment history.
    fn deployed_instances(&self) -> BoxFuture<'_, HostResult<Vec<crate::InstanceDeployed>>>;
    /// The successful deploys of the production Instances of Project `project` that the deployment history still has. A
    /// default Instance is none, also when the Project has no production Instance, and neither is a rollback or a Hub release.
    fn production_releases(
        &self,
        project: i64,
    ) -> BoxFuture<'_, HostResult<crate::ProductionReleases>>;
    /// Mints an uncached, short-lived registration token for a private GitHub repository.
    fn github_runner_registration<'a>(
        &'a self,
        repository: &'a str,
    ) -> BoxFuture<'a, HostResult<Secret>>;
    /// Looks up a runner by its exact name in the repository.
    fn github_runner<'a>(
        &'a self,
        repository: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<GitHubRunner>>>;
    /// Removes the repository's runner registration, if it still exists.
    fn github_runner_remove<'a>(
        &'a self,
        repository: &'a str,
        id: i64,
    ) -> BoxFuture<'a, HostResult<()>>;
    /// Everything a page of task reads asks of the fleet, in the same queries whatever it asks.
    /// Records only: it never contacts a node, wakes an Instance or acquires a Conn session.
    fn task_page<'a>(&'a self, ask: &'a TaskPageAsk) -> BoxFuture<'a, HostResult<TaskPageFacts>>;
    /// An Instance by ID.
    fn instance(&self, id: i64) -> BoxFuture<'_, HostResult<Option<InstanceFacts>>>;
    /// An Instance by its Project and name, for a read that observes a copy before its owner records the ID. Grants
    /// nothing by itself.
    fn instance_named<'a>(
        &'a self,
        project: i64,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<InstanceFacts>>>;
    /// Whether this Instance's latest create ended in a rolled-back VM capacity refusal.
    fn vm_create_refused(&self, id: i64) -> BoxFuture<'_, HostResult<bool>>;
    /// The confirmed node or provisioning failure of this restricted Linux Instance's latest create. `None` for any
    /// other failure, an unknown outcome included, and once the Instance is no longer `failed`.
    fn create_failure(&self, id: i64) -> BoxFuture<'_, HostResult<Option<CreateFailure>>>;
    /// Reads the lockfiles on the node owning an Instance through Core NATS.
    fn instance_dependencies<'a>(
        &'a self,
        instance: &'a InstanceFacts,
    ) -> BoxFuture<'a, HostResult<orbit_proto::dependencies::Inventory>>;
    /// Reads the lockfiles of the commit that a development Instance's checkout is at on `branch`, which its local edits do not
    /// change. The answer names the commit. Refuses with `dependencies.checkout_unusable` when it is not on that branch or its node
    /// does not have the commit, whatever the lockfiles have.
    fn committed_dependencies<'a>(
        &'a self,
        instance: &'a InstanceFacts,
        branch: &'a str,
    ) -> BoxFuture<'a, HostResult<orbit_proto::dependencies::Inventory>>;
    /// Current relay environment on an online Node. Never starts an Instance or acquires a session.
    fn task_environment(&self, id: i64) -> BoxFuture<'_, HostResult<Option<String>>>;
    /// Submits a prompt to Conn on a restricted Instance and returns its accepted conversation and run.
    fn task_turn(
        &self,
        call: orbit_proto::rpc::TaskTurn,
    ) -> BoxFuture<'_, HostResult<AcceptedTaskTurn>>;
    /// Creates or replays an idle owner thread on a registered host Conn Server.
    fn task_owner_thread(
        &self,
        call: orbit_proto::rpc::TaskOwnerThread,
    ) -> BoxFuture<'_, HostResult<orbit_proto::rpc::TaskOwnerThreadReply>>;
    /// Whether a host Conn Server has registered this environment.
    fn host_conn_environment_exists<'a>(
        &'a self,
        environment_id: &'a str,
    ) -> BoxFuture<'a, HostResult<bool>>;
    /// Files an owner thread in the caller's transaction.
    fn file_owner_thread<'a>(
        &'a self,
        environment_id: &'a str,
        thread_id: &'a str,
        project_id: i64,
        now: chrono::DateTime<chrono::Utc>,
    ) -> BoxFuture<'a, HostResult<()>>;
    /// Sends one task event to the Conn Server that serves its environment, on a node or in a running Instance. Never
    /// starts an Instance. A node that is unknown, offline or too old answers
    /// [`orbit_proto::rpc::TaskDeliverReply::Retryable`].
    fn task_deliver(
        &self,
        event: orbit_proto::conn::TaskDelivery,
    ) -> BoxFuture<'_, HostResult<orbit_proto::rpc::TaskDeliverReply>>;
    /// Runs a candidate check on the node owning an active restricted Instance. With `order_operation`, the order is the
    /// first `instance.check` that Operation sent, so a node still running it, or that already ran it, answers it from its
    /// journal instead of checking twice; without it, the current Operation's next order.
    fn instance_check(
        &self,
        instance: i64,
        candidate: orbit_proto::instance_check::Commit,
        commands: CheckCommands,
        merge_round: Option<orbit_proto::instance_check::MergeRound>,
        order_operation: Option<Uuid>,
    ) -> BoxFuture<'_, HostResult<orbit_proto::instance_check::Checked>>;
    /// Fast-forward a clean task checkout to its proven published head before resuming work.
    fn sync_task_head(
        &self,
        id: i64,
        delivered: orbit_proto::instance_check::Commit,
        published: orbit_proto::instance_check::Commit,
    ) -> BoxFuture<'_, HostResult<()>>;
    /// Fetches the pinned default-branch commit into an active restricted Instance from its node.
    fn prepare_task_merge(
        &self,
        instance: i64,
        round: orbit_proto::instance_check::MergeRound,
    ) -> BoxFuture<'_, HostResult<()>>;
    /// Reads the two Conn sidecar metrics on a restricted Instance in the recorded environment.
    fn task_metrics<'a>(
        &'a self,
        environment_id: &'a str,
        call: orbit_proto::rpc::TaskMetrics,
    ) -> BoxFuture<'a, HostResult<orbit_proto::rpc::TaskMetricsReply>>;
    /// Reads one bounded page of a task thread's history (`task.history`) on an awake restricted Instance in the
    /// recorded environment, from its node: the redacted export of the thread and the threads it delegated to. Never
    /// wakes the Instance. Fails when the node or Conn does not answer, so the caller never mistakes that for an empty
    /// history.
    fn task_history<'a>(
        &'a self,
        environment_id: &'a str,
        call: orbit_proto::rpc::TaskHistory,
    ) -> BoxFuture<'a, HostResult<orbit_proto::rpc::TaskHistoryReply>>;
    /// Reads the receipt the agent wrote under one handoff ID in a restricted Instance's checkout, from its node.
    /// Fails when the node does not answer, so the caller never mistakes that for a missing receipt.
    fn task_receipt(
        &self,
        call: orbit_proto::rpc::TaskReceipt,
    ) -> BoxFuture<'_, HostResult<orbit_proto::conn::ReceiptFile>>;
    /// Reads Conn Server's unsaved-work snapshot (`GET /api/orbit/work`) of an awake restricted Instance, from its node.
    /// Never wakes the Instance. Fails when the node or Conn Server does not answer, so the caller never mistakes that for
    /// clean work.
    fn task_work(
        &self,
        call: orbit_proto::rpc::TaskWork,
    ) -> BoxFuture<'_, HostResult<orbit_proto::conn::Work>>;
    /// Inspects the live state of an accepted Conn agent turn during startup or periodic
    /// reconciliation. The line diff compares the thread's checkout with `base_commit` when it is set.
    fn task_turn_status<'a>(
        &'a self,
        instance_id: i64,
        environment_id: &'a str,
        thread_id: &'a str,
        run_id: &'a str,
        base_commit: Option<&'a str>,
    ) -> BoxFuture<'a, HostResult<TaskTurnStatus>>;
    /// The `task_slots` that the wake of Linux task Instance `instance` needs on its node, beside those that awake task
    /// Instances, incoming transfers and the other wakes take there. A wake counts once, whether core recorded its
    /// `instance.wake` or an extension only [claimed](crate::Extension::claimed_linux_wakes) it. Call it in the
    /// transaction that claims the slots, so no other admission comes between.
    fn wake_task_slots(&self, instance: i64) -> BoxFuture<'_, HostResult<TaskSlots>>;
    /// The task placement setting of every managed Linux `app-dev` node.
    fn linux_task_nodes(&self) -> BoxFuture<'_, HostResult<Vec<LinuxTaskNode>>>;
    /// Exports a restricted Instance's reviewed branch without GitHub credentials.
    fn export_task_branch(
        &self,
        instance: i64,
        commit: orbit_proto::instance_check::Commit,
    ) -> BoxFuture<'_, HostResult<Vec<u8>>>;
    /// Exports a restricted Instance's task branch at `commit` and proves, against the Project's repository, that the
    /// bundle restores it. Pushes nothing: GitHub is only read. Fails when the export or the proof does.
    fn preserve_task_branch(
        &self,
        instance: i64,
        commit: orbit_proto::instance_check::Commit,
    ) -> BoxFuture<'_, HostResult<TaskBranchBundle>>;
    /// Rechecks the guest's HEAD. Revisions must fast-forward the exact expected remote head.
    fn push_task_branch(
        &self,
        instance: i64,
        commit: orbit_proto::instance_check::Commit,
        expected_head: Option<orbit_proto::instance_check::Commit>,
        bundle: Vec<u8>,
    ) -> BoxFuture<'_, HostResult<()>>;
    /// Proves from Git objects the Hub fetches from the Project's GitHub App repository whether a pull request head
    /// differs from its approved one only by a clean update from its target branch. An error means the objects could not
    /// be read, which proves nothing.
    fn prove_base_update(
        &self,
        _project: i64,
        _update: crate::task_merge::BaseUpdate,
    ) -> BoxFuture<'_, HostResult<crate::task_merge::BaseUpdateVerdict>> {
        Box::pin(async {
            Err(Refusal::conflict(
                "tasks.base_update_unavailable",
                "The Hub cannot read the pull request update.",
            ))
        })
    }
    /// Opens a ready pull request or updates its text without changing draft status.
    fn ready_task_pull_request(
        &self,
        instance: i64,
        review: ReviewedPullRequest,
    ) -> BoxFuture<'_, HostResult<PublishedPullRequest>>;
    /// Looks up a restricted clone by its Project and reserved name.
    fn restricted_instance<'a>(
        &'a self,
        project: i64,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<i64>>>;
    /// Read-only placement check for the Linux task start that reserved `name`. Only the clone can claim a slot. A failed
    /// copy under that name is checked on its own node, any other start against its Project's nodes. With `excluded`, that
    /// node is no candidate, and a fleet without another node that can still take the copy is
    /// `instance.no_eligible_task_node`, also while the default's seed is in flight. A full node can, and so can one
    /// whose replica is being refreshed: `instance.task_capacity_reached` waits for either.
    fn check_linux_task_placement<'a>(
        &'a self,
        project: i64,
        name: &'a str,
        excluded: Option<&'a str>,
    ) -> BoxFuture<'a, HostResult<()>>;
    /// Whether an opted-in Linux task node other than `node` is healthy now and holds the Project's current seed,
    /// whatever its free slots and whether a deployment of the default waits or runs.
    fn other_linux_task_node<'a>(
        &'a self,
        project: i64,
        node: &'a str,
    ) -> BoxFuture<'a, HostResult<bool>>;
    /// Uses core Instance admission to clone a Project's development seed on the same node.
    fn instance_clone(
        &self,
        clone: RestrictedClone,
    ) -> BoxFuture<'_, HostResult<(i64, OperationFacts)>>;
    /// Uses core Instance admission to destroy an Instance, if it still exists.
    fn instance_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<Option<OperationFacts>>>;
    /// Wakes sleeping restricted Instance `id` for a step that needs it, as an `instance.wake` Operation. Waits first
    /// for any Operation that holds the Instance, then for the wake, and answers once the Instance is awake and its
    /// Conn Server answers. An Instance that is not asleep needs no wake. Refuses with the wake's error when it fails.
    ///
    /// `files` are the current [`RestrictedClone::files`]: a macOS VM's wake brings them and its Conn Server up to date
    /// before it answers. Empty updates neither.
    ///
    /// Refuses with `instance.task_capacity_reached`, and sends nothing, when a Linux task Instance sleeps on a node with
    /// `task_slots` and its wake [claimed](crate::Extension::claimed_linux_wakes) none: it was awake when the wake was
    /// admitted, and the Operation that held it put it to sleep.
    fn instance_wake(&self, id: i64, files: Vec<AgentHomeFile>) -> BoxFuture<'_, HostResult<()>>;
    /// Starts putting awake restricted Instance `id` to sleep for Tasks, freeze only: an `instance.sleep` Operation whose
    /// container is frozen, or keeps running when its memory does not fit in swap (`instance.sleep_would_stop`); it is
    /// never stopped. Answers the running Operation, which holds the Instance until it ends ([`Host::wait_operation`]),
    /// or `None` for an Instance that is not awake. Refuses at once while another Operation holds the Instance
    /// (`instance.lifecycle_busy`) and for a macOS VM (`node.unsupported_platform`).
    fn instance_sleep_frozen(&self, id: i64) -> BoxFuture<'_, HostResult<Option<OperationFacts>>>;
    /// A node-owned Process by node and name.
    fn process<'a>(
        &'a self,
        node: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<ProcessFacts>>>;
    /// Creates a Docker Process using the core Process family.
    fn process_create(&self, process: DockerProcess) -> BoxFuture<'_, HostResult<OperationFacts>>;
    /// Starts or stops an existing node-owned Docker Process without removing its container.
    fn docker_process_control(
        &self,
        id: i64,
        target: StartProcess,
    ) -> BoxFuture<'_, HostResult<OperationFacts>>;
    /// Replaces a Docker Process image using the core Process family's health checks and rollback.
    fn process_update_image(
        &self,
        id: i64,
        image: String,
    ) -> BoxFuture<'_, HostResult<OperationFacts>>;
    /// Reconciles an existing node-owned Docker Process against the owning extension's typed spec,
    /// returning `None` when the stored spec already matches and no node action is needed.
    fn process_reconcile_docker(
        &self,
        id: i64,
        process: DockerProcess,
    ) -> BoxFuture<'_, HostResult<Option<OperationFacts>>>;
    /// Whether [`Self::process_reconcile_docker`] would start a container now, for whoever has to open what that reads first.
    fn process_reconcile_starts<'a>(
        &'a self,
        id: i64,
        process: &'a DockerProcess,
    ) -> BoxFuture<'a, HostResult<bool>>;
    /// Destroys a node-owned Process using the core Process family.
    fn process_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>>;
    /// The runtime state of a node-owned Docker Process, read directly from the node.
    fn docker_process_state<'a>(
        &'a self,
        process: &'a ProcessFacts,
    ) -> BoxFuture<'a, HostResult<Option<String>>>;
    /// Whether Docker answers on a Linux node, asked before an exporter order changes it.
    fn docker_available<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<bool>>;
    /// Opens node ports for the running Operation before it uses them, and waits until each strict node they are on lets
    /// their consumers through. They stay open until the Operation ends, and longer when
    /// [`crate::Extension::node_exposures`] names them by then. Fails with `firewall.path_not_open`.
    ///
    /// No node of them gets strict access while the caller keeps the answer: until whatever uses the ports was started. It waits for no
    /// [`Self::lock`] meanwhile, and opens nothing on another node: somebody else can hold that lock and wait for such a switch.
    fn open_node_exposures(
        &self,
        exposures: Vec<crate::NodeExposure>,
    ) -> BoxFuture<'_, HostResult<OpenPorts>>;
    /// Keeps node ports that are in use open until the running Operation ends, whatever the records say by then. Waits for no
    /// node.
    fn keep_node_exposures(
        &self,
        exposures: Vec<crate::NodeExposure>,
    ) -> BoxFuture<'_, HostResult<()>>;
    /// Applies the node's native host exporter and optional Caddy listener.
    fn metrics_exporter_converge<'a>(
        &'a self,
        node: &'a str,
        input: ExporterConverge,
    ) -> BoxFuture<'a, HostResult<ExporterConverged>>;
    /// Removes the node's native exporter configuration and Caddy listener.
    fn metrics_exporter_remove<'a>(
        &'a self,
        node: &'a str,
        unit: ExporterUnit,
    ) -> BoxFuture<'a, HostResult<()>>;
    /// Applies the native cAdvisor of a node without Docker, and answers once it serves. The inner refusal is the agent's: the node
    /// has the cAdvisor from before. The outer one means that no answer came, so nobody knows which one the node has.
    fn metrics_cadvisor_converge<'a>(
        &'a self,
        node: &'a str,
        input: CadvisorConverge,
    ) -> BoxFuture<'a, HostResult<Result<(), Refusal>>>;
    /// Removes the node's native cAdvisor, if there is one.
    fn metrics_cadvisor_remove<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>>;
    /// Updates the Caddy listener for a different scraper or removes it.
    fn metrics_caddy_configure<'a>(
        &'a self,
        node: &'a str,
        listener: Option<CaddyMetricsListener>,
    ) -> BoxFuture<'a, HostResult<bool>>;
    /// Reads the listener and paths that the node's Caddy currently serves.
    fn metrics_caddy_targets<'a>(
        &'a self,
        node: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<CaddyMetricsTargets>>>;
    /// What `scope` reaches for `caller`, and the epoch of the event counters in which that holds. One node or Project reaches
    /// itself when the caller is that node or has access to it. All that is granted is the whole fleet with Hub access, and
    /// otherwise the caller's own node, those it has a grant to and their Projects. `None` without access, and for a resource
    /// that does not exist. The caller counts by its identity, whatever name it came with.
    fn dashboard_access<'a>(
        &'a self,
        caller: &'a crate::Caller,
        scope: crate::dashboard::Scope,
    ) -> BoxFuture<'a, HostResult<Option<crate::dashboard::Access>>>;
    /// Asks the node with the identity `node_id` a Dashboard question that its Metrics answers. It changes nothing there. When
    /// the node gives no answer to it, the answer is a gap that says why.
    fn metrics_dashboard<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a crate::dashboard::Query,
    ) -> BoxFuture<'a, HostResult<crate::dashboard::Reply>>;
    /// Asks the node with the identity `node_id` about the requests to some Routes, as [`Self::metrics_dashboard`] does.
    fn metrics_routes<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a crate::dashboard::routes::Query,
    ) -> BoxFuture<'a, HostResult<crate::dashboard::routes::Reply>>;
    /// Asks the node with the identity `node_id` what ran, as [`Self::metrics_dashboard`] does.
    fn metrics_runs<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a crate::dashboard::runs::Query,
    ) -> BoxFuture<'a, HostResult<crate::dashboard::runs::Reply>>;
    /// Asks the node with the identity `node_id` how the database servers were used, as [`Self::metrics_dashboard`] does.
    fn metrics_databases<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a crate::dashboard::databases::Query,
    ) -> BoxFuture<'a, HostResult<crate::dashboard::databases::Reply>>;

    /// Asks the node with the identity `node_id` about some Processes over time, as [`Self::metrics_dashboard`] does.
    fn metrics_processes<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a crate::dashboard::processes::Query,
    ) -> BoxFuture<'a, HostResult<crate::dashboard::processes::Reply>>;
    /// Changes the copy of the task facts on the node with the identity `node_id`, or asks how far it is. Refuses with
    /// [`crate::task_insights::Unavailable::Node`] when the node does not take it.
    fn metrics_task_facts<'a>(
        &'a self,
        node_id: &'a str,
        call: &'a crate::task_insights::FactsCall,
    ) -> BoxFuture<'a, HostResult<crate::task_insights::Cursor>>;
    /// Asks that node for the Tasks report, which it computes from its copy. It changes nothing there. Refuses as
    /// [`Self::metrics_task_facts`] does.
    fn metrics_task_report<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a crate::task_insights::Query,
    ) -> BoxFuture<'a, HostResult<crate::task_insights::Reply>>;
    /// Asks that node for the rolling summary that Metrics scrapes, which it computes from the same copy. It changes nothing
    /// there. Refuses as [`Self::metrics_task_facts`] does.
    fn metrics_task_rolling<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a crate::task_insights::RollingQuery,
    ) -> BoxFuture<'a, HostResult<crate::task_insights::RollingReply>>;
    /// Asks that node which public advisories affect the packages of `query`, at most [`orbit_proto::advisories::PAGE_BYTES`] of
    /// them. It matches them in its own copy of the feeds: nothing of the query leaves the fleet or is kept. Refuses with
    /// `dependencies.advisories_unavailable` when the node gives no answer.
    fn metrics_advisories<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a orbit_proto::advisories::Query,
    ) -> BoxFuture<'a, HostResult<orbit_proto::advisories::Reply>>;
    /// Has that node rule on the subjects of `call`, at most [`orbit_proto::advisories::PAGE_BYTES`] of them, in all of its public
    /// catalogs. Like [`Self::metrics_advisories`] it is answered in the fleet and refused alike.
    fn metrics_advisories_assess<'a>(
        &'a self,
        node_id: &'a str,
        call: &'a orbit_proto::advisories::Assess,
    ) -> BoxFuture<'a, HostResult<orbit_proto::advisories::Assessment>>;
    /// The identity of each node whose Tool Managers told of their packages, with a text that changes whenever that does.
    fn package_observations(&self) -> BoxFuture<'_, HostResult<Vec<(String, String)>>>;
    /// What the Tool Managers of the node with that identity last told of each package. No node is asked.
    fn observed_packages<'a>(
        &'a self,
        node_id: &'a str,
    ) -> BoxFuture<'a, HostResult<Vec<ObservedPackage>>>;
    /// That of one Tool or package, by its ID.
    fn observed_package(&self, id: i64) -> BoxFuture<'_, HostResult<Option<ObservedPackage>>>;
    /// What serves Instance `id` and how the public gets there, from the Hub's records now. `None` when it does not exist.
    fn instance_reach(&self, id: i64) -> BoxFuture<'_, HostResult<Option<InstanceReach>>>;
    /// Has that node check its advisory feeds in the background if that is due, and answers how they are. Refuses as
    /// [`Self::metrics_advisories`] does.
    fn metrics_advisories_refresh<'a>(
        &'a self,
        node_id: &'a str,
    ) -> BoxFuture<'a, HostResult<Vec<orbit_proto::advisories::Feed>>>;
    /// IDs of awake, active web Instances with effective `FrankenPHP` metrics enabled, sorted ascending.
    fn web_instances<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<Vec<i64>>>;
    /// A Route by domain.
    fn route<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, HostResult<Option<RouteFacts>>>;
    /// Active public custom proxy Routes on ingress whose HTTPS upstream is the Instance's domain or
    /// another of its active Routes, by Route ID.
    fn instance_public_proxies(&self, instance: i64) -> BoxFuture<'_, HostResult<Vec<RouteFacts>>>;
    /// Creates a Route using the core Route family and returns its ID and Operation.
    fn route_create(&self, route: RouteCreate) -> BoxFuture<'_, HostResult<(i64, OperationFacts)>>;
    /// Destroys a Route using the core Route family.
    fn route_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>>;
    /// Looks up an Operation.
    fn operation(&self, id: Uuid) -> BoxFuture<'_, HostResult<Option<OperationFacts>>>;
    /// Starts a Hub-local Operation and returns its standard HTTP 202 response.
    /// The job stays in memory. Its refusal code and message must be safe to publish.
    fn start_operation(
        &self,
        kind: &'static str,
        lock: HostLock,
        job: BoxFuture<'static, HostResult<()>>,
    ) -> BoxFuture<'_, HostResult<axum::response::Response>> {
        self.start_operation_with_output(
            kind,
            lock,
            Box::pin(async move { job.await.map(|()| OperationOutput::default()) }),
        )
    }
    /// Starts a Hub-local Operation whose successful result is returned by operation:show.
    fn start_operation_with_output(
        &self,
        kind: &'static str,
        lock: HostLock,
        job: BoxFuture<'static, HostResult<OperationOutput>>,
    ) -> BoxFuture<'_, HostResult<axum::response::Response>> {
        self.start_operation_with_input(kind, serde_json::json!({}), lock, job)
    }
    /// [`Host::start_operation_with_output`] that records `input` as the Operation's input, which `operation:show`
    /// returns and a restart that interrupts the Operation reads. `input` holds only identifiers that are safe to
    /// publish, never a secret.
    fn start_operation_with_input(
        &self,
        kind: &'static str,
        input: serde_json::Value,
        lock: HostLock,
        job: BoxFuture<'static, HostResult<OperationOutput>>,
    ) -> BoxFuture<'_, HostResult<axum::response::Response>>;
    /// Records a Hub-local Operation, lets `admit` commit the work that names it while the caller still holds `lock`,
    /// then runs `job` and returns the standard HTTP 202 response. When `admit` refuses, the Operation settles failed
    /// with that refusal, `job` never runs and the refusal is returned.
    fn start_admitted_operation(
        &self,
        kind: &'static str,
        lock: HostLock,
        admit: AdmitOperation,
        job: BoxFuture<'static, HostResult<OperationOutput>>,
    ) -> BoxFuture<'_, HostResult<axum::response::Response>> {
        self.start_admitted_operation_with_input(kind, serde_json::json!({}), lock, admit, job)
    }
    /// [`Host::start_admitted_operation`] that records `input` as [`Host::start_operation_with_input`] does.
    fn start_admitted_operation_with_input(
        &self,
        kind: &'static str,
        input: serde_json::Value,
        lock: HostLock,
        admit: AdmitOperation,
        job: BoxFuture<'static, HostResult<OperationOutput>>,
    ) -> BoxFuture<'_, HostResult<axum::response::Response>>;
    /// The standard HTTP 202 response for an Operation recorded earlier, as its start returned it, or `None` when no
    /// Operation has that ID. For a request replayed with its own identity.
    fn accepted_operation(
        &self,
        id: Uuid,
    ) -> BoxFuture<'_, HostResult<Option<axum::response::Response>>>;
    /// Starts an in-flight internal Operation whose node orders can be cancelled.
    fn start_internal_operation(
        &self,
        kind: &'static str,
        lock: HostLock,
        job: BoxFuture<'static, HostResult<()>>,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        self.start_internal_operation_with_output(
            kind,
            lock,
            Box::pin(async move { job.await.map(|()| OperationOutput::default()) }),
        )
    }
    /// [`Host::start_internal_operation`] for a job whose successful result `operation:show` returns. A Host that keeps
    /// no results runs the job and drops its result.
    fn start_internal_operation_with_output(
        &self,
        kind: &'static str,
        lock: HostLock,
        job: BoxFuture<'static, HostResult<OperationOutput>>,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        self.start_internal_operation_with_input(kind, serde_json::json!({}), lock, job)
    }
    /// [`Host::start_internal_operation_with_output`] that records `input` as [`Host::start_operation_with_input`]
    /// does.
    fn start_internal_operation_with_input(
        &self,
        kind: &'static str,
        input: serde_json::Value,
        lock: HostLock,
        job: BoxFuture<'static, HostResult<OperationOutput>>,
    ) -> BoxFuture<'_, HostResult<OperationFacts>>;
    /// [`Host::start_internal_operation_with_output`] whose Operation, a keyed request's `Idempotency-Key` receipt and the
    /// work `admit` writes for it commit in one transaction before `job` is dispatched. `admit` runs inside that
    /// transaction and must not open its own or wait. When it refuses, everything rolls back, `job` never runs and the
    /// refusal is returned: no Operation, receipt or record is left, so a retry with the same key starts once.
    fn start_admitted_internal_operation(
        &self,
        kind: &'static str,
        lock: HostLock,
        admit: AdmitOperation,
        job: BoxFuture<'static, HostResult<OperationOutput>>,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        self.start_admitted_internal_operation_with_input(
            kind,
            serde_json::json!({}),
            lock,
            admit,
            job,
        )
    }
    /// [`Host::start_admitted_internal_operation`] that records `input` as [`Host::start_operation_with_input`] does.
    fn start_admitted_internal_operation_with_input(
        &self,
        kind: &'static str,
        input: serde_json::Value,
        lock: HostLock,
        admit: AdmitOperation,
        job: BoxFuture<'static, HostResult<OperationOutput>>,
    ) -> BoxFuture<'_, HostResult<OperationFacts>>;
    /// Commits local Project changes and their completed Operation together. If the callback
    /// returns `false`, there was no change to record. The callback runs in SQLite and must not
    /// call external services.
    fn commit_project_operation<'a>(
        &'a self,
        kind: &'static str,
        project: i64,
        commit: BoxFuture<'a, HostResult<bool>>,
    ) -> BoxFuture<'a, HostResult<()>>;
    /// Requests cancellation of a running internal Operation.
    fn cancel_operation(&self, id: Uuid);
    /// Waits on the Hub's completion notification until the Operation settles or the deadline expires.
    fn wait_operation(
        &self,
        id: Uuid,
        timeout: Duration,
    ) -> BoxFuture<'_, HostResult<OperationFacts>>;
    /// Claims a key in the extension's namespace.
    ///
    /// # Errors
    ///
    /// Returns `extension.busy` if another caller holds the key.
    fn try_lock(&self, extension: &'static str, key: &str) -> HostResult<HostLock>;
    /// Waits for an extension-scoped claim. Internal Operations can cancel this wait.
    /// Call outside a SQLite transaction.
    fn lock<'a>(
        &'a self,
        extension: &'static str,
        key: &str,
    ) -> BoxFuture<'a, HostResult<HostLock>>;
    /// Whether an extension's switch is on.
    fn extension_enabled<'a>(&'a self, slug: &'a str) -> BoxFuture<'a, HostResult<bool>>;
    /// The enabled extensions that depend on the named extension.
    fn enabled_dependents<'a>(&'a self, slug: &'a str) -> BoxFuture<'a, HostResult<Vec<String>>>;
    /// Queues a validated client event for the current transaction's commit.
    fn publish_live(&self, event: PendingEvent) -> BoxFuture<'_, HostResult<()>>;
    /// Ends the raw annotation capture context of archived Tasks: records each of `task_ids` (the archived parent and
    /// every subtask) as archived, empties the payload of each annotation bound to one, and queues its screenshot file
    /// for unlinking. Joins the caller's transaction, so call it inside the archive's; it never touches a file.
    /// Repeating it changes nothing more. Annotation writes that name an archived Task are refused from then on.
    ///
    /// # Errors
    ///
    /// Returns a refusal if the Hub database is unavailable.
    fn purge_archived_annotations<'a>(
        &'a self,
        task_ids: &'a [i64],
    ) -> BoxFuture<'a, HostResult<()>>;
    /// Unlinks the screenshot files queued by [`Self::purge_archived_annotations`] and answers how many went. Call it
    /// right after the archive commits. A file that cannot be unlinked stays queued and is retried at the next drain
    /// and at Hub startup, so a caller may log a refusal and carry on.
    ///
    /// # Errors
    ///
    /// Refuses while a Hub database transaction is open, or if the Hub database is unavailable.
    fn drain_annotation_purge(&self) -> BoxFuture<'_, HostResult<usize>>;
    /// Ends the Project schedule run that created `task`, as the task ended. Joins the caller's transaction, so call it
    /// inside the one that ends or deletes the task. A `skipped` run that names the task stays `skipped`.
    ///
    /// # Errors
    ///
    /// Returns a refusal if the Hub database is unavailable.
    fn task_ended(&self, task: i64, end: TaskEnd) -> BoxFuture<'_, HostResult<()>>;
    /// Counts a top-level task that ended and its final tokens in the Hub's durable event counters. Joins the caller's
    /// transaction: call it last in the one that ends the task first, and never for a repeated end.
    ///
    /// # Errors
    ///
    /// Returns a refusal if the Hub database is unavailable.
    fn count_ended_task<'a>(&'a self, ended: &'a EndedTask) -> BoxFuture<'a, HostResult<()>>;
    /// Counts the merge of a top-level task of `project` in the same counters, with the milliseconds from its start to the
    /// merge when both are known in that order. Joins the caller's transaction: call it in the one that records the merge
    /// first, and never for a repeated one.
    ///
    /// # Errors
    ///
    /// Returns a refusal if the Hub database is unavailable.
    fn count_task_merge(
        &self,
        project: i64,
        cycle_ms: Option<u64>,
    ) -> BoxFuture<'_, HostResult<()>>;
    /// Counts a merge of Project `project` that went live `delay` after it, in its first production release. Joins the
    /// caller's transaction: call it last in the one that records the release of the merge, and once for each merge.
    ///
    /// # Errors
    ///
    /// Returns a refusal if the Hub database is unavailable.
    fn count_delivered_merge(
        &self,
        project: i64,
        delay: std::time::Duration,
    ) -> BoxFuture<'_, HostResult<()>>;
    /// Counts a review of a task of `project` that gave `verdict`. Joins the caller's transaction: call it in the one that
    /// records the review, which a repeated receipt cannot commit.
    ///
    /// # Errors
    ///
    /// Returns a refusal if the Hub database is unavailable.
    fn count_task_review(
        &self,
        project: i64,
        verdict: ReviewVerdict,
    ) -> BoxFuture<'_, HostResult<()>>;
    /// Records the token counters of `models` at zero, so that a scrape can see them before a task that used them ends.
    /// Joins the caller's transaction. One that has counters keeps them.
    ///
    /// # Errors
    ///
    /// Returns a refusal if the Hub database is unavailable.
    fn expect_task_models<'a>(&'a self, models: &'a [ModelLabel]) -> BoxFuture<'a, HostResult<()>>;
    /// Reads the Hub's durable event counters. It writes nothing and reads no history.
    ///
    /// # Errors
    ///
    /// Returns a refusal if the Hub database is unavailable.
    fn event_counters(&self) -> BoxFuture<'_, HostResult<EventCounters>>;
    /// Reads what the Hub counted on its link to the message bus since it started, and asks the bus for its state now, for up
    /// to `inspect_timeout`. It writes nothing, and a bus that does not answer is no error: see [`BusMetrics::broker`].
    fn bus_metrics(&self, inspect_timeout: Duration) -> BoxFuture<'_, BusMetrics>;
}
