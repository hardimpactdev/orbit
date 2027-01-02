//! Rolls out the AI Router, provider CLI and model versions a merge approved, in the order of
//! `docs/flows/node/provider-rollout.mmd`.
//!
//! Core YAML names the versions. The Hub never applies them by itself: one `provider.rollout` Operation moves the
//! recorded approval ([`db::provider_approval`]) from step to step, and [`reconcile`] brings every machine and Mac
//! template to what the record approves for it now. The Operation holds no node. Each change is an Operation of its own
//! in its node's queue, and a step counts only when the machine reports the approved versions.
//!
//! A rollout resumes after a Hub restart by comparing the record with the reports, so it repeats nothing that is done.
//! What it cannot compare it records as Operation steps: the messages it owes and each one that got its answer, the start
//! of the model release, the reason it stopped, and the alerts it raised.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use axum::http::StatusCode;
use chrono::{DateTime, TimeDelta, Utc};
use orbit_extension::{ApprovedModel, ApprovedModels, Extension};
use orbit_proto::{
    Progress, action,
    conn::{MESSAGE_UNAVAILABLE, Message},
    provider_cli::{ApprovedSet, Report, Rollout as Compared},
    rpc,
    state::NodeState,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::{
    AppState, api, converge,
    db::{
        self, Operation, Status,
        provider_approval::{self as approval, Approval, First, Previous, Router},
    },
    operations::{
        self, JobError, JobResult, cancel, db_err, load_step, progress, record_step, send_step,
    },
    release_alerts,
};

pub(crate) use orbit_hub_core::operations::kinds::PROVIDER_ROLLOUT as KIND;

/// The longest wait before the Hub looks again, also when nothing was reported.
const INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(60)
};
const RETRY_INITIAL_SECS: i64 = 120;
const RETRY_MAX_SECS: i64 = 3600;
/// The converges a machine gets in a rollout before its failure counts.
const ATTEMPTS: i64 = if cfg!(test) { 1 } else { 3 };

/// How long the AI Router may take to list an approved model before a person hears of it.
const OFFER_LIMIT: TimeDelta = TimeDelta::minutes(15);

/// The AI Router's release archives, which tell its Tool from every other one.
const ROUTER_ARCHIVES: &str = "https://github.com/router-for-me/CLIProxyAPI/releases/download/";

/// The CLI that reaches each AI Router provider.
const PROVIDER_CLIS: [(&str, &str); 4] = [
    ("claude", "claude"),
    ("codex", "codex"),
    ("antigravity", "agy"),
    ("grok", "grok"),
];

const STEP_STOP: &str = "stop";
const STEP_MESSAGES: &str = "messages";
const STEP_RELEASE: &str = "release";
const STEP_ATTENTION: &str = "attention";
const STEP_NO_SENDER: &str = "no-sender";

/// Whether `tool` is the AI Router. Only a rollout changes its version.
pub(crate) fn is_ai_router(tool: &db::tools::Tool) -> bool {
    tool.manager == "release"
        && tool
            .release
            .as_ref()
            .is_some_and(|release| release.url.starts_with(ROUTER_ARCHIVES))
}

// ---- keeping every machine on its approved set ----

/// The orders a machine, or one of its templates, got since it last ran the approved set, and when it may get the next
/// one.
#[derive(Default)]
pub(crate) struct Retry {
    orders: u32,
    next_at: DateTime<Utc>,
}

impl Retry {
    fn ordered(&mut self, now: DateTime<Utc>) {
        self.waits(now);
        self.orders += 1;
    }

    fn waits(&mut self, now: DateTime<Utc>) {
        let wait = RETRY_INITIAL_SECS
            .saturating_mul(1 << self.orders.min(10))
            .min(RETRY_MAX_SECS);
        self.next_at = now + TimeDelta::seconds(wait);
    }
}

/// By node, template of a node, and the set they should hold: another set starts at once.
pub(crate) type Retries = HashMap<(String, Option<String>), (String, Retry)>;

fn waiting(
    retries: &Retries,
    key: &(String, Option<String>),
    digest: &str,
    now: DateTime<Utc>,
) -> bool {
    retries
        .get(key)
        .is_some_and(|(set, retry)| set == digest && now < retry.next_at)
}

fn retry<'a>(
    retries: &'a mut Retries,
    key: (String, Option<String>),
    digest: &str,
) -> &'a mut Retry {
    let entry = retries.entry(key).or_default();
    if entry.0 != digest {
        *entry = (digest.to_owned(), Retry::default());
    }
    &mut entry.1
}

/// Brings each online machine and Mac template that does not hold its approved set to it. An error only delays that
/// to the next look.
async fn reconcile(state: &AppState, retries: &mut Retries) {
    // Admission futures are large. Boxed, they stay off the stack of the rollout that waits on them.
    if let Err(error) = Box::pin(machines(state, retries, Utc::now())).await {
        tracing::error!(%error, "could not read the nodes for the provider rollout");
    }
    if let Err(error) = Box::pin(templates(state, retries, Utc::now())).await {
        tracing::error!(code = %error.code, "could not refresh the VM templates for the provider rollout");
    }
}

/// Converges each online machine that needs its approved set and is free. A Mac that holds the set retries its own
/// activation on every state tick; a Linux node that could not activate it gets another order. Returns the started
/// Operations by node.
async fn machines(
    state: &AppState,
    retries: &mut Retries,
    now: DateTime<Utc>,
) -> db::Result<Vec<(String, Uuid)>> {
    let approval = approval::load().await?;
    let mut started = Vec::new();
    for node in db::list_nodes(None, i64::MAX as usize).await? {
        let mac = node.platform == "macos";
        if !node.agent || !state.presence.is_online(&node.name) {
            continue;
        }
        let Some(approved) = approval.of(&node) else {
            continue;
        };
        let digest = approved.digest();
        // An Agent that reports no provider CLIs predates the approved set, or its machine runs none.
        let needed = state
            .node_states
            .latest(&node.name)
            .and_then(|report| report.provider_clis)
            .is_some_and(|report| {
                report.approved.as_deref() != Some(digest.as_str())
                    || (!mac && report.rollout(&approved) != Compared::Current)
            });
        let key = (node.name.clone(), None);
        if !needed {
            retries.remove(&key);
            continue;
        }
        if waiting(retries, &key, &digest, now)
            || state.locks.has_node_claim(node.id)
            || db::has_running_node_operation(&node.name).await?
        {
            continue;
        }
        // Without an app role the order carries host work only.
        let roles: Vec<String> = node
            .roles
            .iter()
            .map(|r| r.role.clone())
            .filter(|role| !mac && converge::APP_ROLES.contains(&role.as_str()))
            .collect();
        match api::transaction(async || {
            api::converge::admit_node(state, &node.name, Some(&roles), false).await
        })
        .await
        {
            Ok(admitted) => {
                started.push((node.name.clone(), admitted.operation.id));
                admitted.start(state);
            }
            // Another change took the node first: try again on the next pass.
            Err(error) if error.status() == StatusCode::CONFLICT => continue,
            Err(error) => {
                tracing::warn!(node = node.name, code = %error.code, "could not converge the approved provider CLIs");
            }
        }
        retry(retries, key, &digest).ordered(now);
    }
    Ok(started)
}

/// A template that new task VMs clone, on an online Mac of the task pool.
struct Template {
    node: String,
    /// `None` while the Mac's list is unknown: it may hold any of them.
    name: Option<String>,
    /// Verified for the approved set, by the Mac's own report.
    ready: bool,
    /// The Mac's agent records such evidence, so it can install the approved set in a template.
    refreshable: bool,
}

