//! Orbit's extensions: optional Hub features behind one switch each.
//!
//! An extension lives in its own crate (`crates/ext-<name>`) and implements [`Extension`]. The Hub composes every
//! extension crate in one place, its registration point, into a [`Registry`]. The registry is the only list of
//! extensions. It holds the switch rules: [`Registry::enable`] refuses while a dependency is off and runs the enable
//! check before the switch turns on; [`Registry::disable`] refuses while an enabled extension depends on the one being
//! turned off, and runs the disable hook after the switch turns off.
//!
//! The switch only shows or hides a feature. Routes and MCP tools always register, so the schema does not depend on
//! the switch, and turning an extension off keeps its data.

pub mod advisory_findings;
pub mod ci;
pub mod counters;
mod host;
pub mod insights;
/// What the Hub tells a node about over the message bus ([`Host::notify`]).
pub use orbit_bus_proto::fleet::Notice;
pub use orbit_proto::dashboard;
pub use orbit_proto::docker::{DockerStartup, HOST_ROOT, HostInspection};
pub use orbit_proto::health_check::HealthCheck;
pub use orbit_proto::ingress::{FORWARDED_PEER_HEADER, RestrictedProxy};
pub use orbit_proto::instance::{
    AgentHomeFile, INSTANCE_NO_ELIGIBLE_TASK_NODE, INSTANCE_TASK_CAPACITY_REACHED,
};
pub use orbit_proto::metrics::{
    BUS_JOB, CADDY_METRICS_PORT, CaddyMetricsListener, CaddyMetricsTargets, CadvisorConverge,
    CadvisorReads, EVENT_COUNTERS_JOB, ExporterConverge, ExporterConverged, NATIVE_CADVISOR_PORT,
    NODE_EXPORTER_JOB, NODE_EXPORTER_PORT, PROCESS_CPU, PROCESS_MEMORY, PROCESS_UNIT,
    PROMETHEUS_PORT, SCRAPE_SECONDS, cadvisor_arguments, node_exporter_arguments, page_key,
    reads_instances,
};
pub mod live;
mod rotation;
mod transaction;

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use std::{ffi::OsString, fmt};

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use laravel::{
    container::Registrar,
    db::{Connection, Migrations, Transaction},
};

mod api;

/// Whether `id` is a Conn panel ID: 1 to 64 lowercase ASCII letters, digits and hyphens.
#[must_use]
pub fn is_panel_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// The approved model ID per family, by provider and family, as Core YAML names them.
pub type ApprovedModels =
    std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>;

/// A model the AI Router offers and Core YAML does not name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewModel {
    /// One ID for every spelling of the model: without a date or an effort level.
    pub id: String,
    /// The exact ID the router offers.
    pub model: String,
    /// The provider that owns it.
    pub provider: String,
    /// Its curated family. `None` outside the known families.
    pub family: Option<String>,
}

/// One approved model version its family does not run yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedModel {
    /// The AI Router provider, such as `codex`.
    pub provider: String,
    /// The family key, such as `astra`.
    pub family: String,
    /// The exact model ID.
    pub model: String,
    /// Whether the model can be released now: the AI Router offers it.
    pub offered: bool,
}

/// An Orbit panel's current Project binding: its `orbitProject` slug and, when the row carries one, its
/// `orbitProjectId`. Both are as stored; neither has been checked against the Projects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredPanel {
    /// The source Project's API slug, as the panel names it.
    pub project_slug: String,
    /// The source Project's numeric ID, when the panel names one.
    pub project_id: Option<i64>,
}

/// The default owner thread of an annotation an Instance files: its active task's first implementer conversation, in
/// the Conn environment it ran in, with the task and attempt (the conversation row) it binds to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnotationRootThread {
    /// The Conn environment the conversation ran in.
    pub environment_id: String,
    /// The conversation's thread.
    pub thread_id: String,
    /// The Instance's active task.
    pub task_id: i64,
    /// The conversation row (`task_agent_conversations`), the annotation's attempt.
    pub attempt_id: i64,
}

/// What people call a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskName {
    /// Its Project's code and its own number, such as `ABC-12`.
    pub identifier: String,
    /// Its title.
    pub title: String,
    /// When it was created. A record from before then is about another task, which had the same ID and is gone.
    pub created_at: DateTime<Utc>,
}

pub use api::{Api, Operation, Recorded, ToolInput};
pub mod ci_places;
pub mod deployment;
pub mod task_groups;
pub mod task_insights;
pub mod task_merge;
pub mod task_publication;
pub mod task_pull_requests;
use serde_json::{Map, Value, json};

