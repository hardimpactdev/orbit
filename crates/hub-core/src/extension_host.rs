//! Adapts the Hub's typed services for extensions.

use std::{future::Future, sync::Arc, time::Duration};

use futures::future::BoxFuture;
use laravel::{
    crypt::Encrypted,
    db::{Connection, Row},
};
use orbit_extension::task_insights::{Cursor, FactsCall, Unavailable};
use orbit_extension::{
    BusMetrics, CaddyMetricsListener, CaddyMetricsTargets, ConnEnvironmentAccess,
    DatabaseConnection, DatabaseCredential, DatabaseCredentialKind, DatabaseCredentialTarget,
    DockerProcess, ExporterConverge, ExporterConverged, GitHubContentsAccess, GitHubQueueAccess,
    GitHubRunner, Host, HostLock, HostResult, InstanceFacts, LinuxTaskNode, NodeFacts,
    OperationFacts, OperationOutput, OperationStatus, PrivateRouteTls, ProcessFacts, ProjectFacts,
    Refusal, RestrictedClone, RouteCreate, RouteFacts, Secret, StartProcess, TaskPageAsk,
    TaskPageFacts, TaskSlots, TaskTurnStatus, Transactions,
    counters::{EndedTask, EventCounters, ModelLabel, ReviewVerdict},
    live::PendingEvent,
    task_groups::TaskEnd,
};
use orbit_proto::dashboard::{
    Access, Query, Reach, Reason, Reply, Scope, databases as databases_insight,
    processes as processes_insight, routes as routes_insight, runs,
};
use orbit_proto::instance::AgentHomeFile;
use orbit_proto::instance_check::{Check, Checked, Commit};
use orbit_proto::rpc::{Answer, Call, CallError};
use uuid::Uuid;

use crate::{
    AppState, api,
    bus::Callee,
    db::{self, databases, instances, processes, routes},
    locks::{self, Key, ResourceKind},
    node_id::NodeId,
    realtime,
};

pub struct HubHost<S> {
    state: Arc<AppState>,
    resources: S,
}

/// What extensions learn of `nodes`.
pub(crate) async fn node_facts(
    state: &AppState,
    nodes: Vec<db::Node>,
) -> HostResult<Vec<NodeFacts>> {
    let vms = instances::task_vm_counts().await.map_err(db_error)?;
    let templates = db::provider_approval::load()
        .await
        .map_err(db_error)?
        .template_digest();
    Ok(nodes
        .into_iter()
        .map(|node| {
            let vms = vms.get(&node.name).copied().unwrap_or(0);
            facts_of(state, node, vms, templates.as_deref())
        })
        .collect())
}

/// `templates` is the digest a template must be verified for once a rollout reached the templates.
fn facts_of(state: &AppState, node: db::Node, vms: usize, templates: Option<&str>) -> NodeFacts {
    let (vm_templates, running_vm_templates, verified) = state
        .node_states
        .reported(&node.name)
        .map(|state| {
            (
                state.vm_templates,
                state.running_vm_templates,
                state.vm_template_clis,
            )
        })
        .unwrap_or_default();
    // Only a Mac in the task pool gets template refreshes, so no other one needs their evidence. Unknown evidence is
    // none: an older agent clones whatever it is told to.
    let ready_templates = templates
        .filter(|_| node.settings.task_instances == Some(true))
        .map(|approved| {
            verified
                .unwrap_or_default()
                .into_iter()
                .filter(|(_, clis)| clis == approved)
                .map(|(name, _)| name)
                .collect()
        });
    NodeFacts {
        vm_templates,
        running_vm_templates,
        ready_templates,
        task_priority: node.settings.task_priority.unwrap_or_default(),
        task_vm_count: if node.platform == "macos" { vms } else { 0 },
        online: state.presence.is_online(&node.name),
        private_address: api::private_address(&node).ok(),
        wireguard_peer: node.wireguard_ip.is_some(),
        wireguard_address: node.wireguard_ip.as_deref().and_then(|ip| ip.parse().ok()),
        serves_routes: crate::validation::domain::serves_routes(&node),
        max_concurrent_vms: node.settings.concurrent_vms(),
        task_instances: node.settings.task_instances,
        task_slots: node.settings.task_slots,
        id: node.id.to_string(),
        name: node.name,
        platform: node.platform,
        roles: node
            .roles
            .into_iter()
            .filter(|r| r.status == "active")
            .map(|r| r.role)
            .collect(),
    }
}

impl<S> HubHost<S> {
    async fn instance_facts(
        &self,
        ids: &[i64],
        named: &[(i64, String)],
    ) -> HostResult<Vec<InstanceFacts>> {
        let kinds = crate::operations::instances::busy_kinds();
        Ok(instances::records(ids, named)
            .await
            .map_err(db_error)?
            .into_iter()
            .map(|copy| InstanceFacts {
                busy: self
                    .state
                    .locks
                    .held_by(&crate::operations::instances::instance_key(copy.id), &kinds),
                id: copy.id,
                project_id: copy.project_id,
                node: copy.node,
                name: copy.name,
                branch: copy.branch,
                domain: copy.domain,
                production: copy.production,
                restricted: copy.restricted,
                status: copy.status,
                power: copy.power,
                starting_commit: copy.starting_commit,
                vm_template: copy.vm_template,
            })
            .collect())
    }

    /// The facts of `nodes`, in one query for all of them.
    async fn node_facts(&self, nodes: Vec<db::Node>) -> HostResult<Vec<NodeFacts>> {
        node_facts(&self.state, nodes).await
    }

    async fn task_nodes() -> HostResult<Vec<db::Node>> {
        let mut nodes = Vec::new();
        loop {
            let after = nodes.last().map(|node: &db::Node| node.name.as_str());
            let page = db::list_nodes(after, 256).await.map_err(db_error)?;
            let done = page.len() < 256;
            nodes.extend(page);
            if done {
                return Ok(nodes);
            }
        }
    }

    async fn metrics_order(
        &self,
        node: &str,
        kind: &str,
        params: serde_json::Value,
    ) -> HostResult<serde_json::Value> {
        self.metrics_receipt(node, kind, params)
            .await?
            .into_result()
            .map_err(|error| metrics_refusal(&error))
    }

    /// The agent's answer to a Metrics order. An error means that there is none: nobody knows whether the agent did the order, or
    /// still will.
    async fn metrics_receipt(
        &self,
        node: &str,
        kind: &str,
        params: serde_json::Value,
    ) -> HostResult<orbit_proto::ActionResult> {
        outside_transaction()?;
        // A resumed node lifecycle reads current Metrics placement again and sends fresh intent.
        let id = Uuid::new_v4().to_string();
        crate::operations::send_order_receipt(&self.state, node, kind, params, id)
            .await
            .map_err(|error| metrics_refusal(&error))
    }

    pub fn new(state: Arc<AppState>, resources: S) -> Self {
        Self { state, resources }
    }
}

fn metrics_refusal(error: &orbit_proto::ActionError) -> Refusal {
    let code = match error.code() {
        "action.unknown" | "node.unsupported_platform" => "metrics.agent_upgrade_required",
        orbit_proto::rpc::CANCELLED => orbit_proto::rpc::CANCELLED,
        _ => "metrics.exporter_action_failed",
    };
    Refusal::conflict(code, orbit_redact::redact_credentials(error.message()))
}

pub fn db_error(error: laravel::Error) -> Refusal {
    api::ApiError::from(error).into()
}

fn route_facts(r: routes::Route) -> RouteFacts {
    RouteFacts {
        id: r.id,
        domain: r.domain,
        node: r.node,
        upstream: r.upstream,
        publication: r.publication,
        instance_id: r.instance_id,
        restricted_proxy: r.restricted_proxy,
        status: r.status,
    }
}

fn credential(row: &Row, kind: DatabaseCredentialKind) -> HostResult<Option<DatabaseCredential>> {
    let password: Encrypted<String> = row.try_get(7).map_err(db_error)?;
    let password = password.into_inner();
    if password.is_empty() {
        return Ok(None);
    }
    let port = u16::try_from(row.try_get::<i64>(4).map_err(db_error)?)
        .map_err(|_| Refusal::new(500, "internal", "The database server port is invalid."))?;
    Ok(Some(DatabaseCredential {
        connection_id: row.try_get(0).map_err(db_error)?,
        slug: row.try_get(1).map_err(db_error)?,
        kind,
        driver: row.try_get(2).map_err(db_error)?,
        host: row.try_get(3).map_err(db_error)?,
        port,
        database: row.try_get(5).map_err(db_error)?,
        username: row.try_get(6).map_err(db_error)?,
        password: Secret::new(password),
    }))
}

pub fn operation_facts(op: db::Operation) -> OperationFacts {
    OperationFacts {
        id: op.id,
        kind: op.kind,
        node: op.node,
        status: match op.status {
            db::Status::Queued | db::Status::Running => OperationStatus::Running,
            db::Status::Succeeded => OperationStatus::Succeeded,
            db::Status::Failed | db::Status::Cancelled => OperationStatus::Failed,
        },
        error: op.error,
        error_code: op.error_code,
        input: op.input,
    }
}

/// The folder an `instance.check` order names. A macOS check with no Project command runs nothing there, so it uses
/// the checkout root: a stale web root cannot block the commit and clean-tree verification. A configured command, and
/// every Linux check, keeps the Instance's effective application folder.
fn check_folder(macos: bool, command: Option<&str>, application: String) -> String {
    if macos && command.is_none() {
        orbit_proto::INSTANCE_WORKSPACE.to_owned()
    } else {
        application
    }
}

fn operation_refusal(error: orbit_proto::ActionError) -> Refusal {
    let code = match error.code() {
        orbit_proto::rpc::CANCELLED => orbit_proto::rpc::CANCELLED,
        "instance.check_candidate_unavailable" => "instance.check_candidate_unavailable",
        _ => "instance.check_failed",
    };
    Refusal::conflict(code, orbit_redact::redact_credentials(error.message()))
}

fn path_refusal(error: crate::operations::JobError) -> Refusal {
    let code = match error.code() {
        orbit_proto::rpc::CANCELLED => orbit_proto::rpc::CANCELLED,
        _ => crate::firewall::paths::NOT_OPEN,
    };
    Refusal::conflict(code, orbit_redact::redact_credentials(error.message()))
}

async fn extension_job(
    job: impl Future<Output = HostResult<OperationOutput>>,
) -> crate::operations::JobResult {
    job.await.map(OperationOutput::into_json).map_err(|error| {
        let failure =
            crate::operations::JobError::from_parts(error.message, Some(error.code.into()), None);
        match (error.code, error.details) {
            (
                "tasks.check_failed"
                | "tasks.pr_merge.github"
                | "tasks.pr_merge.enqueue_refused"
                | "tasks.pr_merge.direct_merge_refused",
                Some(summary),
            ) => failure.with_details(summary),
            _ => failure,
        }
    })
}

