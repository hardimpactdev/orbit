//! Calls: the agent's fast answers over Core NATS request/reply, beside the JetStream orders.
//!
//! The Hub sends one [`Order`] whose params are a [`Call`], sealed to the node's key as every order is, as a request
//! on `<prefix>.agent.<node>.rpc` ([`crate::subject::rpc`]). The agent answers once on the request's reply subject with
//! an [`Answer`] of the call's [`Call::Reply`]. Nothing is stored: a call that gets no answer in time failed, and the
//! caller asks again. Only the Hub may publish on a node's `.rpc` subject, and a node may publish one answer to the
//! reply subject of a request it received, within a minute ([`crate::subject::rpc`]); it has no other way to reach
//! another inbox.
//!
//! Calls read node state, signal cancellation or hand a prompt to Conn. Whole host actions run through JetStream.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::StreamExt as _;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize as _;

use crate::Order;
use crate::seal::{SealError, SealKey};

/// One request and its typed reply.
pub trait Call: Serialize + DeserializeOwned + Send + 'static {
    /// The call's kind, as the request's [`Order::kind`] names it.
    const KIND: &'static str;
    type Reply: Serialize + DeserializeOwned + Send + 'static;

    /// Where `reply` says which node it is about, for the replies that do. The agent writes there who it is on the transport.
    fn about(_reply: &mut Self::Reply) -> Option<&mut String> {
        None
    }
}

/// The agent's answer to one call: its reply or its error, which starts with an error code (`process.not_found: ...`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer<T> {
    Ok(T),
    Error(String),
}

impl<T> From<Result<T, String>> for Answer<T> {
    fn from(result: Result<T, String>) -> Self {
        match result {
            Ok(reply) => Self::Ok(reply),
            Err(error) => Self::Error(error),
        }
    }
}

impl<T> Answer<T> {
    pub fn into_result(self) -> Result<T, String> {
        match self {
            Self::Ok(reply) => Ok(reply),
            Self::Error(error) => Err(error),
        }
    }
}

/// The request for `call` to `node`, sealed to `recipient` (the node's public seal key) and void after `expires_at`.
pub fn request<C: Call>(
    call: &C,
    node: &str,
    recipient: &str,
    expires_at: DateTime<Utc>,
) -> Result<Order, SealError> {
    let params = serde_json::to_value(call).map_err(|_| SealError::Refused)?;
    Order::sealed(
        format!("rpc-{}", uuid::Uuid::new_v4().simple()),
        C::KIND.to_owned(),
        node,
        &params,
        expires_at,
        recipient,
    )
}

/// One call as it travels on the message bus, which only the Hub may call a node on. It is not sealed: QUIC encrypts it on
/// the wire, and the bus keeps nothing. Its params are wiped when it is dropped, and never shown.
#[derive(Serialize, Deserialize)]
pub struct Request {
    pub kind: String,
    pub params: serde_json::Value,
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        crate::seal::zeroize_value(&mut self.params);
    }
}

impl Request {
    /// The request for `call`.
    ///
    /// # Errors
    /// The call is no JSON.
    pub fn new<C: Call>(call: &C) -> serde_json::Result<Self> {
        Ok(Self {
            kind: C::KIND.to_owned(),
            params: serde_json::to_value(call)?,
        })
    }

    /// Its bytes, wiped when they are dropped.
    ///
    /// # Errors
    /// The call is no JSON.
    pub fn encode(&self) -> serde_json::Result<zeroize::Zeroizing<Vec<u8>>> {
        serde_json::to_vec(self).map(zeroize::Zeroizing::new)
    }
}

/// Asks what became of an order the node got over the message bus earlier. It starts nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderOutcome {
    pub id: String,
    /// How long to wait for an order that still runs. Zero answers at once.
    pub wait_seconds: u64,
}

impl Call for OrderOutcome {
    const KIND: &'static str = "order.outcome";
    type Reply = OrderOutcomeReply;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderOutcomeReply {
    /// It ended, and this is its result.
    Ended(crate::ActionResult),
    /// It runs now.
    Running,
    /// It began, and the agent stopped before it ended. The order must come again to settle it.
    Interrupted,
    /// The node never began it.
    Unknown,
}

pub const CANCELLED: &str = "operation.cancelled";

/// Reads the root lockfiles in an Instance's workspace (the live release for production), or those of the commit that a development
/// checkout is at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyScan {
    pub instance_id: u64,
    pub production: bool,
    /// The branch whose commit to read, which local edits do not change. The checkout has to be on it, and the answer names the
    /// commit ([`Inventory::head`]). Without one the files of the workspace are read.
    ///
    /// [`Inventory::head`]: crate::dependencies::Inventory::head
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

impl Call for DependencyScan {
    const KIND: &'static str = "instance.dependencies.scan";
    type Reply = crate::dependencies::Inventory;
}

/// Signals cancellation for one exact order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelOrder {
    pub id: String,
    pub kind: String,
}

impl Call for CancelOrder {
    const KIND: &'static str = "operation.cancel";
    type Reply = CancelOrderReply;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelOrderReply {
    /// The order had not started. The journal fences it against delivery and redelivery.
    Fenced,
    /// The action was signaled. Its receipt will say whether it stopped.
    Signaled,
    /// The action already has a journal result. Its receipt is authoritative.
    Finished,
    /// The agent restarted during the action. Its recovery must run to settle it.
    Recovering,
}

pub fn cancelled() -> crate::ActionError {
    crate::ActionError::coded(CANCELLED, "The Operation was cancelled.")
}

/// `process.logs`: the newest `lines` journal lines of a Process's unit, or its container's log for a docker Process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessLogs {
    pub process_id: u64,
    pub name: String,
    /// The development or production Instance whose container runs the unit; none for a unit on the node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<u64>,
    /// The unit lives in the production Instance's live release.
    #[serde(default)]
    pub production: bool,
    #[serde(default)]
    pub runtime: ProcessRuntime,
    pub lines: u32,
}

/// How a Process runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcessRuntime {
    #[default]
    Systemd,
    Docker,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessLogsReply {
    /// The unit or container the lines come from.
    pub unit: String,
    /// The lines, newest first, credentials redacted.
    pub output: String,
}

impl Call for ProcessLogs {
    const KIND: &'static str = kind::PROCESS_LOGS;
    type Reply = ProcessLogsReply;
}

/// A Schedule's newest journal entries. The request is sealed because the values used to
/// redact the reply include the Instance's environment and the Schedule command.
#[derive(Serialize, Deserialize)]
pub struct ScheduleLogs {
    pub instance_id: Option<u64>,
    pub schedule_id: String,
    pub production: bool,
    pub lines: u32,
    pub redact: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleLogsReply {
    pub unit: String,
    pub output: String,
    pub truncated: bool,
}

impl Call for ScheduleLogs {
    const KIND: &'static str = kind::SCHEDULE_LOGS;
    type Reply = ScheduleLogsReply;
}

/// Reads fresh node health for the maintenance verification pass.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct NodeDoctor {}

impl Call for NodeDoctor {
    const KIND: &'static str = kind::NODE_DOCTOR;
    type Reply = crate::state::NodeState;

    fn about(reply: &mut Self::Reply) -> Option<&mut String> {
        Some(&mut reply.node)
    }
}

/// `tool.scan`: each Tool Manager's installed packages on the node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolScan {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolScanReply {
    pub managers: Vec<ManagerScan>,
}

/// One manager's scan: `complete` with every package it has, `not_observed` when its scope is absent, or `incomplete` when
/// its scope is there and could not be read or sent whole. Only a complete scan says what is not installed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManagerScan {
    pub manager: String,
    pub scan_state: ScanState,
    /// The manager's package facts as the observer reads them (`scope`, `packages` and what the manager adds).
    #[serde(flatten)]
    pub facts: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanState {
    Complete,
    NotObserved,
    Incomplete,
}

impl ManagerScan {
    /// Makes this scan `incomplete`: it then names its scope and no package.
    pub fn fail(&mut self) {
        self.scan_state = ScanState::Incomplete;
        self.facts.retain(|fact, _| fact == "scope");
    }
}

impl Call for ToolScan {
    const KIND: &'static str = kind::TOOL_SCAN;
    type Reply = ToolScanReply;
}

/// The SQL engine of a database read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SqlDriver {
    Pgsql,
    Mysql,
}

/// The owner login of one database on a managed server: its private address, port, database and login. Secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseLogin {
    pub driver: SqlDriver,
    /// The server's private IPv4 address.
    pub address: String,
    pub port: u16,
    pub database: String,
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for DatabaseLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatabaseLogin")
            .field("driver", &self.driver)
            .field("address", &self.address)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

impl Drop for DatabaseLogin {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

/// `database.tables`: the database's table names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseTables {
    pub login: DatabaseLogin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableNames {
    pub tables: Vec<String>,
}

impl Call for DatabaseTables {
    const KIND: &'static str = kind::DATABASE_TABLES;
    type Reply = TableNames;
}

/// `database.schema`: every table with its columns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseSchema {
    pub login: DatabaseLogin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaTables {
    pub tables: Vec<SchemaTable>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaTable {
    pub name: String,
    pub columns: Vec<Column>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub primary: bool,
}

impl Call for DatabaseSchema {
    const KIND: &'static str = kind::DATABASE_SCHEMA;
    type Reply = SchemaTables;
}

/// `database.query`: one read-only statement, rolled back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseQuery {
    pub login: DatabaseLogin,
    pub sql: String,
}

/// A read's rows: each a column name → text value (or null) object, within the read limits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryRows {
    pub columns: Vec<String>,
    pub row_count: usize,
    pub rows: Vec<serde_json::Map<String, serde_json::Value>>,
    pub truncated: bool,
}

impl Call for DatabaseQuery {
    const KIND: &'static str = kind::DATABASE_QUERY;
    type Reply = QueryRows;
}

/// `nats.inspect`: a read-only look at the `nats` role's broker on the node, for the Hub's installed-broker probe.
/// The agent reads the unit, its main process, its effective config and the store, and changes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerInspect {
    /// The ports the broker should listen on; another process holding one is reported in
    /// [`BrokerInspection::foreign`].
    pub ports: Vec<u16>,
}

impl Call for BrokerInspect {
    const KIND: &'static str = kind::BROKER_INSPECT;
    type Reply = BrokerInspection;
}

