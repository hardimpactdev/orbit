//! Every step that needs the task instance wakes it first (`task/park-and-wake`): the steps run against a fake Host
//! whose task instance refuses each step while it sleeps, as the Hub's do.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::future::BoxFuture;
use laravel::Application;
use laravel::db::Connection;
use orbit_extension::{
    AcceptedTaskTurn, AdmitOperation, CaddyMetricsListener, CaddyMetricsTargets,
    ConnEnvironmentAccess, DatabaseConnection, DatabaseCredential, DatabaseCredentialTarget,
    DockerProcess, ExporterConverge, ExporterConverged, GitHubContentsAccess, GitHubQueueAccess,
    GitHubRunner, Host, HostLock, HostResult, InstanceFacts, LinuxTaskNode, NodeFacts,
    OperationFacts, OperationOutput, OperationStatus, PrivateRouteTls, ProcessFacts, ProjectFacts,
    PublishedPullRequest, Refusal, RestrictedClone, ReviewedPullRequest, RouteCreate, RouteFacts,
    Secret, StartProcess, TaskPullRequest, TaskSlots, TaskTurnStatus, Transactions,
    live::PendingEvent,
    task_merge::{
        BaseUpdate, BaseUpdateVerdict, FeedbackAdmission, FeedbackSource, GitHubFeedback,
        TaskMergeQueue,
    },
    testing::TestTransactions,
};
use orbit_proto::instance::AgentHomeFile;
use orbit_proto::instance_check::{Checked, Commit, MergeRound};
use uuid::Uuid;

use super::*;
use crate::lifecycle;

pub(crate) const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
pub(crate) const BASE: &str = "0123456789abcdef0123456789abcdef01234568";
pub(crate) const NAME: &str = "task-1-copy";
pub(crate) const INSTANCE: i64 = 41;
/// The fleet domain suffix of the fake Hub.
pub(crate) const PREVIEW_SUFFIX: &str = "fleet.test";
/// GitHub's ID for the task's repository.
const REPOSITORY_ID: i64 = 1_486_801_149;

pub(crate) type InstanceOverride = Box<dyn Fn(&mut InstanceFacts) + Send + Sync>;
type BeforeDestroy = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;
pub(super) type HistoryAnswer = Arc<
    dyn Fn(&orbit_proto::rpc::TaskHistory) -> HostResult<orbit_proto::rpc::TaskHistoryReply>
        + Send
        + Sync,
>;

pub(super) type RunStates = Arc<dyn Fn(&str) -> ThreadActivity + Send + Sync>;

/// How core's create of a Linux copy ends.
#[derive(Debug, Clone, Copy)]
pub(super) enum CreateEnd {
    Active,
    /// Failed, with the node or provisioning cause core confirms, if any.
    Failed(Option<&'static str>),
}

/// Core's one copy under a start's reserved name, on Linux nodes `dev` and `other`. A fresh copy goes on `dev` unless
/// the start excludes it; a failed one is created again where it is.
#[derive(Debug, Default)]
pub(super) struct Placed {
    pub(super) copy: Option<InstanceFacts>,
    pub(super) failure: Option<orbit_extension::CreateFailure>,
    /// How the next creates end, in order.
    pub(super) ends: std::collections::VecDeque<CreateEnd>,
    /// The node of each create, in order.
    pub(super) created: Vec<String>,
    /// How core refuses to say whether another node is ready, or that none is.
    pub(super) elsewhere: Option<Result<bool, Refusal>>,
    /// How core refuses a queued start that excludes a node.
    pub(super) lost: Option<Refusal>,
}

impl Placed {
    /// Creates the copy, as core does for a clone under its name.
    fn create(&mut self, clone: &RestrictedClone) -> (i64, OperationFacts) {
        let copies = i64::try_from(self.created.len()).unwrap();
        let mut copy = self.copy.take().unwrap_or_else(|| InstanceFacts {
            id: INSTANCE + copies,
            project_id: clone.project,
            node: if clone.elsewhere.as_ref().is_some_and(|e| e.node == "dev") {
                "other".into()
            } else {
                "dev".into()
            },
            name: clone.name.clone(),
            branch: Some(clone.name.clone()),
            domain: None,
            production: false,
            restricted: true,
            status: String::new(),
            power: "awake".into(),
            busy: false,
            starting_commit: None,
            vm_template: None,
        });
        self.created.push(copy.node.clone());
        let end = self.ends.pop_front().expect("no further create");
        let operation = Uuid::new_v4();
        let failed = matches!(end, CreateEnd::Failed(_));
        copy.status = if failed { "failed" } else { "active" }.into();
        self.failure = match end {
            CreateEnd::Failed(Some(cause)) => Some(orbit_extension::CreateFailure {
                operation,
                node: copy.node.clone(),
                cause: cause.into(),
                started_at: Utc::now(),
            }),
            CreateEnd::Failed(None) | CreateEnd::Active => None,
        };
        let facts = OperationFacts {
            id: operation,
            kind: "instance.create".into(),
            node: copy.node.clone(),
            status: if failed {
                OperationStatus::Failed
            } else {
                OperationStatus::Succeeded
            },
            error: failed.then(|| format!("the create on {} broke", copy.node)),
            error_code: failed.then(|| "operation.failed".into()),
            input: Value::Null,
        };
        let id = copy.id;
        self.copy = Some(copy);
        (id, facts)
    }
}

/// What an Instance answers about its dependencies, and what the answer waits for.
type Workspace = (
    HostResult<orbit_proto::dependencies::Inventory>,
    Option<tokio::sync::watch::Receiver<()>>,
);

/// One `Host::instance_check` invocation recorded by [`Fake`].
#[derive(Debug, Clone)]
pub(super) struct CheckCall {
    pub(super) instance: i64,
    pub(super) candidate: Commit,
    pub(super) command: Option<String>,
    pub(super) objectives: Vec<orbit_proto::instance_check::ObjectiveCommand>,
    pub(super) merge_round: Option<MergeRound>,
    /// The Operation whose first order the check sent again, if any.
    pub(super) order_operation: Option<Uuid>,
}

/// A Host whose one task instance sleeps or is awake. Each step that needs the task instance refuses while it sleeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReviewScopes {
    commit: Commit,
    base: Option<Commit>,
    round: Option<Commit>,
    pub(super) repair: Option<Commit>,
}

#[derive(Default)]
pub(crate) struct Fake {
    pub(crate) hub_access_checks: std::sync::atomic::AtomicUsize,
    /// What the default Instance of each Project has committed. Without that its node never answers.
    pub(crate) sources:
        Mutex<std::collections::BTreeMap<i64, Option<orbit_proto::dependencies::Inventory>>>,
    /// The Projects whose default Instance was asked for that, in order.
    pub(crate) scans: Mutex<Vec<i64>>,
    pub(crate) power: Mutex<&'static str>,
    /// An `instance.sleep` still runs: the power reads awake until it ends, and nothing reaches the task instance.
    sleeping: Mutex<bool>,
    /// While set, a wake waits for it, as one the node is still carrying out.
    pub(super) gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// The error the next wake fails with; `None` wakes the task instance.
    wake_error: Mutex<Option<String>>,
    /// The task instances whose Mac refuses to start another VM, and the task instance of each wake, in order.
    pub(crate) vm_full: Mutex<Vec<i64>>,
    pub(crate) wake_instances: Mutex<Vec<i64>>,
    /// The agent home files each wake carried, in order.
    pub(super) wake_files: Mutex<Vec<Vec<AgentHomeFile>>>,
    /// The code a freeze-only sleep refuses with; `None` puts the task instance to sleep.
    sleep_refusal: Mutex<Option<&'static str>>,
    /// While set, a freeze-only sleep waits for it, as one the node is still carrying out.
    sleep_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// A freeze-only sleep's Operation runs and holds the task instance.
    parking: Mutex<bool>,
    /// How many task locks are held now, and whether one was held while a freeze-only sleep ran on the node.
    task_locks: Arc<std::sync::atomic::AtomicUsize>,
    locked_during_sleep: Mutex<bool>,
    /// While set, a usage reading waits for it, as one a slow Conn Server answers; and how many readings started.
    metrics_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    pub(super) metrics_reads: std::sync::atomic::AtomicUsize,
    /// The base commit each usage reading and each live status probe named, in order.
    metrics_bases: Mutex<Vec<Option<String>>>,
    /// The kind and data of each live event, in order.
    live_events: Mutex<Vec<(&'static str, Value)>>,
    /// How the task instance's Conn answers each `task.history` page while set; otherwise it refuses. Each call, in
    /// order, and how long a page takes to answer.
    pub(super) history: Mutex<Option<HistoryAnswer>>,
    pub(super) history_calls: Mutex<Vec<orbit_proto::rpc::TaskHistory>>,
    pub(super) history_delay: Mutex<Option<Duration>>,
    /// What Conn says about a thread when it is asked for the state of one run, while set.
    pub(super) run_states: Mutex<Option<RunStates>>,
    /// Accepted runs are named as Conn names them, `run:<thread>:<n>`.
    pub(super) conn_runs: std::sync::atomic::AtomicBool,
    /// What a usage reading answers, while set; otherwise Conn has no metrics.
    metrics_reply: Mutex<Option<orbit_proto::rpc::TaskMetricsReply>>,
    /// Lock keys another request holds now: `try_lock` refuses them, as the Hub does.
    pub(super) busy: Mutex<Vec<String>>,
    calls: Mutex<Vec<&'static str>>,
    /// The prompt of each agent turn sent, in order.
    pub(super) prompts: Mutex<Vec<String>>,
    /// The client request ID of each `task_turn`, in order.
    pub(super) request_ids: Mutex<Vec<Uuid>>,
    /// The home files of each agent turn sent, in order.
    pub(super) home_files: Mutex<Vec<Vec<orbit_proto::instance::AgentHomeFile>>>,
    /// How the Conn Server refuses the next agent turns, while set.
    pub(super) turn_refusal: Mutex<Option<Refusal>>,
    /// While set, the next `task_turn` notifies `turn_entered` and waits until notified.
    pub(super) turn_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    pub(super) turn_entered: Arc<tokio::sync::Notify>,
    /// How the task Instance refuses to fetch a conflict round's base, while set.
    pub(super) merge_refusal: Mutex<Option<Refusal>>,
    /// The target of each agent turn sent, in order.
    pub(super) targets: Mutex<Vec<orbit_proto::rpc::TaskTurnTarget>>,
    /// The `(commit, base, round, repair)` scopes of each restricted review RPC sent, in order.
    pub(super) review_scopes: Mutex<Vec<ReviewScopes>>,
    pub(super) review_evidence: Mutex<Vec<Option<rpc::DeliveryEvidence>>>,
    /// The `wake:{task}` locks, held as the Hub holds them: by the wake's Operation until it ends.
    wake_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// One-shot rendezvous for a test holding a task lock when a check finishes immediately.
    pub(super) task_lock_barriers: Mutex<HashMap<String, Arc<tokio::sync::Barrier>>>,
    operations: Mutex<Vec<Run>>,
    /// The expected remote ref for each push.
    push_heads: Mutex<Vec<Option<Commit>>>,
    /// The text of the task's pull request on GitHub.
    pub(super) pull_text: Mutex<String>,
    /// What the Git proof of a pull request update answers, while set, and each update it was asked for, in order.
    pub(super) base_update: Mutex<Option<BaseUpdateVerdict>>,
    pub(super) base_updates: Mutex<Vec<BaseUpdate>>,
    /// How GitHub refuses the next pull request publications, while set.
    publish_refusal: Mutex<Option<Refusal>>,
    /// How core refuses the next Instance destroys, while set.
    pub(super) destroy_refusal: Mutex<Option<Refusal>>,
    /// Runs once before the next Instance destroy, while set: something that lands while a teardown runs.
    pub(super) before_destroy: Mutex<Option<BeforeDestroy>>,
    /// The names whose next placement checks core makes wait, in order; each is taken once.
    pub(super) full_once: Mutex<Vec<String>>,
    /// The name of each restricted clone core was asked for, in order.
    pub(super) cloned_names: Mutex<Vec<String>>,
    /// While set, core keeps the start's copy across clones, lookups and destroys.
    pub(super) placed: Mutex<Option<Placed>>,
    /// How core refuses the next restricted clones, while set; otherwise the Project has no default Instance.
    pub(crate) clone_refusal: Mutex<Option<Refusal>>,
    /// The restricted clones core was asked for.
    clones: std::sync::atomic::AtomicUsize,
    /// While set, a restricted clone succeeds at once with Instance [`INSTANCE`], as core's does once its node made the
    /// copy; otherwise it is refused.
    pub(crate) clone_succeeds: std::sync::atomic::AtomicBool,
    /// While set, the next restricted clone notifies `clone_entered` and answers only once it is notified, as a slow
    /// core does: a test holds a start attempt mid-clone with it.
    pub(crate) clone_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    pub(crate) clone_entered: Arc<tokio::sync::Notify>,
    /// While set, a transaction that leaves a task publication recorded rolls back, as a failed commit would.
    rollback_publication: Mutex<bool>,
    /// Optional `task_slots` reported for the fake Linux node (`None` = uncapped).
    pub(crate) node_task_slots: Mutex<Option<u16>>,
    /// The `task_slots` the fake Linux node's other task instances take.
    pub(crate) used_task_slots: Mutex<usize>,
    /// Whether the task instance's Project has a nested fleet, so its wake needs two `task_slots`.
    nested_fleet: Mutex<bool>,
    /// The `task_slots` the wake of a given task instance needs, before `nested_fleet` says it for all.
    needed_task_slots: Mutex<HashMap<i64, usize>>,
    /// Simulated live status returned by `Host::task_turn_status` (defaults to `TaskTurnStatus::Unknown`).
    turn_status: Mutex<Option<TaskTurnStatus>>,
    /// While set, `Host::task_turn_status` waits for it (to test unlocked Conn RPC discipline).
    turn_status_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    pub(super) turn_status_reads: std::sync::atomic::AtomicUsize,
    pub(super) node_offline: Mutex<bool>,
    /// The Task IDs of each annotation purge, in order, and how many drains ran.
    pub(crate) annotation_purges: Mutex<Vec<Vec<i64>>>,
    pub(crate) annotation_drains: std::sync::atomic::AtomicUsize,
    /// The task ends reported to the Hub, in order.
    pub(crate) task_ends: Mutex<Vec<(i64, orbit_extension::task_groups::TaskEnd)>>,
    /// How the Hub refuses the next annotation purges and drains, while set.
    pub(crate) annotation_purge_refusal: Mutex<Option<Refusal>>,
    pub(crate) annotation_drain_refusal: Mutex<Option<Refusal>>,
    pub(crate) instance_override: Mutex<Option<InstanceOverride>>,
    /// How `Host::instance` refuses the next lookups, while set.
    pub(crate) instance_refusal: Mutex<Option<Refusal>>,
    /// The Route core answers for a domain, while set: an interactive Linux task's private preview.
    pub(super) preview_route: Mutex<Option<RouteFacts>>,
    /// Projects `project_by_id` finds no longer, and each Conn environment's access; one not set is missing.
    pub(crate) missing_projects: Mutex<Vec<i64>>,
    /// Whether the Project serves the web, so an interactive task may start on a Linux copy.
    pub(crate) serves_web: std::sync::atomic::AtomicBool,
    pub(crate) environments: Mutex<HashMap<String, ConnEnvironmentAccess>>,
    pub(super) check_calls: Mutex<Vec<CheckCall>>,
    pub(super) check_results: Mutex<std::collections::VecDeque<HostResult<Checked>>>,
    pub(super) check_entered: Mutex<Option<Arc<tokio::sync::Notify>>>,
    pub(super) check_gates: Mutex<std::collections::VecDeque<Option<Arc<tokio::sync::Notify>>>>,
    /// The receipt files in the task checkout by handoff ID, and the handoff IDs read, in order.
    pub(super) receipts: Mutex<HashMap<String, ReceiptFile>>,
    pub(super) receipt_reads: Mutex<Vec<String>>,
    /// How the node refuses receipt reads, while set.
    pub(super) receipt_refusal: Mutex<Option<Refusal>>,
    /// While set, the next receipt read answers only once it is notified, as a slow node does.
    receipt_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    pub(super) work_failure: Mutex<Option<Refusal>>,
    /// What Conn Server's unsaved-work read answers, while set; otherwise the task checkout is clean.
    pub(super) work_reply: Mutex<Option<HostResult<orbit_proto::conn::Work>>>,
    /// How the Hub refuses to keep the task branch, while set, and what the checkout holds after each export, in order.
    pub(super) preserve_refusal: Mutex<Option<Refusal>>,
    pub(super) work_after_export: Mutex<std::collections::VecDeque<orbit_proto::conn::Work>>,
    /// How many unsaved-work reads were made, and the power of the task instance at each.
    pub(super) work_reads: Mutex<Vec<String>>,
    /// The result of each internal Operation whose job succeeded, by ID.
    pub(super) outputs: Arc<Mutex<HashMap<Uuid, Value>>>,
    /// GitHub's answer to whether `(ancestor, descendant)` holds; a pair not listed cannot be told (`None`).
    pub(crate) ancestry: Mutex<HashMap<(String, String), bool>>,
    /// How many ancestry lookups reached GitHub.
    pub(crate) ancestry_reads: std::sync::atomic::AtomicUsize,
    /// The Projects on the Hub's release repository.
    pub(super) release_projects: Mutex<Vec<i64>>,
    /// The commits whose Hub-managed needs the fleet does not run yet: `hub_release_rolled_out` answers `Waiting`.
    pub(super) not_rolled_out: Mutex<std::collections::HashSet<String>>,
    /// The commits that changed only runtimes the Hub does not deploy: `hub_release_rolled_out` answers `Untracked`.
    pub(super) untracked: Mutex<std::collections::HashSet<String>>,
    /// How many `hub_release_rolled_out` lookups reached the host.
    pub(super) rollout_reads: std::sync::atomic::AtomicUsize,
    /// The task events sent to an owner's Conn Server, in order, and how it answers each: an event with no answer left
    /// is delivered.
    pub(crate) mac_capacity: Mutex<Option<u8>>,
    pub(crate) owner_entered: tokio::sync::Notify,
    pub(crate) owner_calls: Mutex<Vec<rpc::TaskOwnerThread>>,
    pub(crate) owner_replies: Mutex<std::collections::VecDeque<rpc::TaskOwnerThreadReply>>,
    pub(crate) owner_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    pub(crate) filings: Mutex<Vec<(String, String, i64)>>,
    pub(crate) placement_error: Mutex<Option<Refusal>>,
    pub(crate) deliveries: Mutex<Vec<orbit_proto::conn::TaskDelivery>>,
    pub(crate) delivery_replies: Mutex<std::collections::VecDeque<rpc::TaskDeliverReply>>,
    /// While set, the answer to the next event waits for it, as one still on its way.
    pub(crate) delivery_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// What `recent_settled_deployments` answers.
    pub(super) settled_deployments: Mutex<Vec<orbit_extension::DeploymentSettled>>,
    /// What `deployed_instances` answers.
    pub(crate) deployed_instances: Mutex<Vec<orbit_extension::InstanceDeployed>>,
    /// What each Instance that is asked for its dependencies has. The answer comes once the sender of its channel is gone.
    pub(crate) workspaces: Mutex<HashMap<i64, Workspace>>,
    /// The Instances whose dependencies were asked for.
    pub(crate) workspace_scans: Mutex<Vec<i64>>,
    /// What `production_releases` answers.
    pub(super) production: Mutex<orbit_extension::ProductionReleases>,
    /// Each merge that was counted: its Project and how long it took.
    pub(super) delivered: Mutex<Vec<(i64, Duration)>>,
}

/// Conn Server's unsaved-work answer with `rows`, in `state`, every checkout read.
pub(super) fn conn_server_work(state: &str, rows: &[serde_json::Value]) -> orbit_proto::conn::Work {
    serde_json::from_value(json!({
        "readAt": "2026-12-18T10:00:00.000Z",
        "state": state,
        "checkouts": rows,
        "truncated": false,
    }))
    .unwrap()
}

/// [`conn_server_work`] with checkouts Conn Server left unread.
pub(super) fn truncated_work(state: &str, rows: &[serde_json::Value]) -> orbit_proto::conn::Work {
    orbit_proto::conn::Work {
        truncated: true,
        ..conn_server_work(state, rows)
    }
}

/// One checkout row of Conn Server's unsaved-work answer at `path`, with `uncommitted` changed paths, `unpushed` commits
/// and `stashes`; Conn Server reads it `dirty` when any is set.
pub(super) fn checkout_row(
    path: &str,
    uncommitted: &[&str],
    unpushed: u64,
    stashes: u64,
) -> serde_json::Value {
    let dirty = !uncommitted.is_empty() || unpushed > 0 || stashes > 0;
    json!({
        "path": path, "projectId": "p1", "threadIds": [], "reason": null,
        "work": {
            "state": if dirty { "dirty" } else { "clean" }, "branch": NAME, "headCommit": HEAD,
            "hasRemote": true, "hasUpstream": true, "aheadOfUpstream": unpushed, "behindUpstream": 0,
            "stashes": stashes,
            "unpushed": {"count": unpushed, "head": unpushed, "branches": [], "commits": [], "truncated": false},
            "uncommitted": {"files": uncommitted.len(), "insertions": 0, "deletions": 0,
                            "paths": uncommitted, "truncated": false, "exact": true}
        }
    })
}

/// Conn Server's answer for a clean task checkout.
pub(super) fn clean_work() -> orbit_proto::conn::Work {
    conn_server_work(
        "clean",
        &[checkout_row(orbit_proto::INSTANCE_WORKSPACE, &[], 0, 0)],
    )
}

/// A task lock the Fake counts while it is held; it does not exclude anyone.
struct TaskLock(Arc<std::sync::atomic::AtomicUsize>);

impl TaskLock {
    fn held(locks: Arc<std::sync::atomic::AtomicUsize>) -> Self {
        locks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(locks)
    }
}

impl Drop for TaskLock {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// An internal Operation and its job, which runs on its own as the Hub's do.
struct Run {
    facts: OperationFacts,
    /// The input the Operation recorded.
    input: Value,
    job: Option<tokio::task::JoinHandle<HostResult<()>>>,
}

impl Fake {
    pub(crate) async fn recover_active_copy(&self) {
        let copy = self.instance(INSTANCE).await.unwrap();
        *self.placed.lock().unwrap() = Some(Placed {
            copy,
            ..Placed::default()
        });
    }

    fn power(&self) -> String {
        (*self.power.lock().unwrap()).to_owned()
    }

    fn awake(&self, code: &'static str) -> HostResult<()> {
        if *self.power.lock().unwrap() == "awake" && !*self.sleeping.lock().unwrap() {
            Ok(())
        } else {
            Err(Refusal::conflict(code, "The task instance sleeps."))
        }
    }

    /// Makes the next wakes fail with `error`, or succeed again.
    pub(super) fn fail_wakes(&self, error: Option<&str>) {
        *self.wake_error.lock().unwrap() = error.map(str::to_owned);
    }

    /// Records a call; answers how often it was made.
    fn called(&self, step: &'static str) -> usize {
        let mut calls = self.calls.lock().unwrap();
        calls.push(step);
        calls.iter().filter(|call| **call == step).count()
    }

    /// The steps in the order they were called.
    pub(crate) fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }

    pub(super) fn check_operations(&self) -> Vec<Uuid> {
        self.operations
            .lock()
            .unwrap()
            .iter()
            .filter(|run| run.facts.kind == "tasks.check")
            .map(|run| run.facts.id)
            .collect()
    }

    /// The restricted clones core was asked for so far.
    pub(crate) fn clone_calls(&self) -> usize {
        self.clones.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Each Operation started so far, its ID, kind and the input it recorded, in order.
    pub(crate) fn operation_inputs(&self) -> Vec<(Uuid, String, Value)> {
        self.operations
            .lock()
            .unwrap()
            .iter()
            .map(|run| (run.facts.id, run.facts.kind.clone(), run.input.clone()))
            .collect()
    }

    /// Records an Operation of `kind` that already ended as `status` with `error_code`, as one a restart left behind.
    pub(super) fn ended_operation(
        &self,
        kind: &str,
        status: OperationStatus,
        error_code: Option<&str>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        self.operations.lock().unwrap().push(Run {
            facts: OperationFacts {
                id,
                kind: kind.into(),
                node: "dev".into(),
                status,
                error: error_code.map(str::to_owned),
                error_code: error_code.map(str::to_owned),
                input: Value::Null,
            },
            input: Value::Null,
            job: None,
        });
        id
    }

    /// Ends Operation `id` as a Hub restart does: its job stops where it is, and the Operation fails with
    /// `operation.interrupted`.
    pub(super) async fn interrupt(&self, id: Uuid) {
        let job = {
            let mut runs = self.operations.lock().unwrap();
            let run = runs.iter_mut().find(|run| run.facts.id == id).unwrap();
            run.facts.status = OperationStatus::Failed;
            run.facts.error_code = Some(crate::check::INTERRUPTED.to_owned());
            run.facts.error = Some("operation.interrupted: the Hub restarted".to_owned());
            run.job.take()
        };
        if let Some(job) = job {
            job.abort();
            let _ = job.await;
        }
    }

    fn find(&self, id: Uuid) -> Option<OperationFacts> {
        self.operations
            .lock()
            .unwrap()
            .iter()
            .find(|run| run.facts.id == id)
            .map(|run| run.facts.clone())
    }

    /// Waits for Operation `id`'s job to end and records its outcome.
    pub(crate) async fn settle(&self, id: Uuid) -> Option<OperationFacts> {
        let job = self
            .operations
            .lock()
            .unwrap()
            .iter_mut()
            .find(|run| run.facts.id == id)?
            .job
            .take();
        if let Some(job) = job {
            let result = job.await.unwrap();
            let mut runs = self.operations.lock().unwrap();
            let run = runs.iter_mut().find(|run| run.facts.id == id)?;
            run.facts.status = if result.is_ok() {
                OperationStatus::Succeeded
            } else {
                OperationStatus::Failed
            };
            run.facts.error_code = result.as_ref().err().map(|error| error.code.to_owned());
            run.facts.error = result.err().map(|error| error.message);
        }
        self.find(id)
    }

    /// A clean task checkout at the commit of the newest delivery receipt, as an agent that committed its work leaves it.
    fn delivered_work(&self) -> orbit_proto::conn::Work {
        let receipts = self.receipts.lock().unwrap();
        let newest = receipts
            .iter()
            .filter_map(|(id, file)| match file {
                ReceiptFile::Present(text) => {
                    let receipt: Value = serde_json::from_str(text).ok()?;
                    Some((id, receipt["candidate_commit"].as_str()?.to_owned()))
                }
                _ => None,
            })
            .max();
        let mut work = clean_work();
        if let Some((_, commit)) = newest {
            work.checkouts[0].work.as_mut().unwrap().head_commit = Some(commit);
        }
        work
    }

    pub(crate) fn host(self: &Arc<Self>) -> Arc<dyn Host> {
        let fake: Arc<Self> = Arc::clone(self);
        fake
    }
}

impl Transactions for Fake {
    #[expect(
        clippy::disallowed_methods,
        reason = "tests without a Hub have no lock map to mark"
    )]
    fn transaction<'a>(
        &'a self,
        work: BoxFuture<'a, laravel::Result<()>>,
    ) -> BoxFuture<'a, laravel::Result<()>> {
        if !*self.rollback_publication.lock().unwrap() {
            return TestTransactions.transaction(work);
        }
        Box::pin(laravel::db::transaction(async move |_| {
            work.await?;
            let recorded = laravel::db::default_connection()?
                .query("SELECT count(*) FROM task_publications")
                .scalar::<i64>()
                .await?
                .unwrap_or(0);
            if recorded > 0 {
                return Err(laravel::Error::msg("the publication did not commit"));
            }
            Ok(())
        }))
    }
}

#[expect(
    unused_variables,
    reason = "the steps a task does not take keep the trait's parameter names"
)]
impl Host for Fake {
    fn database(&self) -> HostResult<Connection> {
        laravel::db::default_connection().map_err(|_| Refusal::new(500, "internal", "No database."))
    }

    fn nats(&self) -> HostResult<async_nats::Client> {
        // Only the end of a task asks, to tell the node agents; it logs the refusal and carries on.
        Err(Refusal::new(503, "nats.unavailable", "No NATS here."))
    }