/// Classifies a live `task.metrics` reply for active-turn reconciliation:
/// - The agent verifies the thread ID on activity reads, so activity alone confirms the thread exists.
/// - Both HTTP 404 without activity -> `Failed` (thread no longer exists on Conn Server).
/// - No valid reading otherwise -> `Unknown` (never fail a healthy
///   turn on transient 500/502/503 or transport errors).
/// - At least one valid metric matching `thread_id` -> `Active`, with the state of run `run_id` only when the
///   agent answered about exactly that run.
fn classify_metrics_reply(
    thread_id: &str,
    run_id: &str,
    mut reply: orbit_proto::rpc::TaskMetricsReply,
) -> TaskTurnStatus {
    if let Some(activity) = &mut reply.activity {
        activity.run = activity.run.take().filter(|run| run.run_id == run_id);
    }
    let missing_usage = reply
        .usage
        .as_ref()
        .err()
        .is_some_and(|error| error.contains("HTTP 404"));
    let missing_diff = reply
        .line_diff
        .as_ref()
        .err()
        .is_some_and(|error| error.contains("HTTP 404"));
    if reply.activity.is_none() && missing_usage && missing_diff {
        return TaskTurnStatus::Failed {
            message: "The agent's Conn thread no longer exists on the task Instance.".into(),
        };
    }
    let usage = reply
        .usage
        .ok()
        .filter(|usage| usage.thread_id == thread_id);
    let line_diff = reply
        .line_diff
        .ok()
        .filter(|diff| diff.thread_id == thread_id);
    if usage.is_none() && line_diff.is_none() && reply.activity.is_none() {
        return TaskTurnStatus::Unknown;
    }
    TaskTurnStatus::Active {
        usage,
        line_diff,
        activity: reply.activity.map(Box::new),
    }
}

async fn task_turn_status(
    state: &AppState,
    instance_id: i64,
    environment_id: &str,
    thread_id: &str,
    run_id: &str,
    base_commit: Option<&str>,
) -> HostResult<TaskTurnStatus> {
    outside_transaction()?;
    let Some(instance) = instances::get(instance_id).await.map_err(db_error)? else {
        return Ok(TaskTurnStatus::Failed {
            message: "The task Instance no longer exists.".into(),
        });
    };
    if instance.is_production() || instance.status != instances::status::ACTIVE {
        return Ok(TaskTurnStatus::Failed {
            message: format!(
                "The task Instance is no longer active (status: {}).",
                instance.status
            ),
        });
    }
    if !instances::restricted_guest(instance_id)
        .await
        .map_err(db_error)?
    {
        return Ok(TaskTurnStatus::Failed {
            message: "The task Instance is no longer a restricted guest.".into(),
        });
    }
    // Relay errors and rejected metric bodies can contain credentials or provider text.
    let unknown = |reason: &'static str, error: Option<&Refusal>| {
        tracing::warn!(
            instance_id,
            node = %instance.node,
            environment_id,
            thread_id,
            run_id,
            reason,
            code = error.map(|error| error.code),
            http_status_class = error.map(|error| error.status / 100),
            "Could not determine task turn status"
        );
        TaskTurnStatus::Unknown
    };
    if instance.power != instances::power::AWAKE {
        return Ok(unknown("instance_not_awake", None));
    }
    if !state.presence.is_online(&instance.node) {
        return Ok(unknown("node_offline", None));
    }
    let Some(env) = db::conn::get(instance_id).await.map_err(db_error)? else {
        return Ok(TaskTurnStatus::Failed {
            message: "The task Instance has no registered Conn environment.".into(),
        });
    };
    if env.environment_id.as_deref() != Some(environment_id) {
        return Ok(TaskTurnStatus::Failed {
            message: "The task Instance's Conn environment changed while the turn was running."
                .into(),
        });
    }
    let Ok(uid) = u64::try_from(instance_id) else {
        return Ok(unknown("invalid_instance_id", None));
    };
    match crate::conn_relay::metrics(
        state,
        environment_id,
        &orbit_proto::rpc::TaskMetrics {
            instance_id: uid,
            thread_id: thread_id.to_owned(),
            run_id: Some(run_id.to_owned()),
            base_commit: base_commit.map(str::to_owned),
        },
    )
    .await
    {
        Ok(reply) => Ok(match classify_metrics_reply(thread_id, run_id, reply) {
            TaskTurnStatus::Unknown => unknown("metrics_rejected", None),
            status => status,
        }),
        Err(error) => Ok(unknown("metrics_failed", Some(&error))),
    }
}

/// The slots of its node that the wake of Linux task Instance `instance` needs, beside those taken without it.
async fn wake_task_slots(instance: i64) -> HostResult<TaskSlots> {
    let copy = instances::get(instance)
        .await
        .map_err(db_error)?
        .ok_or_else(|| Refusal::new(404, "not_found", "The task Instance does not exist."))?;
    Ok(TaskSlots {
        used: crate::extensions::taken_linux_task_slots(&copy.node, Some(instance))
            .await
            .map_err(db_error)?,
        needed: db::nested_fleets::slot_weight(copy.project_id)
            .await
            .map_err(db_error)?,
    })
}

/// Whether node `consumer`, which is called `name` now, has access to node `serving`: it is that node, holds a grant to it or has
/// Hub authority. No node has access to one that is gone.
async fn reaches_node(
    state: &AppState,
    consumer: NodeId,
    name: &str,
    serving: NodeId,
) -> laravel::Result<bool> {
    Ok(db::node_ids::name(serving).await?.is_some()
        && (consumer == serving
            || db::access::holds_grant(consumer, serving).await?
            || crate::access::has_hub_authority(state, name).await?))
}

/// What the node with the identity `id` is called now; none for a text that is no identity and for a node that is gone.
async fn node_called(id: &str) -> HostResult<Option<String>> {
    let Ok(id) = id.parse() else {
        return Ok(None);
    };
    db::node_ids::name(id).await.map_err(db_error)
}

/// The answer of the node with the identity `node_id` to one call about the Tasks report.
async fn task_insights<C: Call>(state: &AppState, node_id: &str, call: &C) -> HostResult<C::Reply> {
    metrics_answer_or(state, node_id, call, || Unavailable::Node.refusal()).await
}

/// The answer of that node to one call about the public advisories.
async fn advisories<C: Call>(state: &AppState, node_id: &str, call: &C) -> HostResult<C::Reply> {
    metrics_answer_or(state, node_id, call, || {
        Refusal::new(
            502,
            "dependencies.advisories_unavailable",
            "The Metrics node could not read the vulnerability advisories. Check that it is online and that its agent is up to date.",
        )
    })
    .await
}

/// The answer of the node with the identity `node_id` that runs Metrics to `call`, or `refusal`. The log names the code of a
/// failure and nothing else that the node said.
async fn metrics_answer_or<C: Call>(
    state: &AppState,
    node_id: &str,
    call: &C,
    refusal: impl Fn() -> Refusal,
) -> HostResult<C::Reply> {
    outside_transaction()?;
    let unavailable = |code: &str| {
        tracing::warn!(kind = C::KIND, code, "the Metrics node gave no answer");
        Err(refusal())
    };
    let Some(node) = node_called(node_id).await? else {
        return unavailable("node.gone");
    };
    let Some(callee) = Callee::find(state, &node).await.map_err(db_error)? else {
        return unavailable("node.no_seal_key");
    };
    let retry = crate::operations::call_retry_window(state, &node)
        .await
        .map_err(db_error)?;
    let wait = crate::operations::call_timeout(C::KIND);
    match callee.answer(state, call, wait, retry).await {
        Ok(Answer::Ok(reply)) => Ok(reply),
        Ok(Answer::Error(error)) => unavailable(error.split(':').next().unwrap_or_default()),
        Err(CallError::NoResponders) => unavailable("rpc.no_responders"),
        Err(CallError::TimedOut) => unavailable("rpc.timed_out"),
        Err(CallError::Failed(_)) => unavailable("rpc.failed"),
    }
}

async fn scan_dependencies(
    state: &AppState,
    instance: &InstanceFacts,
    branch: Option<&str>,
) -> HostResult<orbit_proto::dependencies::Inventory> {
    outside_transaction()?;
    let request = orbit_proto::rpc::DependencyScan {
        instance_id: u64::try_from(instance.id)
            .map_err(|_| Refusal::new(500, "internal", "Invalid Instance ID."))?,
        production: instance.production,
        branch: branch.map(str::to_owned),
    };
    crate::operations::call(state, &instance.node, &request)
        .await
        .map_err(|error| {
            let (kind, detail) = error.split_once(": ").unwrap_or(("", ""));
            let (status, code) = match kind {
                "dependencies.lockfile_invalid" => (422, "dependencies.lockfile_invalid"),
                "dependencies.inventory_too_large" => (422, "dependencies.inventory_too_large"),
                "dependencies.checkout_unusable" => (409, "dependencies.checkout_unusable"),
                "instance.workspace_unavailable" => (409, "instance.workspace_unavailable"),
                "dependencies.lockfile_unreadable" => (502, "dependencies.lockfile_unreadable"),
                _ => {
                    return Refusal::new(
                        502,
                        "dependencies.agent_unavailable",
                        "The owning node could not scan the Instance workspace.",
                    );
                }
            };
            Refusal::new(status, code, detail.to_owned())
        })
}

/// The answer of the node with the identity `node_id` to one question that its Metrics answers, unless `fault` finds that it is none,
/// or why there is none. An agent that does not know the question yet refuses it, which is no answer either.
async fn metrics_answer<C: Call>(
    state: &AppState,
    node_id: &str,
    query: &C,
    fault: fn(&C::Reply, &C) -> Option<Reason>,
) -> HostResult<Result<C::Reply, Reason>> {
    outside_transaction()?;
    let gap = |reason| {
        tracing::warn!(kind = C::KIND, ?reason, "the Metrics node gave no answer");
        Ok(Err(reason))
    };
    let Some(node) = node_called(node_id).await? else {
        return gap(Reason::Unavailable);
    };
    let callee = Callee::find(state, &node).await.map_err(db_error)?;
    let Some(callee) = callee else {
        return gap(Reason::Unavailable);
    };
    let retry = crate::operations::call_retry_window(state, &node)
        .await
        .map_err(db_error)?;
    let wait = crate::operations::call_timeout(C::KIND);
    match callee.answer(state, query, wait, retry).await {
        Ok(Answer::Ok(reply)) => match fault(&reply, query) {
            None => Ok(Ok(reply)),
            Some(reason) => gap(reason),
        },
        Err(CallError::TimedOut) => gap(Reason::TimedOut),
        Ok(Answer::Error(_)) | Err(_) => gap(Reason::Unavailable),
    }
}

pub fn outside_transaction() -> HostResult<()> {
    if locks::in_transaction() {
        return Err(Refusal::new(
            500,
            "extension.transaction_open",
            "This Host call requires the SQLite transaction to finish first.",
        ));
    }
    Ok(())
}