/// What `nats.inspect` reads. Public facts only: SHA-256 digests stand for files, the PEM and any secret-bearing
/// argument never leave the node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerInspection {
    /// The systemd unit read, `nats-server.service`.
    pub unit: String,
    /// The program the unit file's `ExecStart=` runs, `None` without a unit file.
    pub exec_start: Option<String>,
    /// [`Self::exec_start`] with every symlink resolved on the node (a legacy unit runs
    /// `/opt/orbit-runtime/current/bin/nats-server`, and `current` names a release), `None` when it does not resolve.
    #[serde(default)]
    pub exec_start_resolved: Option<String>,
    /// The unit's live main process.
    pub main_pid: Option<u32>,
    /// The main process's executable path and SHA-256.
    pub executable: Option<String>,
    pub executable_sha256: Option<String>,
    /// The main process's arguments; values of secret-bearing flags read `[REDACTED]`.
    pub args: Vec<String>,
    /// The config file the main process reads (`-c`/`--config`).
    pub config_path: Option<String>,
    /// SHA-256 of the effective config at the role's path, includes expanded.
    pub config_sha256: Option<String>,
    pub server_name: Option<String>,
    pub jetstream: bool,
    /// The JetStream store the config names.
    pub store_dir: Option<String>,
    /// The owner of the role's store folder (`nats`, or `uid N`), `None` when it is missing.
    pub store_owner: Option<String>,
    /// The auth callout issuer the config names.
    pub issuer: Option<String>,
    /// The nkey users (public keys) the config names.
    pub users: Vec<String>,
    /// The WebSocket TLS certificate file the config names, and the SHA-256 of its first certificate (never the key).
    pub websocket_cert_file: Option<String>,
    pub websocket_certificate_sha256: Option<String>,
    /// The main process's TCP listeners.
    pub listeners: Vec<std::net::SocketAddr>,
    /// Listeners on [`BrokerInspect::ports`] held by another process.
    pub foreign: Vec<std::net::SocketAddr>,
}

/// `firewall.list`: reads the node's saved rules and its live nftables table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirewallList {}

impl Call for FirewallList {
    const KIND: &'static str = kind::FIREWALL_LIST;
    type Reply = crate::firewall::Report;
}

/// `firewall.audit`: reads who reaches what on the node, changing nothing ([`crate::firewall::audit`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirewallAudit {}

impl Call for FirewallAudit {
    const KIND: &'static str = kind::FIREWALL_AUDIT;
    type Reply = crate::firewall::audit::Audit;
}

/// `firewall.ufw.preflight`: reads the rules in `ufw` that are not Orbit's, changing nothing
/// ([`crate::firewall::ufw`]). It answers all of them or an error, never a part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirewallUfwPreflight {}

impl Call for FirewallUfwPreflight {
    const KIND: &'static str = kind::FIREWALL_UFW_PREFLIGHT;
    type Reply = crate::firewall::ufw::Preflight;
}

/// Checks whether the local Reverb accepts a signed read with the current app credentials.
#[derive(Serialize, Deserialize)]
pub struct WebsocketHealth(pub crate::websocket_apps::App);

impl Call for WebsocketHealth {
    const KIND: &'static str = kind::WEBSOCKET_HEALTH;
    type Reply = bool;
}

/// Only the public AI Router catalog projection crosses the relay boundary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCatalog {
    schema_version: u8,
    pub revision: u64,
    families: Vec<CatalogFamily>,
    models: Vec<CatalogModel>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogFamily {
    provider: String,
    family: String,
    label: String,
    // A missing pin must never turn into an explicit instruction to clear one.
    #[serde(deserialize_with = "Option::deserialize")]
    latest: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    effective: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pin: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogModel {
    provider: String,
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    family: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    // Absent when the AI Router does not know them. Never guessed by a relay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort_levels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_window: Option<u64>,
    legacy: bool,
}

/// A missing Instance selects the node's own Conn Server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCatalogDeliver {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<u64>,
    pub environment_id: String,
    pub catalog: ModelCatalog,
}

/// Conn acknowledges the same revision on both first delivery and replay.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCatalogReply {
    pub revision: u64,
    pub applied: bool,
}

impl Call for ModelCatalogDeliver {
    const KIND: &'static str = kind::MODEL_CATALOG_DELIVER;
    type Reply = ModelCatalogReply;
}

/// Identifies a capture for the owning Conn Server without forwarding its contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnnotationDeliver {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<u64>,
    pub environment_id: String,
    pub thread_id: String,
    pub annotation_id: i64,
    pub revision: i64,
}

/// Both a new post and an idempotent replay acknowledge the delivery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnnotationDeliverReply {
    pub posted: bool,
}

impl Call for AnnotationDeliver {
    const KIND: &'static str = kind::ANNOTATION_DELIVER;
    type Reply = AnnotationDeliverReply;
}

/// Create the idle General thread that will own a task. Retries keep the same request ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskOwnerThread {
    /// None selects the node's own Conn Server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<u64>,
    pub environment_id: String,
    pub request_id: uuid::Uuid,
    pub title: String,
    pub model: TaskTurnModel,
}

/// What became of a [`TaskOwnerThread`]. The message is the Agent's own text, never the Conn Server's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum TaskOwnerThreadReply {
    /// A replay returns the original thread with `created` false.
    Created {
        thread_id: String,
        created: bool,
    },
    Permanent {
        code: String,
        message: String,
    },
    Retryable {
        code: String,
        message: String,
    },
}

impl Call for TaskOwnerThread {
    const KIND: &'static str = kind::TASK_OWNER_THREAD;
    type Reply = TaskOwnerThreadReply;
}

/// One task event for the Conn Server its owner thread is on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDeliver {
    /// The Instance whose Conn Server serves the environment. None for the node's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<u64>,
    pub event: crate::conn::TaskDelivery,
}

/// What became of a [`TaskDeliver`]. The message is the Agent's own text, never the Conn Server's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum TaskDeliverReply {
    /// Conn Server took the event. `posted`: it woke the thread now. `synced` false: a newer event superseded it.
    /// `attached`: the event's [`crate::conn::DeliveredTask::active_agent`] is a subagent of the thread, so Conn Server
    /// wakes the thread when that turn ends. An agent or Conn Server from before it never says so.
    Delivered {
        posted: bool,
        synced: bool,
        #[serde(default)]
        attached: bool,
    },
    /// The same event fails again however often it is sent.
    Permanent { code: String, message: String },
    /// Conn Server could not be reached or failed: send the same event again.
    Retryable { code: String, message: String },
}

impl Call for TaskDeliver {
    const KIND: &'static str = kind::TASK_DELIVER;
    type Reply = TaskDeliverReply;
}

/// [`TaskDeliverReply::Permanent`], as the Hub itself answers: it knows no Conn environment of the owner's.
pub const ENVIRONMENT_MISSING: &str = "conn.environment_missing";
/// [`TaskDeliverReply::Permanent`]: the owner thread is missing or deleted.
pub const THREAD_MISSING: &str = "conn.thread_missing";
/// [`TaskDeliverReply::Permanent`]: the owner thread is archived and takes no wake.
pub const THREAD_ARCHIVED: &str = "conn.thread_archived";

/// Positive acknowledgement before a review prompt crosses the Agent boundary.
#[derive(Serialize, Deserialize)]
pub struct TaskReviewReady {}
impl Call for TaskReviewReady {
    const KIND: &'static str = kind::TASK_REVIEW_READY;
    type Reply = bool;
}

pub const REVIEW_UNAVAILABLE: &str = "tasks.review_unavailable";
pub const REVIEW_THREAD: &str = "mcp:review:";

/// A prompt accepted by Conn on a task Instance. The caller owns the role-to-thread binding.
#[derive(Clone, Serialize, Deserialize)]
pub struct TaskTurn {
    pub instance_id: u64,
    /// Identifies the submit within the Conn session.
    pub request_id: uuid::Uuid,
    pub target: TaskTurnTarget,
    pub prompt: String,
    /// The files the Agent makes current under the agent user's `~/.orbit` before it sends the prompt. An older Agent
    /// ignores them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agent_home_files: Vec<crate::instance::AgentHomeFile>,
}

/// [`TaskTurn`] error code: the Agent could not make [`TaskTurn::agent_home_files`] current, so it sent no prompt.
pub const TASK_RECEIPT_FILES_FAILED: &str = "tasks.receipt_files_failed";

/// [`TaskTurn`] error code: the task Instance's Conn Server refused the task's model, as it
/// launched the thread or accepted the first prompt. The text after `code: ` is the Conn Server's
/// own safe refusal text, unchanged (`docs/api/task/start.mdx`).
pub const TASK_MODEL_REFUSED: &str = "tasks.model_refused";
/// [`TaskTurn`] error code: the task Instance's Conn Server refused the task's reasoning effort.
/// Carries the Conn Server's safe text as [`TASK_MODEL_REFUSED`] does.
pub const TASK_EFFORT_REFUSED: &str = "tasks.effort_refused";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TaskTurnTarget {
    /// An older Agent must fail decoding before it can call a writable endpoint.
    Review {
        target: Box<Self>,
        commit: crate::instance_check::Commit,
        base: Option<crate::instance_check::Commit>,
        round: Option<crate::instance_check::Commit>,
        /// The commit the last completed review read. The repair scope starts there.
        repair: Option<crate::instance_check::Commit>,
        /// The branch the task merges into. The Conn Server leaves the changes that came only from it out of the
        /// repair scope. An older Agent ignores it and shows them too.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_branch: Option<String>,
        /// The files of the accepted delivery that the reviewer may read. An older Agent ignores it and offers none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evidence: Option<DeliveryEvidence>,
        supersedes: Option<String>,
    },
    Existing {
        thread_id: String,
    },
    New {
        title: String,
        model: TaskTurnModel,
    },
    /// Re-selects the model of an existing thread, then sends the prompt.
    Configure {
        thread_id: String,
        model: TaskTurnModel,
    },
}

/// Which files a review may read beside the commit: those the receipt of `delivery` declares, if they still have `digest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryEvidence {
    /// The handoff ID of the accepted delivery, never the reviewer's own.
    pub delivery: uuid::Uuid,
    /// SHA-256 over one `<sha256> <bytes> <path>` line per declared file, in the receipt's order.
    pub digest: String,
}

/// Conn Server maps the neutral `effort` to the option advertised by this instance and model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskTurnModel {
    pub instance_id: String,
    pub model: String,
    /// `None` leaves the Conn Server's model default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskTurnReply {
    pub thread_id: String,
    pub run_id: String,
}

impl Call for TaskTurn {
    const KIND: &'static str = kind::TASK_TURN;
    type Reply = TaskTurnReply;
}