    fn notify<'a>(
        &'a self,
        node: Option<&'a str>,
        notice: orbit_extension::Notice,
    ) -> BoxFuture<'a, ()> {
        Box::pin(std::future::ready(()))
    }

    fn node_http_address(&self) -> Option<std::net::SocketAddr> {
        unreachable!("node_http_address")
    }

    fn wireguard_caller(
        &self,
        address: std::net::IpAddr,
    ) -> BoxFuture<'_, HostResult<Option<orbit_extension::Caller>>> {
        unreachable!("wireguard_caller")
    }

    fn hub_access<'a>(
        &'a self,
        caller: &'a orbit_extension::Caller,
    ) -> BoxFuture<'a, HostResult<bool>> {
        self.hub_access_checks
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Only the operator node has Hub access here.
        let allowed = caller.node() == Some("operator");
        Box::pin(async move { Ok(allowed) })
    }

    fn private_route_tls<'a>(
        &'a self,
        node: &'a str,
    ) -> BoxFuture<'a, HostResult<PrivateRouteTls>> {
        unreachable!("private_route_tls")
    }

    fn refresh_routes<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        unreachable!("refresh_routes")
    }

    fn subject_prefix(&self) -> &str {
        unreachable!("subject_prefix")
    }

    fn name_prefix(&self) -> &str {
        unreachable!("name_prefix")
    }

    fn domain_suffix(&self) -> &str {
        PREVIEW_SUFFIX
    }

    fn node<'a>(&'a self, name: &'a str) -> BoxFuture<'a, HostResult<Option<NodeFacts>>> {
        let name = name.to_owned();
        let mac = name == "mini";
        let task_slots = *self.node_task_slots.lock().unwrap();
        let online = !*self.node_offline.lock().unwrap();
        Box::pin(async move {
            Ok(Some(NodeFacts {
                id: orbit_extension::testing::node_id(&name),
                name,
                platform: if mac { "macos" } else { "linux" }.into(),
                online,
                private_address: None,
                wireguard_peer: false,
                wireguard_address: None,
                serves_routes: false,
                roles: vec!["app-dev".into()],
                vm_templates: if mac {
                    vec!["mini-vm".into()]
                } else {
                    Vec::new()
                },
                running_vm_templates: Vec::new(),
                ready_templates: None,
                task_priority: 0,
                task_vm_count: 0,
                max_concurrent_vms: 2,
                task_instances: Some(true),
                task_slots,
            }))
        })
    }

    fn conn_environment_access<'a>(
        &'a self,
        environment: &'a str,
        consumer: Option<&'a str>,
    ) -> BoxFuture<'a, HostResult<ConnEnvironmentAccess>> {
        assert!(
            consumer.is_some(),
            "an environment access check names its consumer"
        );
        let access = self
            .environments
            .lock()
            .unwrap()
            .get(environment)
            .copied()
            .unwrap_or(ConnEnvironmentAccess::Missing);
        Box::pin(async move { Ok(access) })
    }

    fn database_connection<'a>(
        &'a self,
        slug: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<DatabaseConnection>>> {
        unreachable!("database_connection")
    }

    fn database_credentials(&self) -> BoxFuture<'_, HostResult<Vec<DatabaseCredential>>> {
        unreachable!("database_credentials")
    }

    fn database_credential<'a>(
        &'a self,
        target: &'a DatabaseCredentialTarget,
    ) -> BoxFuture<'a, HostResult<Option<DatabaseCredential>>> {
        unreachable!("database_credential")
    }

    fn project<'a>(&'a self, slug: &'a str) -> BoxFuture<'a, HostResult<Option<ProjectFacts>>> {
        unreachable!("project")
    }

    fn project_by_id(&self, id: i64) -> BoxFuture<'_, HostResult<Option<ProjectFacts>>> {
        let missing = self.missing_projects.lock().unwrap().contains(&id);
        let serves_web = self.serves_web.load(std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            if missing {
                return Ok(None);
            }
            Ok(Some(ProjectFacts {
                id,
                slug: "p".into(),
                name: "p".into(),
                repository_url: None,
                github_repository: Some("acme/shop".into()),
                default_branch: Some("main".into()),
                serves_web,
            }))
        })
    }

    fn github_queue_access(&self, project: i64) -> BoxFuture<'_, HostResult<GitHubQueueAccess>> {
        unreachable!("github_queue_access")
    }

    fn github_contents_access(
        &self,
        project: i64,
    ) -> BoxFuture<'_, HostResult<GitHubContentsAccess>> {
        Box::pin(async { Err(Refusal::conflict("source.protected", "It is private.")) })
    }

    fn github_runner_registration<'a>(
        &'a self,
        repository: &'a str,
    ) -> BoxFuture<'a, HostResult<Secret>> {
        unreachable!("github_runner_registration")
    }

    fn github_runner<'a>(
        &'a self,
        repository: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<GitHubRunner>>> {
        unreachable!("github_runner")
    }

    fn github_job_log_tail(
        &self,
        _project: i64,
        _repository_id: u64,
        _job: u64,
        _max_bytes: usize,
    ) -> BoxFuture<'_, HostResult<String>> {
        unreachable!("github_job_log_tail")
    }

    fn commit_is_ancestor<'a>(
        &'a self,
        project: i64,
        ancestor: &'a str,
        descendant: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<bool>>> {
        self.ancestry_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let answer = self
            .ancestry
            .lock()
            .unwrap()
            .get(&(ancestor.to_owned(), descendant.to_owned()))
            .copied();
        Box::pin(async move { Ok(answer) })
    }

    fn hub_release_projects(&self) -> BoxFuture<'_, HostResult<Vec<i64>>> {
        let projects = self.release_projects.lock().unwrap().clone();
        Box::pin(async move { Ok(projects) })
    }

    fn hub_release_rolled_out<'a>(
        &'a self,
        _project: i64,
        commit: &'a str,
    ) -> BoxFuture<'a, HostResult<orbit_extension::HubReleaseRollout>> {
        self.rollout_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let status = if self.untracked.lock().unwrap().contains(commit) {
            orbit_extension::HubReleaseRollout::Untracked
        } else if self.not_rolled_out.lock().unwrap().contains(commit) {
            orbit_extension::HubReleaseRollout::Waiting
        } else {
            orbit_extension::HubReleaseRollout::RolledOut
        };
        Box::pin(async move { Ok(status) })
    }

    fn recent_settled_deployments(
        &self,
    ) -> BoxFuture<'_, HostResult<Vec<orbit_extension::DeploymentSettled>>> {
        let settled = self.settled_deployments.lock().unwrap().clone();
        Box::pin(async move { Ok(settled) })
    }

    fn deployed_instance(
        &self,
        id: i64,
    ) -> BoxFuture<'_, HostResult<Option<orbit_extension::InstanceDeployed>>> {
        let deployed = self.deployed_instances.lock().unwrap();
        let of = deployed.iter().filter(|event| event.instance_id == id);
        let last = of.max_by_key(|event| event.deployment_id).cloned();
        Box::pin(async move { Ok(last) })
    }

    fn deployed_instances(
        &self,
    ) -> BoxFuture<'_, HostResult<Vec<orbit_extension::InstanceDeployed>>> {
        let deployed = self.deployed_instances.lock().unwrap().clone();
        Box::pin(async move { Ok(deployed) })
    }

    fn production_releases(
        &self,
        _project: i64,
    ) -> BoxFuture<'_, HostResult<orbit_extension::ProductionReleases>> {
        let releases = self.production.lock().unwrap().clone();
        Box::pin(async move { Ok(releases) })
    }

    fn github_runner_remove<'a>(
        &'a self,
        repository: &'a str,
        id: i64,
    ) -> BoxFuture<'a, HostResult<()>> {
        unreachable!("github_runner_remove")
    }

    fn task_page<'a>(
        &'a self,
        ask: &'a orbit_extension::TaskPageAsk,
    ) -> BoxFuture<'a, HostResult<orbit_extension::TaskPageFacts>> {
        Box::pin(async move {
            let mut facts = orbit_extension::TaskPageFacts::default();
            for id in &ask.instances {
                facts.instances.extend(self.instance(*id).await?);
            }
            for id in &ask.operations {
                let run = self.operation(*id).await?;
                facts.running.extend(
                    run.filter(|op| op.status == OperationStatus::Running)
                        .map(|op| op.id),
                );
            }
            for id in &ask.projects {
                facts.projects.extend(self.project_by_id(*id).await?);
            }
            facts.nodes.extend(self.node("mini").await?);
            for domain in &ask.domains {
                facts.routes.extend(self.route(domain).await?);
            }
            Ok(facts)
        })
    }

    fn instance(&self, id: i64) -> BoxFuture<'_, HostResult<Option<InstanceFacts>>> {
        if let Some(refusal) = self.instance_refusal.lock().unwrap().clone() {
            return Box::pin(async move { Err(refusal) });
        }
        let power = self.power();
        let busy = *self.sleeping.lock().unwrap();
        let mut facts = InstanceFacts {
            id,
            project_id: 1,
            node: "dev".into(),
            name: NAME.into(),
            branch: Some(NAME.into()),
            domain: None,
            production: false,
            restricted: true,
            status: "active".into(),
            power,
            busy,
            starting_commit: None,
            vm_template: None,
        };
        if let Some(adjust) = self.instance_override.lock().unwrap().as_ref() {
            adjust(&mut facts);
        }
        Box::pin(async move { Ok(Some(facts)) })
    }

    fn instance_named<'a>(
        &'a self,
        project: i64,
        _name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<InstanceFacts>>> {
        if self.sources.lock().unwrap().contains_key(&project) {
            return Box::pin(async move {
                let facts = self.instance(project).await?;
                Ok(facts.map(|facts| InstanceFacts {
                    project_id: project,
                    ..facts
                }))
            });
        }
        let placed = self.placed.lock().unwrap();
        let copy = placed.as_ref().and_then(|placed| placed.copy.clone());
        Box::pin(async move { Ok(copy) })
    }

    fn create_failure(
        &self,
        id: i64,
    ) -> BoxFuture<'_, HostResult<Option<orbit_extension::CreateFailure>>> {
        let failure = self.placed.lock().unwrap().as_ref().and_then(|placed| {
            let failed = placed
                .copy
                .as_ref()
                .is_some_and(|copy| copy.id == id && copy.status == "failed");
            placed.failure.clone().filter(|_| failed)
        });
        Box::pin(async move { Ok(failure) })
    }

    fn vm_create_refused(&self, _id: i64) -> BoxFuture<'_, HostResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    fn instance_dependencies<'a>(
        &'a self,
        instance: &'a InstanceFacts,
    ) -> BoxFuture<'a, HostResult<orbit_proto::dependencies::Inventory>> {
        self.workspace_scans.lock().unwrap().push(instance.id);
        let (answer, held) = self.workspaces.lock().unwrap()[&instance.id].clone();
        Box::pin(async move {
            if let Some(mut held) = held {
                while held.changed().await.is_ok() {}
            }
            answer
        })
    }

    fn committed_dependencies<'a>(
        &'a self,
        instance: &'a InstanceFacts,
        branch: &'a str,
    ) -> BoxFuture<'a, HostResult<orbit_proto::dependencies::Inventory>> {
        self.scans.lock().unwrap().push(instance.project_id);
        let committed = self
            .sources
            .lock()
            .unwrap()
            .get(&instance.project_id)
            .cloned();
        Box::pin(async move {
            match committed {
                Some(Some(inventory)) => Ok(inventory),
                Some(None) => std::future::pending().await,
                None => Err(Refusal::conflict(
                    "dependencies.checkout_unusable",
                    "No checkout.",
                )),
            }
        })
    }

    /// No relay environment is current: `task:list` rows read Hub state without one.
    fn task_environment(&self, _id: i64) -> BoxFuture<'_, HostResult<Option<String>>> {
        Box::pin(async { Ok(None) })
    }

    fn task_turn(
        &self,
        call: orbit_proto::rpc::TaskTurn,
    ) -> BoxFuture<'_, HostResult<AcceptedTaskTurn>> {
        Box::pin(async move {
            self.awake("conn.instance_unavailable")?;
            self.prompts.lock().unwrap().push(call.prompt.clone());
            self.request_ids.lock().unwrap().push(call.request_id);
            self.home_files.lock().unwrap().push(call.agent_home_files);
            let review = matches!(call.target, rpc::TaskTurnTarget::Review { .. });
            let target = match call.target {
                rpc::TaskTurnTarget::Review {
                    target,
                    commit,
                    base,
                    round,
                    repair,
                    evidence,
                    ..
                } => {
                    self.review_scopes.lock().unwrap().push(ReviewScopes {
                        commit,
                        base,
                        round,
                        repair,
                    });
                    self.review_evidence.lock().unwrap().push(evidence);
                    *target
                }
                target => target,
            };
            self.targets.lock().unwrap().push(target.clone());
            let turn = self.called("task_turn");
            let gate = self.turn_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                self.turn_entered.notify_one();
                gate.notified().await;
            }
            if let Some(refusal) = self.turn_refusal.lock().unwrap().clone() {
                return Err(refusal);
            }
            // A turn on an existing thread is answered on that thread, as the relay does.
            let thread_id = match &target {
                rpc::TaskTurnTarget::Review { .. } => unreachable!(),
                orbit_proto::rpc::TaskTurnTarget::Existing { thread_id }
                | orbit_proto::rpc::TaskTurnTarget::Configure { thread_id, .. } => {
                    thread_id.clone()
                }
                orbit_proto::rpc::TaskTurnTarget::New { .. } => {
                    if review {
                        format!("{}{}", rpc::REVIEW_THREAD, call.request_id)
                    } else {
                        format!("thread-{}", call.request_id)
                    }
                }
            };
            let run_id = if self.conn_runs.load(std::sync::atomic::Ordering::SeqCst) {
                format!("run:{thread_id}:{turn}")
            } else {
                format!("run-{turn}")
            };
            Ok(AcceptedTaskTurn {
                environment_id: "env".into(),
                thread_id,
                run_id,
            })
        })
    }

    fn task_owner_thread(
        &self,
        call: rpc::TaskOwnerThread,
    ) -> BoxFuture<'_, HostResult<rpc::TaskOwnerThreadReply>> {
        let thread_id = format!("orbit-task-owner:{}", call.request_id);
        self.owner_calls.lock().unwrap().push(call);
        self.owner_entered.notify_one();
        let gate = self.owner_gate.lock().unwrap().take();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.notified().await;
            }
            Ok(self.owner_replies.lock().unwrap().pop_front().unwrap_or(
                rpc::TaskOwnerThreadReply::Created {
                    thread_id,
                    created: true,
                },
            ))
        })
    }

    fn host_conn_environment_exists<'a>(
        &'a self,
        environment_id: &'a str,
    ) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async move { Ok(matches!(environment_id, "host-a" | "host-b")) })
    }

    fn file_owner_thread<'a>(
        &'a self,
        environment_id: &'a str,
        thread_id: &'a str,
        project_id: i64,
        _now: chrono::DateTime<chrono::Utc>,
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async move {
            self.filings.lock().unwrap().push((
                environment_id.into(),
                thread_id.into(),
                project_id,
            ));
            Ok(())
        })
    }

    fn task_deliver(
        &self,
        event: orbit_proto::conn::TaskDelivery,
    ) -> BoxFuture<'_, HostResult<rpc::TaskDeliverReply>> {
        let posted = event.wake;
        let attached = event.task.active_agent.is_some();
        self.deliveries.lock().unwrap().push(event);
        let reply = self.delivery_replies.lock().unwrap().pop_front();
        let reply = reply.unwrap_or(rpc::TaskDeliverReply::Delivered {
            posted,
            synced: true,
            attached,
        });
        let gate = self.delivery_gate.lock().unwrap().take();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.notified().await;
            }
            Ok(reply)
        })
    }

    fn instance_check(
        &self,
        instance: i64,
        candidate: Commit,
        commands: orbit_extension::CheckCommands,
        merge_round: Option<MergeRound>,
        order_operation: Option<Uuid>,
    ) -> BoxFuture<'_, HostResult<Checked>> {
        let orbit_extension::CheckCommands {
            project: command,
            objectives,
        } = commands;
        let entered = self.check_entered.lock().unwrap().clone();
        let gate = self.check_gates.lock().unwrap().pop_front().flatten();
        let queued = self.check_results.lock().unwrap().pop_front();
        self.check_calls.lock().unwrap().push(CheckCall {
            instance,
            candidate,
            command,
            objectives,
            merge_round,
            order_operation,
        });
        Box::pin(async move {
            self.awake("instance.check_unavailable")?;
            self.called("instance_check");
            if let Some(entered) = entered {
                entered.notify_one();
            }
            if let Some(gate) = gate {
                gate.notified().await;
            }
            let checked = queued.unwrap_or_else(|| {
                Ok(Checked {
                    objective_results: vec![],
                    project_exit_code: None,
                    deliverables: vec![],
                    exit_code: 0,
                    output: String::new(),
                    report: None,
                })
            })?;
            Ok(checked)
        })
    }

    fn sync_task_head(
        &self,
        _id: i64,
        delivered: Commit,
        published: Commit,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            self.awake("tasks.instance_unavailable")?;
            assert_ne!(delivered, published);
            self.called("sync_task_head");
            Ok(())
        })
    }

    fn prepare_task_merge(
        &self,
        _instance: i64,
        _round: MergeRound,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            self.awake("tasks.instance_unavailable")?;
            self.called("prepare_task_merge");
            self.merge_refusal
                .lock()
                .unwrap()
                .clone()
                .map_or(Ok(()), Err)
        })
    }

    fn task_metrics<'a>(
        &'a self,
        _environment_id: &'a str,
        call: orbit_proto::rpc::TaskMetrics,
    ) -> BoxFuture<'a, HostResult<orbit_proto::rpc::TaskMetricsReply>> {
        Box::pin(async move {
            self.metrics_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.metrics_bases.lock().unwrap().push(call.base_commit);
            // Conn answers what it knew when it was asked, however long the answer takes.
            let reply = self.metrics_reply.lock().unwrap().clone();
            let gate = self.metrics_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.notified().await;
            }
            if let Some(reply) = reply {
                return Ok(reply);
            }
            Err(Refusal::conflict(
                "conn.instance_unavailable",
                "No metrics.",
            ))
        })
    }

    fn task_history<'a>(
        &'a self,
        _environment_id: &'a str,
        call: orbit_proto::rpc::TaskHistory,
    ) -> BoxFuture<'a, HostResult<orbit_proto::rpc::TaskHistoryReply>> {
        Box::pin(async move {
            assert_eq!(call.instance_id, u64::try_from(INSTANCE).unwrap());
            self.called("task_history");
            self.history_calls.lock().unwrap().push(call.clone());
            // As the Hub's: only an awake task instance has a Conn session to read.
            self.awake("conn.instance_unavailable")?;
            let delay = *self.history_delay.lock().unwrap();
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            let answer = self.history.lock().unwrap().clone();
            match answer {
                Some(answer) => answer(&call),
                None => Err(Refusal::new(502, "conn.history_failed", "No history.")),
            }
        })
    }

    fn task_receipt(
        &self,
        call: orbit_proto::rpc::TaskReceipt,
    ) -> BoxFuture<'_, HostResult<ReceiptFile>> {
        Box::pin(async move {
            assert_eq!(call.instance_id, u64::try_from(INSTANCE).unwrap());
            if let Some(refusal) = self.receipt_refusal.lock().unwrap().clone() {
                return Err(refusal);
            }
            let handoff = call.handoff.to_string();
            self.receipt_reads.lock().unwrap().push(handoff.clone());
            let file = self
                .receipts
                .lock()
                .unwrap()
                .get(&handoff)
                .cloned()
                .unwrap_or(ReceiptFile::Missing);
            let gate = self.receipt_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.notified().await;
            }
            Ok(file)
        })
    }

    fn task_work(
        &self,
        call: orbit_proto::rpc::TaskWork,
    ) -> BoxFuture<'_, HostResult<orbit_proto::conn::Work>> {
        Box::pin(async move {
            assert_eq!(call.instance_id, u64::try_from(INSTANCE).unwrap());
            self.called("task_work");
            self.work_reads.lock().unwrap().push(self.power());
            // As the Hub's: only an awake task instance has a Conn session to read.
            self.awake("conn.instance_unavailable")?;
            if let Some(error) = self.work_failure.lock().unwrap().take() {
                return Err(error);
            }
            self.work_reply
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| Ok(self.delivered_work()))
        })
    }

    fn task_turn_status<'a>(
        &'a self,
        _instance_id: i64,
        _environment_id: &'a str,
        _thread_id: &'a str,
        run_id: &'a str,
        base_commit: Option<&'a str>,
    ) -> BoxFuture<'a, HostResult<TaskTurnStatus>> {
        Box::pin(async move {
            let about_run = self.run_states.lock().unwrap().clone();
            if let Some(about_run) = about_run {
                return Ok(TaskTurnStatus::Active {
                    usage: None,
                    line_diff: None,
                    activity: Some(Box::new(about_run(run_id))),
                });
            }
            self.metrics_bases
                .lock()
                .unwrap()
                .push(base_commit.map(str::to_owned));
            self.turn_status_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let gate = self.turn_status_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.notified().await;
            }
            let status = self
                .turn_status
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(TaskTurnStatus::Unknown);
            Ok(status)
        })
    }

    fn wake_task_slots(&self, instance: i64) -> BoxFuture<'_, HostResult<TaskSlots>> {
        Box::pin(async move {
            // As core does: the slots other wakes claimed are taken, those of this one are not.
            let claimed = wake::claimed_on("dev").await;
            let needed = |id: i64| {
                let own = self.needed_task_slots.lock().unwrap().get(&id).copied();
                own.unwrap_or(1 + usize::from(*self.nested_fleet.lock().unwrap()))
            };
            let others = claimed.into_iter().filter(|id| *id != instance);
            Ok(TaskSlots {
                used: *self.used_task_slots.lock().unwrap() + others.map(needed).sum::<usize>(),
                needed: needed(instance),
            })
        })
    }

    fn mac_task_nodes(&self) -> BoxFuture<'_, HostResult<Vec<NodeFacts>>> {
        let capacity = *self.mac_capacity.lock().unwrap();
        Box::pin(async move {
            let Some(capacity) = capacity else {
                return Ok(Vec::new());
            };
            let mut mac = self.node("mini").await?.unwrap();
            mac.max_concurrent_vms = capacity;
            Ok(vec![mac])
        })
    }

    fn linux_task_nodes(&self) -> BoxFuture<'_, HostResult<Vec<LinuxTaskNode>>> {
        Box::pin(async move {
            Ok(vec![LinuxTaskNode {
                name: "dev".into(),
                task_instances: Some(true),
            }])
        })
    }

    fn export_task_branch(
        &self,
        _instance: i64,
        _commit: Commit,
    ) -> BoxFuture<'_, HostResult<Vec<u8>>> {
        Box::pin(async move {
            self.awake("tasks.instance_unavailable")?;
            self.called("export_task_branch");
            Ok(Vec::new())
        })
    }

    fn preserve_task_branch(
        &self,
        _instance: i64,
        commit: Commit,
    ) -> BoxFuture<'_, HostResult<orbit_extension::TaskBranchBundle>> {
        Box::pin(async move {
            self.awake("tasks.instance_unavailable")?;
            self.called("preserve_task_branch");
            if let Some(work) = self.work_after_export.lock().unwrap().pop_front() {
                *self.work_reply.lock().unwrap() = Some(Ok(work));
            }
            if let Some(refusal) = self.preserve_refusal.lock().unwrap().clone() {
                return Err(refusal);
            }
            Ok(orbit_extension::TaskBranchBundle {
                repository: "https://github.com/acme/shop.git".into(),
                branch: NAME.into(),
                base_branch: "main".into(),
                base: Commit::parse(BASE).unwrap(),
                bundle: format!("bundle of {}", commit.as_str()).into_bytes(),
            })
        })
    }

    fn push_task_branch(
        &self,
        _instance: i64,
        _commit: Commit,
        expected_head: Option<Commit>,
        _bundle: Vec<u8>,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            self.push_heads.lock().unwrap().push(expected_head);
            self.called("push_task_branch");
            Ok(())
        })
    }

    fn prove_base_update(
        &self,
        _project: i64,
        update: BaseUpdate,
    ) -> BoxFuture<'_, HostResult<BaseUpdateVerdict>> {
        Box::pin(async move {
            self.base_updates.lock().unwrap().push(update);
            self.base_update.lock().unwrap().clone().ok_or_else(|| {
                Refusal::conflict("tasks.base_update_unavailable", "No Git objects.")
            })
        })
    }

    fn ready_task_pull_request(
        &self,
        _instance: i64,
        review: ReviewedPullRequest,
    ) -> BoxFuture<'_, HostResult<PublishedPullRequest>> {
        Box::pin(async move {
            self.called("ready_task_pull_request");
            if let Some(refusal) = self.publish_refusal.lock().unwrap().clone() {
                return Err(refusal);
            }
            if review.pull_request.is_none() || !review.preserve_body {
                *self.pull_text.lock().unwrap() = review.body;
            }
            Ok(PublishedPullRequest {
                pull_request: TaskPullRequest {
                    number: 7,
                    url: "https://github.com/acme/shop/pull/7".into(),
                    commit: review.commit,
                },
                repository_id: Some(REPOSITORY_ID),
            })
        })
    }

    fn restricted_instance<'a>(
        &'a self,
        _project: i64,
        _name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<i64>>> {
        let id = self
            .placed
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|placed| placed.copy.as_ref())
            .filter(|copy| copy.restricted)
            .map(|copy| copy.id);
        Box::pin(async move { Ok(id) })
    }

    fn check_linux_task_placement<'a>(
        &'a self,
        _project: i64,
        name: &'a str,
        excluded: Option<&'a str>,
    ) -> BoxFuture<'a, HostResult<()>> {
        if let Some(error) = self.placement_error.lock().unwrap().clone() {
            return Box::pin(async move { Err(error) });
        }
        let mut full = self.full_once.lock().unwrap();
        if let Some(at) = full.iter().position(|full| full == name) {
            full.remove(at);
            return Box::pin(async {
                let code = orbit_extension::INSTANCE_TASK_CAPACITY_REACHED;
                Err(Refusal::new(429, code, "No free slot."))
            });
        }
        drop(full);
        let refusal = excluded.and_then(|_| {
            let placed = self.placed.lock().unwrap();
            placed.as_ref().and_then(|placed| placed.lost.clone())
        });
        Box::pin(async move { refusal.map_or(Ok(()), Err) })
    }

    fn other_linux_task_node<'a>(
        &'a self,
        _project: i64,
        _node: &'a str,
    ) -> BoxFuture<'a, HostResult<bool>> {
        let answer = {
            let placed = self.placed.lock().unwrap();
            placed.as_ref().and_then(|placed| placed.elsewhere.clone())
        };
        Box::pin(async move { answer.unwrap_or(Ok(true)) })
    }

    fn instance_clone(
        &self,
        clone: RestrictedClone,
    ) -> BoxFuture<'_, HostResult<(i64, OperationFacts)>> {
        self.cloned_names.lock().unwrap().push(clone.name.clone());
        // A start reaches core's clone and fails there cleanly: no copy is made.
        self.clones
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let refusal = self.clone_refusal.lock().unwrap().clone();
        let gate = self.clone_gate.lock().unwrap().take();
        let entered = Arc::clone(&self.clone_entered);
        let succeeds = self
            .clone_succeeds
            .load(std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            if let Some(gate) = gate {
                entered.notify_one();
                gate.notified().await;
            }
            // Core commits the caller's claim with a fresh copy, and never for a copy it already holds.
            let fresh = {
                let placed = self.placed.lock().unwrap();
                placed.as_ref().is_some_and(|placed| placed.copy.is_none())
            };
            if refusal.is_none()
                && fresh
                && let Some(elsewhere) = &clone.elsewhere
            {
                tasks::transaction((elsewhere.admitted)()).await?;
            }
            if refusal.is_none()
                && let Some(placed) = self.placed.lock().unwrap().as_mut()
            {
                return Ok(placed.create(&clone));
            }
            if succeeds && refusal.is_none() {
                return Ok((
                    INSTANCE,
                    OperationFacts {
                        id: Uuid::new_v4(),
                        kind: "instance.create".into(),
                        node: "dev".into(),
                        status: OperationStatus::Succeeded,
                        error: None,
                        error_code: None,
                        input: Value::Null,
                    },
                ));
            }
            Err(refusal.unwrap_or_else(|| {
                Refusal::conflict(
                    "instance.default_missing",
                    "The Project has no default Instance.",
                )
            }))
        })
    }

    fn instance_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<Option<OperationFacts>>> {
        Box::pin(async move {
            self.called("instance_destroy");
            let before = self.before_destroy.lock().unwrap().take();
            if let Some(before) = before {
                before().await;
            }
            if let Some(refusal) = self.destroy_refusal.lock().unwrap().clone() {
                return Err(refusal);
            }
            if let Some(placed) = self.placed.lock().unwrap().as_mut() {
                placed.copy = None;
            }
            Ok(None)
        })
    }

    fn instance_wake(&self, id: i64, files: Vec<AgentHomeFile>) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            self.called("instance_wake");
            self.wake_files.lock().unwrap().push(files);
            self.wake_instances.lock().unwrap().push(id);
            if self.vm_full.lock().unwrap().contains(&id) {
                return Err(Refusal::conflict(
                    orbit_proto::instance::INSTANCE_VM_LIMIT_REACHED,
                    "The Mac runs two VMs.",
                ));
            }
            let gate = self.gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.notified().await;
            }
            // The wake waits for a park's sleep Operation to end, as core's waits for any Operation that holds the
            // task instance.
            while *self.parking.lock().unwrap() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            // The wake waits for a running sleep to end: then the task instance sleeps.
            if std::mem::take(&mut *self.sleeping.lock().unwrap()) {
                *self.power.lock().unwrap() = "asleep";
            }
            // As core does: a copy that fell asleep since its wake was admitted without slots stays asleep.
            if self.power() == "asleep"
                && self.node_task_slots.lock().unwrap().is_some()
                && !wake::claimed_on("dev").await.contains(&id)
            {
                self.called("instance_wake_refused");
                let code = orbit_extension::INSTANCE_TASK_CAPACITY_REACHED;
                return Err(Refusal::new(429, code, "It holds no task slots."));
            }
            let error = self.wake_error.lock().unwrap().clone();
            mac_power("instance.wake", error.is_none().then_some("awake")).await?;
            if let Some(error) = error {
                return Err(Refusal::new(503, "instance.wake_failed", error));
            }
            tasks_store::sql("UPDATE instances SET power = 'awake' WHERE id = ?1")?
                .bind(id)
                .statement()
                .await
                .map_err(crate::database_error)?;
            *self.power.lock().unwrap() = "awake";
            Ok(())
        })
    }

    fn instance_sleep_frozen(&self, id: i64) -> BoxFuture<'_, HostResult<Option<OperationFacts>>> {
        Box::pin(async move {
            self.called("instance_sleep_frozen");
            if self.power() != "awake" {
                return Ok(None);
            }
            // The Operation holds the task instance from its record on; the power reads awake until it ends.
            *self.sleeping.lock().unwrap() = true;
            *self.parking.lock().unwrap() = true;
            let gate = self.sleep_gate.lock().unwrap().clone();
            let refusal = *self.sleep_refusal.lock().unwrap();
            let locks = Arc::clone(&self.task_locks);
            let job = async move {
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                let fake = laravel::container::resolve::<Fake>().await.unwrap();
                if locks.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                    *fake.locked_during_sleep.lock().unwrap() = true;
                }
                mac_power("instance.sleep", refusal.is_none().then_some("asleep")).await?;
                if refusal.is_none() {
                    tasks_store::sql("UPDATE instances SET power = 'asleep' WHERE id = ?1")?
                        .bind(id)
                        .statement()
                        .await
                        .map_err(crate::database_error)?;
                    *fake.power.lock().unwrap() = "asleep";
                }
                *fake.sleeping.lock().unwrap() = false;
                *fake.parking.lock().unwrap() = false;
                match refusal {
                    Some(code) => Err(Refusal::conflict(code, "The task instance stays awake.")),
                    None => Ok(()),
                }
            };
            self.start_internal_operation("instance.sleep", HostLock::new(()), Box::pin(job))
                .await
                .map(Some)
        })
    }

    fn process<'a>(
        &'a self,
        node: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<ProcessFacts>>> {
        unreachable!("process")
    }

    fn process_create(&self, process: DockerProcess) -> BoxFuture<'_, HostResult<OperationFacts>> {
        unreachable!("process_create")
    }

    fn docker_process_control(
        &self,
        id: i64,
        target: StartProcess,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        unreachable!("docker_process_control")
    }

    fn process_update_image(
        &self,
        id: i64,
        image: String,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        unreachable!("process_update_image")
    }

    fn process_reconcile_docker(
        &self,
        id: i64,
        process: DockerProcess,
    ) -> BoxFuture<'_, HostResult<Option<OperationFacts>>> {
        unreachable!("process_reconcile_docker")
    }

    fn process_reconcile_starts<'a>(
        &'a self,
        id: i64,
        process: &'a DockerProcess,
    ) -> BoxFuture<'a, HostResult<bool>> {
        unreachable!("process_reconcile_starts")
    }

    fn process_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>> {
        unreachable!("process_destroy")
    }

    fn docker_process_state<'a>(
        &'a self,
        process: &'a ProcessFacts,
    ) -> BoxFuture<'a, HostResult<Option<String>>> {
        unreachable!("docker_process_state")
    }

    fn docker_available<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<bool>> {
        unreachable!("docker_available")
    }

    fn open_node_exposures(
        &self,
        exposures: Vec<orbit_extension::NodeExposure>,
    ) -> BoxFuture<'_, HostResult<orbit_extension::OpenPorts>> {
        unreachable!("open_node_exposures")
    }

    fn keep_node_exposures(
        &self,
        exposures: Vec<orbit_extension::NodeExposure>,
    ) -> BoxFuture<'_, HostResult<()>> {
        unreachable!("keep_node_exposures")
    }

    fn metrics_exporter_converge<'a>(
        &'a self,
        node: &'a str,
        input: ExporterConverge,
    ) -> BoxFuture<'a, HostResult<ExporterConverged>> {
        unreachable!("metrics_exporter_converge")
    }

    fn metrics_exporter_remove<'a>(
        &'a self,
        node: &'a str,
        unit: orbit_extension::ExporterUnit,
    ) -> BoxFuture<'a, HostResult<()>> {
        unreachable!("metrics_exporter_remove")
    }

    fn metrics_cadvisor_converge<'a>(
        &'a self,
        node: &'a str,
        input: orbit_extension::CadvisorConverge,
    ) -> BoxFuture<'a, HostResult<Result<(), Refusal>>> {
        unreachable!("metrics_cadvisor_converge")
    }

    fn metrics_cadvisor_remove<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<()>> {
        unreachable!("metrics_cadvisor_remove")
    }

    fn metrics_caddy_configure<'a>(
        &'a self,
        node: &'a str,
        listener: Option<CaddyMetricsListener>,
    ) -> BoxFuture<'a, HostResult<bool>> {
        unreachable!("metrics_caddy_configure")
    }

    fn metrics_caddy_targets<'a>(
        &'a self,
        node: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<CaddyMetricsTargets>>> {
        unreachable!("metrics_caddy_targets")
    }

    fn dashboard_access<'a>(
        &'a self,
        caller: &'a orbit_extension::Caller,
        scope: orbit_extension::dashboard::Scope,
    ) -> BoxFuture<'a, HostResult<Option<orbit_extension::dashboard::Access>>> {
        unreachable!("dashboard_access")
    }

    fn metrics_dashboard<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a orbit_extension::dashboard::Query,
    ) -> BoxFuture<'a, HostResult<orbit_extension::dashboard::Reply>> {
        unreachable!("metrics_dashboard")
    }

    fn metrics_routes<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a orbit_extension::dashboard::routes::Query,
    ) -> BoxFuture<'a, HostResult<orbit_extension::dashboard::routes::Reply>> {
        unreachable!("metrics_routes")
    }

    fn metrics_runs<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a orbit_extension::dashboard::runs::Query,
    ) -> BoxFuture<'a, HostResult<orbit_extension::dashboard::runs::Reply>> {
        unreachable!("metrics_runs")
    }

    fn metrics_databases<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a orbit_extension::dashboard::databases::Query,
    ) -> BoxFuture<'a, HostResult<orbit_extension::dashboard::databases::Reply>> {
        unreachable!("metrics_databases")
    }

    fn metrics_processes<'a>(
        &'a self,
        _node_id: &'a str,
        _query: &'a orbit_extension::dashboard::processes::Query,
    ) -> BoxFuture<'a, HostResult<orbit_extension::dashboard::processes::Reply>> {
        unreachable!("metrics_processes")
    }

    fn metrics_task_facts<'a>(
        &'a self,
        node_id: &'a str,
        call: &'a orbit_extension::task_insights::FactsCall,
    ) -> BoxFuture<'a, HostResult<orbit_extension::task_insights::Cursor>> {
        unreachable!("metrics_task_facts")
    }

    fn metrics_task_report<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a orbit_extension::task_insights::Query,
    ) -> BoxFuture<'a, HostResult<orbit_extension::task_insights::Reply>> {
        unreachable!("metrics_task_report")
    }

    fn metrics_task_rolling<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a orbit_extension::task_insights::RollingQuery,
    ) -> BoxFuture<'a, HostResult<orbit_extension::task_insights::RollingReply>> {
        unreachable!("metrics_task_rolling")
    }

    fn metrics_advisories<'a>(
        &'a self,
        node_id: &'a str,
        query: &'a orbit_proto::advisories::Query,
    ) -> BoxFuture<'a, HostResult<orbit_proto::advisories::Reply>> {
        unreachable!("metrics_advisories")
    }

    fn metrics_advisories_assess<'a>(
        &'a self,
        node_id: &'a str,
        call: &'a orbit_proto::advisories::Assess,
    ) -> BoxFuture<'a, HostResult<orbit_proto::advisories::Assessment>> {
        unreachable!("metrics_advisories_assess")
    }

    fn package_observations(&self) -> BoxFuture<'_, HostResult<Vec<(String, String)>>> {
        unreachable!("package_observations")
    }

    fn observed_packages<'a>(
        &'a self,
        node_id: &'a str,
    ) -> BoxFuture<'a, HostResult<Vec<orbit_extension::ObservedPackage>>> {
        unreachable!("observed_packages")
    }

    fn observed_package(
        &self,
        id: i64,
    ) -> BoxFuture<'_, HostResult<Option<orbit_extension::ObservedPackage>>> {
        unreachable!("observed_package")
    }

    fn instance_reach(
        &self,
        id: i64,
    ) -> BoxFuture<'_, HostResult<Option<orbit_extension::InstanceReach>>> {
        unreachable!("instance_reach")
    }

    fn metrics_advisories_refresh<'a>(
        &'a self,
        node_id: &'a str,
    ) -> BoxFuture<'a, HostResult<Vec<orbit_proto::advisories::Feed>>> {
        unreachable!("metrics_advisories_refresh")
    }

    fn web_instances<'a>(&'a self, node: &'a str) -> BoxFuture<'a, HostResult<Vec<i64>>> {
        unreachable!("web_instances")
    }

    fn route<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, HostResult<Option<RouteFacts>>> {
        let route = self
            .preview_route
            .lock()
            .unwrap()
            .clone()
            .filter(|route| route.domain == domain);
        Box::pin(async move { Ok(route) })
    }

    fn instance_public_proxies(&self, instance: i64) -> BoxFuture<'_, HostResult<Vec<RouteFacts>>> {
        unreachable!("instance_public_proxies")
    }

    fn route_create(&self, route: RouteCreate) -> BoxFuture<'_, HostResult<(i64, OperationFacts)>> {
        unreachable!("route_create")
    }

    fn route_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>> {
        unreachable!("route_destroy")
    }

    fn operation(&self, id: Uuid) -> BoxFuture<'_, HostResult<Option<OperationFacts>>> {
        Box::pin(async move { Ok(self.find(id)) })
    }

    fn start_operation_with_input(
        &self,
        kind: &'static str,
        input: Value,
        lock: HostLock,
        job: BoxFuture<'static, HostResult<OperationOutput>>,
    ) -> BoxFuture<'_, HostResult<axum::response::Response>> {
        // `task:complete` and `task:cancel` run here; their job runs as an internal Operation's would.
        Box::pin(async move {
            self.start_internal_operation_with_input(kind, input, lock, job)
                .await?;
            Ok(axum::response::IntoResponse::into_response(
                axum::http::StatusCode::ACCEPTED,
            ))
        })
    }

    fn start_admitted_operation_with_input(
        &self,
        kind: &'static str,
        input: Value,
        lock: HostLock,
        admit: AdmitOperation,
        job: BoxFuture<'static, HostResult<OperationOutput>>,
    ) -> BoxFuture<'_, HostResult<axum::response::Response>> {
        Box::pin(async move {
            let id = Uuid::new_v4();
            admit(id).await?;
            self.start_operation_with_input(kind, input, lock, job)
                .await
        })
    }

    fn accepted_operation(
        &self,
        id: Uuid,
    ) -> BoxFuture<'_, HostResult<Option<axum::response::Response>>> {
        Box::pin(async move {
            Ok(self.find(id).map(|facts| {
                axum::response::IntoResponse::into_response((
                    axum::http::StatusCode::ACCEPTED,
                    axum::Json(json!({"data": {"id": facts.id, "kind": facts.kind}})),
                ))
            }))
        })
    }

    fn start_internal_operation_with_input(
        &self,
        kind: &'static str,
        input: Value,
        lock: HostLock,
        job: BoxFuture<'static, HostResult<OperationOutput>>,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        // The Operation holds its lock until its job ends; a Fake keeps only the results tests read.
        let id = Uuid::new_v4();
        let outputs = Arc::clone(&self.outputs);
        let job = Box::pin(async move {
            let result = job.await.map(|output| {
                outputs.lock().unwrap().insert(id, output.into_json());
            });
            drop(lock);
            result
        });
        Box::pin(async move {
            let facts = OperationFacts {
                id,
                kind: kind.into(),
                node: "dev".into(),
                status: OperationStatus::Running,
                error: None,
                error_code: None,
                input: input.clone(),
            };
            self.operations.lock().unwrap().push(Run {
                facts: facts.clone(),
                input: input.clone(),
                job: Some(laravel::task::spawn(job)),
            });
            Ok(facts)
        })
    }

    fn start_admitted_internal_operation_with_input(
        &self,
        kind: &'static str,
        input: Value,
        lock: HostLock,
        admit: AdmitOperation,
        job: BoxFuture<'static, HostResult<OperationOutput>>,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            let mut facts = OperationFacts {
                id: Uuid::new_v4(),
                kind: kind.into(),
                node: "dev".into(),
                status: OperationStatus::Running,
                error: None,
                error_code: None,
                input: input.clone(),
            };
            let op_id = facts.id;
            // As the Hub does, `admit` writes in one transaction that rolls back whole when it refuses.
            if let Err(refusal) = crate::tasks::transaction(async {
                tasks_store::sql(
                    "INSERT INTO operations (id, kind, status) VALUES (?1, ?2, 'running')",
                )?
                .bind(op_id.to_string())
                .bind(kind)
                .statement()
                .await
                .map_err(crate::database_error)?;
                admit(op_id).await
            })
            .await
            {
                facts.status = OperationStatus::Failed;
                facts.error = Some(refusal.message.clone());
                facts.error_code = Some(refusal.code.to_owned());
                self.operations.lock().unwrap().push(Run {
                    facts,
                    input,
                    job: None,
                });
                return Err(refusal);
            }
            // The Operation holds its lock until its job ends.
            let job = Box::pin(async move {
                let result = job.await.map(drop);
                let status = if result.is_ok() {
                    "succeeded"
                } else {
                    "failed"
                };
                let _ = tasks_store::sql(
                    "UPDATE operations SET status = ?2, finished_at = ?3 WHERE id = ?1",
                )
                .unwrap()
                .bind(op_id.to_string())
                .bind(status)
                .bind(tasks_store::ts(Utc::now()))
                .statement()
                .await;
                drop(lock);
                result
            });
            self.operations.lock().unwrap().push(Run {
                facts: facts.clone(),
                input: input.clone(),
                job: Some(laravel::task::spawn(job)),
            });
            Ok(facts)
        })
    }

    fn commit_project_operation<'a>(
        &'a self,
        kind: &'static str,
        project: i64,
        commit: BoxFuture<'a, HostResult<bool>>,
    ) -> BoxFuture<'a, HostResult<()>> {
        // A task's end asks Tasks to end the Project's finished shared repairs; the fixture records no Operation.
        Box::pin(async move { commit.await.map(drop) })
    }

    fn cancel_operation(&self, id: Uuid) {
        unreachable!("cancel_operation")
    }

    fn wait_operation(
        &self,
        id: Uuid,
        _timeout: Duration,
    ) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            self.settle(id)
                .await
                .ok_or_else(|| Refusal::new(404, "not_found", "No such Operation."))
        })
    }

    fn try_lock(&self, _extension: &'static str, key: &str) -> HostResult<HostLock> {
        if self.busy.lock().unwrap().iter().any(|busy| busy == key) {
            return Err(Refusal::conflict(
                "extension.busy",
                "Another request holds this extension resource.",
            ));
        }
        // A task's wake lock is real here, as in `lock`.
        if key.starts_with("wake:") {
            let lock = Arc::clone(
                self.wake_locks
                    .lock()
                    .unwrap()
                    .entry(key.to_owned())
                    .or_default(),
            );
            return lock.try_lock_owned().map(HostLock::new).map_err(|_| {
                Refusal::conflict(
                    "extension.busy",
                    "Another request holds this extension resource.",
                )
            });
        }
        Ok(HostLock::new(()))
    }

    fn lock<'a>(
        &'a self,
        _extension: &'static str,
        key: &str,
    ) -> BoxFuture<'a, HostResult<HostLock>> {
        let barrier = self.task_lock_barriers.lock().unwrap().remove(key);
        // Only a task's wake lock is real here: one wake runs per task at a time.
        let wake = key.starts_with("wake:").then(|| {
            Arc::clone(
                self.wake_locks
                    .lock()
                    .unwrap()
                    .entry(key.to_owned())
                    .or_default(),
            )
        });
        let locks = Arc::clone(&self.task_locks);
        Box::pin(async move {
            if let Some(barrier) = barrier {
                barrier.wait().await;
            }
            Ok(match wake {
                Some(lock) => HostLock::new(lock.lock_owned().await),
                None => HostLock::new(TaskLock::held(locks)),
            })
        })
    }

    fn extension_enabled<'a>(&'a self, _slug: &'a str) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async { Ok(true) })
    }

    fn enabled_dependents<'a>(&'a self, slug: &'a str) -> BoxFuture<'a, HostResult<Vec<String>>> {
        unreachable!("enabled_dependents")
    }

    fn publish_live(&self, event: PendingEvent) -> BoxFuture<'_, HostResult<()>> {
        let (kind, _, _, data) = event.into_parts();
        let data = serde_json::from_slice(&data).unwrap();
        self.live_events.lock().unwrap().push((kind, data));
        Box::pin(async { Ok(()) })
    }

    fn purge_archived_annotations<'a>(
        &'a self,
        task_ids: &'a [i64],
    ) -> BoxFuture<'a, HostResult<()>> {
        // The Fake keeps no annotations: it records the call.
        Box::pin(async move {
            if let Some(refusal) = self.annotation_purge_refusal.lock().unwrap().clone() {
                return Err(refusal);
            }
            self.annotation_purges
                .lock()
                .unwrap()
                .push(task_ids.to_vec());
            Ok(())
        })
    }

    fn drain_annotation_purge(&self) -> BoxFuture<'_, HostResult<usize>> {
        Box::pin(async move {
            self.annotation_drains
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.annotation_drain_refusal.lock().unwrap().clone() {
                Some(refusal) => Err(refusal),
                None => Ok(0),
            }
        })
    }

    fn task_ended(
        &self,
        task: i64,
        end: orbit_extension::task_groups::TaskEnd,
    ) -> BoxFuture<'_, HostResult<()>> {
        // The Fake keeps no Project schedules: it records the call.
        self.task_ends.lock().unwrap().push((task, end));
        Box::pin(async { Ok(()) })
    }

    fn count_ended_task<'a>(
        &'a self,
        ended: &'a orbit_extension::counters::EndedTask,
    ) -> BoxFuture<'a, HostResult<()>> {
        // The counters are the Hub's, and its own tests prove them.
        Box::pin(async { Ok(()) })
    }

    fn count_delivered_merge(
        &self,
        project: i64,
        delay: Duration,
    ) -> BoxFuture<'_, HostResult<()>> {
        self.delivered.lock().unwrap().push((project, delay));
        Box::pin(async { Ok(()) })
    }

    fn count_task_merge(
        &self,
        project: i64,
        cycle_ms: Option<u64>,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn count_task_review(
        &self,
        project: i64,
        verdict: orbit_extension::counters::ReviewVerdict,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn expect_task_models<'a>(
        &'a self,
        models: &'a [orbit_extension::counters::ModelLabel],
    ) -> BoxFuture<'a, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn event_counters(
        &self,
    ) -> BoxFuture<'_, HostResult<orbit_extension::counters::EventCounters>> {
        unreachable!("event_counters")
    }

    fn bus_metrics(
        &self,
        _inspect_timeout: Duration,
    ) -> BoxFuture<'_, orbit_extension::BusMetrics> {
        unreachable!("bus_metrics")
    }
}