pub use deployment::{
    DeploymentOutcome, DeploymentSettled, DeploymentSource, HubReleaseRollout, InstanceDeployed,
    ProductionRelease, ProductionReleases,
};
pub use host::{
    AcceptedTaskTurn, ActionCheck, AdmitCopy, AdmitOperation, BUS_CALL_BOUNDS, BusCallCounts,
    BusCallDurationHistogram, BusHubMetrics, BusMetrics, CheckCommands, ConnEnvironmentAccess,
    CreateFailure, DatabaseConnection, DatabaseCredential, DatabaseCredentialKind,
    DatabaseCredentialTarget, DockerPort, DockerProcess, DockerRestart, DockerVolume, Elsewhere,
    ExporterUnit, GitHubContentsAccess, GitHubQueueAccess, GitHubRunner, Host, HostLock,
    HostResult, InstanceFacts, InstanceReach, LinuxTaskNode, MacRunner, NodeFacts, ObservedPackage,
    OpenPorts, OperationFacts, OperationOutput, OperationStatus, PrivateRouteTls, ProcessFacts,
    ProjectFacts, PublicRoute, PublishedPullRequest, RestrictedClone, ReviewedPullRequest,
    RouteCreate, RouteFacts, RoutePublication, RouteTarget, Secret, StartProcess, TaskBranchBundle,
    TaskPageAsk, TaskPageFacts, TaskPullRequest, TaskSlots, TaskTurnStatus, Transactions,
};
pub use rotation::{EncryptedColumn, EncryptedTable, KeyRotationError};
#[cfg(feature = "testing")]
pub use transaction::testing;
pub use transaction::transaction;

/// The peer identity established by the Hub for the current request.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Caller {
    /// The connection comes from the registered address of this node.
    Node {
        /// Who it is: the identity the Hub gave it, which a rename keeps and no other node ever has. What a record of
        /// the caller holds and compares.
        id: String,
        /// What it is called now.
        name: String,
    },
    /// The request passed authentication, but its peer address identifies no node.
    Unidentified,
}

impl Caller {
    /// The current name of the calling node, when the Hub could identify it.
    pub fn node(&self) -> Option<&str> {
        match self {
            Self::Node { name, .. } => Some(name),
            Self::Unidentified => None,
        }
    }

    /// The identity of the calling node, when the Hub could identify it.
    pub fn node_id(&self) -> Option<&str> {
        match self {
            Self::Node { id, .. } => Some(id),
            Self::Unidentified => None,
        }
    }
}

/// A refusal with an HTTP status and an error code, such as an enable check that is not met yet. The Hub renders
/// it as its error envelope, `{"error": {"code", "message"}}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// The HTTP status, such as 409.
    pub status: u16,
    /// The error code, such as `ai_router.disabled`.
    pub code: &'static str,
    /// What went wrong and what to do about it.
    pub message: String,
    /// Optional structured data in the HTTP or MCP error envelope.
    pub details: Option<Value>,
}

impl Refusal {
    /// A refusal with this status, code and message.
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            details: None,
        }
    }

    /// Includes structured details in the error envelope.
    #[must_use]
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// The HTTP or MCP error envelope.
    pub fn body(&self) -> Value {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(details) = &self.details {
            error["details"] = details.clone();
        }
        json!({"error": error})
    }

    /// A 409 refusal: the request conflicts with the current state.
    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(409, code, message)
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for Refusal {}

impl axum::response::IntoResponse for Refusal {
    fn into_response(self) -> axum::response::Response {
        let status = axum::http::StatusCode::from_u16(self.status)
            .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        (status, axum::Json(self.body())).into_response()
    }
}

impl laravel::http::IntoResponse for Refusal {
    fn into_response(self) -> laravel::http::Response {
        laravel::http::IntoResponse::into_response(axum::response::IntoResponse::into_response(
            self,
        ))
    }
}

/// A maintenance subcommand that runs with the existing Hub database and no serving services.
/// The Hub opens the database read-only when the arguments include `--dry-run`.
#[derive(Debug)]
pub struct OfflineCommand {
    /// The command name after `orbit-hub`.
    pub name: &'static str,
    /// Runs the command and returns its output for stdout.
    pub run: fn(Connection, Vec<OsString>) -> BoxFuture<'static, laravel::Result<String>>,
}

/// A TCP port of a node that an extension's services answer on, and who uses it. A strict node opens it to them alone: over
/// `WireGuard`, or on the network of the [host](Self::host) they dial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeExposure {
    /// The node that answers: its name, or the [host](Self::host) its consumers dial.
    pub node: String,
    /// What answers there, such as `node-exporter`: 1 to 30 lowercase letters, digits and inner hyphens.
    pub service: &'static str,
    /// The port the consumers dial. For a container it is the published one.
    pub port: u16,
    /// The nodes that use it.
    pub consumers: Vec<String>,
    /// Whether the Hub itself uses it.
    pub hub: bool,
}