/// Reads the usage and line diff of an Orbit-managed thread on its task Instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskMetrics {
    pub instance_id: u64,
    pub thread_id: String,
    /// The run whose own state the activity also answers. An older agent ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// The full commit ID the line diff compares the thread's checkout with, as it is now. Without
    /// it, and from an older agent or Conn Server, the line diff covers the completed turns only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
}

/// Each route can fail independently, for example when a checkpoint is unavailable.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskMetricsReply {
    pub usage: Result<crate::conn::Usage, String>,
    pub line_diff: Result<crate::conn::LineDiff, String>,
    /// Live thread activity. `None` from an older agent, or when Conn did not answer it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<crate::conn::ThreadActivity>,
}

impl Call for TaskMetrics {
    const KIND: &'static str = kind::TASK_METRICS;
    type Reply = TaskMetricsReply;
}

/// Reads Conn Server's unsaved-work snapshot of a task Instance (`GET /api/orbit/work`) with a
/// read-only session. It never wakes the Instance. The reply keeps every checkout row as Conn Server
/// sent it: a `not_a_repository` row or an empty list is not reported as clean work. It holds at
/// most [`crate::conn::MAX_WORK_BYTES`] of Conn Server's JSON, so it fits one NATS message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskWork {
    pub instance_id: u64,
}

impl Call for TaskWork {
    const KIND: &'static str = kind::TASK_WORK;
    type Reply = crate::conn::Work;
}

/// The largest [`TaskHistory::limit`]: Conn Server's `TASK_HISTORY_MAX_LIMIT`.
pub const TASK_HISTORY_MAX_LIMIT: u32 = 500;
/// The page size a [`TaskHistory`] call asks Conn for when it names no limit.
pub const TASK_HISTORY_DEFAULT_LIMIT: u32 = 50;
/// The largest JSON-encoded answer to a [`TaskHistory`] call, in bytes, escaping included: half
/// of one NATS message (1 MiB). The node asks Conn for fewer entries until a page fits.
pub const TASK_HISTORY_MAX_REPLY_BYTES: usize = 512 * 1024;

/// Reads one bounded page of a task thread's history from its task Instance's Conn Server: the
/// redacted export of its own conversation (`/export`) and the threads it delegated to
/// (`/children`), each with its own cursor. The caller pages each part by calling again with
/// the reply's next cursor until its `has_more` is `false`; children are read the same way, one
/// thread at a time. The node reads with its observer session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskHistory {
    pub instance_id: u64,
    pub thread_id: String,
    /// Read a page of the export. Without it, the reply's export fields are empty.
    #[serde(default = "included")]
    pub include_export: bool,
    /// The export cursor of the previous reply; `None` for the first page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_cursor: Option<String>,
    /// Read a page of the children. Without it, the reply's children fields are empty.
    #[serde(default = "included")]
    pub include_children: bool,
    /// The children cursor of the previous reply; `None` for the first page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub children_cursor: Option<String>,
    /// Entries, and children, a page holds at most; see [`Self::page_limit`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

fn included() -> bool {
    true
}

impl TaskHistory {
    /// The limit asked of Conn: [`Self::limit`] clamped to `1..=`[`TASK_HISTORY_MAX_LIMIT`],
    /// [`TASK_HISTORY_DEFAULT_LIMIT`] when absent. The node may ask for fewer to fit the reply.
    #[must_use]
    pub fn page_limit(&self) -> u32 {
        self.limit
            .unwrap_or(TASK_HISTORY_DEFAULT_LIMIT)
            .clamp(1, TASK_HISTORY_MAX_LIMIT)
    }
}

/// Whether a [`TaskHistoryReply`] holds every entry of the span it covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskHistoryStatus {
    Complete,
    /// Entries were left out; [`TaskHistoryReply::reason`] says why. The cursors still move
    /// past them.
    Incomplete,
}

/// One page of a task thread's history. Its parts mirror Conn Server's answers field by field
/// (`crate::conn::HistoryExportPage`, `crate::conn::HistoryChildrenPage`); nothing of Conn's own
/// JSON is passed on. JSON-encoded, the answer is at most [`TASK_HISTORY_MAX_REPLY_BYTES`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskHistoryReply {
    /// [`crate::conn::TASK_HISTORY_VERSION`].
    pub version: u32,
    pub thread_id: String,
    /// The thread that delegated this one, from the export. `None` also when the export was
    /// not read.
    pub delegated_from: Option<crate::conn::DelegatedFrom>,
    pub status: TaskHistoryStatus,
    /// A safe, fixed text when [`Self::status`] is [`TaskHistoryStatus::Incomplete`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub items: Vec<crate::conn::HistoryItem>,
    /// Turn items Conn left out of this page by its allowlist: tool calls, reasoning and the like.
    pub omitted_items: u64,
    /// The IDs of exported entries the node left out because one alone exceeds the reply budget.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub oversized_items: Vec<String>,
    /// The `export_cursor` of the next call while [`Self::export_has_more`] holds. When the
    /// export's next entry fits only an answer without children, the node sends no entries and
    /// returns the cursor it was given, `None` for the first page: the caller asks again with it,
    /// without children.
    pub export_next_cursor: Option<String>,
    pub export_has_more: bool,
    pub children: Vec<crate::conn::HistoryChild>,
    pub children_next_cursor: Option<String>,
    pub children_has_more: bool,
}

impl Call for TaskHistory {
    const KIND: &'static str = kind::TASK_HISTORY;
    type Reply = TaskHistoryReply;
}

/// Reads the receipt the agent wrote under one handoff ID in a task Instance's checkout, the file
/// `<git-common-dir>/orbit/receipts/<handoff>.json`. The ID is a UUID, so it names one file in that folder and never
/// a path. The reply holds one receipt of at most [`crate::conn::MAX_RECEIPT_BYTES`]: JSON-encoded, with every byte
/// escaped, it stays under 1 MiB, one NATS message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskReceipt {
    pub instance_id: u64,
    pub handoff: uuid::Uuid,
}

impl Call for TaskReceipt {
    const KIND: &'static str = kind::TASK_RECEIPT;
    type Reply = crate::conn::ReceiptFile;
}

/// Reads the state of a node-owned Docker Process from Docker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DockerProcessState {
    pub id: u64,
    pub name: String,
}

impl Call for DockerProcessState {
    const KIND: &'static str = kind::DOCKER_PROCESS_STATE;
    type Reply = Option<String>;
}

/// Asks whether Docker answers on the node, as the exporter order's receipt says it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct DockerAvailable;

impl Call for DockerAvailable {
    const KIND: &'static str = kind::DOCKER_AVAILABLE;
    type Reply = bool;
}

/// Reads the configured Caddy listener and its awake web targets.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct CaddyMetricsDiscovery;

impl Call for CaddyMetricsDiscovery {
    const KIND: &'static str = kind::CADDY_METRICS_DISCOVERY;
    type Reply = Option<crate::metrics::CaddyMetricsTargets>;
}

/// Reads what one resource counted from the Prometheus on this node. It changes nothing, so it can be asked again. The node
/// answers with gaps when Prometheus does not answer in time or has too much to say.
impl Call for crate::dashboard::Query {
    const KIND: &'static str = kind::METRICS_DASHBOARD;
    type Reply = crate::dashboard::Reply;
}

/// Reads the requests to some Routes, as [`crate::dashboard::Query`] reads what a resource counted.
impl Call for crate::dashboard::routes::Query {
    const KIND: &'static str = kind::METRICS_ROUTES;
    type Reply = crate::dashboard::routes::Reply;
}

/// Reads what ran, as [`crate::dashboard::Query`] reads what a resource counted.
impl Call for crate::dashboard::runs::Query {
    const KIND: &'static str = kind::METRICS_RUNS;
    type Reply = crate::dashboard::runs::Reply;
}

/// Reads how the database servers were used, as [`crate::dashboard::Query`] reads what a resource counted.
impl Call for crate::dashboard::databases::Query {
    const KIND: &'static str = kind::METRICS_DATABASES;
    type Reply = crate::dashboard::databases::Reply;
}

/// Reads Processes over time, as [`crate::dashboard::Query`] reads what a resource counted.
impl Call for crate::dashboard::processes::Query {
    const KIND: &'static str = kind::METRICS_PROCESSES;
    type Reply = crate::dashboard::processes::Reply;
}

/// Changes the copy of the task facts on the node that runs Metrics, or asks how far it has come. A page that the node has is
/// taken again without effect.
impl Call for crate::task_insights::FactsCall {
    const KIND: &'static str = kind::METRICS_TASK_FACTS;
    type Reply = crate::task_insights::Cursor;
}

/// Computes the Tasks report from that copy. It changes nothing.
impl Call for crate::task_insights::Query {
    const KIND: &'static str = kind::METRICS_TASK_REPORT;
    type Reply = crate::task_insights::Reply;
}

/// Computes the rolling summary that Metrics scrapes from that copy. It changes nothing.
impl Call for crate::task_insights::RollingQuery {
    const KIND: &'static str = kind::METRICS_TASK_ROLLING;
    type Reply = crate::task_insights::RollingReply;
}

/// Matches locked packages in the public advisories on the node that runs Metrics. It changes nothing.
impl Call for crate::advisories::Query {
    const KIND: &'static str = kind::METRICS_ADVISORIES;
    type Reply = crate::advisories::Reply;
}

/// Rules on versions of packages in every public catalog of that node. It changes nothing.
impl Call for crate::advisories::Assess {
    const KIND: &'static str = kind::METRICS_ADVISORIES_ASSESS;
    type Reply = crate::advisories::Assessment;
}

/// Starts the check of those advisories that is due, if any, and answers how they are.
impl Call for crate::advisories::Refresh {
    const KIND: &'static str = kind::METRICS_ADVISORIES_REFRESH;
    type Reply = Vec<crate::advisories::Feed>;
}

/// The private HTTP listener in a FrankenPHP guest.
pub const FRANKENPHP_METRICS_PORT: u16 = 19180;