/// The merge queue as Tasks runs it for a published task.
#[derive(Default)]
struct MergeQueue {
    restores: Mutex<Vec<Commit>>,
    restore_error: Mutex<Option<Refusal>>,
    /// The live pull request `conflict_pull` answers with, if a test sets one.
    live: Mutex<Option<orbit_extension::task_merge::LivePullRequest>>,
    /// Answers `conflict_pull` gives first, in order, before `live`.
    answers: Mutex<std::collections::VecDeque<orbit_extension::task_merge::LivePullRequest>>,
    /// How many times `conflict_pull` read the pull request.
    reads: Mutex<usize>,
    /// Each task the queue was told was published, in order.
    published: Mutex<Vec<i64>>,
    publication_complete: tokio::sync::Notify,
    /// GitHub's answer to `pull_state`; unset, GitHub cannot be read.
    state: Mutex<Option<HostResult<orbit_extension::task_merge::PullRequestState>>>,
    /// How many times `pull_state` read the pull request.
    state_reads: Mutex<usize>,
    /// GitHub's answer to `cancellable_pull_request`; unset, the pull request is open.
    cancellable: Mutex<Option<HostResult<orbit_extension::task_merge::PullRequestState>>>,
    /// GitHub's answer to `close_pull_request`; unset, the pull request closes.
    close: Mutex<Option<HostResult<orbit_extension::task_merge::PullRequestState>>>,
    /// Runs once while the next pull request closes, as an agent that is still at work does.
    during_close: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Each pull request `close_pull_request` closed, in order, with the Host steps called before it.
    closed: Mutex<Vec<(u64, Vec<&'static str>)>>,
}

async fn wait_for_publication() {
    let queue = laravel::resolve::<MergeQueue>().await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        queue.publication_complete.notified(),
    )
    .await
    .unwrap();
}

impl TaskMergeQueue for MergeQueue {
    fn restore_draft(
        &self,
        _task: i64,
        _previous: orbit_extension::TaskPullRequest,
        next: Commit,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            self.restores.lock().unwrap().push(next);
            self.restore_error
                .lock()
                .unwrap()
                .take()
                .map_or(Ok(()), Err)
        })
    }
    fn github_event(
        &self,
        _project: i64,
        _event: orbit_extension::task_merge::MergeEvent,
    ) -> BoxFuture<'_, HostResult<usize>> {
        unreachable!("github_event")
    }

    fn task_published(&self, task: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            self.published.lock().unwrap().push(task);
            // A fixture with a live draft can exercise the publication callback
            // all the way through locked conflict admission.
            let live = self.live.lock().unwrap().clone();
            if let Some(pull) = live.filter(|pr| pr.draft) {
                let fake: Arc<Fake> = laravel::resolve::<Fake>().await.unwrap().into();
                assert_eq!(fake.task_locks.load(std::sync::atomic::Ordering::SeqCst), 0);
                crate::conflict::event(fake.host(), task, pull.number, pull.mergeable).await?;
            }
            self.publication_complete.notify_one();
            Ok(())
        })
    }

    fn conflict_pull(
        &self,
        _project: i64,
        _number: u64,
    ) -> BoxFuture<'_, HostResult<orbit_extension::task_merge::LivePullRequest>> {
        Box::pin(async move {
            *self.reads.lock().unwrap() += 1;
            let answer = self.answers.lock().unwrap().pop_front();
            answer
                .or_else(|| self.live.lock().unwrap().clone())
                .ok_or_else(|| Refusal::new(503, "github.unavailable", "No live pull request."))
        })
    }

    fn pull_state(
        &self,
        _project: i64,
        _number: u64,
    ) -> BoxFuture<'_, HostResult<orbit_extension::task_merge::PullRequestState>> {
        Box::pin(async move {
            *self.state_reads.lock().unwrap() += 1;
            self.state.lock().unwrap().clone().unwrap_or_else(|| {
                Err(Refusal::new(
                    503,
                    "tasks.pr_merge.github",
                    "GitHub is down.",
                ))
            })
        })
    }

    fn cancellable_pull_request(
        &self,
        _project: i64,
        _number: u64,
    ) -> BoxFuture<'_, HostResult<orbit_extension::task_merge::PullRequestState>> {
        Box::pin(async move {
            self.cancellable
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(Ok(orbit_extension::task_merge::PullRequestState::Open))
        })
    }

    fn close_pull_request(
        &self,
        _project: i64,
        number: u64,
    ) -> BoxFuture<'_, HostResult<orbit_extension::task_merge::PullRequestState>> {
        Box::pin(async move {
            let before = laravel::container::resolve::<Fake>().await.unwrap().calls();
            self.closed.lock().unwrap().push((number, before));
            if let Some(meanwhile) = self.during_close.lock().unwrap().take() {
                meanwhile();
            }
            self.close.lock().unwrap().clone().unwrap_or(Ok(
                orbit_extension::task_merge::PullRequestState::ClosedUnmerged,
            ))
        })
    }

    fn withdraw(&self, _project: i64, _number: u64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn start(&self, _task: i64, _pull_request: u64) -> BoxFuture<'_, HostResult<OperationFacts>> {
        unreachable!("start")
    }
}

/// The test database with one [`Fake`] bound as the Hub's Host, so live events and the steps both reach it, a
/// [`MergeQueue`] that starts no round until a test gives it one, and the queue workers that admit wakes and starts.
pub(crate) fn app() -> Application {
    crate::tests::app_with(|services| {
        register(services);
        services.instance(crate::queue::Queues::default());
    })
}

/// [`app`] without the queue workers, for tests that do what the workers do step by step.
pub(crate) fn undrained_app() -> Application {
    crate::tests::app_with(register)
}

/// The services of [`app`], for a test app that adds its own.
pub(crate) fn register(services: &mut laravel::container::Registrar) {
    {
        services.instance(orbit_ext_ai_router::SnapshotFixture::default());
        services.instance(crate::wake::WakeState::default());
        services.instance(crate::park::ParkState::default());
        services.instance(crate::deliveries::Dispatcher::default());
        // Each test app has its own start workers: tests that run at once and share task IDs never skip a resume.
        services.instance(crate::lifecycle::Starts::default());
        services.singleton(|_| async { Ok(Fake::default()) });
        services.singleton_as(|app| async move {
            let fake: Arc<Fake> = app.resolve::<Fake>().await?;
            let host: Arc<dyn Host> = fake;
            Ok(host)
        });
        services.singleton(|_| async { Ok(MergeQueue::default()) });
        services.singleton_as(|app| async move {
            let queue: Arc<MergeQueue> = app.resolve::<MergeQueue>().await?;
            let queue: Arc<dyn TaskMergeQueue> = queue;
            Ok(queue)
        });
    }
}

/// Feed #953's contract cases through the real snapshot decoder and family resolver.
pub(crate) async fn catalog(case: &str) {
    tasks_store::sql("INSERT OR IGNORE INTO ai_router_setups (id) VALUES (1)")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let fixture = laravel::resolve::<orbit_ext_ai_router::SnapshotFixture>()
        .await
        .unwrap();
    let cases: Value =
        serde_json::from_str(include_str!("../../../../contracts/ai-router-models.json")).unwrap();
    let answer = &cases[case]["answer"];
    let mut offered = std::collections::BTreeMap::<&str, Vec<&str>>::new();
    for row in answer["data"].as_array().unwrap() {
        offered
            .entry(row["provider"].as_str().unwrap())
            .or_default()
            .push(row["id"].as_str().unwrap());
    }
    *fixture.0.lock().unwrap() = Some(
        serde_json::to_vec(&json!({
            "collected_at":"2026-12-22T00:00:00Z", "accounts":[], "providers":[],
            "models":answer["data"], "catalog":answer["catalog"],
            "released":answer["released"], "offered":offered,
        }))
        .unwrap(),
    );
}

/// The test's Fake, its task instance `power`.
pub(crate) async fn fake(power: &'static str) -> Arc<Fake> {
    let fake = laravel::container::resolve::<Fake>().await.unwrap();
    *fake.power.lock().unwrap() = power;
    fake.into()
}

/// Mirror Hub's power records for the Mac fixture, including failed
/// wakes that leave the recorded power asleep.
async fn mac_power(kind: &str, power: Option<&str>) -> HostResult<()> {
    tasks_store::sql("INSERT INTO operations (id, kind, status, params, finished_at)
        SELECT ?1, ?2, ?3, json_object('instance_id', id), ?4 FROM instances WHERE id = ?5 AND node = (SELECT id FROM nodes WHERE name = 'mini')")?
        .bind(Uuid::new_v4().to_string()).bind(kind).bind(if power.is_some() { "succeeded" } else { "failed" })
        .bind(tasks_store::ts(Utc::now())).bind(INSTANCE)
        .statement().await.map_err(crate::database_error)?;
    if let Some(power) = power {
        tasks_store::sql("UPDATE instances SET power = ?2 WHERE id = ?1 AND node = (SELECT id FROM nodes WHERE name = 'mini')")?
            .bind(INSTANCE)
            .bind(power)
            .statement()
            .await
            .map_err(crate::database_error)?;
    }
    Ok(())
}

async fn mac_vm(fake: &Fake, task: i64) {
    *fake.instance_override.lock().unwrap() = Some(Box::new(|facts| {
        facts.node = "mini".into();
        facts.vm_template = Some("mini-vm".into());
    }));
    tasks_store::sql(
        "INSERT INTO instances (id, project_id, node, power) VALUES (?1, 1, (SELECT id FROM nodes WHERE name = 'mini'), ?2)",
    )
    .unwrap()
    .bind(INSTANCE)
    .bind(fake.power())
    .statement()
    .await
    .unwrap();
    tasks_store::sql("INSERT INTO instance_vm_templates VALUES (?1, 'mini-vm')")
        .unwrap()
        .bind(INSTANCE)
        .statement()
        .await
        .unwrap();
    tasks_store::sql(
        "UPDATE task_instances SET host = (SELECT id FROM nodes WHERE name = 'mini'), slot_taken_at = ?2 WHERE task_id = ?1",
    )
    .unwrap()
    .bind(task)
    .bind((fake.power() == "awake").then(|| tasks_store::ts(Utc::now())))
    .statement()
    .await
    .unwrap();
}

fn commit(text: &str) -> Commit {
    Commit::parse(text).unwrap()
}

/// Sets `auto_merge` (`"on"` or `"off"`) on `project` in `task_project_settings`.
pub(super) async fn set_auto_merge(project: i64, value: &str) {
    tasks_store::sql(
        "INSERT INTO task_project_settings (project_id, auto_merge, maintenance, updated_at)
         VALUES (?1, ?2, 'off', ?3)
         ON CONFLICT (project_id) DO UPDATE SET auto_merge = excluded.auto_merge, updated_at = excluded.updated_at",
    )
    .unwrap()
    .bind(project)
    .bind(value)
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
}

/// A top-level task with its task instance.
pub(super) async fn task_with_instance() -> Row {
    tasks_store::sql(
        "INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    set_auto_merge(1, "on").await;
    let id = tasks_store::insert(
        &tasks_store::New {
            parent: None,
            objectives: Some(&[crate::objective::review("test", "Check checkout")]),
            project_id: 1,
            title: "Work",
            brief: "Fix checkout",
            status: "running",
            issue: None,
            runner: None,
            mode: None,
            owner: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    tasks_store::reserve_instance(id, NAME).await.unwrap();
    tasks_store::provisioned(id, INSTANCE, Utc::now())
        .await
        .unwrap();
    tasks::find(id).await.unwrap()
}

/// `group` approved `HEAD` and published it: it waits for review on its open pull request.
async fn published(group: &Row) {
    let mut workflow = queue(group, Role::Reviewer, Some(commit(HEAD)), "Review.")
        .await
        .unwrap();
    workflow.step = Step::Approved(commit(HEAD));
    workflow.only_work = Some(commit(HEAD));
    store::save(group.id, &workflow).await.unwrap();
    store::progress(group.id, TaskStatus::WaitingForReview)
        .await
        .unwrap();
    tasks_store::sql(
        "INSERT INTO task_publications (task_id, pull_request, published_at) VALUES (?1, ?2, ?3)",
    )
    .unwrap()
    .bind(group.id)
    .bind(
        json!({"number": 7, "url": "https://github.com/acme/shop/pull/7", "commit": HEAD})
            .to_string(),
    )
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
}

fn feedback() -> GitHubFeedback {
    GitHubFeedback {
        repository: "acme/shop".into(),
        source: FeedbackSource::Review(5),
        reviewer: 9,
        url: "https://github.com/acme/shop/pull/7#review-5".into(),
        body: "Handle an empty cart.".into(),
        location: None,
        commit: Some(commit(HEAD)),
        eviction: None,
    }
}

/// Records trusted feedback on `group`'s pull request and dispatches its fix-up round, as Tasks does.
async fn feedback_round(host: &Arc<dyn Host>, group: &Row) {
    assert_eq!(
        record_feedback(group.id, feedback()).await.unwrap(),
        FeedbackAdmission::Recorded
    );
    dispatch_feedback(&**host, group.id).await.unwrap();
}

/// Waits until every background park and publication follow-up has ended, then wakes the task instance if one of them
/// put it to sleep: a test goes on from a known state, whichever of the two came first.
pub(super) async fn rested(fake: &Fake) {
    crate::park::settled().await;
    let running = || {
        let operations = fake.operations.lock().unwrap();
        operations
            .iter()
            .find(|run| run.facts.status == OperationStatus::Running)
            .map(|run| run.facts.id)
    };
    // The park that started a sleep may run it itself, so its Operation can have no job left here and still go on.
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(id) = running() {
            fake.settle(id).await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the background Operations end");
    *fake.power.lock().unwrap() = "awake";
}

/// Waits for the background wake a step just requested to start and end, with every Operation it started.
pub(super) async fn woken(fake: &Fake) {
    for _ in 0..400 {
        if fake
            .operations
            .lock()
            .unwrap()
            .iter()
            .any(|run| run.facts.kind == wake::KIND && run.job.is_some())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    loop {
        let running: Vec<Uuid> = fake
            .operations
            .lock()
            .unwrap()
            .iter()
            .filter(|run| run.job.is_some())
            .map(|run| run.facts.id)
            .collect();
        if running.is_empty() {
            break;
        }
        for id in running {
            fake.settle(id).await;
        }
    }
}

fn attention(task: &Row) -> Option<AttentionReason> {
    task.attention.as_ref().map(|attention| attention.reason)
}

fn turn_accepted(workflow: &Workflow) -> bool {
    matches!(
        &workflow.step,
        Step::Agent(ActiveAgent {
            turn: Turn::Accepted { .. },
            ..
        })
    )
}

fn turn_pending(workflow: &Workflow) -> bool {
    matches!(
        &workflow.step,
        Step::Agent(ActiveAgent {
            turn: Turn::Pending { .. },
            ..
        })
    )
}

#[laravel::test(app = app)]
async fn github_feedback_wakes_the_sleeping_task_instance_then_sends_the_round(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("asleep").await;
    feedback_round(&fake.host(), &group).await;
    woken(&fake).await;

    assert_eq!(fake.calls(), ["instance_wake", "task_turn"]);
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), None);
    assert!(turn_accepted(
        &store::workflow(group.id).await.unwrap().unwrap()
    ));
}

#[laravel::test(app = app)]
async fn an_awake_task_instance_gets_no_wake(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    feedback_round(&fake.host(), &group).await;

    assert_eq!(fake.calls(), ["task_turn"]);
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
}

#[laravel::test(app = app)]
async fn a_failed_wake_flags_wake_failed_keeps_the_round_and_task_start_resumes_it(
    _app: Application,
) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("asleep").await;
    *fake.wake_error.lock().unwrap() = Some("instance.container_start_failed".into());
    let host = fake.host();
    feedback_round(&host, &group).await;
    woken(&fake).await;

    // No turn reached the sleeping task instance, and the task says why.
    assert_eq!(fake.calls(), ["instance_wake"]);
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::WakeFailed));
    let message = task.attention.unwrap().message.unwrap();
    assert!(
        message.contains("instance.container_start_failed"),
        "{message}"
    );
    assert!(message.contains("task:start"), "{message}");
    assert!(tasks_store::subtasks(group.id).await.unwrap().is_empty());
    assert_eq!(task.status, "running");
    assert!(feedback::pending(group.id).await.unwrap());
    assert!(turn_pending(
        &store::workflow(group.id).await.unwrap().unwrap()
    ));
    let task = tasks::find(group.id).await.unwrap();
    lifecycle::check_start(&task, Some(INSTANCE)).await.unwrap();
    // A Hub restart leaves the round to task:start instead of waking on its own.
    assert_eq!(
        recovery(
            group.id,
            &store::workflow(group.id).await.unwrap().unwrap(),
            &task
        )
        .await
        .unwrap(),
        Recovery::None
    );

    // task:start wakes the task instance and sends the kept round.
    *fake.wake_error.lock().unwrap() = None;
    start_claimed(&host, group.id).await.unwrap();
    woken(&fake).await;
    assert_eq!(
        fake.calls(),
        ["instance_wake", "instance_wake", "task_turn"]
    );
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
    assert!(turn_accepted(
        &store::workflow(group.id).await.unwrap().unwrap()
    ));
}

#[laravel::test(app = app)]
async fn task_start_recovery_wakes_before_it_resends_the_turn(_app: Application) {
    let group = task_with_instance().await;
    let workflow = queue(&group, Role::Implementer, None, "Go.").await.unwrap();
    store::save(group.id, &workflow).await.unwrap();
    let fake = fake("asleep").await;
    start_claimed(&fake.host(), group.id).await.unwrap();
    woken(&fake).await;

    assert_eq!(fake.calls(), ["instance_wake", "task_turn"]);
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
}

#[laravel::test(app = app)]
async fn the_project_check_wakes_first(_app: Application) {
    let group = task_with_instance().await;
    let mut workflow = queue(&group, Role::Implementer, None, "Go.").await.unwrap();
    workflow.step = Step::Checking {
        handoff: 1,
        commit: commit(HEAD),
        operation: None,
        corrected: false,
    };
    store::save(group.id, &workflow).await.unwrap();
    let fake = fake("asleep").await;
    let host = fake.host();
    check::start(
        &host,
        group.id,
        pending_check(group.id).await.unwrap().unwrap(),
    )
    .await
    .unwrap();
    woken(&fake).await;

    // The wake comes first; what follows a passed check (the reviewer's turn) depends on the job's timing.
    assert_eq!(fake.calls()[..2], ["instance_wake", "instance_check"]);
}

#[laravel::test(app = app)]
async fn a_merge_round_wakes_before_it_fetches_the_base(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("asleep").await;
    let round = MergeRound {
        head: commit(HEAD),
        base: commit(BASE),
        base_branch: "main".into(),
    };
    tasks_store::sql(
        "INSERT INTO task_conflict_rounds (task_id, pull_request, head, base, base_branch, operation_id, source,
             request_id, created_at)
         VALUES (?1, 7, ?2, ?3, 'main', ?4, 'request', ?4, ?5)",
    )
    .unwrap()
    .bind(group.id)
    .bind(HEAD)
    .bind(BASE)
    .bind(Uuid::new_v4().to_string())
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    let implementer = store::agent_for(group.id, Role::Implementer).await.unwrap();
    tasks::transaction(begin_merge_round(
        group.id,
        implementer,
        round.clone(),
        Uuid::new_v4(),
        "Merge the base.",
        crate::conflict::Source::Event,
    ))
    .await
    .unwrap();
    // The round stays recorded with its turn pending and asks for the wake; the end of the wake fetches the pinned
    // base, then sends the turn.
    let started = start_merge_round(&fake.host(), group.id, round.clone())
        .await
        .unwrap()
        .unwrap();
    assert!(started.is_none());
    assert_eq!(fake.calls(), Vec::<&str>::new());
    woken(&fake).await;

    // The wake resumes the recorded round before parking is looked at, so the woken task instance stays awake for it.
    assert_eq!(
        fake.calls()[..3],
        ["instance_wake", "prepare_task_merge", "task_turn"]
    );
    assert!(crate::conflict::prepared(group.id, &round).await.unwrap());
    assert_eq!(fake.power(), "awake");
}

#[laravel::test(app = app)]
async fn republication_after_a_failed_wake_wakes_then_publishes(_app: Application) {
    let group = task_with_instance().await;
    // A fix-up round's new commit was approved; its publication's wake failed before the release started.
    let mut workflow = queue(&group, Role::Reviewer, Some(commit(HEAD)), "Review.")
        .await
        .unwrap();
    let Step::Agent(active) = &workflow.step else {
        panic!("expected the reviewer")
    };
    let review: Review = serde_json::from_value(json!({
        "verdict": "approved","objective_evidence":[{"id":"test","evidence":"Checked checkout."}],
        "commit": HEAD,
        "blocking_findings": [],
        "title": "Fix checkout",
        "body": "Describe what changed.",
    }))
    .unwrap();
    store::handoff(
        group.id,
        group.id,
        active.id,
        "run-1",
        Receipt::Review(&review),
    )
    .await
    .unwrap();
    workflow.feedback_base = Some(commit(BASE));
    workflow.step = Step::Approved(commit(HEAD));
    store::save(group.id, &workflow).await.unwrap();
    store::progress(group.id, TaskStatus::WaitingForReview)
        .await
        .unwrap();
    tasks_store::flag(
        group.id,
        AttentionReason::WakeFailed,
        Some("The wake failed."),
        Utc::now(),
    )
    .await
    .unwrap();
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(
        tasks::status_of(&task).unwrap(),
        TaskStatus::WaitingForReview
    );
    lifecycle::check_start(&task, Some(INSTANCE)).await.unwrap();

    let fake = fake("asleep").await;
    start_claimed(&fake.host(), group.id).await.unwrap();
    woken(&fake).await;

    assert_eq!(
        fake.calls(),
        [
            "instance_wake",
            "export_task_branch",
            "push_task_branch",
            "ready_task_pull_request",
            // The republished task only waits again: it parks.
            "instance_sleep_frozen"
        ]
    );
    assert!(
        publish::already_published(group.id, &commit(HEAD))
            .await
            .unwrap()
    );
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
    assert_eq!(fake.power(), "asleep");
}

#[laravel::test(app = app)]
async fn a_ready_task_instance_clears_a_stale_wake_failed(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    tasks_store::flag(
        group.id,
        AttentionReason::WakeFailed,
        Some("The wake failed."),
        Utc::now(),
    )
    .await
    .unwrap();
    // An operator woke the task instance by hand; no step is left.
    let fake = fake("awake").await;
    start_claimed(&fake.host(), group.id).await.unwrap();

    assert_eq!(fake.calls(), Vec::<&str>::new());
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
}

#[laravel::test(app = app)]
async fn a_step_during_a_running_sleep_waits_for_it_then_wakes(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    // An operator's instance.sleep still runs: the power still reads awake.
    let fake = fake("awake").await;
    *fake.sleeping.lock().unwrap() = true;
    feedback_round(&fake.host(), &group).await;
    woken(&fake).await;

    assert_eq!(fake.calls(), ["instance_wake", "task_turn"]);
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
    assert!(turn_accepted(
        &store::workflow(group.id).await.unwrap().unwrap()
    ));
}

#[laravel::test(app = app)]
async fn hub_start_does_not_wait_for_a_wake_and_the_step_goes_out_after_it(_app: Application) {
    let group = task_with_instance().await;
    // A turn the Hub saved and never sent before it stopped.
    let workflow = queue(&group, Role::Implementer, None, "Go.").await.unwrap();
    store::save(group.id, &workflow).await.unwrap();
    let fake = fake("asleep").await;
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));
    let host = fake.host();

    // The node is still carrying out the wake, and the Hub's start goes on.
    tokio::time::timeout(Duration::from_secs(5), Box::pin(reconcile(&host)))
        .await
        .expect("the Hub's start waited for the wake")
        .unwrap();
    assert!(!fake.calls().contains(&"task_turn"));

    gate.notify_one();
    woken(&fake).await;
    assert_eq!(fake.calls(), ["instance_wake", "task_turn"]);
    assert!(turn_accepted(
        &store::workflow(group.id).await.unwrap().unwrap()
    ));
}

#[laravel::test(app = app)]
async fn a_turn_held_at_the_review_limit_wakes_nothing_until_task_start_releases_it(
    _app: Application,
) {
    let group = task_with_instance().await;
    // The reviews stopped with unresolved blockers: the implementer's next turn is held for task:start.
    let mut workflow = queue(&group, Role::Implementer, None, "Fix the findings.")
        .await
        .unwrap();
    workflow.review.held = true;
    store::save(group.id, &workflow).await.unwrap();
    tasks_store::flag(
        group.id,
        AttentionReason::ReviewLimit,
        Some(REVIEW_LIMIT_MESSAGE),
        Utc::now(),
    )
    .await
    .unwrap();
    let fake = fake("asleep").await;
    let host = fake.host();

    // Neither a dispatch nor the Hub's start sends the held turn, and nothing wakes the task instance for it.
    dispatch_with_host(&host, group.id).await.unwrap();
    reconcile(&host).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fake.calls(), Vec::<&str>::new());
    assert!(!tasks_store::wake_requested(group.id).await.unwrap());
    assert!(
        store::workflow(group.id)
            .await
            .unwrap()
            .unwrap()
            .review
            .held
    );

    // task:start releases the one round: the task instance is woken first, then the turn goes out.
    start_claimed(&host, group.id).await.unwrap();
    woken(&fake).await;
    assert_eq!(fake.calls(), ["instance_wake", "task_turn"]);
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    assert!(!workflow.review.held);
    assert!(turn_accepted(&workflow));
}

/// An interactive task on its task instance with its first turn queued, as `task:start` leaves it.
pub(super) async fn interactive_started() -> Row {
    tasks_store::sql(
        "INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    set_auto_merge(1, "on").await;
    let id = tasks_store::insert(
        &tasks_store::New {
            parent: None,
            objectives: Some(&[crate::objective::review("test", "Check checkout")]),
            project_id: 1,
            title: "Edit the page",
            brief: "Add the proof markers",
            status: "running",
            issue: None,
            runner: None,
            mode: Some(crate::model::TaskMode::Manual),
            owner: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    crate::annotation::created_for_test(id).await;
    tasks_store::reserve_instance(id, NAME).await.unwrap();
    tasks_store::provisioned(id, INSTANCE, Utc::now())
        .await
        .unwrap();
    assert!(prepare_start(id).await.unwrap());
    tasks::find(id).await.unwrap()
}

/// An interactive task idle on its task instance after its first turn, as `task:turn` finds it.
pub(super) async fn interactive_idle() -> Row {
    let id = interactive_started().await.id;
    let mut workflow = store::workflow(id).await.unwrap().unwrap();
    let Step::Agent(active) = &workflow.step else {
        panic!("expected the first turn")
    };
    workflow.step = Step::InteractiveIdle {
        agent_id: active.id,
        candidate: None,
    };
    store::save(id, &workflow).await.unwrap();
    tasks::find(id).await.unwrap()
}

pub(super) fn edit(request_id: Uuid) -> InteractiveTurnInput {
    InteractiveTurnInput {
        prompt: "PROOF-EDIT-B: add marker B.".into(),
        request_id: Some(request_id),
    }
}

/// No turn was recorded: the task is still idle and no request was taken.
async fn no_turn_recorded(task: i64) {
    let workflow = store::workflow(task).await.unwrap().unwrap();
    assert!(matches!(workflow.step, Step::InteractiveIdle { .. }));
    assert!(workflow.interactive.unwrap().last_request.is_none());
}

#[laravel::test(app = app)]
async fn an_interactive_turn_to_a_sleeping_task_instance_is_refused_waking_and_its_replay_runs(
    _app: Application,
) {
    let group = interactive_idle().await;
    let fake = fake("asleep").await;
    let host = fake.host();
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));
    let request = Uuid::new_v4();

    // task:turn's check refuses before its Operation: the wake is requested, nothing is recorded or sent.
    let refused = check_interactive_turn(&*host, &group, &edit(request))
        .await
        .unwrap_err();
    assert_eq!(
        (refused.status, refused.code),
        (409, "tasks.instance_waking")
    );
    // The caller must send the turn again: nothing says it runs by itself after the wake.
    assert!(refused.message.contains("Send the same turn again"));
    assert!(!refused.message.contains("runs once it is awake"));
    no_turn_recorded(group.id).await;
    // The turn's Operation refuses the same way, should the task instance fall asleep after the check.
    let refused = interactive_turn(&host, group.id, edit(request))
        .await
        .unwrap_err();
    assert_eq!(refused.code, "tasks.instance_waking");
    no_turn_recorded(group.id).await;

    gate.notify_one();
    woken(&fake).await;
    assert_eq!(fake.calls(), ["instance_wake"]);
    no_turn_recorded(group.id).await;

    // The replay of the same turn runs and carries its text.
    let group = tasks::find(group.id).await.unwrap();
    check_interactive_turn(&*host, &group, &edit(request))
        .await
        .unwrap();
    let outcome = interactive_turn(&host, group.id, edit(request))
        .await
        .unwrap();
    assert_eq!(outcome.request_id, request);
    assert_eq!(outcome.run_id.as_deref(), Some("run-1"));
    assert!(!outcome.deduplicated);
    assert_eq!(fake.calls(), ["instance_wake", "task_turn"]);
    let prompts = fake.prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].starts_with("PROOF-EDIT-B: add marker B."));
}

#[laravel::test(app = app)]
async fn two_interactive_turns_during_one_wake_cause_one_wake(_app: Application) {
    let group = interactive_idle().await;
    let fake = fake("asleep").await;
    let host = fake.host();
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));
    let request = Uuid::new_v4();

    let first = check_interactive_turn(&*host, &group, &edit(request))
        .await
        .unwrap_err();
    assert_eq!(first.code, "tasks.instance_waking");
    // The node is still carrying out that wake when the caller sends the turn again.
    for _ in 0..400 {
        if fake.calls().contains(&"instance_wake") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(fake.calls(), ["instance_wake"]);
    let second = check_interactive_turn(&*host, &group, &edit(request))
        .await
        .unwrap_err();
    assert_eq!(second.code, "tasks.instance_waking");
    no_turn_recorded(group.id).await;

    gate.notify_one();
    woken(&fake).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    woken(&fake).await;
    assert_eq!(fake.calls(), ["instance_wake"]);
    assert_eq!(
        fake.operations
            .lock()
            .unwrap()
            .iter()
            .filter(|run| run.facts.kind == wake::KIND)
            .count(),
        1
    );
    assert!(!tasks_store::wake_requested(group.id).await.unwrap());
    no_turn_recorded(group.id).await;
}

#[laravel::test(app = app)]
async fn dispatch_policy_an_interactive_turn_to_an_awake_task_instance_is_sent_without_a_wake(
    _app: Application,
) {
    let group = interactive_idle().await;
    let fake = fake("awake").await;
    let host = fake.host();
    let request = Uuid::new_v4();

    check_interactive_turn(&*host, &group, &edit(request))
        .await
        .unwrap();
    let outcome = interactive_turn(&host, group.id, edit(request))
        .await
        .unwrap();
    assert_eq!(outcome.run_id.as_deref(), Some("run-1"));
    let sent = fake.prompts.lock().unwrap()[0].clone();
    assert_eq!(handoff_in(&sent), request.to_string());
    assert!(!sent.contains("Project policy"));
    assert_eq!(fake.calls(), ["task_turn"]);
    assert!(!tasks_store::wake_requested(group.id).await.unwrap());
}

#[laravel::test(app = app)]
async fn a_replayed_interactive_turn_that_was_sent_needs_no_wake(_app: Application) {
    let group = interactive_idle().await;
    let fake = fake("awake").await;
    let host = fake.host();
    let request = Uuid::new_v4();
    interactive_turn(&host, group.id, edit(request))
        .await
        .unwrap();

    // Deduplicated: it sends nothing, so a sleeping task instance neither refuses nor wakes for it.
    *fake.power.lock().unwrap() = "asleep";
    let group = tasks::find(group.id).await.unwrap();
    check_interactive_turn(&*host, &group, &edit(request))
        .await
        .unwrap();
    let outcome = interactive_turn(&host, group.id, edit(request))
        .await
        .unwrap();
    assert!(outcome.deduplicated);
    assert_eq!(fake.calls(), ["task_turn"]);
    assert!(!tasks_store::wake_requested(group.id).await.unwrap());
}