impl NodeExposure {
    /// The host its consumers dial, when [`node`](Self::node) is one: an IPv4 address, or a DNS name with its final dot.
    /// A node's name has no dot. The Hub opens the port on the node that each consumer reaches at that host, as the
    /// private DNS answers it, and nowhere for a host outside the fleet. A name that a Route serves on that port opens
    /// nothing: the Route has its web access.
    #[must_use]
    pub fn host(&self) -> Option<&str> {
        self.node.contains('.').then_some(&*self.node)
    }
}

/// A TCP port that an extension still has to reach from the Hub to clean up. It admits nobody but the Hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupExposure {
    /// The node that answers, as in [`NodeExposure::node`].
    pub node: String,
    /// What answers there, as in [`NodeExposure::service`].
    pub service: &'static str,
    /// The port the Hub dials.
    pub port: u16,
}

impl From<CleanupExposure> for NodeExposure {
    fn from(cleanup: CleanupExposure) -> Self {
        Self {
            node: cleanup.node,
            service: cleanup.service,
            port: cleanup.port,
            consumers: Vec::new(),
            hub: true,
        }
    }
}

/// A Hub-local job scheduled by an extension.
#[derive(Debug)]
pub struct ScheduledWork {
    /// Time between ticks. The first run is one period after Hub startup.
    pub period: Duration,
    /// Runs one tick, in the Hub application context.
    pub tick: fn() -> BoxFuture<'static, HostResult<()>>,
    /// Whether it also runs while the switch is off, such as cleanup outside Orbit that must still finish.
    pub while_disabled: bool,
}