/// The templates a rollout keeps on the approved set. None before a rollout first reached the fleet: nothing says what
/// they hold, and nothing withdrew it.
async fn cloned_templates(state: &AppState, approval: &Approval) -> api::ApiResult<Vec<Template>> {
    let Some(digest) = approval.template_digest() else {
        return Ok(Vec::new());
    };
    let Some(tasks) = crate::extensions::registry().find("tasks") else {
        return Ok(Vec::new());
    };
    if !db::extensions::is_enabled("tasks").await? {
        return Ok(Vec::new());
    }
    let cloned = tasks.vm_templates().await?;
    if cloned.is_empty() {
        return Ok(Vec::new());
    }
    let host = laravel::resolve::<dyn orbit_extension::Host>().await?;
    let mut out = Vec::new();
    for node in host.mac_task_nodes().await? {
        // A Mac that only a runner's `node` names gets no refresh and stays usable as it is.
        if !node.online || !node.in_mac_task_pool() {
            continue;
        }
        let verified = state
            .node_states
            .reported(&node.name)
            .and_then(|report| report.vm_template_clis);
        // An agent that could not read its templates, or just started, lists none. That proves no Mac is without them.
        if verified.is_none() && node.vm_templates.is_empty() {
            out.push(Template {
                node: node.name.clone(),
                name: None,
                ready: false,
                refreshable: false,
            });
        }
        for name in node.vm_templates.iter().filter(|n| cloned.contains(n)) {
            out.push(Template {
                node: node.name.clone(),
                name: Some(name.clone()),
                ready: verified.as_ref().and_then(|v| v.get(name)) == Some(&digest),
                refreshable: verified.is_some(),
            });
        }
        // While the Mac swaps a template its list can miss it.
        for name in open_refreshes(&node.name).await? {
            if !node.vm_templates.contains(&name) {
                out.push(Template {
                    node: node.name.clone(),
                    name: Some(name),
                    ready: false,
                    refreshable: false,
                });
            }
        }
    }
    Ok(out)
}

/// The templates that open refreshes of `node` replace.
async fn open_refreshes(node: &str) -> db::Result<Vec<String>> {
    db::sql(
        "SELECT json_extract(params, '$.provider_template.name') FROM operations
         WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND kind = 'node.converge' AND status IN ('queued', 'running')
           AND json_type(params, '$.provider_template') = 'object'",
    )?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(|row| row.try_get(0))
    .collect()
}

/// Requests a refresh of each template that is not verified for the approved set. Its wait starts again while a refresh
/// is open, so a failed one is not repeated at once. Returns the new Operations.
pub(crate) async fn templates(
    state: &AppState,
    retries: &mut Retries,
    now: DateTime<Utc>,
) -> api::ApiResult<Vec<Uuid>> {
    let approval = approval::load().await?;
    let Some(digest) = approval.template_digest() else {
        return Ok(Vec::new());
    };
    let mut started = Vec::new();
    for template in cloned_templates(state, &approval).await? {
        let Some(name) = template.name else {
            continue;
        };
        let key = (template.node.clone(), Some(name.clone()));
        if template.ready {
            retries.remove(&key);
            continue;
        }
        if !template.refreshable || waiting(retries, &key, &digest, now) {
            continue;
        }
        match api::converge::refresh_provider_template(state, &template.node, &name).await {
            Ok((op, true)) => {
                started.push(op.id);
                retry(retries, key, &digest).ordered(now);
            }
            Ok((_, false)) => retry(retries, key, &digest).waits(now),
            // The Mac went offline or lost its keys: try again on the next pass.
            Err(error) if error.status() == StatusCode::CONFLICT => {}
            Err(error) => {
                tracing::warn!(node = template.node, code = %error.code, "could not refresh a VM template");
                retry(retries, key, &digest).ordered(now);
            }
        }
    }
    Ok(started)
}

/// Waits for whatever can move a rollout: an Operation that ended, a machine that reported, or [`INTERVAL`].
async fn changed(state: &AppState, releases: &mut crate::locks::Releases) {
    let mut presence = state.presence.changes();
    tokio::select! {
        _ = releases.next() => {}
        _ = presence.changed() => {}
        () = tokio::time::sleep(INTERVAL) => {}
    }
}

/// Keeps every machine on its approved set and starts a rollout when Core YAML names other versions. While a rollout is
/// open its own job does both.
pub(crate) async fn schedule(state: AppState) {
    let mut retries = Retries::new();
    loop {
        tokio::time::sleep(INTERVAL).await;
        match open().await {
            Ok(None) => {}
            Ok(Some(_)) => continue,
            Err(error) => {
                tracing::error!(%error, "could not read the provider rollout");
                continue;
            }
        }
        match baseline(&state).await {
            Ok(true) => {}
            // Until it is known no machine gets another CLI, and there is nothing a rollout could go back to.
            Ok(false) => {
                tracing::warn!(
                    "the provider rollout waits for the machines to report the CLIs they were approved"
                );
                continue;
            }
            Err(error) => {
                tracing::error!(%error, "could not record the provider CLIs the fleet runs");
                continue;
            }
        }
        reconcile(&state, &mut retries).await;
        if let Err(error) = start(&state, Target::core()).await {
            tracing::warn!(
                code = error.code(),
                "could not compare the approved provider versions"
            );
        }
    }
}

/// Records the set the fleet was approved before this Hub kept a record: the one most online machines hold. Answers
/// whether it is known.
///
/// A machine whose Agent never got a set names only the versions it runs. They are the baseline when they are the ones
/// this Hub approves. Any others are an earlier build's pins, which no report and no record names in full: adopting this
/// Hub's set instead would replace them without a rollout, and with nothing to go back to. So the Hub then waits and
/// asks a person once.
async fn baseline(state: &AppState) -> db::Result<bool> {
    // A previous Hub may still resume during deployment. Its approval schema is strict.
    if db::has_running_hub_release().await? {
        return Ok(false);
    }
    let mut approval = approval::load().await?;
    let core = ApprovedSet::core();
    if let Some(recorded) = &approval.clis {
        // Add the new platform only to the exact approved release. Never move a
        // pending or restored fleet to a different version or digest here.
        if *recorded == core.clone().without_linux_arm64() {
            approval.clis = Some(core);
            approval::store(&approval).await?;
        }
        return Ok(true);
    }
    let mut votes: BTreeMap<String, (usize, ApprovedSet)> = BTreeMap::new();
    let (mut unread, mut asleep, mut seen) = (0, Vec::new(), false);
    let mut unknown = Vec::new();
    for node in db::list_nodes(None, i64::MAX as usize).await? {
        if !node.agent {
            continue;
        }
        let online = state.presence.is_online(&node.name);
        let Some(report) = state.node_states.latest(&node.name) else {
            if online {
                // Its state is on its way.
                return Ok(false);
            }
            continue;
        };
        seen = true;
        let set = match report.provider_clis {
            Some(clis) => match held(&clis, &core) {
                Held::Nothing => continue,
                Held::Set(set) => Some(*set),
                Held::Unread => None,
                Held::Unknown => {
                    let versions: Vec<String> = clis
                        .active
                        .iter()
                        .map(|(cli, version)| format!("{cli} {version}"))
                        .collect();
                    unknown.push((node.name.clone(), versions.join(", ")));
                    None
                }
            },
            // An Agent from before these reports says nothing about the CLIs its Instances or its Conn Server run.
            None if runs_clis(&node).await? => None,
            None => continue,
        };
        match (set, online) {
            (Some(set), true) => votes.entry(set.digest()).or_insert((0, set)).0 += 1,
            (None, true) => unread += 1,
            // An offline machine may have missed the last change, so it only decides when no other one can.
            (set, false) => asleep.push(set),
        }
    }
    if votes.is_empty() && unread == 0 {
        for set in asleep {
            match set {
                Some(set) => votes.entry(set.digest()).or_insert((0, set)).0 += 1,
                None => unread += 1,
            }
        }
    }
    let clis = match votes.into_values().max_by_key(|(count, _)| *count) {
        Some((count, set)) if count > unread => Some(set),
        // No machine runs a provider CLI yet.
        None if unread == 0 && seen => Some(core),
        _ => None,
    };
    if clis.is_none() {
        if let Some((node, _)) = unknown.first()
            && !approval.asked
        {
            let machines: Vec<String> = unknown
                .iter()
                .map(|(node, versions)| format!("{node} ({versions})"))
                .collect();
            release_alerts::notify_baseline(
                state,
                node,
                &format!(
                    "the Hub does not know which release approved the provider CLIs of {}. It changes no provider CLI \
                     and starts no rollout until core.yaml names those versions",
                    machines.join(", ")
                ),
            )
            .await;
            approval.asked = true;
            approval::store(&approval).await?;
        }
        return Ok(false);
    }
    approval.clis = clis;
    approval.asked = false;
    approval::store(&approval).await?;
    Ok(true)
}