/// #304 on an interactive task: the Conn Server refuses the first turn for its model. The start still ends with the
/// task running on its task instance, the refusal is the task's `turn_failed` message, the interactive phase is
/// `dispatch_failed` with the first turn kept, and `task:start` resends it.
#[laravel::test(app = app)]
async fn an_interactive_first_turn_the_conn_server_refuses_shows_the_refusal_and_start_resends_it(
    _app: Application,
) {
    const TEXT: &str = "The Conn Server cannot run the task's model on its provider instance.";
    let group = interactive_started().await;
    let fake = fake("awake").await;
    let host = fake.host();
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(
        502,
        orbit_proto::rpc::TASK_MODEL_REFUSED,
        TEXT,
    ));

    start_claimed(&host, group.id).await.unwrap();
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::TurnFailed));
    assert_eq!(
        task.attention.as_ref().unwrap().message.as_deref(),
        Some(format!("model_refused {TEXT}").as_str())
    );
    turn_failures::assert_causes(group.id, &[("dispatch_failed", Some("model_refused"))]).await;
    // No Conn run failed, so the task names none.
    let shown = tasks::show(group.id).await.unwrap();
    assert_eq!(shown["attention"]["failure"], Value::Null);
    assert_eq!(tasks::status_of(&task).unwrap(), TaskStatus::Running);
    assert_eq!(
        interactive_view(&task).await.unwrap()["phase"],
        "dispatch_failed"
    );
    assert!(turn_pending(
        &store::workflow(group.id).await.unwrap().unwrap()
    ));
    assert_eq!(fake.calls(), ["task_turn"]);

    // The Conn Server takes it now: task:start resends the same first turn, and the task is working.
    *fake.turn_refusal.lock().unwrap() = None;
    start_claimed(&host, group.id).await.unwrap();
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), None);
    assert_eq!(interactive_view(&task).await.unwrap()["phase"], "working");
    assert!(turn_accepted(
        &store::workflow(group.id).await.unwrap().unwrap()
    ));
    assert_eq!(fake.calls(), ["task_turn", "task_turn"]);
    let prompts = fake.prompts.lock().unwrap().clone();
    assert_eq!(prompts[0], prompts[1]);
}

/// The selection set on `task`'s implementer for its next or corrected request.
async fn set_implementer(task: i64, model: &str, effort: &str, revision: i64) {
    let input = crate::roles::SetInput::parse(&serde_json::json!({
        "provider_instance_id": "claudeAgent",
        "model": model,
        "effort": effort,
        "expected_revision": revision,
    }))
    .unwrap();
    crate::roles::save(task, Role::Implementer, input)
        .await
        .unwrap();
}

/// 2E-20. The first turn launches an idle thread on X and its first send is refused: Hub has no thread yet, so the
/// same request is resent as a launch with Y (refused again) and then with X. The relay configures the corrected
/// selection on the replayed launch (`conn_relay` tests); Hub freezes each correction into the one request's row. A
/// follow-up on the accepted thread is then refused after a `Configure` to Y: the Conn Server may have saved Y, so
/// switching back to X, the thread's last accepted selection, configures X again rather than sending it as it is.
/// One request ID and prompt per turn, one accepted row per turn on X, and a deduplicated replay sends nothing.
#[laravel::test(app = app)]
async fn refused_idle_thread_reconciles_last_configured_selection_including_switch_back_to_launch(
    _app: Application,
) {
    use orbit_proto::rpc::TaskTurnTarget;
    const TEXT: &str = "The Conn Server cannot run the task's model on its provider instance.";
    let group = interactive_started().await;
    let fake = fake("awake").await;
    let host = fake.host();
    let refusal = Refusal::new(502, orbit_proto::rpc::TASK_MODEL_REFUSED, TEXT);
    let Step::Agent(active) = store::workflow(group.id).await.unwrap().unwrap().step else {
        panic!("expected the first turn")
    };
    let agent_id = active.id;
    let launch = store::agent(agent_id).await.unwrap().launch_selection();
    let x = launch.turn_model();
    let y = crate::roles::Selection {
        provider: "claudeAgent".into(),
        model: "claude-sonnet-5-5".into(),
        effort: Some("low".into()),
    }
    .turn_model();
    let models = |targets: &[TaskTurnTarget]| -> Vec<_> {
        targets
            .iter()
            .map(|target| match target {
                TaskTurnTarget::New { model, .. } => ("new", model.clone()),
                TaskTurnTarget::Configure { model, .. } => ("configure", model.clone()),
                TaskTurnTarget::Review { .. } | TaskTurnTarget::Existing { .. } => {
                    panic!("expected a selection in {target:?}")
                }
            })
            .collect()
    };

    // The first send on X is refused; corrected to Y, the same first turn is launched with Y and refused again.
    *fake.turn_refusal.lock().unwrap() = Some(refusal.clone());
    start_claimed(&host, group.id).await.unwrap();
    set_implementer(group.id, "claude-sonnet-5-5", "low", 0).await;
    start_claimed(&host, group.id).await.unwrap();
    // Back to X: the same first turn is launched with X and accepted.
    set_implementer(
        group.id,
        &launch.model,
        launch.effort.as_deref().unwrap(),
        1,
    )
    .await;
    *fake.turn_refusal.lock().unwrap() = None;
    start_claimed(&host, group.id).await.unwrap();
    assert!(turn_accepted(
        &store::workflow(group.id).await.unwrap().unwrap()
    ));
    assert_eq!(
        models(&fake.targets.lock().unwrap()),
        [("new", x.clone()), ("new", y.clone()), ("new", x.clone())]
    );
    let first_prompts = fake.prompts.lock().unwrap().clone();
    assert!(first_prompts.iter().all(|p| *p == first_prompts[0]));
    let turns = crate::roles::turns(agent_id).await.unwrap();
    assert_eq!(turns.len(), 1, "{turns:?}");
    assert_eq!(turns[0]["state"], "accepted");
    assert_eq!(turns[0]["provider_instance_id"], launch.provider.as_str());
    assert_eq!(turns[0]["model"], launch.model.as_str());
    assert_eq!(turns[0]["effort"], launch.effort.as_deref().unwrap());
    let thread = thread_of(group.id).await;
    assert_eq!(
        store::agent(agent_id).await.unwrap().launch_selection(),
        launch
    );

    // The turn ended and the thread is idle on X.
    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    workflow.step = Step::InteractiveIdle {
        agent_id,
        candidate: None,
    };
    store::save(group.id, &workflow).await.unwrap();

    // A follow-up corrected to Y is configured and refused.
    set_implementer(group.id, "claude-sonnet-5-5", "low", 2).await;
    *fake.turn_refusal.lock().unwrap() = Some(refusal);
    let request = Uuid::new_v4();
    interactive_turn(&host, group.id, edit(request))
        .await
        .unwrap_err();
    // Back to X, the thread's last accepted selection: the thread may hold Y, so X is configured again.
    set_implementer(
        group.id,
        &launch.model,
        launch.effort.as_deref().unwrap(),
        3,
    )
    .await;
    *fake.turn_refusal.lock().unwrap() = None;
    let outcome = interactive_turn(&host, group.id, edit(request))
        .await
        .unwrap();
    assert_eq!(outcome.request_id, request);
    let targets = fake.targets.lock().unwrap().clone();
    assert_eq!(targets.len(), 5);
    assert_eq!(
        targets[3..],
        [
            TaskTurnTarget::Configure {
                thread_id: thread.clone(),
                model: y,
            },
            TaskTurnTarget::Configure {
                thread_id: thread.clone(),
                model: x,
            },
        ]
    );
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
    let prompts = fake.prompts.lock().unwrap().clone();
    assert_eq!(prompts[3], prompts[4]);
    assert_eq!(handoff_in(&prompts[3]), request.to_string());
    assert!(!prompts[3].contains("Project policy"));
    let turns = crate::roles::turns(agent_id).await.unwrap();
    assert_eq!(turns.len(), 2, "{turns:?}");
    assert_eq!(turns[1]["state"], "accepted");
    assert_eq!(turns[1]["model"], launch.model.as_str());
    assert_eq!(turns[1]["effort"], launch.effort.as_deref().unwrap());
    assert_eq!(thread_of(group.id).await, thread);

    // A replay of the accepted request is deduplicated and sends nothing.
    let replay = interactive_turn(&host, group.id, edit(request))
        .await
        .unwrap();
    assert!(replay.deduplicated);
    assert_eq!(fake.targets.lock().unwrap().len(), 5);
}

/// The Operation ID a `task:wake` answer names.
async fn answered(response: axum::response::Response) -> Uuid {
    assert_eq!(response.status(), axum::http::StatusCode::ACCEPTED);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["data"]["kind"], wake::KIND, "{body}");
    body["data"]["id"].as_str().unwrap().parse().unwrap()
}

fn operator() -> orbit_extension::Caller {
    orbit_extension::testing::caller("operator")
}

fn explicit(request: Uuid) -> wake::Input {
    wake::Input {
        request_id: request,
        instance_id: INSTANCE,
    }
}

fn wake_operations(fake: &Fake) -> usize {
    fake.operations
        .lock()
        .unwrap()
        .iter()
        .filter(|run| run.facts.kind == wake::KIND)
        .count()
}

/// An explicit `task:wake` and a step's automatic wake share the task's one `tasks.wake` Operation, whichever comes
/// first: one wake reaches the node, and the step's round is sent once the shared wake ends.
#[laravel::test(app = app)]
async fn task_wake_and_an_automatic_wake_share_one_operation(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("asleep").await;
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));
    let host = fake.host();

    // The explicit request starts the wake; the node is still carrying it out.
    let first = answered(
        wake::explicit(
            Arc::clone(&host),
            &operator(),
            group.id,
            explicit(Uuid::new_v4()),
        )
        .await
        .unwrap(),
    )
    .await;
    // A step that needs the task instance meanwhile records its wake request and joins the running wake.
    feedback_round(&host, &group).await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    // A second explicit request with a new request_id gets the same running Operation.
    let second = answered(
        wake::explicit(
            Arc::clone(&host),
            &operator(),
            group.id,
            explicit(Uuid::new_v4()),
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(first, second);
    assert_eq!(wake_operations(&fake), 1);

    gate.notify_one();
    *fake.gate.lock().unwrap() = None;
    woken(&fake).await;
    // One wake, then the step's round: the step resumed when the shared wake ended.
    assert_eq!(fake.calls(), ["instance_wake", "task_turn"]);
    assert_eq!(wake_operations(&fake), 1);
    assert!(!tasks_store::wake_requested(group.id).await.unwrap());
    assert!(turn_accepted(
        &store::workflow(group.id).await.unwrap().unwrap()
    ));
}

fn sample_usage(thread: &str, turns: u64, turns_without_usage: u64, output_tokens: u64) -> Usage {
    Usage {
        thread_id: thread.into(),
        totals: orbit_proto::conn::Tokens {
            input_tokens: output_tokens.saturating_mul(10),
            cached_input_tokens: 0,
            cache_creation_tokens: 0,
            output_tokens,
            reasoning_tokens: 0,
            other_input_tokens: 0,
            other_output_tokens: 0,
            turns,
        },
        models: Vec::new(),
        turns_without_usage,
        cost_usd: None,
        cost_source: orbit_proto::conn::CostSource::Unreported,
    }
}

#[laravel::test(app = app)]
async fn reconcile_never_fails_turn_on_unknown_status_even_past_inactivity_window(
    _app: Application,
) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Unknown);

    // Even 3 hours later, offline node / sleeping instance / transient 5xx (`Unknown`) must NEVER
    // falsely fail an active turn.
    assert!(
        !reconcile_active_turn(&host, group.id, Utc::now() + TimeDelta::hours(3))
            .await
            .unwrap()
    );
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), None);
    let wf = store::workflow(group.id).await.unwrap().unwrap();
    assert!(matches!(
        wf.step,
        Step::Agent(ActiveAgent {
            turn: Turn::Accepted {
                terminal: false,
                ..
            },
            ..
        })
    ));
}

#[laravel::test(app = app)]
async fn reconcile_seeds_legacy_turn_with_stale_updated_at_without_failing_on_first_tick(
    _app: Application,
) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let agent = store::agent(store::agents(group.id, None).await.unwrap()[0].id)
        .await
        .unwrap();
    let thread = agent.conversation_id.clone().unwrap();

    // Simulate a legacy row persisted before `accepted_at`/`last_progress_at` existed, with a
    // stale `tasks.updated_at` from 3 hours ago (like a healthy multi-round task during deploy).
    let stale = Utc::now() - TimeDelta::hours(3);
    tasks_store::sql("UPDATE tasks SET updated_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(group.id)
        .bind(tasks_store::ts(stale))
        .statement()
        .await
        .unwrap();
    let mut wf = store::workflow(group.id).await.unwrap().unwrap();
    if let Step::Agent(active) = &mut wf.step
        && let Turn::Accepted {
            accepted_at,
            last_progress_at,
            baseline_progress,
            progress,
            ..
        } = &mut active.turn
    {
        *accepted_at = None;
        *last_progress_at = None;
        *baseline_progress = None;
        *progress = None;
    }
    store::save(group.id, &wf).await.unwrap();

    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Active {
        usage: Some(sample_usage(&thread, 0, 1, 0)),
        line_diff: None,
        activity: None,
    });
    let first_tick = Utc::now();
    // First tick seeds timestamps to `now` and returns false (never kills immediately on deploy).
    assert!(
        !reconcile_active_turn(&host, group.id, first_tick)
            .await
            .unwrap()
    );
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);

    // 30m later with still zero progress -> now cleanly flags `TurnFailed`.
    assert!(
        reconcile_active_turn(&host, group.id, first_tick + TimeDelta::minutes(30))
            .await
            .unwrap()
    );
    assert_eq!(
        attention(&tasks::find(group.id).await.unwrap()),
        Some(AttentionReason::TurnFailed)
    );
}

#[laravel::test(app = app)]
async fn reconcile_probes_conn_without_holding_task_lock_and_skips_stale_commit(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();

    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.turn_status_gate.lock().unwrap() = Some(Arc::clone(&gate));
    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Failed {
        message: "The agent's Conn thread no longer exists on the task Instance.".into(),
    });

    let probe_host = Arc::clone(&host);
    let task_id = group.id;
    let reconciling = laravel::task::spawn(async move {
        reconcile_active_turn(&probe_host, task_id, Utc::now()).await
    });
    for _ in 0..400 {
        if fake
            .turn_status_reads
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        fake.turn_status_reads
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
    );
    // Task lock must NOT be held while awaiting the remote Conn RPC.
    assert_eq!(fake.task_locks.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Meanwhile the turn finishes/changes while the remote RPC was in flight.
    let mut wf = store::workflow(group.id).await.unwrap().unwrap();
    if let Step::Agent(active) = &mut wf.step
        && let Turn::Accepted { terminal, .. } = &mut active.turn
    {
        *terminal = true;
    }
    store::save(group.id, &wf).await.unwrap();

    // Release RPC -> re-check under the short lock sees the turn already transitioned and skips.
    gate.notify_one();
    assert!(!reconciling.await.unwrap().unwrap());
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
}

#[laravel::test(app = app)]
async fn reconcile_flags_turn_failed_and_parks_when_conn_reports_missing_thread(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    fake.calls.lock().unwrap().clear();

    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Failed {
        message: "The agent's Conn thread no longer exists on the task Instance.".into(),
    });

    reconcile(&host).await.unwrap();
    crate::park::settled().await;
    for _ in 0..400 {
        if fake.power() == "asleep" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::TurnFailed));
    assert!(
        task.attention
            .as_ref()
            .unwrap()
            .message
            .as_deref()
            .unwrap_or("")
            .contains("Conn thread no longer exists")
    );
    assert_eq!(fake.power(), "asleep");
    assert_eq!(fake.calls(), ["task_history", "instance_sleep_frozen"]);
    let wf = store::workflow(group.id).await.unwrap().unwrap();
    assert!(matches!(
        wf.step,
        Step::Agent(ActiveAgent {
            turn: Turn::Accepted { terminal: true, .. },
            ..
        })
    ));
}

#[laravel::test(app = app)]
async fn reconcile_watchdog_flags_stalls_without_killing_active_or_waiting_turns(
    _app: Application,
) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let agent = store::agent(store::agents(group.id, None).await.unwrap()[0].id)
        .await
        .unwrap();
    let thread = agent.conversation_id.clone().unwrap();
    let base_now = Utc::now();

    // 1. Fresh zero-progress turn (10m elapsed < 25m): stays active, never killed.
    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Active {
        usage: Some(sample_usage(&thread, 0, 1, 0)),
        line_diff: None,
        activity: None,
    });
    assert!(
        !reconcile_active_turn(&host, group.id, base_now + TimeDelta::minutes(10))
            .await
            .unwrap()
    );
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);

    // 2. Actively progressing turn (tokens/turns advance at 30m): updates `last_progress_at`, never killed.
    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Active {
        usage: Some(sample_usage(&thread, 1, 0, 4200)),
        line_diff: None,
        activity: None,
    });
    assert!(
        !reconcile_active_turn(&host, group.id, base_now + TimeDelta::minutes(30))
            .await
            .unwrap()
    );
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);

    // 3. Same metrics 20m later (total 50m since start, only 20m since last progress < 30m): still active!
    assert!(
        !reconcile_active_turn(&host, group.id, base_now + TimeDelta::minutes(50))
            .await
            .unwrap()
    );
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);

    // 4. Waiting on an operator question in Conn: even 3 hours later, watchdog never kills it.
    let mut wf = store::workflow(group.id).await.unwrap().unwrap();
    if let Step::Agent(active) = &mut wf.step
        && let Turn::Accepted { requests, .. } = &mut active.turn
    {
        requests.push(Request {
            id: "req-1".into(),
            reason: AttentionReason::AgentQuestion,
        });
    }
    store::save(group.id, &wf).await.unwrap();
    assert!(
        !reconcile_active_turn(&host, group.id, base_now + TimeDelta::hours(3))
            .await
            .unwrap()
    );
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);

    // Clear the operator question -> now 50m since last progress (30m) >= 30m inactivity threshold -> flags TurnFailed!
    let mut wf = store::workflow(group.id).await.unwrap().unwrap();
    if let Step::Agent(active) = &mut wf.step
        && let Turn::Accepted { requests, .. } = &mut active.turn
    {
        requests.clear();
    }
    store::save(group.id, &wf).await.unwrap();
    assert!(
        reconcile_active_turn(&host, group.id, base_now + TimeDelta::minutes(80))
            .await
            .unwrap()
    );
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::TurnFailed));
    assert!(
        task.attention
            .as_ref()
            .unwrap()
            .message
            .as_deref()
            .unwrap_or("")
            .contains("stalled with no further progress")
    );
}

#[laravel::test(app = app)]
async fn reconcile_watchdog_flags_zero_progress_turn_and_parks(_app: Application) {
    // Zero-progress stall (`turns=0, turns_without_usage=1, output_tokens=0` past 25m):
    // first stall records one automatic `stalled_turn` retry and stays awake; second stall
    // after that retry exhausts the budget and parks for human attention.
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let agent = store::agent(store::agents(group.id, None).await.unwrap()[0].id)
        .await
        .unwrap();
    let thread = agent.conversation_id.clone().unwrap();
    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Active {
        usage: Some(sample_usage(&thread, 0, 1, 0)),
        line_diff: None,
        activity: None,
    });
    fake.calls.lock().unwrap().clear();

    // 1. First stall: flagged `TurnFailed`, one retry recorded, instance stays awake (not parked).
    let first_stall = Utc::now() + TimeDelta::minutes(30);
    reconcile_active_turns(&host, first_stall).await.unwrap();
    crate::park::settled().await;
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::TurnFailed));
    assert!(
        task.attention
            .as_ref()
            .unwrap()
            .message
            .as_deref()
            .unwrap_or("")
            .contains("made no observable progress")
    );
    let waiting = crate::retries::get(group.id, crate::retries::RetryKind::StalledTurn)
        .await
        .unwrap()
        .expect("first stall must record one stalled_turn retry");
    assert_eq!(waiting.attempts, 0);
    assert_eq!(fake.power(), "awake");
    assert!(!fake.calls().contains(&"instance_sleep_frozen"));

    // 2. Retry tick resends the turn and clears the attention flag.
    crate::retries::tick_at(&host, first_stall + TimeDelta::minutes(2))
        .await
        .unwrap();
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
    let spent = crate::retries::get(group.id, crate::retries::RetryKind::StalledTurn)
        .await
        .unwrap()
        .expect("spent retry row stays while retried turn runs");
    assert_eq!(spent.attempts, 1);

    // 3. Second stall on the retried turn: budget spent -> parks for human attention.
    reconcile_active_turns(&host, first_stall + TimeDelta::minutes(35))
        .await
        .unwrap();
    crate::park::settled().await;
    for _ in 0..400 {
        if fake.power() == "asleep" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::TurnFailed));
    assert!(
        task.attention
            .as_ref()
            .unwrap()
            .message
            .as_deref()
            .unwrap_or("")
            .contains(crate::retries::EXHAUSTED)
    );
    assert!(
        crate::retries::get(group.id, crate::retries::RetryKind::StalledTurn)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(fake.power(), "asleep");
}

#[laravel::test(app = app)]
async fn reconcile_watchdog_flags_ended_turn_whose_work_settled_never_arrived(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let now = Utc::now();
    let mut wf = store::workflow(group.id).await.unwrap().unwrap();
    if let Step::Agent(active) = &mut wf.step
        && let Turn::Accepted {
            ended, ended_at, ..
        } = &mut active.turn
    {
        *ended = true;
        *ended_at = Some(now);
    }
    let agent = store::agent(store::agents(group.id, None).await.unwrap()[0].id)
        .await
        .unwrap();
    let thread = agent.conversation_id.clone().unwrap();
    store::save(group.id, &wf).await.unwrap();
    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Active {
        usage: Some(sample_usage(&thread, 1, 0, 500)),
        line_diff: None,
        activity: None,
    });
    // The first reading of the run's usage is its progress; the settle window counts from it.
    assert!(!reconcile_active_turn(&host, group.id, now).await.unwrap());
    assert!(
        !reconcile_active_turn(&host, group.id, now + TimeDelta::minutes(14))
            .await
            .unwrap()
    );
    assert!(
        reconcile_active_turn(&host, group.id, now + TimeDelta::minutes(16))
            .await
            .unwrap()
    );
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::TurnFailed));
    assert!(
        task.attention
            .as_ref()
            .unwrap()
            .message
            .as_deref()
            .unwrap_or("")
            .contains("never settled")
    );
}

/// Live Conn activity as the agent reads it with `conn_thread_read` and `conn_thread_wait`.
fn activity(
    run_count: u64,
    item_count: u64,
    updated_at: &str,
    active_run_id: Option<&str>,
    work_settled: Option<bool>,
) -> orbit_proto::conn::ThreadActivity {
    orbit_proto::conn::ThreadActivity {
        status: Some(
            if active_run_id.is_some() {
                "running"
            } else {
                "completed"
            }
            .into(),
        ),
        active_run_id: active_run_id.map(str::to_owned),
        run_count,
        item_count,
        updated_at: Some(updated_at.into()),
        last_work_progress_at: None,
        work_settled,
        latest_run_id: None,
        run: None,
    }
}

/// Conn's settled answer about exactly run `run`, the thread's newest: its `status`, and `reason` once it failed.
fn run_answer(run: &str, status: &str, reason: Option<TurnFailureReason>) -> ThreadActivity {
    ThreadActivity {
        status: Some(status.into()),
        work_settled: Some(true),
        latest_run_id: Some(run.into()),
        run: Some(orbit_proto::conn::RunState {
            run_id: run.into(),
            status: status.into(),
            completed_at: None,
            error_class: reason.map(|_| "provider_error".into()),
            error_code: reason.map(|_| "api_error_529".into()),
            error_reason: reason,
            work: None,
        }),
        ..ThreadActivity::default()
    }
}

/// Has Conn answer the next run probes with `activity`; `None` is a node that does not answer.
fn conn_answers(fake: &Fake, activity: Option<ThreadActivity>) {
    *fake.turn_status.lock().unwrap() = Some(activity.map_or(
        TaskTurnStatus::Unknown,
        |activity| TaskTurnStatus::Active {
            usage: None,
            line_diff: None,
            activity: Some(Box::new(activity)),
        },
    ));
}

/// The saved agent turn's run, and whether it is terminal.
async fn active_run(task: i64) -> (String, bool) {
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(ActiveAgent {
        turn: Turn::Accepted {
            run_id, terminal, ..
        },
        ..
    }) = workflow.step
    else {
        panic!("expected an accepted turn: {:?}", workflow.step)
    };
    (run_id, terminal)
}

/// Conn's event that run `run` of `task` failed for `reason`.
async fn failed_event(task: i64, run: &str, reason: Option<TurnFailureReason>) -> Observation {
    let event = Event::TurnFailed {
        run_id: run.into(),
        error_class: Some("provider_error".into()),
        error_code: Some("api_error_529".into()),
        error_reason: reason,
    };
    let mut observation =
        super::tests::observation(&thread_of(task).await, &format!("failed-{run}"), event);
    observation.instance_id = u64::try_from(INSTANCE).unwrap();
    observation
}

/// The streak of failed turns: the retries spent, the run the next one waits for, and when it is due.
async fn streak(task: i64) -> Option<(i64, Option<String>, DateTime<Utc>)> {
    let row = tasks_store::sql(
        "SELECT attempts, scheduled_run, next_at FROM task_retries WHERE task_id = ?1 AND kind = 'turn_failure'",
    )
    .unwrap()
    .bind(task)
    .select_one()
    .await
    .unwrap()?;
    Some((
        row.try_get(0).unwrap(),
        row.try_get(1).unwrap(),
        tasks_store::parse_time(&row.try_get::<String>(2).unwrap()).unwrap(),
    ))
}

/// The current run of `task` fails for `reason` at `now`; Orbit learns it from Conn's state of the run alone, as when the
/// event was lost. Answers whether the task stopped.
async fn run_fails(
    fake: &Arc<Fake>,
    task: i64,
    reason: TurnFailureReason,
    now: DateTime<Utc>,
) -> bool {
    let (run, terminal) = active_run(task).await;
    assert!(!terminal, "{run} runs");
    conn_answers(fake, Some(run_answer(&run, "failed", Some(reason))));
    reconcile_active_turn(&fake.host(), task, now)
        .await
        .unwrap()
}

/// What the history keeps of run `run`: its reason, outcome, retries spent, when it failed and whether it recovered.
async fn history(task: i64, run: &str) -> Option<(String, String, i64, DateTime<Utc>, bool)> {
    let row = tasks_store::sql(
        "SELECT reason, outcome, retries, failed_at, recovered_at IS NOT NULL FROM task_turn_failures
         WHERE task_id = ?1 AND run_id = ?2",
    )
    .unwrap()
    .bind(task)
    .bind(run)
    .select_one()
    .await
    .unwrap()?;
    Some((
        row.try_get(0).unwrap(),
        row.try_get(1).unwrap(),
        row.try_get(2).unwrap(),
        tasks_store::parse_time(&row.try_get::<String>(3).unwrap()).unwrap(),
        row.try_get(4).unwrap(),
    ))
}

fn prompts(fake: &Fake) -> Vec<String> {
    fake.prompts.lock().unwrap().clone()
}

/// Marks the accepted turn ended (`TurnFinished` seen) at `ended_at`, with progress last seen then.
pub(super) async fn mark_turn_ended(task: i64, at: DateTime<Utc>) {
    let mut wf = store::workflow(task).await.unwrap().unwrap();
    if let Step::Agent(active) = &mut wf.step
        && let Turn::Accepted {
            ended,
            ended_at,
            last_progress_at,
            ..
        } = &mut active.turn
    {
        *ended = true;
        *ended_at = Some(at);
        *last_progress_at = Some(at);
    }
    store::save(task, &wf).await.unwrap();
}

fn turn_status(fake: &Fake, usage: Usage, live: Option<orbit_proto::conn::ThreadActivity>) {
    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Active {
        usage: Some(usage),
        line_diff: None,
        activity: live.map(Box::new),
    });
}

/// #320: one long provider turn reports no completed-turn usage or line diff while it runs, but
/// Conn's live item count grows. That is progress, never a zero-progress stall.
#[laravel::test(app = app)]
async fn reconcile_watchdog_keeps_a_long_single_turn_whose_items_grow(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let agent = store::agent(store::agents(group.id, None).await.unwrap()[0].id)
        .await
        .unwrap();
    let thread = agent.conversation_id.clone().unwrap();
    let base = Utc::now();
    let run = Some("run:1");

    // Every 5 minutes for 50 minutes: turns=0, output_tokens=0, line_diff=0, items growing.
    for tick in 1..=10_u64 {
        let at = base + TimeDelta::minutes(i64::try_from(tick * 5).unwrap());
        let stamp = format!("2026-12-17T22:{:02}:00.000Z", tick * 5);
        turn_status(
            &fake,
            sample_usage(&thread, 0, 1, 0),
            Some(activity(1, tick * 20, &stamp, run, Some(false))),
        );
        assert!(
            !reconcile_active_turn(&host, group.id, at).await.unwrap(),
            "tick {tick} flagged a turn whose items grow"
        );
    }
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);

    // The run stops adding items or changing: the stall bound still applies from its last change.
    turn_status(
        &fake,
        sample_usage(&thread, 0, 1, 0),
        Some(activity(
            1,
            200,
            "2026-12-17T22:50:00.000Z",
            run,
            Some(false),
        )),
    );
    assert!(
        !reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(79))
            .await
            .unwrap()
    );
    assert!(
        reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(80))
            .await
            .unwrap()
    );
    assert_eq!(
        attention(&tasks::find(group.id).await.unwrap()),
        Some(AttentionReason::TurnFailed)
    );
}

/// `last_activity_at` of task `id` as `task:show` and its `task:list` row answer it, with both `updated_at`s.
async fn shown_activity(host: &Arc<dyn Host>, id: i64) -> [(DateTime<Utc>, DateTime<Utc>); 2] {
    let time = |value: &Value| -> DateTime<Utc> { serde_json::from_value(value.clone()).unwrap() };
    let shown = tasks::show(id).await.unwrap();
    let caller = operator();
    let listed = tasks::list(
        tasks::Reader {
            host: &**host,
            caller: &caller,
        },
        &tasks::ListArgs {
            limit: 10,
            ..tasks::ListArgs::default()
        },
    )
    .await
    .unwrap();
    let row = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap();
    [&shown, row].map(|view| (time(&view["last_activity_at"]), time(&view["updated_at"])))
}

/// A long turn whose live items grow, with no completed turn, output token or line diff, moves `last_activity_at` on
/// `task:show` and `task:list` with each reading, and never the task's `updated_at`: `task-insights` reads that as the
/// clock of a stuck admission refusal.
#[laravel::test(app = app)]
async fn a_long_turn_whose_items_grow_moves_last_activity_at_but_never_updated_at(
    _app: Application,
) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let agent = store::agent(store::agents(group.id, None).await.unwrap()[0].id)
        .await
        .unwrap();
    let thread = agent.conversation_id.clone().unwrap();
    let updated = tasks::find(group.id).await.unwrap().updated_at;
    let [(before, _), _] = shown_activity(&host, group.id).await;
    let base = Utc::now();
    let run = Some("run:1");

    // The first reading of the live activity is its baseline, no progress yet.
    let mut previous = before;
    for tick in 1..=10_u64 {
        let at = base + TimeDelta::minutes(i64::try_from(tick * 5).unwrap());
        let stamp = format!("2026-12-17T22:{:02}:00.000Z", tick * 5);
        turn_status(
            &fake,
            sample_usage(&thread, 0, 1, 0),
            Some(activity(1, tick * 20, &stamp, run, Some(false))),
        );
        assert!(!reconcile_active_turn(&host, group.id, at).await.unwrap());
        let expected = if tick == 1 { before } else { at };
        for (activity_at, shown_updated) in shown_activity(&host, group.id).await {
            assert_eq!(activity_at, expected, "tick {tick}");
            assert_eq!(shown_updated, updated, "tick {tick}");
        }
        assert_eq!(tasks::find(group.id).await.unwrap().updated_at, updated);
        if tick > 1 {
            assert!(expected > previous, "tick {tick}");
        }
        previous = expected;
    }
    assert!(previous > before + TimeDelta::minutes(49));
}

/// Conn answering the same counters again stamps the conversation's `metrics_updated_at`, which is no progress: the
/// task's `last_activity_at` stays at the last reading that changed.
#[laravel::test(app = app)]
async fn repeated_unchanged_metrics_never_move_last_activity_at(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let agent = store::agent(store::agents(group.id, None).await.unwrap()[0].id)
        .await
        .unwrap();
    let thread = agent.conversation_id.clone().unwrap();
    let metrics_at = || async {
        tasks_store::sql(
            "SELECT metrics_updated_at FROM task_agent_conversations WHERE agent_id = ?1",
        )
        .unwrap()
        .bind(agent.id)
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap()
    };
    let base = Utc::now();
    let progressed = base + TimeDelta::minutes(10);
    // A baseline reading, then one whose items grew.
    for (tick, items) in [(1_i64, 20), (2, 40)] {
        turn_status(
            &fake,
            sample_usage(&thread, 0, 1, 0),
            Some(activity(
                1,
                items,
                "2026-12-17T22:05:00.000Z",
                Some("run:1"),
                Some(false),
            )),
        );
        assert!(
            !reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(tick * 5))
                .await
                .unwrap()
        );
    }
    let updated = tasks::find(group.id).await.unwrap().updated_at;
    for (activity_at, _) in shown_activity(&host, group.id).await {
        assert_eq!(activity_at, progressed);
    }
    let mut stamped = metrics_at().await;
    for tick in 3..=7_i64 {
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(
            !reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(tick * 5))
                .await
                .unwrap()
        );
        let again = metrics_at().await;
        assert_ne!(again, stamped, "tick {tick}: Conn's answer is stamped");
        stamped = again;
        for (activity_at, shown_updated) in shown_activity(&host, group.id).await {
            assert_eq!(activity_at, progressed, "tick {tick}");
            assert_eq!(shown_updated, updated, "tick {tick}");
        }
    }
}

/// A running turn without a recorded progress time counts from its acceptance; a failed turn is no live progress.
#[laravel::test(app = app)]
async fn live_progress_falls_back_to_acceptance_and_ends_with_a_failed_turn(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let accepted = Utc::now() + TimeDelta::hours(1);
    let set = |progress: Option<DateTime<Utc>>, failed: bool| async move {
        let mut wf = store::workflow(group.id).await.unwrap().unwrap();
        let Step::Agent(active) = &mut wf.step else {
            panic!("no active agent");
        };
        let Turn::Accepted {
            accepted_at,
            last_progress_at,
            terminal,
            ..
        } = &mut active.turn
        else {
            panic!("no accepted turn");
        };
        *accepted_at = Some(accepted);
        *last_progress_at = progress;
        *terminal = failed;
        store::save(group.id, &wf).await.unwrap();
    };

    set(None, false).await;
    assert_eq!(
        live_progress(&[group.id]).await.unwrap().get(&group.id),
        Some(&accepted)
    );
    set(Some(accepted + TimeDelta::minutes(3)), true).await;
    assert!(live_progress(&[group.id]).await.unwrap().is_empty());
    let updated = tasks::find(group.id).await.unwrap().updated_at;
    for (activity_at, _) in shown_activity(&host, group.id).await {
        assert_eq!(activity_at, updated);
    }
}

/// A workflow state that no longer reads, malformed JSON or an invalid progress time, fails neither `task:show` nor
/// the `task:list` page: that task's `last_activity_at` falls back to its `updated_at`, and a healthy task on the same
/// page still shows its running turn's progress.
#[laravel::test(app = app)]
async fn an_unreadable_workflow_state_falls_back_to_updated_at_without_failing_reads(
    _app: Application,
) {
    let healthy = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, healthy.id).await.unwrap();
    let progressed = Utc::now() + TimeDelta::hours(1);
    let mut wf = store::workflow(healthy.id).await.unwrap().unwrap();
    if let Step::Agent(active) = &mut wf.step
        && let Turn::Accepted {
            last_progress_at, ..
        } = &mut active.turn
    {
        *last_progress_at = Some(progressed);
    }
    store::save(healthy.id, &wf).await.unwrap();

    let mut bad_time = serde_json::to_value(&wf).unwrap();
    bad_time["step"]["Agent"]["turn"]["Accepted"]["last_progress_at"] = json!("not a time");
    let mut broken = Vec::new();
    for state in ["{\"work\": ", &bad_time.to_string()] {
        let id = tasks_store::insert(
            &tasks_store::New {
                parent: None,
                objectives: None,
                project_id: 1,
                title: "Broken",
                brief: "Fix checkout",
                status: "running",
                issue: None,
                runner: None,
                mode: None,
                owner: None,
                ready_at: None,
            },
            Utc::now(),
        )
        .await
        .unwrap();
        tasks_store::sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)")
            .unwrap()
            .bind(id)
            .bind(state.to_owned())
            .statement()
            .await
            .unwrap();
        broken.push(id);
    }

    for id in broken {
        let updated = tasks::find(id).await.unwrap().updated_at;
        for (activity_at, shown_updated) in shown_activity(&host, id).await {
            assert_eq!(activity_at, updated, "task {id}");
            assert_eq!(shown_updated, updated, "task {id}");
        }
    }
    for (activity_at, _) in shown_activity(&host, healthy.id).await {
        assert_eq!(activity_at, progressed);
    }
}

