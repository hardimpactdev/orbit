//! Automatic deployment of production and default Instances, driven by signed GitHub deliveries and local deadlines.
//! Without a webhook it runs every minute at second 30.
//!
//! For each active Instance with automatic deployment on, the tick reads its deployment branch's head. With
//! a `merge_check`, it walks the branch's first-parent history back to the live commit and takes the newest commit that
//! descends from live, is not blocked and whose check passed; without one, the head. It then starts the same
//! `instance.deploy` a caller starts, pinned to that commit, with the automatic origin.
//!
//! Everything the policy remembers comes from the deployment history, as Orbit's `AutomaticDeployHistory` derives it:
//!
//! - A manual deploy or any rollback after the row automatic deployment resumed after pauses it until it is enabled
//!   again.
//! - Every rollback blocks the commit it moved away from.
//! - An automatic deploy that failed before its deploy steps ran is retried after 10, then 20 minutes, and its third
//!   failure blocks the commit; `deployment.node_capacity` waits 10 minutes and never counts. Any later failure blocks
//!   the commit at once.
//!
//! The tick's result (`up_to_date`, `started`, `deploying`, `gate_pending`, `gate_failed`, `no_green_commit`,
//! `commit_failed`, `busy`, `backing_off`, `paused`, `not_deployed`, `failed`) is stored on the Instance.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
};

use chrono::{DateTime, Duration, Timelike, Utc};
use orbit_gateway_core::state::{AutoDeployWakeReason, GitHubWebhookEvent, GitHubWebhookSignal};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    sync::Notify,
    time::{self, Instant, Interval, MissedTickBehavior},
};
use uuid::Uuid;

use super::{db_err, instances as ops, production};
use crate::{
    AppState,
    db::{
        self,
        activities::{self as adb, NewActivity},
        deployments::{self as ddb, Deployment, kind, origin},
        instances::{self as idb, Instance},
        projects::{self as pdb, Project},
    },
    release_alerts::{self, Alert, AlertKind},
    source::{self, Gate, SourceError},
};

/// The second of each minute the tick runs at (Orbit's `30 * * * * *`).
pub const TICK_SECOND: u32 = 30;
const RETRY_MINUTES: [i64; 2] = [10, 20];
const CAPACITY_RETRY_MINUTES: i64 = 10;
/// Failures before the deploy steps ran that block a commit.
const ATTEMPTS: usize = 3;

/// How long a failed `merge_check` waits before being rechecked (Orbit `docs/reference/deployments.md`).
const GATE_RECHECK_MINUTES: i64 = 5;
/// How long a commit waits before raising `instance_deploy_stalled` (Orbit `policy.ts`).
const STALL_MINUTES: i64 = 30;

/// Internal bookkeeping stored under `"_internal"` inside `instances.auto_deploy_state` and stripped from API views.
const INTERNAL_KEY: &str = "_internal";

/// A failed gate can be reused only for the same branch, head, live commit, check and block set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct GateCache {
    key: String,
    recheck_at: DateTime<Utc>,
}

/// Tracks how long a commit has waited to deploy so a 30-minute stall alerts once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StallState {
    sha: String,
    since: DateTime<Utc>,
    alerted: bool,
}

/// Deduplication marks so each release alert kind fires once per commit/pause/stall window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct AlertMarks {
    #[serde(default)]
    instance_deploy_failed: Option<String>,
    #[serde(default)]
    instance_deploy_paused: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct InternalState {
    #[serde(default)]
    gate: Option<GateCache>,
    #[serde(default)]
    stall: Option<StallState>,
    #[serde(default)]
    alerts: AlertMarks,
}

impl InternalState {
    fn from_state(state: Option<&Value>) -> Self {
        state
            .and_then(|s| s.get(INTERNAL_KEY))
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }
}

/// Whether a transition to `result` writes an `auto_deploy.<result>` Activity entry (Orbit `AutomaticDeployResult::isNotable`).
fn is_notable(result: &str) -> bool {
    !matches!(result, "up_to_date" | "deploying" | "gate_pending")
}

/// Whether `result` counts toward the 30-minute stalled-commit alert (Orbit `policy.ts`).
fn counts_as_waiting(result: &str, commit: Option<&str>, holder_kind: Option<&str>) -> bool {
    commit.is_some()
        && matches!(
            result,
            "started" | "deploying" | "busy" | "backing_off" | "gate_pending" | "failed"
        )
        && !(result == "busy" && holder_kind == Some(production::ROLLBACK))
}

/// Returns the public view of `auto_deploy_state` without internal cache/dedup fields.
pub fn public_state(mut v: Value) -> Value {
    if let Value::Object(map) = &mut v {
        map.remove(INTERNAL_KEY);
    }
    v
}

/// Why automatic deployment is paused: the manual run after it last resumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pause {
    pub reason: &'static str,
    pub deployment_id: i64,
    pub commit: Option<String>,
    pub paused_at: DateTime<Utc>,
}

impl Pause {
    pub fn to_json(&self) -> Value {
        json!({"reason": self.reason, "deployment_id": self.deployment_id, "commit": self.commit,
            "paused_at": self.paused_at})
    }
}

/// What the history says about the policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct History {
    pub pause: Option<Pause>,
    /// Commits that never deploy automatically again.
    pub blocked: BTreeSet<String>,
    /// Commits whose next automatic attempt waits until then.
    pub retry_at: Vec<(String, DateTime<Utc>)>,
}

impl History {
    fn retry_due(&self, commit: &str, now: DateTime<Utc>) -> bool {
        self.retry_at
            .iter()
            .all(|(c, at)| c != commit || *at <= now)
    }
}

/// A failure before any deploy step ran: the cause was the node or the network, not the commit.
fn transient(d: &Deployment) -> bool {
    if matches!(
        d.error_code.as_deref(),
        Some("deployment.checkout_dirty" | "deployment.branch_diverged")
    ) {
        return false;
    }
    match d.failed_step.as_deref() {
        None => !matches!(
            d.error_code.as_deref(),
            Some(
                "deployment.cancelled"
                    | "deployment.commit_not_on_branch"
                    | "deployment.selection_invalid"
                    | "deployment.step_failed"
                    | "deployment.not_ready"
                    | "deployment.switch_failed"
            )
        ),
        Some("recover" | "capacity" | "source") => true,
        Some("build") => d.error_code.as_deref() != Some("deployment.step_failed"),
        Some(_) => false,
    }
}