/// Typed resources supplied by the Hub's composition layer.
pub trait Resources: Send + Sync + 'static {
    fn github_api(&self) -> Option<orbit_github_api::GitHubApi> {
        None
    }

    fn github_queue_access(&self, project: i64) -> BoxFuture<'_, HostResult<GitHubQueueAccess>>;

    fn refresh_github_queue_access(
        &self,
        project: i64,
    ) -> BoxFuture<'_, HostResult<GitHubQueueAccess>>;

    fn github_contents_access(
        &self,
        project: i64,
    ) -> BoxFuture<'_, HostResult<GitHubContentsAccess>>;

    fn github_review_evidence(
        &self,
        project: i64,
        repository_id: u64,
        head: orbit_proto::instance_check::Commit,
        checks: Vec<orbit_extension::ActionCheck>,
    ) -> BoxFuture<'_, HostResult<String>>;

    fn github_failed_attempt(
        &self,
        project: i64,
        repository_id: u64,
        head: orbit_proto::instance_check::Commit,
        run: u64,
        checks: Vec<orbit_extension::ci::FailedCheckRun>,
    ) -> BoxFuture<'_, HostResult<orbit_extension::ci::FailedAttempt>>;

    fn github_failure_history(
        &self,
        project: i64,
        repository_id: u64,
        query: orbit_extension::ci::FailureHistoryQuery,
    ) -> BoxFuture<'_, HostResult<orbit_extension::ci::FailureHistory>>;

    fn github_rerun_failed_jobs(
        &self,
        project: i64,
        repository_id: u64,
        rerun: orbit_extension::ci::FailedJobsRerun,
    ) -> BoxFuture<'_, HostResult<orbit_extension::ci::RerunOutcome>>;

    fn github_job_log_tail(
        &self,
        project: i64,
        repository_id: u64,
        job: u64,
        max_bytes: usize,
    ) -> BoxFuture<'_, HostResult<String>>;

    fn commit_is_ancestor<'a>(
        &'a self,
        project: i64,
        ancestor: &'a str,
        descendant: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<bool>>>;

    fn hub_release_projects(&self) -> BoxFuture<'_, HostResult<Vec<i64>>>;
    fn hub_release_rolled_out<'a>(
        &'a self,
        project: i64,
        commit: &'a str,
    ) -> BoxFuture<'a, HostResult<orbit_extension::HubReleaseRollout>>;

    fn github_runner_registration<'a>(
        &'a self,
        repository: &'a str,
    ) -> BoxFuture<'a, HostResult<Secret>>;

    fn github_runner<'a>(
        &'a self,
        repository: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<GitHubRunner>>>;

    fn github_runner_remove<'a>(
        &'a self,
        repository: &'a str,
        id: i64,
    ) -> BoxFuture<'a, HostResult<()>>;

    fn refresh_routes<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>>;

    fn project<'a>(&'a self, slug: &'a str) -> BoxFuture<'a, HostResult<Option<ProjectFacts>>>;

    fn project_by_id(&self, id: i64) -> BoxFuture<'_, HostResult<Option<ProjectFacts>>>;

    fn projects_by_id<'a>(&'a self, ids: &'a [i64])
    -> BoxFuture<'a, HostResult<Vec<ProjectFacts>>>;

    fn sync_task_head(
        &self,
        id: i64,
        delivered: Commit,
        published: Commit,
    ) -> BoxFuture<'_, HostResult<()>>;

    fn prepare_task_merge(
        &self,
        id: i64,
        round: orbit_proto::instance_check::MergeRound,
    ) -> BoxFuture<'_, HostResult<()>>;

    fn export_task_branch(&self, id: i64, commit: Commit) -> BoxFuture<'_, HostResult<Vec<u8>>>;

    fn preserve_task_branch(
        &self,
        id: i64,
        commit: Commit,
    ) -> BoxFuture<'_, HostResult<orbit_extension::TaskBranchBundle>>;

    fn push_task_branch(
        &self,
        id: i64,
        commit: Commit,
        expected_head: Option<Commit>,
        bundle: Vec<u8>,
    ) -> BoxFuture<'_, HostResult<()>>;

    fn prove_base_update(
        &self,
        project: i64,
        update: orbit_extension::task_merge::BaseUpdate,
    ) -> BoxFuture<'_, HostResult<orbit_extension::task_merge::BaseUpdateVerdict>>;

    fn ready_task_pull_request(
        &self,
        id: i64,
        review: orbit_extension::ReviewedPullRequest,
    ) -> BoxFuture<'_, HostResult<orbit_extension::PublishedPullRequest>>;

    fn check_linux_task_placement<'a>(
        &'a self,
        project: i64,
        name: &'a str,
        excluded: Option<&'a str>,
    ) -> BoxFuture<'a, HostResult<()>>;

    fn other_linux_task_node<'a>(
        &'a self,
        project: i64,
        node: &'a str,
    ) -> BoxFuture<'a, HostResult<bool>>;

    fn instance_clone(
        &self,
        clone: RestrictedClone,
    ) -> BoxFuture<'_, HostResult<(i64, OperationFacts)>>;

    fn instance_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<Option<OperationFacts>>>;

    fn instance_wake(&self, id: i64, files: Vec<AgentHomeFile>) -> BoxFuture<'_, HostResult<()>>;

    fn instance_sleep_frozen(&self, id: i64) -> BoxFuture<'_, HostResult<Option<OperationFacts>>>;

    fn process_create(&self, process: DockerProcess) -> BoxFuture<'_, HostResult<OperationFacts>>;

    fn docker_process_control(
        &self,
        id: i64,
        target: StartProcess,
    ) -> BoxFuture<'_, HostResult<OperationFacts>>;

    fn process_update_image(
        &self,
        id: i64,
        image: String,
    ) -> BoxFuture<'_, HostResult<OperationFacts>>;

    fn process_reconcile_docker(
        &self,
        id: i64,
        process: DockerProcess,
    ) -> BoxFuture<'_, HostResult<Option<OperationFacts>>>;

    fn process_reconcile_starts<'a>(
        &'a self,
        id: i64,
        process: &'a DockerProcess,
    ) -> BoxFuture<'a, HostResult<bool>>;

    fn process_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>>;

    fn route_create(&self, route: RouteCreate) -> BoxFuture<'_, HostResult<(i64, OperationFacts)>>;

    fn route_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>>;
}

/// Extension transactions through [`db::transaction`], so the lock map and [`outside_transaction`] see them. The
/// Hub binds it as `dyn Transactions` for `orbit_extension::transaction`, offline commands included.
#[derive(Debug, Clone, Copy, Default)]
pub struct HubTransactions;

impl Transactions for HubTransactions {
    fn transaction<'a>(
        &'a self,
        work: BoxFuture<'a, laravel::Result<()>>,
    ) -> BoxFuture<'a, laravel::Result<()>> {
        Box::pin(db::transaction(async move |_| work.await))
    }
}

impl<S: Resources> Transactions for HubHost<S> {
    fn transaction<'a>(
        &'a self,
        work: BoxFuture<'a, laravel::Result<()>>,
    ) -> BoxFuture<'a, laravel::Result<()>> {
        HubTransactions.transaction(work)
    }
}

impl<S: Resources> Host for HubHost<S> {
    fn database(&self) -> HostResult<Connection> {
        laravel::db::default_connection().map_err(db_error)
    }

    fn github_api(&self) -> Option<orbit_github_api::GitHubApi> {
        self.resources.github_api()
    }