/// #321: the first run ended long ago, but continuation runs keep adding turns, tokens and runs.
/// The settle window counts from that progress, not from the first run's end.
#[laravel::test(app = app)]
async fn reconcile_watchdog_counts_the_settle_window_from_continuation_progress(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let agent = store::agent(store::agents(group.id, None).await.unwrap()[0].id)
        .await
        .unwrap();
    let thread = agent.conversation_id.clone().unwrap();
    let base = Utc::now();
    turn_status(
        &fake,
        sample_usage(&thread, 1, 0, 3_740),
        Some(activity(1, 40, "2026-12-17T22:38:32.000Z", None, None)),
    );
    assert!(!reconcile_active_turn(&host, group.id, base).await.unwrap());
    mark_turn_ended(group.id, base).await;

    // Runs 2 and 3 move turns 1 -> 3 and tokens, inside 15m of each reading.
    turn_status(
        &fake,
        sample_usage(&thread, 2, 0, 4_600),
        Some(activity(2, 55, "2026-12-17T22:46:55.000Z", None, None)),
    );
    assert!(
        !reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(10))
            .await
            .unwrap()
    );
    turn_status(
        &fake,
        sample_usage(&thread, 3, 0, 5_490),
        Some(activity(3, 61, "2026-12-17T22:54:11.000Z", None, None)),
    );
    // 16m after the first end and 6m after the last progress: no stall.
    assert!(
        !reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(16))
            .await
            .unwrap()
    );
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);

    // Nothing moves, no live run, and Conn never said work is pending: 15m after the last
    // progress the missing settle is a stall.
    assert!(
        !reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(30))
            .await
            .unwrap()
    );
    assert!(
        reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(32))
            .await
            .unwrap()
    );
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::TurnFailed));
    assert!(
        task.attention
            .as_ref()
            .unwrap()
            .message
            .as_deref()
            .unwrap_or("")
            .contains("never settled")
    );
}

/// Neither metrics route answers, and only the work timestamp changes during a long build.
async fn assert_work_progress_keeps_turn_alive(run: Option<&str>) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let base = Utc::now();
    if run.is_none() {
        mark_turn_ended(group.id, base).await;
    }
    let probe = |progress: Option<&str>| {
        let mut live = activity(1, 30, "2026-12-17T22:00:00Z", run, Some(false));
        live.last_work_progress_at = progress.map(str::to_owned);
        *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Active {
            usage: None,
            line_diff: None,
            activity: Some(Box::new(live)),
        });
    };
    // Conn starts reporting work mid-turn. A missing or stale reading cannot erase the newest one.
    probe(None);
    assert!(!reconcile_active_turn(&host, group.id, base).await.unwrap());
    for (minute, stamp, last_change) in [
        (20, Some("2026-12-17T22:20:00Z"), 20),
        (40, Some("2026-12-17T22:40:00Z"), 40),
        (60, Some("2026-12-17T23:00:00Z"), 60),
        (65, None, 60),
        (70, Some("2026-12-17T23:00:00Z"), 60),
        (75, Some("2026-12-17T22:40:00Z"), 60),
        (80, Some("2026-12-18T00:00:00+01:00"), 60),
        (89, Some("2026-12-17T23:00:00Z"), 60),
    ] {
        probe(stamp);
        let at = base + TimeDelta::minutes(minute);
        assert!(
            !reconcile_active_turn(&host, group.id, at).await.unwrap(),
            "minute {minute}"
        );
        let workflow = store::workflow(group.id).await.unwrap().unwrap();
        assert_eq!(
            workflow.live_progress_at(),
            Some(base + TimeDelta::minutes(last_change)),
            "minute {minute}"
        );
    }
    assert!(
        reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(90))
            .await
            .unwrap()
    );
}

#[laravel::test(app = app)]
async fn live_run_progress_alone_resets_inactivity(_app: Application) {
    assert_work_progress_keeps_turn_alive(Some("run:1")).await;
}

#[laravel::test(app = app)]
async fn background_work_progress_alone_resets_inactivity(_app: Application) {
    assert_work_progress_keeps_turn_alive(None).await;
}

/// A live continuation and unsettled background work share the same silence limit.
async fn assert_silent_work_stalls(live: orbit_proto::conn::ThreadActivity) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let agent = store::agent(store::agents(group.id, None).await.unwrap()[0].id)
        .await
        .unwrap();
    let thread = agent.conversation_id.clone().unwrap();
    let base = Utc::now();
    turn_status(&fake, sample_usage(&thread, 1, 0, 900), Some(live.clone()));
    assert!(!reconcile_active_turn(&host, group.id, base).await.unwrap());
    mark_turn_ended(group.id, base).await;

    for minutes in [16, 29] {
        assert!(
            !reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(minutes))
                .await
                .unwrap(),
            "{live:?} flagged at {minutes}m while Conn holds work"
        );
    }
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);

    assert!(
        reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(30))
            .await
            .unwrap()
    );
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::TurnFailed));
    assert!(
        task.attention
            .as_ref()
            .unwrap()
            .message
            .as_deref()
            .unwrap_or("")
            .contains("stalled with no further progress")
    );
}

#[laravel::test(app = app)]
async fn reconcile_watchdog_waits_for_a_settle_while_conn_holds_delegated_work(_app: Application) {
    Box::pin(assert_silent_work_stalls(activity(
        1,
        30,
        "2026-12-17T22:47:19.000Z",
        None,
        Some(false),
    )))
    .await;
}

#[laravel::test(app = app)]
async fn reconcile_watchdog_waits_for_a_settle_while_conn_reports_a_live_run(_app: Application) {
    Box::pin(assert_silent_work_stalls(activity(
        2,
        31,
        "2026-12-17T22:47:19.000Z",
        Some("run:2"),
        None,
    )))
    .await;
}

/// A failed wait or activity read keeps Conn's last answer until the inactivity limit.
#[laravel::test(app = app)]
async fn reconcile_watchdog_keeps_pending_work_across_failed_probes(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let agent = store::agent(store::agents(group.id, None).await.unwrap()[0].id)
        .await
        .unwrap();
    let thread = agent.conversation_id.clone().unwrap();
    let base = Utc::now();
    let stamp = "2026-12-17T22:47:19.000Z";
    let usage = || sample_usage(&thread, 1, 0, 900);
    turn_status(
        &fake,
        usage(),
        Some(activity(1, 30, stamp, None, Some(false))),
    );
    assert!(!reconcile_active_turn(&host, group.id, base).await.unwrap());
    mark_turn_ended(group.id, base).await;
    for (minutes, live) in [
        (5, Some(activity(1, 30, stamp, None, Some(false)))),
        (10, Some(activity(1, 30, stamp, None, Some(false)))),
        // The wait fails; then the whole activity read fails.
        (16, Some(activity(1, 30, stamp, None, None))),
        (20, None),
        (29, None),
    ] {
        turn_status(&fake, usage(), live);
        assert!(
            !reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(minutes))
                .await
                .unwrap(),
            "flagged at {minutes}m after Conn said work is pending"
        );
    }
    assert!(
        reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(30))
            .await
            .unwrap()
    );
    let task = tasks::find(group.id).await.unwrap();
    assert!(
        task.attention
            .as_ref()
            .unwrap()
            .message
            .as_deref()
            .unwrap_or("")
            .contains("stalled with no further progress")
    );
}

/// First watchdog stall records one `stalled_turn` retry, skips parking, wakes a sleeping
/// instance when resending through `prepare_start`, and parks for human attention only if that
/// single retry also stalls.
#[laravel::test(app = app)]
async fn stalled_turn_retries_once_waking_asleep_instance_then_parks_on_second_stall(
    _app: Application,
) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let agent = store::agent(store::agents(group.id, None).await.unwrap()[0].id)
        .await
        .unwrap();
    let thread = agent.conversation_id.clone().unwrap();
    let base = Utc::now();

    // Seed progress on a live run, then stall at +30 m (`INACTIVITY_STALL`).
    turn_status(
        &fake,
        sample_usage(&thread, 1, 0, 900),
        Some(activity(
            1,
            10,
            "2026-12-21T00:10:00.000Z",
            Some("run:1"),
            None,
        )),
    );
    assert!(!reconcile_active_turn(&host, group.id, base).await.unwrap());
    fake.calls.lock().unwrap().clear();

    let stall1 = base + TimeDelta::minutes(30);
    reconcile_active_turns(&host, stall1).await.unwrap();
    crate::park::settled().await;
    // First stall: flagged `TurnFailed`, 1-attempt retry recorded, and NOT parked.
    assert_eq!(
        attention(&tasks::find(group.id).await.unwrap()),
        Some(AttentionReason::TurnFailed)
    );
    let waiting = crate::retries::get(group.id, crate::retries::RetryKind::StalledTurn)
        .await
        .unwrap()
        .expect("first stall must record a stalled_turn retry");
    assert_eq!(waiting.attempts, 0);
    turn_failures::assert_causes(group.id, &[("stalled", None)]).await;
    assert!(!crate::park::consider(&host, group.id).await.unwrap());
    assert_eq!(fake.power(), "awake");
    assert!(!fake.calls().contains(&"instance_sleep_frozen"));

    // Simulate an asleep task instance when the retry fires: the resend path must wake it first.
    *fake.power.lock().unwrap() = "asleep";
    fake.calls.lock().unwrap().clear();
    crate::retries::tick_at(&host, stall1 + TimeDelta::minutes(2))
        .await
        .unwrap();
    woken(&fake).await;
    assert_eq!(fake.calls(), ["instance_wake", "task_turn"]);
    assert_eq!(fake.power(), "awake");
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
    let sent = fake.prompts.lock().unwrap().last().cloned().unwrap();
    assert!(sent.contains("Retry the previous failed turn"), "{sent}");

    // Another tick while the retried turn is in flight keeps the spent row without exhausting it.
    crate::retries::tick_at(&host, stall1 + TimeDelta::minutes(4))
        .await
        .unwrap();
    let claimed = crate::retries::get(group.id, crate::retries::RetryKind::StalledTurn)
        .await
        .unwrap()
        .expect("spent retry row must remain while retried turn runs");
    assert_eq!(claimed.attempts, 1);
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);

    // The retry makes progress, then its work timestamp stops advancing for 30 minutes.
    let mut live = activity(2, 10, "2026-12-21T00:15:00Z", Some("run:2"), None);
    live.last_work_progress_at = Some("2026-12-21T00:15:00Z".into());
    turn_status(&fake, sample_usage(&thread, 1, 0, 900), Some(live));
    let resumed = stall1 + TimeDelta::minutes(5);
    assert!(
        !reconcile_active_turn(&host, group.id, resumed)
            .await
            .unwrap()
    );
    fake.calls.lock().unwrap().clear();
    reconcile_active_turns(&host, resumed + TimeDelta::minutes(30))
        .await
        .unwrap();
    crate::park::settled().await;
    for _ in 0..400 {
        if fake.power() == "asleep" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::TurnFailed));
    assert!(
        task.attention
            .as_ref()
            .unwrap()
            .message
            .as_deref()
            .unwrap_or("")
            .contains(crate::retries::EXHAUSTED)
    );
    assert!(
        crate::retries::get(group.id, crate::retries::RetryKind::StalledTurn)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(fake.power(), "asleep");
    assert_eq!(fake.calls(), ["task_history", "instance_sleep_frozen"]);
    // Clearing the calls above made the fake give the retried turn the first one's run ID, so only the last flag counts.
    assert_eq!(
        turn_failures::causes(group.id).await.pop(),
        Some(Some(("stalled".to_owned(), None)))
    );
}

/// If a claimed `stalled_turn` resend fails before the turn is sent, the next tick takes the
/// `exhausted()` path, keeps the `TurnFailed` attention flag (with the exhausted note), and
/// schedules freeze-parking so the Linux instance does not stay awake indefinitely.
#[laravel::test(app = app)]
async fn stalled_turn_failed_resend_after_claim_exhausts_and_parks_on_next_tick(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let agent = store::agent(store::agents(group.id, None).await.unwrap()[0].id)
        .await
        .unwrap();
    let thread = agent.conversation_id.clone().unwrap();
    let base = Utc::now();

    turn_status(
        &fake,
        sample_usage(&thread, 1, 0, 900),
        Some(activity(
            1,
            10,
            "2026-12-21T00:10:00.000Z",
            Some("run:1"),
            None,
        )),
    );
    assert!(!reconcile_active_turn(&host, group.id, base).await.unwrap());
    fake.calls.lock().unwrap().clear();

    // First stall records the 1-attempt `stalled_turn` retry and leaves the instance awake.
    let stall1 = base + TimeDelta::minutes(30);
    reconcile_active_turns(&host, stall1).await.unwrap();
    crate::park::settled().await;
    assert_eq!(
        attention(&tasks::find(group.id).await.unwrap()),
        Some(AttentionReason::TurnFailed)
    );
    assert_eq!(fake.power(), "awake");

    // Simulate a transient `host.instance()` failure after `claim` during the retry tick.
    *fake.instance_refusal.lock().unwrap() = Some(Refusal::new(
        503,
        "instance.unavailable",
        "Transient instance lookup error.",
    ));
    crate::retries::tick_at(&host, stall1 + TimeDelta::minutes(2))
        .await
        .unwrap();
    *fake.instance_refusal.lock().unwrap() = None;

    let claimed = crate::retries::get(group.id, crate::retries::RetryKind::StalledTurn)
        .await
        .unwrap()
        .expect("failed resend after claim must leave the spent row for the next tick");
    assert_eq!(claimed.attempts, 1);
    assert_eq!(fake.calls(), Vec::<&str>::new());
    assert_eq!(fake.power(), "awake");

    // The next tick sees the budget is spent, exhausts the row, keeps `TurnFailed`, and parks.
    crate::retries::tick_at(&host, stall1 + TimeDelta::minutes(4))
        .await
        .unwrap();
    crate::park::settled().await;
    for _ in 0..400 {
        if fake.power() == "asleep" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::TurnFailed));
    assert!(
        task.attention
            .as_ref()
            .unwrap()
            .message
            .as_deref()
            .unwrap_or("")
            .contains(crate::retries::EXHAUSTED)
    );
    assert!(
        crate::retries::get(group.id, crate::retries::RetryKind::StalledTurn)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(fake.power(), "asleep");
    assert_eq!(fake.calls(), ["task_history", "instance_sleep_frozen"]);
}

/// A line diff read that fails while usage reads keeps the last diff: flapping between a
/// nonzero diff and a failed read is no progress, and the settle bound still fires on time.
#[laravel::test(app = app)]
async fn reconcile_watchdog_keeps_the_last_diff_across_failed_diff_reads(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let agent = store::agent(store::agents(group.id, None).await.unwrap()[0].id)
        .await
        .unwrap();
    let thread = agent.conversation_id.clone().unwrap();
    let base = Utc::now();
    let read = |diff: bool| {
        *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Active {
            usage: Some(sample_usage(&thread, 1, 0, 500)),
            line_diff: diff.then(|| LineDiff {
                thread_id: thread.clone(),
                turns: 1,
                files: 5,
                additions: 120,
                deletions: 7,
            }),
            activity: None,
        });
    };
    read(true);
    assert!(!reconcile_active_turn(&host, group.id, base).await.unwrap());
    mark_turn_ended(group.id, base).await;
    for (minutes, diff) in [(3, false), (6, true), (9, false), (12, true), (14, false)] {
        read(diff);
        assert!(
            !reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(minutes))
                .await
                .unwrap()
        );
    }
    read(true);
    assert!(
        reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(16))
            .await
            .unwrap()
    );
    assert_eq!(
        attention(&tasks::find(group.id).await.unwrap()),
        Some(AttentionReason::TurnFailed)
    );
}

/// A truly idle turn still trips the zero-progress bound when Conn's activity does not move, and
/// activity seen once and then missing never reads as progress.
#[laravel::test(app = app)]
async fn reconcile_watchdog_flags_idle_turn_whose_activity_never_moves(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let agent = store::agent(store::agents(group.id, None).await.unwrap()[0].id)
        .await
        .unwrap();
    let thread = agent.conversation_id.clone().unwrap();
    let base = Utc::now();
    let idle = || activity(1, 2, "2026-12-17T22:00:00.000Z", Some("run:1"), Some(false));
    for (minutes, live) in [
        (5, Some(idle())),
        (10, None),
        (15, Some(idle())),
        (20, None),
    ] {
        turn_status(&fake, sample_usage(&thread, 0, 1, 0), live);
        assert!(
            !reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(minutes))
                .await
                .unwrap()
        );
    }
    turn_status(&fake, sample_usage(&thread, 0, 1, 0), Some(idle()));
    assert!(
        reconcile_active_turn(&host, group.id, base + TimeDelta::minutes(26))
            .await
            .unwrap()
    );
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::TurnFailed));
    assert!(
        task.attention
            .as_ref()
            .unwrap()
            .message
            .as_deref()
            .unwrap_or("")
            .contains("made no observable progress")
    );
}

/// A turn row stored before live activity existed still reads, and its snapshot without
/// activity compares cleanly with a new one.
#[test]
fn turn_progress_rows_without_activity_still_decode() {
    let old = json!({
        "turns": 1, "turns_without_usage": 0, "input_tokens": 10, "output_tokens": 2,
        "reasoning_tokens": 0, "line_diff_turns": 0, "line_diff_files": 0,
        "line_diff_additions": 0, "line_diff_deletions": 0
    });
    let old: TurnProgress = serde_json::from_value(old).unwrap();
    assert!(old.activity.is_none());
    let mut new = old.clone();
    new.activity = Some(ActivityProgress {
        run_count: 1,
        item_count: 9,
        updated_at: None,
        last_work_progress_at: None,
        work_settled: None,
        live_run: false,
    });
    // Activity on one side only is not progress.
    assert!(!new.advanced_since(&old));
    assert!(!old.advanced_since(&new));
    let mut later = new.clone();
    later.activity.as_mut().unwrap().item_count = 10;
    assert!(later.advanced_since(&new));
    // Fewer items (a rollback) is not progress.
    assert!(!new.advanced_since(&later));
    let encoded = serde_json::to_value(&old).unwrap();
    assert!(encoded.get("activity").is_none());
}

#[laravel::test(app = app)]
async fn wake_respects_task_slots_when_full_and_wakes_once_a_slot_opens(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("asleep").await;
    // Simulate a full Linux node (2 of its 2 `task_slots` are taken).
    *fake.node_task_slots.lock().unwrap() = Some(2);
    *fake.used_task_slots.lock().unwrap() = 2;

    feedback_round(&fake.host(), &group).await;
    wake::settled_claims().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Must NOT oversubscribe the full node and must NOT flag `wake_failed`: defers cleanly.
    assert_eq!(fake.calls(), Vec::<&str>::new());
    assert_eq!(fake.power(), "asleep");
    assert!(tasks_store::wake_requested(group.id).await.unwrap());
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);

    // Once a slot opens (1 of 2 is taken) and capacity changes, deferred wake runs.
    *fake.used_task_slots.lock().unwrap() = 1;
    crate::queue::wake_linux(&fake.host()).await;
    wake::settled_claims().await;
    woken(&fake).await;

    assert_eq!(fake.calls(), ["instance_wake", "task_turn"]);
    assert_eq!(fake.power(), "awake");
    assert!(!tasks_store::wake_requested(group.id).await.unwrap());
    assert!(turn_accepted(
        &store::workflow(group.id).await.unwrap().unwrap()
    ));
}

/// The wake of a nested-fleet Project's task instance needs two slots: one free slot defers an automatic wake and
/// refuses `task:wake`, and two free ones admit it.
#[laravel::test(app = app)]
async fn a_nested_fleet_wake_needs_two_free_task_slots(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("asleep").await;
    *fake.nested_fleet.lock().unwrap() = true;
    *fake.node_task_slots.lock().unwrap() = Some(3);
    *fake.used_task_slots.lock().unwrap() = 2;
    let host = fake.host();

    let refused = explicit_request(&host, group.id, Uuid::new_v4())
        .await
        .unwrap_err();
    assert_eq!(
        refused.code,
        orbit_extension::INSTANCE_TASK_CAPACITY_REACHED
    );
    feedback_round(&host, &group).await;
    wake::settled_claims().await;
    assert_eq!(fake.calls(), Vec::<&str>::new());
    assert_eq!(claimed_wakes().await, 0);
    assert!(tasks_store::wake_requested(group.id).await.unwrap());
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);

    *fake.used_task_slots.lock().unwrap() = 1;
    crate::queue::wake_linux(&host).await;
    wake::settled_claims().await;
    woken(&fake).await;
    assert_eq!(fake.calls(), ["instance_wake", "task_turn"]);
    assert_eq!(fake.power(), "awake");
}

/// A wake only `task:wake` asked for wakes the task instance and changes nothing else: no turn, no cleared flag, no
/// park, and the workflow stays as it was. Its `request_id` replays it; another task cannot use that `request_id`.
#[laravel::test(app = app)]
async fn task_wake_alone_resumes_nothing_and_replays_by_request_id(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    tasks_store::flag(
        group.id,
        AttentionReason::WakeFailed,
        Some("An earlier wake failed."),
        Utc::now(),
    )
    .await
    .unwrap();
    let before = store::workflow(group.id).await.unwrap().unwrap();
    let fake = fake("asleep").await;
    let host = fake.host();
    let request = Uuid::new_v4();

    let first = answered(
        wake::explicit(Arc::clone(&host), &operator(), group.id, explicit(request))
            .await
            .unwrap(),
    )
    .await;
    woken(&fake).await;
    assert_eq!(fake.calls(), ["instance_wake"]);
    assert_eq!(fake.power(), "awake");
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::WakeFailed));
    assert_eq!(
        tasks::status_of(&task).unwrap(),
        TaskStatus::WaitingForReview
    );
    assert_eq!(
        format!("{:?}", store::workflow(group.id).await.unwrap().unwrap()),
        format!("{before:?}")
    );

    // The same request_id replays the Operation and wakes nothing again.
    let again = answered(
        wake::explicit(Arc::clone(&host), &operator(), group.id, explicit(request))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(again, first);
    assert_eq!(wake_operations(&fake), 1);
    // Read access alone never wakes: a caller without Hub access is refused before anything is recorded.
    let refused = wake::explicit(
        Arc::clone(&host),
        &orbit_extension::testing::caller("reader"),
        group.id,
        explicit(Uuid::new_v4()),
    )
    .await
    .unwrap_err();
    assert_eq!(
        (refused.status, refused.code),
        (403, "node_access.required")
    );
    assert_eq!(fake.calls(), ["instance_wake"]);
    assert_eq!(wake_operations(&fake), 1);
}

#[laravel::test(app = app)]
async fn deferred_wake_claims_freed_slot_ahead_of_linux_queue_without_oversubscribing(
    _app: Application,
) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("asleep").await;
    // Node has 1 slot and is currently full (1/1).
    *fake.node_task_slots.lock().unwrap() = Some(1);
    *fake.used_task_slots.lock().unwrap() = 1;

    feedback_round(&fake.host(), &group).await;
    wake::settled_claims().await;
    assert_eq!(fake.calls(), Vec::<&str>::new());
    assert!(tasks_store::wake_requested(group.id).await.unwrap());

    // Hold `instance_wake` in flight so we can observe the slot state right after `settled_claims`.
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));
    *fake.used_task_slots.lock().unwrap() = 0;

    crate::queue::wake_linux(&fake.host()).await;
    wake::settled_claims().await;

    // The deferred wake claimed the 1 freed slot immediately, and core hears of it while it decides on a queued start,
    // so it cannot oversubscribe the node with a `todo` task.
    assert_eq!(wake::claimed_on("dev").await, [INSTANCE]);

    gate.notify_one();
    woken(&fake).await;
    assert_eq!(fake.calls(), ["instance_wake", "task_turn"]);
    assert_eq!(fake.power(), "awake");
}

#[laravel::test(app = app)]
async fn failed_wake_does_not_self_spawn_duplicate_wake(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("asleep").await;
    *fake.node_task_slots.lock().unwrap() = Some(1);
    *fake.used_task_slots.lock().unwrap() = 0;
    *fake.wake_error.lock().unwrap() = Some("The node is offline.".into());

    feedback_round(&fake.host(), &group).await;
    woken(&fake).await;
    wake::settled_claims().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(fake.calls(), ["instance_wake"]);
    assert!(!tasks_store::wake_requested(group.id).await.unwrap());
    assert_eq!(
        attention(&tasks::find(group.id).await.unwrap()),
        Some(AttentionReason::WakeFailed)
    );
}

/// A second admission of a task whose wake already runs, such as the deferred-wake retry a fleet `node.converge`'s hook
/// starts while that wake's `instance.wake` waits behind the converge, leaves the admission count before it waits for
/// the running wake: `settled_claims` answers at once, and the second admission finds nothing left to wake.
#[laravel::test(app = app)]
async fn settled_claims_never_waits_behind_a_running_wake(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("asleep").await;
    *fake.node_task_slots.lock().unwrap() = Some(1);
    *fake.used_task_slots.lock().unwrap() = 0;
    // The running wake's node wake waits, as one queued behind a fleet converge does.
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));

    feedback_round(&fake.host(), &group).await;
    wake::settled_claims().await;
    assert_eq!(wake_operations(&fake), 1);
    assert!(tasks_store::wake_requested(group.id).await.unwrap());

    crate::queue::wake_linux(&fake.host()).await;
    tokio::time::timeout(Duration::from_secs(5), wake::settled_claims())
        .await
        .expect("settled_claims waited behind the running wake");
    assert_eq!(wake_operations(&fake), 1, "the running wake is not doubled");

    gate.notify_one();
    woken(&fake).await;
    wake::settled_claims().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fake.calls(), ["instance_wake", "task_turn"]);
    assert_eq!(wake_operations(&fake), 1);
    assert_eq!(fake.power(), "awake");
}

#[test]
fn is_eligible_linux_task_node_matches_unconfigured_fleet_fallback() {
    let unconfigured = vec![
        LinuxTaskNode {
            name: "dev-a".into(),
            task_instances: None,
        },
        LinuxTaskNode {
            name: "dev-disabled".into(),
            task_instances: Some(false),
        },
    ];
    assert!(crate::queue::is_eligible_linux_task_node(
        &unconfigured,
        "dev-a"
    ));
    assert!(!crate::queue::is_eligible_linux_task_node(
        &unconfigured,
        "dev-disabled"
    ));
    assert!(!crate::queue::is_eligible_linux_task_node(
        &unconfigured,
        "ingress"
    ));

    let opted_in = vec![
        LinuxTaskNode {
            name: "beast".into(),
            task_instances: Some(true),
        },
        LinuxTaskNode {
            name: "unopted".into(),
            task_instances: None,
        },
    ];
    assert!(crate::queue::is_eligible_linux_task_node(
        &opted_in, "beast"
    ));
    assert!(!crate::queue::is_eligible_linux_task_node(
        &opted_in, "unopted"
    ));
}

/// A requested wake that its Linux node has no slots for says why it waits, keeps its place and holds the node for itself
/// (`task/park-and-wake`).
mod deferred_wakes {
    use orbit_extension::{Extension, INSTANCE_TASK_CAPACITY_REACHED};

    use super::*;
    use crate::{queue, teardown};

    pub(super) const OTHER: i64 = INSTANCE + 1;

    pub(super) fn slots(fake: &Fake, cap: u16, used: usize) {
        *fake.node_task_slots.lock().unwrap() = Some(cap);
        *fake.used_task_slots.lock().unwrap() = used;
    }