/// Reads the policy's memory from the Instance's rows (oldest first), after `resumed_after`.
pub fn history(rows: &[Deployment], resumed_after: i64) -> History {
    let mut h = History::default();
    let mut attempts: Vec<(String, usize)> = Vec::new();
    for d in rows {
        if d.kind == kind::ROLLBACK
            && let Some(from) = &d.from_commit
            && d.commit.as_ref() != Some(from)
        {
            h.blocked.insert(from.clone());
        }
        if d.id <= resumed_after {
            continue;
        }
        if d.kind == kind::ROLLBACK || d.origin == origin::MANUAL {
            h.pause = Some(Pause {
                reason: if d.kind == kind::ROLLBACK {
                    "rollback"
                } else {
                    "manual_deploy"
                },
                deployment_id: d.id,
                commit: d.commit.clone(),
                paused_at: d.started_at,
            });
            continue;
        }
        let (Some(commit), Some(finished)) = (&d.commit, d.finished_at) else {
            continue;
        };
        if d.status != ddb::status::FAILED || d.error_code.as_deref() == Some("deployment.paused") {
            continue;
        }
        if d.error_code.as_deref() == Some("deployment.node_capacity") {
            h.retry_at.retain(|(c, _)| c != commit);
            h.retry_at.push((
                commit.clone(),
                finished + Duration::minutes(CAPACITY_RETRY_MINUTES),
            ));
            continue;
        }
        if !transient(d) {
            h.blocked.insert(commit.clone());
            continue;
        }
        let n = match attempts.iter_mut().find(|(c, _)| c == commit) {
            Some((_, n)) => {
                *n += 1;
                *n
            }
            None => {
                attempts.push((commit.clone(), 1));
                1
            }
        };
        h.retry_at.retain(|(c, _)| c != commit);
        if n >= ATTEMPTS {
            h.blocked.insert(commit.clone());
        } else {
            h.retry_at.push((
                commit.clone(),
                finished + Duration::minutes(RETRY_MINUTES[n - 1]),
            ));
        }
    }
    h
}

/// The source facts one tick read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    pub head: String,
    /// With a `merge_check`: the first-parent commits from the head back to live, newest first, with whether each
    /// descends from live and its gate.
    pub candidates: Option<Vec<(String, bool, Gate)>>,
}

/// What a tick decides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Deploy(String),
    /// A result with the commit it is about.
    Rest(&'static str, Option<String>),
}

/// Automatic deployment policy for an Instance whose deployed commit is `live`.
pub fn decide(live: &str, facts: &Facts, h: &History, now: DateTime<Utc>) -> Decision {
    let head = facts.head.clone();
    if head == live {
        return Decision::Rest("up_to_date", Some(head));
    }
    let Some(candidates) = &facts.candidates else {
        if h.blocked.contains(&head) {
            return Decision::Rest("commit_failed", Some(head));
        }
        if !h.retry_due(&head, now) {
            return Decision::Rest("backing_off", Some(head));
        }
        return Decision::Deploy(head);
    };
    let mut head_gate = None;
    for (sha, descends, gate) in candidates {
        if *sha == head {
            head_gate = Some(*gate);
        }
        if !descends || h.blocked.contains(sha) || *gate != Gate::Passed {
            continue;
        }
        if !h.retry_due(sha, now) {
            return Decision::Rest("backing_off", Some(sha.clone()));
        }
        return Decision::Deploy(sha.clone());
    }
    let head_eligible = candidates
        .iter()
        .any(|(sha, descends, _)| *sha == head && *descends && !h.blocked.contains(sha));
    match head_gate {
        _ if !head_eligible => Decision::Rest("no_green_commit", Some(head)),
        Some(Gate::Pending) => Decision::Rest("gate_pending", Some(head)),
        Some(Gate::Failed) => Decision::Rest("gate_failed", Some(head)),
        _ => Decision::Rest("no_green_commit", Some(head)),
    }
}

/// Why new copies of a Project's default wait for its seed: its newest refresh failed (the previous seed stays, and the
/// failure is surfaced until a deploy of the default succeeds, whether or not automatic deployment is on), or, while
/// automatic deployment is on and not paused, the seed is behind a commit the policy is deploying or waiting to deploy.
/// `None` lets copies start from the current seed. `rows` are the default's deployments in any order.
pub fn seed_wait(default: &Instance, rows: &[Deployment]) -> Option<(&'static str, Value)> {
    if !default.is_default() {
        return None;
    }
    let newest = rows
        .iter()
        .filter(|d| {
            d.kind == kind::DEPLOY
                && d.status != ddb::status::RUNNING
                && d.error_code.as_deref() != Some("deployment.paused")
        })
        .max_by_key(|d| d.id);
    if let Some(d) = newest.filter(|d| d.status == ddb::status::FAILED) {
        return Some((
            "refresh_failed",
            json!({"deployment_id": d.id, "commit": d.commit, "failed_step": d.failed_step,
                "error_code": d.error_code}),
        ));
    }
    if !default.auto_deploy.enabled {
        return None;
    }
    let mut ordered: Vec<Deployment> = rows.to_vec();
    ordered.sort_by_key(|d| d.id);
    if history(&ordered, default.auto_deploy.resumed_after)
        .pause
        .is_some()
    {
        return None;
    }
    let last = default.auto_deploy.state.as_ref()?;
    let commit = last["commit"].as_str();
    let behind = match last["result"].as_str()? {
        // Until the tick after the deploy ends has read the branch again, a newer merge may be waiting.
        "started" | "deploying" => true,
        "busy" => commit.is_some_and(|c| Some(c) != default.seed_commit.as_deref()),
        _ => false,
    };
    behind.then(|| ("catching_up", json!({"commit": commit})))
}

/// The Instance's history rows, oldest first.
async fn rows(instance_id: i64) -> Result<Vec<Deployment>, String> {
    let mut rows = ddb::for_instance(instance_id).await.map_err(db_err)?;
    rows.sort_by_key(|d| d.id);
    Ok(rows)
}

/// Reads the policy history and the blocks that outlive the displayed history.
async fn memory(i: &Instance, rows: &[Deployment]) -> db::Result<History> {
    let mut history = history(rows, i.auto_deploy.resumed_after);
    history.blocked.extend(ddb::rollback_blocks(i.id).await?);
    Ok(history)
}

/// Shared context for one automatic-deployment tick on an Instance.
struct TickCtx<'a> {
    state: &'a AppState,
    instance: &'a Instance,
    project: &'a Project,
    now: DateTime<Utc>,
    webhook_configured: bool,
}

/// Reads the same branch history and checks the public source endpoints expose.
async fn gated_facts(
    state: &AppState,
    p: &Project,
    branch: &str,
    live: &str,
    gate: &str,
    blocked: &BTreeSet<String>,
) -> Result<Facts, SourceError> {
    let walked = source::commits(state, p, branch, live).await?;
    let mut candidates = Vec::with_capacity(walked.commits.len());
    for c in walked.commits {
        let outcome = if c.descends && !blocked.contains(&c.sha) {
            Gate::from(source::checks(state, p, &c.sha, gate).await?.state)
        } else {
            Gate::Failed
        };
        candidates.push((c.sha, c.descends, outcome));
    }
    Ok(Facts {
        head: walked.head,
        candidates: Some(candidates),
    })
}

fn result(r: &str, commit: Option<&str>, head: Option<&str>) -> Value {
    json!({"result": r, "commit": commit, "head": head, "error_code": null, "message": null})
}