/// What a machine's report says about the set it was approved.
enum Held {
    /// It runs no provider CLI and never got a set.
    Nothing,
    Set(Box<ApprovedSet>),
    /// The report names a set this Hub cannot read. The Agent's update tells.
    Unread,
    /// It runs versions that no set this Hub can read names.
    Unknown,
}

fn held(report: &Report, core: &ApprovedSet) -> Held {
    let set = match (&report.approved, &report.held) {
        (Some(_), Some(set)) if **set == core.clone().without_linux_arm64() => Some(core.clone()),
        (Some(_), Some(set)) => Some((**set).clone()),
        // An Agent from before `held` names only the digest.
        (Some(digest), None) => (*digest == core.digest()
            || *digest == core.clone().without_linux_arm64().digest())
        .then(|| core.clone()),
        (None, _) if report.active.is_empty() => return Held::Nothing,
        (None, _) => {
            let versions = core.versions();
            let same = |(cli, version): (&String, &String)| versions.get(cli) == Some(version);
            if !report.active.iter().all(same) {
                return Held::Unknown;
            }
            Some(core.clone())
        }
    };
    set.filter(|set| set.validate().is_ok())
        .map_or(Held::Unread, |set| Held::Set(Box::new(set)))
}

/// Whether Instances or a Conn Server of its own run provider CLIs on `node`.
async fn runs_clis(node: &db::Node) -> db::Result<bool> {
    let app = node
        .roles
        .iter()
        .any(|role| converge::APP_ROLES.contains(&role.role.as_str()));
    Ok(app || db::conn::node_env(&node.name).await?.is_some())
}

// ---- what Core YAML approves, and whether it differs from what runs ----

/// The versions one rollout brings out, as Core YAML named them when it started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Target {
    clis: ApprovedSet,
    ai_router: RouterPin,
    models: ApprovedModels,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RouterPin {
    version: String,
    url: String,
    sha256: String,
}

impl Target {
    pub(crate) fn core() -> Self {
        let approved = &orbit_core_yaml::recipe().approved;
        Self {
            clis: ApprovedSet::core(),
            ai_router: RouterPin {
                version: approved.ai_router.version.clone(),
                url: approved.ai_router.url.clone(),
                sha256: approved.ai_router.sha256.clone(),
            },
            models: approved.models.clone(),
        }
    }

    fn digest(&self) -> String {
        let bytes = serde_json::to_vec(self).expect("approved versions serialize");
        format!("{:x}", Sha256::digest(bytes))
    }

    /// The Operation's input. `operation:show` returns its short values.
    fn input(&self) -> Value {
        let mut input = json!({
            "ai_router": self.ai_router.version,
            "digest": self.digest(),
            "target": self,
        });
        for (cli, version) in self.clis.versions() {
            input[cli] = json!(version);
        }
        input
    }

    /// The pin that puts `tool` on the approved AI Router, with the binary and unit it already has.
    fn router(&self, tool: &db::tools::Tool) -> Option<Router> {
        let mut release = tool.release.clone()?;
        release.url.clone_from(&self.ai_router.url);
        release.sha256.clone_from(&self.ai_router.sha256);
        Some(Router {
            tool: tool.id,
            version: Some(self.ai_router.version.clone()),
            release,
        })
    }
}

/// Every AI Router Tool of the fleet.
async fn routers() -> db::Result<Vec<db::tools::Tool>> {
    let mut out = Vec::new();
    for node in db::list_nodes(None, i64::MAX as usize).await? {
        out.extend(
            db::tools::list(&node.name)
                .await?
                .into_iter()
                .filter(|tool| is_ai_router(tool) && !tool.is_removing()),
        );
    }
    Ok(out)
}

/// The machine confirmed that `tool` runs `want`.
fn runs(tool: &db::tools::Tool, want: &Router) -> bool {
    tool.status == "installed"
        && tool.installed_version == want.version
        && tool
            .release
            .as_ref()
            .is_some_and(|release| release.sha256 == want.release.sha256)
}

async fn ai_router() -> Option<&'static dyn Extension> {
    #[cfg(test)]
    if let Ok(models) = laravel::resolve::<tests::Models>().await {
        return Some(models.0);
    }
    crate::extensions::registry().find("ai-router")
}

/// The approved model versions not released yet. None without a configured AI Router.
async fn unreleased(models: &ApprovedModels) -> Result<Vec<ApprovedModel>, JobError> {
    let Some(extension) = ai_router().await else {
        return Ok(Vec::new());
    };
    extension
        .unreleased_models(models)
        .await
        .map(Option::unwrap_or_default)
        .map_err(|error| JobError::coded(error.code, error.message))
}

async fn open() -> db::Result<Option<Uuid>> {
    Ok(db::sql(
        "SELECT id FROM operations WHERE kind = ?1 AND status IN ('queued', 'running') LIMIT 1",
    )?
    .bind(KIND)
    .scalar::<String>()
    .await?
    .and_then(|id| id.parse().ok()))
}

/// Starts the rollout of `target` when it differs from what runs. Equal versions, and versions a rollout already stopped
/// on, start nothing. A Hub release goes first: the new Hub may still go back to the old one.
pub(crate) async fn start(state: &AppState, target: Target) -> Result<Option<Operation>, JobError> {
    let digest = target.digest();
    let mut approval = approval::load().await.map_err(db_err)?;
    if approval.clis.is_none() {
        return Ok(None);
    }
    if approval.stopped.is_some() {
        if approval.stopped.as_deref() == Some(digest.as_str()) {
            return Ok(None);
        }
        // Core YAML named other versions since, so the stopped ones may come back later.
        approval.stopped = None;
        approval::store(&approval).await.map_err(db_err)?;
    }
    let differs = approval.first.is_some()
        || approval.clis.as_ref() != Some(&target.clis)
        || routers()
            .await
            .map_err(db_err)?
            .iter()
            .any(|tool| target.router(tool).is_some_and(|want| !runs(tool, &want)))
        || !unreleased(&target.models).await?.is_empty();
    if !differs {
        // What a replaced rollout left behind is the fleet's own state now.
        if approval.previous.take().is_some() {
            approval::store(&approval).await.map_err(db_err)?;
        }
        return Ok(None);
    }
    let op = db::transaction(async |_| {
        if db::has_running_hub_release().await? || open().await?.is_some() {
            return Ok(None);
        }
        operations::record(operations::kinds::CONVERGE_MANY, KIND, target.input())
            .await
            .map(Some)
    })
    .await
    .map_err(db_err)?;
    if let Some(op) = &op {
        operations::run(state, op.clone(), move |state| Box::pin(run(state, target)));
    }
    Ok(op)
}