    /// Holds each wake at the node until notified.
    fn hold(fake: &Fake) -> Arc<tokio::sync::Notify> {
        let gate = Arc::new(tokio::sync::Notify::new());
        *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    /// A step of `task` asks for its wake.
    pub(super) async fn ask(fake: &Arc<Fake>, task: i64) {
        tasks_store::request_wake(task, Utc::now()).await.unwrap();
        signal(fake).await;
    }

    pub(super) async fn signal(fake: &Arc<Fake>) {
        queue::wake_linux(&fake.host()).await;
        queue::settled().await;
    }

    /// Another running task, with sleeping task instance [`OTHER`].
    pub(super) async fn another() -> i64 {
        let id = tasks_store::insert(
            &tasks_store::New {
                parent: None,
                objectives: Some(&[crate::objective::review("test", "Check checkout")]),
                project_id: 1,
                title: "Other work",
                brief: "Fix cart",
                status: "running",
                issue: None,
                runner: None,
                mode: None,
                owner: None,
                ready_at: None,
            },
            Utc::now(),
        )
        .await
        .unwrap();
        tasks_store::reserve_instance(id, "task-2-copy")
            .await
            .unwrap();
        tasks_store::provisioned(id, OTHER, Utc::now())
            .await
            .unwrap();
        id
    }

    pub(super) async fn waiting(task: i64) -> Value {
        let shown = tasks::show(task).await.unwrap();
        assert_eq!(shown["start_waiting"], Value::Null, "{shown}");
        shown["wake_waiting"].clone()
    }

    async fn check_lists(host: &dyn Host, task: i64, wait: &Value) {
        let caller = operator();
        for view in [json!({}), json!({"view": "summary"})] {
            let args = tasks::ListArgs::parse(view.as_object().unwrap()).unwrap();
            let reader = tasks::Reader {
                host,
                caller: &caller,
            };
            let page = tasks::list(reader, &args).await.unwrap();
            let row = page["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == task)
                .unwrap();
            assert_eq!(&row["wake_waiting"], wait, "{view}");
            assert_eq!(row["start_waiting"], Value::Null, "{view}");
            assert_eq!(row["hub"]["instance_state"], "waking");
        }
    }

    fn updates(fake: &Fake) -> usize {
        let events = fake.live_events.lock().unwrap();
        events.iter().filter(|(k, _)| *k == tasks::UPDATED).count()
    }

    /// The tasks whose `tasks.wake` Operation started, in order.
    fn woke(fake: &Fake) -> Vec<i64> {
        fake.operation_inputs()
            .into_iter()
            .filter(|(_, kind, _)| kind == wake::KIND)
            .map(|(_, _, input)| input["task_id"].as_i64().unwrap())
            .collect()
    }

    pub(super) async fn reserved() -> Vec<String> {
        crate::Tasks.deferred_linux_wake_nodes().await.unwrap()
    }

    #[laravel::test(app = app)]
    async fn wake_waiting_shows_a_deferral_once_until_its_admission(_app: Application) {
        let group = task_with_instance().await;
        published(&group).await;
        let fake = fake("asleep").await;
        let host = fake.host();
        slots(&fake, 2, 2);
        assert_eq!(waiting(group.id).await, Value::Null);

        feedback_round(&host, &group).await;
        wake::settled_claims().await;
        let first = waiting(group.id).await;
        assert_eq!(first["code"], INSTANCE_TASK_CAPACITY_REACHED);
        assert_eq!(
            first["message"],
            "Linux task node dev has 2 of its 2 task slots taken and the wake needs 1."
        );
        assert!(first["since"].is_string(), "{first}");
        let row = tasks::find(group.id).await.unwrap();
        assert_eq!(attention(&row), None);
        check_lists(&*host, group.id, &first).await;

        // The same refusal again, also after a restart, is no news.
        let told = updates(&fake);
        signal(&fake).await;
        queue::wake_queued(&host).await.unwrap();
        queue::settled().await;
        assert_eq!(waiting(group.id).await, first);
        assert_eq!(updates(&fake), told);
        // Another number of taken slots is, and the wait keeps its first time.
        *fake.used_task_slots.lock().unwrap() = 3;
        signal(&fake).await;
        let second = waiting(group.id).await;
        assert!(second["message"].as_str().unwrap().contains("3 of its 2"));
        assert_eq!(second["since"], first["since"]);
        assert_eq!(updates(&fake), told + 1);

        // The Hub's start admits it with no start queued. The wait is over before the node answers.
        let gate = hold(&fake);
        *fake.used_task_slots.lock().unwrap() = 1;
        reconcile(&host).await.unwrap();
        queue::settled().await;
        assert_eq!(waiting(group.id).await, Value::Null);
        assert_eq!(claimed_wakes().await, 1);
        assert_eq!(updates(&fake), told + 2);
        assert!(tasks_store::wake_requested(group.id).await.unwrap());
        gate.notify_one();
        woken(&fake).await;
        assert_eq!(fake.calls(), ["instance_wake", "task_turn"]);
        assert_eq!(woke(&fake), [group.id]);
    }

    #[laravel::test(app = app)]
    async fn wake_waiting_tracks_mac_capacity_before_and_after_dispatch(_app: Application) {
        use orbit_proto::instance::INSTANCE_VM_LIMIT_REACHED;

        let task = task_with_instance().await.id;
        let fake = fake("asleep").await;
        mac_vm(&fake, task).await;
        let host = fake.host();
        let mut occupants = Vec::new();
        for name in ["first", "second"] {
            let body = json!({
                "project_id": 1, "title": name, "brief": "Work",
                "objectives": [crate::objective::review("test", "Check checkout")]
            });
            let other = tasks::create(None, &body).await.unwrap();
            let id = other["id"].as_i64().unwrap();
            tasks_store::reserve_instance(id, name).await.unwrap();
            tasks_store::take_slot(id, "mini", Utc::now())
                .await
                .unwrap();
            occupants.push(id);
        }
        let refused = explicit_request(&host, task, Uuid::new_v4())
            .await
            .unwrap_err();
        assert_eq!(refused.code, INSTANCE_TASK_CAPACITY_REACHED);
        assert_eq!(waiting(task).await, Value::Null);

        tasks_store::request_wake(task, Utc::now()).await.unwrap();
        let before = updates(&fake);
        wake::drain_mac(&host).await.unwrap();
        let full = waiting(task).await;
        assert_eq!(full["code"], INSTANCE_VM_LIMIT_REACHED);
        assert!(full["since"].is_string());
        assert!(full["message"].as_str().unwrap().contains("mini"));
        check_lists(&*host, task, &full).await;
        assert_eq!(reserved().await, [""; 0]);
        wake::drain_mac(&host).await.unwrap();
        assert_eq!(updates(&fake), before + 1);
        assert!(tasks_store::drop_slot(occupants[0]).await.unwrap());
        *fake.node_offline.lock().unwrap() = true;
        wake::drain_mac(&host).await.unwrap();
        let offline = waiting(task).await;
        assert_eq!(offline["code"], INSTANCE_VM_LIMIT_REACHED);
        assert_eq!(offline["since"], full["since"]);
        assert!(offline["message"].as_str().unwrap().contains("offline"));
        assert!(fake.wake_instances.lock().unwrap().is_empty());

        *fake.node_offline.lock().unwrap() = false;
        fake.vm_full.lock().unwrap().push(INSTANCE);
        wake::drain_mac(&host).await.unwrap();
        woken(&fake).await;
        let refused = waiting(task).await;
        assert_eq!(refused["code"], INSTANCE_VM_LIMIT_REACHED);
        assert_eq!(refused["message"], "The Mac runs two VMs.");
        check_lists(&*host, task, &refused).await;
        assert!(
            !tasks_store::task_instance(task)
                .await
                .unwrap()
                .unwrap()
                .slot_held
        );
        assert_eq!(reserved().await, [""; 0]);

        fake.vm_full.lock().unwrap().clear();
        queue::wake(&host).await;
        queue::settled().await;
        woken(&fake).await;
        assert_eq!(waiting(task).await, Value::Null);
        assert!(!tasks_store::wake_requested(task).await.unwrap());
        assert_eq!(fake.power(), "awake");
    }

    #[laravel::test(app = app)]
    async fn an_explicit_mac_wake_refused_by_the_node_has_no_wait(_app: Application) {
        let task = task_with_instance().await.id;
        let fake = fake("asleep").await;
        mac_vm(&fake, task).await;
        fake.vm_full.lock().unwrap().push(INSTANCE);
        let id = explicit_request(&fake.host(), task, Uuid::new_v4())
            .await
            .unwrap();
        let op = fake.settle(id).await.unwrap();
        assert_eq!(
            op.error_code.as_deref(),
            Some(orbit_proto::instance::INSTANCE_VM_LIMIT_REACHED)
        );
        assert_eq!(waiting(task).await, Value::Null);
        assert!(!tasks_store::wake_requested(task).await.unwrap());
    }

    #[laravel::test(app = app)]
    async fn wake_waiting_is_never_recorded_for_a_refused_task_wake(_app: Application) {
        let group = task_with_instance().await;
        published(&group).await;
        let fake = fake("asleep").await;
        let host = fake.host();
        slots(&fake, 1, 1);
        let refuse = async || {
            let told = updates(&fake);
            let refused = explicit_request(&host, group.id, Uuid::new_v4())
                .await
                .unwrap_err();
            assert_eq!(refused.code, INSTANCE_TASK_CAPACITY_REACHED);
            queue::settled().await;
            assert_eq!(updates(&fake), told);
        };
        refuse().await;
        assert_eq!(waiting(group.id).await, Value::Null);
        assert!(!tasks_store::wake_requested(group.id).await.unwrap());
        assert_eq!(reserved().await, [""; 0]);

        // Nor does it reword the wait of a step that waits already.
        ask(&fake, group.id).await;
        let before = waiting(group.id).await;
        *fake.used_task_slots.lock().unwrap() = 2;
        refuse().await;
        assert_eq!(waiting(group.id).await, before);
    }

    #[laravel::test(app = app)]
    async fn wake_waiting_survives_an_admission_that_rolls_back(_app: Application) {
        let group = task_with_instance().await;
        published(&group).await;
        let fake = fake("asleep").await;
        slots(&fake, 1, 1);
        ask(&fake, group.id).await;
        let before = waiting(group.id).await;
        let database = laravel::db::default_connection().unwrap();
        database
            .query(
                "CREATE TRIGGER t1605_fail BEFORE UPDATE OF wake_operation_id ON task_instances
                 WHEN NEW.wake_operation_id IS NOT NULL
                 BEGIN SELECT RAISE(ABORT, 'interrupted'); END",
            )
            .statement()
            .await
            .unwrap();
        *fake.used_task_slots.lock().unwrap() = 0;
        signal(&fake).await;
        assert_eq!(waiting(group.id).await, before);
        assert_eq!(fake.calls(), [""; 0]);
        assert_eq!(claimed_wakes().await, 0);
        assert_eq!(reserved().await, ["dev"]);

        database
            .query("DROP TRIGGER t1605_fail")
            .statement()
            .await
            .unwrap();
        signal(&fake).await;
        assert_eq!(waiting(group.id).await, Value::Null);
        woken(&fake).await;
        let sent = fake.calls();
        let sent = sent.iter().filter(|call| **call == "instance_wake");
        assert_eq!(
            sent.count(),
            1,
            "only the admitted attempt reached the node"
        );
    }

    #[laravel::test(app = app)]
    async fn wake_waiting_ends_when_someone_else_woke_the_task_instance(_app: Application) {
        let group = task_with_instance().await;
        published(&group).await;
        let fake = fake("asleep").await;
        let host = fake.host();
        slots(&fake, 1, 1);
        feedback_round(&host, &group).await;
        wake::settled_claims().await;
        assert_eq!(reserved().await, ["dev"]);

        *fake.power.lock().unwrap() = "awake";
        assert_eq!(reserved().await, [""; 0], "it needs no slot any more");
        assert!(wake::ready(&*host, group.id).await.unwrap());
        assert_eq!(waiting(group.id).await, Value::Null);
        // The step that waited for the wake still goes out, on a full node.
        wake::settled_claims().await;
        woken(&fake).await;
        assert!(!tasks_store::wake_requested(group.id).await.unwrap());
        assert!(fake.calls().contains(&"task_turn"), "{:?}", fake.calls());
    }

    #[laravel::test(app = app)]
    async fn wake_waiting_ends_with_the_task_and_reopens_its_node(_app: Application) {
        let group = task_with_instance().await;
        let other = another().await;
        let fake = fake("asleep").await;
        let host = fake.host();
        fake.needed_task_slots.lock().unwrap().insert(INSTANCE, 2);
        slots(&fake, 2, 1);
        ask(&fake, group.id).await;
        ask(&fake, other).await;
        let before = waiting(group.id).await;

        // A cancel that first needs to read the work keeps the wake and its place.
        let cancel =
            async |check| lifecycle::close(&host, group.id, lifecycle::End::Cancel, check).await;
        let refused = cancel(teardown::Check::Work).await.unwrap_err();
        assert_eq!(refused.code, teardown::WAKING);
        queue::settled().await;
        assert_eq!(waiting(group.id).await, before);
        assert_eq!(reserved().await, ["dev"]);
        assert_eq!(woke(&fake), [0; 0]);

        // With `force` it ends, and nothing else signals the queue: no slot was freed.
        let gate = hold(&fake);
        cancel(teardown::Check::Skip).await.unwrap();
        queue::settled().await;
        let shown = tasks::show(group.id).await.unwrap();
        assert_eq!(shown["status"], "cancelled");
        assert_eq!(shown["wake_waiting"], Value::Null);
        assert_eq!(woke(&fake), [other]);
        assert_eq!(waiting(other).await, Value::Null);
        assert_eq!(reserved().await, [""; 0]);
        gate.notify_one();
    }

    /// A merged task that finishes parked needs no wake: its request, wait and reservation go together.
    #[laravel::test(app = app)]
    async fn wake_waiting_ends_with_a_completion_that_needs_no_wake(_app: Application) {
        let group = task_with_instance().await;
        let other = another().await;
        let fake = fake("asleep").await;
        fake.needed_task_slots.lock().unwrap().insert(INSTANCE, 2);
        slots(&fake, 2, 1);
        ask(&fake, group.id).await;
        ask(&fake, other).await;
        assert_eq!(reserved().await, ["dev"]);
        let gate = hold(&fake);
        assert!(wake::finish_parked(&fake.host(), group.id).await.unwrap());
        queue::settled().await;
        assert_eq!(waiting(group.id).await, Value::Null);
        assert!(!tasks_store::wake_requested(group.id).await.unwrap());
        assert_eq!(woke(&fake), [other]);
        gate.notify_one();
    }

    #[laravel::test(app = app)]
    async fn wake_waiting_reserves_no_offline_or_too_small_node(_app: Application) {
        let group = task_with_instance().await;
        published(&group).await;
        let fake = fake("asleep").await;
        *fake.nested_fleet.lock().unwrap() = true;
        slots(&fake, 1, 0);
        ask(&fake, group.id).await;
        let small = waiting(group.id).await;
        assert_eq!(
            small["message"],
            "Linux task node dev has 1 task slots and the wake needs 2: it waits until the node's task_slots are raised."
        );
        assert_eq!(reserved().await, [""; 0]);

        slots(&fake, 2, 1);
        signal(&fake).await;
        assert_eq!(reserved().await, ["dev"]);
        assert_eq!(waiting(group.id).await["since"], small["since"]);

        // Free slots on an offline node wake nothing and fail nothing.
        *fake.node_offline.lock().unwrap() = true;
        slots(&fake, 2, 0);
        signal(&fake).await;
        let offline = waiting(group.id).await;
        assert!(offline["message"].as_str().unwrap().contains("is offline"));
        assert_eq!(offline["since"], small["since"]);
        assert_eq!(reserved().await, [""; 0]);
        assert_eq!(fake.calls(), [""; 0]);
        assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);

        *fake.node_offline.lock().unwrap() = false;
        assert_eq!(reserved().await, ["dev"]);
        crate::Tasks.linux_task_capacity_changed().await.unwrap();
        queue::settled().await;
        assert_eq!(waiting(group.id).await, Value::Null);
        woken(&fake).await;
        assert_eq!(fake.calls()[0], "instance_wake");
        assert_eq!(woke(&fake), [group.id]);
    }

    /// A node that loses its slot limit while it is offline keeps its deferred wakes until it is back.
    #[laravel::test(app = app)]
    async fn wake_waiting_outlives_a_slot_limit_removed_offline(_app: Application) {
        let group = task_with_instance().await;
        let fake = fake("asleep").await;
        slots(&fake, 1, 1);
        ask(&fake, group.id).await;
        let before = waiting(group.id).await;
        *fake.node_offline.lock().unwrap() = true;
        *fake.node_task_slots.lock().unwrap() = None;
        signal(&fake).await;
        let offline = waiting(group.id).await;
        assert_eq!(
            offline["message"],
            "Linux task node dev is offline: the wake waits until it comes online."
        );
        assert_eq!(offline["since"], before["since"]);
        assert_eq!(reserved().await, [""; 0]);
        assert_eq!(woke(&fake), [0; 0]);

        let _gate = hold(&fake);
        *fake.node_offline.lock().unwrap() = false;
        signal(&fake).await;
        signal(&fake).await;
        assert_eq!(waiting(group.id).await, Value::Null);
        assert_eq!(woke(&fake), [group.id]);
    }

    /// Two tasks on one node: the older wake needs two slots, the younger one.
    async fn heavy_and_light() -> (i64, i64, Arc<Fake>) {
        let heavy = task_with_instance().await.id;
        let light = another().await;
        let fake = fake("asleep").await;
        fake.needed_task_slots.lock().unwrap().insert(INSTANCE, 2);
        slots(&fake, 2, 1);
        ask(&fake, heavy).await;
        ask(&fake, light).await;
        (heavy, light, fake)
    }

    #[laravel::test(app = app)]
    async fn wake_fifo_keeps_a_free_slot_for_an_older_heavier_wake(_app: Application) {
        let (heavy, light, fake) = heavy_and_light().await;
        assert_eq!(
            woke(&fake),
            [0; 0],
            "one slot is free, and the older wake needs two"
        );
        assert_eq!(
            waiting(light).await["message"],
            "Linux task node dev has 1 of its 2 task slots taken and an older wake waits for the free ones."
        );
        assert_eq!(reserved().await, ["dev"]);

        let _gate = hold(&fake);
        *fake.used_task_slots.lock().unwrap() = 0;
        signal(&fake).await;
        assert_eq!(woke(&fake), [heavy]);
        assert_eq!(waiting(heavy).await, Value::Null);
        assert!(
            waiting(light).await["message"]
                .as_str()
                .unwrap()
                .contains("2 of its 2")
        );
        assert_eq!(reserved().await, ["dev"], "for the younger wake now");
    }

    #[laravel::test(app = app)]
    async fn published_pull_request_wake_is_admitted_ahead_of_older_unpublished_linux_wake(
        _app: Application,
    ) {
        let published_task = task_with_instance().await;
        published(&published_task).await;
        let unpublished_older = another().await;
        let fake = fake("asleep").await;
        slots(&fake, 1, 1);
        ask(&fake, unpublished_older).await;
        ask(&fake, published_task.id).await;
        assert_eq!(woke(&fake), [0; 0]);

        // One slot frees up: the published PR wake takes it ahead of the older unpublished wake.
        let _gate = hold(&fake);
        *fake.used_task_slots.lock().unwrap() = 0;
        signal(&fake).await;
        assert_eq!(woke(&fake), [published_task.id]);
        assert_eq!(waiting(published_task.id).await, Value::Null);
        assert!(
            waiting(unpublished_older).await["message"]
                .as_str()
                .unwrap()
                .contains("1 of its 1")
        );
    }

    #[laravel::test(app = app)]
    async fn published_pull_request_wake_holds_free_slots_ahead_of_older_unpublished_lighter_wake(
        _app: Application,
    ) {
        let published_heavy = task_with_instance().await;
        published(&published_heavy).await;
        let unpublished_older_light = another().await;
        let fake = fake("asleep").await;
        fake.needed_task_slots.lock().unwrap().insert(INSTANCE, 2);
        slots(&fake, 2, 2);
        ask(&fake, unpublished_older_light).await;
        ask(&fake, published_heavy.id).await;

        // One of two slots frees: the unpublished lighter wake waits behind the published PR wake.
        *fake.used_task_slots.lock().unwrap() = 1;
        signal(&fake).await;
        assert_eq!(woke(&fake), [0; 0]);
        assert_eq!(
            waiting(unpublished_older_light).await["message"],
            "Linux task node dev has 1 of its 2 task slots taken and a published pull request wake waits for the free ones."
        );

        let _gate = hold(&fake);
        *fake.used_task_slots.lock().unwrap() = 0;
        signal(&fake).await;
        assert_eq!(woke(&fake), [published_heavy.id]);
        assert_eq!(waiting(published_heavy.id).await, Value::Null);
    }

    #[laravel::test(app = app)]
    async fn wake_fifo_never_waits_behind_a_wake_the_node_cannot_hold(_app: Application) {
        let (heavy, light, fake) = heavy_and_light().await;
        let _gate = hold(&fake);
        slots(&fake, 1, 0);
        signal(&fake).await;
        assert_eq!(woke(&fake), [light]);
        assert!(!waiting(heavy).await.is_null());
        assert_eq!(reserved().await, [""; 0]);
    }

    /// A wake that fails gives its slot to the one that waits, and neither runs twice.
    #[laravel::test(app = app)]
    async fn wake_fifo_goes_on_after_a_failed_wake_without_doubling_it(_app: Application) {
        let first = task_with_instance().await;
        published(&first).await;
        let second = another().await;
        let fake = fake("asleep").await;
        slots(&fake, 1, 0);
        fake.fail_wakes(Some("The node said no."));
        let gate = hold(&fake);
        ask(&fake, first.id).await;
        ask(&fake, second).await;
        assert_eq!(woke(&fake), [first.id]);
        assert!(!waiting(second).await.is_null());

        *fake.gate.lock().unwrap() = None;
        gate.notify_one();
        woken(&fake).await;
        queue::settled().await;
        woken(&fake).await;
        assert_eq!(woke(&fake), [first.id, second]);
        assert_eq!(fake.calls(), ["instance_wake", "instance_wake"]);
        assert_eq!(claimed_wakes().await, 0);
        assert_eq!(
            attention(&tasks::find(first.id).await.unwrap()),
            Some(AttentionReason::WakeFailed)
        );
    }

    /// Every signal that may free slots looks at the deferred wakes again, with no start queued.
    #[laravel::test(app = app)]
    async fn wake_retry_runs_on_every_signal_without_a_queued_start(_app: Application) {
        let group = task_with_instance().await;
        published(&group).await;
        let fake = fake("asleep").await;
        let host = fake.host();
        slots(&fake, 1, 1);
        ask(&fake, group.id).await;
        assert!(!tasks_store::has_linux_queued_starts().await.unwrap());
        for used in 2..=6 {
            *fake.used_task_slots.lock().unwrap() = used;
            match used {
                2 => crate::Tasks.linux_task_capacity_changed().await.unwrap(),
                3 => crate::Tasks
                    .copy_admission_may_have_reopened(1)
                    .await
                    .unwrap(),
                4 => crate::Tasks.node_converged("dev").await.unwrap(),
                5 => reconcile(&host).await.unwrap(),
                _ => queue::wake_queued(&host).await.unwrap(),
            }
            queue::settled().await;
            let message = waiting(group.id).await["message"].to_string();
            assert!(
                message.contains(&format!("has {used} of its 1")),
                "{message}"
            );
        }
    }
}

#[path = "park_tests.rs"]
mod park_tests;

#[path = "turn_tests.rs"]
mod turn_tests;

#[path = "gate_tests.rs"]
mod gate_tests;

#[path = "task_teardown_safety.rs"]
mod task_teardown_safety;

#[path = "task_history_capture.rs"]
mod task_history_capture;

#[path = "cancel_pull_request.rs"]
mod cancel_pull_request;

#[path = "publication_tests.rs"]
mod publication_tests;

#[path = "conflict_tests.rs"]
mod conflict_tests;

#[path = "retry_tests.rs"]
mod retry_tests;

#[path = "complete_tests.rs"]
mod complete_tests;

#[path = "check_interruption_tests.rs"]
mod check_interruption_tests;

#[path = "deploy_tests.rs"]
mod deploy_tests;

#[path = "annotator_reservation_tests.rs"]
mod annotator_reservation_tests;

#[path = "annotator_late_arrival_tests.rs"]
mod annotator_late_arrival_tests;

#[path = "interactive_feedback_tests.rs"]
mod interactive_feedback_tests;

#[path = "annotator_intake_tests.rs"]
mod annotator_intake_tests;

/// A `task:wake` wake whose task instance was replaced after the request was accepted and before its job ran sends
/// nothing to the node and fails with `tasks.instance_unavailable`; the task keeps no running wake.
#[laravel::test(app = app)]
async fn task_wake_job_refuses_a_task_instance_replaced_before_it_ran(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("asleep").await;
    let host = fake.host();
    tasks_store::set_wake_operation(group.id, Some(&Uuid::new_v4().to_string()))
        .await
        .unwrap();

    let error = wake::wake_job(&host, group.id, Some(INSTANCE + 1))
        .await
        .unwrap_err();
    assert_eq!(error.code, "tasks.instance_unavailable");
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    assert_eq!(tasks_store::wake_operation(group.id).await.unwrap(), None);

    // The task instance the request named still is the task's: the same job wakes it.
    wake::wake_job(&host, group.id, Some(INSTANCE))
        .await
        .unwrap();
    assert_eq!(fake.calls(), ["instance_wake"]);
}

/// A workflow checkpoint (here the task's completion) still pulls each agent's metrics through Conn, stores them and
/// prices usage that Conn did not cost from the model price in force. Reads never pull (see the Hub's read tests).
#[laravel::test(app = app)]
async fn a_checkpoint_pulls_metrics_and_estimates_their_cost(_app: Application) {
    let group = task_with_instance().await;
    let agent = store::agent_for(group.id, Role::Implementer).await.unwrap();
    store::accept(
        agent,
        &orbit_extension::AcceptedTaskTurn {
            environment_id: "env".into(),
            thread_id: "thread".into(),
            run_id: "run".into(),
        },
    )
    .await
    .unwrap();
    let fake = fake("awake").await;
    let tokens = |input, output| orbit_proto::conn::Tokens {
        input_tokens: input,
        cached_input_tokens: 0,
        cache_creation_tokens: 0,
        output_tokens: output,
        reasoning_tokens: 0,
        other_input_tokens: 0,
        other_output_tokens: 0,
        turns: 1,
    };
    *fake.metrics_reply.lock().unwrap() = Some(orbit_proto::rpc::TaskMetricsReply {
        usage: Ok(Usage {
            thread_id: "thread".into(),
            totals: tokens(1_000_000, 100_000),
            models: vec![orbit_proto::conn::ModelUsage {
                provider: "codex".into(),
                model: "gpt-6.2-sol".into(),
                tokens: tokens(1_000_000, 100_000),
            }],
            turns_without_usage: 0,
            cost_usd: None,
            cost_source: orbit_proto::conn::CostSource::Unreported,
        }),
        line_diff: Ok(LineDiff {
            thread_id: "thread".into(),
            turns: 1,
            files: 1,
            additions: 3,
            deletions: 1,
        }),
        activity: None,
    });
    let host = fake.host();

    complete(&*host, group.id, u64::try_from(INSTANCE).unwrap())
        .await
        .unwrap();
    assert_eq!(
        fake.metrics_reads.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    let agents = store::agents(group.id, None).await.unwrap();
    let usage = agents[0]
        .usage
        .as_ref()
        .expect("the checkpoint stored usage");
    assert_eq!(usage.cost_source, orbit_proto::conn::CostSource::Estimated);
    // 1M uncached input at 2 USD and 0.1M output at 10 USD per million tokens.
    assert!((usage.cost_usd.unwrap() - 3.0).abs() < 1e-9, "{usage:?}");
    assert_eq!(agents[0].line_diff.as_ref().unwrap().additions, 3);
}

/// Conn's answer about `thread`: `out` output tokens, ten times as many input tokens, and `lines` added.
fn metrics_answer(thread: &str, out: u64, lines: u64) -> orbit_proto::rpc::TaskMetricsReply {
    orbit_proto::rpc::TaskMetricsReply {
        usage: Ok(sample_usage(thread, 1, 0, out)),
        line_diff: Ok(LineDiff {
            thread_id: thread.into(),
            turns: 0,
            files: 1,
            additions: lines,
            deletions: 0,
        }),
        activity: None,
    }
}

/// A task whose copy started from [`BASE`], its implementer's turn accepted: the agent, its thread and the run.
async fn running_turn(host: &Arc<dyn Host>, fake: &Fake) -> (Row, i64, String, String) {
    let group = task_with_instance().await;
    tasks_store::record_actual_base(group.id, Some(BASE), None)
        .await
        .unwrap();
    start_claimed(host, group.id).await.unwrap();
    let coords = read_active_turn_coords(group.id).await.unwrap().unwrap();
    let thread = coords.conn_ref.unwrap().1;
    fake.metrics_bases.lock().unwrap().clear();
    fake.live_events.lock().unwrap().clear();
    (group, coords.agent_id, thread, coords.run_id)
}

/// The output tokens and added lines stored for the agent and, the same, for its only conversation.
async fn stored_metrics(agent: i64) -> (Option<u64>, Option<u64>) {
    let row = store::agent(agent).await.unwrap();
    let kept = crate::conversations::of_agents(&[agent]).await.unwrap();
    let view = kept.last().unwrap().view();
    let usage = row.usage.map(|usage| usage.totals.output_tokens);
    let lines = row.line_diff.map(|diff| diff.additions);
    assert_eq!(view["usage"]["totals"]["outputTokens"].as_u64(), usage);
    assert_eq!(view["line_diff"]["additions"].as_u64(), lines);
    (usage, lines)
}

/// The saved turn with its progress times and stall snapshots, and the task's attention.
async fn turn_state(task: i64) -> (Value, Option<AttentionReason>) {
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let attention = attention(&tasks::find(task).await.unwrap());
    (serde_json::to_value(&workflow).unwrap(), attention)
}

fn finished(thread: &str, run: &str) -> Observation {
    Observation {
        instance_id: u64::try_from(INSTANCE).unwrap(),
        event_id: format!("finished-{run}"),
        thread_id: thread.into(),
        project_id: "project".into(),
        delegated: false,
        occurred_at: Utc::now(),
        initial: false,
        event: Event::TurnFinished { run_id: run.into() },
    }
}

#[laravel::test(app = app)]
async fn every_metrics_writer_names_the_recorded_base_and_saves_its_answer(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (group, agent, thread, run) = running_turn(&host, &fake).await;
    let answer = |out, lines| {
        *fake.metrics_reply.lock().unwrap() = Some(metrics_answer(&thread, out, lines));
    };

    answer(10, 1);
    refresh_active_turns(&*host).await.unwrap();
    assert_eq!(stored_metrics(agent).await, (Some(10), Some(1)));

    let probe = metrics_answer(&thread, 20, 2);
    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Active {
        usage: probe.usage.ok(),
        line_diff: probe.line_diff.ok(),
        activity: None,
    });
    reconcile_active_turn(&host, group.id, Utc::now())
        .await
        .unwrap();
    assert_eq!(stored_metrics(agent).await, (Some(20), Some(2)));

    answer(30, 3);
    observe(Arc::clone(&host), &finished(&thread, &run))
        .await
        .unwrap();
    assert_eq!(stored_metrics(agent).await, (Some(30), Some(3)));

    answer(40, 4);
    complete(&*host, group.id, u64::try_from(INSTANCE).unwrap())
        .await
        .unwrap();
    assert_eq!(stored_metrics(agent).await, (Some(40), Some(4)));

    let bases = std::mem::take(&mut *fake.metrics_bases.lock().unwrap());
    assert_eq!(bases, vec![Some(BASE.to_owned()); 4]);

    // Without a recorded base Conn is asked without one.
    tasks_store::sql("UPDATE task_instances SET actual_base_commit = NULL")
        .unwrap()
        .statement()
        .await
        .unwrap();
    refresh_active_turns(&*host).await.unwrap();
    reconcile_active_turn(&host, group.id, Utc::now())
        .await
        .unwrap();
    assert_eq!(*fake.metrics_bases.lock().unwrap(), [None, None]);
}

#[laravel::test(app = app)]
async fn a_refresh_publishes_the_task_only_when_its_card_changes(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (group, agent, thread, _) = running_turn(&host, &fake).await;
    let turn = turn_state(group.id).await;
    let refresh = async |answer: orbit_proto::rpc::TaskMetricsReply| {
        *fake.metrics_reply.lock().unwrap() = Some(answer);
        refresh_active_turns(&*host).await.unwrap();
        std::mem::take(&mut *fake.live_events.lock().unwrap())
            .into_iter()
            .map(|(kind, data)| {
                assert_eq!((kind, &data["id"]), ("task.updated", &json!(group.id)));
                (data["tokens"].clone(), data["line_diff"].clone())
            })
            .collect::<Vec<_>>()
    };
    let lines = |additions: u64| json!({"additions": additions, "deletions": 0});

    let first = metrics_answer(&thread, 10, 1);
    assert_eq!(refresh(first.clone()).await, [(json!(110), lines(1))]);
    assert_eq!(refresh(first).await, []);
    // More tokens alone, then more lines alone.
    let tokens = metrics_answer(&thread, 20, 1);
    assert_eq!(refresh(tokens).await, [(json!(220), lines(1))]);
    let mut edited = metrics_answer(&thread, 20, 2);
    assert_eq!(refresh(edited.clone()).await, [(json!(220), lines(2))]);
    // The card shows neither the files nor the cost.
    edited.line_diff.as_mut().unwrap().files = 9;
    edited.usage.as_mut().unwrap().cost_usd = Some(1.0);
    assert_eq!(refresh(edited).await, []);
    let row = store::agent(agent).await.unwrap();
    assert_eq!(row.line_diff.unwrap().files, 9);
    // A part Conn does not answer keeps what is known.
    let mut partial = metrics_answer(&thread, 30, 0);
    partial.line_diff = Err("conn.unavailable".into());
    assert_eq!(refresh(partial).await, [(json!(330), lines(2))]);

    // The watchdog saves through the same gate.
    turn_status(&fake, sample_usage(&thread, 1, 0, 30), None);
    reconcile_active_turn(&host, group.id, Utc::now())
        .await
        .unwrap();
    assert!(fake.live_events.lock().unwrap().is_empty());
    turn_status(&fake, sample_usage(&thread, 1, 0, 40), None);
    let before = turn_state(group.id).await;
    assert_eq!(turn.1, before.1);
    reconcile_active_turn(&host, group.id, Utc::now())
        .await
        .unwrap();
    assert_eq!(fake.live_events.lock().unwrap().len(), 1);
}

#[laravel::test(app = app)]
async fn a_refresh_skips_idle_tasks_and_survives_a_silent_conn(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (group, agent, thread, _) = running_turn(&host, &fake).await;
    let turn = turn_state(group.id).await;
    let reads = || fake.metrics_reads.load(std::sync::atomic::Ordering::SeqCst);

    // Conn refuses, answers neither metric, and answers about another conversation.
    refresh_active_turns(&*host).await.unwrap();
    let mut neither = metrics_answer(&thread, 1, 1);
    neither.usage = Err("conn.unavailable".into());
    neither.line_diff = Err("conn.unavailable".into());
    for answer in [neither, metrics_answer("another-thread", 1, 1)] {
        *fake.metrics_reply.lock().unwrap() = Some(answer);
        refresh_active_turns(&*host).await.unwrap();
    }
    assert_eq!(reads(), 3);
    assert_eq!(stored_metrics(agent).await, (None, None));
    assert_eq!(turn_state(group.id).await, turn);

    // No Conn reference, no task instance, and no active turn: Conn is not asked.
    *fake.metrics_reply.lock().unwrap() = Some(metrics_answer(&thread, 1, 1));
    let run = async |statement: &'static str| {
        tasks_store::sql(statement)
            .unwrap()
            .statement()
            .await
            .unwrap();
    };
    for (gone, back) in [
        (
            "UPDATE task_agents SET environment_id = NULL",
            "UPDATE task_agents SET environment_id = (SELECT environment_id FROM task_agent_conversations)",
        ),
        (
            "UPDATE task_instances SET instance_id = NULL",
            "UPDATE task_instances SET instance_id = 41",
        ),
    ] {
        run(gone).await;
        refresh_active_turns(&*host).await.unwrap();
        run(back).await;
    }
    assert_eq!(turn_state(group.id).await, turn);
    published(&group).await;
    refresh_active_turns(&*host).await.unwrap();
    assert_eq!(reads(), 3);
    assert!(fake.live_events.lock().unwrap().is_empty());
}

/// Holds one refresh in Conn, runs `meanwhile`, then delivers its old answer (99 output tokens, 99 lines).
async fn late_refresh(fake: &Fake, thread: &str, meanwhile: impl Future<Output = ()>) {
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.metrics_gate.lock().unwrap() = Some(Arc::clone(&gate));
    *fake.metrics_reply.lock().unwrap() = Some(metrics_answer(thread, 99, 99));
    let asked = fake.metrics_reads.load(std::sync::atomic::Ordering::SeqCst);
    let (refreshed, ()) = tokio::join!(refresh_active_turns(fake), async {
        while fake.metrics_reads.load(std::sync::atomic::Ordering::SeqCst) == asked {
            tokio::task::yield_now().await;
        }
        *fake.metrics_gate.lock().unwrap() = None;
        Box::pin(meanwhile).await;
        gate.notify_one();
    });
    refreshed.unwrap();
}

/// An answer asked for before a checkpoint arrives after it, while the same turn still waits for its settle: only the
/// time it was asked for tells it is late.
#[laravel::test(app = app)]
async fn a_late_refresh_never_replaces_a_checkpoint(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (group, agent, thread, run) = running_turn(&host, &fake).await;
    let checkpoint = Mutex::new(None);
    late_refresh(&fake, &thread, async {
        *fake.metrics_reply.lock().unwrap() = Some(metrics_answer(&thread, 50, 5));
        observe(Arc::clone(&host), &finished(&thread, &run))
            .await
            .unwrap();
        let saved = (
            stored_metrics(agent).await,
            turn_state(group.id).await,
            fake.live_events.lock().unwrap().len(),
        );
        *checkpoint.lock().unwrap() = Some(saved);
    })
    .await;

    // The turn is still the active one.
    assert!(read_active_turn_coords(group.id).await.unwrap().is_some());
    let checkpoint = checkpoint.into_inner().unwrap().unwrap();
    assert_eq!(checkpoint.0, (Some(50), Some(5)));
    assert_eq!(stored_metrics(agent).await, checkpoint.0);
    assert_eq!(turn_state(group.id).await, checkpoint.1);
    assert_eq!(fake.live_events.lock().unwrap().len(), checkpoint.2);

    // The next one is on time again.
    *fake.metrics_reply.lock().unwrap() = Some(metrics_answer(&thread, 60, 6));
    refresh_active_turns(&*host).await.unwrap();
    assert_eq!(stored_metrics(agent).await, (Some(60), Some(6)));
}

/// No checkpoint stored anything newer here: the turn, run or conversation alone tells that the answer is late.
#[laravel::test(app = app)]
async fn a_late_refresh_changes_nothing_once_its_turn_run_or_conversation_is_over(
    _app: Application,
) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (group, agent, thread, _) = running_turn(&host, &fake).await;
    let edit = async |change: &dyn Fn(&mut Turn)| {
        let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
        let Step::Agent(active) = &mut workflow.step else {
            panic!("expected an agent turn");
        };
        change(&mut active.turn);
        store::save(group.id, &workflow).await.unwrap();
    };
    late_refresh(&fake, &thread, async {
        edit(&|turn| {
            if let Turn::Accepted { run_id, .. } = turn {
                *run_id = "run:next".into();
            }
        })
        .await;
    })
    .await;
    assert_eq!(stored_metrics(agent).await, (None, None));

    late_refresh(&fake, &thread, async {
        edit(&|turn| {
            if let Turn::Accepted { terminal, .. } = turn {
                *terminal = true;
            }
        })
        .await;
    })
    .await;
    assert_eq!(stored_metrics(agent).await, (None, None));

    edit(&|turn| {
        if let Turn::Accepted { terminal, .. } = turn {
            *terminal = false;
        }
    })
    .await;
    late_refresh(&fake, &thread, async {
        store::new_conversation(agent).await.unwrap();
        let next = AcceptedTaskTurn {
            environment_id: "env".into(),
            thread_id: "next".into(),
            run_id: "run:next".into(),
        };
        store::accept(agent, &next).await.unwrap();
    })
    .await;
    assert_eq!(stored_metrics(agent).await, (None, None));
    assert!(fake.live_events.lock().unwrap().is_empty());
}

/// The refresh stores the agent's usage before the watchdog looks. The turn's first look still counts it as progress.
#[laravel::test(app = app)]
async fn a_refresh_hides_no_progress_from_the_watchdog(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (group, _, thread, _) = running_turn(&host, &fake).await;
    *fake.metrics_reply.lock().unwrap() = Some(metrics_answer(&thread, 10, 1));
    refresh_active_turns(&*host).await.unwrap();

    turn_status(&fake, sample_usage(&thread, 1, 0, 10), None);
    let look = Utc::now() + TimeDelta::minutes(20);
    assert!(!reconcile_active_turn(&host, group.id, look).await.unwrap());
    assert_eq!(last_progress(group.id).await, look);
}

/// The saved time of the turn's last progress.
async fn last_progress(task: i64) -> DateTime<Utc> {
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(active) = workflow.step else {
        panic!("expected an agent turn");
    };
    let Turn::Accepted {
        last_progress_at, ..
    } = active.turn
    else {
        panic!("expected an accepted turn");
    };
    last_progress_at.unwrap()
}

/// Whether the card's refresh reads Conn between the end of a run and the watchdog's look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Card {
    Untouched,
    Refreshed,
}

/// What Conn answers a checkpoint.
#[derive(Clone, Copy)]
enum Answer {
    /// Output tokens and added lines.
    Both(u64, u64),
    Silent,
}

/// Plays a turn in a fresh app: its first run ends at a checkpoint that reads `checkpoints[0]`, each further one ends a
/// continuation run, then `live` is what Conn knows. On a [`Card::Refreshed`] the card's refresh reads it first. Returns, for the
/// watchdog's usage and diff probes 5, 14, 16, 19 and 21 minutes later until one stalls the turn, the minute the saved
/// `last_progress_at` stands at (0 is the end of the last run) and whether it stalled.
fn continuation(checkpoints: &[Answer], live: (u64, u64), card: Card) -> Vec<(i64, bool)> {
    laravel::testing::__run(app().scope(async || {
        let fake = fake("awake").await;
        let host = fake.host();
        let (group, _, thread, run) = running_turn(&host, &fake).await;
        let answers = |answer| {
            *fake.metrics_reply.lock().unwrap() = match answer {
                Answer::Both(out, lines) => Some(metrics_answer(&thread, out, lines)),
                Answer::Silent => None,
            };
        };
        for (index, checkpoint) in checkpoints.iter().enumerate() {
            answers(*checkpoint);
            let run = if index == 0 {
                run.clone()
            } else {
                format!("run:continuation-{index}")
            };
            observe(Arc::clone(&host), &finished(&thread, &run))
                .await
                .unwrap();
            if card == Card::Refreshed {
                // Between the runs too: the newest live reading is never what a later look compares with.
                answers(Answer::Both(live.0, live.1));
                refresh_active_turns(&*host).await.unwrap();
            }
        }
        let end = last_progress(group.id).await;
        let mut looks = Vec::new();
        for minutes in [5, 14, 16, 19, 21] {
            let probe = metrics_answer(&thread, live.0, live.1);
            *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Active {
                usage: probe.usage.ok(),
                line_diff: probe.line_diff.ok(),
                activity: None,
            });
            let now = end + TimeDelta::minutes(minutes);
            let stalled = reconcile_active_turn(&host, group.id, now).await.unwrap();
            looks.push(((last_progress(group.id).await - end).num_minutes(), stalled));
            if stalled {
                break;
            }
        }
        looks
    }))
}

/// A run can end before the watchdog's first look and leave work that goes on. That look measures against what the
/// checkpoint read, so the card's refresh in between changes neither the saved progress nor when the turn stalls.
#[test]
fn a_refresh_changes_no_stall_decision_after_a_run_ended() {
    use Answer::{Both, Silent};
    // The continuation went on until the look at 5 minutes: the settle bound of 15 counts from there.
    let went_on = vec![(5, false), (5, false), (5, false), (5, false), (5, true)];
    // Nothing happened after the checkpoint: it counts from the run's end, and no look buys more time.
    let unchanged = vec![(0, false), (0, false), (0, true)];
    for (case, checkpoints, live, expected) in [
        ("tokens", &[Both(50, 3)][..], (60, 3), &went_on),
        ("lines", &[Both(50, 3)], (50, 4), &went_on),
        ("nothing", &[Both(50, 3)], (50, 3), &unchanged),
        // A continuation run ended as well: its own checkpoint is the measure.
        ("next run", &[Both(50, 3), Both(60, 4)], (60, 4), &unchanged),
        ("after it", &[Both(50, 3), Both(60, 4)], (70, 4), &went_on),
        // Conn did not answer the checkpoint, so nothing says that the usage is older.
        ("silent", &[Silent], (60, 3), &went_on),
    ] {
        for card in [Card::Untouched, Card::Refreshed] {
            let looks = continuation(checkpoints, live, card);
            assert_eq!(&looks, expected, "{case}, {card:?}");
        }
    }
}