/// Evaluates whether the newest finished automatic deployment after `resumed_after` failed and needs an alert.
fn failed_deploy_alert(
    i: &Instance,
    p: &Project,
    rows: &[Deployment],
    marks: &mut AlertMarks,
) -> Option<Alert> {
    let last = rows.iter().rev().find(|d| {
        d.id > i.auto_deploy.resumed_after
            && d.origin == origin::AUTOMATIC
            && d.status != ddb::status::RUNNING
            && d.error_code.as_deref() != Some("deployment.paused")
    })?;
    if last.status != ddb::status::FAILED {
        return None;
    }
    let sha = last.commit.as_deref()?;
    if marks.instance_deploy_failed.as_deref() == Some(sha) {
        return None;
    }
    marks.instance_deploy_failed = Some(sha.to_owned());
    let guidance = if transient(last) {
        "Automatic retries follow the deployment retry policy."
    } else {
        "The commit does not deploy automatically again until a new commit or a manual deployment."
    };
    let summary = format!(
        "The automatic deployment {} of Instance {} failed at {}: {}. {guidance}",
        last.id,
        i.id,
        last.failed_step.as_deref().unwrap_or("unknown"),
        last.error_code.as_deref().unwrap_or("unknown"),
    );
    Some(Alert {
        kind: AlertKind::Failed,
        instance_id: i.id,
        node: i.node.clone(),
        repository: release_alerts::repository_name(p),
        sha: sha.to_owned(),
        release_id: Some(format!("deployment-{}", last.id)),
        summary,
    })
}

/// Evaluates whether a pause needs an `instance_deploy_paused` alert (once per pause deployment).
fn paused_alert(i: &Instance, p: &Project, pause: &Pause, marks: &mut AlertMarks) -> Option<Alert> {
    let key = pause.deployment_id.to_string();
    if marks.instance_deploy_paused.as_deref() == Some(&key) {
        return None;
    }
    let sha = pause.commit.as_deref()?;
    marks.instance_deploy_paused = Some(key);
    let label = if pause.reason == "rollback" {
        "Rollback"
    } else {
        "Manual deployment"
    };
    let summary = format!(
        "{label} {} of Instance {} paused automatic deployment. Enable automatic deployment on Instance {} to resume.",
        pause.deployment_id, i.id, i.id,
    );
    Some(Alert {
        kind: AlertKind::Paused,
        instance_id: i.id,
        node: i.node.clone(),
        repository: release_alerts::repository_name(p),
        sha: sha.to_owned(),
        release_id: Some(format!("deployment-{}", pause.deployment_id)),
        summary,
    })
}

/// Updates stall tracking and returns an `instance_deploy_stalled` alert once after 30 minutes.
fn update_stall(
    ctx: &TickCtx<'_>,
    internal: &mut InternalState,
    res_str: &str,
    commit: Option<&str>,
    error_code: Option<&str>,
    holder_kind: Option<&str>,
) -> Option<Alert> {
    if !counts_as_waiting(res_str, commit, holder_kind) {
        internal.stall = None;
        return None;
    }
    let sha = commit?;
    match &mut internal.stall {
        Some(stall) if stall.sha == sha => {
            if !stall.alerted && ctx.now - stall.since >= Duration::minutes(STALL_MINUTES) {
                stall.alerted = true;
                let short = sha.get(..12).unwrap_or(sha);
                let err_suffix = error_code.map_or_else(String::new, |c| format!(" {c}"));
                let summary = format!(
                    "Commit {short} of Instance {} has waited to deploy since {}. The last tick: {res_str}{err_suffix}.",
                    ctx.instance.id,
                    stall.since.to_rfc3339(),
                );
                return Some(Alert {
                    kind: AlertKind::Stalled,
                    instance_id: ctx.instance.id,
                    node: ctx.instance.node.clone(),
                    repository: release_alerts::repository_name(ctx.project),
                    sha: sha.to_owned(),
                    release_id: None,
                    summary,
                });
            }
            None
        }
        _ => {
            internal.stall = Some(StallState {
                sha: sha.to_owned(),
                since: ctx.now,
                alerted: false,
            });
            None
        }
    }
}

fn same_policy(a: &Instance, b: &Instance) -> bool {
    a.status == b.status
        && a.auto_deploy.enabled == b.auto_deploy.enabled
        && a.auto_deploy.resumed_after == b.auto_deploy.resumed_after
        && a.auto_deploy.merge_check == b.auto_deploy.merge_check
        && a.deployment_branch() == b.deployment_branch()
        && a.deployed_commit() == b.deployed_commit()
}

async fn store_and_notify(
    ctx: &TickCtx<'_>,
    mut next: Value,
    mut internal: InternalState,
    holder_kind: Option<&str>,
    mut alerts: Vec<Alert>,
) -> Result<(), String> {
    let i = ctx.instance;
    let res_str = next["result"].as_str().unwrap_or_default().to_owned();
    if let Some(stalled) = update_stall(
        ctx,
        &mut internal,
        &res_str,
        next["commit"].as_str(),
        next["error_code"].as_str(),
        holder_kind,
    ) {
        alerts.push(stalled);
    }
    if res_str == "gate_failed"
        && let Some(cache) = &internal.gate
        && cache.recheck_at > ctx.now
    {
        next["gate_recheck_at"] = json!(cache.recheck_at);
    }
    if let Some(stall) = &internal.stall
        && stall.alerted
    {
        next["stalled_since"] = json!(stall.since);
    }
    let prev = i.auto_deploy.state.as_ref().unwrap_or(&Value::Null);
    let same = prev["result"] == next["result"] && prev["commit"] == next["commit"];
    next["since"] = if same && !prev["since"].is_null() {
        prev["since"].clone()
    } else {
        json!(ctx.now)
    };
    next[INTERNAL_KEY] = json!(internal);
    if prev == &next {
        return Ok(());
    }
    let stored = db::transaction(async |_| {
        if !idb::get(i.id).await?.is_some_and(|latest| {
            same_policy(&latest, i) && latest.auto_deploy.state == i.auto_deploy.state
        }) {
            return Ok(false);
        }
        idb::set_auto_deploy_state(
            i.id,
            &next,
            public_state(prev.clone()) != public_state(next.clone()),
        )
        .await?;
        if !same && is_notable(&res_str) {
            record_tick_activity(i, &res_str, &next, ctx.now).await?;
        }
        Ok(true)
    })
    .await
    .map_err(db_err)?;
    if stored {
        for alert in alerts {
            release_alerts::notify(ctx.state, &alert).await;
        }
    }
    Ok(())
}

async fn record_tick_activity(
    i: &Instance,
    res_str: &str,
    next: &Value,
    now: DateTime<Utc>,
) -> db::Result<()> {
    let message = next["message"].as_str().map(orbit_redact::redact_text);
    let properties = crate::redact::sanitize(&json!({
        "instance_id": i.id,
        "result": res_str,
        "commit": next["commit"],
        "head": next["head"],
        "operation_id": next["operation"],
        "error_code": next["error_code"],
        "message": message,
    }));
    let row = NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: format!("auto_deploy.{res_str}"),
        method: "INTERNAL".to_owned(),
        path: format!("/api/v1/instances/{}/auto-deploy", i.id),
        status: if res_str == "failed" {
            "failed"
        } else {
            "succeeded"
        },
        http_status: None,
        error_code: next["error_code"].as_str().map(str::to_owned),
        message,
        caller_ip: None,
        target_node: Some(i.node.clone()),
        target_type: Some("instance".to_owned()),
        target_id: Some(i.id.to_string()),
        operation_id: next["operation"].as_str().map(str::to_owned),
        duration_ms: 0,
        properties,
        created_at: now,
        caller_node: None,
    };
    adb::insert(&row).await?;
    Ok(())
}