/// The call kinds.
pub mod kind {
    pub const MODEL_CATALOG_DELIVER: &str = "model_catalog.deliver";
    pub const ANNOTATION_DELIVER: &str = "annotation.deliver";
    pub const TASK_OWNER_THREAD: &str = "task.owner_thread";
    pub const TASK_DELIVER: &str = "task.deliver";
    pub const TASK_REVIEW_READY: &str = "task.review.ready";
    pub const TASK_TURN: &str = "task:turn";
    pub const TASK_METRICS: &str = "task.metrics";
    pub const TASK_RECEIPT: &str = "task.receipt";
    pub const TASK_WORK: &str = "task.work";
    pub const TASK_HISTORY: &str = "task.history";
    pub const DOCKER_PROCESS_STATE: &str = "process.docker_state";
    pub const DOCKER_AVAILABLE: &str = "docker.available";
    pub const CADDY_METRICS_DISCOVERY: &str = "metrics.caddy_discovery";
    pub const METRICS_DASHBOARD: &str = "metrics.dashboard";
    pub const METRICS_ROUTES: &str = "metrics.routes";
    pub const METRICS_RUNS: &str = "metrics.runs";
    pub const METRICS_DATABASES: &str = "metrics.databases";
    pub const METRICS_PROCESSES: &str = "metrics.processes";
    pub const METRICS_TASK_FACTS: &str = "metrics.task_facts";
    pub const METRICS_TASK_REPORT: &str = "metrics.task_report";
    pub const METRICS_TASK_ROLLING: &str = "metrics.task_rolling";
    pub const METRICS_ADVISORIES: &str = "metrics.advisories";
    pub const METRICS_ADVISORIES_ASSESS: &str = "metrics.advisories_assess";
    pub const METRICS_ADVISORIES_REFRESH: &str = "metrics.advisories_refresh";
    pub const WEBSOCKET_HEALTH: &str = "websocket.health";
    pub const FIREWALL_LIST: &str = "firewall.list";
    pub const FIREWALL_AUDIT: &str = "firewall.audit";
    pub const FIREWALL_UFW_PREFLIGHT: &str = "firewall.ufw.preflight";
    pub const PROCESS_LOGS: &str = "process.logs";
    pub const SCHEDULE_LOGS: &str = "schedule.logs";
    pub const NODE_DOCTOR: &str = "node.doctor";
    pub const TOOL_SCAN: &str = "tool.scan";
    pub const DATABASE_TABLES: &str = "database.tables";
    pub const DATABASE_SCHEMA: &str = "database.schema";
    pub const DATABASE_QUERY: &str = "database.query";
    pub const BROKER_INSPECT: &str = "nats.inspect";

    /// Every call kind.
    pub const ALL: &[&str] = &[
        MODEL_CATALOG_DELIVER,
        ANNOTATION_DELIVER,
        TASK_OWNER_THREAD,
        TASK_DELIVER,
        TASK_REVIEW_READY,
        TASK_TURN,
        TASK_METRICS,
        TASK_RECEIPT,
        TASK_WORK,
        TASK_HISTORY,
        DOCKER_PROCESS_STATE,
        DOCKER_AVAILABLE,
        CADDY_METRICS_DISCOVERY,
        METRICS_DASHBOARD,
        METRICS_ROUTES,
        METRICS_RUNS,
        METRICS_DATABASES,
        METRICS_PROCESSES,
        METRICS_TASK_FACTS,
        METRICS_TASK_REPORT,
        METRICS_TASK_ROLLING,
        METRICS_ADVISORIES,
        METRICS_ADVISORIES_ASSESS,
        METRICS_ADVISORIES_REFRESH,
        WEBSOCKET_HEALTH,
        FIREWALL_LIST,
        FIREWALL_AUDIT,
        FIREWALL_UFW_PREFLIGHT,
        PROCESS_LOGS,
        SCHEDULE_LOGS,
        NODE_DOCTOR,
        TOOL_SCAN,
        DATABASE_TABLES,
        DATABASE_SCHEMA,
        DATABASE_QUERY,
        BROKER_INSPECT,
    ];
}

/// What the agent does for each call. Synchronous methods run on a blocking thread.
pub trait Handler: Send + Sync + 'static {
    fn model_catalog_deliver(
        &self,
        _: ModelCatalogDeliver,
    ) -> impl Future<Output = Result<ModelCatalogReply, String>> + Send {
        std::future::ready(Err(
            "rpc.unsupported: no model_catalog.deliver handler".into()
        ))
    }

    fn annotation_deliver(
        &self,
        _: AnnotationDeliver,
    ) -> impl Future<Output = Result<AnnotationDeliverReply, String>> + Send {
        std::future::ready(Err("rpc.unsupported: no annotation.deliver handler".into()))
    }

    fn task_owner_thread(
        &self,
        _: TaskOwnerThread,
    ) -> impl Future<Output = Result<TaskOwnerThreadReply, String>> + Send {
        std::future::ready(Err("rpc.unsupported: no task.owner_thread handler".into()))
    }

    fn task_deliver(
        &self,
        _: TaskDeliver,
    ) -> impl Future<Output = Result<TaskDeliverReply, String>> + Send {
        std::future::ready(Err("rpc.unsupported: no task.deliver handler".into()))
    }

    fn task_turn(&self, _: TaskTurn) -> impl Future<Output = Result<TaskTurnReply, String>> + Send {
        std::future::ready(Err("rpc.unknown: no task:turn handler".into()))
    }

    fn task_metrics(
        &self,
        _: TaskMetrics,
    ) -> impl Future<Output = Result<TaskMetricsReply, String>> + Send {
        std::future::ready(Err("rpc.unknown: no task.metrics handler".into()))
    }

    fn task_receipt(
        &self,
        _: TaskReceipt,
    ) -> impl Future<Output = Result<crate::conn::ReceiptFile, String>> + Send {
        std::future::ready(Err("rpc.unknown: no task.receipt handler".into()))
    }

    fn task_work(
        &self,
        _: TaskWork,
    ) -> impl Future<Output = Result<crate::conn::Work, String>> + Send {
        std::future::ready(Err("rpc.unknown: no task.work handler".into()))
    }

    fn task_history(
        &self,
        _: TaskHistory,
    ) -> impl Future<Output = Result<TaskHistoryReply, String>> + Send {
        std::future::ready(Err("rpc.unknown: no task.history handler".into()))
    }

    /// What became of the order `id` until now. It looks once: whoever answers the call waits ([`OrderOutcome::wait_seconds`]).
    fn order_outcome(&self, _id: &str) -> Result<OrderOutcomeReply, String> {
        Err("rpc.unknown: no order.outcome handler".into())
    }

    fn docker_process_state(&self, _: DockerProcessState) -> Result<Option<String>, String> {
        Err("rpc.unknown: no process.docker_state handler".into())
    }

    fn docker_available(&self, _: DockerAvailable) -> Result<bool, String> {
        Err("rpc.unknown: no docker.available handler".into())
    }

    fn caddy_metrics_discovery(
        &self,
        _: CaddyMetricsDiscovery,
    ) -> impl Future<Output = Result<Option<crate::metrics::CaddyMetricsTargets>, String>> + Send
    {
        std::future::ready(Err("rpc.unknown: no metrics.caddy_discovery handler".into()))
    }

    fn metrics_dashboard(
        &self,
        _: crate::dashboard::Query,
    ) -> impl Future<Output = Result<crate::dashboard::Reply, String>> + Send {
        std::future::ready(Err("rpc.unknown: no metrics.dashboard handler".into()))
    }

    fn metrics_routes(
        &self,
        _: crate::dashboard::routes::Query,
    ) -> impl Future<Output = Result<crate::dashboard::routes::Reply, String>> + Send {
        std::future::ready(Err("rpc.unknown: no metrics.routes handler".into()))
    }

    fn metrics_runs(
        &self,
        _: crate::dashboard::runs::Query,
    ) -> impl Future<Output = Result<crate::dashboard::runs::Reply, String>> + Send {
        std::future::ready(Err("rpc.unknown: no metrics.runs handler".into()))
    }

    fn metrics_databases(
        &self,
        _: crate::dashboard::databases::Query,
    ) -> impl Future<Output = Result<crate::dashboard::databases::Reply, String>> + Send {
        std::future::ready(Err("rpc.unknown: no metrics.databases handler".into()))
    }

    fn metrics_processes(
        &self,
        _: crate::dashboard::processes::Query,
    ) -> impl Future<Output = Result<crate::dashboard::processes::Reply, String>> + Send {
        std::future::ready(Err("rpc.unknown: no metrics.processes handler".into()))
    }

    fn metrics_task_facts(
        &self,
        _: crate::task_insights::FactsCall,
    ) -> Result<crate::task_insights::Cursor, String> {
        Err("rpc.unknown: no metrics.task_facts handler".into())
    }

    fn metrics_task_report(
        &self,
        _: crate::task_insights::Query,
    ) -> Result<crate::task_insights::Reply, String> {
        Err("rpc.unknown: no metrics.task_report handler".into())
    }

    fn metrics_task_rolling(
        &self,
        _: crate::task_insights::RollingQuery,
    ) -> Result<crate::task_insights::RollingReply, String> {
        Err("rpc.unknown: no metrics.task_rolling handler".into())
    }

    fn metrics_advisories(
        &self,
        _: crate::advisories::Query,
    ) -> Result<crate::advisories::Reply, String> {
        Err("rpc.unknown: no metrics.advisories handler".into())
    }

    fn metrics_advisories_assess(
        &self,
        _: crate::advisories::Assess,
    ) -> Result<crate::advisories::Assessment, String> {
        Err("rpc.unknown: no metrics.advisories_assess handler".into())
    }

    fn metrics_advisories_refresh(
        &self,
        _: crate::advisories::Refresh,
    ) -> impl Future<Output = Result<Vec<crate::advisories::Feed>, String>> + Send {
        std::future::ready(Err(
            "rpc.unknown: no metrics.advisories_refresh handler".into()
        ))
    }

    fn cancel_order(&self, _: CancelOrder) -> Result<CancelOrderReply, String> {
        Err("rpc.unknown: no operation.cancel handler".into())
    }

    fn websocket_health(&self, _: WebsocketHealth) -> Result<bool, String> {
        Ok(false)
    }

    fn firewall_list(&self, _: FirewallList) -> Result<crate::firewall::Report, String> {
        Err("rpc.unknown: no firewall.list handler".into())
    }

    fn firewall_audit(&self, _: FirewallAudit) -> Result<crate::firewall::audit::Audit, String> {
        Err("rpc.unknown: no firewall.audit handler".into())
    }

    fn firewall_ufw_preflight(
        &self,
        _: FirewallUfwPreflight,
    ) -> Result<crate::firewall::ufw::Preflight, String> {
        Err("rpc.unknown: no firewall.ufw.preflight handler".into())
    }

    fn process_logs(&self, call: ProcessLogs) -> Result<ProcessLogsReply, String>;
    fn schedule_logs(&self, call: ScheduleLogs) -> Result<ScheduleLogsReply, String>;
    fn dependency_scan(&self, _: DependencyScan) -> Result<crate::dependencies::Inventory, String> {
        Err("rpc.unknown: no instance.dependencies.scan handler".into())
    }

    fn node_doctor(&self, _: NodeDoctor) -> Result<crate::state::NodeState, String> {
        Err("rpc.unknown: no node.doctor handler".into())
    }

    fn tool_scan(&self, call: ToolScan) -> Result<ToolScanReply, String>;
    fn broker_inspect(&self, _: BrokerInspect) -> Result<BrokerInspection, String> {
        Err("rpc.unknown: no nats.inspect handler".into())
    }
    fn database_tables(&self, call: DatabaseTables) -> Result<TableNames, String>;
    fn database_schema(&self, call: DatabaseSchema) -> Result<SchemaTables, String>;
    fn database_query(&self, call: DatabaseQuery) -> Result<QueryRows, String>;
}