/// Continues an open rollout after a Hub restart. A Hub that approves other versions ends it here, and its own rollout
/// takes over the record this one left.
pub(crate) async fn resume(state: AppState, op: Operation) -> JobResult {
    let target = serde_json::from_value::<Target>(op.input["target"].clone())
        .map_err(|_| "the recorded versions cannot be read")?;
    if target != Target::core() {
        return Err(JobError::coded(
            rpc::CANCELLED,
            "A newer Hub release approves other versions. Its rollout replaces this one.",
        ));
    }
    Box::pin(run(state, target)).await
}

// ---- the Operation ----

/// Why a rollout stopped, recorded before anything goes back.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Stop {
    code: String,
    message: String,
}

/// One real message a rollout owes: a new model, or a changed CLI that no new model covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Probe {
    cli: String,
    model: String,
    /// The provider and family that get the model once every message has its answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    releases: Option<(String, String)>,
}

/// How one machine compares with the set it should run.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Machine {
    Current,
    Pending,
    Failed(String),
}

/// Persisted state while waiting for a machine that can send the current unfinished message probe.
/// Survives Hub restarts so neither the tried candidate set nor the backoff resets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct NoSender {
    /// Index of the first unfinished probe in `messages`. Resets when a probe succeeds and advances.
    probe: usize,
    /// Candidates that already proved unable to send `probe`.
    unable: BTreeSet<String>,
    /// True when the last attempt failed for a fleet-wide reason (e.g. AI Router not set up), so
    /// switching to another candidate would not help until the backoff expires.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    fleet_wide: bool,
    /// Completed wait rounds for `probe`, driving exponential backoff up to one hour.
    round: u32,
    /// Earliest time to re-probe the pinned canary when no untried candidate is online.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next_at: Option<DateTime<Utc>>,
}

/// Outcome of sending the remaining probes on one machine.
enum SendOutcome {
    /// Every probe got its answer.
    Done,
    /// This machine's Conn Server answered that nothing was sent (`MESSAGE_UNAVAILABLE` or `action.unknown`).
    MachineUnable(String),
    /// This machine went offline or lost its Conn Server registration before the probe was sent.
    MachineGone,
    /// No machine can send right now (e.g. the AI Router is not set up).
    FleetUnable(String),
}

struct Rollout {
    state: AppState,
    id: Uuid,
    /// When the Operation was admitted.
    created: DateTime<Utc>,
    /// Converges since then count as a machine's attempts.
    since: DateTime<Utc>,
    /// Persisted no-sender state for the current unfinished probe.
    no_sender: NoSender,
    target: Target,
    retries: Retries,
    /// The progress phases as last written.
    phases: HashMap<String, &'static str>,
}

async fn run(state: AppState, target: Target) -> JobResult {
    let id = operations::current_operation().ok_or("a rollout runs outside its Operation")?;
    let created = db::get_operation(id)
        .await
        .map_err(db_err)?
        .map_or_else(Utc::now, |op| op.created_at);
    let mut rollout = Rollout {
        state,
        id,
        created,
        since: created,
        no_sender: NoSender::default(),
        target,
        retries: Retries::new(),
        phases: HashMap::new(),
    };
    let stop = match load_step(STEP_STOP).await? {
        Some(stop) => serde_json::from_value(stop).map_err(|e| e.to_string())?,
        None => match Box::pin(rollout.forward()).await {
            Ok(result) => return Ok(result),
            Err(error) => {
                let stop = Stop {
                    code: error.code().to_owned(),
                    message: reason(&error),
                };
                record_step(STEP_STOP, &json!(stop)).await?;
                stop
            }
        },
    };
    cancel::settling(Box::pin(rollout.restore(&stop))).await?;
    Err(JobError::coded(&stop.code, stop.message))
}

impl Rollout {
    async fn forward(&mut self) -> JobResult {
        self.begin().await?;
        // A restart after the release began finishes it: the fleet was ready then.
        if load_step(STEP_RELEASE).await?.is_none() {
            Box::pin(self.ai_router()).await?;
            if !self.approval().await?.previous.is_some_and(|p| p.proven) {
                Box::pin(self.first_machine_and_messages()).await?;
                self.approve_for_all().await?;
            }
            Box::pin(self.fleet()).await?;
            Box::pin(self.offered()).await?;
            // The router may have taken a while to offer a model, and a machine may have come back since.
            Box::pin(self.fleet()).await?;
            // A model-only rollout waits for nothing after its message, so this is where a cancel is still seen.
            self.stop_if_cancelled().await?;
            record_step(STEP_RELEASE, &Value::Null).await?;
        }
        // From the first released model on, a cancel would leave some families on versions of a fleet that went back.
        cancel::settling(Box::pin(self.release())).await?;
        let mut approval = self.approval().await?;
        approval.previous = None;
        approval::store(&approval).await.map_err(db_err)?;
        let mut offline = Vec::new();
        for node in db::list_nodes(None, i64::MAX as usize)
            .await
            .map_err(db_err)?
        {
            if node.agent && !self.state.presence.is_online(&node.name) {
                offline.push(node.name);
            }
        }
        Ok(json!({
            "ai_router": self.target.ai_router.version,
            "clis": self.target.clis.versions(),
            "models": self.releasing().await?.iter().map(|probe| &probe.model).collect::<Vec<_>>(),
            // These follow before they take new work.
            "offline": offline,
        }))
    }

    async fn approval(&self) -> Result<Approval, JobError> {
        Ok(approval::load().await.map_err(db_err)?)
    }

    /// Records what a stop puts back. A rollout that replaces an unproven one keeps that one's record: what it had
    /// changed so far was never proven.
    async fn begin(&self) -> Result<(), JobError> {
        const STEP: &str = "begin";
        if load_step(STEP).await?.is_some() {
            return Ok(());
        }
        let mut approval = self.approval().await?;
        if approval.previous.as_ref().is_none_or(|p| p.proven) {
            let routers = routers()
                .await
                .map_err(db_err)?
                .into_iter()
                .filter_map(|tool| {
                    // A Tool in the middle of a change goes back to what it last confirmed.
                    let intent = tool.rollback_intent().unwrap_or_else(|| tool.intent());
                    Some(Router {
                        tool: tool.id,
                        version: intent.desired_version.or(intent.installed_version),
                        release: intent.release?,
                    })
                })
                .collect();
            let clis = approval
                .clis
                .clone()
                .ok_or("the fleet's approved CLIs are not known")?;
            approval.previous = Some(Previous {
                clis,
                routers,
                proven: false,
            });
            approval::store(&approval).await.map_err(db_err)?;
        }
        record_step(STEP, &Value::Null).await?;
        Ok(())
    }

    /// Writes a phase of `operation:show` when its state changed. A lost one changes nothing.
    async fn phase(&mut self, phase: &str, now: &'static str) {
        if self.phases.insert(phase.to_owned(), now) == Some(now) {
            return;
        }
        let report = Progress {
            order: format!("{}.hub", self.id),
            phase: phase.to_owned(),
            state: now.to_owned(),
            seconds: None,
            detail: None,
        };
        if let Err(error) = progress::record(operations::kinds::CONVERGE_MANY, &report).await {
            tracing::error!(%error, "could not record the provider rollout's progress");
        }
    }