    fn github_queue_access(&self, project: i64) -> BoxFuture<'_, HostResult<GitHubQueueAccess>> {
        self.resources.github_queue_access(project)
    }

    fn refresh_github_queue_access(
        &self,
        project: i64,
    ) -> BoxFuture<'_, HostResult<GitHubQueueAccess>> {
        self.resources.refresh_github_queue_access(project)
    }

    fn github_contents_access(
        &self,
        project: i64,
    ) -> BoxFuture<'_, HostResult<GitHubContentsAccess>> {
        self.resources.github_contents_access(project)
    }

    fn nats(&self) -> HostResult<async_nats::Client> {
        outside_transaction()?;
        Ok(self.state.nats.clone())
    }

    fn notify<'a>(
        &'a self,
        node: Option<&'a str>,
        notice: orbit_extension::Notice,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match node {
                Some(node) => self.state.bus_link.notify_node(node, notice).await,
                None => self.state.bus_link.notify_all(notice).await,
            }
        })
    }

    fn github_review_evidence(
        &self,
        project: i64,
        repository_id: u64,
        head: orbit_proto::instance_check::Commit,
        checks: Vec<orbit_extension::ActionCheck>,
    ) -> BoxFuture<'_, HostResult<String>> {
        self.resources
            .github_review_evidence(project, repository_id, head, checks)
    }
    fn github_failed_attempt(
        &self,
        project: i64,
        repository_id: u64,
        head: orbit_proto::instance_check::Commit,
        run: u64,
        checks: Vec<orbit_extension::ci::FailedCheckRun>,
    ) -> BoxFuture<'_, HostResult<orbit_extension::ci::FailedAttempt>> {
        self.resources
            .github_failed_attempt(project, repository_id, head, run, checks)
    }

    fn github_failure_history(
        &self,
        project: i64,
        repository_id: u64,
        query: orbit_extension::ci::FailureHistoryQuery,
    ) -> BoxFuture<'_, HostResult<orbit_extension::ci::FailureHistory>> {
        self.resources
            .github_failure_history(project, repository_id, query)
    }

    fn github_rerun_failed_jobs(
        &self,
        project: i64,
        repository_id: u64,
        rerun: orbit_extension::ci::FailedJobsRerun,
    ) -> BoxFuture<'_, HostResult<orbit_extension::ci::RerunOutcome>> {
        self.resources
            .github_rerun_failed_jobs(project, repository_id, rerun)
    }

    fn github_job_log_tail(
        &self,
        project: i64,
        repository_id: u64,
        job: u64,
        max_bytes: usize,
    ) -> BoxFuture<'_, HostResult<String>> {
        self.resources
            .github_job_log_tail(project, repository_id, job, max_bytes)
    }

    fn commit_is_ancestor<'a>(
        &'a self,
        project: i64,
        ancestor: &'a str,
        descendant: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<bool>>> {
        if ancestor == descendant {
            return Box::pin(async { Ok(Some(true)) });
        }
        self.resources
            .commit_is_ancestor(project, ancestor, descendant)
    }

    fn hub_release_projects(&self) -> BoxFuture<'_, HostResult<Vec<i64>>> {
        self.resources.hub_release_projects()
    }

    fn hub_release_rolled_out<'a>(
        &'a self,
        project: i64,
        commit: &'a str,
    ) -> BoxFuture<'a, HostResult<orbit_extension::HubReleaseRollout>> {
        self.resources.hub_release_rolled_out(project, commit)
    }

    fn recent_settled_deployments(
        &self,
    ) -> BoxFuture<'_, HostResult<Vec<orbit_extension::DeploymentSettled>>> {
        Box::pin(async {
            outside_transaction()?;
            db::deployments::recent_settled().await.map_err(db_error)
        })
    }

    fn deployed_instance(
        &self,
        id: i64,
    ) -> BoxFuture<'_, HostResult<Option<orbit_extension::InstanceDeployed>>> {
        Box::pin(async move {
            db::deployments::deployed_instance(id)
                .await
                .map_err(db_error)
        })
    }

    fn deployed_instances(
        &self,
    ) -> BoxFuture<'_, HostResult<Vec<orbit_extension::InstanceDeployed>>> {
        Box::pin(async {
            outside_transaction()?;
            db::deployments::deployed_instances()
                .await
                .map_err(db_error)
        })
    }

    fn production_releases(
        &self,
        project: i64,
    ) -> BoxFuture<'_, HostResult<orbit_extension::ProductionReleases>> {
        Box::pin(async move {
            db::deployments::production_releases(project)
                .await
                .map_err(db_error)
        })
    }

    fn github_runner_registration<'a>(
        &'a self,
        repository: &'a str,
    ) -> BoxFuture<'a, HostResult<Secret>> {
        self.resources.github_runner_registration(repository)
    }

    fn github_runner<'a>(
        &'a self,
        repository: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<GitHubRunner>>> {
        self.resources.github_runner(repository, name)
    }

    fn github_runner_remove<'a>(
        &'a self,
        repository: &'a str,
        id: i64,
    ) -> BoxFuture<'a, HostResult<()>> {
        self.resources.github_runner_remove(repository, id)
    }

    fn node_http_address(&self) -> Option<std::net::SocketAddr> {
        self.state.node_http_address
    }

    fn wireguard_caller(
        &self,
        address: std::net::IpAddr,
    ) -> BoxFuture<'_, HostResult<Option<orbit_extension::Caller>>> {
        Box::pin(async move {
            Ok(crate::access::wireguard_caller(address)
                .await
                .map_err(db_error)?
                .as_ref()
                .map(orbit_extension::Caller::from))
        })
    }

    fn hub_access<'a>(
        &'a self,
        caller: &'a orbit_extension::Caller,
    ) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async move {
            match caller.node() {
                Some(node) => crate::access::has_hub_authority(&self.state, node)
                    .await
                    .map_err(db_error),
                None => Ok(false),
            }
        })
    }

    fn private_route_tls<'a>(
        &'a self,
        node: &'a str,
    ) -> BoxFuture<'a, HostResult<PrivateRouteTls>> {
        Box::pin(async move {
            let unavailable = || {
                Refusal::conflict(
                    "route.private_tls_unavailable",
                    "The private Route has no trusted HTTPS listener.",
                )
            };
            let cluster = db::clusters::for_member(node).await.map_err(db_error)?;
            let target = cluster
                .as_ref()
                .and_then(db::clusters::Cluster::active_router)
                .unwrap_or(node);
            let target = db::get_node(target)
                .await
                .map_err(db_error)?
                .ok_or_else(unavailable)?;
            let address = target
                .wireguard_ip
                .as_deref()
                .and_then(|ip| crate::access::WireGuardNetwork::configured().address(ip))
                .ok_or_else(unavailable)?;
            let destination = (address, target.settings.caddy_https_port.unwrap_or(443)).into();
            let source = self.state.node_http_address.ok_or_else(unavailable)?.ip();
            #[cfg(any(test, feature = "test-fixtures"))]
            let (destination, source) = self
                .state
                .test_private_route_destination
                .get()
                .map_or((destination, source), |address| (*address, address.ip()));
            let certificate = db::pki::root_certificate()
                .await
                .map_err(db_error)?
                .ok_or_else(unavailable)?;
            Ok(PrivateRouteTls {
                destination,
                source,
                certificate,
            })
        })
    }

    fn refresh_routes<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        self.resources.refresh_routes(node)
    }

    fn subject_prefix(&self) -> &str {
        &self.state.subject_prefix
    }

    fn name_prefix(&self) -> &str {
        &self.state.name_prefix
    }

    fn domain_suffix(&self) -> &str {
        &self.state.domain_suffix
    }

    fn node<'a>(&'a self, name: &'a str) -> BoxFuture<'a, HostResult<Option<NodeFacts>>> {
        Box::pin(async move {
            let Some(node) = db::get_node(name).await.map_err(db_error)? else {
                return Ok(None);
            };
            Ok(self.node_facts(vec![node]).await?.pop())
        })
    }

    fn conn_environment_access<'a>(
        &'a self,
        environment: &'a str,
        consumer: Option<&'a str>,
    ) -> BoxFuture<'a, HostResult<ConnEnvironmentAccess>> {
        Box::pin(async move {
            let Some(serving) = db::conn::serving_node(environment)
                .await
                .map_err(db_error)?
            else {
                return Ok(ConnEnvironmentAccess::Missing);
            };
            if let Some(consumer) = consumer
                && !crate::access::allows(consumer, &serving)
                    .await
                    .map_err(db_error)?
            {
                return Ok(ConnEnvironmentAccess::Denied);
            }
            Ok(ConnEnvironmentAccess::Allowed)
        })
    }

    fn database_connection<'a>(
        &'a self,
        slug: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<DatabaseConnection>>> {
        Box::pin(async move {
            let Some(database) = databases::get_database(slug).await.map_err(db_error)? else {
                return Ok(None);
            };
            let server = databases::get_server_by_id(database.server_id)
                .await
                .map_err(db_error)?
                .ok_or_else(|| {
                    Refusal::new(
                        500,
                        "internal",
                        "The database connection's server is missing.",
                    )
                })?;
            let port = u16::try_from(server.port).map_err(|_| {
                Refusal::new(500, "internal", "The database server port is invalid.")
            })?;
            Ok(Some(DatabaseConnection {
                slug: database.slug,
                driver: database.driver,
                status: database.status,
                database: database.database,
                node: server.node,
                host: server.address,
                port,
                username: database.username,
                password: Secret::new(database.password.into_inner()),
            }))
        })
    }

    fn project<'a>(&'a self, slug: &'a str) -> BoxFuture<'a, HostResult<Option<ProjectFacts>>> {
        self.resources.project(slug)
    }

    fn project_by_id(&self, id: i64) -> BoxFuture<'_, HostResult<Option<ProjectFacts>>> {
        self.resources.project_by_id(id)
    }

    fn database_credentials(&self) -> BoxFuture<'_, HostResult<Vec<DatabaseCredential>>> {
        Box::pin(async {
            let rows = db::sql(
                "WITH sql_connections AS (
                    SELECT c.id, c.slug, c.driver, s.address, s.port, c.database, c.username, c.password
                    FROM database_connections c JOIN database_servers s ON s.id = c.server_id
                    WHERE c.status = 'active' AND c.driver IN ('pgsql', 'mysql')
                      AND s.address <> '' AND c.database <> ''
                )
                SELECT id, slug, driver, address, port, database, username, password, 0
                FROM sql_connections WHERE username <> ''
                UNION ALL
                SELECT c.id, c.slug, c.driver, c.address, c.port, c.database, u.username, u.password, 1
                FROM sql_connections c JOIN database_users u ON u.connection_id = c.id
                WHERE u.username <> '' AND u.username <> c.username
                ORDER BY 1, 9, 7",
            )
            .map_err(db_error)?
            .select()
            .await
            .map_err(db_error)?;
            let mut credentials = Vec::with_capacity(rows.len());
            for row in rows {
                let kind = if row.try_get::<bool>(8).map_err(db_error)? {
                    DatabaseCredentialKind::User
                } else {
                    DatabaseCredentialKind::Owner
                };
                credentials.extend(credential(&row, kind)?);
            }
            Ok(credentials)
        })
    }

    fn database_credential<'a>(
        &'a self,
        target: &'a DatabaseCredentialTarget,
    ) -> BoxFuture<'a, HostResult<Option<DatabaseCredential>>> {
        Box::pin(async move {
            // A connection being removed still owns its credentials until deletion commits.
            let (query, kind) = match target {
                DatabaseCredentialTarget::Owner { connection_id } => (
                    db::sql(
                        "SELECT c.id, c.slug, c.driver, s.address, s.port, c.database, c.username, c.password
                         FROM database_connections c JOIN database_servers s ON s.id = c.server_id
                         WHERE c.id = ?1 AND c.status IN ('active', 'removing') AND c.driver IN ('pgsql', 'mysql')
                           AND s.address <> '' AND c.database <> '' AND c.username <> ''",
                    )
                    .map_err(db_error)?
                    .bind(*connection_id),
                    DatabaseCredentialKind::Owner,
                ),
                DatabaseCredentialTarget::User { connection_id, username } => (
                    db::sql(
                        "SELECT c.id, c.slug, c.driver, s.address, s.port, c.database, u.username, u.password
                         FROM database_users u JOIN database_connections c ON c.id = u.connection_id
                         JOIN database_servers s ON s.id = c.server_id
                         WHERE u.connection_id = ?1 AND u.username = ?2 AND c.driver IN ('pgsql', 'mysql')
                           AND s.address <> '' AND c.database <> '' AND u.username <> '' AND u.username <> c.username",
                    )
                    .map_err(db_error)?
                    .bind(*connection_id)
                    .bind(username),
                    DatabaseCredentialKind::User,
                ),
                _ => return Ok(None),
            };
            let row = query.select_one().await.map_err(db_error)?;
            match row {
                Some(row) => credential(&row, kind),
                None => Ok(None),
            }
        })
    }

    fn task_page<'a>(&'a self, ask: &'a TaskPageAsk) -> BoxFuture<'a, HostResult<TaskPageFacts>> {
        Box::pin(async move {
            let environments = match &ask.consumer {
                Some(consumer) => {
                    crate::conn_relay::task_environments(&self.state, &ask.instances, consumer)
                        .await
                        .map_err(db_error)?
                }
                None => std::collections::HashMap::new(),
            };
            Ok(TaskPageFacts {
                instances: self.instance_facts(&ask.instances, &ask.reserved).await?,
                environments,
                running: db::still_running(&ask.operations)
                    .await
                    .map_err(db_error)?
                    .into_iter()
                    .collect(),
                projects: self.resources.projects_by_id(&ask.projects).await?,
                nodes: self.node_facts(Self::task_nodes().await?).await?,
                routes: routes::by_domains(&ask.domains)
                    .await
                    .map_err(db_error)?
                    .into_iter()
                    .map(route_facts)
                    .collect(),
            })
        })
    }

    fn instance(&self, id: i64) -> BoxFuture<'_, HostResult<Option<InstanceFacts>>> {
        Box::pin(async move { Ok(self.instance_facts(&[id], &[]).await?.pop()) })
    }

    fn instance_named<'a>(
        &'a self,
        project: i64,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<InstanceFacts>>> {
        Box::pin(async move {
            match instances::by_name(project, name).await.map_err(db_error)? {
                Some(instance) => self.instance(instance.id).await,
                None => Ok(None),
            }
        })
    }

    fn vm_create_refused(&self, id: i64) -> BoxFuture<'_, HostResult<bool>> {
        Box::pin(async move { instances::vm_create_refused(id).await.map_err(db_error) })
    }

    fn create_failure(
        &self,
        id: i64,
    ) -> BoxFuture<'_, HostResult<Option<orbit_extension::CreateFailure>>> {
        Box::pin(async move {
            let failure = db::create_failures::latest(id).await.map_err(db_error)?;
            Ok(failure.map(|failure| orbit_extension::CreateFailure {
                operation: failure.operation.id,
                node: failure.operation.node,
                cause: failure.cause,
                started_at: failure.operation.created_at,
            }))
        })
    }

    fn instance_dependencies<'a>(
        &'a self,
        instance: &'a InstanceFacts,
    ) -> BoxFuture<'a, HostResult<orbit_proto::dependencies::Inventory>> {
        Box::pin(scan_dependencies(&self.state, instance, None))
    }

    fn committed_dependencies<'a>(
        &'a self,
        instance: &'a InstanceFacts,
        branch: &'a str,
    ) -> BoxFuture<'a, HostResult<orbit_proto::dependencies::Inventory>> {
        Box::pin(scan_dependencies(&self.state, instance, Some(branch)))
    }

    fn task_environment(&self, id: i64) -> BoxFuture<'_, HostResult<Option<String>>> {
        Box::pin(crate::conn_relay::task_environment(&self.state, id))
    }

    fn task_turn(
        &self,
        call: orbit_proto::rpc::TaskTurn,
    ) -> BoxFuture<'_, HostResult<orbit_extension::AcceptedTaskTurn>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::conn_relay::turn(&self.state, &call).await
        })
    }

    fn task_owner_thread(
        &self,
        call: orbit_proto::rpc::TaskOwnerThread,
    ) -> BoxFuture<'_, HostResult<orbit_proto::rpc::TaskOwnerThreadReply>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::conn_relay::task_owner_thread(&self.state, call)
                .await
                .map_err(db_error)
        })
    }

    fn host_conn_environment_exists<'a>(
        &'a self,
        environment_id: &'a str,
    ) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async move {
            Ok(db::conn::node_env_by_environment(environment_id)
                .await
                .map_err(db_error)?
                .is_some())
        })
    }

    fn file_owner_thread<'a>(
        &'a self,
        environment_id: &'a str,
        thread_id: &'a str,
        project_id: i64,
        now: chrono::DateTime<chrono::Utc>,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            db::thread_filings::put(environment_id, thread_id, project_id, now)
                .await
                .map_err(db_error)?;
            Ok(())
        })
    }

    fn task_deliver(
        &self,
        event: orbit_proto::conn::TaskDelivery,
    ) -> BoxFuture<'_, HostResult<orbit_proto::rpc::TaskDeliverReply>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::conn_relay::task_deliver(&self.state, event)
                .await
                .map_err(db_error)
        })
    }

    fn instance_check(
        &self,
        id: i64,
        candidate_commit: Commit,
        commands: orbit_extension::CheckCommands,
        merge_round: Option<orbit_proto::instance_check::MergeRound>,
        order_operation: Option<Uuid>,
    ) -> BoxFuture<'_, HostResult<Checked>> {
        let orbit_extension::CheckCommands {
            project: command,
            objectives,
        } = commands;
        Box::pin(async move {
            outside_transaction()?;
            let unavailable = || {
                Refusal::conflict(
                    "instance.check_unavailable",
                    "The check needs an active restricted Instance.",
                )
            };
            let (instance, project) = crate::operations::instances::load(id)
                .await
                .map_err(|_| unavailable())?;
            if instance.is_production()
                || instance.status != instances::status::ACTIVE
                || instance.power != instances::power::AWAKE
                || !instances::restricted_guest(id).await.map_err(db_error)?
            {
                return Err(unavailable());
            }
            crate::operations::require_online(&self.state, &instance.node)
                .await
                .map_err(operation_refusal)?;
            let macos = db::get_node(&instance.node)
                .await
                .map_err(db_error)?
                .is_some_and(|node| node.platform == "macos");
            let application = check_folder(
                macos,
                command.as_deref(),
                crate::operations::instances::application(&instance, &project),
            );
            let check = Check {
                instance_id: u64::try_from(id).map_err(|_| unavailable())?,
                candidate_commit,
                application,
                command,
                objectives,
                merge_round,
                branch: instance.branch.clone(),
            };
            let kind = orbit_proto::action::INSTANCE_CHECK;
            let output = match order_operation {
                // The interrupted Operation's order again: the node's journal answers it, or waits for the run in progress.
                Some(operation) => {
                    crate::operations::send_order(
                        &self.state,
                        &instance.node,
                        kind,
                        serde_json::json!(check),
                        crate::operations::first_order_id(operation, kind),
                    )
                    .await
                }
                None => {
                    crate::operations::send_action(
                        &self.state,
                        &instance.node,
                        kind,
                        serde_json::json!(check),
                    )
                    .await
                }
            }
            .map_err(operation_refusal)?;
            let invalid = || {
                Refusal::new(
                    502,
                    "instance.check_reply_invalid",
                    "Invalid check result (node agent too old or answer incomplete).",
                )
            };
            let checked: Checked = serde_json::from_value(output).map_err(|_| invalid())?;
            Ok(checked)
        })
    }

    fn prepare_task_merge(
        &self,
        id: i64,
        round: orbit_proto::instance_check::MergeRound,
    ) -> BoxFuture<'_, HostResult<()>> {
        self.resources.prepare_task_merge(id, round)
    }

    fn sync_task_head(
        &self,
        id: i64,
        delivered: Commit,
        published: Commit,
    ) -> BoxFuture<'_, HostResult<()>> {
        self.resources.sync_task_head(id, delivered, published)
    }

    fn task_metrics<'a>(
        &'a self,
        environment_id: &'a str,
        call: orbit_proto::rpc::TaskMetrics,
    ) -> BoxFuture<'a, HostResult<orbit_proto::rpc::TaskMetricsReply>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::conn_relay::metrics(&self.state, environment_id, &call).await
        })
    }

    fn task_history<'a>(
        &'a self,
        environment_id: &'a str,
        call: orbit_proto::rpc::TaskHistory,
    ) -> BoxFuture<'a, HostResult<orbit_proto::rpc::TaskHistoryReply>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::conn_relay::history(&self.state, environment_id, &call).await
        })
    }

    fn task_receipt(
        &self,
        call: orbit_proto::rpc::TaskReceipt,
    ) -> BoxFuture<'_, HostResult<orbit_proto::conn::ReceiptFile>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::conn_relay::receipt(&self.state, &call).await
        })
    }

    fn task_work(
        &self,
        call: orbit_proto::rpc::TaskWork,
    ) -> BoxFuture<'_, HostResult<orbit_proto::conn::Work>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::conn_relay::work(&self.state, &call).await
        })
    }

    fn task_turn_status<'a>(
        &'a self,
        instance_id: i64,
        environment_id: &'a str,
        thread_id: &'a str,
        run_id: &'a str,
        base_commit: Option<&'a str>,
    ) -> BoxFuture<'a, HostResult<TaskTurnStatus>> {
        Box::pin(task_turn_status(
            &self.state,
            instance_id,
            environment_id,
            thread_id,
            run_id,
            base_commit,
        ))
    }

    fn wake_task_slots(&self, instance: i64) -> BoxFuture<'_, HostResult<TaskSlots>> {
        Box::pin(async move { wake_task_slots(instance).await })
    }

    fn mac_task_nodes(&self) -> BoxFuture<'_, HostResult<Vec<NodeFacts>>> {
        Box::pin(async move {
            let mut nodes = Self::task_nodes().await?;
            nodes.retain(|node| node.platform == "macos");
            self.node_facts(nodes).await
        })
    }

    fn linux_task_nodes(&self) -> BoxFuture<'_, HostResult<Vec<LinuxTaskNode>>> {
        Box::pin(async move {
            let nodes = Self::task_nodes().await?;
            let mut result = Vec::new();
            for node in nodes {
                if !node.agent
                    || node.platform != "linux"
                    || !node
                        .roles
                        .iter()
                        .any(|role| role.role == "app-dev" && role.status == "active")
                {
                    continue;
                }
                result.push(LinuxTaskNode {
                    name: node.name,
                    task_instances: node.settings.task_instances,
                });
            }
            Ok(result)
        })
    }

    fn export_task_branch(&self, id: i64, commit: Commit) -> BoxFuture<'_, HostResult<Vec<u8>>> {
        self.resources.export_task_branch(id, commit)
    }

    fn preserve_task_branch(
        &self,
        id: i64,
        commit: Commit,
    ) -> BoxFuture<'_, HostResult<orbit_extension::TaskBranchBundle>> {
        self.resources.preserve_task_branch(id, commit)
    }

    fn push_task_branch(
        &self,
        id: i64,
        commit: Commit,
        expected_head: Option<Commit>,
        bundle: Vec<u8>,
    ) -> BoxFuture<'_, HostResult<()>> {
        self.resources
            .push_task_branch(id, commit, expected_head, bundle)
    }

    fn prove_base_update(
        &self,
        project: i64,
        update: orbit_extension::task_merge::BaseUpdate,
    ) -> BoxFuture<'_, HostResult<orbit_extension::task_merge::BaseUpdateVerdict>> {
        self.resources.prove_base_update(project, update)
    }

    fn ready_task_pull_request(
        &self,
        id: i64,
        review: orbit_extension::ReviewedPullRequest,
    ) -> BoxFuture<'_, HostResult<orbit_extension::PublishedPullRequest>> {
        self.resources.ready_task_pull_request(id, review)
    }

    fn restricted_instance<'a>(
        &'a self,
        project: i64,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<i64>>> {
        Box::pin(async move {
            let Some(instance) = instances::by_name(project, name).await.map_err(db_error)? else {
                return Ok(None);
            };
            let restricted = instances::restricted_guest(instance.id)
                .await
                .map_err(db_error)?;
            Ok(restricted.then_some(instance.id))
        })
    }

    fn check_linux_task_placement<'a>(
        &'a self,
        project: i64,
        name: &'a str,
        excluded: Option<&'a str>,
    ) -> BoxFuture<'a, HostResult<()>> {
        self.resources
            .check_linux_task_placement(project, name, excluded)
    }

    fn other_linux_task_node<'a>(
        &'a self,
        project: i64,
        node: &'a str,
    ) -> BoxFuture<'a, HostResult<bool>> {
        self.resources.other_linux_task_node(project, node)
    }

    fn instance_clone(
        &self,
        clone: RestrictedClone,
    ) -> BoxFuture<'_, HostResult<(i64, OperationFacts)>> {
        self.resources.instance_clone(clone)
    }

    fn instance_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<Option<OperationFacts>>> {
        self.resources.instance_destroy(id)
    }

    fn instance_wake(&self, id: i64, files: Vec<AgentHomeFile>) -> BoxFuture<'_, HostResult<()>> {
        self.resources.instance_wake(id, files)
    }

    fn instance_sleep_frozen(&self, id: i64) -> BoxFuture<'_, HostResult<Option<OperationFacts>>> {
        self.resources.instance_sleep_frozen(id)
    }

    fn process<'a>(
        &'a self,
        node: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<ProcessFacts>>> {
        Box::pin(async move {
            let owner = processes::Owner::Node(node.to_owned());
            Ok(processes::find_by_name(&owner, name)
                .await
                .map_err(db_error)?
                .map(|p| ProcessFacts {
                    id: p.id,
                    node: p.node,
                    name: p.name,
                    status: p.status,
                    runtime_status: p.runtime_status,
                    arguments: p
                        .spec
                        .get("startup")
                        .and_then(|startup| startup["command"].as_array())
                        .into_iter()
                        .flatten()
                        .filter_map(|argument| argument.as_str().map(str::to_owned))
                        .collect(),
                }))
        })
    }

    fn process_create(&self, process: DockerProcess) -> BoxFuture<'_, HostResult<OperationFacts>> {
        self.resources.process_create(process)
    }

    fn docker_process_control(
        &self,
        id: i64,
        target: StartProcess,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        self.resources.docker_process_control(id, target)
    }

    fn process_update_image(
        &self,
        id: i64,
        image: String,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        self.resources.process_update_image(id, image)
    }

    fn process_reconcile_docker(
        &self,
        id: i64,
        process: DockerProcess,
    ) -> BoxFuture<'_, HostResult<Option<OperationFacts>>> {
        self.resources.process_reconcile_docker(id, process)
    }

    fn process_reconcile_starts<'a>(
        &'a self,
        id: i64,
        process: &'a DockerProcess,
    ) -> BoxFuture<'a, HostResult<bool>> {
        self.resources.process_reconcile_starts(id, process)
    }

    fn process_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>> {
        self.resources.process_destroy(id)
    }

    fn docker_process_state<'a>(
        &'a self,
        process: &'a ProcessFacts,
    ) -> BoxFuture<'a, HostResult<Option<String>>> {
        Box::pin(async move {
            outside_transaction()?;
            let call = orbit_proto::rpc::DockerProcessState {
                id: process.id.unsigned_abs(),
                name: process.name.clone(),
            };
            crate::operations::call(&self.state, &process.node, &call)
                .await
                .map_err(|_| {
                    Refusal::new(
                        503,
                        "process.runtime_unavailable",
                        "Docker state is unavailable.",
                    )
                })
        })
    }

    fn docker_available<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::operations::call(&self.state, node, &orbit_proto::rpc::DockerAvailable)
                .await
                .map_err(|error| {
                    let code = if error.contains("rpc.unknown") {
                        "metrics.agent_upgrade_required"
                    } else {
                        "metrics.exporter_action_failed"
                    };
                    Refusal::conflict(code, orbit_redact::redact_credentials(&error))
                })
        })
    }

    fn open_node_exposures(
        &self,
        exposures: Vec<orbit_extension::NodeExposure>,
    ) -> BoxFuture<'_, HostResult<orbit_extension::OpenPorts>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::firewall::paths::open_extension(&self.state, &exposures)
                .await
                .map(orbit_extension::OpenPorts::new)
                .map_err(path_refusal)
        })
    }

    fn keep_node_exposures(
        &self,
        exposures: Vec<orbit_extension::NodeExposure>,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::firewall::paths::keep_extension(&self.state, &exposures)
                .await
                .map_err(path_refusal)
        })
    }

    fn metrics_exporter_converge<'a>(
        &'a self,
        node: &'a str,
        input: ExporterConverge,
    ) -> BoxFuture<'a, HostResult<ExporterConverged>> {
        Box::pin(async move {
            let _admission = crate::firewall::paths::before_extension_order(&self.state, node)
                .await
                .map_err(path_refusal)?;
            let result = self
                .metrics_order(
                    node,
                    orbit_proto::action::METRICS_EXPORTER_CONVERGE,
                    serde_json::json!(input),
                )
                .await?;
            serde_json::from_value(result).map_err(|_| {
                Refusal::conflict(
                    "metrics.exporter_action_failed",
                    "The agent sent an invalid exporter receipt.",
                )
            })
        })
    }

    fn metrics_exporter_remove<'a>(
        &'a self,
        node: &'a str,
        unit: orbit_extension::ExporterUnit,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            // On macOS Orbit runs a job of its own beside whatever ran before, so there is nothing to give back.
            let linux = db::get_node(node)
                .await
                .map_err(db_error)?
                .is_some_and(|node| node.platform == "linux");
            let params = if unit == orbit_extension::ExporterUnit::GiveBack && linux {
                serde_json::json!({"give_back": true})
            } else {
                serde_json::json!({})
            };
            self.metrics_order(node, orbit_proto::action::METRICS_EXPORTER_REMOVE, params)
                .await?;
            Ok(())
        })
    }

    fn metrics_cadvisor_converge<'a>(
        &'a self,
        node: &'a str,
        input: orbit_extension::CadvisorConverge,
    ) -> BoxFuture<'a, HostResult<Result<(), Refusal>>> {
        Box::pin(async move {
            let kind = orbit_proto::action::METRICS_CADVISOR_CONVERGE;
            let receipt = self
                .metrics_receipt(node, kind, serde_json::json!(input))
                .await?;
            let answer = receipt.into_result().map(drop);
            Ok(answer.map_err(|error| metrics_refusal(&error)))
        })
    }

    fn metrics_cadvisor_remove<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            self.metrics_order(
                node,
                orbit_proto::action::METRICS_CADVISOR_REMOVE,
                serde_json::json!({}),
            )
            .await?;
            Ok(())
        })
    }

    fn metrics_caddy_configure<'a>(
        &'a self,
        node: &'a str,
        listener: Option<CaddyMetricsListener>,
    ) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async move {
            let result = self
                .metrics_order(
                    node,
                    orbit_proto::action::METRICS_CADDY_CONFIGURE,
                    serde_json::json!({"caddy_metrics": listener}),
                )
                .await?;
            result["caddy_metrics_configured"].as_bool().ok_or_else(|| {
                Refusal::conflict(
                    "metrics.exporter_action_failed",
                    "The agent sent an invalid Caddy metrics receipt.",
                )
            })
        })
    }

    fn metrics_caddy_targets<'a>(
        &'a self,
        node: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<CaddyMetricsTargets>>> {
        Box::pin(async move {
            outside_transaction()?;
            crate::operations::call(&self.state, node, &orbit_proto::rpc::CaddyMetricsDiscovery)
                .await
                .map_err(|_| {
                    Refusal::new(
                        503,
                        "metrics.discovery_unavailable",
                        "The node's Caddy metrics paths are unavailable.",
                    )
                })
        })
    }

    fn dashboard_access<'a>(
        &'a self,
        caller: &'a orbit_extension::Caller,
        scope: Scope,
    ) -> BoxFuture<'a, HostResult<Option<Access>>> {
        Box::pin(async move {
            // The caller is its ID. The name it came with can be another node's by now.
            let Some(consumer) = caller.node_id().and_then(|id| id.parse::<NodeId>().ok()) else {
                return Ok(None);
            };
            let Some(name) = db::node_ids::name(consumer).await.map_err(db_error)? else {
                return Ok(None);
            };
            let reach = match scope {
                Scope::Project { id } => {
                    let allowed = self.project_by_id(id).await?.is_some()
                        && crate::access::allows_project(&self.state, &name, id)
                            .await
                            .map_err(db_error)?;
                    allowed.then(|| Reach {
                        projects: vec![id],
                        ..Reach::default()
                    })
                }
                Scope::Node { id } => match id.to_string().parse::<NodeId>() {
                    Ok(serving)
                        if reaches_node(&self.state, consumer, &name, serving)
                            .await
                            .map_err(db_error)? =>
                    {
                        let machine = db::access::machine(serving).await.map_err(db_error)?;
                        machine.map(|machine| Reach {
                            machines: vec![machine],
                            ..Reach::default()
                        })
                    }
                    _ => None,
                },
                Scope::Granted => {
                    let fleet = crate::access::has_hub_authority(&self.state, &name)
                        .await
                        .map_err(db_error)?;
                    let reach = db::access::reach(consumer, fleet).await;
                    Some(reach.map_err(db_error)?)
                }
            };
            let Some(reach) = reach else {
                return Ok(None);
            };
            let epoch = db::counters::epoch().await.map_err(db_error)?;
            Ok(Some(Access { epoch, reach }))
        })
    }

    fn metrics_dashboard<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a Query,
    ) -> BoxFuture<'a, HostResult<Reply>> {
        Box::pin(async move {
            let answer = metrics_answer(&self.state, node_id, query, Reply::fault).await?;
            Ok(answer.unwrap_or_else(|reason| Reply::gap(query, reason)))
        })
    }

    fn metrics_routes<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a routes_insight::Query,
    ) -> BoxFuture<'a, HostResult<routes_insight::Reply>> {
        Box::pin(async move {
            let fault = routes_insight::Reply::fault;
            let answer = metrics_answer(&self.state, node_id, query, fault).await?;
            Ok(answer.unwrap_or_else(|reason| routes_insight::Reply::gap(query, reason)))
        })
    }

    fn metrics_runs<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a runs::Query,
    ) -> BoxFuture<'a, HostResult<runs::Reply>> {
        Box::pin(async move {
            let answer = metrics_answer(&self.state, node_id, query, runs::Reply::fault).await?;
            Ok(answer.unwrap_or_else(|reason| runs::Reply::gap(query, reason)))
        })
    }

    fn metrics_databases<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a databases_insight::Query,
    ) -> BoxFuture<'a, HostResult<databases_insight::Reply>> {
        Box::pin(async move {
            let fault = databases_insight::Reply::fault;
            let answer = metrics_answer(&self.state, node_id, query, fault).await?;
            Ok(answer.unwrap_or_else(|reason| databases_insight::Reply::gap(query, reason)))
        })
    }

    fn metrics_processes<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a processes_insight::Query,
    ) -> BoxFuture<'a, HostResult<processes_insight::Reply>> {
        Box::pin(async move {
            let fault = processes_insight::Reply::fault;
            let answer = metrics_answer(&self.state, node_id, query, fault).await?;
            Ok(answer.unwrap_or_else(|reason| processes_insight::Reply::gap(query, reason)))
        })
    }

    fn metrics_task_facts<'a>(
        &'a self,
        node_id: &'a str,
        call: &'a FactsCall,
    ) -> BoxFuture<'a, HostResult<Cursor>> {
        Box::pin(task_insights(&self.state, node_id, call))
    }

    fn metrics_task_report<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a orbit_proto::task_insights::Query,
    ) -> BoxFuture<'a, HostResult<orbit_proto::task_insights::Reply>> {
        Box::pin(task_insights(&self.state, node_id, query))
    }

    fn metrics_task_rolling<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a orbit_proto::task_insights::RollingQuery,
    ) -> BoxFuture<'a, HostResult<orbit_proto::task_insights::RollingReply>> {
        Box::pin(task_insights(&self.state, node_id, query))
    }

    fn metrics_advisories<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a orbit_proto::advisories::Query,
    ) -> BoxFuture<'a, HostResult<orbit_proto::advisories::Reply>> {
        Box::pin(advisories(&self.state, node_id, query))
    }

    fn metrics_advisories_assess<'a>(
        &'a self,
        node_id: &'a str,
        call: &'a orbit_proto::advisories::Assess,
    ) -> BoxFuture<'a, HostResult<orbit_proto::advisories::Assessment>> {
        Box::pin(advisories(&self.state, node_id, call))
    }

    fn package_observations(&self) -> BoxFuture<'_, HostResult<Vec<(String, String)>>> {
        Box::pin(async { db::tools::observed::revisions().await.map_err(db_error) })
    }

    fn observed_packages<'a>(
        &'a self,
        node_id: &'a str,
    ) -> BoxFuture<'a, HostResult<Vec<orbit_extension::ObservedPackage>>> {
        Box::pin(async move {
            let packages = db::tools::observed::packages(Some(node_id), None);
            packages.await.map_err(db_error)
        })
    }

    fn observed_package(
        &self,
        id: i64,
    ) -> BoxFuture<'_, HostResult<Option<orbit_extension::ObservedPackage>>> {
        Box::pin(async move {
            let packages = db::tools::observed::packages(None, Some(id));
            Ok(packages.await.map_err(db_error)?.pop())
        })
    }

    fn instance_reach(
        &self,
        id: i64,
    ) -> BoxFuture<'_, HostResult<Option<orbit_extension::InstanceReach>>> {
        Box::pin(async move {
            // Every fact is of one state of the records.
            let read = db::transaction(async |_| {
                let Some(instance) = db::instances::get(id).await? else {
                    return Ok(None);
                };
                Ok(Some((instance, routes::public_reach(id).await?)))
            });
            let Some((instance, reach)) = read.await.map_err(db_error)? else {
                return Ok(None);
            };
            let routes = reach.routes.into_iter();
            Ok(Some(orbit_extension::InstanceReach {
                production: instance.is_production(),
                running: instance.status == db::instances::status::ACTIVE
                    && instance.power == db::instances::power::AWAKE,
                live_commit: instance.release_live,
                routes: routes
                    .map(|(route_id, domain, via)| orbit_extension::PublicRoute {
                        route_id,
                        domain,
                        via: match via {
                            routes::TargetRoute::Direct => "direct",
                            routes::TargetRoute::PublicProxy => "public_proxy",
                        },
                    })
                    .collect(),
                ambiguous: reach.ambiguous,
            }))
        })
    }

    fn metrics_advisories_refresh<'a>(
        &'a self,
        node_id: &'a str,
    ) -> BoxFuture<'a, HostResult<Vec<orbit_proto::advisories::Feed>>> {
        Box::pin(async move {
            let call = orbit_proto::advisories::Refresh {};
            advisories(&self.state, node_id, &call).await
        })
    }

    fn web_instances<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<Vec<i64>>> {
        Box::pin(async move {
            instances::metrics_web_instances(node)
                .await
                .map_err(db_error)
        })
    }

    fn route<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, HostResult<Option<RouteFacts>>> {
        Box::pin(async move {
            Ok(routes::by_domain(domain)
                .await
                .map_err(db_error)?
                .map(route_facts))
        })
    }

    fn instance_public_proxies(&self, instance: i64) -> BoxFuture<'_, HostResult<Vec<RouteFacts>>> {
        Box::pin(async move {
            let mut domains: Vec<String> = instances::get(instance)
                .await
                .map_err(db_error)?
                .and_then(|i| i.domain)
                .into_iter()
                .collect();
            for route in routes::for_instance(instance).await.map_err(db_error)? {
                if route.status == "active" && !domains.contains(&route.domain) {
                    domains.push(route.domain);
                }
            }
            Ok(routes::public_proxies_to(&domains)
                .await
                .map_err(db_error)?
                .into_iter()
                .map(route_facts)
                .collect())
        })
    }

    fn route_create(&self, route: RouteCreate) -> BoxFuture<'_, HostResult<(i64, OperationFacts)>> {
        self.resources.route_create(route)
    }

    fn route_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>> {
        self.resources.route_destroy(id)
    }

    fn operation(&self, id: Uuid) -> BoxFuture<'_, HostResult<Option<OperationFacts>>> {
        Box::pin(async move {
            Ok(db::get_operation(id)
                .await
                .map_err(db_error)?
                .map(operation_facts))
        })
    }

    fn start_operation_with_input(
        &self,
        kind: &'static str,
        input: serde_json::Value,
        lock: HostLock,
        job: BoxFuture<'static, HostResult<OperationOutput>>,
    ) -> BoxFuture<'_, HostResult<axum::response::Response>> {
        Box::pin(async move {
            outside_transaction()?;
            let node = crate::access::hub_node(&self.state)
                .await
                .map_err(db_error)?
                .ok_or_else(|| {
                    Refusal::conflict("hub.not_adopted", "The Hub has no serving node.")
                })?;
            let op = crate::operations::record(&node, kind, input)
                .await
                .map_err(db_error)?;
            crate::operations::run_local(&self.state, op.clone(), extension_job(job), lock);
            Ok(api::accepted(op))
        })
    }

    fn start_admitted_operation_with_input(
        &self,
        kind: &'static str,
        input: serde_json::Value,
        lock: HostLock,
        admit: orbit_extension::AdmitOperation,
        job: BoxFuture<'static, HostResult<OperationOutput>>,
    ) -> BoxFuture<'_, HostResult<axum::response::Response>> {
        Box::pin(async move {
            outside_transaction()?;
            let node = crate::access::hub_node(&self.state)
                .await
                .map_err(db_error)?
                .ok_or_else(|| {
                    Refusal::conflict("hub.not_adopted", "The Hub has no serving node.")
                })?;
            let op = crate::operations::record(&node, kind, input)
                .await
                .map_err(db_error)?;
            if let Err(refusal) = admit(op.id).await {
                let settled = refusal.clone();
                crate::operations::run_local(
                    &self.state,
                    op,
                    extension_job(async move { Err(settled) }),
                    lock,
                );
                return Err(refusal);
            }
            crate::operations::run_local(&self.state, op.clone(), extension_job(job), lock);
            Ok(api::accepted(op))
        })
    }

    fn accepted_operation(
        &self,
        id: Uuid,
    ) -> BoxFuture<'_, HostResult<Option<axum::response::Response>>> {
        Box::pin(async move {
            Ok(db::get_operation(id)
                .await
                .map_err(db_error)?
                .map(api::accepted))
        })
    }

    fn start_internal_operation_with_input(
        &self,
        kind: &'static str,
        input: serde_json::Value,
        lock: HostLock,
        job: BoxFuture<'static, HostResult<OperationOutput>>,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            outside_transaction()?;
            let node = crate::access::hub_node(&self.state)
                .await
                .map_err(db_error)?
                .ok_or_else(|| {
                    Refusal::conflict("hub.not_adopted", "The Hub has no serving node.")
                })?;
            let op = crate::operations::record(&node, kind, input)
                .await
                .map_err(db_error)?;
            crate::operations::run_internal(&self.state, op.clone(), extension_job(job), lock);
            Ok(operation_facts(op))
        })
    }

    fn start_admitted_internal_operation_with_input(
        &self,
        kind: &'static str,
        input: serde_json::Value,
        lock: HostLock,
        admit: orbit_extension::AdmitOperation,
        job: BoxFuture<'static, HostResult<OperationOutput>>,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            outside_transaction()?;
            let node = crate::access::hub_node(&self.state)
                .await
                .map_err(db_error)?
                .ok_or_else(|| {
                    Refusal::conflict("hub.not_adopted", "The Hub has no serving node.")
                })?;
            // One transaction records the Operation, a keyed request's Idempotency-Key receipt and the work `admit`
            // writes for it; the job is dispatched only after that commit. When `admit` refuses, all of it rolls back:
            // no Operation, no receipt, nothing dispatched, so the same key and request start once on a retry.
            let mut recorded = None;
            let admitted = api::transaction(async || {
                let op = crate::operations::record(&node, kind, input).await?;
                recorded = Some(op.id);
                admit(op.id).await?;
                Ok(op)
            })
            .await;
            let op = match admitted {
                Ok(op) => op,
                Err(error) => {
                    if let Some(id) = recorded {
                        crate::db::idempotency::rolled_back(id);
                    }
                    return Err(error.into());
                }
            };
            crate::operations::run_internal(&self.state, op.clone(), extension_job(job), lock);
            Ok(operation_facts(op))
        })
    }

    fn cancel_operation(&self, id: Uuid) {
        self.state.operation_runs.request(id);
    }

    fn commit_project_operation<'a>(
        &'a self,
        kind: &'static str,
        project: i64,
        commit: BoxFuture<'a, HostResult<bool>>,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            outside_transaction()?;
            let started = chrono::Utc::now();
            api::transaction(async || {
                if commit.await? {
                    let node = crate::access::hub_node(&self.state).await?.ok_or_else(|| {
                        Refusal::conflict("hub.not_adopted", "The Hub has no serving node.")
                    })?;
                    db::insert_operation(&db::Operation {
                        id: Uuid::new_v4(),
                        node,
                        kind: kind.into(),
                        input: serde_json::json!({"project_id": project}),
                        status: db::Status::Succeeded,
                        result: None,
                        error: None,
                        error_code: None,
                        created_at: started,
                        finished_at: Some(chrono::Utc::now()),
                    })
                    .await?;
                }
                Ok(())
            })
            .await
            .map_err(Into::into)
        })
    }

    fn wait_operation(
        &self,
        id: Uuid,
        timeout: Duration,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            outside_transaction()?;
            Ok(operation_facts(
                crate::operations::wait_settled(&self.state, id, timeout).await?,
            ))
        })
    }

    fn try_lock(&self, extension: &'static str, key: &str) -> HostResult<HostLock> {
        let key = Key::new(ResourceKind::Extension(extension), key);
        self.state
            .locks
            .try_claim([key])
            .map(HostLock::new)
            .map_err(|_| {
                Refusal::conflict(
                    "extension.busy",
                    "Another request holds this extension resource.",
                )
            })
    }

    fn lock<'a>(
        &'a self,
        extension: &'static str,
        key: &str,
    ) -> BoxFuture<'a, HostResult<HostLock>> {
        let key = Key::new(ResourceKind::Extension(extension), key);
        Box::pin(async move {
            outside_transaction()?;
            let claim = crate::operations::cancel::wait(async {
                Ok(self
                    .state
                    .locks
                    .claim([key], None)
                    .await
                    .expect("an untimed extension claim waits until free"))
            })
            .await
            .map_err(operation_refusal)?;
            Ok(HostLock::new(claim))
        })
    }

    fn extension_enabled<'a>(&'a self, slug: &'a str) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async move { db::extensions::is_enabled(slug).await.map_err(db_error) })
    }

    fn enabled_dependents<'a>(&'a self, slug: &'a str) -> BoxFuture<'a, HostResult<Vec<String>>> {
        Box::pin(async move {
            let enabled = db::extensions::enabled().await.map_err(db_error)?;
            Ok(crate::extensions::registry()
                .iter()
                .filter(|extension| {
                    extension.dependencies().contains(&slug)
                        && enabled.iter().any(|e| e == extension.slug())
                })
                .map(|extension| extension.slug().to_owned())
                .collect())
        })
    }

    fn publish_live(&self, event: PendingEvent) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(realtime::publish_extension(event))
    }

    fn purge_archived_annotations<'a>(
        &'a self,
        task_ids: &'a [i64],
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            db::annotations::purge_archived(task_ids, chrono::Utc::now())
                .await
                .map_err(db_error)?;
            Ok(())
        })
    }

    fn drain_annotation_purge(&self) -> BoxFuture<'_, HostResult<usize>> {
        Box::pin(async move {
            outside_transaction()?;
            self.state
                .screenshots
                .drain_purged()
                .await
                .map_err(db_error)
        })
    }

    fn task_ended(&self, task: i64, end: TaskEnd) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            db::schedules::finish_task_run(task, end, chrono::Utc::now())
                .await
                .map_err(db_error)
        })
    }

    fn count_ended_task<'a>(&'a self, ended: &'a EndedTask) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move { db::counters::count_task(ended).await.map_err(db_error) })
    }

    fn count_delivered_merge(
        &self,
        project: i64,
        delay: std::time::Duration,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            db::counters::count_delivery(project, delay)
                .await
                .map_err(db_error)
        })
    }

    fn count_task_merge(
        &self,
        project: i64,
        cycle_ms: Option<u64>,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            db::counters::count_merge(project, cycle_ms)
                .await
                .map_err(db_error)
        })
    }

    fn count_task_review(
        &self,
        project: i64,
        verdict: ReviewVerdict,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            db::counters::count_review(project, verdict)
                .await
                .map_err(db_error)
        })
    }

    fn expect_task_models<'a>(&'a self, models: &'a [ModelLabel]) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move { db::counters::expect_models(models).await.map_err(db_error) })
    }

    fn event_counters(&self) -> BoxFuture<'_, HostResult<EventCounters>> {
        Box::pin(async move { db::counters::read().await.map_err(db_error) })
    }

    fn bus_metrics(&self, inspect_timeout: Duration) -> BoxFuture<'_, BusMetrics> {
        Box::pin(self.state.bus_link.metrics(inspect_timeout))
    }
}