/// Calls one node answers at once; a further call waits for a free one.
pub const SLOTS: usize = 16;

/// Answers the calls on `<prefix>.agent.<node>.rpc` until the subscription ends, each on its own task, at most
/// [`SLOTS`] at once. A request without a reply subject is dropped: nothing would read its answer.
pub async fn serve<H: Handler>(
    client: async_nats::Client,
    prefix: &str,
    node: &str,
    key: Arc<SealKey>,
    handler: Arc<H>,
) -> Result<(), async_nats::SubscribeError> {
    let mut requests = client.subscribe(crate::subject::rpc(prefix, node)).await?;
    let slots = Arc::new(tokio::sync::Semaphore::new(SLOTS));
    while let Some(message) = requests.next().await {
        let Some(reply) = message.reply else { continue };
        let Ok(permit) = Arc::clone(&slots).acquire_owned().await else {
            break;
        };
        let (client, node, key, handler) = (
            client.clone(),
            node.to_owned(),
            Arc::clone(&key),
            Arc::clone(&handler),
        );
        tokio::spawn(async move {
            let answer = answer(&node, &key, handler, &message.payload).await;
            if let Err(err) = client.publish(reply, answer.into()).await {
                tracing::debug!(%err, "call answer not sent");
            }
            drop(permit);
        });
    }
    Ok(())
}

/// The encoded answer to one request.
async fn answer<H: Handler>(node: &str, key: &SealKey, handler: Arc<H>, payload: &[u8]) -> Vec<u8> {
    let order: Order = match serde_json::from_slice(payload) {
        Ok(order) => order,
        Err(_) => return refused("rpc.request_invalid: the request is not a call"),
    };
    if Utc::now() > order.expires_at {
        return refused("rpc.expired: the call expired before the node read it");
    }
    match order.open(node, key) {
        Ok(params) => decide(&order.kind, params, handler).await,
        Err(err) => refused(&format!(
            "{err}: the call's params do not open with this node's seal key"
        )),
    }
}

/// The encoded answer to one [`Request`], which is `payload`: the same as to the call on NATS.
pub async fn answer_request<H: Handler>(handler: Arc<H>, payload: &[u8]) -> Vec<u8> {
    match serde_json::from_slice::<Request>(payload) {
        Ok(mut request) => {
            let params = std::mem::take(&mut request.params);
            decide(&request.kind, params, handler).await
        }
        // The parser's own words may quote a parameter.
        Err(_) => refused("rpc.request_invalid: the request is not a call"),
    }
}

/// Whether `payload` asks what became of an order ([`OrderOutcome`]). Such a call runs nothing and may wait for long.
#[must_use]
pub fn asks_outcome(payload: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Asked {
        kind: String,
    }
    serde_json::from_slice::<Asked>(payload).is_ok_and(|asked| asked.kind == OrderOutcome::KIND)
}

/// How often a call looks whether the order it asks about ended.
const OUTCOME_POLL: Duration = Duration::from_millis(250);
/// The longest that a node waits for an order to end, whatever the call says.
const OUTCOME_LONGEST: Duration = Duration::from_secs(60);

/// What became of an order, once it ended or the call's time is over.
async fn order_outcome<H: Handler>(
    handler: Arc<H>,
    call: OrderOutcome,
) -> Result<OrderOutcomeReply, String> {
    let wait = Duration::from_secs(call.wait_seconds).min(OUTCOME_LONGEST);
    let until = tokio::time::Instant::now() + wait;
    let id: Arc<str> = call.id.into();
    loop {
        let (looks, id) = (Arc::clone(&handler), Arc::clone(&id));
        let outcome = tokio::task::spawn_blocking(move || looks.order_outcome(&id))
            .await
            .unwrap_or_else(|_| Err("rpc.failed: the call panicked".to_owned()))?;
        let now = tokio::time::Instant::now();
        if outcome != OrderOutcomeReply::Running || now >= until {
            return Ok(outcome);
        }
        tokio::time::sleep_until(until.min(now + OUTCOME_POLL)).await;
    }
}

/// The encoded answer to the call `kind` with `params`, whatever brought it.
async fn decide<H: Handler>(kind: &str, params: serde_json::Value, handler: Arc<H>) -> Vec<u8> {
    macro_rules! run {
        ($call:ty, $method:ident) => {{
            let call: $call = decode!($call);
            let result = tokio::task::spawn_blocking(move || handler.$method(call))
                .await
                .unwrap_or_else(|_| Err("rpc.failed: the call panicked".to_owned()));
            encode(&Answer::from(result))
        }};
    }
    macro_rules! decode {
        ($call:ty) => {
            match serde_json::from_value::<$call>(params) {
                Ok(call) => call,
                Err(err) => {
                    return refused(&format!(
                        "validation.failed: the {} call is unreadable: {err}",
                        <$call>::KIND
                    ));
                }
            }
        };
    }
    match kind {
        kind::MODEL_CATALOG_DELIVER => {
            let Ok(call) = serde_json::from_value(params) else {
                return refused("validation.failed: invalid model catalog delivery");
            };
            encode(&Answer::from(handler.model_catalog_deliver(call).await))
        }
        kind::ANNOTATION_DELIVER => {
            let call = decode!(AnnotationDeliver);
            encode(&Answer::from(handler.annotation_deliver(call).await))
        }
        kind::TASK_OWNER_THREAD => {
            let call = decode!(TaskOwnerThread);
            encode(&Answer::from(handler.task_owner_thread(call).await))
        }
        kind::TASK_DELIVER => {
            let call = decode!(TaskDeliver);
            encode(&Answer::from(handler.task_deliver(call).await))
        }
        kind::TASK_REVIEW_READY => encode(&Answer::Ok(true)),
        kind::TASK_TURN => {
            let call = decode!(TaskTurn);
            encode(&Answer::from(handler.task_turn(call).await))
        }
        kind::TASK_METRICS => {
            let call = decode!(TaskMetrics);
            encode(&Answer::from(handler.task_metrics(call).await))
        }
        kind::TASK_RECEIPT => {
            let call = decode!(TaskReceipt);
            encode(&Answer::from(handler.task_receipt(call).await))
        }
        kind::TASK_WORK => {
            let call = decode!(TaskWork);
            encode(&Answer::from(handler.task_work(call).await))
        }
        kind::TASK_HISTORY => {
            let call = decode!(TaskHistory);
            encode(&Answer::from(handler.task_history(call).await))
        }
        kind::CADDY_METRICS_DISCOVERY => {
            let call = decode!(CaddyMetricsDiscovery);
            encode(&Answer::from(handler.caddy_metrics_discovery(call).await))
        }
        kind::METRICS_DASHBOARD => {
            let call = decode!(crate::dashboard::Query);
            encode(&Answer::from(handler.metrics_dashboard(call).await))
        }
        kind::METRICS_ROUTES => {
            let call = decode!(crate::dashboard::routes::Query);
            encode(&Answer::from(handler.metrics_routes(call).await))
        }
        kind::METRICS_RUNS => {
            let call = decode!(crate::dashboard::runs::Query);
            encode(&Answer::from(handler.metrics_runs(call).await))
        }
        kind::METRICS_DATABASES => {
            let call = decode!(crate::dashboard::databases::Query);
            encode(&Answer::from(handler.metrics_databases(call).await))
        }
        kind::METRICS_PROCESSES => {
            let call = decode!(crate::dashboard::processes::Query);
            encode(&Answer::from(handler.metrics_processes(call).await))
        }
        kind::METRICS_TASK_FACTS => run!(crate::task_insights::FactsCall, metrics_task_facts),
        kind::METRICS_TASK_REPORT => run!(crate::task_insights::Query, metrics_task_report),
        kind::METRICS_TASK_ROLLING => {
            run!(crate::task_insights::RollingQuery, metrics_task_rolling)
        }
        kind::METRICS_ADVISORIES => run!(crate::advisories::Query, metrics_advisories),
        kind::METRICS_ADVISORIES_ASSESS => {
            run!(crate::advisories::Assess, metrics_advisories_assess)
        }
        kind::METRICS_ADVISORIES_REFRESH => {
            let call = decode!(crate::advisories::Refresh);
            encode(&Answer::from(
                handler.metrics_advisories_refresh(call).await,
            ))
        }

        OrderOutcome::KIND => {
            let call = decode!(OrderOutcome);
            encode(&Answer::from(order_outcome(handler, call).await))
        }
        CancelOrder::KIND => run!(CancelOrder, cancel_order),
        kind::DOCKER_PROCESS_STATE => run!(DockerProcessState, docker_process_state),
        kind::DOCKER_AVAILABLE => run!(DockerAvailable, docker_available),
        kind::WEBSOCKET_HEALTH => run!(WebsocketHealth, websocket_health),
        kind::FIREWALL_LIST => run!(FirewallList, firewall_list),
        kind::FIREWALL_AUDIT => run!(FirewallAudit, firewall_audit),
        kind::FIREWALL_UFW_PREFLIGHT => run!(FirewallUfwPreflight, firewall_ufw_preflight),
        kind::PROCESS_LOGS => run!(ProcessLogs, process_logs),
        kind::SCHEDULE_LOGS => run!(ScheduleLogs, schedule_logs),
        kind::NODE_DOCTOR => run!(NodeDoctor, node_doctor),
        kind::TOOL_SCAN => run!(ToolScan, tool_scan),
        DependencyScan::KIND => run!(DependencyScan, dependency_scan),
        kind::DATABASE_TABLES => run!(DatabaseTables, database_tables),
        kind::DATABASE_SCHEMA => run!(DatabaseSchema, database_schema),
        kind::DATABASE_QUERY => run!(DatabaseQuery, database_query),
        kind::BROKER_INSPECT => run!(BrokerInspect, broker_inspect),
        other => refused(&format!("rpc.unknown: no call {other}")),
    }
}