    /// Keeps every machine on its approved set. The answer ends [`Self::wait`] at any release from here on, so a change
    /// between a check and its wait is not missed.
    async fn look(&mut self) -> crate::locks::Releases {
        let releases = self.state.locks.releases(None);
        reconcile(&self.state, &mut self.retries).await;
        releases
    }

    /// Ends the rollout when a cancel was requested.
    async fn stop_if_cancelled(&self) -> Result<(), JobError> {
        cancel::wait(async { Ok(()) }).await
    }

    /// Waits for the next change. A cancel ends the wait, except inside [`cancel::settling`].
    async fn wait(&self, mut releases: crate::locks::Releases) -> Result<(), JobError> {
        cancel::wait(async {
            changed(&self.state, &mut releases).await;
            Ok(())
        })
        .await
    }

    // ---- 1. AI Router ----

    async fn ai_router(&mut self) -> Result<(), JobError> {
        const PHASE: &str = "ai-router";
        let wanted: Vec<Router> = routers()
            .await
            .map_err(db_err)?
            .iter()
            .filter_map(|tool| self.target.router(tool).filter(|want| !runs(tool, want)))
            .collect();
        if wanted.is_empty() {
            self.phase(PHASE, "skipped").await;
            return Ok(());
        }
        self.phase(PHASE, "running").await;
        for router in &wanted {
            if let Err(error) = self.set_router(router).await {
                self.phase(PHASE, "failed").await;
                return Err(error);
            }
        }
        self.phase(PHASE, "done").await;
        Ok(())
    }

    /// Runs `want` through `tool.update` in the node's own queue, until the Tool's record shows that the machine
    /// confirmed it.
    async fn set_router(&mut self, want: &Router) -> Result<(), JobError> {
        loop {
            let changes = self.look().await;
            let Some(tool) = db::tools::get(want.tool).await.map_err(db_err)? else {
                return Ok(());
            };
            if runs(&tool, want) {
                return Ok(());
            }
            if !self.state.presence.is_online(&tool.node) {
                self.wait(changes).await?;
                continue;
            }
            let update = match Box::pin(orbit_hub_tools::api::tools::update_release(
                &self.state,
                tool.id,
                want.version.clone(),
                want.release.clone(),
            ))
            .await
            {
                Ok(op) => op.id,
                // The node or the Tool is busy with another change.
                Err(error) if error.status() == StatusCode::CONFLICT => {
                    self.wait(changes).await?;
                    continue;
                }
                Err(error) => return Err(JobError::coded(error.code, error.message)),
            };
            let done = match self.settled(update).await {
                Err(error) if error.code() == rpc::CANCELLED => {
                    self.state.operation_runs.request(update);
                    cancel::settling(self.settled(update)).await?;
                    return Err(error);
                }
                done => done?,
            };
            let retry = matches!(
                done.error_code.as_deref(),
                Some("tool.node_offline" | operations::interrupt::CODE)
            );
            if done.status != Status::Succeeded && !retry {
                return Err(JobError::coded(
                    done.error_code
                        .as_deref()
                        .unwrap_or("provider.ai_router_failed"),
                    format!(
                        "The AI Router did not change to {}: {}",
                        want.version.as_deref().unwrap_or("its version"),
                        done.error.as_deref().unwrap_or("its update did not finish")
                    ),
                ));
            }
        }
    }

    /// Waits for the Operation `id` this rollout started.
    async fn settled(&mut self, id: Uuid) -> Result<Operation, JobError> {
        loop {
            let changes = self.look().await;
            let op = db::get_operation(id)
                .await
                .map_err(db_err)?
                .ok_or("the started Operation is gone")?;
            if !op.status.is_open() {
                return Ok(op);
            }
            self.wait(changes).await?;
        }
    }

    // ---- 2 and 3. The first machine, and its messages ----

    async fn first_machine_and_messages(&mut self) -> Result<(), JobError> {
        let messages = self.messages().await?;
        if messages.is_empty() {
            self.phase("first-machine", "skipped").await;
            self.phase("messages", "skipped").await;
            return Ok(());
        }
        let Some(first_unfinished) = Self::next_probe(&messages).await? else {
            self.phase("first-machine", "done").await;
            self.phase("messages", "done").await;
            return Ok(());
        };
        self.no_sender = match load_step(STEP_NO_SENDER).await? {
            Some(value) => serde_json::from_value::<NoSender>(value)
                .map_err(|e| JobError::from(format!("recorded no-sender state: {e}")))?,
            None => NoSender {
                probe: first_unfinished,
                ..NoSender::default()
            },
        };
        if self.no_sender.probe != first_unfinished {
            self.no_sender = NoSender {
                probe: first_unfinished,
                ..NoSender::default()
            };
            self.save_no_sender().await?;
        }
        loop {
            self.wait_no_sender().await?;
            if self.phases.get("first-machine") != Some(&"done") {
                self.phase("first-machine", "running").await;
            }
            let node = match self.first_machine().await {
                Ok(node) => node,
                Err(error) => {
                    self.phase("first-machine", "failed").await;
                    return Err(error);
                }
            };
            self.phase("first-machine", "done").await;
            self.phase("messages", "running").await;
            match self.send(&node, &messages).await {
                Ok(SendOutcome::Done) => {
                    self.phase("messages", "done").await;
                    return Ok(());
                }
                Ok(SendOutcome::MachineGone) => {
                    self.sync_no_sender_probe(&messages).await?;
                    continue;
                }
                // The next untried machine takes over at once. Once none can send, a person hears why,
                // and the Hub keeps the current canary and retries on it (or any new candidate) with
                // persisted backoff up to an hour apart instead of rotating across the fleet.
                Ok(SendOutcome::MachineUnable(why)) => {
                    self.sync_no_sender_probe(&messages).await?;
                    self.no_sender.fleet_wide = false;
                    self.no_sender.unable.insert(node.clone());
                    let candidates = self.candidates().await?;
                    if candidates
                        .iter()
                        .any(|candidate| !self.no_sender.unable.contains(candidate))
                    {
                        self.no_sender.next_at = None;
                        self.save_no_sender().await?;
                        continue;
                    }
                    self.attention(
                        "provider_rollout_no_sender",
                        &format!(
                            "No machine can send the message that proves the new versions, so they wait on {node}. {node}: {why}"
                        ),
                    )
                    .await?;
                    self.schedule_no_sender_retry().await?;
                }
                Ok(SendOutcome::FleetUnable(why)) => {
                    self.sync_no_sender_probe(&messages).await?;
                    self.no_sender.fleet_wide = true;
                    self.attention(
                        "provider_rollout_no_sender",
                        &format!(
                            "No machine can send the message that proves the new versions, so they wait on {node}. {node}: {why}"
                        ),
                    )
                    .await?;
                    self.schedule_no_sender_retry().await?;
                }
                Err(error) => {
                    self.phase("messages", "failed").await;
                    return Err(error);
                }
            }
        }
    }

    /// Resets and persists `no_sender` whenever `send` completed at least one probe before returning.
    async fn sync_no_sender_probe(&mut self, messages: &[Probe]) -> Result<(), JobError> {
        let probe = Self::next_probe(messages)
            .await?
            .unwrap_or(self.no_sender.probe);
        if probe != self.no_sender.probe {
            self.no_sender = NoSender {
                probe,
                ..NoSender::default()
            };
            self.save_no_sender().await?;
        }
        Ok(())
    }