/// An optional Hub feature behind one switch.
///
/// The switch rules live in [`Registry`]; an extension only declares itself and its parts.
pub trait Extension: Send + Sync + 'static {
    /// The switch slug, such as `ai-router`.
    fn slug(&self) -> &'static str;

    /// One sentence that describes the extension.
    fn description(&self) -> &'static str;

    /// The optional offline maintenance subcommand, available independently of the switch.
    fn offline_command(&self) -> Option<OfflineCommand> {
        None
    }

    /// The slugs of the extensions that must be on before this one.
    fn dependencies(&self) -> &'static [&'static str] {
        &[]
    }

    /// The enable check. It runs before the switch turns on, while the switch is still off, and a refusal leaves the
    /// switch as it was. It runs again when an enabled extension is enabled, so it must be safe to repeat. Setup that
    /// needs fleet resources belongs in the extension's own setup operation, not here.
    fn enable(&self) -> BoxFuture<'_, Result<(), Refusal>> {
        Box::pin(async { Ok(()) })
    }

    /// The disable hook. It runs after the switch turns off and must be safe to repeat. Disabling is not teardown:
    /// the extension's data stays.
    fn disable(&self) -> BoxFuture<'_, Result<(), Refusal>> {
        Box::pin(async { Ok(()) })
    }

    /// Loads application-local configuration for this extension.
    fn configure(&self, _config: &mut laravel::config::Config, _env: &laravel::config::Env) {}

    /// Registers application-local services used by this extension.
    fn services(&self, _services: &mut Registrar) {}

    /// Reconciles background work against the committed switch. The Hub calls this at boot
    /// and after switch changes, outside the switch transaction.
    fn reconcile_runtime(&self) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// The extension's periodic Hub-local jobs.
    fn scheduled_work(&self) -> &'static [ScheduledWork] {
        &[]
    }

    /// Notifies an enabled extension after changes affecting database credentials.
    /// Treat the identities as invalidations and read current state through [`Host`]. The mutation
    /// has already committed, so a hook failure cannot change the database Operation's outcome.
    fn database_credentials_changed<'a>(
        &'a self,
        _targets: &'a [DatabaseCredentialTarget],
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Prepare a VPN endpoint change before moving peers off their current transport.
    fn prepare_vpn_endpoint<'a>(
        &'a self,
        _endpoint: Option<&'a str>,
        _listen_port: u16,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Notifies an enabled extension after a host firewall or Node settings change.
    fn firewall_changed<'a>(&'a self, _node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Checks, before anything changes, that what an enabled extension keeps for the firewall of `node` is sound now and stays so once
    /// Orbit's own table decides there in place of `ufw`, with the waiting operator rules `allows` in it. It may ask others and take
    /// its time. A refusal keeps the node as it is.
    fn ufw_retirement_ready<'a>(
        &'a self,
        _node: &'a str,
        _allows: &'a [i64],
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Records that Orbit's own table decides on `node` now, in the transaction that records the same of the node and its rules. It
    /// only writes its own records, also while the extension is disabled. A retirement that was undone calls nothing.
    fn ufw_retired<'a>(&'a self, _node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Notifies an enabled extension after a node successfully joins or converges.
    fn node_converged<'a>(&'a self, _node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Cleans up extension-owned data after a node and its record are gone. Runs even while disabled. A failure never
    /// brings the node back, so an extension keeps what it still has to do and repeats it.
    fn node_removed<'a>(&'a self, _node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// The typed signal that the agent of a node with Instances is back, also of one that only serves production: the node came online, or a new agent process
    /// took over while the node stayed online (an update, a crash or a manual restart). Sent once per such change, never on a timer. An order the agent refused
    /// or missed while it was offline, old or restarting may now succeed. The Hub waits for the hook in a background
    /// task, so it may wait for the extension's own locks.
    fn node_agent_returned<'a>(&'a self, _node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// The typed signal that a live release settled: a Hub release, or a deploy or rollback of a Project's live
    /// Instance. Sent once, after its record commits; a Hub restart may lose it, so an extension that needs every
    /// settlement also reads the latest ones at boot ([`Host::recent_settled_deployments`]). The Hub waits for the
    /// hook in a background task, so it may wait for the extension's own locks.
    fn deployment_settled<'a>(
        &'a self,
        _event: &'a DeploymentSettled,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// The typed signal that a deploy or rollback of a production Instance or of a Project's default succeeded. Unlike
    /// [`Self::deployment_settled`] it also tells of the default of a Project that has a production Instance, and never of
    /// a failure. Sent after the record commits; a failure or a Hub restart may lose it, so an extension that needs the last
    /// one of each Instance also compares them with its own records ([`Host::deployed_instances`]). The Hub waits for the hook in a background task.
    fn instance_deployed<'a>(
        &'a self,
        _event: &'a InstanceDeployed,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// The typed signal that copy admission for `project`'s default may have reopened, sent after the change
    /// commits: the default's create or deploy ended, its automatic deployment's public tick result changed, or its
    /// automatic deployment policy changed. It is only an invalidation: core clone admission still decides, and keeps
    /// refusing `instance.default_seed_in_flight` while the seed is refreshing, failed or behind. The Hub waits
    /// for the hook in a background task, so it may wait for the extension's own locks.
    fn copy_admission_may_have_reopened(&self, _project: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// The node ports this extension's services use now, from its own records. `nodes` are all nodes. The Hub asks only
    /// while the switch is on, and again every few seconds: an answer leaves out what is no longer used. After an error
    /// the nodes keep what they have. An extension opens a port it has yet to record with [`Host::open_node_exposures`].
    fn node_exposures<'a>(
        &'a self,
        _nodes: &'a [NodeFacts],
    ) -> BoxFuture<'a, HostResult<Vec<NodeExposure>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// The node ports the Hub still has to reach to finish this extension's cleanup, from its own records. The Hub asks
    /// whether the switch is on or off, as often as for [`Self::node_exposures`]. An answer leaves out what is cleaned
    /// up. After an error the nodes keep what they have.
    fn cleanup_exposures(&self) -> BoxFuture<'_, HostResult<Vec<CleanupExposure>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// The VM templates new VMs of this extension are cloned from. The Hub keeps them on the approved provider
    /// CLIs.
    fn vm_templates(&self) -> BoxFuture<'_, HostResult<Vec<String>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// The approved versions of `models` (by provider, then family) that this extension has not released, in order.
    /// `None` when it serves no models now: it is not set up, or keeps none.
    fn unreleased_models<'a>(
        &'a self,
        _models: &'a ApprovedModels,
    ) -> BoxFuture<'a, HostResult<Option<Vec<ApprovedModel>>>> {
        Box::pin(async { Ok(None) })
    }

    /// The models the AI Router offers that Core YAML neither approves nor prices, one per model. `None` when this
    /// extension serves no models now. An error leaves it unknown whether there are any.
    fn new_models(&self) -> BoxFuture<'_, HostResult<Option<Vec<NewModel>>>> {
        Box::pin(async { Ok(None) })
    }

    /// The URL of the AI Router whose models this extension serves. `None` without a configured one.
    fn ai_router_url(&self) -> BoxFuture<'_, HostResult<Option<String>>> {
        Box::pin(async { Ok(None) })
    }

    /// Releases one approved version for its family. An operator's pin stays in effect. Answers false while the
    /// version is not offered, and asks for a fresh list then.
    fn release_model<'a>(&'a self, _model: &'a ApprovedModel) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    /// Whether the queued template refresh `operation` has reached its turn in the Mac FIFO.
    /// `nodes` are all Macs. Checked inside the transaction that claims it, after which its Mac takes
    /// no new task. Only the extension owning placement orders it.
    fn provider_template_turn<'a>(
        &'a self,
        _nodes: &'a [NodeFacts],
        _operation: &'a str,
    ) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    /// Checks the task pool inside the transaction that sends a held template
    /// refresh: the Mac runs and keeps no task VM. Only the extension owning placement knows.
    fn provider_template_idle<'a>(
        &'a self,
        _node: &'a NodeFacts,
    ) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    /// The sleeping task Instances on Linux node `node` whose wake holds a task slot already, also before core records
    /// the `instance.wake`. Core counts each once beside its own records. Called inside core's admission transaction, so
    /// it must not wait.
    fn claimed_linux_wakes<'a>(&'a self, _node: &'a str) -> BoxFuture<'a, Vec<i64>> {
        Box::pin(async { Vec::new() })
    }

    /// The Linux nodes that a sleeping task Instance's wake waits for: it was refused its task slots, its node is online
    /// and the node's whole `task_slots` can hold it. Core places no new task copy on them, so a start cannot keep taking
    /// the slots the wake needs. The waiting wake takes no slot: core never counts it as usage. Called inside core's
    /// admission transaction, so it only reads and must not wait.
    fn deferred_linux_wake_nodes(&self) -> BoxFuture<'_, HostResult<Vec<String>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// A Mac's capacity, eligibility or template inventory may have changed.
    /// The extension rechecks admission after commit without waiting for provisioning.
    fn vm_capacity_raised<'a>(&'a self, _node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// The typed signal that Linux task Instance capacity or eligible node readiness may have changed, sent after the
    /// change commits (an Instance destroyed, slept, or failed creation; a replica verified; a Linux `app-dev` node
    /// came online; a sleeping task Instance awake again; or node task settings enabled/raised). It is only an invalidation: core clone admission still
    /// decides. The hook must not wait for the work it starts.
    fn linux_task_capacity_changed(&self) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Waits until the background work the extension started so far has drained. Tests use it to know that work
    /// ended; the Hub never calls it.
    fn background_settled(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    /// Instance IDs for which this enabled extension needs Conn observations.
    fn conn_instances(&self) -> BoxFuture<'_, HostResult<Vec<i64>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Whether `attempt_id` names a task attempt this enabled extension holds, of `task_id` when one is given. A Hub
    /// annotation's display binding stores the ID without a foreign key and holds it only while this answers true.
    fn annotation_attempt_exists(
        &self,
        _task_id: Option<i64>,
        _attempt_id: i64,
    ) -> BoxFuture<'_, HostResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    /// The thread that owns an annotation an Instance files without naming an owner: the first implementer conversation
    /// of the Instance's active task, with that task and attempt as its display binding. `None` when the Instance runs
    /// no active task, or this extension keeps no tasks.
    fn annotation_root_thread(
        &self,
        _instance_id: i64,
    ) -> BoxFuture<'_, HostResult<Option<AnnotationRootThread>>> {
        Box::pin(async { Ok(None) })
    }

    /// What the tasks `ids` are called, by ID, in one query. A task that is gone or has no number of its own has no entry.
    /// It never grants access: the caller checks that its reader may read tasks.
    fn task_names<'a>(
        &'a self,
        _ids: &'a [i64],
    ) -> BoxFuture<'a, HostResult<HashMap<i64, TaskName>>> {
        Box::pin(async { Ok(HashMap::new()) })
    }

    /// The Conn Servers with these environment IDs may answer again: their node connected, or their Instance woke. Sent
    /// once per such change, never on a timer, in a background task. What could not be delivered to them may go now.
    fn conn_servers_returned<'a>(
        &'a self,
        _environments: &'a [String],
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Receives a Conn observation from a node that serves the Instance.
    fn observe_conn<'a>(
        &'a self,
        _observation: &'a orbit_proto::conn::Observation,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Registers the extension's API routes, relative to `/api/v1`. They always register; the Hub refuses them
    /// with 409 `extension.disabled` while the switch is off.
    fn routes(&self, _route: &mut Api<'_>) {}

    /// Reserved labels the extension may publish as private Routes under the fleet suffix.
    fn reserved_route_labels(&self) -> &'static [&'static str] {
        &[]
    }

    /// The path under the API prefix that authorizes traffic to the given reserved private Route label.
    fn private_route_authorization(&self, _label: &str) -> Option<&'static str> {
        None
    }

    /// Event types available on the fleet and profile subjects, respectively.
    fn live_event_types(&self) -> live::EventTypes {
        live::EventTypes::default()
    }

    /// The caller's existing profile for profile-scoped realtime events, when this extension owns profiles.
    fn realtime_profile<'a>(&'a self, _node: &'a str) -> BoxFuture<'a, HostResult<Option<i64>>> {
        Box::pin(async { Ok(None) })
    }

    /// The Orbit panel `panel_id` as it is registered now in the settings `node` shares, when this extension owns
    /// panel registrations. `None` when the node has no such panel. It reads within the caller's transaction and never
    /// grants access: the caller still checks the Project it names.
    fn registered_panel<'a>(
        &'a self,
        _node: &'a str,
        _panel_id: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<RegisteredPanel>>> {
        Box::pin(async { Ok(None) })
    }

    /// Migrations for extension-owned tables. The Hub runs them regardless of the switch.
    /// Use unique names that sort after any migrations they depend on.
    fn migrations(&self) -> Migrations {
        Migrations::default()
    }

    /// Extension-owned SQLite tables with columns encrypted by `APP_KEY`.
    fn encrypted_tables(&self) -> &'static [EncryptedTable] {
        &[]
    }

    /// Re-encrypts values written with a previous key and returns the number of values rewritten.
    /// The Hub calls this inside its rotation transaction even while the extension is disabled.
    ///
    /// # Errors
    ///
    /// An unreadable value or failed write aborts the Hub's entire rotation transaction.
    fn rotate_keys<'a>(
        &'a self,
        tx: &'a mut Transaction<'_>,
    ) -> BoxFuture<'a, Result<usize, KeyRotationError>> {
        Box::pin(async move {
            let mut written = 0;
            for table in self.encrypted_tables() {
                written += table.rotate_keys(tx).await?;
            }
            Ok(written)
        })
    }

    /// Wire field names the extension owns on Project reads and updates while enabled.
    fn project_settings(&self) -> &'static [&'static str] {
        &[]
    }

    /// Returns public Project settings by their declared field names, including defaults.
    fn show_project_settings(
        &self,
        _project_id: i64,
    ) -> BoxFuture<'_, HostResult<Map<String, Value>>> {
        Box::pin(async { Ok(Map::new()) })
    }

    /// Validates and stores supplied Project settings in the caller's SQLite transaction.
    fn update_project_settings(
        &self,
        _project_id: i64,
        _changes: Map<String, Value>,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Checks or cleans up extension-owned records in the Project destroy transaction.
    /// Runs even while disabled. Returning a refusal rolls the transaction back.
    fn destroying_project(&self, _project_id: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Checks extension-owned records before a `generic` Project becomes a repository Project, in the
    /// `project:update` transaction. Runs even while disabled. Returning a refusal rolls the transaction back.
    fn converting_project(&self, _project_id: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Runs once an Instance's destroy is committed, before any step of it, and once a failed or cancelled
    /// destroy left the Instance's record. The record tells which. Runs outside the SQLite transaction, even while
    /// disabled, and to its end: a cancel request does not stop its waits.
    fn instance_removal_changed(&self, _instance_id: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Cleans up extension-owned data after an Instance's container is removed and before its record is deleted.
    /// Runs outside the SQLite transaction, even while disabled. Cleanup must be safe to repeat.
    fn teardown_instance(&self, _instance_id: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// Where the switches are stored. The Hub implements it on its database.
pub trait Switches {
    /// A failure of the store itself.
    type Error;

    /// Whether the extension with this slug is on.
    fn is_enabled(&self, slug: &str) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Turns the extension with this slug on. Turning an enabled extension on changes nothing.
    fn turn_on(&self, slug: &str) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Turns the extension with this slug off. Turning a disabled extension off changes nothing.
    fn turn_off(&self, slug: &str) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// Why turning an extension on or off was refused.
#[derive(Debug)]
#[non_exhaustive]
pub enum SwitchError<E> {
    /// No registered extension has this slug.
    Unknown {
        /// The slug asked for.
        extension: String,
    },
    /// A dependency of the extension is off (409 `extension.dependency_disabled`).
    DependencyDisabled {
        /// The extension to enable.
        extension: &'static str,
        /// The dependency that is off.
        dependency: &'static str,
    },
    /// An enabled extension depends on the one to disable (409 `extension.required`).
    Required {
        /// The extension to disable.
        extension: &'static str,
        /// The enabled extension that needs it.
        required_by: &'static str,
    },
    /// The extension's enable check or disable hook refused.
    Hook(Refusal),
    /// The switch store failed.
    Store(E),
}

/// The known extensions, in registration order. The Hub builds it once at its registration point.
#[derive(Default, Clone)]
pub struct Registry {
    extensions: Vec<Arc<dyn Extension>>,
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.extensions.iter().map(|e| e.slug()))
            .finish()
    }
}

impl Registry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an extension.
    ///
    /// # Panics
    ///
    /// Panics if the extension slug or any declared Project setting duplicates an existing declaration.
    pub fn register(&mut self, extension: impl Extension) {
        assert!(
            self.find(extension.slug()).is_none(),
            "two extensions have the slug {}",
            extension.slug()
        );
        let settings = extension.project_settings();
        for (index, &setting) in settings.iter().enumerate() {
            assert!(
                !settings[..index].contains(&setting)
                    && self.project_setting_owner(setting).is_none(),
                "Project setting {setting} is declared more than once"
            );
        }
        self.extensions.push(Arc::new(extension));
    }

    /// Every extension, in registration order.
    pub fn iter(&self) -> impl Iterator<Item = &dyn Extension> {
        self.extensions.iter().map(AsRef::as_ref)
    }

    /// The extension with this slug.
    pub fn find(&self, slug: &str) -> Option<&dyn Extension> {
        self.iter().find(|e| e.slug() == slug)
    }

    /// Collects the migrations of every registered extension.
    pub fn migrations(&self) -> Migrations {
        let mut migrations = Migrations::default();
        for extension in self.iter() {
            migrations.add(extension.migrations());
        }
        migrations
    }

    /// Finds the registered owner of a Project setting.
    pub fn project_setting_owner(&self, name: &str) -> Option<&dyn Extension> {
        self.iter().find(|e| e.project_settings().contains(&name))
    }

    fn known(&self, slug: &str) -> Result<&dyn Extension, SwitchError<std::convert::Infallible>> {
        self.find(slug).ok_or_else(|| SwitchError::Unknown {
            extension: slug.to_owned(),
        })
    }

    /// Turns an extension on: refuses while a dependency is unknown or off, runs the enable check, then turns the
    /// switch on. A refused check leaves the switch as it was.
    ///
    /// # Errors
    ///
    /// [`SwitchError::Unknown`], [`SwitchError::DependencyDisabled`], the check's [`SwitchError::Hook`], or
    /// [`SwitchError::Store`].
    pub async fn enable<S: Switches>(
        &self,
        slug: &str,
        switches: &S,
    ) -> Result<(), SwitchError<S::Error>> {
        let extension = self.known(slug).map_err(widen)?;
        for &dependency in extension.dependencies() {
            let on = match self.find(dependency) {
                Some(_) => switches
                    .is_enabled(dependency)
                    .await
                    .map_err(SwitchError::Store)?,
                None => false,
            };
            if !on {
                return Err(SwitchError::DependencyDisabled {
                    extension: extension.slug(),
                    dependency,
                });
            }
        }
        extension.enable().await.map_err(SwitchError::Hook)?;
        switches
            .turn_on(extension.slug())
            .await
            .map_err(SwitchError::Store)
    }

    /// Turns an extension off: refuses while an enabled extension depends on it, turns the switch off, then runs the
    /// disable hook. The extension's data stays.
    ///
    /// # Errors
    ///
    /// [`SwitchError::Unknown`], [`SwitchError::Required`], the hook's [`SwitchError::Hook`] or
    /// [`SwitchError::Store`]. The Hub rolls back the switch change if the hook refuses.
    pub async fn disable<S: Switches>(
        &self,
        slug: &str,
        switches: &S,
    ) -> Result<(), SwitchError<S::Error>> {
        let extension = self.known(slug).map_err(widen)?;
        for dependent in self.iter() {
            if dependent.dependencies().contains(&extension.slug())
                && switches
                    .is_enabled(dependent.slug())
                    .await
                    .map_err(SwitchError::Store)?
            {
                return Err(SwitchError::Required {
                    extension: extension.slug(),
                    required_by: dependent.slug(),
                });
            }
        }
        switches
            .turn_off(extension.slug())
            .await
            .map_err(SwitchError::Store)?;
        extension.disable().await.map_err(SwitchError::Hook)
    }
}

fn widen<E>(error: SwitchError<std::convert::Infallible>) -> SwitchError<E> {
    match error {
        SwitchError::Unknown { extension } => SwitchError::Unknown { extension },
        SwitchError::DependencyDisabled {
            extension,
            dependency,
        } => SwitchError::DependencyDisabled {
            extension,
            dependency,
        },
        SwitchError::Required {
            extension,
            required_by,
        } => SwitchError::Required {
            extension,
            required_by,
        },
        SwitchError::Hook(refusal) => SwitchError::Hook(refusal),
        SwitchError::Store(never) => match never {},
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[derive(Default)]
    struct Memory(Mutex<BTreeSet<String>>);

    impl Switches for Memory {
        type Error = std::convert::Infallible;

        fn is_enabled(&self, slug: &str) -> impl Future<Output = Result<bool, Self::Error>> {
            std::future::ready(Ok(self.0.lock().expect("not poisoned").contains(slug)))
        }

        fn turn_on(&self, slug: &str) -> impl Future<Output = Result<(), Self::Error>> {
            self.0.lock().expect("not poisoned").insert(slug.to_owned());
            std::future::ready(Ok(()))
        }

        fn turn_off(&self, slug: &str) -> impl Future<Output = Result<(), Self::Error>> {
            self.0.lock().expect("not poisoned").remove(slug);
            std::future::ready(Ok(()))
        }
    }

    impl Memory {
        fn on(&self, slug: &str) -> bool {
            self.0.lock().expect("not poisoned").contains(slug)
        }
    }

    struct Fake {
        slug: &'static str,
        dependencies: &'static [&'static str],
        check: Option<Refusal>,
        disabled: Arc<AtomicUsize>,
    }

    impl Fake {
        fn new(slug: &'static str, dependencies: &'static [&'static str]) -> Self {
            Self {
                slug,
                dependencies,
                check: None,
                disabled: Arc::default(),
            }
        }
    }

    impl Extension for Fake {
        fn slug(&self) -> &'static str {
            self.slug
        }

        fn description(&self) -> &'static str {
            "A fake."
        }

        fn dependencies(&self) -> &'static [&'static str] {
            self.dependencies
        }

        fn enable(&self) -> BoxFuture<'_, Result<(), Refusal>> {
            let check = self.check.clone();
            Box::pin(async move { check.map_or(Ok(()), Err) })
        }

        fn disable(&self) -> BoxFuture<'_, Result<(), Refusal>> {
            self.disabled.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    fn registry() -> Registry {
        let mut registry = Registry::new();
        registry.register(Fake::new("router", &[]));
        registry.register(Fake::new("tasks", &["router"]));
        registry.register(Fake::new("orphan", &["missing"]));
        registry
    }

    #[tokio::test]
    async fn enabling_refuses_while_a_dependency_is_off() {
        let (registry, switches) = (registry(), Memory::default());
        let refused = registry.enable("tasks", &switches).await;
        assert!(matches!(
            refused,
            Err(SwitchError::DependencyDisabled {
                extension: "tasks",
                dependency: "router"
            })
        ));
        assert!(!switches.on("tasks"));
        registry.enable("router", &switches).await.unwrap();
        registry.enable("tasks", &switches).await.unwrap();
        assert!(switches.on("tasks"));
    }

    #[tokio::test]
    async fn an_unknown_dependency_counts_as_off() {
        let refused = registry().enable("orphan", &Memory::default()).await;
        assert!(matches!(
            refused,
            Err(SwitchError::DependencyDisabled {
                dependency: "missing",
                ..
            })
        ));
    }

    #[tokio::test]
    async fn a_refused_enable_check_leaves_the_switch_off() {
        let mut registry = Registry::new();
        let mut checked = Fake::new("checked", &[]);
        checked.check = Some(Refusal::conflict("checked.not_ready", "set it up first"));
        registry.register(checked);
        let switches = Memory::default();
        let refused = registry.enable("checked", &switches).await;
        assert!(
            matches!(refused, Err(SwitchError::Hook(ref r)) if r.code == "checked.not_ready"),
            "{refused:?}"
        );
        assert!(!switches.on("checked"));
    }

    #[tokio::test]
    async fn disabling_refuses_while_an_enabled_extension_depends_on_it() {
        let (registry, switches) = (registry(), Memory::default());
        registry.enable("router", &switches).await.unwrap();
        registry.enable("tasks", &switches).await.unwrap();
        let refused = registry.disable("router", &switches).await;
        assert!(matches!(
            refused,
            Err(SwitchError::Required {
                extension: "router",
                required_by: "tasks"
            })
        ));
        assert!(switches.on("router"));
        registry.disable("tasks", &switches).await.unwrap();
        registry.disable("router", &switches).await.unwrap();
        assert!(!switches.on("router"));
    }

    #[tokio::test]
    async fn the_disable_hook_runs_after_the_switch_turns_off() {
        let mut registry = Registry::new();
        let fake = Fake::new("hooked", &[]);
        let disabled = Arc::clone(&fake.disabled);
        registry.register(fake);
        let switches = Memory::default();
        registry.enable("hooked", &switches).await.unwrap();
        registry.disable("hooked", &switches).await.unwrap();
        assert_eq!(disabled.load(Ordering::SeqCst), 1);
        assert!(!switches.on("hooked"));
    }

    #[tokio::test]
    async fn enable_and_disable_repeat_safely() {
        let (registry, switches) = (registry(), Memory::default());
        registry.enable("router", &switches).await.unwrap();
        registry.enable("router", &switches).await.unwrap();
        assert!(switches.on("router"));
        registry.disable("router", &switches).await.unwrap();
        registry.disable("router", &switches).await.unwrap();
        assert!(!switches.on("router"));
    }

    #[tokio::test]
    async fn an_unknown_slug_is_refused() {
        assert!(matches!(
            registry().enable("nope", &Memory::default()).await,
            Err(SwitchError::Unknown { .. })
        ));
        assert!(matches!(
            registry().disable("nope", &Memory::default()).await,
            Err(SwitchError::Unknown { .. })
        ));
    }

    #[test]
    #[should_panic(expected = "two extensions have the slug router")]
    fn two_extensions_cannot_share_a_slug() {
        let mut registry = registry();
        registry.register(Fake::new("router", &[]));
    }
}