fn encode<T: Serialize>(answer: &Answer<T>) -> Vec<u8> {
    serde_json::to_vec(answer).unwrap_or_else(|_| refused("rpc.failed: the answer is not JSON"))
}

fn refused(error: &str) -> Vec<u8> {
    serde_json::to_vec(&Answer::<()>::Error(error.to_owned())).unwrap_or_default()
}

/// Why a call got no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    /// No agent listens on the node's call subject.
    NoResponders,
    TimedOut,
    /// The request was not sent or the answer is unreadable.
    Failed(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoResponders => f.write_str("no agent answers calls"),
            Self::TimedOut => f.write_str("the agent did not answer in time"),
            Self::Failed(err) => f.write_str(err),
        }
    }
}

/// Sends `request` (made by [`request`] for a `C`) to `node` and waits up to `wait` for its answer.
pub async fn send<C: Call>(
    client: &async_nats::Client,
    prefix: &str,
    node: &str,
    request: &Order,
    wait: Duration,
) -> Result<Answer<C::Reply>, CallError> {
    let body = serde_json::to_vec(request).map_err(|e| CallError::Failed(e.to_string()))?;
    let message = client
        .send_request(
            crate::subject::rpc(prefix, node),
            async_nats::Request::new()
                .payload(body.into())
                .timeout(Some(wait)),
        )
        .await
        .map_err(|err| match err.kind() {
            async_nats::RequestErrorKind::NoResponders => CallError::NoResponders,
            async_nats::RequestErrorKind::TimedOut => CallError::TimedOut,
            _ => CallError::Failed(err.to_string()),
        })?;
    serde_json::from_slice(&message.payload)
        .map_err(|e| CallError::Failed(format!("the answer to {} is unreadable: {e}", C::KIND)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn model_family_relay_seals_only_public_metadata_and_round_trips_the_ack() {
        let cases: serde_json::Value =
            serde_json::from_str(include_str!("../../../contracts/ai-router-models.json")).unwrap();
        let key = SealKey::generate();
        assert!(kind::ALL.contains(&ModelCatalogDeliver::KIND));
        for (case, instance_id) in [("list", None), ("pin", Some(7)), ("unavailable", Some(8))] {
            let catalog = &cases[case]["answer"]["catalog"];
            let call = ModelCatalogDeliver {
                environment_id: "env".into(),
                instance_id,
                catalog: serde_json::from_value(catalog.clone()).unwrap(),
            };
            let order = request(
                &call,
                "node",
                &key.public(),
                Utc::now() + chrono::Duration::minutes(1),
            )
            .unwrap();
            assert_eq!(order.kind, ModelCatalogDeliver::KIND);
            assert!(order.open("other", &key).is_err());
            let params = order.open("node", &key).unwrap();
            assert_eq!(&params["catalog"], catalog);
            assert_eq!(
                serde_json::from_value::<ModelCatalogDeliver>(params).unwrap(),
                call
            );
            let payload = serde_json::to_vec(&order).unwrap();
            let reply = answer("node", &key, Arc::new(CatalogHandler), &payload).await;
            let answer: Answer<ModelCatalogReply> = serde_json::from_slice(&reply).unwrap();
            assert_eq!(
                serde_json::to_value(&answer).unwrap(),
                json!({"ok":{"revision":catalog["revision"],"applied":false}})
            );
            assert_eq!(
                answer.into_result().unwrap().revision,
                call.catalog.revision
            );
        }
        let mut extra = cases["list"]["answer"]["catalog"].clone();
        extra["models"][0]["token"] = json!("synthetic-private");
        assert!(serde_json::from_value::<ModelCatalog>(extra).is_err());
        assert!(serde_json::from_value::<ModelCatalog>(cases["list"]["answer"].clone()).is_err());
    }

    #[test]
    fn model_catalog_reads_optional_effort_levels_and_context_window() {
        let cases: serde_json::Value =
            serde_json::from_str(include_str!("../../../contracts/ai-router-models.json")).unwrap();
        let wire = cases["list"]["answer"]["catalog"].clone();
        let catalog: ModelCatalog = serde_json::from_value(wire.clone()).unwrap();
        let row = |id: &str| catalog.models.iter().find(|m| m.id == id).unwrap();
        let both = row("claude-opus-5-5");
        assert_eq!(both.effort_levels.as_ref().unwrap().len(), 5);
        assert_eq!(both.context_window, Some(1_000_000));
        let levels_only = row("gpt-6.3-astra");
        assert!(levels_only.effort_levels.is_some() && levels_only.context_window.is_none());
        let context_only = row("gemini-helium");
        assert!(context_only.effort_levels.is_none() && context_only.context_window.is_some());
        let none = row("gpt-image-1");
        assert!(none.effort_levels.is_none() && none.context_window.is_none());
        // Unknown values stay absent on the wire, so a relay forwards the fixture unchanged.
        assert_eq!(serde_json::to_value(&catalog).unwrap(), wire);
        for (field, value) in [
            ("effort_levels", json!("high")),
            ("context_window", json!(-1)),
            ("context_size", json!(1)),
        ] {
            let mut invalid = wire.clone();
            invalid["models"][0][field] = value;
            assert!(
                serde_json::from_value::<ModelCatalog>(invalid).is_err(),
                "{field}"
            );
        }
    }

    fn delivery() -> AnnotationDeliver {
        AnnotationDeliver {
            instance_id: None,
            environment_id: "env".into(),
            thread_id: "thread".into(),
            annotation_id: 7,
            revision: 3,
        }
    }

    #[test]
    fn annotation_deliver_wire_shape() {
        let mut call = delivery();
        let mut wire =
            json!({"environment_id":"env","thread_id":"thread","annotation_id":7,"revision":3});
        assert_eq!(serde_json::to_value(&call).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<AnnotationDeliver>(wire.clone()).unwrap(),
            call
        );
        call.instance_id = Some(42);
        wire["instance_id"] = json!(42);
        assert_eq!(serde_json::to_value(call).unwrap(), wire);
        assert_eq!(
            serde_json::to_value(AnnotationDeliverReply { posted: false }).unwrap(),
            json!({"posted":false})
        );
    }

    #[test]
    fn annotation_deliver_is_in_all_kinds() {
        assert_eq!(AnnotationDeliver::KIND, "annotation.deliver");
        assert!(kind::ALL.contains(&AnnotationDeliver::KIND));
    }

    struct CatalogHandler;
    impl Handler for CatalogHandler {
        async fn model_catalog_deliver(
            &self,
            call: ModelCatalogDeliver,
        ) -> Result<ModelCatalogReply, String> {
            Ok(ModelCatalogReply {
                revision: call.catalog.revision,
                applied: false,
            })
        }

        fn process_logs(&self, _: ProcessLogs) -> Result<ProcessLogsReply, String> {
            unreachable!()
        }
        fn schedule_logs(&self, _: ScheduleLogs) -> Result<ScheduleLogsReply, String> {
            unreachable!()
        }
        fn tool_scan(&self, _: ToolScan) -> Result<ToolScanReply, String> {
            unreachable!()
        }
        fn database_tables(&self, _: DatabaseTables) -> Result<TableNames, String> {
            unreachable!()
        }
        fn database_schema(&self, _: DatabaseSchema) -> Result<SchemaTables, String> {
            unreachable!()
        }
        fn database_query(&self, _: DatabaseQuery) -> Result<QueryRows, String> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn annotation_deliver_handler_default_is_unsupported() {
        assert!(
            CatalogHandler
                .annotation_deliver(delivery())
                .await
                .unwrap_err()
                .starts_with("rpc.unsupported:")
        );
    }

    fn login() -> DatabaseLogin {
        DatabaseLogin {
            driver: SqlDriver::Pgsql,
            address: "10.0.0.5".into(),
            port: 5432,
            database: "shop".into(),
            username: "shop".into(),
            password: "pw-canary-1234".into(),
        }
    }

    fn task_model(effort: Option<&str>) -> TaskTurnModel {
        TaskTurnModel {
            instance_id: "codex-work".into(),
            model: "gpt-5.5".into(),
            effort: effort.map(str::to_owned),
        }
    }

    #[test]
    fn task_owner_thread_wire_round_trips() {
        assert_eq!(TaskOwnerThread::KIND, "task.owner_thread");
        assert!(kind::ALL.contains(&TaskOwnerThread::KIND));
        let call = TaskOwnerThread {
            instance_id: None,
            environment_id: "env".into(),
            request_id: uuid::Uuid::from_u128(9),
            title: "ACME-3: Fix the menu".into(),
            model: task_model(Some("high")),
        };
        let wire = serde_json::to_value(&call).unwrap();
        assert_eq!(
            wire,
            json!({
                "environment_id":"env", "request_id":call.request_id, "title":call.title,
                "model":{"instance_id":"codex-work","model":"gpt-5.5","effort":"high"}
            })
        );
        assert_eq!(
            serde_json::from_value::<TaskOwnerThread>(wire).unwrap(),
            call
        );
        for wire in [
            json!({"outcome":"created","thread_id":"t1","created":false}),
            json!({"outcome":"permanent","code":"tasks.model_refused","message":"Unlisted model"}),
            json!({"outcome":"retryable","code":"conn.unavailable","message":"Unavailable"}),
        ] {
            let reply: TaskOwnerThreadReply = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(reply).unwrap(), wire);
        }
    }

    #[test]
    fn a_task_turn_target_round_trips_every_variant() {
        let targets = [
            TaskTurnTarget::Existing {
                thread_id: "t1".into(),
            },
            TaskTurnTarget::New {
                title: "Task".into(),
                model: task_model(Some("high")),
            },
            TaskTurnTarget::Configure {
                thread_id: "t1".into(),
                model: task_model(None),
            },
        ];
        for target in targets {
            let wire = serde_json::to_value(&target).unwrap();
            let back: TaskTurnTarget = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(back, target, "{wire}");
        }
        assert_eq!(
            serde_json::to_value(TaskTurnTarget::Configure {
                thread_id: "t1".into(),
                model: task_model(Some("low")),
            })
            .unwrap(),
            json!({"type": "configure", "thread_id": "t1",
                "model": {"instance_id": "codex-work", "model": "gpt-5.5", "effort": "low"}})
        );
    }

    #[test]
    fn a_task_turn_carries_home_files_only_when_it_has_some() {
        let old = json!({
            "instance_id": 7, "request_id": "019b2000-0009-7000-8000-000000000001",
            "target": {"type": "existing", "thread_id": "t1"}, "prompt": "Go"});
        let mut turn: TaskTurn = serde_json::from_value(old.clone()).unwrap();
        assert!(turn.agent_home_files.is_empty());
        assert_eq!(serde_json::to_value(&turn).unwrap(), old);

        turn.agent_home_files = vec![crate::instance::AgentHomeFile {
            path: ".orbit/orbit-receipt".into(),
            content: "#!".into(),
            executable: true,
        }];
        let wire = serde_json::to_value(&turn).unwrap();
        assert_eq!(
            wire["agent_home_files"],
            json!([{"path": ".orbit/orbit-receipt", "content": "#!", "executable": true}])
        );
        let back: TaskTurn = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(back.agent_home_files, turn.agent_home_files);

        // The call as an Agent from before the field reads it.
        #[derive(Deserialize)]
        struct OldTaskTurn {
            instance_id: u64,
            prompt: String,
        }
        let read: OldTaskTurn = serde_json::from_value(wire).unwrap();
        assert_eq!((read.instance_id, read.prompt.as_str()), (7, "Go"));
    }

    #[test]
    fn an_omitted_effort_is_not_serialized() {
        let wire = serde_json::to_value(task_model(None)).unwrap();
        assert_eq!(
            wire,
            json!({"instance_id": "codex-work", "model": "gpt-5.5"})
        );
        let back: TaskTurnModel = serde_json::from_value(wire).unwrap();
        assert_eq!(back.effort, None);
    }

    #[test]
    fn an_old_new_target_with_options_is_refused() {
        let old = json!({"type": "new", "title": "Task", "model": {
            "instance_id": "codex", "model": "m", "options": {"effort": "high"}}});
        assert!(serde_json::from_value::<TaskTurnTarget>(old).is_err());
    }

    #[test]
    fn an_unknown_task_turn_target_is_refused() {
        let unknown = json!({"type": "rotate", "thread_id": "t1"});
        assert!(serde_json::from_value::<TaskTurnTarget>(unknown).is_err());
    }

    #[test]
    fn a_call_is_sealed_and_opens_only_for_its_node() {
        let key = SealKey::generate();
        let call = DatabaseQuery {
            login: login(),
            sql: "SELECT 1".into(),
        };
        let order = request(&call, "db", &key.public(), Utc::now()).unwrap();
        assert_eq!(order.kind, "database.query");
        let wire = serde_json::to_string(&order).unwrap();
        assert!(!wire.contains("pw-canary-1234"), "{wire}");
        assert!(!wire.contains("SELECT 1"), "{wire}");
        let opened: DatabaseQuery =
            serde_json::from_value(order.open("db", &key).unwrap()).unwrap();
        assert_eq!(opened, call);
        assert!(order.open("other", &key).is_err());
        assert!(!format!("{:?}", call.login).contains("pw-canary-1234"));
    }

    #[test]
    fn answers_and_replies_keep_their_wire_shape() {
        let ok: Answer<TableNames> = Answer::Ok(TableNames {
            tables: vec!["a".into()],
        });
        assert_eq!(
            serde_json::to_value(&ok).unwrap(),
            json!({"ok": {"tables": ["a"]}})
        );
        let error: Answer<TableNames> =
            serde_json::from_value(json!({"error": "database.query_failed: x"})).unwrap();
        assert_eq!(
            error.into_result(),
            Err("database.query_failed: x".to_owned())
        );
        let scan: ManagerScan = serde_json::from_value(
            json!({"manager": "apt", "scan_state": "complete", "scope": "/var/lib/dpkg", "packages": []}),
        )
        .unwrap();
        assert_eq!(scan.scan_state, ScanState::Complete);
        assert_eq!(scan.facts["scope"], "/var/lib/dpkg");
        let column = Column {
            name: "id".into(),
            kind: "bigint".into(),
            nullable: false,
            default: None,
            primary: true,
        };
        assert_eq!(
            serde_json::to_value(column).unwrap(),
            json!({"name": "id", "type": "bigint", "nullable": false, "default": null, "primary": true})
        );
        let logs: ProcessLogs =
            serde_json::from_value(json!({"process_id": 4, "name": "worker", "lines": 10}))
                .unwrap();
        assert_eq!(logs.runtime, ProcessRuntime::Systemd);
        assert!(!logs.production);
    }

    /// A receipt call names one handoff ID, never a path, and its largest answer fits one NATS message (1 MiB).
    #[test]
    fn a_receipt_call_takes_a_uuid_and_its_largest_answer_fits_one_message() {
        let call: TaskReceipt = serde_json::from_value(
            json!({"instance_id": 7, "handoff": "019b2000-0009-7000-8000-000000000001"}),
        )
        .unwrap();
        assert_eq!(call.instance_id, 7);
        for path in [
            "../../etc/passwd",
            "run:t1:1",
            "019b2000-0009-7000-8000-000000000001/x",
        ] {
            assert!(
                serde_json::from_value::<TaskReceipt>(json!({"instance_id": 7, "handoff": path}))
                    .is_err(),
                "{path}"
            );
        }
        // Every byte a control character: JSON escapes each as six bytes.
        let worst =
            crate::conn::ReceiptFile::Present("\u{1}".repeat(crate::conn::MAX_RECEIPT_BYTES));
        let answer = serde_json::to_vec(&Answer::Ok(worst)).unwrap();
        assert!(answer.len() < 1024 * 1024, "{}", answer.len());
    }

    /// Conn Server's `/work` rows keep their meaning: an unread or non-repository checkout stays
    /// unread, never clean, and a state this agent does not know reads as unknown.
    #[test]
    fn a_task_work_reply_keeps_unread_checkouts_and_unknown_states() {
        use crate::conn::{CheckoutState, Work, WorkSummary};
        let call: TaskWork = serde_json::from_value(json!({"instance_id": 7})).unwrap();
        assert_eq!(call.instance_id, 7);
        assert!(kind::ALL.contains(&TaskWork::KIND));

        let conn_server = json!({
            "readAt": "2026-12-18T10:00:00.000Z",
            "state": "clean",
            "truncated": false,
            "checkouts": [
                {"path": "/srv/workspace", "projectId": "p1", "threadIds": [], "reason": null,
                 "work": {"state": "dirty", "branch": "task-1", "headCommit": "abc",
                          "hasRemote": true, "hasUpstream": false, "aheadOfUpstream": 0,
                          "behindUpstream": 0, "stashes": 0, "newerField": 1,
                          "unpushed": {"count": 2, "head": 2, "truncated": false,
                                       "branches": [{"name": "task-1", "count": 2}],
                                       "commits": [{"sha": "abc", "subject": "wip"}]},
                          "uncommitted": {"files": 1, "insertions": 3, "deletions": 0,
                                          "paths": ["new.txt"], "truncated": false}}},
                {"path": "/srv/other", "projectId": null, "threadIds": ["t1"],
                 "work": null, "reason": "not_a_repository"},
                {"path": "/srv/third", "projectId": "p1", "threadIds": [],
                 "work": {"state": "conflicted"}, "reason": null},
                {"path": "/srv/fourth", "projectId": "p1", "threadIds": [],
                 "work": {"state": "something_newer"}, "reason": null}
            ]
        });
        let work: Work = serde_json::from_value(conn_server).unwrap();
        assert_eq!(work.state, WorkSummary::Clean);
        let dirty = work.checkouts[0].work.as_ref().unwrap();
        assert_eq!(dirty.state, CheckoutState::Dirty);
        assert_eq!(dirty.unpushed.commits[0].subject, "wip");
        assert_eq!(dirty.uncommitted.paths, ["new.txt"]);
        // This answer is from before Conn Server vouched for its paths.
        assert!(!dirty.uncommitted.exact);
        assert!(work.checkouts[1].work.is_none());
        assert_eq!(work.checkouts[1].project_id, None);
        assert_eq!(
            work.checkouts[1].reason.as_deref(),
            Some("not_a_repository")
        );
        assert_eq!(
            work.checkouts[2].work.as_ref().unwrap().state,
            CheckoutState::Conflicted
        );
        assert_eq!(
            work.checkouts[3].work.as_ref().unwrap().state,
            CheckoutState::Unknown
        );

        // The answer round-trips through the call's reply type.
        let again: Work = serde_json::from_value(serde_json::to_value(&work).unwrap()).unwrap();
        assert_eq!(again, work);

        let other: Work = serde_json::from_value(json!({
            "readAt": "x", "state": "something_new", "checkouts": [], "truncated": true
        }))
        .unwrap();
        assert_eq!(other.state, WorkSummary::Unknown);
        assert!(other.truncated && other.checkouts.is_empty());
    }

    #[test]
    fn a_task_metrics_call_names_its_base_commit_only_when_it_has_one() {
        // Exactly what an older agent and Hub exchange when no base is named.
        let bare = json!({"instance_id": 7, "thread_id": "t1"});
        let mut call: TaskMetrics = serde_json::from_value(bare.clone()).unwrap();
        assert_eq!(call.base_commit, None);
        assert_eq!(serde_json::to_value(&call).unwrap(), bare);

        let base = "a".repeat(40);
        call.base_commit = Some(base.clone());
        let sent = serde_json::to_value(&call).unwrap();
        assert_eq!(
            sent,
            json!({"instance_id": 7, "thread_id": "t1", "base_commit": base})
        );
        let read: TaskMetrics = serde_json::from_value(sent).unwrap();
        assert_eq!(read.base_commit, Some(base));
    }

    #[test]
    fn a_task_metrics_reply_without_activity_still_decodes() {
        // An older agent sends no `activity`; a newer Hub reads it as absent.
        let old = json!({
            "usage": {"Err": "conn.request_failed: Conn returned HTTP 503"},
            "line_diff": {"Ok": {"threadId": "t1", "turns": 1, "files": 2, "additions": 3, "deletions": 4}}
        });
        let reply: TaskMetricsReply = serde_json::from_value(old).unwrap();
        assert!(reply.activity.is_none());
        assert_eq!(reply.line_diff.unwrap().additions, 3);

        // A partial activity from a newer agent fills the missing fields with defaults.
        let partial = json!({
            "usage": {"Err": "x"},
            "line_diff": {"Err": "x"},
            "activity": {"itemCount": 193}
        });
        let reply: TaskMetricsReply = serde_json::from_value(partial).unwrap();
        let activity = reply.activity.unwrap();
        assert_eq!(activity.item_count, 193);
        assert_eq!(activity.run_count, 0);
        assert_eq!(activity.work_settled, None);
        assert!(!activity.busy());
    }

    /// Conn Server's `/export` answer, as `conn-engine/src/task_history.rs` builds it: the
    /// entries its `project` test asserts and the envelope of `ExportPage::finish`.
    fn conn_server_export() -> serde_json::Value {
        json!({
            "version": 1,
            "threadId": "t1",
            "delegatedFrom": {"environmentId": "env-1", "threadId": "parent"},
            "items": [
                {"itemId": "i1", "runId": "r1", "type": "user_message", "role": "user",
                 "status": "completed", "startedAt": "a", "completedAt": "b", "updatedAt": "c",
                 "text": "hello", "createdBy": "user", "inputIntent": "turn_start",
                 "attachmentCount": 1},
                {"itemId": "i2", "runId": null, "type": "assistant_message",
                 "role": "assistant", "text": "answer", "attachmentCount": 0,
                 "streaming": false},
                {"itemId": "i3", "runId": "r1", "type": "assistant_message",
                 "role": "assistant", "status": "completed", "updatedAt": "c", "text": "Done.",
                 "phase": "final_answer", "attachmentCount": 0, "streaming": false},
                {"itemId": "i4", "runId": "r1", "type": "proposed_plan", "role": "assistant",
                 "text": "# Plan", "streaming": true},
                {"itemId": "i5", "runId": "r1", "type": "user_message", "role": "user",
                 "text": null, "textOmitted": true, "attachmentCount": 0}
            ],
            "omittedItems": 3,
            "nextCursor": "eyJ2IjoxLCJrIjoiZXhwb3J0In0",
            "hasMore": true
        })
    }

    /// Conn Server's `/children` answer (`store/task_history.rs`, `task_history_children`).
    fn conn_server_children() -> serde_json::Value {
        json!({
            "version": 1,
            "threadId": "t1",
            "environmentId": "env-1",
            "children": [
                {"threadId": "t2", "projectId": "p1", "createdAt": "2026-12-18T10:00:00.000Z",
                 "archived": false,
                 "delegatedFrom": {"environmentId": "env-1", "threadId": "t1"}},
                {"threadId": "third", "projectId": null, "createdAt": null, "archived": true,
                 "delegatedFrom": {"environmentId": "env-1", "threadId": "t1"}}
            ],
            "nextCursor": null,
            "hasMore": false
        })
    }

    #[test]
    fn a_conn_server_task_history_page_decodes_into_the_typed_mirror() {
        use crate::conn::{HistoryChildrenPage, HistoryExportPage, HistoryItemKind, HistoryPhase};

        let page: HistoryExportPage = serde_json::from_value(conn_server_export()).unwrap();
        assert_eq!(page.version, crate::conn::TASK_HISTORY_VERSION);
        assert_eq!(page.omitted_items, 3);
        assert_eq!(page.items.len(), 5);
        assert!(page.items.iter().all(crate::conn::HistoryItem::well_formed));
        assert_eq!(page.items[2].phase, Some(HistoryPhase::FinalAnswer));
        assert_eq!(page.items[3].kind, HistoryItemKind::ProposedPlan);
        assert!(page.items[4].text_omitted && page.items[4].text.is_none());
        // Re-encoded for the Hub, an entry keeps Conn's field names and drops absent ones.
        assert_eq!(
            serde_json::to_value(&page.items[1]).unwrap(),
            conn_server_export()["items"][1]
        );
        assert_eq!(
            serde_json::to_value(&page.items[4]).unwrap(),
            conn_server_export()["items"][4]
        );

        let children: HistoryChildrenPage = serde_json::from_value(conn_server_children()).unwrap();
        assert_eq!(children.children.len(), 2);
        assert!(children.children[1].archived);
        assert_eq!(
            serde_json::to_value(&children.children[0]).unwrap(),
            conn_server_children()["children"][0]
        );
    }

    #[test]
    fn a_task_history_page_with_an_unknown_field_or_value_is_refused() {
        use crate::conn::{HistoryChildrenPage, HistoryExportPage};

        let mut extra = conn_server_export();
        extra["items"][0]["context"] = json!({"files": ["SECRET"]});
        assert!(serde_json::from_value::<HistoryExportPage>(extra).is_err());
        let mut envelope = conn_server_export();
        envelope["title"] = json!("SECRET-TITLE");
        assert!(serde_json::from_value::<HistoryExportPage>(envelope).is_err());
        let mut status = conn_server_export();
        status["items"][0]["status"] = json!("SECRET-STATUS");
        assert!(serde_json::from_value::<HistoryExportPage>(status).is_err());
        let mut kind = conn_server_export();
        kind["items"][0]["type"] = json!("command_execution");
        assert!(serde_json::from_value::<HistoryExportPage>(kind).is_err());
        let mut child = conn_server_children();
        child["children"][0]["title"] = json!("SECRET");
        assert!(serde_json::from_value::<HistoryChildrenPage>(child).is_err());
    }

    #[test]
    fn a_task_history_entry_must_have_its_types_fields() {
        use crate::conn::{HistoryActor, HistoryExportPage, HistoryRole};

        let page: HistoryExportPage = serde_json::from_value(conn_server_export()).unwrap();
        let [user, assistant, _, plan, omitted] = &page.items[..] else {
            unreachable!()
        };
        let broken = [
            crate::conn::HistoryItem {
                role: HistoryRole::Assistant,
                ..user.clone()
            },
            crate::conn::HistoryItem {
                streaming: Some(false),
                ..user.clone()
            },
            crate::conn::HistoryItem {
                created_by: Some(HistoryActor::User),
                ..assistant.clone()
            },
            crate::conn::HistoryItem {
                attachment_count: Some(0),
                ..plan.clone()
            },
            crate::conn::HistoryItem {
                text: Some("x".into()),
                ..omitted.clone()
            },
            crate::conn::HistoryItem {
                text: None,
                ..assistant.clone()
            },
            crate::conn::HistoryItem {
                item_id: String::new(),
                ..user.clone()
            },
        ];
        for item in broken {
            assert!(!item.well_formed(), "{item:?}");
        }
    }

    #[test]
    fn a_task_history_call_reads_both_parts_and_clamps_its_limit() {
        let call: TaskHistory =
            serde_json::from_value(json!({"instance_id": 7, "thread_id": "t1"})).unwrap();
        assert!(call.include_export && call.include_children);
        assert_eq!(call.page_limit(), TASK_HISTORY_DEFAULT_LIMIT);
        let limit = |limit| TaskHistory {
            limit: Some(limit),
            ..call.clone()
        };
        assert_eq!(limit(0).page_limit(), 1);
        assert_eq!(limit(120).page_limit(), 120);
        assert_eq!(limit(10_000).page_limit(), TASK_HISTORY_MAX_LIMIT);
        assert_eq!(
            serde_json::to_value(&call).unwrap(),
            json!({"instance_id": 7, "thread_id": "t1", "include_export": true,
                   "include_children": true})
        );
        assert!(kind::ALL.contains(&TaskHistory::KIND));
    }

    /// `turn_failure_roundtrip`: an older and a newer peer read each other's failure event and run state. What one leaves
    /// out or the other does not know is unknown, never a passing cause.
    #[test]
    fn turn_failure_roundtrip_between_older_and_newer_peers() {
        use crate::conn::{Event, Observation, RunState, ThreadActivity, TurnFailureReason};

        let wire = |reason: serde_json::Value| {
            let mut event = serde_json::json!({
                "instance_id": 7, "event_id": "t1:turn_failed:r1", "thread_id": "t1", "project_id": "p1",
                "delegated": false, "occurred_at": "2026-12-27T10:00:00Z", "initial": true,
                "type": "turn_failed", "run_id": "r1", "error_class": "provider_error", "error_code": null
            });
            if !reason.is_null() {
                event["error_reason"] = reason;
            }
            serde_json::from_value::<Observation>(event).unwrap()
        };
        let read = |observation: &Observation| match &observation.event {
            Event::TurnFailed { error_reason, .. } => error_reason.unwrap_or_default(),
            other => panic!("{other:?}"),
        };
        for reason in TurnFailureReason::ALL {
            let sent = wire(serde_json::json!(reason));
            assert_eq!(read(&sent), *reason);
            let stored = serde_json::to_vec(&sent).unwrap();
            assert_eq!(
                serde_json::from_slice::<Observation>(&stored).unwrap(),
                sent
            );
        }
        for older_or_newer in [serde_json::Value::Null, serde_json::json!("a_later_reason")] {
            assert_eq!(read(&wire(older_or_newer)), TurnFailureReason::Unknown);
        }

        // An older caller names no run, and an older agent answers none.
        let call: TaskMetrics =
            serde_json::from_str(r#"{"instance_id":7,"thread_id":"t1"}"#).unwrap();
        assert_eq!((call.run_id, call.base_commit), (None, None));
        let activity: ThreadActivity =
            serde_json::from_str(r#"{"status":"failed","workSettled":true}"#).unwrap();
        assert_eq!((activity.run, activity.latest_run_id), (None, None));
        let run: RunState = serde_json::from_str(
            r#"{"threadId":"t1","runId":"r1","status":"failed","completedAt":"2026-12-27T10:00:00.000Z","errorClass":null,
                "errorCode":null,"errorReason":"transport_lost"}"#,
        )
        .unwrap();
        assert_eq!(run.error_reason, Some(TurnFailureReason::TransportLost));
        assert_eq!(
            run.completed_at.unwrap().to_rfc3339(),
            "2026-12-27T10:00:00+00:00"
        );
        assert_eq!(run.work, None, "an older Conn Server does not say");
        let cut = r#"{"runId":"r1","status":"cancelled","work":{"firstRunId":"r1","lastRunId":"r3","status":"running"}}"#;
        let cut: RunState = serde_json::from_str(cut).unwrap();
        let again: RunState = serde_json::from_value(serde_json::json!(cut)).unwrap();
        let work = again.work.unwrap();
        assert_eq!(
            (work.first_run_id, work.last_run_id, work.status),
            ("r1".into(), "r3".into(), "running".into())
        );
    }

    #[test]
    fn thread_activity_is_busy_on_a_live_run_or_unsettled_work() {
        let idle = crate::conn::ThreadActivity {
            status: Some("completed".into()),
            work_settled: Some(true),
            ..Default::default()
        };
        assert!(!idle.busy());
        for busy in [
            crate::conn::ThreadActivity {
                active_run_id: Some("r2".into()),
                ..idle.clone()
            },
            crate::conn::ThreadActivity {
                status: Some("running".into()),
                ..idle.clone()
            },
            crate::conn::ThreadActivity {
                work_settled: Some(false),
                ..idle.clone()
            },
        ] {
            assert!(busy.busy(), "{busy:?}");
        }
    }
}