    async fn next_probe(messages: &[Probe]) -> Result<Option<usize>, JobError> {
        for index in 0..messages.len() {
            if load_step(&format!("message-{index}")).await?.is_none() {
                return Ok(Some(index));
            }
        }
        Ok(None)
    }

    async fn save_no_sender(&self) -> Result<(), JobError> {
        let result = serde_json::to_string(&self.no_sender)
            .map_err(|e| JobError::from(format!("no-sender state: {e}")))?;
        db::sql(
            "INSERT INTO operation_steps (operation, step, result, done_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (operation, step) DO UPDATE SET result = excluded.result, done_at = excluded.done_at",
        )
        .map_err(db_err)?
        .bind(self.id.to_string())
        .bind(STEP_NO_SENDER)
        .bind(result)
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn schedule_no_sender_retry(&mut self) -> Result<(), JobError> {
        let wait = INTERVAL * (1 << self.no_sender.round.min(6)).min(60);
        self.no_sender.round = self.no_sender.round.saturating_add(1);
        self.no_sender.next_at =
            Some(Utc::now() + TimeDelta::from_std(wait).unwrap_or(TimeDelta::MAX));
        self.save_no_sender().await
    }

    /// Waits until the persisted backoff expires or an untried candidate appears.
    async fn wait_no_sender(&mut self) -> Result<(), JobError> {
        while let Some(until) = self.no_sender.next_at {
            let mut releases = self.look().await;
            if !self.no_sender.fleet_wide {
                let candidates = self.candidates().await?;
                if candidates
                    .iter()
                    .any(|candidate| !self.no_sender.unable.contains(candidate))
                {
                    return Ok(());
                }
            }
            let Ok(remaining) = (until - Utc::now()).to_std() else {
                return Ok(());
            };
            if remaining.is_zero() {
                return Ok(());
            }
            cancel::wait(async {
                let mut presence = self.state.presence.changes();
                tokio::select! {
                    _ = releases.next() => {}
                    _ = presence.changed() => {}
                    () = tokio::time::sleep(remaining.min(INTERVAL)) => {}
                }
                Ok(())
            })
            .await?;
        }
        Ok(())
    }

    /// The messages this rollout owes: one for each new model, and one for each changed CLI that no new model covers,
    /// with a model its provider already has. Recorded once: a model that becomes eligible later has no message here, so
    /// this rollout never releases it, and the next one starts with its message.
    async fn messages(&mut self) -> Result<Vec<Probe>, JobError> {
        if let Some(recorded) = load_step(STEP_MESSAGES).await? {
            return serde_json::from_value(recorded)
                .map_err(|e| JobError::from(format!("recorded messages: {e}")));
        }
        // An unreadable catalog says nothing about the versions: look again.
        let new = loop {
            let changes = self.look().await;
            if let Ok(new) = unreleased(&self.target.models).await {
                break new;
            }
            self.wait(changes).await?;
        };
        let previous = self.approval().await?.previous;
        let mut messages: Vec<Probe> = Vec::new();
        for (provider, cli) in PROVIDER_CLIS {
            for model in new.iter().filter(|m| m.provider == provider) {
                messages.push(Probe {
                    cli: cli.to_owned(),
                    model: model.model.clone(),
                    releases: Some((model.provider.clone(), model.family.clone())),
                });
            }
            let before = previous.as_ref().and_then(|p| p.clis.release(cli));
            let changed = match (before, self.target.clis.release(cli)) {
                (Some(old), Some(new)) => new.changes_existing_release(old),
                (old, new) => old != new,
            };
            if changed
                && !messages.iter().any(|probe| probe.cli == cli)
                && let Some(model) = self
                    .target
                    .models
                    .get(provider)
                    .and_then(|families| families.values().next())
            {
                messages.push(Probe {
                    cli: cli.to_owned(),
                    model: model.clone(),
                    releases: None,
                });
            }
        }
        record_step(STEP_MESSAGES, &json!(messages)).await?;
        Ok(messages)
    }

    /// The recorded messages whose model this rollout releases.
    async fn releasing(&self) -> Result<Vec<Probe>, JobError> {
        let recorded = load_step(STEP_MESSAGES).await?.unwrap_or_else(|| json!([]));
        let mut probes: Vec<Probe> = serde_json::from_value(recorded)
            .map_err(|e| JobError::from(format!("recorded messages: {e}")))?;
        probes.retain(|probe| probe.releases.is_some());
        Ok(probes)
    }

    /// Those of [`Self::releasing`] that their family does not run yet.
    async fn still_to_release(&self) -> Result<Vec<ApprovedModel>, JobError> {
        let probes = self.releasing().await?;
        let mut models = unreleased(&self.target.models).await?;
        models.retain(|model| {
            probes.iter().any(|probe| {
                probe.model == model.model
                    && probe.releases.as_ref().is_some_and(|(provider, family)| {
                        *provider == model.provider && *family == model.family
                    })
            })
        });
        Ok(models)
    }

    /// Gives one Linux machine the new set and waits until it runs it. The machine has its own Conn Server, which sends
    /// the messages. One that goes away meanwhile is replaced: it then holds the fleet's set again, like every other.
    /// Untried candidates are preferred; once every online candidate has proved unable, the current canary stays pinned
    /// so retries do not rotate `provider_approval.first` across the fleet.
    async fn first_machine(&mut self) -> Result<String, JobError> {
        loop {
            let changes = self.look().await;
            let mut approval = self.approval().await?;
            let mut candidates = self.candidates().await?;
            if !self.no_sender.fleet_wide {
                let untried: Vec<String> = candidates
                    .iter()
                    .filter(|node| !self.no_sender.unable.contains(*node))
                    .cloned()
                    .collect();
                if !untried.is_empty() {
                    candidates = untried;
                }
            }
            let chosen = approval
                .first
                .as_ref()
                .map(|first| &first.node)
                .filter(|node| candidates.contains(node))
                .or(candidates.first())
                .cloned();
            if let Some(node) = chosen {
                let first = First {
                    node: node.clone(),
                    clis: self.target.clis.clone(),
                };
                if approval.first.as_ref() != Some(&first) {
                    approval.first = Some(first);
                    approval::store(&approval).await.map_err(db_err)?;
                    continue;
                }
                match self.machine(&node, &approval).await? {
                    Machine::Current => return Ok(node),
                    Machine::Pending => {}
                    Machine::Failed(code) => {
                        return Err(JobError::coded(
                            "provider.first_machine_failed",
                            format!(
                                "The first machine {node} could not activate the CLIs ({code})."
                            ),
                        ));
                    }
                }
            }
            self.wait(changes).await?;
        }
    }

    /// The online Linux machines whose own Conn Server can send a message, the Hub's own and AI Router's hosts last.
    async fn candidates(&self) -> Result<Vec<String>, JobError> {
        let routers: Vec<String> = routers()
            .await
            .map_err(db_err)?
            .into_iter()
            .map(|tool| tool.node)
            .collect();
        let mut out = Vec::new();
        for node in db::list_nodes(None, i64::MAX as usize)
            .await
            .map_err(db_err)?
        {
            let hosts_conn = self
                .state
                .node_states
                .latest(&node.name)
                .and_then(|report| report.provider_clis)
                .is_some_and(|report| report.host.is_some());
            if node.agent
                && node.platform == "linux"
                && self.state.presence.is_online(&node.name)
                && hosts_conn
                && db::conn::node_env_summary(&node.name)
                    .await
                    .map_err(db_err)?
                    .is_some()
            {
                let shared = self.state.serving_node.as_deref() == Some(node.name.as_str())
                    || routers.contains(&node.name);
                out.push((shared, node.name));
            }
        }
        out.sort();
        Ok(out.into_iter().map(|(_, node)| node).collect())
    }

    /// Sends each message that has no answer yet. [`SendOutcome::MachineUnable`] means `node` provably sent nothing,
    /// and why: that says nothing about the versions. Any other outcome without an answer, a lost one included, fails
    /// them: the message may have gone out.
    async fn send(&mut self, node: &str, messages: &[Probe]) -> Result<SendOutcome, JobError> {
        for (index, probe) in messages.iter().enumerate() {
            let step = format!("message-{index}");
            if load_step(&step).await?.is_some() {
                continue;
            }
            self.stop_if_cancelled().await?;
            let router = match ai_router().await {
                Some(extension) => extension.ai_router_url().await.unwrap_or_default(),
                None => None,
            };
            let Some(router) = router else {
                return Ok(SendOutcome::FleetUnable(
                    "The AI Router is not set up.".into(),
                ));
            };
            let Some(conn) = db::conn::node_env_summary(node).await.map_err(db_err)? else {
                return Ok(SendOutcome::MachineGone);
            };
            if !self.state.presence.is_online(node) {
                return Ok(SendOutcome::MachineGone);
            }
            // Each attempt that sent nothing left its own step, so the next one is a new order.
            let mut attempt = 0;
            while load_step(&format!("{step}-unsent-{attempt}"))
                .await?
                .is_some()
            {
                attempt += 1;
            }
            let Probe { cli, model, .. } = probe;
            let message = Message {
                environment_id: conn.environment_id,
                cli: cli.clone(),
                model: model.clone(),
                router,
            };
            // A restarted Hub sends the same order again, and the machine's journal answers it.
            let sent = Box::pin(send_step(
                &self.state,
                node,
                action::CONN_MESSAGE,
                &format!("{cli}-{index}-{attempt}"),
                json!(message),
            ))
            .await;
            match sent {
                Ok(_) => record_step(&step, &Value::Null).await?,
                Err(error) if error.code() == rpc::CANCELLED => return Err(error),
                // Both are the Agent's own answer: it knows no such action, or its Conn Server sent nothing.
                Err(error) if matches!(error.code(), MESSAGE_UNAVAILABLE | "action.unknown") => {
                    record_step(&format!("{step}-unsent-{attempt}"), &Value::Null).await?;
                    return Ok(SendOutcome::MachineUnable(reason(&error)));
                }
                Err(error) => {
                    return Err(JobError::coded(
                        "provider.message_failed",
                        format!(
                            "{cli} on {node} got no answer from {model}: {}",
                            reason(&error)
                        ),
                    ));
                }
            }
        }
        Ok(SendOutcome::Done)
    }

    // ---- 4. Every other machine ----

    /// The messages came back: the set is now the fleet's, in one write with the end of the first machine's exception.
    async fn approve_for_all(&self) -> Result<(), JobError> {
        self.stop_if_cancelled().await?;
        let mut approval = self.approval().await?;
        // Also when only a model is new: its family needs templates that are known to hold the approved CLIs.
        approval.rolled_out = true;
        approval.clis = Some(self.target.clis.clone());
        approval.first = None;
        if let Some(previous) = &mut approval.previous {
            previous.proven = true;
        }
        approval::store(&approval).await.map_err(db_err)?;
        Ok(())
    }

    /// Waits until every online machine and Mac template runs the fleet's set. A machine that failed keeps its retries
    /// and is named in one alert once every other machine is through.
    async fn fleet(&mut self) -> Result<(), JobError> {
        const PHASE: &str = "machines";
        self.phase(PHASE, "running").await;
        loop {
            let changes = self.look().await;
            let (pending, failed) = self.compare_fleet().await?;
            let waiting = self.compare_templates().await?;
            if pending == 0 && failed.is_empty() && waiting == 0 {
                break;
            }
            if pending == 0 && !failed.is_empty() {
                let names: Vec<String> = failed
                    .iter()
                    .map(|(node, code)| format!("{node} ({code})"))
                    .collect();
                self.attention(
                    "provider_rollout_blocked",
                    &format!(
                        "The new models wait for machines that could not update their CLIs: {}. The Hub keeps trying.",
                        names.join(", ")
                    ),
                )
                .await?;
            }
            self.wait(changes).await?;
        }
        self.phase(PHASE, "done").await;
        Ok(())
    }

    /// How many online machines are still pending, and those that failed with their code.
    async fn compare_fleet(&mut self) -> Result<(usize, BTreeMap<String, String>), JobError> {
        let approval = self.approval().await?;
        let (mut pending, mut failed) = (0, BTreeMap::new());
        for node in db::list_nodes(None, i64::MAX as usize)
            .await
            .map_err(db_err)?
        {
            // An offline machine is brought to its approved set when it returns, before it takes new work.
            if !node.agent || !self.state.presence.is_online(&node.name) {
                continue;
            }
            let phase = format!("machine:{}", node.name);
            match self.machine(&node.name, &approval).await? {
                Machine::Current if self.phases.contains_key(&phase) => {
                    self.phase(&phase, "done").await;
                }
                Machine::Current => {}
                Machine::Pending => {
                    pending += 1;
                    self.phase(&phase, "running").await;
                }
                Machine::Failed(code) => {
                    failed.insert(node.name.clone(), code);
                    self.phase(&phase, "failed").await;
                }
            }
        }
        Ok((pending, failed))
    }

    /// How many templates of online Macs are not verified for the fleet's set.
    async fn compare_templates(&mut self) -> Result<usize, JobError> {
        let approval = self.approval().await?;
        let mut waiting = 0;
        for template in cloned_templates(&self.state, &approval)
            .await
            .map_err(|error| JobError::coded(error.code, error.message))?
        {
            let phase = match &template.name {
                Some(name) => format!("template:{}/{name}", template.node),
                None => format!("templates:{}", template.node),
            };
            if !template.ready {
                waiting += 1;
                self.phase(&phase, "running").await;
            } else if self.phases.contains_key(&phase) {
                self.phase(&phase, "done").await;
            }
        }
        Ok(waiting)
    }

    /// Compares what `node` reports with its approved set. A converge that finished proves nothing, and neither does a
    /// report while an Operation may still change the machine.
    async fn machine(&self, node: &str, approval: &Approval) -> Result<Machine, JobError> {
        let Some(record) = db::get_node(node).await.map_err(db_err)? else {
            return Ok(Machine::Pending);
        };
        let Some(set) = approval.of(&record) else {
            return Ok(Machine::Pending);
        };
        let Some(state): Option<NodeState> = self.state.node_states.latest(node) else {
            return Ok(Machine::Pending);
        };
        // Its Agent runs no CLIs, or predates the approved set.
        let Some(report) = state.provider_clis else {
            return Ok(Machine::Current);
        };
        if approval::changing(node).await.map_err(db_err)? {
            return Ok(Machine::Pending);
        }
        let compared = report.rollout(&set);
        if compared == Compared::Current {
            return Ok(Machine::Current);
        }
        let held = report.approved.as_deref() == Some(set.digest().as_str());
        let counted = |ended: &'static str| async move {
            db::sql(ended)?
                .bind(node)
                .bind(db::ts(self.since))
                .scalar::<i64>()
                .await
                .map(Option::unwrap_or_default)
        };
        if compared == Compared::Failed {
            let orders = counted(
                "SELECT COUNT(*) FROM operations WHERE kind = 'node.converge' AND node = (SELECT id FROM nodes WHERE name = ?1)
                   AND json_type(params, '$.provider_template') IS NULL
                   AND created_at >= ?2 AND status NOT IN ('queued', 'running')",
            )
            .await
            .map_err(db_err)?;
            // A Mac that holds the set tries again by itself and gets no more orders.
            let mac = record.platform == "macos";
            if mac || orders >= ATTEMPTS {
                return Ok(Machine::Failed(
                    report
                        .failed
                        .unwrap_or_else(|| "conn.provider_install_failed".into()),
                ));
            }
        } else if !held {
            let refused = counted(
                "SELECT COUNT(*) FROM operations WHERE kind = 'node.converge' AND node = (SELECT id FROM nodes WHERE name = ?1)
                   AND json_type(params, '$.provider_template') IS NULL
                   AND created_at >= ?2 AND status = 'failed'",
            )
            .await
            .map_err(db_err)?;
            if refused >= ATTEMPTS {
                return Ok(Machine::Failed("node.converge_failed".into()));
            }
        }
        Ok(Machine::Pending)
    }