#[cfg(test)]
mod tests {
    use orbit_proto::{
        conn::{CostSource, LineDiff, Tokens, Usage},
        rpc::TaskMetricsReply,
    };

    use super::*;

    fn sample_usage(thread: &str) -> Usage {
        Usage {
            thread_id: thread.into(),
            totals: Tokens {
                input_tokens: 100,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 20,
                reasoning_tokens: 0,
                other_input_tokens: 0,
                other_output_tokens: 0,
                turns: 1,
            },
            models: Vec::new(),
            turns_without_usage: 0,
            cost_usd: None,
            cost_source: CostSource::Unreported,
        }
    }

    #[test]
    fn classify_metrics_reply_maps_non_404_errors_to_unknown_and_404_to_failed() {
        // Both HTTP 404 -> thread is gone -> Failed.
        assert!(matches!(
            classify_metrics_reply(
                "t1",
                "run-1",
                TaskMetricsReply {
                    usage: Err("conn.request_failed: Conn returned HTTP 404".into()),
                    line_diff: Err("conn.request_failed: Conn returned HTTP 404".into()),
                    activity: None,
                }
            ),
            TaskTurnStatus::Failed { .. }
        ));

        // Non-404 HTTP 500/502/503 or transport errors -> Unknown (never fail healthy turns).
        for (u_err, d_err) in [
            (
                "conn.request_failed: Conn returned HTTP 502",
                "conn.request_failed: Conn returned HTTP 503",
            ),
            (
                "conn.request_failed: Conn returned HTTP 500",
                "conn.unavailable: Conn did not answer the metrics request",
            ),
            (
                "conn.request_failed: Conn returned HTTP 404",
                "conn.request_failed: Conn returned HTTP 503",
            ),
        ] {
            assert!(
                matches!(
                    classify_metrics_reply(
                        "t1",
                        "run-1",
                        TaskMetricsReply {
                            usage: Err(u_err.into()),
                            line_diff: Err(d_err.into()),
                            activity: None,
                        }
                    ),
                    TaskTurnStatus::Unknown
                ),
                "expected Unknown for ({u_err}, {d_err})"
            );
        }

        // Valid metric matching thread_id -> Active.
        assert!(matches!(
            classify_metrics_reply(
                "t1",
                "run-1",
                TaskMetricsReply {
                    usage: Ok(sample_usage("t1")),
                    line_diff: Err("conn.request_failed: Conn returned HTTP 404".into()),
                    activity: None,
                }
            ),
            TaskTurnStatus::Active {
                usage: Some(_),
                line_diff: None,
                activity: None,
            }
        ));

        // Live activity from a newer agent passes through with the metrics.
        let TaskTurnStatus::Active { activity, .. } = classify_metrics_reply(
            "t1",
            "run-1",
            TaskMetricsReply {
                usage: Ok(sample_usage("t1")),
                line_diff: Err("conn.request_failed: Conn returned HTTP 404".into()),
                activity: Some(orbit_proto::conn::ThreadActivity {
                    item_count: 193,
                    work_settled: Some(false),
                    ..Default::default()
                }),
            },
        ) else {
            panic!("expected Active");
        };
        let activity = activity.unwrap();
        assert_eq!(activity.item_count, 193);
        assert!(activity.busy());

        // The agent checks the activity's thread ID independently of both metrics routes.
        for error in ["HTTP 503", "HTTP 404"] {
            assert!(matches!(
                classify_metrics_reply(
                    "t1",
                    "run-1",
                    TaskMetricsReply {
                        usage: Err(error.into()),
                        line_diff: Err(error.into()),
                        activity: Some(orbit_proto::conn::ThreadActivity::default()),
                    }
                ),
                TaskTurnStatus::Active {
                    usage: None,
                    line_diff: None,
                    activity: Some(_),
                }
            ));
        }

        // `turn_failure_roundtrip`: only the state of the run that was asked about passes through.
        for (asked, kept) in [("run-1", true), ("run-2", false)] {
            let TaskTurnStatus::Active { activity, .. } = classify_metrics_reply(
                "t1",
                asked,
                TaskMetricsReply {
                    usage: Err("HTTP 503".into()),
                    line_diff: Err("HTTP 503".into()),
                    activity: Some(orbit_proto::conn::ThreadActivity {
                        run: Some(orbit_proto::conn::RunState {
                            run_id: "run-1".into(),
                            status: "failed".into(),
                            completed_at: None,
                            error_class: None,
                            error_code: None,
                            error_reason: Some(orbit_proto::conn::TurnFailureReason::ServerError),
                            work: None,
                        }),
                        ..Default::default()
                    }),
                },
            ) else {
                panic!("expected Active");
            };
            assert_eq!(activity.unwrap().run.is_some(), kept, "{asked}");
        }

        // Mismatched thread_id on both -> Unknown.
        assert!(matches!(
            classify_metrics_reply(
                "t1",
                "run-1",
                TaskMetricsReply {
                    usage: Ok(sample_usage("other")),
                    line_diff: Ok(LineDiff {
                        thread_id: "other".into(),
                        turns: 1,
                        files: 1,
                        additions: 1,
                        deletions: 0,
                    }),
                    activity: None,
                }
            ),
            TaskTurnStatus::Unknown
        ));
    }