/// Evaluates one Instance at a supplied time so the cooldown and stall window are deterministic.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn tick_one_at(state: &AppState, i: &Instance, now: DateTime<Utc>) -> Result<(), String> {
    evaluate_instance(state, i, now, false, false).await
}

async fn evaluate_instance(
    state: &AppState,
    i: &Instance,
    now: DateTime<Utc>,
    webhook_configured: bool,
    invalidate_gate: bool,
) -> Result<(), String> {
    if !i.auto_deploy.enabled || !i.supports_deploy() || i.status != idb::status::ACTIVE {
        return Ok(());
    }
    let p = pdb::get_project_by_id(i.project_id)
        .await
        .map_err(db_err)?
        .ok_or("the Instance's Project is gone")?;
    let ctx = TickCtx {
        state,
        instance: i,
        project: &p,
        now,
        webhook_configured,
    };
    let all_rows = rows(i.id).await?;
    let history = memory(i, &all_rows).await.map_err(db_err)?;
    let mut internal = InternalState::from_state(i.auto_deploy.state.as_ref());
    if invalidate_gate {
        internal.gate = None;
    }
    let mut alerts = Vec::new();
    if let Some(alert) = failed_deploy_alert(i, &p, &all_rows, &mut internal.alerts) {
        alerts.push(alert);
    }
    let (next, holder_kind) = if let Some(pause) = &history.pause {
        internal.gate = None;
        if let Some(alert) = paused_alert(i, &p, pause, &mut internal.alerts) {
            alerts.push(alert);
        }
        let mut next = result("paused", pause.commit.as_deref(), None);
        next["pause"] = pause.to_json();
        (next, None)
    } else if let Some(live) = i.deployed_commit() {
        if let Some(id) =
            state
                .locks
                .operation_holding(&ops::instance_key(i.id), &ops::busy_kinds(), None)
            && let Some(holder) = db::get_operation(id)
                .await
                .map_err(db_err)?
                .filter(|op| op.status.is_open())
        {
            let commit = ddb::commit_of(&id.to_string()).await.map_err(db_err)?;
            let automatic = holder.input["origin"] == ops::automatic_deploy_origin(i);
            let name = if automatic { "deploying" } else { "busy" };
            let commit = commit
                .as_deref()
                .or_else(|| holder.input["commit"].as_str());
            (result(name, commit, None), Some(holder.kind))
        } else {
            let next = evaluate(&ctx, live, &history, &mut internal.gate).await;
            (next, None)
        }
    } else {
        internal.gate = None;
        (result("not_deployed", None, None), None)
    };
    store_and_notify(&ctx, next, internal, holder_kind.as_deref(), alerts).await
}

async fn evaluate(
    ctx: &TickCtx<'_>,
    live: &str,
    history: &History,
    cache: &mut Option<GateCache>,
) -> Value {
    let i = ctx.instance;
    let Some(branch) = i.deployment_branch() else {
        return failure(
            "deployment.branch_required",
            "the Instance has no deployment branch",
            None,
            None,
        );
    };
    let head = match crate::github::retry_webhook_read(
        || source::head(ctx.state, ctx.project, branch),
        |_| ctx.webhook_configured,
    )
    .await
    {
        Ok(head) => head,
        Err(e) => return failure(e.code(), &e.to_string(), None, None),
    };
    let (head, decision) = if let Some(gate) = i
        .auto_deploy
        .merge_check
        .as_deref()
        .filter(|_| head != live)
    {
        let key = |head: &str| json!([branch, head, live, gate, history.blocked]).to_string();
        let cached = cache.take().filter(|c| c.key == key(&head));
        if cached.as_ref().is_some_and(|c| ctx.now < c.recheck_at) {
            *cache = cached;
            return result("gate_failed", Some(&head), Some(&head));
        }
        let facts = match crate::github::retry_webhook_read(
            || gated_facts(ctx.state, ctx.project, branch, live, gate, &history.blocked),
            |error| ctx.webhook_configured && matches!(error, SourceError::GateUnavailable(_)),
        )
        .await
        {
            Ok(facts) => facts,
            Err(e) => return failure(e.code(), &e.to_string(), Some(&head), Some(&head)),
        };
        let decision = decide(live, &facts, history, ctx.now);
        if matches!(decision, Decision::Rest("gate_failed", _)) {
            let key = key(&facts.head);
            // A failed check gets one deadline recheck in webhook mode. Retain the consumed
            // deadline for the same failure so it cannot turn into a recurring GitHub poll.
            *cache = Some(
                cached
                    .filter(|c| ctx.webhook_configured && c.key == key)
                    .unwrap_or_else(|| GateCache {
                        key,
                        recheck_at: ctx.now + Duration::minutes(GATE_RECHECK_MINUTES),
                    }),
            );
        }
        (facts.head, decision)
    } else {
        *cache = None;
        let facts = Facts {
            head,
            candidates: None,
        };
        let decision = decide(live, &facts, history, ctx.now);
        (facts.head, decision)
    };
    match decision {
        Decision::Rest(r, commit) => result(r, commit.as_deref(), Some(&head)),
        Decision::Deploy(commit) => match admit_checked(ctx.state, i, &commit, ctx.now).await {
            Ok(op) => {
                let mut next = result("started", Some(&commit), Some(&head));
                next["operation"] = json!(op.id);
                next
            }
            Err(("operation.target_busy", _)) => result("busy", Some(&commit), Some(&head)),
            Err((code, message)) => failure(code, &message, Some(&commit), Some(&head)),
        },
    }
}

fn failure(code: &str, message: &str, commit: Option<&str>, head: Option<&str>) -> Value {
    let mut next = result("failed", commit, head);
    next["error_code"] = json!(code);
    next["message"] = json!(orbit_redact::redact_text(message));
    next
}

/// Admits an automatic deploy of `commit` under the Instance's row: still on, unpaused, not blocked and free, as Orbit's
/// admission rechecks after the tick's read.
async fn admit_checked(
    state: &AppState,
    snapshot: &Instance,
    commit: &str,
    now: DateTime<Utc>,
) -> Result<db::Operation, (&'static str, String)> {
    let id = snapshot.id;
    let internal = |e: laravel::Error| ("internal", db_err(e));
    let checked = crate::db::transaction(async |_| {
        let Some(i) = idb::get(id).await? else {
            return Ok(Err((
                "deployment.paused",
                "the Instance is gone".to_owned(),
            )));
        };
        if !i.auto_deploy.enabled || !i.supports_deploy() || i.status != idb::status::ACTIVE {
            return Ok(Err((
                "deployment.paused",
                "automatic deployment is off".to_owned(),
            )));
        }
        let rows = {
            let mut r = ddb::for_instance(id).await?;
            r.sort_by_key(|d| d.id);
            r
        };
        let h = memory(&i, &rows).await?;
        if h.pause.is_some() {
            return Ok(Err((
                "deployment.paused",
                "a manual deploy or rollback paused automatic deployment".to_owned(),
            )));
        }
        if h.blocked.contains(commit) {
            return Ok(Err((
                "deployment.commit_blocked",
                format!("{commit} is blocked"),
            )));
        }
        if state
            .locks
            .held_by(&ops::instance_key(id), &ops::busy_kinds())
            || ops::seed_held(state, id)
        {
            return Ok(Err((
                "operation.target_busy",
                format!("instance {id} is busy"),
            )));
        }
        if !same_policy(snapshot, &i) || !h.retry_due(commit, now) {
            return Ok(Err((
                "deployment.policy_changed",
                "deployment evidence is no longer current".into(),
            )));
        }
        if i.is_default() && db::has_running_node_operation(&i.node).await? {
            return Ok(Err((
                "operation.target_busy",
                format!("node {} is busy", i.node),
            )));
        }
        let deploy_origin = ops::automatic_deploy_origin(&i);
        let op = ops::record_deploy(&i, Some(commit), deploy_origin).await?;
        Ok(Ok((op, deploy_origin)))
    })
    .await
    .map_err(internal)??;
    let (op, deploy_origin) = checked;
    let commit = commit.to_owned();
    super::run(state, op.clone(), move |s| {
        ops::deploy(s, id, Some(commit), deploy_origin.to_owned())
    });
    Ok(op)
}