    // ---- 5. Models ----

    /// Waits until the AI Router offers every version this rollout still has to release.
    async fn offered(&mut self) -> Result<(), JobError> {
        self.phase("models", "running").await;
        let since = Utc::now();
        let mut asked = false;
        loop {
            let changes = self.look().await;
            // An unreadable catalog says nothing about the versions: look again.
            if let Ok(models) = self.still_to_release().await {
                let missing: Vec<_> = models.into_iter().filter(|m| !m.offered).collect();
                let Some(first) = missing.first() else {
                    return Ok(());
                };
                if !std::mem::replace(&mut asked, true) {
                    // Asks for a fresh list once. The regular collection finds later changes.
                    let _ = release(first).await;
                }
                if Utc::now() - since > OFFER_LIMIT {
                    let names: Vec<_> = missing.iter().map(|m| m.model.as_str()).collect();
                    self.attention(
                        "provider_rollout_not_offered",
                        &format!(
                            "The AI Router does not offer {}, so no new model is released yet.",
                            names.join(", ")
                        ),
                    )
                    .await?;
                }
            }
            self.wait(changes).await?;
        }
    }

    /// Releases every version whose message got its answer. An operator's pin stays in effect.
    async fn release(&mut self) -> Result<(), JobError> {
        loop {
            let changes = self.look().await;
            if let Ok(models) = self.still_to_release().await {
                let mut left = false;
                for model in &models {
                    left |= !release(model).await.unwrap_or(false);
                }
                if !left {
                    break;
                }
            }
            self.wait(changes).await?;
        }
        self.phase("models", "done").await;
        Ok(())
    }