    #[test]
    fn task_turn_status_logs_unknown_probes_without_relay_text() {
        const PRIVATE: &str = "synthetic-private-body";
        let log = crate::operations::tests::Captured::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let ran = crate::operations::tests::with_captured(
            "extension_host::tests::task_turn_status_logs_unknown_probes_without_relay_text",
            subscriber,
            || {
                let app = crate::testing::testing_with(|state| {
                    let agent = crate::bus::fake::Agent::new(|_, params| {
                        if params["thread_id"] == "rejected" {
                            Ok(serde_json::json!(TaskMetricsReply {
                                usage: Err(PRIVATE.into()),
                                line_diff: Err(PRIVATE.into()),
                                activity: None,
                            }))
                        } else {
                            Err(orbit_proto::ActionError::coded(
                                "conn.metrics_failed",
                                PRIVATE,
                            ))
                        }
                    });
                    state.bus = Arc::new(
                        crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix)
                            .with_agent(agent),
                    );
                });
                laravel::testing::__run(app.scope(async || {
                    let state = crate::testing::state(&app).await;
                    let now = chrono::Utc::now();
                    db::insert_node("probe", "10.44.0.5", &[], now)
                        .await
                        .unwrap();
                    let id = crate::testing::instance_on(
                        "probe",
                        "probe-test",
                        "laravel-app",
                        instances::status::ACTIVE,
                    )
                    .await;
                    instances::restrict_guest(id, instances::RestrictedGuestOwner::Task)
                        .await
                        .unwrap();
                    let probe = async |thread: &str| {
                        assert!(matches!(
                            task_turn_status(&state, id, "env", thread, "run", None)
                                .await
                                .unwrap(),
                            TaskTurnStatus::Unknown
                        ));
                    };
                    instances::set_power(id, instances::power::ASLEEP, now)
                        .await
                        .unwrap();
                    probe("sleeping").await;
                    instances::set_power(id, instances::power::AWAKE, now)
                        .await
                        .unwrap();
                    probe("offline").await;
                    db::record_seal_key("probe", &state.bus.agent().unwrap().seal_key("probe"))
                        .await
                        .unwrap();
                    crate::presence::test_seen("probe", "0.1.0", now)
                        .await
                        .unwrap();
                    db::conn::reserve(id, "probe", "10.44.0.5", (3800, 3999), now)
                        .await
                        .unwrap()
                        .unwrap();
                    db::conn::set_environment_id(id, "env", now).await.unwrap();
                    probe("failed").await;
                    probe("rejected").await;
                }));
            },
        );
        if ran {
            let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
            for reason in [
                "instance_not_awake",
                "node_offline",
                "metrics_rejected",
                "metrics_failed",
                "conn.metrics_failed",
                "http_status_class=5",
            ] {
                assert!(log.contains(reason), "{log}");
            }
            assert!(!log.contains(PRIVATE), "{log}");
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn taken_linux_task_slots_count_a_sleeping_copy_with_open_wake_operation(
        _app: laravel::Application,
    ) {
        let now = chrono::Utc::now();
        db::insert_node("beast", "10.0.0.1", &["app-dev".into()], now)
            .await
            .unwrap();
        let project = instances::tests::project("slots-test").await;
        let copy = instances::insert(
            &instances::NewInstance {
                project_id: project,
                node: "beast".into(),
                worker_node: None,
                name: "task-1".into(),
                branch: Some("task-1".into()),
                root: None,
                domain: None,
                source_instance_id: None,
                environment: serde_json::Map::new(),
            },
            now,
        )
        .await
        .unwrap();
        instances::set_status(copy.id, instances::status::ACTIVE, now)
            .await
            .unwrap();
        instances::restrict_guest(copy.id, instances::RestrictedGuestOwner::Task)
            .await
            .unwrap();
        assert_eq!(
            crate::extensions::taken_linux_task_slots("beast", None)
                .await
                .unwrap(),
            1
        );

        // Parked (asleep) with no open wake -> 0 occupied slots.
        instances::set_power(copy.id, instances::power::ASLEEP, now)
            .await
            .unwrap();
        assert_eq!(
            crate::extensions::taken_linux_task_slots("beast", None)
                .await
                .unwrap(),
            0
        );

        // Sleeping copy with a queued/running `instance.wake` operation -> 1 occupied slot.
        let mut wake_op = db::Operation {
            id: uuid::Uuid::new_v4(),
            node: "beast".into(),
            kind: crate::operations::kinds::INSTANCE_WAKE.into(),
            input: serde_json::json!({ "instance_id": copy.id }),
            status: db::Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: now,
            finished_at: None,
        };
        db::insert_operation(&wake_op).await.unwrap();
        assert_eq!(
            crate::extensions::taken_linux_task_slots("beast", None)
                .await
                .unwrap(),
            1
        );

        // Once the wake fails while still asleep -> back to 0 occupied slots.
        wake_op.status = db::Status::Failed;
        wake_op.error = Some("node offline".into());
        wake_op.error_code = Some("node.offline".into());
        wake_op.finished_at = Some(now);
        db::finish_operation(&wake_op).await.unwrap();
        assert_eq!(
            crate::extensions::taken_linux_task_slots("beast", None)
                .await
                .unwrap(),
            0
        );
    }

    /// A wake records its copy as awake while it still runs, so the copy holds its slot at every moment of one wake after
    /// another. A reader outside those writes' transactions must neither miss the copy nor count it twice.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_slot_count_reads_one_moment_of_a_running_wake(_app: laravel::Application) {
        let now = chrono::Utc::now();
        db::insert_node("beast", "10.0.0.1", &["app-dev".into()], now)
            .await
            .unwrap();
        let project = instances::tests::project("slots-race").await;
        let copy = instances::insert(
            &instances::NewInstance {
                project_id: project,
                node: "beast".into(),
                worker_node: None,
                name: "task-1".into(),
                branch: Some("task-1".into()),
                root: None,
                domain: None,
                source_instance_id: None,
                environment: serde_json::Map::new(),
            },
            now,
        )
        .await
        .unwrap();
        instances::set_status(copy.id, instances::status::ACTIVE, now)
            .await
            .unwrap();
        instances::restrict_guest(copy.id, instances::RestrictedGuestOwner::Task)
            .await
            .unwrap();
        let wakes = async {
            for _ in 0..500 {
                let mut wake = db::Operation {
                    id: uuid::Uuid::new_v4(),
                    node: "beast".into(),
                    kind: crate::operations::kinds::INSTANCE_WAKE.into(),
                    input: serde_json::json!({ "instance_id": copy.id }),
                    status: db::Status::Running,
                    result: None,
                    error: None,
                    error_code: None,
                    created_at: now,
                    finished_at: None,
                };
                // The next wake is recorded before the copy sleeps again: no moment is without a holder.
                db::insert_operation(&wake).await.unwrap();
                for power in [instances::power::ASLEEP, instances::power::AWAKE] {
                    instances::set_power(copy.id, power, now).await.unwrap();
                }
                wake.status = db::Status::Succeeded;
                wake.finished_at = Some(now);
                db::finish_operation(&wake).await.unwrap();
            }
        };
        let read = std::cell::Cell::new(0);
        let reads = async {
            loop {
                let taken = crate::extensions::taken_linux_task_slots("beast", None).await;
                assert_eq!(taken.unwrap(), 1);
                read.set(read.get() + 1);
            }
        };
        tokio::select! {
            () = wakes => {}
            () = reads => {}
        }
        assert!(read.get() > 0);
    }
}