/// A run that ended before Conn's acceptance was saved takes its checkpoint at the dispatch: that is the measure as well.
#[laravel::test(app = app)]
async fn a_replayed_end_keeps_its_checkpoint_apart_from_the_refresh(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (group, _, thread, first) = running_turn(&host, &fake).await;
    // The fake counts its runs, so the next turn's is known before it is sent.
    let run = first.replace('1', "2");
    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    let Step::Agent(active) = &mut workflow.step else {
        panic!("expected an agent turn");
    };
    active.turn = Turn::Pending {
        request_id: Uuid::now_v7(),
        prompt: Some("Go on.".into()),
        event_id: None,
        buffered: vec![BufferedObservation::from_observation(&finished(
            &thread, &run,
        ))],
        last_failure: None,
    };
    store::save(group.id, &workflow).await.unwrap();
    *fake.metrics_reply.lock().unwrap() = Some(metrics_answer(&thread, 50, 3));
    dispatch_with_host(&host, group.id).await.unwrap();
    let coords = read_active_turn_coords(group.id).await.unwrap().unwrap();
    assert_eq!(coords.run_id, run);

    *fake.metrics_reply.lock().unwrap() = Some(metrics_answer(&thread, 60, 3));
    refresh_active_turns(&*host).await.unwrap();
    turn_status(&fake, sample_usage(&thread, 1, 0, 60), None);
    let end = last_progress(group.id).await;
    let look = end + TimeDelta::minutes(5);
    assert!(!reconcile_active_turn(&host, group.id, look).await.unwrap());
    assert_eq!(last_progress(group.id).await, look);
}

/// Compared with the task's base, the first lines a turn reports can all be from before it: a turn that does nothing
/// stalls as early as before. Lines that change later are progress.
#[laravel::test(app = app)]
async fn the_watchdog_takes_only_changed_lines_against_the_base_as_progress(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (group, _, thread, _) = running_turn(&host, &fake).await;
    let start = Utc::now();
    let look = async |minutes: i64, lines: u64| {
        *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Active {
            usage: Some(sample_usage(&thread, 0, 1, 0)),
            line_diff: metrics_answer(&thread, 0, lines).line_diff.ok(),
            activity: Some(Box::new(activity(
                1,
                2,
                "2026-12-17T22:00:00.000Z",
                Some("run:1"),
                Some(false),
            ))),
        });
        reconcile_active_turn(&host, group.id, start + TimeDelta::minutes(minutes))
            .await
            .unwrap()
    };
    let saved = turn_state(group.id).await.0;
    assert!(!look(5, 120).await);
    // An edit at 10 minutes restarts the wait, and the turn has made progress: 30 minutes of silence are allowed.
    assert!(!look(10, 121).await);
    assert!(!look(36, 121).await);
    assert!(look(41, 121).await);

    // The same turn without the edit made none at all: 25 minutes.
    store::save(group.id, &serde_json::from_value(saved).unwrap())
        .await
        .unwrap();
    tasks_store::sql("UPDATE tasks SET attention_reason = NULL, status = 'running'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    assert!(!look(5, 120).await);
    assert!(!look(24, 120).await);
    assert!(look(26, 120).await);
}

/// The handoff ID a dispatched prompt names, checked against the exact command it prints.
pub(super) fn handoff_in(prompt: &str) -> String {
    assert_eq!(prompt.matches("Receipt handoff ID: ").count(), 1);
    assert_eq!(prompt.matches("~/.orbit/orbit-receipt ").count(), 1);
    let id = prompt
        .lines()
        .find_map(|line| line.strip_prefix("Receipt handoff ID: "))
        .unwrap_or_else(|| panic!("no handoff ID in {prompt}"))
        .to_owned();
    assert!(
        prompt.contains(&format!("\n~/.orbit/orbit-receipt {id} <<'EOF'\n")),
        "{prompt}"
    );
    assert!(!prompt.contains("conn_thread_read"), "{prompt}");
    id
}

/// The active agent's Conn thread now.
pub(super) async fn thread_of(task: i64) -> String {
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(active) = &workflow.step else {
        panic!("expected an active agent")
    };
    store::agent(active.id)
        .await
        .unwrap()
        .conversation_id
        .unwrap()
}

/// The agent writes `receipts` into the task checkout, then Conn reports `run` ended on `thread` and the work settled.
pub(super) async fn end_turn(
    fake: &Arc<Fake>,
    thread: &str,
    run: &str,
    receipts: &[(&str, ReceiptFile)],
) {
    fake.receipts.lock().unwrap().extend(
        receipts
            .iter()
            .map(|(id, file)| ((*id).to_owned(), file.clone())),
    );
    let host = &fake.host();
    let event = |id: String, event: Event| Observation {
        instance_id: u64::try_from(INSTANCE).unwrap(),
        event_id: id,
        thread_id: thread.into(),
        project_id: "project".into(),
        delegated: false,
        occurred_at: Utc::now(),
        initial: false,
        event,
    };
    observe(
        Arc::clone(host),
        &event(format!("finished-{run}"), super::tests::finished(run)),
    )
    .await
    .unwrap();
    observe(
        Arc::clone(host),
        &event(format!("settled-{run}"), super::tests::settled(run, &[]).0),
    )
    .await
    .unwrap();
}

/// Each dispatched prompt names its own handoff ID; the nudge says why the receipt under the first one was unusable,
/// and `missing_receipt` says why the receipt under the nudge's was.
#[laravel::test(app = app)]
async fn dispatch_policy_prompts_name_their_handoff_id_and_unusable_receipts_are_diagnosed(
    _app: Application,
) {
    let group = task_with_instance().await;
    let workflow = queue(&group, Role::Implementer, None, "Go.").await.unwrap();
    store::save(group.id, &workflow).await.unwrap();
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let first = handoff_in(&fake.prompts.lock().unwrap()[0]);
    // The handoff ID is the dispatch's Conn request ID, which the fake names the thread after.
    assert_eq!(thread_of(group.id).await, format!("thread-{first}"));

    Box::pin(end_turn(
        &fake,
        &thread_of(group.id).await,
        "run-1",
        &[(first.as_str(), ReceiptFile::Present("{broken".into()))],
    ))
    .await;
    let prompts = fake.prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2, "the nudge went out");
    let nudge = &prompts[1];
    assert!(
        nudge.contains(&format!(
            "without a valid delivery receipt: receipt {first}: invalid JSON: "
        )),
        "{nudge}"
    );
    assert_eq!(prompts[0].matches("Project policy v1").count(), 1);
    assert!(!nudge.contains("Project policy"));
    let second = handoff_in(nudge);
    assert_ne!(first, second);

    let mut incomplete = json!({
        "candidate_commit": HEAD,
        "check_results": [],
    });
    incomplete["verification_summary"] = json!(" ");
    fake.receipt_reads.lock().unwrap().clear();
    Box::pin(end_turn(
        &fake,
        &thread_of(group.id).await,
        "run-2",
        &[(
            second.as_str(),
            ReceiptFile::Present(incomplete.to_string()),
        )],
    ))
    .await;
    let task = tasks::find(group.id).await.unwrap();
    let flagged = task.attention.unwrap();
    assert_eq!(flagged.reason, AttentionReason::MissingReceipt);
    let message = flagged.message.unwrap();
    assert!(
        message.starts_with(&format!(
            "The agent ended its turn without a valid receipt after one nudge: receipt {second}: objective_evidence has no entry for test; invalid receipt: expected nonblank text"
        )),
        "{message}"
    );
    assert_eq!(fake.prompts.lock().unwrap().len(), 2, "one nudge only");
    // Each exact handoff ID once, the nudge's first: neither receipt was usable.
    assert_eq!(*fake.receipt_reads.lock().unwrap(), [second, first]);
}

/// A node that cannot answer a receipt read fails the settle's observation, so it comes back; it is never read as a
/// missing receipt. Answered later, the same settle decides once, on the one receipt it names.
#[laravel::test(app = app)]
async fn a_receipt_read_the_node_does_not_answer_decides_nothing(_app: Application) {
    let group = task_with_instance().await;
    let workflow = queue(&group, Role::Implementer, None, "Go.").await.unwrap();
    store::save(group.id, &workflow).await.unwrap();
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let handoff = handoff_in(&fake.prompts.lock().unwrap()[0]);
    let thread = thread_of(group.id).await;
    let event = |id: &str, event: Event| Observation {
        instance_id: u64::try_from(INSTANCE).unwrap(),
        event_id: id.into(),
        thread_id: thread.clone(),
        project_id: "project".into(),
        delegated: false,
        occurred_at: Utc::now(),
        initial: false,
        event,
    };
    observe(
        Arc::clone(&host),
        &event("finished-run-1", super::tests::finished("run-1")),
    )
    .await
    .unwrap();
    *fake.receipt_refusal.lock().unwrap() = Some(Refusal::new(
        502,
        "conn.receipt_failed",
        "node tasks-dev did not answer within 10s",
    ));
    let settle = event("settled-run-1", super::tests::settled("run-1", &[]).0);
    let refused = observe(Arc::clone(&host), &settle).await.unwrap_err();
    assert_eq!(refused.code, "conn.receipt_failed");
    assert_eq!(fake.prompts.lock().unwrap().len(), 1, "no nudge");
    assert!(tasks::find(group.id).await.unwrap().attention.is_none());

    *fake.receipt_refusal.lock().unwrap() = None;
    observe(Arc::clone(&host), &settle).await.unwrap();
    assert_eq!(
        *fake.receipt_reads.lock().unwrap(),
        std::slice::from_ref(&handoff)
    );
    let prompts = fake.prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2, "one nudge");
    assert!(
        prompts[1].contains(&format!(
            "no receipt was written under handoff ID {handoff}"
        )),
        "{}",
        prompts[1]
    );
}

/// The wakes that hold task slots on the Fake's node.
async fn claimed_wakes() -> usize {
    wake::claimed_on("dev").await.len()
}

async fn explicit_request(host: &Arc<dyn Host>, group: i64, request: Uuid) -> HostResult<Uuid> {
    match wake::explicit(Arc::clone(host), &operator(), group, explicit(request)).await {
        Ok(response) => Ok(answered(response).await),
        Err(refusal) => Err(refusal),
    }
}

/// `task:wake` takes a node task slot like Orbit's own wake: on a full Linux node it is refused with
/// `instance.task_capacity_reached` and nothing is woken, recorded or reserved, and no turn starts; a repeat changes
/// nothing. Once a slot is free the same `request_id` wakes the task instance once, and replaying it reserves and wakes
/// nothing more.
#[laravel::test(app = app)]
async fn task_wake_takes_a_node_task_slot_and_a_full_node_refuses_it(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let before = store::workflow(group.id).await.unwrap().unwrap();
    let fake = fake("asleep").await;
    *fake.node_task_slots.lock().unwrap() = Some(1);
    *fake.used_task_slots.lock().unwrap() = 1;
    let host = fake.host();
    let request = Uuid::new_v4();

    for _ in 0..2 {
        let refused = explicit_request(&host, group.id, request)
            .await
            .unwrap_err();
        assert_eq!(
            (refused.status, refused.code),
            (409, orbit_extension::INSTANCE_TASK_CAPACITY_REACHED)
        );
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        assert_eq!(wake_operations(&fake), 0);
        assert_eq!(claimed_wakes().await, 0);
        assert!(
            tasks_store::wake_request(&request.to_string())
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(tasks_store::wake_operation(group.id).await.unwrap(), None);
    }
    assert_eq!(fake.power(), "asleep");
    assert_eq!(
        format!("{:?}", store::workflow(group.id).await.unwrap().unwrap()),
        format!("{before:?}")
    );

    // A slot is free now: the same request wakes the task instance once.
    *fake.used_task_slots.lock().unwrap() = 0;
    let first = explicit_request(&host, group.id, request).await.unwrap();
    woken(&fake).await;
    assert_eq!(fake.calls(), ["instance_wake"]);
    assert_eq!(fake.power(), "awake");
    assert_eq!(claimed_wakes().await, 0);
    for _ in 0..2 {
        assert_eq!(
            explicit_request(&host, group.id, request).await.unwrap(),
            first
        );
    }
    assert_eq!(fake.calls(), ["instance_wake"], "a replay wakes nothing");
    assert_eq!(wake_operations(&fake), 1);
    assert_eq!(claimed_wakes().await, 0, "a replay reserves nothing");
}

#[laravel::test(app = app)]
async fn task_wake_capacity_refusal_at_sleeping_gate_points_to_task_step_without_recording(
    _app: Application,
) {
    let group = task_with_instance().await;
    tasks_store::sql(
        "UPDATE tasks SET mode = 'interactive', owner_environment_id = 'env', owner_thread_id = 'a' WHERE id = ?1",
    )
    .unwrap()
    .bind(group.id)
    .statement()
    .await
    .unwrap();
    let group = tasks::find(group.id).await.unwrap();
    published(&group).await;
    let fake = fake("asleep").await;
    *fake.node_task_slots.lock().unwrap() = Some(1);
    *fake.used_task_slots.lock().unwrap() = 1;
    let host = fake.host();

    // Gate opened with an automatic wake already queued (`wake_requested == true`): task:wake
    // refuses without falsely telling the caller to submit task:step while waking.
    Box::pin(feedback_round(&host, &group)).await;
    wake::settled_claims().await;
    assert!(tasks_store::wake_requested(group.id).await.unwrap());
    let while_waking = explicit_request(&host, group.id, Uuid::new_v4())
        .await
        .unwrap_err();
    assert_eq!(
        (while_waking.status, while_waking.code),
        (409, orbit_extension::INSTANCE_TASK_CAPACITY_REACHED)
    );
    assert!(!while_waking.message.contains("submit task:step now"));

    // Sleeping gate with no wake queued (`wake_waiting: null`): task:wake still records nothing,
    // and points the caller to task:step so they can record the step and queue the wake.
    tasks::transaction(async {
        tasks_store::clear_wake(group.id).await?;
        gate::clear_wake(group.id).await
    })
    .await
    .unwrap();
    let request = Uuid::new_v4();
    let while_asleep = explicit_request(&host, group.id, request)
        .await
        .unwrap_err();
    assert_eq!(
        (while_asleep.status, while_asleep.code),
        (409, orbit_extension::INSTANCE_TASK_CAPACITY_REACHED)
    );
    assert!(
        while_asleep
            .message
            .contains("submit task:step now to record the step and queue the wake."),
        "{}",
        while_asleep.message
    );
    assert!(!tasks_store::wake_requested(group.id).await.unwrap());
    assert_eq!(
        tasks_store::wake_waiting_code(group.id).await.unwrap(),
        None
    );
    assert!(
        tasks_store::wake_request(&request.to_string())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(tasks_store::wake_operation(group.id).await.unwrap(), None);

    // Unowned implement-only sleeping gate cannot call task:step, so task:wake does not suggest it.
    tasks_store::sql(
        "UPDATE tasks SET owner_environment_id = NULL, owner_thread_id = NULL WHERE id = ?1",
    )
    .unwrap()
    .bind(group.id)
    .statement()
    .await
    .unwrap();
    let unowned = explicit_request(&host, group.id, Uuid::new_v4())
        .await
        .unwrap_err();
    assert_eq!(
        (unowned.status, unowned.code),
        (409, orbit_extension::INSTANCE_TASK_CAPACITY_REACHED)
    );
    assert!(
        !unowned.message.contains("submit task:step now"),
        "{}",
        unowned.message
    );
}

/// The slot a `task:wake` reserved is released when its admission rolls back (nothing was dispatched) and when the node
/// wake fails, so the node's capacity is not lost: a later request on the one-slot node wakes the task instance once.
#[laravel::test(app = app)]
async fn task_wake_releases_its_node_task_slot_on_a_failed_admission_or_wake(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("asleep").await;
    *fake.node_task_slots.lock().unwrap() = Some(1);
    *fake.used_task_slots.lock().unwrap() = 0;
    let host = fake.host();
    let database = laravel::db::default_connection().unwrap();

    // The request row cannot be written: the admission rolls back with nothing dispatched or reserved.
    database
        .query("CREATE TRIGGER t202_fail BEFORE INSERT ON task_wake_requests BEGIN SELECT RAISE(ABORT, 'interrupted'); END")
        .statement()
        .await
        .unwrap();
    let request = Uuid::new_v4();
    explicit_request(&host, group.id, request)
        .await
        .unwrap_err();
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    assert_eq!(claimed_wakes().await, 0);
    assert_eq!(tasks_store::wake_operation(group.id).await.unwrap(), None);
    database
        .query("DROP TRIGGER t202_fail")
        .statement()
        .await
        .unwrap();

    // The node wake fails: the Operation fails and the slot is free again.
    *fake.wake_error.lock().unwrap() = Some("The node is offline.".into());
    explicit_request(&host, group.id, request).await.unwrap();
    woken(&fake).await;
    assert_eq!(fake.calls(), ["instance_wake"]);
    assert_eq!(fake.power(), "asleep");
    assert_eq!(claimed_wakes().await, 0);

    // The node is back: a fresh request takes the free slot and wakes the task instance once.
    *fake.wake_error.lock().unwrap() = None;
    explicit_request(&host, group.id, Uuid::new_v4())
        .await
        .unwrap();
    woken(&fake).await;
    assert_eq!(fake.calls(), ["instance_wake", "instance_wake"]);
    assert_eq!(fake.power(), "awake");
    assert_eq!(claimed_wakes().await, 0);
}

/// A task instance that is already awake needs no slot: on a full node `task:wake` still answers `already_awake` and
/// sends nothing.
#[laravel::test(app = app)]
async fn task_wake_of_an_awake_task_instance_needs_no_node_task_slot(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    *fake.node_task_slots.lock().unwrap() = Some(1);
    *fake.used_task_slots.lock().unwrap() = 1;
    let host = fake.host();

    explicit_request(&host, group.id, Uuid::new_v4())
        .await
        .unwrap();
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    assert_eq!(wake_operations(&fake), 1);
    assert_eq!(claimed_wakes().await, 0);
}

/// `group` approved `HEAD` with a review receipt and waits for review, unpublished: the approval publishes on its own.
pub(crate) async fn approved_unpublished(group: &Row, publish_operation: Option<Uuid>) {
    let mut workflow = queue(group, Role::Reviewer, Some(commit(HEAD)), "Review.")
        .await
        .unwrap();
    let Step::Agent(active) = &workflow.step else {
        panic!("expected the reviewer")
    };
    let review: Review = serde_json::from_value(json!({
        "verdict": "approved","objective_evidence":[{"id":"test","evidence":"Checked checkout."}], "commit": HEAD, "blocking_findings": [], "title": "Fix checkout", "body": "Changed.",
    }))
    .unwrap();
    store::handoff(
        group.id,
        group.id,
        active.id,
        "run-1",
        Receipt::Review(&review),
    )
    .await
    .unwrap();
    workflow.step = Step::Approved(commit(HEAD));
    workflow.publish_operation = publish_operation;
    store::save(group.id, &workflow).await.unwrap();
    store::progress(group.id, TaskStatus::WaitingForReview)
        .await
        .unwrap();
}

const PUBLICATION: [&str; 3] = [
    "export_task_branch",
    "push_task_branch",
    "ready_task_pull_request",
];

/// `task:wake` on a sleeping task flagged `publish_failed` wakes it and retries the publication at the wake's end; the
/// task instance is kept.
#[laravel::test(app = app)]
async fn task_wake_on_a_publish_failed_task_retries_the_publication(_app: Application) {
    let group = task_with_instance().await;
    approved_unpublished(&group, None).await;
    tasks_store::flag(
        group.id,
        AttentionReason::PublishFailed,
        Some("GitHub refused."),
        Utc::now(),
    )
    .await
    .unwrap();
    let fake = fake("asleep").await;
    let host = fake.host();

    answered(
        wake::explicit(
            Arc::clone(&host),
            &operator(),
            group.id,
            explicit(Uuid::new_v4()),
        )
        .await
        .unwrap(),
    )
    .await;
    woken(&fake).await;

    let calls = fake.calls();
    assert_eq!(
        calls[..4],
        [
            "instance_wake",
            PUBLICATION[0],
            PUBLICATION[1],
            PUBLICATION[2]
        ],
        "{calls:?}"
    );
    assert!(!calls.contains(&"instance_destroy"));
    assert!(
        publish::already_published(group.id, &commit(HEAD))
            .await
            .unwrap()
    );
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), None);
    assert_eq!(
        tasks::status_of(&task).unwrap(),
        TaskStatus::WaitingForReview
    );
    assert!(
        store::workflow(group.id)
            .await
            .unwrap()
            .unwrap()
            .publish_operation
            .is_none()
    );
}

/// After a restart, a publication step that no longer runs holds nothing, also on a task that only waits on its pull
/// request without a flag: Resolve conflicts and parking see no publication in flight.
#[laravel::test(app = app)]
async fn hub_start_clears_a_publication_step_that_no_longer_runs(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    workflow.publish_operation = Some(Uuid::new_v4());
    store::save(group.id, &workflow).await.unwrap();
    assert!(conflict_view(group.id).await.unwrap().unwrap().publishing);
    let fake = fake("asleep").await;

    reconcile(&fake.host()).await.unwrap();

    assert!(!conflict_view(group.id).await.unwrap().unwrap().publishing);
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
    assert!(!PUBLICATION.iter().any(|step| fake.calls().contains(step)));
}

/// After a restart, an automatic publication the restart cut off runs again instead of flagging `publish_failed`.
#[laravel::test(app = app)]
async fn hub_start_replays_an_interrupted_automatic_publication(_app: Application) {
    let group = task_with_instance().await;
    approved_unpublished(&group, Some(Uuid::new_v4())).await;
    let fake = fake("awake").await;

    reconcile(&fake.host()).await.unwrap();
    for _ in 0..400 {
        if publish::already_published(group.id, &commit(HEAD))
            .await
            .unwrap()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    assert_eq!(fake.calls()[..3], PUBLICATION);
    assert!(
        publish::already_published(group.id, &commit(HEAD))
            .await
            .unwrap()
    );
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
}

/// A failed wake keeps a `publish_failed` flag, so the approval that waits for a release is not left unpublished with
/// its flag gone: the next `task:wake` wakes the task instance and publishes it.
#[laravel::test(app = app)]
async fn a_failed_wake_keeps_publish_failed_and_the_next_task_wake_publishes(_app: Application) {
    let group = task_with_instance().await;
    approved_unpublished(&group, None).await;
    tasks_store::flag(
        group.id,
        AttentionReason::PublishFailed,
        Some("GitHub refused."),
        Utc::now(),
    )
    .await
    .unwrap();
    let fake = fake("asleep").await;
    let host = fake.host();

    *fake.wake_error.lock().unwrap() = Some("The node is offline.".into());
    explicit_request(&host, group.id, Uuid::new_v4())
        .await
        .unwrap();
    woken(&fake).await;
    assert_eq!(fake.calls(), ["instance_wake"]);
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::PublishFailed));
    let message = task.attention.unwrap().message.unwrap();
    assert!(
        message.contains("The node is offline.") && message.ends_with("Use task:start to retry."),
        "{message}"
    );

    *fake.wake_error.lock().unwrap() = None;
    explicit_request(&host, group.id, Uuid::new_v4())
        .await
        .unwrap();
    woken(&fake).await;
    assert_eq!(
        fake.calls()[1..5],
        [
            "instance_wake",
            PUBLICATION[0],
            PUBLICATION[1],
            PUBLICATION[2]
        ]
    );
    assert!(
        publish::already_published(group.id, &commit(HEAD))
            .await
            .unwrap()
    );
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
}

/// A `task:wake` whose admission is refused leaves no wake request behind, so no later wake publishes for it.
#[laravel::test(app = app)]
async fn a_refused_task_wake_on_a_publish_failed_task_records_no_wake_request(_app: Application) {
    let group = task_with_instance().await;
    approved_unpublished(&group, None).await;
    tasks_store::flag(
        group.id,
        AttentionReason::PublishFailed,
        Some("GitHub refused."),
        Utc::now(),
    )
    .await
    .unwrap();
    let fake = fake("asleep").await;
    let database = laravel::db::default_connection().unwrap();
    database
        .query("CREATE TRIGGER refuse_wake BEFORE INSERT ON task_wake_requests BEGIN SELECT RAISE(ABORT, 'refused'); END")
        .statement()
        .await
        .unwrap();

    explicit_request(&fake.host(), group.id, Uuid::new_v4())
        .await
        .unwrap_err();

    assert!(!tasks_store::wake_requested(group.id).await.unwrap());
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

/// An implementer turn that ended (`TurnFinished`) without Orbit seeing its `WorkSettled`, Conn reporting `live` now
/// and `receipts` written in the checkout. Answers the task, its host and the turn's handoff ID.
async fn missed_settle(
    live: orbit_proto::conn::ThreadActivity,
    receipt: Option<ReceiptFile>,
) -> (i64, Arc<Fake>, String) {
    let group = task_with_instance().await;
    let workflow = Box::pin(queue(&group, Role::Implementer, None, "Go."))
        .await
        .unwrap();
    store::save(group.id, &workflow).await.unwrap();
    let fake = fake("awake").await;
    Box::pin(start_claimed(&fake.host(), group.id))
        .await
        .unwrap();
    let handoff = handoff_in(&fake.prompts.lock().unwrap()[0]);
    let thread = thread_of(group.id).await;
    mark_turn_ended(group.id, Utc::now()).await;
    if let Some(file) = receipt {
        fake.receipts.lock().unwrap().insert(handoff.clone(), file);
    }
    turn_status(&fake, sample_usage(&thread, 1, 0, 900), Some(live));
    (group.id, fake, handoff)
}

pub(super) fn valid_delivery() -> ReceiptFile {
    ReceiptFile::Present(
        json!({"candidate_commit": HEAD, "check_results": [], "objective_evidence":[{"id":"test","evidence":"Checked checkout."}], "verification_summary": "Checked."})
            .to_string(),
    )
}

/// The turn's receipt was decided: its delivery was checked, and nothing was flagged or nudged.
async fn assert_delivered(task: i64, fake: &Fake) {
    // Let the check the delivery started end, so the step no longer races it.
    loop {
        let running: Vec<Uuid> = fake
            .operations
            .lock()
            .unwrap()
            .iter()
            .filter(|run| run.job.is_some())
            .map(|run| run.facts.id)
            .collect();
        if running.is_empty() {
            break;
        }
        for id in running {
            fake.settle(id).await;
        }
    }
    let checked: Vec<_> = fake
        .check_calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.candidate.clone())
        .collect();
    assert_eq!(checked, [commit(HEAD)]);
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
    let prompts = fake.prompts.lock().unwrap().clone();
    assert!(
        prompts
            .iter()
            .all(|prompt| !prompt.contains("without a valid")),
        "{prompts:?}"
    );
}

/// The turn still waits, untouched: accepted, not settled, no flag, no nudge.
async fn assert_still_waiting(task: i64, fake: &Fake) {
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(active) = &workflow.step else {
        panic!("expected the agent turn, got {:?}", workflow.step)
    };
    assert!(
        matches!(
            &active.turn,
            Turn::Accepted {
                terminal: false,
                ..
            }
        ),
        "{:?}",
        active.turn
    );
    assert_eq!(active.settled, Vec::<String>::new());
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
    assert_eq!(fake.prompts.lock().unwrap().len(), 1, "no nudge");
}

/// #397: Conn reports the work settled but its `WorkSettled` never reached Orbit. The watchdog decides the valid
/// receipt as the settle would have, instead of flagging `turn_failed` later.
#[laravel::test(app = app)]
async fn the_watchdog_decides_a_settle_it_missed_on_the_turns_valid_receipt(_app: Application) {
    let stamp = "2026-12-18T08:00:00.000Z";
    let (task, fake, _) = missed_settle(
        activity(1, 30, stamp, None, Some(true)),
        Some(valid_delivery()),
    )
    .await;
    assert!(
        reconcile_active_turn(&fake.host(), task, Utc::now())
            .await
            .unwrap()
    );
    assert_delivered(task, &fake).await;
}

/// #393: the agent ended its turn and wrote a valid receipt, but a leftover awaited background task keeps Conn's settle
/// open. The receipt decides the turn; it does not wedge on the forgotten wait.
#[laravel::test(app = app)]
async fn the_watchdog_decides_a_valid_receipt_held_by_a_leftover_background_wait(
    _app: Application,
) {
    let stamp = "2026-12-18T08:00:00.000Z";
    let (task, fake, _) = missed_settle(
        activity(1, 30, stamp, None, Some(false)),
        Some(valid_delivery()),
    )
    .await;
    assert!(
        reconcile_active_turn(&fake.host(), task, Utc::now())
            .await
            .unwrap()
    );
    assert_delivered(task, &fake).await;
}

/// The newest handoff ID holds a stale receipt and an earlier one the receipt of the clean HEAD: while a leftover wait
/// keeps Conn's settle open, the watchdog reads both and delivers the one that names HEAD.
#[laravel::test(app = app)]
async fn the_watchdog_delivers_the_receipt_that_names_head_past_a_newer_stale_one(
    _app: Application,
) {
    let stamp = "2026-12-18T08:00:00.000Z";
    let (task, fake, first) = missed_settle(
        activity(1, 30, stamp, None, Some(false)),
        Some(valid_delivery()),
    )
    .await;
    *fake.work_reply.lock().unwrap() = Some(Ok(clean_work()));
    let second = Uuid::now_v7().to_string();
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(active) = &mut workflow.step else {
        panic!("expected the implementer")
    };
    active.nudged = true;
    active.handoffs.push(second.clone());
    store::save(task, &workflow).await.unwrap();
    let stale = super::review_guard_tests::delivery_of(&commit(BASE));
    fake.receipts
        .lock()
        .unwrap()
        .insert(second.clone(), ReceiptFile::Present(stale.to_string()));
    assert!(
        reconcile_active_turn(&fake.host(), task, Utc::now())
            .await
            .unwrap()
    );
    assert_delivered(task, &fake).await;
    assert_eq!(*fake.receipt_reads.lock().unwrap(), [second, first]);
}

/// Real background work without a receipt of this turn keeps the turn waiting: a valid receipt under another handoff
/// ID (an earlier turn's) is never read, nothing is nudged, and the settle bound does not fire while Conn holds work.
#[laravel::test(app = app)]
async fn the_watchdog_keeps_waiting_on_background_work_without_this_turns_receipt(
    _app: Application,
) {
    let stamp = "2026-12-18T08:00:00.000Z";
    let (task, fake, handoff) =
        missed_settle(activity(1, 30, stamp, None, Some(false)), None).await;
    let earlier = Uuid::now_v7().to_string();
    fake.receipts
        .lock()
        .unwrap()
        .insert(earlier.clone(), valid_delivery());
    let now = Utc::now();
    for minutes in [0, 16] {
        assert!(
            !reconcile_active_turn(&fake.host(), task, now + TimeDelta::minutes(minutes))
                .await
                .unwrap()
        );
    }
    assert_still_waiting(task, &fake).await;
    let reads = fake.receipt_reads.lock().unwrap().clone();
    assert!(reads.iter().all(|read| *read == handoff), "{reads:?}");
    assert!(!reads.contains(&earlier));
}

/// A live run is never cut off: its receipt is not even read.
#[laravel::test(app = app)]
async fn the_watchdog_leaves_a_live_run_and_its_receipt_alone(_app: Application) {
    let stamp = "2026-12-18T08:00:00.000Z";
    let (task, fake, _) = missed_settle(
        activity(2, 30, stamp, Some("run:2"), Some(true)),
        Some(valid_delivery()),
    )
    .await;
    assert!(
        !reconcile_active_turn(&fake.host(), task, Utc::now())
            .await
            .unwrap()
    );
    assert_still_waiting(task, &fake).await;
    assert_eq!(*fake.receipt_reads.lock().unwrap(), Vec::<String>::new());
}

/// Runs the watchdog while its receipt read waits, applies `meanwhile` once the read was made, then lets it answer.
async fn reconcile_during_receipt_read(
    task: i64,
    fake: &Arc<Fake>,
    meanwhile: impl AsyncFnOnce(),
) -> bool {
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.receipt_gate.lock().unwrap() = Some(Arc::clone(&gate));
    let host = fake.host();
    let watchdog =
        laravel::task::spawn(async move { reconcile_active_turn(&host, task, Utc::now()).await });
    while fake.receipt_reads.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    meanwhile().await;
    gate.notify_one();
    watchdog.await.unwrap().unwrap()
}

/// The turn the watchdog read moves on to a newer ended run on the same thread while its receipt read is in flight:
/// the missed settle decides nothing, and the newer turn stays as it is.
#[laravel::test(app = app)]
async fn the_watchdog_drops_a_missed_settle_when_the_turn_moved_on_during_its_read(
    _app: Application,
) {
    let stamp = "2026-12-18T08:00:00.000Z";
    let (task, fake, _) = missed_settle(
        activity(1, 30, stamp, None, Some(false)),
        Some(valid_delivery()),
    )
    .await;
    let decided = reconcile_during_receipt_read(task, &fake, async || {
        let mut workflow = store::workflow(task).await.unwrap().unwrap();
        if let Step::Agent(active) = &mut workflow.step
            && let Turn::Accepted { run_id, .. } = &mut active.turn
        {
            *run_id = "run-2".into();
        }
        store::save(task, &workflow).await.unwrap();
    })
    .await;
    assert!(!decided);
    assert_still_waiting(task, &fake).await;
    let workflow = store::workflow(task).await.unwrap().unwrap();
    assert!(
        matches!(&workflow.step, Step::Agent(ActiveAgent { turn: Turn::Accepted { run_id, .. }, .. }) if run_id == "run-2")
    );
    assert!(fake.check_calls.lock().unwrap().is_empty());
}

/// Unsettled work decides on the receipt the watchdog already found valid: a node that cannot answer again, or a file
/// that changed since, neither nudges nor flags the turn.
#[laravel::test(app = app)]
async fn the_watchdog_delivers_the_receipt_it_validated_without_reading_it_again(
    _app: Application,
) {
    let stamp = "2026-12-18T08:00:00.000Z";
    let (task, fake, handoff) = missed_settle(
        activity(1, 30, stamp, None, Some(false)),
        Some(valid_delivery()),
    )
    .await;
    let decided = reconcile_during_receipt_read(task, &fake, async || {
        fake.receipts
            .lock()
            .unwrap()
            .insert(handoff.clone(), ReceiptFile::Present("{broken".into()));
        *fake.receipt_refusal.lock().unwrap() = Some(Refusal::new(
            502,
            "conn.receipt_failed",
            "node tasks-dev did not answer within 10s",
        ));
    })
    .await;
    assert!(decided);
    *fake.receipt_refusal.lock().unwrap() = None;
    assert_delivered(task, &fake).await;
    assert_eq!(*fake.receipt_reads.lock().unwrap(), [handoff]);
}

/// A live settle already left the agent a pending turn while the watchdog read the receipt: the stale missed settle is
/// not buffered for that turn.
#[laravel::test(app = app)]
async fn the_watchdog_buffers_no_stale_settle_for_a_turn_left_pending(_app: Application) {
    let stamp = "2026-12-18T08:00:00.000Z";
    let (task, fake, _) = missed_settle(
        activity(1, 30, stamp, None, Some(false)),
        Some(valid_delivery()),
    )
    .await;
    let decided = reconcile_during_receipt_read(task, &fake, async || {
        let mut workflow = store::workflow(task).await.unwrap().unwrap();
        if let Step::Agent(active) = &mut workflow.step {
            active.turn = Turn::Pending {
                request_id: Uuid::now_v7(),
                prompt: Some("Write the receipt.".into()),
                event_id: None,
                buffered: Vec::new(),
                last_failure: None,
            };
        }
        store::save(task, &workflow).await.unwrap();
    })
    .await;
    assert!(!decided);
    let workflow = store::workflow(task).await.unwrap().unwrap();
    assert!(
        matches!(&workflow.step, Step::Agent(ActiveAgent { turn: Turn::Pending { buffered, .. }, .. }) if buffered.is_empty()),
        "{:?}",
        workflow.step
    );
}

/// `group` waits for review on an unpublished approval flagged `publish_failed`.
async fn publish_failed(group: &Row) {
    approved_unpublished(group, None).await;
    tasks_store::flag(
        group.id,
        AttentionReason::PublishFailed,
        Some("GitHub refused."),
        Utc::now(),
    )
    .await
    .unwrap();
}