#[cfg(any(test, feature = "test-fixtures"))]
pub async fn admit(
    state: &AppState,
    id: i64,
    commit: &str,
) -> Result<db::Operation, (&'static str, String)> {
    let i = idb::get(id)
        .await
        .map_err(|e| ("internal", db_err(e)))?
        .ok_or(("deployment.paused", "the Instance is gone".into()))?;
    admit_checked(state, &i, commit, Utc::now()).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum WakeInstance {
    IfBusy,
    Evaluate,
    ResetGate,
}

#[derive(Default)]
struct Pending {
    all: bool,
    instances: BTreeMap<i64, WakeInstance>,
}

impl Pending {
    fn add(&mut self, id: i64, reason: WakeInstance) {
        let pending = self.instances.entry(id).or_insert(reason);
        *pending = (*pending).max(reason);
    }

    fn target(&self, i: &Instance) -> Option<WakeInstance> {
        match self.instances.get(&i.id).copied() {
            Some(WakeInstance::IfBusy) | None if self.all => Some(WakeInstance::Evaluate),
            Some(WakeInstance::IfBusy) => i.auto_deploy.state.as_ref().and_then(|last| {
                (last["result"] == "busy" || last["error_code"] == "operation.target_busy")
                    .then_some(WakeInstance::Evaluate)
            }),
            target => target,
        }
    }
}

/// Coalesces wakeups while the worker is evaluating Instances.
#[derive(Default)]
pub struct AutoDeployWake {
    notify: Notify,
    pending: Mutex<Pending>,
}

impl AutoDeployWake {
    pub fn all(&self) {
        self.pending.lock().expect("auto-deploy wake").all = true;
        self.notify.notify_one();
    }

    pub fn instance(&self, id: i64, reason: AutoDeployWakeReason) {
        let reason = match reason {
            AutoDeployWakeReason::PolicyChanged => WakeInstance::ResetGate,
            AutoDeployWakeReason::DeploymentFinished => WakeInstance::Evaluate,
            AutoDeployWakeReason::OperationFinished => WakeInstance::IfBusy,
        };
        self.pending
            .lock()
            .expect("auto-deploy wake")
            .add(id, reason);
        self.notify.notify_one();
    }

    fn take(&self) -> Pending {
        std::mem::take(&mut *self.pending.lock().expect("auto-deploy wake"))
    }

    #[cfg(any(test, feature = "test-fixtures"))]
    pub async fn run_notified(&self, state: &AppState) -> bool {
        if futures::poll!(std::pin::pin!(self.notify.notified())).is_pending() {
            return false;
        }
        let targets = self.take();
        let configured = db::github::webhook_events_ready(db::github::AUTO_DEPLOY_EVENTS)
            .await
            .expect("test webhook mode");
        evaluate_targets(state, &targets, configured).await;
        true
    }

    /// Selects targets from committed local state. Source reads and admission happen in the worker.
    pub async fn webhook(&self, signal: &GitHubWebhookSignal) -> db::Result<bool> {
        use GitHubWebhookEvent as Event;
        if matches!(signal.event, Event::Release { .. }) {
            return Ok(false);
        }
        let projects =
            pdb::github_app_projects(&format!("github.com/{}", signal.repository)).await?;
        if projects.is_empty() {
            return Ok(false);
        }
        let targets: Vec<_> = idb::auto_deploying()
            .await?
            .into_iter()
            .filter(|i| projects.contains(&i.project_id))
            .filter_map(|i| {
                let gate = i.auto_deploy.merge_check.as_deref();
                let reset = match &signal.event {
                    Event::Push { branch, .. } if i.deployment_branch() != Some(branch) => {
                        return None;
                    }
                    Event::CheckSuite { .. } => gate.is_some(),
                    Event::CheckRun { name, .. } => gate == Some(name),
                    Event::Status { context, state, .. } => {
                        gate == Some(context)
                            && matches!(state.as_str(), "success" | "failure" | "error")
                    }
                    _ => false,
                };
                Some((
                    i.id,
                    if reset {
                        WakeInstance::ResetGate
                    } else {
                        WakeInstance::Evaluate
                    },
                ))
            })
            .collect();
        if targets.is_empty() {
            return Ok(false);
        }
        {
            let mut pending = self.pending.lock().expect("auto-deploy wake");
            for (id, reason) in targets {
                pending.add(id, reason);
            }
        }
        self.notify.notify_one();
        Ok(true)
    }
}

fn next_instance_deadline(
    last: &Value,
    internal: &InternalState,
    history: &History,
    checked_at: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let gate = internal
        .gate
        .as_ref()
        .filter(|_| last["result"] == "gate_failed");
    let retry = history
        .retry_at
        .iter()
        .find(|(sha, _)| last["result"] == "backing_off" && last["commit"] == sha.as_str());
    let stall = internal.stall.as_ref().filter(|s| !s.alerted);
    [
        gate.map(|g| g.recheck_at),
        retry.map(|(_, at)| *at),
        stall.map(|s| s.since + Duration::minutes(STALL_MINUTES)),
    ]
    .into_iter()
    .flatten()
    .filter(|at| *at > checked_at)
    .min()
}

async fn deadlines(checked_at: DateTime<Utc>) -> db::Result<Vec<(i64, DateTime<Utc>)>> {
    let mut deadlines = Vec::new();
    for i in idb::auto_deploying().await? {
        let Some(last) = &i.auto_deploy.state else {
            continue;
        };
        let internal = InternalState::from_state(Some(last));
        let history = if last["result"] == "backing_off" {
            let rows = rows(i.id).await.map_err(laravel::Error::msg)?;
            history(&rows, i.auto_deploy.resumed_after)
        } else {
            History::default()
        };
        if let Some(at) = next_instance_deadline(last, &internal, &history, checked_at) {
            deadlines.push((i.id, at));
        }
    }
    Ok(deadlines)
}

fn next_deadline(deadlines: &[(i64, DateTime<Utc>)]) -> Option<DateTime<Utc>> {
    deadlines.iter().map(|(_, at)| *at).min()
}

fn fallback_timer(now: DateTime<Utc>) -> Interval {
    let boundary = now
        .with_second(TICK_SECOND)
        .and_then(|t| t.with_nanosecond(0))
        .expect("valid tick second");
    let next = if boundary < now {
        boundary + Duration::minutes(1)
    } else {
        boundary
    };
    let mut timer = time::interval_at(
        Instant::now() + (next - now).to_std().unwrap_or_default(),
        std::time::Duration::from_secs(60),
    );
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    timer
}

async fn wait_for_timer(fallback: Option<&mut Interval>, deadline: Option<DateTime<Utc>>) {
    if let Some(timer) = fallback {
        timer.tick().await;
    } else if let Some(at) = deadline {
        time::sleep_until(Instant::now() + (at - Utc::now()).to_std().unwrap_or_default()).await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// Starts default `id`'s manual deploy queued behind copies once no copy holds its seed. The claim moves it from
/// `queued` to `running` once, so a second wake never starts it twice.
pub async fn start_seed_waiting_deploy(state: &AppState, id: i64) -> Result<(), String> {
    if ops::seed_held(state, id) {
        return Ok(());
    }
    let Some(mut op) = db::queued_deploy(id).await.map_err(db_err)? else {
        return Ok(());
    };
    if !ops::waits_for_seed(&op) || !db::claim_operation(op.id).await.map_err(db_err)? {
        return Ok(());
    }
    op.status = db::Status::Running;
    let commit = op.input["commit"].as_str().map(str::to_owned);
    let origin = op.input["origin"]
        .as_str()
        .unwrap_or(ddb::origin::MANUAL)
        .to_owned();
    super::run(state, op, move |s| ops::deploy(s, id, commit, origin));
    Ok(())
}

async fn start_seed_waiting_deploys(state: &AppState, targets: &Pending) {
    let ids = if targets.all {
        match db::seed_waiting_deploys().await {
            Ok(ids) => ids,
            Err(err) => {
                tracing::error!(%err, "auto-deploy: list deploys queued behind copies");
                return;
            }
        }
    } else {
        targets.instances.keys().copied().collect()
    };
    for id in ids {
        if let Err(err) = start_seed_waiting_deploy(state, id).await {
            tracing::warn!(instance = id, %err, "auto-deploy: start a deploy queued behind copies");
        }
    }
}

async fn evaluate_targets(state: &AppState, targets: &Pending, webhook_configured: bool) {
    if !targets.all && targets.instances.is_empty() {
        return;
    }
    start_seed_waiting_deploys(state, targets).await;
    match idb::auto_deploying().await {
        Ok(instances) => {
            for i in instances {
                if let Some(reason) = targets.target(&i)
                    && let Err(err) = evaluate_instance(
                        state,
                        &i,
                        Utc::now(),
                        webhook_configured,
                        reason == WakeInstance::ResetGate,
                    )
                    .await
                {
                    tracing::warn!(instance = i.id, %err, "auto-deploy tick");
                }
            }
        }
        Err(err) => tracing::error!(%err, "auto-deploy: list Instances"),
    }
}

/// Checks once at startup, then waits for signals or the next due policy deadline.
pub async fn run(state: AppState, wake: &AutoDeployWake) {
    let mut fallback = None;

    let mut targets = Pending {
        all: true,
        ..Pending::default()
    };
    loop {
        let checked_at = Utc::now();
        let webhook_configured =
            match db::github::webhook_events_ready(db::github::AUTO_DEPLOY_EVENTS).await {
                Ok(configured) => configured,
                Err(_) => {
                    tracing::error!("auto-deploy: read GitHub webhook mode");
                    false
                }
            };
        if webhook_configured {
            fallback = None;
        } else {
            fallback.get_or_insert_with(|| fallback_timer(checked_at));
        }

        evaluate_targets(&state, &targets, webhook_configured).await;

        let deadlines = if webhook_configured {
            deadlines(checked_at).await.unwrap_or_else(|err| {
                tracing::error!(%err, "auto-deploy: read policy deadlines");
                Vec::new()
            })
        } else {
            Vec::new()
        };
        let timer_fired = tokio::select! {
            () = wake.notify.notified() => false,
            () = wait_for_timer(fallback.as_mut(), next_deadline(&deadlines)) => true,
        };
        targets = wake.take();
        targets.all |= timer_fired && fallback.is_some();
        let now = Utc::now();
        for (id, deadline) in deadlines {
            if deadline <= now {
                targets.add(id, WakeInstance::Evaluate);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(n: u8) -> String {
        format!("{n:0>40}")
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_deployment_source_walk_reuses_one_installation_and_two_scoped_tokens() {
        use laravel::http::client;

        use orbit_gateway_test_support::github::{TEST_KEY, store_app};

        store_app(TEST_KEY).await;
        let project = Project {
            id: 1,
            name: "shop".into(),
            slug: "shop".into(),
            code: "SHO".into(),
            kind: "laravel-app".into(),
            repository_url: Some("https://github.com/a/shop".into()),
            repository_identity: Some("github.com/a/shop".into()),
            source_access: "github_app".into(),
            default_branch: Some("main".into()),
            root: None,
            node: None,
            instructions: None,
            mail: orbit_proto::DevelopmentMail::default(),
            php_version: Some("8.5".into()),
            bun_version: None,
            icon: None,
            icon_revision: 0,
            external_domains: Vec::new(),
            egress_allow_domains: Vec::new(),
            app_bundle_ids: Vec::new(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let rows: Vec<Value> = (1..=21u8)
            .rev()
            .map(|n| {
                let parents = if n == 1 {
                    json!([])
                } else {
                    json!([{"sha": sha(n - 1)}])
                };
                json!({"sha": sha(n), "parents": parents})
            })
            .collect();
        let minted = |tok: &str, perm: &str| {
            json!({
                "token": tok,
                "expires_at": (Utc::now() + chrono::TimeDelta::minutes(59)).to_rfc3339(),
                "permissions": {perm: "read", "metadata": "read"},
            })
        };
        let mut state = AppState::offline().await;
        state.github_api = "https://api.github.test".into();
        let http = client::fake()
            .with(
                "api.github.test/repos/a/shop/installation",
                client::sequence()
                    .push(json!({"id": 8}))
                    .push(client::response().status(500)),
            )
            .with(
                "api.github.test/app/installations/8/access_tokens",
                client::sequence()
                    .push(minted("ghs_contents", "contents"))
                    .push(minted("ghs_checks", "checks"))
                    .push(client::response().status(500)),
            )
            .with("api.github.test/repos/a/shop/commits?*", json!(rows))
            .with(
                "api.github.test/repos/a/shop/compare/*",
                json!({"status": "ahead"}),
            )
            .with(
                "api.github.test/repos/a/shop/commits/*/check-runs?*",
                json!({"total_count": 0, "check_runs": []}),
            )
            .prevent_stray_requests();

        let first = gated_facts(&state, &project, "main", &sha(1), "CI", &BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(first.head, sha(21));
        assert_eq!(
            first.candidates.as_ref().unwrap().len(),
            crate::github::repository::CANDIDATES
        );
        http.assert_sent(|r| {
            r.url().contains("/compare/")
                && r.header("authorization") == Some("Bearer ghs_contents")
        });
        http.assert_sent(|r| {
            r.url().contains("/check-runs?")
                && r.header("authorization") == Some("Bearer ghs_checks")
        });

        let second = gated_facts(&state, &project, "main", &sha(1), "CI", &BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(
            second.candidates.as_ref().unwrap().len(),
            crate::github::repository::CANDIDATES
        );
        let jwt_requests = http
            .recorded()
            .iter()
            .filter(|(request, _)| {
                request.url().ends_with("/installation")
                    || request.url().ends_with("/access_tokens")
            })
            .count();
        assert_eq!(jwt_requests, 3);
    }

    fn row(id: i64, kind_: &str, origin_: &str, commit: u8, from: u8, status: &str) -> Deployment {
        let t = Utc::now() - Duration::minutes(60 - id);
        Deployment {
            id,
            instance_id: 1,
            operation: format!("op-{id}"),
            kind: kind_.into(),
            origin: origin_.into(),
            branch: Some("main".into()),
            commit: Some(sha(commit)),
            from_commit: Some(sha(from)),
            status: status.into(),
            failed_step: None,
            error_code: None,
            selected_release: None,
            events: json!([]),
            best_effort_steps: None,
            started_at: t,
            finished_at: Some(t),
        }
    }

    fn failed(id: i64, commit: u8, step: Option<&str>, code: &str) -> Deployment {
        let mut d = row(
            id,
            kind::DEPLOY,
            origin::AUTOMATIC,
            commit,
            1,
            ddb::status::FAILED,
        );
        d.failed_step = step.map(str::to_owned);
        d.error_code = Some(code.into());
        d
    }

    #[test]
    fn checkout_refusals_block_the_commit_without_backoff() {
        let rows = [
            failed(1, 2, None, "deployment.checkout_dirty"),
            failed(2, 3, Some("probe"), "deployment.branch_diverged"),
        ];
        let policy = history(&rows, 0);
        assert_eq!(policy.blocked, BTreeSet::from([sha(2), sha(3)]));
        assert!(policy.retry_at.is_empty());
        assert!(policy.pause.is_none());
    }

    #[test]
    fn deadlines_follow_the_current_commit_and_use_exact_policy_times() {
        let now = Utc::now();
        let mut internal = InternalState {
            gate: Some(GateCache {
                key: "gate".into(),
                recheck_at: now + Duration::minutes(5),
            }),
            stall: Some(StallState {
                sha: sha(5),
                since: now,
                alerted: false,
            }),
            ..Default::default()
        };
        let mut failure = failed(1, 5, Some("source"), "git.fetch_failed");
        failure.finished_at = Some(now);
        let last = json!({"result": "backing_off", "commit": sha(5)});
        let first = history(&[failure.clone()], 0);
        let retry = next_instance_deadline(&last, &internal, &first, now).unwrap();
        assert_eq!(retry, now + Duration::minutes(10));

        failure.id += 1;
        let first_row = failed(1, 5, None, "git.fetch_failed");
        let second = history(&[first_row, failure], 0);
        assert_eq!(
            next_instance_deadline(&last, &internal, &second, now),
            Some(now + Duration::minutes(20))
        );
        let gate =
            next_instance_deadline(&json!({"result": "gate_failed"}), &internal, &first, now)
                .unwrap();
        let stalled =
            next_instance_deadline(&json!({"result": "gate_pending"}), &internal, &first, now)
                .unwrap();
        assert_eq!(gate, now + Duration::minutes(5));
        assert_eq!(stalled, now + Duration::minutes(30));
        assert_eq!(
            next_deadline(&[(1, stalled), (2, retry), (3, gate)]),
            Some(gate)
        );
        assert_eq!(
            next_instance_deadline(&json!({"result": "gate_failed"}), &internal, &first, gate),
            Some(stalled)
        );

        internal.stall.as_mut().unwrap().alerted = true;
        assert_eq!(
            next_instance_deadline(&json!({"result": "up_to_date"}), &internal, &second, now),
            None
        );
        assert_eq!(next_deadline(&[]), None);
    }

    #[tokio::test(start_paused = true)]
    async fn timer_waits_for_second_thirty_only_in_fallback_mode() {
        let now = Utc::now()
            .with_second(29)
            .unwrap()
            .with_nanosecond(0)
            .unwrap();
        let mut timer = fallback_timer(now);
        let start = Instant::now();
        wait_for_timer(Some(&mut timer), None).await;
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(1));
        wait_for_timer(Some(&mut timer), None).await;
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(61));
        let mut idle = std::pin::pin!(wait_for_timer(None, None));
        time::advance(std::time::Duration::from_secs(600)).await;
        assert!(futures::poll!(&mut idle).is_pending());
    }

    #[test]
    fn a_manual_run_after_the_resume_pauses_and_a_rollback_blocks_the_rolled_away_commit() {
        let rows = vec![
            row(1, kind::DEPLOY, origin::MANUAL, 2, 1, "succeeded"),
            row(2, kind::ROLLBACK, origin::MANUAL, 1, 2, "succeeded"),
        ];
        let h = history(&rows, 0);
        assert_eq!(h.pause.as_ref().unwrap().reason, "rollback");
        assert!(h.blocked.contains(&sha(2)));
        // Enabling again resumes after the rollback; its block stays.
        let h = history(&rows, 2);
        assert!(h.pause.is_none());
        assert!(h.blocked.contains(&sha(2)));
        assert!(history(&rows[..1], 0).pause.is_some());
        assert!(history(&rows[..1], 1).pause.is_none());
    }

    #[test]
    fn early_failures_back_off_ten_then_twenty_minutes_and_the_third_blocks() {
        let one = vec![failed(1, 5, Some("build"), "git.fetch_failed")];
        let h = history(&one, 0);
        assert!(!h.blocked.contains(&sha(5)));
        let at = h.retry_at[0].1;
        assert_eq!(at, one[0].finished_at.unwrap() + Duration::minutes(10));
        assert!(!h.retry_due(&sha(5), at - Duration::seconds(1)) && h.retry_due(&sha(5), at));
        let two = vec![one[0].clone(), failed(2, 5, None, "deployment.failed")];
        let h = history(&two, 0);
        assert_eq!(
            h.retry_at[0].1,
            two[1].finished_at.unwrap() + Duration::minutes(20)
        );
        let three = vec![
            two[0].clone(),
            two[1].clone(),
            failed(3, 5, Some("capacity"), "deployment.failed"),
        ];
        assert!(history(&three, 0).blocked.contains(&sha(5)));
    }

    #[test]
    fn a_failure_in_a_step_or_later_blocks_at_once_and_capacity_never_counts() {
        for (step, code) in [
            (Some("build"), "deployment.step_failed"),
            (Some("ready"), "deployment.not_ready"),
            (Some("public"), "deployment.switch_failed"),
            (None, "deployment.cancelled"),
        ] {
            let h = history(&[failed(1, 5, step, code)], 0);
            assert!(h.blocked.contains(&sha(5)), "{step:?} {code}");
        }
        let cap: Vec<_> = (1..=4)
            .map(|id| failed(id, 5, None, "deployment.node_capacity"))
            .collect();
        let h = history(&cap, 0);
        assert!(!h.blocked.contains(&sha(5)));
        assert_eq!(h.retry_at.len(), 1);
        // Failures before the resume do not count.
        assert!(
            !history(&[failed(1, 5, Some("ready"), "deployment.not_ready")], 1)
                .blocked
                .contains(&sha(5))
        );
    }

    #[test]
    fn without_a_gate_every_new_head_deploys_unless_blocked_or_backing_off() {
        let now = Utc::now();
        let facts = Facts {
            head: sha(3),
            candidates: None,
        };
        let h = History::default();
        assert_eq!(
            decide(&sha(3), &facts, &h, now),
            Decision::Rest("up_to_date", Some(sha(3)))
        );
        assert_eq!(decide(&sha(1), &facts, &h, now), Decision::Deploy(sha(3)));
        let mut blocked = History::default();
        blocked.blocked.insert(sha(3));
        assert_eq!(
            decide(&sha(1), &facts, &blocked, now),
            Decision::Rest("commit_failed", Some(sha(3)))
        );
        let waiting = History {
            retry_at: vec![(sha(3), now + Duration::minutes(5))],
            ..History::default()
        };
        assert_eq!(
            decide(&sha(1), &facts, &waiting, now),
            Decision::Rest("backing_off", Some(sha(3)))
        );
    }

    #[test]
    fn with_a_gate_the_newest_green_descendant_deploys() {
        let now = Utc::now();
        let h = History::default();
        let facts = |c: Vec<(String, bool, Gate)>| Facts {
            head: sha(4),
            candidates: Some(c),
        };
        let f = facts(vec![
            (sha(4), true, Gate::Pending),
            (sha(3), true, Gate::Passed),
            (sha(2), true, Gate::Passed),
        ]);
        assert_eq!(decide(&sha(1), &f, &h, now), Decision::Deploy(sha(3)));
        let f = facts(vec![
            (sha(4), true, Gate::Pending),
            (sha(3), true, Gate::Failed),
        ]);
        assert_eq!(
            decide(&sha(1), &f, &h, now),
            Decision::Rest("gate_pending", Some(sha(4)))
        );
        let f = facts(vec![(sha(4), true, Gate::Failed)]);
        assert_eq!(
            decide(&sha(1), &f, &h, now),
            Decision::Rest("gate_failed", Some(sha(4)))
        );
        // A force push: nothing descends from live.
        let f = facts(vec![(sha(4), false, Gate::Failed)]);
        assert_eq!(
            decide(&sha(1), &f, &h, now),
            Decision::Rest("no_green_commit", Some(sha(4)))
        );
        // The green head is blocked; the older green one deploys.
        let mut blocked = History::default();
        blocked.blocked.insert(sha(4));
        let f = facts(vec![
            (sha(4), true, Gate::Passed),
            (sha(3), true, Gate::Passed),
        ]);
        assert_eq!(decide(&sha(1), &f, &blocked, now), Decision::Deploy(sha(3)));
    }

    fn default_with(enabled: bool, resumed_after: i64, last: Option<Value>) -> Instance {
        let now = Utc::now();
        Instance {
            id: 1,
            project_id: 1,
            node: "dev".into(),
            worker_node: None,
            name: crate::db::instances::DEFAULT.into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            status: idb::status::ACTIVE.into(),
            source_instance_id: None,
            seed_snapshot: Some(format!("seed-{}", sha(1))),
            seed_commit: Some(sha(1)),
            auto_deploy: idb::AutoDeploy {
                enabled,
                merge_check: None,
                resumed_after,
                state: last,
            },
            container: None,
            address: None,
            starting_commit: None,
            environment: serde_json::Map::new(),
            created_at: now,
            updated_at: now,
            kind: "development".into(),
            candidate_instance_id: None,
            release_live: None,
            release_old: None,
            release_artifact: None,
            deployment_branch: None,
            shared_paths: None,
            power: idb::power::AWAKE.into(),
            never_sleep: false,
            metrics: true,
            php_version: None,
            bun_version: None,
            ip: None,
            remote_control: None,
        }
    }

    #[test]
    fn copies_wait_for_a_failed_seed_always_and_a_lagging_one_under_automatic_deployment() {
        let failure = failed(3, 2, Some("steps"), "deployment.step_failed");
        let ok = row(
            4,
            kind::DEPLOY,
            origin::AUTOMATIC,
            2,
            1,
            ddb::status::SUCCEEDED,
        );
        let reason = |i: &Instance, rows: &[Deployment]| seed_wait(i, rows).map(|(r, _)| r);

        // A failed refresh holds copies with automatic deployment off too.
        assert_eq!(
            reason(
                &default_with(false, 0, None),
                std::slice::from_ref(&failure)
            ),
            Some("refresh_failed")
        );
        let (r, details) =
            seed_wait(&default_with(true, 0, None), std::slice::from_ref(&failure)).unwrap();
        assert_eq!(r, "refresh_failed");
        assert_eq!(details["deployment_id"], 3);
        // Rows in any order: the newest finished deploy decides, and a later success clears the failure.
        assert_eq!(
            reason(&default_with(true, 0, None), &[ok.clone(), failure.clone()]),
            None
        );
        // Enabling again (resuming after the failure) does not clear it.
        assert_eq!(
            reason(&default_with(true, 3, None), std::slice::from_ref(&failure)),
            Some("refresh_failed")
        );
        // A superseded run neither fails nor clears the refresh.
        let mut superseded = failed(5, 3, None, "deployment.paused");
        superseded.finished_at = Some(Utc::now());
        assert_eq!(
            reason(&default_with(true, 0, None), &[failure.clone(), superseded]),
            Some("refresh_failed")
        );
        // A running deploy is the lock's to report; the row alone does not decide.
        let mut running = row(
            6,
            kind::DEPLOY,
            origin::AUTOMATIC,
            3,
            2,
            ddb::status::RUNNING,
        );
        running.finished_at = None;
        assert_eq!(
            reason(&default_with(true, 0, None), &[ok.clone(), running]),
            None
        );

        let deploying = Some(json!({"result": "deploying", "commit": sha(2)}));
        assert_eq!(
            reason(
                &default_with(true, 0, deploying.clone()),
                std::slice::from_ref(&ok)
            ),
            Some("catching_up")
        );
        // A manual deploy paused the policy: the seed is the caller's, and nothing is catching up.
        let manual = row(
            7,
            kind::DEPLOY,
            origin::MANUAL,
            2,
            1,
            ddb::status::SUCCEEDED,
        );
        assert_eq!(
            reason(&default_with(true, 0, deploying), &[ok, manual]),
            None
        );
        // Production Instances have no copies.
        let mut prod = default_with(true, 0, None);
        prod.kind = idb::kind::PRODUCTION.into();
        assert_eq!(reason(&prod, &[failure]), None);
    }

    #[test]
    fn copy_ends_coalesce_into_one_check_of_a_busy_default() {
        let wake = AutoDeployWake::default();
        for _ in 0..3 {
            wake.instance(1, AutoDeployWakeReason::OperationFinished);
            wake.instance(2, AutoDeployWakeReason::OperationFinished);
        }
        let pending = wake.take();
        assert_eq!(pending.instances.len(), 2);
        let busy = default_with(true, 0, Some(json!({"result": "busy", "commit": sha(2)})));
        let mut idle = default_with(
            true,
            0,
            Some(json!({"result": "up_to_date", "commit": sha(1)})),
        );
        idle.id = 2;
        assert_eq!(pending.target(&busy), Some(WakeInstance::Evaluate));
        assert_eq!(pending.target(&idle), None);
        assert!(wake.take().instances.is_empty());
    }
}