    // ---- going back ----

    /// Puts the previous versions back everywhere this rollout changed them, and keeps its own from being tried again.
    async fn restore(&mut self, stop: &Stop) -> Result<(), JobError> {
        const PHASE: &str = "restore";
        self.phase(PHASE, "running").await;
        self.since = Utc::now();
        // Before the waits below: a busy machine or an offline router can take hours to go back.
        if stop.code != rpc::CANCELLED {
            let why = stop.message.trim_end_matches('.');
            self.attention(
                "provider_rollout_stopped",
                &format!(
                    "{why}. The Hub puts the previous versions back and does not try these again until core.yaml changes."
                ),
            )
            .await?;
        }
        let mut approval = self.approval().await?;
        let previous = approval.previous.clone();
        if let Some(previous) = &previous {
            approval.stopped = Some(self.target.digest());
            approval.clis = Some(previous.clis.clone());
            approval.first = None;
            // The record stays until the routers are back too, also for a rollout that replaces this one now.
            approval.previous = Some(Previous {
                proven: false,
                ..previous.clone()
            });
            approval::store(&approval).await.map_err(db_err)?;
            let mut unrestored = Vec::new();
            for router in &previous.routers {
                if let Err(error) = self.set_router(router).await {
                    unrestored.push(reason(&error));
                }
            }
            // Orders that are still out settle first. Then each machine this rollout may have changed answers afresh: an
            // earlier report can predate them. One that is offline follows when it returns.
            let mut confirmed = BTreeSet::new();
            let failed = loop {
                let changes = self.look().await;
                let (pending, failed) = self.compare_fleet().await?;
                if pending == 0 {
                    let before = confirmed.len();
                    if self.confirm(&mut confirmed).await? {
                        break failed;
                    }
                    if confirmed.len() > before {
                        continue;
                    }
                }
                self.wait(changes).await?;
            };
            unrestored.extend(
                failed
                    .into_iter()
                    .map(|(node, code)| format!("{node} could not restore its CLIs ({code})")),
            );
            approval.previous = None;
            approval::store(&approval).await.map_err(db_err)?;
            if !unrestored.is_empty() {
                self.attention(
                    "provider_rollout_not_restored",
                    &format!(
                        "The previous versions are not back everywhere: {}.",
                        unrestored.join("; ")
                    ),
                )
                .await?;
            }
        }
        self.phase(PHASE, "done").await;
        Ok(())
    }

    /// Reads the state of each online machine that had an Operation since this rollout began. Answers whether all of them
    /// had answered before, so that the comparison just made used their answers.
    async fn confirm(&self, confirmed: &mut BTreeSet<String>) -> Result<bool, JobError> {
        let mut settled = true;
        for node in db::list_nodes(None, i64::MAX as usize)
            .await
            .map_err(db_err)?
        {
            if !node.agent
                || !self.state.presence.is_online(&node.name)
                || confirmed.contains(&node.name)
            {
                continue;
            }
            let touched = db::sql(
                "SELECT 1 FROM operations WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND id != ?3
                   AND (finished_at IS NULL OR finished_at >= ?2) LIMIT 1",
            )
            .map_err(db_err)?
            .bind(&node.name)
            .bind(db::ts(self.created))
            .bind(self.id.to_string())
            .scalar::<i64>()
            .await
            .map_err(db_err)?
            .is_some();
            if !touched {
                continue;
            }
            settled = false;
            match operations::call(&self.state, &node.name, &rpc::NodeDoctor {}).await {
                Ok(report) => {
                    self.state.node_states.record_receipt(report, Utc::now());
                    confirmed.insert(node.name);
                }
                Err(error) => {
                    tracing::warn!(node = node.name, %error, "a machine did not confirm its restored CLIs yet");
                }
            }
        }
        Ok(settled)
    }

    /// Asks for a person once in the whole rollout for each `kind`, also across Hub restarts.
    async fn attention(&self, kind: &'static str, summary: &str) -> Result<(), JobError> {
        let step = format!("{STEP_ATTENTION}-{}", kind.replace('_', "-"));
        if load_step(&step).await?.is_none() {
            record_step(&step, &Value::Null).await?;
            release_alerts::notify_rollout(&self.state, kind, self.id, summary).await;
        }
        Ok(())
    }
}

/// An error's text without its code, redacted.
fn reason(error: &JobError) -> String {
    let text = error.message();
    let text = text
        .strip_prefix(error.code())
        .and_then(|rest| rest.strip_prefix(": "))
        .unwrap_or(text);
    orbit_redact::redact_credentials(text)
}

async fn release(model: &ApprovedModel) -> Result<bool, JobError> {
    let Some(extension) = ai_router().await else {
        return Ok(true);
    };
    extension
        .release_model(model)
        .await
        .map_err(|error| JobError::coded(error.code, error.message))
}

#[cfg(test)]
pub(crate) mod tests;