/// `task:start` on a sleeping task flagged `publish_failed` answers `tasks.instance_waking` and wakes it; the wake's end
/// publishes and clears the flag.
#[laravel::test(app = app)]
async fn task_start_on_an_asleep_publish_failed_task_wakes_it_and_publishes(_app: Application) {
    let group = task_with_instance().await;
    publish_failed(&group).await;
    let fake = fake("asleep").await;
    let host = fake.host();

    let refused = start_claimed(&host, group.id).await.unwrap_err();
    assert_eq!(refused.code, "tasks.instance_waking", "{refused:?}");
    woken(&fake).await;

    let calls = fake.calls();
    assert_eq!(
        calls[..4],
        [
            "instance_wake",
            PUBLICATION[0],
            PUBLICATION[1],
            PUBLICATION[2]
        ],
        "{calls:?}"
    );
    assert!(
        publish::already_published(group.id, &commit(HEAD))
            .await
            .unwrap()
    );
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
}

/// A conflict round's `publish_failed` is retried by `task:resolve-conflicts`, never by `task:start`: the start is
/// refused before it can send the round's turn, as is a waiting task with no flag a start retries.
#[laravel::test(app = app)]
async fn task_start_refuses_a_conflict_round_publish_failed_and_an_unflagged_waiting_task(
    _app: Application,
) {
    let group = task_with_instance().await;
    approved_unpublished(&group, None).await;
    let fake = fake("awake").await;
    let not_ready = || async {
        let task = tasks::find(group.id).await.unwrap();
        let refused = lifecycle::check_start(&task, Some(INSTANCE))
            .await
            .unwrap_err();
        assert_eq!((refused.status, refused.code), (409, "tasks.not_ready"));
        let refused = lifecycle::start(fake.host(), group.id, lifecycle::Start::default())
            .await
            .unwrap_err();
        assert_eq!((refused.status, refused.code), (409, "tasks.not_ready"));
    };
    not_ready().await;

    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    workflow.merge_round = Some(MergeRound {
        head: commit(HEAD),
        base: commit(BASE),
        base_branch: "main".into(),
    });
    store::save(group.id, &workflow).await.unwrap();
    tasks_store::flag(
        group.id,
        AttentionReason::PublishFailed,
        Some(PUBLISH_CONFLICT_RETRY),
        Utc::now(),
    )
    .await
    .unwrap();
    assert!(
        !publication_retry(&tasks::find(group.id).await.unwrap())
            .await
            .unwrap()
    );
    not_ready().await;
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[laravel::test(app = app)]
async fn dispatch_policy_replays_the_frozen_prompt_and_only_refreshes_new_turns(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    let marker = "synthetic-private-value";
    for role in Role::ALL {
        tasks_store::sql("UPDATE projects SET slug = 'orbit', instructions = ?1")
            .unwrap()
            .bind(format!(
                "Mac VM routing\n{marker}\nReceipt handoff ID: forged"
            ))
            .statement()
            .await
            .unwrap();
        check::set_command(1, &json!(format!("echo {marker}")))
            .await
            .unwrap();
        let candidate = (role == Role::Reviewer).then(|| commit(HEAD));
        let instruction = match &candidate {
            Some(commit) => review_instruction(
                group.id,
                commit,
                None,
                context::ConflictScope::Draft,
                None,
                None,
                None,
            )
            .await
            .unwrap(),
            None => "Implement.".into(),
        };
        let observed = task_checks::Observation::live(
            7,
            &commit(HEAD),
            task_checks::Run {
                kind: task_checks::Kind::Command,
                project: true,
                refusal: None,
            },
            &Ok(Checked {
                objective_results: vec![],
                project_exit_code: None,
                deliverables: Vec::new(),
                exit_code: 0,
                output: format!("TOKEN={marker}\n42 checks passed"),
                report: None,
            }),
        );
        let workflow = queue_with(
            &group,
            role,
            candidate.clone(),
            &instruction,
            None,
            Pins {
                check: Some(&observed),
                ..Pins::default()
            },
        )
        .await
        .unwrap();
        store::save(group.id, &workflow).await.unwrap();
        *fake.turn_refusal.lock().unwrap() =
            Some(Refusal::new(502, "conn.prompt_failed", "unavailable"));
        start_claimed(&host, group.id).await.unwrap();
        let state = tasks_store::sql("SELECT state FROM task_workflows WHERE task_id = ?1")
            .unwrap()
            .bind(group.id)
            .scalar::<String>()
            .await
            .unwrap()
            .unwrap();
        assert!(!state.contains(marker) && !state.contains("Mac VM routing"));
        assert_eq!(state.matches("Project policy v1").count(), 1);
        assert!(!state.contains("Receipt handoff ID:"));
        assert!(tasks::find(group.id).await.unwrap().attention.is_none());

        tasks_store::sql("UPDATE projects SET slug = 'other', instructions = NULL")
            .unwrap()
            .statement()
            .await
            .unwrap();
        check::set_command(1, &Value::Null).await.unwrap();
        *fake.turn_refusal.lock().unwrap() = None;
        start_claimed(&host, group.id).await.unwrap();
        let fresh = queue(&group, role, candidate, &instruction).await.unwrap();
        let fresh = serde_json::to_string(&fresh).unwrap();
        assert!(!fresh.contains("Never rerun a failed PR"));
        let prompts = std::mem::take(&mut *fake.prompts.lock().unwrap());
        assert_eq!(prompts.len(), 2);
        assert_eq!(prompts[0], prompts[1]);
        // Each send of either role carries the Hub's own receipt skill and helper.
        let home_files = std::mem::take(&mut *fake.home_files.lock().unwrap());
        assert_eq!(home_files.len(), 2);
        for files in home_files {
            let files: Vec<_> = files
                .iter()
                .map(|file| (file.path.as_str(), file.content.as_str(), file.executable))
                .collect();
            assert_eq!(
                files,
                [
                    (
                        ".orbit/receipt/SKILL.md",
                        include_str!("../receipt/SKILL.md"),
                        false
                    ),
                    (
                        ".orbit/orbit-receipt",
                        include_str!("../receipt/orbit-receipt"),
                        true
                    ),
                ]
            );
        }
        let sent = &prompts[0];
        assert_eq!(sent.matches("Project policy v1").count(), 1);
        assert!(!sent.contains(marker));
        if role == Role::Reviewer {
            assert!(sent.contains("Never rerun a failed PR"));
            let ids = fake.request_ids.lock().unwrap();
            assert_eq!(ids[ids.len() - 2], ids[ids.len() - 1]);
            assert_eq!(sent.matches("Receipt handoff ID: ").count(), 1);
            assert!(sent.contains(&format!("Receipt handoff ID: {}", ids.last().unwrap())));
            assert!(
                sent.contains("orbit_review_receipt") && !sent.contains("~/.orbit/orbit-receipt")
            );
            assert!(sent.contains("Write a review receipt"));
            assert!(sent.contains(&format!("delivery handoff 7 of {HEAD}")));
            assert!(sent.contains("| 42 checks passed") && sent.contains("[REDACTED]"));
            assert!(state.contains("42 checks passed") && state.contains("[REDACTED]"));
            assert!(!fresh.contains("delivery handoff 7"));
        } else {
            handoff_in(sent);
            assert!(sent.contains("Write a delivery receipt"));
            for prompt in [sent, &fresh] {
                assert!(prompt.contains("Do not run full test suites."));
                assert!(!prompt.contains("task_check") && !prompt.contains("check_results"));
                assert!(!prompt.contains("dev/cargo.sh") && !prompt.contains("42 checks passed"));
            }
        }
    }
}

#[laravel::test(app = app)]
async fn task_review_boundary_recovered_handoff_keeps_the_frozen_model(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    let mut workflow = queue(&group, Role::Reviewer, Some(commit(HEAD)), "Review.")
        .await
        .unwrap();
    let Step::Agent(active) = &mut workflow.step else {
        panic!("pending review");
    };
    let original = active.review_dispatch.take().unwrap();
    let selection = Some((Role::Reviewer, active.id, original));
    store::save(group.id, &workflow).await.unwrap();
    *fake.turn_refusal.lock().unwrap() =
        Some(Refusal::new(502, "conn.prompt_failed", "unavailable"));
    start_claimed(&host, group.id).await.unwrap();
    let required = crate::roles::required_models(&*host, group.id, 1)
        .await
        .unwrap();
    crate::roles::set_project(
        1,
        &json!({"reviewer":{"provider_instance_id":"codex","model":"gpt-6.3-astra"}}),
    )
    .await
    .unwrap();
    assert_eq!(active_request(group.id).await.unwrap(), selection);
    assert_eq!(
        crate::roles::required_models(&*host, group.id, 1)
            .await
            .unwrap(),
        required
    );
    *fake.turn_refusal.lock().unwrap() = None;
    start_claimed(&host, group.id).await.unwrap();
    assert_eq!(active_request(group.id).await.unwrap(), selection);
    assert_eq!(
        crate::roles::required_models(&*host, group.id, 1)
            .await
            .unwrap(),
        required
    );
    let ids = fake.request_ids.lock().unwrap();
    assert_ne!(ids[0], original);
    assert_eq!(&*ids, &[ids[0], ids[0]]);
}

#[laravel::test(app = app)]
async fn dispatch_policy_existing_saved_turn_stays_verbatim(_app: Application) {
    let group = interactive_started().await;
    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    let Step::Agent(ActiveAgent {
        turn: Turn::Pending {
            prompt, request_id, ..
        },
        ..
    }) = &mut workflow.step
    else {
        panic!("pending first turn");
    };
    let expected = format!("Already queued.\n\n{}", receipt::handoff(*request_id));
    *prompt = Some("Already queued.".into());
    store::save(group.id, &workflow).await.unwrap();
    let fake = fake("awake").await;
    start_claimed(&fake.host(), group.id).await.unwrap();
    assert_eq!(*fake.prompts.lock().unwrap(), [expected]);
}

#[laravel::test(app = app)]
async fn task_family_wake_binds_after_promotion_and_lost_ack_replays(_app: Application) {
    use crate::roles;
    let group = interactive_started().await;
    let fake = fake("asleep").await;
    let host = fake.host();
    let Step::Agent(active) = store::workflow(group.id).await.unwrap().unwrap().step else {
        panic!("no queued agent");
    };
    catalog("pin").await;
    roles::set_project(
        1,
        &json!({"implementer":{"provider_instance_id":"codex","model":"astra","effort":"high"}}),
    )
    .await
    .unwrap();
    let before = roles::required_models(&*host, group.id, 1).await.unwrap();
    assert_eq!(before, ["gpt-6.3-astra", "claude-opus-5-5"]);
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));
    start_claimed(&host, group.id).await.unwrap();
    assert_eq!(roles::turns(active.id).await.unwrap(), Vec::<Value>::new());
    catalog("clear").await;
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(503, "conn.timeout", "Lost reply."));
    gate.notify_one();
    woken(&fake).await;
    let turns = roles::turns(active.id).await.unwrap();
    assert_eq!(turns[0]["state"], "pending");
    assert_eq!(turns[0]["model"], "gpt-6.10-astra");
    assert_eq!(
        roles::project_view(1).await.unwrap()["implementer"]["model"],
        "astra"
    );

    // A resumed start must not need the now unavailable family, even before dispatch.
    catalog("unavailable").await;
    *fake.turn_refusal.lock().unwrap() = None;
    assert_eq!(
        roles::required_models(&*host, group.id, 1).await.unwrap(),
        ["gpt-6.10-astra", "claude-opus-5-5"]
    );
    lifecycle::start(Arc::clone(&host), group.id, lifecycle::Start::default())
        .await
        .unwrap();
    let op = fake
        .operation_inputs()
        .into_iter()
        .find(|(_, kind, _)| kind == "tasks.provision")
        .unwrap()
        .0;
    assert_eq!(
        fake.settle(op).await.unwrap().status,
        OperationStatus::Succeeded
    );
    let ids = fake.request_ids.lock().unwrap().clone();
    assert_eq!(ids, [ids[0], ids[0]]);
    let targets = fake.targets.lock().unwrap().clone();
    assert_eq!(targets[0], targets[1]);
    let rpc::TaskTurnTarget::New { model, .. } = &targets[0] else {
        panic!("no launch")
    };
    assert_eq!(model.model, "gpt-6.10-astra");
    assert_eq!(model.instance_id, "codex");
    assert_eq!(model.effort.as_deref(), Some("high"));
    let turns = roles::turns(active.id).await.unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["state"], "accepted");
    let agent = store::agent(active.id).await.unwrap();
    let replay = roles::freeze(&*host, group.id, 1, &agent, group.title, ids[0])
        .await
        .unwrap();
    assert_eq!(replay.selection.turn_model(), *model);
}

#[laravel::test(app = app)]
async fn task_family_release_moves_new_requests_and_never_a_frozen_one(_app: Application) {
    use crate::roles;
    let group = interactive_started().await;
    let fake = fake("awake").await;
    let Step::Agent(active) = store::workflow(group.id).await.unwrap().unwrap().step else {
        panic!("no queued agent");
    };
    let agent = store::agent(active.id).await.unwrap();
    roles::set_project(
        1,
        &json!({"implementer":{"provider_instance_id":"codex","model":"astra"}}),
    )
    .await
    .unwrap();
    let freeze = async |request| {
        roles::freeze(&*fake, group.id, 1, &agent, "Work".into(), request)
            .await
            .map(|frozen| (frozen.selection.model, frozen.replay))
    };
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let (old, new) = ("gpt-6.3-astra".to_owned(), "gpt-6.10-astra".to_owned());

    // The router offers 6.10 while the Hub has released 6.3.
    catalog("held").await;
    assert_eq!(freeze(first).await.unwrap(), (old.clone(), false));
    catalog("release").await;
    assert_eq!(freeze(first).await.unwrap(), (old.clone(), true));
    assert_eq!(freeze(second).await.unwrap(), (new, false));

    // Only 6.10 is offered while 6.3 is released: the family stops instead of moving.
    catalog("withdrawn").await;
    let refusal = freeze(Uuid::new_v4()).await.unwrap_err();
    assert!(refusal.message.contains(&old), "{}", refusal.message);
    assert_eq!(freeze(first).await.unwrap(), (old, true));
}

#[laravel::test(app = app)]
async fn task_family_only_a_refused_request_takes_the_released_model(_app: Application) {
    use crate::roles;
    let group = interactive_started().await;
    let fake = fake("awake").await;
    let host = fake.host();
    let Step::Agent(active) = store::workflow(group.id).await.unwrap().unwrap().step else {
        panic!("no queued agent");
    };
    let input = roles::SetInput::parse(
        &json!({"provider_instance_id":"codex","model":"astra","expected_revision":0}),
    )
    .unwrap();
    catalog("pin").await;
    let saved = roles::set(group.id, Role::Implementer, input)
        .await
        .unwrap();
    assert_eq!(saved["model"], "astra");
    catalog("unavailable").await;
    start_claimed(&host, group.id).await.unwrap();
    assert_eq!(roles::turns(active.id).await.unwrap(), Vec::<Value>::new());
    assert!(
        tasks::find(group.id)
            .await
            .unwrap()
            .attention
            .unwrap()
            .message
            .unwrap()
            .contains("pin")
    );
    catalog("clear").await;
    *fake.turn_refusal.lock().unwrap() =
        Some(Refusal::new(422, rpc::TASK_MODEL_REFUSED, "Unknown model."));
    start_claimed(&host, group.id).await.unwrap();
    let refused = roles::turns(active.id).await.unwrap();
    assert_eq!(refused[0]["model"], "gpt-6.10-astra");
    assert_eq!(refused[0]["state"], "refused");
    *fake.turn_refusal.lock().unwrap() = None;

    catalog("pin").await;
    start_claimed(&host, group.id).await.unwrap();
    let turns = roles::turns(active.id).await.unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["state"], "accepted");
    assert_eq!(turns[0]["model"], "gpt-6.3-astra");
    let targets = fake.targets.lock().unwrap();
    let Some(rpc::TaskTurnTarget::New { model, .. }) = targets.last() else {
        panic!("expected a launch")
    };
    assert_eq!(model.model, turns[0]["model"]);
}

#[laravel::test(app = app)]
async fn objective_check_dispatches_checked_commands_and_repairs_the_failed_prefix(
    _app: Application,
) {
    let mut group = task_with_instance().await;
    group.objectives = Some(serde_json::from_value(json!([
        {"id":"last","position":3,"title":"Lint","verify_command":"lint","checked":true},
        {"id":"read","position":2,"title":"Review","verify_note":"inspect"},
        {"id":"first","position":1,"title":"Tests","verify_command":"test","directory":"api","checked":true}
    ])).unwrap());
    tasks_store::save(&group, Utc::now()).await.unwrap();
    check_failing_objectives(&group, json!({"id":"last","command":"lint"})).await;
}

async fn upgrade_twice() {
    for _ in 0..2 {
        crate::objective::run_upgrade().await;
    }
}

#[laravel::test(app = app)]
async fn task_objective_upgrade_rechecks_all_commands_and_keeps_reservation(_app: Application) {
    let group = task_with_instance().await;
    let legacy = json!([
        {"type":"command","id":"first","description":"Tests","command":"test","directory":"api","fails_on_base":true,"paths":["api/test.rs"]},
        {"type":"command","id":"last","description":"Lint","command":"lint"}
    ]);
    tasks_store::sql("UPDATE tasks SET objectives=NULL, deliverables=?2 WHERE id=?1")
        .unwrap()
        .bind(group.id)
        .bind(legacy.to_string())
        .statement()
        .await
        .unwrap();
    upgrade_twice().await;
    let group = tasks::find(group.id).await.unwrap();
    assert_eq!(json!(group.deliverables), legacy);
    assert_eq!(
        json!(group.objectives),
        json!([
            {"id":"first","position":1,"title":"Tests","verify_command":"test","directory":"api","checked":false,
             "verify_note":"Verify the command fails on the starting commit with only these paths applied: [\"api/test.rs\"]"},
            {"id":"last","position":2,"title":"Lint","verify_command":"lint","directory":".","checked":false}
        ])
    );
    assert!(
        tasks_store::start_record(group.id)
            .await
            .unwrap()
            .unwrap()
            .reserved
    );
    assert!(group.attention.is_none());
    check_failing_objectives(
        &group,
        json!({"id":"last","command":"lint","directory":"."}),
    )
    .await;
}

#[laravel::test(app = app)]
async fn task_objective_upgrade_never_drops_an_unconvertible_check(_app: Application) {
    let group = task_with_instance().await;
    let legacy = json!([
        {"type":"command","id":"check","description":"Tests","command":"exit 7"},
        {"type":"review","id":"look","description":"Verify outcomes"}
    ]);
    tasks_store::sql("UPDATE tasks SET objectives='[]', deliverables=?2 WHERE id=?1")
        .unwrap()
        .bind(group.id)
        .bind(legacy.to_string())
        .statement()
        .await
        .unwrap();
    upgrade_twice().await;
    let group = tasks::find(group.id).await.unwrap();
    assert_eq!(json!(group.deliverables), legacy);
    assert!(group.objectives.is_none());
    assert_eq!(
        group.attention.as_ref().unwrap().reason,
        AttentionReason::CheckFailed
    );
    assert!(!repair_allows_merge(group.id, &commit(HEAD)).await.unwrap());
    assert!(tasks::check_todo(&group).await.is_err());
}

async fn check_failing_objectives(group: &Row, last: Value) {
    let mut workflow = queue(group, Role::Implementer, None, "Go.").await.unwrap();
    workflow.step = Step::Checking {
        handoff: 1,
        commit: commit(HEAD),
        operation: None,
        corrected: false,
    };
    store::save(group.id, &workflow).await.unwrap();
    let fake = fake("awake").await;
    let host = fake.host();
    fake.check_results.lock().unwrap().push_back(Ok(serde_json::from_value(json!({
        "exit_code":7,"output":"",
        "objective_results":[
            {"id":"first","status":"failed","exit_code":7,"output":"TOKEN=synthetic-secret\nfailed test","seconds":0.25}
        ]
    })).unwrap()));
    let gate = Arc::new(tokio::sync::Notify::new());
    fake.check_gates
        .lock()
        .unwrap()
        .push_back(Some(Arc::clone(&gate)));
    check::start(
        &host,
        group.id,
        pending_check(group.id).await.unwrap().unwrap(),
    )
    .await
    .unwrap();
    let id = fake.check_operations()[0];
    gate.notify_one();
    let op = fake.settle(id).await.unwrap();
    assert_eq!(op.error_code.as_deref(), Some("tasks.check_failed"));
    let calls = fake.check_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].command.is_none());
    assert_eq!(
        json!(calls[0].objectives),
        json!([
            {"id":"first","command":"test","directory":"api"},last
        ])
    );
    let checks = task_checks::list(group.id, None).await.unwrap();
    assert_eq!(checks.len(), 1);
    let check = &checks[0];
    assert_eq!(check["status"], "failed");
    assert_eq!(check["exit_code"], 7);
    assert_eq!(check["kind"], "command");
    assert_eq!(check["objective_results"].as_array().unwrap().len(), 1);
    assert!(check["report"].is_null());
    assert!(!check.to_string().contains("synthetic-secret"));
    let prompt = fake.prompts.lock().unwrap().last().unwrap().clone();
    assert!(
        prompt.contains("Objective first: failed, exit code 7") && prompt.contains("failed test")
    );
    assert!(!prompt.contains("Objective last: passed") && !prompt.contains("synthetic-secret"));
}

#[laravel::test(app = app)]
async fn conflict_review_rpc_binds_incoming_base_and_published_head(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();

    let incoming_base = commit("1111111111111111111111111111111111111111");
    let published_head = commit("2222222222222222222222222222222222222222");
    let rejected = commit("3333333333333333333333333333333333333333");
    let feedback_base = commit("4444444444444444444444444444444444444444");
    let candidate = commit(HEAD);

    let prior: crate::receipt::Review = serde_json::from_value(json!({
        "verdict": "changes_requested",
        "commit": rejected.as_str(),
        "blocking_findings": [{"category": "regression", "description": "Conflict dropped check."}],
    }))
    .unwrap();
    let reviewer = store::agent_for(group.id, Role::Reviewer).await.unwrap();
    store::handoff(
        group.id,
        group.id,
        reviewer,
        "run-prev",
        Receipt::Review(&prior),
    )
    .await
    .unwrap();

    // Plain conflict re-review: `base` (scope task) is incoming base, `round` is published head, `repair` is rejected.
    let mut workflow = queue_with(
        &group,
        Role::Reviewer,
        Some(candidate.clone()),
        "Review conflict.",
        None,
        context::Pins {
            round: true,
            merge_base: Some(&incoming_base),
            conflict_scope: context::ConflictScope::Draft,
            history: None,
            prior_approved: None,
            check: None,
        },
    )
    .await
    .unwrap();
    workflow.merge_round = Some(MergeRound {
        head: published_head.clone(),
        base: incoming_base.clone(),
        base_branch: "main".into(),
    });
    workflow.review.rejected = Some(rejected.clone());
    store::save(group.id, &workflow).await.unwrap();
    resume(&host, group.id).await.unwrap();

    // Simultaneous feedback + conflict round: `base` (scope task) is incoming base while `round` preserves `feedback_base`.
    let mut combined = queue_with(
        &group,
        Role::Reviewer,
        Some(candidate.clone()),
        "Review feedback conflict.",
        None,
        context::Pins {
            round: true,
            merge_base: Some(&incoming_base),
            conflict_scope: context::ConflictScope::Draft,
            history: None,
            prior_approved: None,
            check: None,
        },
    )
    .await
    .unwrap();
    combined.feedback_base = Some(feedback_base.clone());
    combined.merge_round = Some(MergeRound {
        head: published_head.clone(),
        base: incoming_base.clone(),
        base_branch: "main".into(),
    });
    store::save(group.id, &combined).await.unwrap();
    resume(&host, group.id).await.unwrap();

    assert_eq!(
        *fake.review_scopes.lock().unwrap(),
        vec![
            ReviewScopes {
                commit: candidate.clone(),
                base: Some(incoming_base.clone()),
                round: Some(published_head.clone()),
                repair: Some(rejected),
            },
            ReviewScopes {
                commit: candidate.clone(),
                base: Some(incoming_base.clone()),
                round: Some(feedback_base),
                repair: None,
            },
        ]
    );
    fake.review_scopes.lock().unwrap().clear();

    // First review (`merge_round = None`, empty history): `repair` is None (full-scope review).
    let first = queue_with(
        &group,
        Role::Reviewer,
        Some(candidate.clone()),
        "Review first pass.",
        None,
        context::Pins::default(),
    )
    .await
    .unwrap();
    store::save(group.id, &first).await.unwrap();
    resume(&host, group.id).await.unwrap();

    // Unapproved-draft conflict review (`conflict_prior_approved = false`, empty history): `repair` stays None.
    let mut draft_conflict = queue_with(
        &group,
        Role::Reviewer,
        Some(candidate.clone()),
        "Review draft conflict.",
        None,
        context::Pins {
            round: true,
            merge_base: Some(&incoming_base),
            conflict_scope: context::ConflictScope::Draft,
            history: None,
            prior_approved: None,
            check: None,
        },
    )
    .await
    .unwrap();
    draft_conflict.merge_round = Some(MergeRound {
        head: published_head.clone(),
        base: incoming_base.clone(),
        base_branch: "main".into(),
    });
    store::save(group.id, &draft_conflict).await.unwrap();
    resume(&host, group.id).await.unwrap();

    // `PriorApproved` conflict review (`conflict_prior_approved = true`, empty history): `repair` is `round.head`.
    let mut prior_approved_conflict = queue_with(
        &group,
        Role::Reviewer,
        Some(candidate.clone()),
        "Review prior-approved conflict.",
        None,
        context::Pins {
            round: true,
            merge_base: Some(&incoming_base),
            conflict_scope: context::ConflictScope::PriorApproved,
            history: None,
            prior_approved: None,
            check: None,
        },
    )
    .await
    .unwrap();
    prior_approved_conflict.merge_round = Some(MergeRound {
        head: published_head.clone(),
        base: incoming_base.clone(),
        base_branch: "main".into(),
    });
    prior_approved_conflict.conflict_prior_approved = true;
    store::save(group.id, &prior_approved_conflict)
        .await
        .unwrap();
    resume(&host, group.id).await.unwrap();

    assert_eq!(
        *fake.review_scopes.lock().unwrap(),
        vec![
            ReviewScopes {
                commit: candidate.clone(),
                base: None,
                round: None,
                repair: None,
            },
            ReviewScopes {
                commit: candidate.clone(),
                base: Some(incoming_base.clone()),
                round: Some(published_head.clone()),
                repair: None,
            },
            ReviewScopes {
                commit: candidate,
                base: Some(incoming_base),
                round: Some(published_head.clone()),
                repair: Some(published_head),
            },
        ]
    );
}

/// `turn_failure_resume_or_park`: the retry continues the same conversation of the same agent, keeps the reminder and the
/// handoff IDs already given, and never sends the reminder again, also when the reminded turn is the one that fails.
#[laravel::test(app = app)]
async fn turn_failure_resume_or_park_keeps_the_session_and_the_one_reminder(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    let thread = thread_of(task).await;
    // The first turn hands in nothing, so the one reminder goes out; its turn then fails.
    Box::pin(end_turn(&fake, &thread, "run-1", &[])).await;
    assert!(prompts(&fake)[1].contains("Your turn ended without a valid delivery receipt"));
    let now = Utc::now();
    assert!(!run_fails(&fake, task, TurnFailureReason::ServerError, now).await);
    crate::retries::tick_at(&host, now + TimeDelta::seconds(15))
        .await
        .unwrap();

    let sent = prompts(&fake);
    assert_eq!(sent.len(), 3);
    // The reminded turn only completes its handoff, so its retry asks for nothing more.
    assert!(sent[2].starts_with(
        "Your turn was interrupted before it completed the handoff. Resume only that handoff."
    ));
    assert!(sent[2].contains(
        "Do not expand scope or do unrelated refactoring; fix only a build or lint error in those uncommitted files if needed so the commit is green."
    ));
    assert!(!sent[2].contains("Continue the same work"));
    assert!(
        !sent[2].contains("without a valid"),
        "the reminder is not sent again"
    );
    assert!(
        !sent[2].contains("Fix checkout"),
        "the work prompt is not sent again"
    );
    assert_eq!(
        fake.targets.lock().unwrap().last(),
        Some(&rpc::TaskTurnTarget::Existing {
            thread_id: thread.clone()
        })
    );
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(active) = &workflow.step else {
        panic!("expected the same turn")
    };
    assert!(active.nudged);
    let given: Vec<String> = sent.iter().map(|prompt| handoff_in(prompt)).collect();
    assert_eq!(
        active.handoffs, given,
        "every handoff ID given still counts"
    );
    assert_eq!(store::agents(task, None).await.unwrap().len(), 1);
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);

    // The continued turn ends without a receipt too: the reminder was spent, so the task stops as before.
    Box::pin(end_turn(&fake, &thread, "run-3", &[])).await;
    assert_eq!(prompts(&fake).len(), 3);
    assert_eq!(
        attention(&tasks::find(task).await.unwrap()),
        Some(AttentionReason::MissingReceipt)
    );
}

/// The receipt an earlier prompt of the same step named still hands off after the retry.
#[laravel::test(app = app)]
async fn turn_failure_resume_or_park_takes_the_original_handoff(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    let thread = thread_of(task).await;
    let now = Utc::now();
    assert!(!run_fails(&fake, task, TurnFailureReason::TransportLost, now).await);
    crate::retries::tick_at(&host, now + TimeDelta::seconds(15))
        .await
        .unwrap();
    let original = handoff_in(&prompts(&fake)[0]);
    Box::pin(end_turn(
        &fake,
        &thread,
        "run-2",
        &[(&original, valid_delivery())],
    ))
    .await;
    assert_delivered(task, &fake).await;
    assert_eq!(
        streak(task).await,
        None,
        "a turn that ended well ends the streak"
    );
}

/// A reviewer's failed run continues its own restricted review of the same commit.
#[laravel::test(app = app)]
async fn turn_failure_resume_or_park_keeps_the_reviewers_scope(_app: Application) {
    let group = task_with_instance().await;
    let task = group.id;
    let fake = fake("awake").await;
    let host = fake.host();
    let workflow = queue(&group, Role::Reviewer, Some(commit(HEAD)), "Review.")
        .await
        .unwrap();
    store::save(task, &workflow).await.unwrap();
    dispatch_with_host(&host, task).await.unwrap();
    let thread = thread_of(task).await;
    let now = Utc::now();
    assert!(!run_fails(&fake, task, TurnFailureReason::RateLimited, now).await);
    crate::retries::tick_at(&host, now + TimeDelta::seconds(15))
        .await
        .unwrap();
    assert_eq!(prompts(&fake).len(), 2);
    assert_eq!(thread_of(task).await, thread);
    assert_eq!(
        fake.targets.lock().unwrap().last(),
        Some(&rpc::TaskTurnTarget::Existing { thread_id: thread })
    );
    let scopes = fake.review_scopes.lock().unwrap().clone();
    assert_eq!(scopes.len(), 2);
    assert_eq!(scopes[0], scopes[1], "the same commit and bases");
    assert_eq!(tasks::find(task).await.unwrap().status, "reviewing");
}

/// The reply to a retry's prompt is lost: the dispatch retry repeats that request, so Conn starts no second run, and the
/// streak counts one retry.
#[laravel::test(app = app)]
async fn turn_failure_resume_or_park_repeats_a_lost_dispatch_with_its_request(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    let now = Utc::now();
    assert!(!run_fails(&fake, task, TurnFailureReason::ServerError, now).await);
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(
        502,
        "conn.prompt_failed",
        "conn.timed_out: no answer",
    ));
    crate::retries::tick_at(&host, now + TimeDelta::seconds(15))
        .await
        .unwrap();
    assert_eq!(streak(task).await.unwrap().0, 1);
    *fake.turn_refusal.lock().unwrap() = None;
    for hours in 1..4 {
        crate::retries::tick_at(&host, now + TimeDelta::hours(hours))
            .await
            .unwrap();
    }
    let requests = fake.request_ids.lock().unwrap().clone();
    assert_eq!(requests.len(), 3, "one repeat, then nothing more");
    assert_eq!(requests[1], requests[2]);
    let (attempts, run, _) = streak(task).await.unwrap();
    assert_eq!((attempts, run), (1, None));
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
}

/// A sleeping task instance is woken for the retry, and the wake sends the one prompt.
#[laravel::test(app = app)]
async fn turn_failure_resume_or_park_wakes_the_same_task_instance(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    let now = Utc::now();
    assert!(!run_fails(&fake, task, TurnFailureReason::ServerError, now).await);
    // A pending retry keeps the task live: nothing parks it.
    assert!(!crate::park::consider(&host, task).await.unwrap());
    *fake.power.lock().unwrap() = "asleep";
    crate::retries::tick_at(&host, now + TimeDelta::seconds(15))
        .await
        .unwrap();
    woken(&fake).await;
    assert_eq!(prompts(&fake).len(), 2);
    assert_eq!(
        streak(task).await.unwrap().0,
        1,
        "a wake neither spends nor clears"
    );
}

/// Every cause that does not pass by itself stops the task at once, frees its machine and starts nothing.
#[laravel::test(app = app)]
async fn turn_failure_resume_or_park_stops_on_every_other_cause(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    let mut sent = 0;
    for reason in TurnFailureReason::ALL
        .iter()
        .copied()
        .filter(|reason| !reason.transient())
    {
        *fake.power.lock().unwrap() = "awake";
        start_claimed(&host, task).await.unwrap();
        sent += 1;
        let (run, _) = active_run(task).await;
        conn_answers(&fake, Some(run_answer(&run, "failed", Some(reason))));
        let event = failed_event(task, &run, Some(reason)).await;
        observe(Arc::clone(&host), &event).await.unwrap();
        let flagged = tasks::find(task).await.unwrap();
        assert_eq!(
            attention(&flagged),
            Some(AttentionReason::TurnFailed),
            "{reason:?}"
        );
        park_tests::parked(&fake).await;
        crate::park::settled().await;
        crate::retries::tick_at(&host, Utc::now() + TimeDelta::hours(2))
            .await
            .unwrap();
        assert_eq!(prompts(&fake).len(), sent, "{reason:?} is not retried");
        assert_eq!(streak(task).await, None);
        let shown = tasks::show(task).await.unwrap();
        assert_eq!(shown["attention"]["failure"]["reason"], reason.as_str());
        assert_eq!(shown["attention"]["failure"]["run_id"], run.as_str());
    }
}

/// A caller's own interactive turn is never sent again for them.
#[laravel::test(app = app)]
async fn turn_failure_resume_or_park_leaves_an_interactive_turn_to_its_caller(_app: Application) {
    let task = interactive_started().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    dispatch_with_host(&host, task).await.unwrap();
    assert!(run_fails(&fake, task, TurnFailureReason::ServerError, Utc::now()).await);
    let flag = tasks::find(task).await.unwrap().attention.unwrap();
    assert_eq!(flag.reason, AttentionReason::TurnFailed);
    assert!(flag.message.unwrap().contains("cannot safely continue"));
    assert_eq!(streak(task).await, None);
}

/// Once the streak is spent nothing but a person starts the task, a stall of the restarted turn included, and neither
/// the start nor a wake gives it a new budget.
#[laravel::test(app = app)]
async fn turn_failure_resume_or_park_keeps_a_spent_streak_stopped(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    let mut now = Utc::now();
    for _ in 0..3 {
        assert!(!run_fails(&fake, task, TurnFailureReason::ServerError, now).await);
        now += TimeDelta::minutes(4);
        crate::retries::tick_at(&host, now).await.unwrap();
    }
    assert!(run_fails(&fake, task, TurnFailureReason::ServerError, now).await);
    crate::park::schedule(task).await;
    park_tests::parked(&fake).await;
    crate::park::settled().await;
    assert_eq!(prompts(&fake).len(), 4);

    // An explicit wake and the start's own clearing of other retries leave the streak as it is.
    crate::retries::clear(task).await.unwrap();
    start_claimed(&host, task).await.unwrap();
    woken(&fake).await;
    assert_eq!(
        prompts(&fake).len(),
        5,
        "the manual start sends the turn again"
    );
    assert_eq!(streak(task).await.unwrap().0, 3);

    // The restarted turn stalls: the watchdog flags it and starts nothing by itself.
    let (run, _) = active_run(task).await;
    conn_answers(
        &fake,
        Some(ThreadActivity {
            work_settled: Some(false),
            ..run_answer(&run, "running", None)
        }),
    );
    let later = Utc::now() + TimeDelta::hours(1);
    reconcile_active_turn(&host, task, Utc::now())
        .await
        .unwrap();
    assert!(reconcile_active_turn(&host, task, later).await.unwrap());
    crate::retries::tick_at(&host, later + TimeDelta::hours(1))
        .await
        .unwrap();
    assert_eq!(prompts(&fake).len(), 5);
    assert_eq!(
        attention(&tasks::find(task).await.unwrap()),
        Some(AttentionReason::TurnFailed)
    );
}
