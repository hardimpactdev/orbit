use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_hub_core::state::{GitHubWebhookEvent, GitHubWebhookSignal};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    sync::Notify,
    time::{self, Instant, Interval, MissedTickBehavior},
};
use uuid::Uuid;

use super::app_delivery;
use super::conn_server as conn_server_auto;
use super::ios_delivery as ios_auto;
use super::macos_signing::auto as macos_auto;
use super::macos_signing::chromium as chromium_auto;
use super::records::{self, Admission, Record, Trigger};
use super::{Outcome, agent_assets, release_id};
use crate::db::{self, Operation, Result, activities::NewActivity};
use crate::github::release::{
    BRANCH, BUILDS_TAG, CHECK_TIMEOUT, CiPipelineContract, DEFAULT_CHECK, Inspection,
    Settings as ReleaseSettings, SigningProduct,
};
use crate::{
    AppState, access,
    api::{ApiResult, converge},
    github,
    locks::{Key, ResourceKind},
};
use orbit_hub_core::{
    api::constant_time_eq,
    macos_signing::{SigningTimeouts, hub_caller, lookup_retained_darwin_agent},
    release_assets::DARWIN_ASSET_NOT_READY,
};
use orbit_proto::macos_signing::is_valid_source_commit;

mod deployed_head;
pub(super) mod fleet;

const PERIOD: Duration = Duration::from_secs(5 * 60);
/// Bounded exponential backoff for transient GitHub unavailability (`GitHubError::Unavailable`) in
/// webhook mode so auto-release recovers automatically without needing another webhook.
const SOURCE_RETRY_BACKOFFS: [Duration; 4] = [
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
    Duration::from_secs(900),
];
const PATH: &str = "/api/v1/hub/release-automation";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct SourceRetryBackoff {
    failures: usize,
}

impl SourceRetryBackoff {
    fn next_delay(&mut self) -> Duration {
        let idx = self.failures.min(SOURCE_RETRY_BACKOFFS.len() - 1);
        self.failures = self.failures.saturating_add(1);
        SOURCE_RETRY_BACKOFFS[idx]
    }

    fn reset(&mut self) {
        self.failures = 0;
    }
}

fn resolve_source_retry(
    webhook_configured: bool,
    backoff: &mut SourceRetryBackoff,
    now: Instant,
) -> Work {
    if webhook_configured {
        let delay = backoff.next_delay();
        tracing::info!(
            retry_in_secs = delay.as_secs(),
            "scheduling bounded retry after transient GitHub source error in webhook mode"
        );
        Work::RetrySource(now + delay)
    } else {
        backoff.reset();
        Work::Idle
    }
}

/// When the next Hub release may start after its last downloads broke off, on the [`SOURCE_RETRY_BACKOFFS`] schedule.
/// Read from the release records, so neither a webhook nor a Hub restart shortens the wait.
async fn download_retry() -> Result<Option<Instant>> {
    let Some((failures, last)) =
        records::unavailable_downloads(SOURCE_RETRY_BACKOFFS.len()).await?
    else {
        return Ok(None);
    };
    let due = last
        + chrono::TimeDelta::from_std(SOURCE_RETRY_BACKOFFS[failures - 1])
            .map_err(|err| laravel::Error::msg(err.to_string()))?;
    Ok((due - Utc::now())
        .to_std()
        .ok()
        .map(|wait| Instant::now() + wait))
}

fn source_error_work(error: &github::GitHubError) -> Work {
    if *error == github::GitHubError::Unavailable {
        Work::SourceUnavailable
    } else {
        Work::Idle
    }
}

#[derive(Debug)]
pub(crate) struct State {
    enabled: bool,
    revision: i64,
    pause: Option<Pause>,
    last_tick: Option<Tick>,
    branch_head: Option<String>,
    fleet: fleet::State,
}

impl State {
    pub(super) fn running(&self) -> bool {
        self.enabled && self.pause.is_none()
    }

    pub(super) fn can_auto_heal_fleet_pause(&self) -> bool {
        self.enabled
            && self
                .pause
                .as_ref()
                .is_some_and(|pause| pause.reason == PauseReason::FleetRolloutFailed)
    }

    pub fn status(self, release: &super::Service) -> Status {
        let current_sha = release
            .settings
            .current()
            .ok()
            .map(|version| version.commit);
        Status {
            enabled: self.enabled,
            paused: self.pause.is_some(),
            pause: self.pause,
            current_release: current_sha.as_deref().map(release_id).map(str::to_owned),
            current_sha,
            last_tick: self.last_tick,
            branch_head: self.branch_head,
            branch: BRANCH,
            check: release.source.check.clone(),
            fleet: self.fleet,
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct Status {
    enabled: bool,
    paused: bool,
    pause: Option<Pause>,
    current_release: Option<String>,
    current_sha: Option<String>,
    last_tick: Option<Tick>,
    branch_head: Option<String>,
    branch: &'static str,
    check: String,
    fleet: fleet::State,
}

#[derive(Debug, Serialize, Deserialize)]
struct Pause {
    reason: PauseReason,
    since: DateTime<Utc>,
    record: Option<i64>,
    release: String,
    sha: String,
    error_code: Option<String>,
    snapshot: Option<PathBuf>,
    /// The macOS node whose Orbit Agent or Conn Server install failed terminally
    /// ([`PauseReason::MacInstallFailed`] only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    node: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PauseReason {
    ReleaseFailed,
    FleetRolloutFailed,
    /// A macOS Orbit Agent or Conn Server install, signature, receipt or health check failed
    /// terminally. Unlike [`PauseReason::FleetRolloutFailed`] it never auto-heals: only an
    /// operator resume clears it.
    MacInstallFailed,
    Rollback,
    ManualDeploy,
}

#[derive(Debug, Serialize, Deserialize)]
struct Tick {
    checked_at: DateTime<Utc>,
    result: TickResult,
    sha: Option<String>,
    record: Option<i64>,
    error_code: Option<String>,
    message: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TickResult {
    NotAdopted,
    SourceUnavailable,
    UpToDate,
    Queued,
    Released,
    Failed,
}

impl Tick {
    fn new(result: TickResult) -> Self {
        Self {
            checked_at: Utc::now(),
            result,
            sha: None,
            record: None,
            error_code: None,
            message: None,
        }
    }
}

pub(crate) async fn state() -> Result<State> {
    let row = db::sql(
        "SELECT enabled, revision, pause, last_tick, branch_head
        FROM hub_release_automation WHERE id = 1",
    )?
    .select_one()
    .await?
    .ok_or_else(|| laravel::Error::msg("Hub release automation state is missing"))?;
    Ok(State {
        enabled: row.try_get::<i64>(0)? != 0,
        revision: row.try_get(1)?,
        pause: decode(row.try_get(2)?)?,
        last_tick: decode(row.try_get(3)?)?,
        branch_head: row.try_get(4)?,
        fleet: fleet::state().await?,
    })
}

fn decode<T: serde::de::DeserializeOwned>(stored: Option<String>) -> Result<Option<T>> {
    stored
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(json_error)
}

fn json_error(err: serde_json::Error) -> laravel::Error {
    laravel::Error::msg(format!("Hub release automation state: {err}"))
}

pub(crate) enum Change {
    Enable,
    Disable,
    Resume,
}

/// The change and returned view share a transaction. An enable does not clear a pause.
pub(crate) async fn change(change: Change) -> Result<Option<State>> {
    db::transaction(async |_| {
        let update = match change {
            Change::Enable => {
                "UPDATE hub_release_automation
                SET enabled = 1, revision = revision + 1 WHERE id = 1 AND enabled = 0"
            }
            Change::Disable => {
                "UPDATE hub_release_automation
                SET enabled = 0, revision = revision + 1 WHERE id = 1 AND enabled = 1"
            }
            Change::Resume => {
                "UPDATE hub_release_automation
                SET pause = NULL, revision = revision + 1 WHERE id = 1 AND pause IS NOT NULL"
            }
        };
        let updated = db::sql(update)?.update().await?;
        if matches!(change, Change::Resume) && updated == 0 {
            return Ok(None);
        }
        if matches!(change, Change::Enable | Change::Resume) {
            wake_after_commit().await?;
        }
        Ok(Some(state().await?))
    })
    .await
}

/// Runs inside the transaction that admits or settles the Operation.
pub(super) async fn pause(node: &str, record: &Record, reason: PauseReason) -> Result<()> {
    let pause = Pause {
        reason,
        since: Utc::now(),
        record: Some(record.id),
        release: release_id(&record.sha).to_owned(),
        sha: record.sha.clone(),
        error_code: record.error_code.clone(),
        snapshot: record.snapshot.clone(),
        node: None,
    };
    db::sql("UPDATE hub_release_automation SET pause = ?1, revision = revision + 1 WHERE id = 1")?
        .bind(serde_json::to_string(&pause).map_err(json_error)?)
        .update()
        .await?;
    audit(
        "hub:auto-release:pause",
        node,
        record,
        200,
        json!({"reason": reason, "sha": record.sha}),
    )
    .await
}

async fn pause_fleet(sha: &str, error_code: Option<&str>) -> Result<()> {
    let pause = Pause {
        reason: PauseReason::FleetRolloutFailed,
        since: Utc::now(),
        record: None,
        release: release_id(sha).to_owned(),
        sha: sha.to_owned(),
        error_code: error_code.map(str::to_owned),
        snapshot: None,
        node: None,
    };
    db::sql(
        "UPDATE hub_release_automation SET pause = ?1, revision = revision + 1
        WHERE id = 1 AND pause IS NULL",
    )?
    .bind(serde_json::to_string(&pause).map_err(json_error)?)
    .update()
    .await?;
    Ok(())
}

/// Whether a [`PauseReason::MacInstallFailed`] pause is set. Conn Server delivery reads it before each
/// dispatch, so a terminal Conn Server failure stops delivery to every other Mac until resumed.
pub(super) async fn mac_install_paused() -> Result<bool> {
    let found: Option<i64> = db::sql(
        "SELECT 1 FROM hub_release_automation
         WHERE id = 1 AND json_extract(pause, '$.reason') = 'mac_install_failed'",
    )?
    .scalar()
    .await?;
    Ok(found.is_some())
}

/// Durably pauses automatic rollout after a terminal macOS Orbit Agent or Conn Server install,
/// signature, receipt or health failure on `node` at `sha`.
///
/// Sets the pause when automation is not paused, and escalates an auto-healable
/// `fleet_rollout_failed` pause so a newer commit cannot clear it. Release, rollback and manual
/// deploy pauses stay as they are. Returns whether it changed the pause.
pub(super) async fn pause_mac_install(node: &str, sha: &str, error_code: &str) -> Result<bool> {
    let pause = Pause {
        reason: PauseReason::MacInstallFailed,
        since: Utc::now(),
        record: None,
        release: release_id(sha).to_owned(),
        sha: sha.to_owned(),
        error_code: Some(error_code.to_owned()),
        snapshot: None,
        node: Some(node.to_owned()),
    };
    let updated = db::sql(
        "UPDATE hub_release_automation SET pause = ?1, revision = revision + 1
        WHERE id = 1
          AND (pause IS NULL OR json_extract(pause, '$.reason') = 'fleet_rollout_failed')",
    )?
    .bind(serde_json::to_string(&pause).map_err(json_error)?)
    .update()
    .await?;
    if updated > 0 {
        tracing::error!(
            %node,
            %sha,
            %error_code,
            "pausing automatic rollout after a terminal macOS install failure; resume manually"
        );
    }
    Ok(updated > 0)
}

/// Clears a `fleet_rollout_failed` pause when a strictly newer verified green commit arrives on
/// `main`. Enforces at the SQL layer that ONLY `fleet_rollout_failed` pauses can ever be cleared
/// automatically — never `release_failed`, `rollback`, or `manual_deploy`.
async fn clear_fleet_pause(expected_revision: i64) -> Result<bool> {
    let updated = db::sql(
        "UPDATE hub_release_automation
         SET pause = NULL, revision = revision + 1
         WHERE id = 1
           AND enabled = 1
           AND revision = ?1
           AND json_extract(pause, '$.reason') = 'fleet_rollout_failed'",
    )?
    .bind(expected_revision)
    .update()
    .await?;
    Ok(updated > 0)
}

pub(crate) async fn settled(node: &str, record: &Record) -> Result<()> {
    let download_unavailable = record.download_unavailable();
    if matches!(record.outcome, Outcome::SwitchedBack | Outcome::Failed) && !download_unavailable {
        pause(node, record, PauseReason::ReleaseFailed).await?;
    }
    if record.trigger == Trigger::Auto
        && let Some(mut tick) = state().await?.last_tick
        && tick.record == Some(record.id)
    {
        tick.result = if record.outcome == Outcome::Verified {
            TickResult::Released
        } else if download_unavailable {
            TickResult::SourceUnavailable
        } else {
            TickResult::Failed
        };
        tick.error_code.clone_from(&record.error_code);
        tick.message.clone_from(&record.message);
        save_tick(&tick, None).await?;
    }
    Ok(())
}

async fn save_tick(tick: &Tick, head: Option<&str>) -> Result<()> {
    db::sql(
        "UPDATE hub_release_automation SET last_tick = ?1,
        branch_head = coalesce(?2, branch_head) WHERE id = 1",
    )?
    .bind(serde_json::to_string(tick).map_err(json_error)?)
    .bind(head)
    .update()
    .await?;
    Ok(())
}

async fn audit(
    command: &str,
    node: &str,
    record: &Record,
    status: u16,
    properties: serde_json::Value,
) -> Result<()> {
    db::activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: command.into(),
        method: "SYSTEM".into(),
        path: PATH.into(),
        status: "succeeded",
        http_status: Some(status),
        error_code: record.error_code.clone(),
        message: None,
        caller_node: None,
        caller_ip: None,
        target_node: Some(node.into()),
        target_type: Some("hub_release".into()),
        target_id: Some(record.id.to_string()),
        operation_id: Some(record.operation_id.to_string()),
        duration_ms: 0,
        properties,
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

pub(crate) async fn wake() {
    ios_auto::ios_delivery_wake().notify_one();
    conn_server_auto::notify_webhook();
    if let Ok(release) = super::service().await {
        release.wake.notify_one();
    }
}

pub(crate) use fleet::open_converge;

/// What fleet rollouts must contain a merge before a Hub release can credit it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AwaitedRollouts {
    /// Every commit listed here must contain the merge (empty when the Hub alone covers it).
    Commits(Vec<String>),
    /// A required fleet rollout has not succeeded yet, or the commit's release plan could not be read.
    Waiting,
    /// The commit changed only shipped runtimes the Hub does not deploy.
    Untracked,
}

/// What fleet rollouts must contain a merge for the fleet to run what it `needs` besides the Hub: the last Agent, and
/// the last Hub the fleet converged for. Returns [`AwaitedRollouts::Untracked`] when the merge changed only runtimes
/// the Hub does not deploy, and [`AwaitedRollouts::Waiting`] when its needs cannot be read or the fleet has not
/// converged on a required runtime.
pub(crate) async fn awaited_rollouts(
    needs: Option<github::release::Needs>,
) -> Result<AwaitedRollouts> {
    let Some(needs) = needs else {
        return Ok(AwaitedRollouts::Waiting);
    };
    if !needs.hub && !needs.agent && !needs.server && needs.other {
        return Ok(AwaitedRollouts::Untracked);
    }
    if !needs.agent && !needs.server {
        return Ok(AwaitedRollouts::Commits(Vec::new()));
    }
    let (hub, agent) = fleet::state().await?.rolled_out();
    let awaited: Option<Vec<String>> = [
        needs.agent.then_some(agent),
        // A node takes a new `orbit-dns` or `orbit-bus` when it converges for the Hub that brings it.
        needs.server.then_some(hub),
    ]
    .into_iter()
    .flatten()
    .collect();
    Ok(match awaited {
        Some(commits) => AwaitedRollouts::Commits(commits),
        None => AwaitedRollouts::Waiting,
    })
}

pub(super) async fn wake_after_commit() -> Result<()> {
    laravel::db::after_commit(|| async {
        wake().await;
        Ok(())
    })
    .await
}

pub(crate) async fn webhook(
    release: &super::Service,
    signal: &GitHubWebhookSignal,
) -> Result<bool> {
    use GitHubWebhookEvent as Event;

    let matches_orbit = release.source.matches_repository(&signal.repository)
        && match &signal.event {
            Event::CheckSuite {
                branch, conclusion, ..
            } => conclusion == "success" && branch.as_deref() == Some(BRANCH),
            Event::CheckRun {
                name,
                branch,
                conclusion,
                ..
            } => {
                conclusion == "success"
                    && release.source.releases_on(name)
                    && branch.as_deref() == Some(BRANCH)
            }
            Event::Release { tag } => tag == BUILDS_TAG,
            _ => false,
        };

    let matches_external = if !matches_orbit {
        match &signal.event {
            Event::CheckSuite {
                branch, conclusion, ..
            } if conclusion == "success" => {
                matches_enabled_pipeline_webhook(&signal.repository, branch.as_deref(), None).await
            }
            Event::CheckRun {
                name,
                branch,
                conclusion,
                ..
            } if conclusion == "success" => {
                matches_enabled_pipeline_webhook(
                    &signal.repository,
                    branch.as_deref(),
                    Some(name.as_str()),
                )
                .await
            }
            _ => false,
        }
    } else {
        false
    };

    if !matches_orbit && !matches_external {
        return Ok(false);
    }

    let current = state().await?;
    if current.running() || (matches_orbit && current.can_auto_heal_fleet_pause()) {
        if current.running() {
            ios_auto::ios_delivery_wake().notify_one();
            if matches_orbit {
                conn_server_auto::notify_webhook();
            }
        }
        release.wake.notify_one();
        return Ok(true);
    }
    Ok(false)
}

async fn matches_enabled_pipeline_webhook(
    repository: &str,
    branch: Option<&str>,
    check_name: Option<&str>,
) -> bool {
    let Some(branch) = branch else {
        return false;
    };
    let Ok(records) = orbit_hub_core::release_pipelines::list_enabled_release_pipelines().await
    else {
        return false;
    };
    records.into_iter().any(|record| {
        let src = &record.pipeline.source;
        if !src.repository.eq_ignore_ascii_case(repository) || src.branch != branch {
            return false;
        }
        match check_name {
            None => true,
            Some(name) => {
                src.gate_jobs.is_empty()
                    || src.gate_jobs.iter().any(|gate| gate == name)
                    || src.verify_job == name
            }
        }
    })
}

/// The ids the built-in products had before. A configured pipeline keeps the id its operator gave it.
pub(crate) const FORMER_PRODUCT_IDS: [&str; 3] =
    ["agent-station", "darwin-technician", "commander"];

/// Whether a configured macOS `pipeline` of the Hub's own repository describes a built-in product. Automatic signing signs
/// that product itself, so the pipeline must not have it signed again.
pub(crate) fn stands_for_a_product(
    source: &ReleaseSettings,
    pipeline: &orbit_hub_core::release_pipelines::ReleasePipeline,
) -> bool {
    use orbit_hub_core::release_pipelines::PipelineKind;

    let id = pipeline.id.as_str();
    matches!(
        pipeline.kind,
        PipelineKind::MacosApp | PipelineKind::MacosBinary
    ) && source.matches_repository(&pipeline.source.repository)
        && (SigningProduct::from_id(id).is_some() || FORMER_PRODUCT_IDS.contains(&id))
}

async fn reconcile_configured_external_pipelines(
    app_state: &AppState,
    release: &super::Service,
    gate: &SigningGate,
    retry: impl Fn(&github::GitHubError) -> bool + Copy,
) -> macos_auto::ReconcileOutcome {
    use orbit_hub_core::release_pipelines::{
        PipelineKind, ReleasePipeline, list_enabled_release_pipelines,
    };

    let records = match list_enabled_release_pipelines().await {
        Ok(records) => records,
        Err(err) => {
            tracing::warn!(%err, "could not load configured release pipelines");
            return macos_auto::ReconcileOutcome::Idle;
        }
    };

    let mut groups: BTreeMap<(String, String, String), Vec<ReleasePipeline>> = BTreeMap::new();
    for record in records {
        let pipeline = record.pipeline;
        if !matches!(
            pipeline.kind,
            PipelineKind::MacosApp | PipelineKind::MacosBinary
        ) {
            continue;
        }
        if stands_for_a_product(&release.source, &pipeline) {
            continue;
        }
        let key = (
            pipeline.source.repository.to_ascii_lowercase(),
            pipeline.source.branch.clone(),
            pipeline.source.workflow_path.clone(),
        );
        groups.entry(key).or_default().push(pipeline);
    }

    let mut overall = macos_auto::ReconcileOutcome::Idle;
    for ((_repo_lower, branch, workflow_path), pipelines) in groups {
        let Some(first) = pipelines.first() else {
            continue;
        };
        let repository = first.source.repository.clone();
        let check_name = if first
            .source
            .gate_jobs
            .iter()
            .any(|job| job == DEFAULT_CHECK)
        {
            DEFAULT_CHECK.to_owned()
        } else {
            first
                .source
                .gate_jobs
                .first()
                .cloned()
                .unwrap_or_else(|| DEFAULT_CHECK.to_owned())
        };
        let settings = match ReleaseSettings::new(&repository, check_name) {
            Ok(settings) => settings,
            Err(err) => {
                tracing::warn!(
                    %repository,
                    %err,
                    "skipping release pipeline group with invalid GitHub settings"
                );
                continue;
            }
        };

        let contracts: Vec<CiPipelineContract> = pipelines
            .iter()
            .map(CiPipelineContract::from_release_pipeline)
            .collect();
        let pipeline_ids: Vec<String> =
            pipelines.iter().map(|p| p.id.as_str().to_owned()).collect();
        let watermarks = macos_auto::settled_watermarks_for_ids(app_state, &pipeline_ids)
            .await
            .unwrap_or_default();

        let inspection = match github::retry_webhook_read(
            || async {
                time::timeout(
                    CHECK_TIMEOUT,
                    settings.inspect_pipelines_since(
                        &app_state.github_api,
                        &branch,
                        &workflow_path,
                        &contracts,
                        &watermarks,
                    ),
                )
                .await
                .unwrap_or(Err(github::GitHubError::Unavailable))
            },
            retry,
        )
        .await
        {
            Ok(inspection) => inspection,
            Err(error) => {
                tracing::warn!(
                    %repository,
                    %branch,
                    %workflow_path,
                    %error,
                    "could not check configured CI signing inputs"
                );
                continue;
            }
        };

        let pipeline_refs: Vec<&ReleasePipeline> = pipelines.iter().collect();
        let group_outcome = match macos_auto::reconcile_external_pipelines(
            app_state,
            release.settings.database_path(),
            &pipeline_refs,
            &inspection,
            SigningTimeouts::default(),
            macos_auto::RecoveryPolicy::default(),
            || async {
                let current = release
                    .settings
                    .current()
                    .ok()
                    .map(|version| version.commit);
                gate.open(current.as_deref()).await
            },
            |pipeline, candidate, staging_dir| {
                let settings = settings.clone();
                let api = app_state.github_api.clone();
                let contract = CiPipelineContract::from_release_pipeline(pipeline);
                let candidate = candidate.clone();
                let staging_dir = staging_dir.to_path_buf();
                async move {
                    settings
                        .download_signing_artifact_zip_for_contract(
                            &api,
                            &contract,
                            &candidate,
                            &staging_dir,
                        )
                        .await
                }
            },
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::error!(
                    %repository,
                    %branch,
                    %workflow_path,
                    %err,
                    "automatic external signing pipeline reconcile failed"
                );
                macos_auto::ReconcileOutcome::Idle
            }
        };
        overall = merge_reconcile_outcomes(overall, group_outcome);
    }

    overall
}

async fn reconcile_configured_ios_pipelines(
    app_state: &AppState,
    release: &super::Service,
    target_agent_sha: Option<&str>,
    gate: &SigningGate,
    retry: impl Fn(&github::GitHubError) -> bool + Copy,
) -> ios_auto::IosDeliveryReconcileOutcome {
    use orbit_hub_core::release_pipelines::{
        PipelineKind, ReleasePipeline, list_enabled_release_pipelines,
    };

    let records = match list_enabled_release_pipelines().await {
        Ok(records) => records,
        Err(err) => {
            tracing::warn!(%err, "could not load configured iOS delivery release pipelines");
            return ios_auto::IosDeliveryReconcileOutcome::idle();
        }
    };

    let mut groups: BTreeMap<(String, String, String), Vec<ReleasePipeline>> = BTreeMap::new();
    for record in records {
        let pipeline = record.pipeline;
        if pipeline.kind != PipelineKind::IosDevice || pipeline.ios_delivery.is_none() {
            continue;
        }
        let key = (
            pipeline.source.repository.to_ascii_lowercase(),
            pipeline.source.branch.clone(),
            pipeline.source.workflow_path.clone(),
        );
        groups.entry(key).or_default().push(pipeline);
    }

    if groups.is_empty() {
        return ios_auto::IosDeliveryReconcileOutcome::idle();
    }
    let force_tool_ids = ios_auto::take_force_tool_ids();

    let mut overall = ios_auto::IosDeliveryReconcileOutcome::idle();
    for ((_repo_lower, branch, workflow_path), pipelines) in groups {
        let Some(first) = pipelines.first() else {
            continue;
        };
        let group_force_ids = ios_auto::matching_force_tool_ids(&pipelines, &force_tool_ids)
            .await
            .unwrap_or_else(|_| force_tool_ids.clone());
        let repository = first.source.repository.clone();
        let check_name = if first
            .source
            .gate_jobs
            .iter()
            .any(|job| job == DEFAULT_CHECK)
        {
            DEFAULT_CHECK.to_owned()
        } else {
            first
                .source
                .gate_jobs
                .first()
                .cloned()
                .unwrap_or_else(|| DEFAULT_CHECK.to_owned())
        };
        let settings = match ReleaseSettings::new(&repository, check_name) {
            Ok(settings) => settings,
            Err(err) => {
                tracing::warn!(
                    %repository,
                    %err,
                    "skipping iOS delivery pipeline group with invalid GitHub settings"
                );
                continue;
            }
        };

        let contracts: Vec<CiPipelineContract> = pipelines
            .iter()
            .map(CiPipelineContract::from_release_pipeline)
            .collect();
        let watermarks =
            ios_auto::settled_watermarks_for_pipelines(&pipelines, &group_force_ids, false)
                .await
                .unwrap_or_default();

        let inspection = match github::retry_webhook_read(
            || async {
                time::timeout(
                    CHECK_TIMEOUT,
                    settings.inspect_pipelines_since(
                        &app_state.github_api,
                        &branch,
                        &workflow_path,
                        &contracts,
                        &watermarks,
                    ),
                )
                .await
                .unwrap_or(Err(github::GitHubError::Unavailable))
            },
            retry,
        )
        .await
        {
            Ok(inspection) => inspection,
            Err(error) => {
                tracing::warn!(
                    %repository,
                    %branch,
                    %workflow_path,
                    %error,
                    "could not check configured CI iOS delivery inputs"
                );
                ios_auto::requeue_force_tool_ids(group_force_ids);
                overall.merge(ios_auto::IosDeliveryReconcileOutcome::retry_after(
                    Instant::now() + ios_auto::INSPECT_RETRY_BACKOFF,
                ));
                continue;
            }
        };

        let pipeline_refs: Vec<&ReleasePipeline> = pipelines.iter().collect();
        let group_outcome = match ios_auto::reconcile_pipelines(
            app_state,
            target_agent_sha,
            &pipeline_refs,
            &inspection,
            &ios_auto::IosDeliveryReconcileOptions {
                force_tool_ids: group_force_ids.clone(),
                ..Default::default()
            },
            || async {
                let current = release
                    .settings
                    .current()
                    .ok()
                    .map(|version| version.commit);
                gate.open(current.as_deref()).await
            },
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::error!(
                    %repository,
                    %branch,
                    %workflow_path,
                    %err,
                    "automatic iOS delivery pipeline reconcile failed"
                );
                ios_auto::requeue_force_tool_ids(group_force_ids);
                ios_auto::IosDeliveryReconcileOutcome::idle()
            }
        };
        overall.merge(group_outcome);
    }

    overall
}

async fn wait(wake: &Notify, fallback: &mut Option<Interval>, webhook_configured: bool) {
    if webhook_configured {
        *fallback = None;
        wake.notified().await;
    } else {
        let timer = fallback.get_or_insert_with(|| {
            let mut timer = time::interval_at(Instant::now() + PERIOD, PERIOD);
            timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
            timer
        });
        tokio::select! {
            () = wake.notified() => {}
            _ = timer.tick() => {}
        }
    }
}

#[derive(Debug)]
enum Work {
    Idle,
    Hub(Operation),
    Fleet(converge::Admitted),
    WaitForFleet(Uuid),
    Busy(Vec<String>),
    BusyWithDeadline {
        nodes: Vec<String>,
        deadline: Instant,
    },
    WaitForMacosSigning,
    WaitForMacosSigningWithDeadline(Instant),
    WaitForMiniPresence(macos_auto::MiniPresenceSnapshot),
    RetryMacosSigning {
        deadline: Instant,
        presence: macos_auto::MiniPresenceSnapshot,
    },
    RetryIosDelivery {
        deadline: Instant,
    },
    /// A deferred busy-swap fleet retry is due at this instant.
    RetryFleet(Instant),
    /// Transient GitHub unavailability (`GitHubError::Unavailable`); in webhook mode the loop
    /// turns this into [`Work::RetrySource`] with bounded backoff.
    SourceUnavailable,
    /// A bounded retry after transient GitHub unavailability is due at this instant.
    RetrySource(Instant),
    WaitForMacosRollout {
        nodes: Vec<String>,
        presence: Vec<(String, fleet::NodePresenceSnapshot)>,
        signing: Option<Box<Work>>,
        deadline: Option<Instant>,
    },
    Recheck,
}

enum WaitFor {
    Fleet(Uuid),
    Nodes(Vec<String>),
    NodesWithDeadline {
        nodes: Vec<String>,
        deadline: Instant,
    },
    MacosSigning,
    MacosSigningWithDeadline(Instant),
    MiniPresence(macos_auto::MiniPresenceSnapshot),
    MacosSigningRetry {
        deadline: Instant,
        presence: macos_auto::MiniPresenceSnapshot,
    },
    IosDeliveryRetry(Instant),
    FleetRetry(Instant),
    SourceRetry(Instant),
    MacosRollout {
        nodes: Vec<String>,
        presence: Vec<(String, fleet::NodePresenceSnapshot)>,
        signing: Option<Box<WaitFor>>,
        deadline: Option<Instant>,
    },
}

fn work_to_wait_for(work: Work) -> Option<WaitFor> {
    match work {
        Work::WaitForFleet(id) => Some(WaitFor::Fleet(id)),
        Work::Busy(nodes) => Some(WaitFor::Nodes(nodes)),
        Work::BusyWithDeadline { nodes, deadline } => {
            Some(WaitFor::NodesWithDeadline { nodes, deadline })
        }
        Work::WaitForMacosSigning => Some(WaitFor::MacosSigning),
        Work::WaitForMacosSigningWithDeadline(deadline) => {
            Some(WaitFor::MacosSigningWithDeadline(deadline))
        }
        Work::WaitForMiniPresence(presence) => Some(WaitFor::MiniPresence(presence)),
        Work::RetryMacosSigning { deadline, presence } => {
            Some(WaitFor::MacosSigningRetry { deadline, presence })
        }
        Work::RetryIosDelivery { deadline } => Some(WaitFor::IosDeliveryRetry(deadline)),
        Work::RetryFleet(deadline) => Some(WaitFor::FleetRetry(deadline)),
        Work::RetrySource(deadline) => Some(WaitFor::SourceRetry(deadline)),
        Work::WaitForMacosRollout {
            nodes,
            presence,
            signing,
            deadline,
        } => Some(WaitFor::MacosRollout {
            nodes,
            presence,
            signing: signing.and_then(|inner| work_to_wait_for(*inner).map(Box::new)),
            deadline,
        }),
        Work::Idle | Work::SourceUnavailable | Work::Recheck | Work::Hub(_) | Work::Fleet(_) => {
            None
        }
    }
}

async fn wait_for_mini_presence_change(
    app_state: &AppState,
    initial: macos_auto::MiniPresenceSnapshot,
) {
    let mut changes = app_state.presence.changes();
    loop {
        if macos_auto::snapshot_mini_presence(app_state) != initial {
            return;
        }
        if changes.changed().await.is_err() {
            return;
        }
    }
}

async fn wait_for_macos_signing(app_state: &AppState) {
    let Some(signing_node) = orbit_hub_core::macos_signing::signing_node_hint(app_state) else {
        return;
    };
    let mut releases = app_state.locks.releases(None);
    while app_state
        .locks
        .held(&Key::new(ResourceKind::MacosSigning, signing_node.as_str()))
    {
        if !releases.next().await {
            break;
        }
    }
}

impl WaitFor {
    async fn ready(self, app_state: &AppState) -> Result<()> {
        match self {
            Self::Fleet(id) => {
                let mut releases = app_state.locks.releases(None);
                while db::get_operation(id)
                    .await?
                    .is_some_and(|op| op.status.is_open())
                {
                    if !releases.next().await {
                        break;
                    }
                }
                Ok(())
            }
            Self::Nodes(names) => fleet::wait_until_available(app_state, &names).await,
            Self::NodesWithDeadline { nodes, deadline } => {
                tokio::select! {
                    () = time::sleep_until(deadline) => Ok(()),
                    res = fleet::wait_until_available(app_state, &nodes) => res,
                }
            }
            Self::MacosSigning => {
                wait_for_macos_signing(app_state).await;
                Ok(())
            }
            Self::MacosSigningWithDeadline(deadline) => {
                tokio::select! {
                    () = time::sleep_until(deadline) => {}
                    () = wait_for_macos_signing(app_state) => {}
                }
                Ok(())
            }
            Self::MiniPresence(initial) => {
                wait_for_mini_presence_change(app_state, initial).await;
                Ok(())
            }
            Self::MacosSigningRetry { deadline, presence } => {
                tokio::select! {
                    () = time::sleep_until(deadline) => {}
                    () = wait_for_mini_presence_change(app_state, presence) => {}
                }
                Ok(())
            }
            Self::IosDeliveryRetry(deadline)
            | Self::FleetRetry(deadline)
            | Self::SourceRetry(deadline) => {
                time::sleep_until(deadline).await;
                Ok(())
            }
            Self::MacosRollout {
                nodes,
                presence,
                signing,
                deadline,
            } => {
                let macos_fut = fleet::wait_until_macos_ready(app_state, &nodes, &presence);
                match (signing, deadline) {
                    (Some(signing), Some(deadline)) => {
                        tokio::select! {
                            res = macos_fut => res,
                            res = Box::pin(signing.ready(app_state)) => res,
                            () = time::sleep_until(deadline) => Ok(()),
                        }
                    }
                    (Some(signing), None) => {
                        tokio::select! {
                            res = macos_fut => res,
                            res = Box::pin(signing.ready(app_state)) => res,
                        }
                    }
                    (None, Some(deadline)) => {
                        tokio::select! {
                            res = macos_fut => res,
                            () = time::sleep_until(deadline) => Ok(()),
                        }
                    }
                    (None, None) => macos_fut.await,
                }
            }
        }
    }
}

/// Resolves a platform rollout pin, additionally cross-checking the verified retained signed
/// executable digest for `Platform::DarwinArm64` so fleet rollout never confuses tarball and
/// binary digests, and carrying the unsigned signing-input digest its signing Operation bound.
async fn resolve_rollout_pin(
    app_state: &AppState,
    release: &super::Service,
    commit: &str,
    platform: github::release::Platform,
) -> ApiResult<fleet::ResolvedPin> {
    let pin =
        agent_assets::rollout_pin(&release.source, &app_state.github_api, commit, platform).await?;
    match platform {
        github::release::Platform::LinuxX86_64 | github::release::Platform::LinuxAarch64 => {
            Ok(fleet::ResolvedPin::linux(pin))
        }
        github::release::Platform::DarwinArm64 => {
            let not_ready = |reason: &'static str, retryable: bool, message: &'static str| {
                crate::api::ApiError::conflict(DARWIN_ASSET_NOT_READY, message).with_details(
                    json!({
                        "platform": platform.as_str(),
                        "reason": reason,
                        "retryable": retryable,
                    }),
                )
            };
            let hub = hub_caller(app_state)
                .await
                .map_err(|_| not_ready("unconfigured", false, "Hub signing caller unavailable."))?;
            let storage_root = macos_auto::retention_storage_root(release.settings.database_path())
                .map_err(|_| {
                    not_ready(
                        "corrupt",
                        false,
                        "Retained signing storage root is invalid.",
                    )
                })?;
            let retained = lookup_retained_darwin_agent(app_state, &hub, commit, &storage_root)
                .await
                .map_err(|err| match err {
                    orbit_hub_core::macos_signing::SignError::InProgress { .. } => not_ready(
                        "in_progress",
                        true,
                        "A macOS agent signing operation for this commit is still in progress.",
                    ),
                    _ => not_ready(
                        "corrupt",
                        false,
                        "The retained signed macOS agent build failed verification.",
                    ),
                })?
                .ok_or_else(|| {
                    not_ready(
                        "missing",
                        true,
                        "No verified retained signed macOS agent build is ready for this commit.",
                    )
                })?;
            if !constant_time_eq(
                retained.archive_sha256().as_str().as_bytes(),
                pin.sha256.as_bytes(),
            ) || constant_time_eq(
                retained.binary_sha256().as_str().as_bytes(),
                pin.sha256.as_bytes(),
            ) {
                return Err(not_ready(
                    "corrupt",
                    false,
                    "The retained signed macOS agent digests failed consistency verification.",
                ));
            }
            Ok(fleet::ResolvedPin::darwin(
                pin,
                retained.binary_sha256().as_str().to_owned(),
            ))
        }
    }
}

/// Verifies that `sha` equals `required_base` or is a proven descendant on protected
/// `refs/heads/main`. Transient GitHub/source errors return
/// [`fleet::MigrationEligibility::RetryableError`] so automation defers safely with retry rather
/// than entering permanent `Idle`.
async fn darwin_commit_descends_on_main(
    app_state: &AppState,
    release: &super::Service,
    sha: &str,
    required_base: &'static str,
    retry: impl Fn(&github::GitHubError) -> bool + Copy,
) -> Result<fleet::MigrationEligibility> {
    if !is_valid_source_commit(sha) || sha == macos_auto::TRUSTED_BASELINE_SIGNER_COMMIT {
        return Ok(fleet::MigrationEligibility::Ineligible);
    }
    if sha == required_base {
        return Ok(fleet::MigrationEligibility::Eligible);
    }
    let eligible = github::retry_webhook_read(
        || async {
            time::timeout(
                CHECK_TIMEOUT,
                release.source.is_same_or_descendant_on_main(
                    &app_state.github_api,
                    sha,
                    required_base,
                ),
            )
            .await
            .unwrap_or(Err(github::GitHubError::Unavailable))
        },
        retry,
    )
    .await;
    match eligible {
        Ok(true) => Ok(fleet::MigrationEligibility::Eligible),
        Ok(false) => Ok(fleet::MigrationEligibility::Ineligible),
        Err(error) => {
            tracing::warn!(
                %error,
                %sha,
                required_base,
                "could not verify Darwin commit ancestry on main; deferring with retry"
            );
            Ok(fleet::MigrationEligibility::RetryableError)
        }
    }
}

/// Verifies that `sha` equals [`macos_auto::DARWIN_FIXED_PATH_CAPABLE_COMMIT`] or is a proven
/// descendant on protected `refs/heads/main` before any unmigrated macOS node performs its first
/// signed install.
async fn darwin_migration_commit_eligible(
    app_state: &AppState,
    release: &super::Service,
    sha: &str,
    retry: impl Fn(&github::GitHubError) -> bool + Copy,
) -> Result<fleet::MigrationEligibility> {
    darwin_commit_descends_on_main(
        app_state,
        release,
        sha,
        macos_auto::DARWIN_FIXED_PATH_CAPABLE_COMMIT,
        retry,
    )
    .await
}

/// Verifies that a macOS node's currently running `orbit-agent` commit equals
/// [`macos_auto::DARWIN_APP_BUNDLE_CAPABLE_COMMIT`] or is a proven descendant on protected
/// `refs/heads/main` before delivering an `Orbit Agent.app` `.zip` bundle.
async fn darwin_app_bundle_commit_eligible(
    app_state: &AppState,
    release: &super::Service,
    running_sha: &str,
    retry: impl Fn(&github::GitHubError) -> bool + Copy,
) -> Result<fleet::MigrationEligibility> {
    darwin_commit_descends_on_main(
        app_state,
        release,
        running_sha,
        macos_auto::DARWIN_APP_BUNDLE_CAPABLE_COMMIT,
        retry,
    )
    .await
}

/// Returns the running Hub commit when an automatic handover fleet rollout is still pending
/// for it (the exact state where `finish_operation_in_tx` defers `retry_deferred_replicas` so a
/// handover `node.converge` can start first).
async fn pending_auto_handover_sha(release: &super::Service) -> Option<String> {
    let sha = release.settings.current().ok()?.commit;
    let before = state().await.ok()?;
    if !before.running() || !before.fleet.hub_changed(&sha) {
        return None;
    }
    records::verified(&sha)
        .await
        .ok()
        .flatten()
        .is_some_and(|record| record.trigger == Trigger::Auto)
        .then_some(sha)
}

pub(crate) async fn run(app_state: AppState, release: super::Service) {
    let mut fallback = None;
    let mut source_retry = SourceRetryBackoff::default();
    let mut woke_handover_replicas_for: Option<String> = None;
    loop {
        // Trigger Linux Conn Server discovery, S3 mirroring, and scoped `app-dev` rollout in a
        // non-blocking, single-flight coalesced, error-isolated background task on every webhook
        // wakeup and periodic tick so Conn Server sync never delays Hub/Agent/Signing rollouts.
        conn_server_auto::spawn_reconcile(app_state.clone(), release.clone());
        deployed_head::spawn(app_state.clone(), release.clone());
        let handover_sha = pending_auto_handover_sha(&release).await;
        let webhook_configured =
            match db::github::webhook_events_ready(db::github::RELEASE_EVENTS).await {
                Ok(configured) => configured,
                Err(_) => {
                    tracing::error!("automatic Hub releases: read GitHub webhook mode");
                    false
                }
            };
        let retry = |error: &github::GitHubError| {
            webhook_configured && *error == github::GitHubError::Unavailable
        };
        let shared_signing_inspection: Arc<
            tokio::sync::OnceCell<Option<github::release::SigningInspection>>,
        > = Arc::new(tokio::sync::OnceCell::new());
        let shared_for_signing = Arc::clone(&shared_signing_inspection);
        let result = tick_inner(
            &app_state,
            || {
                release
                    .settings
                    .current()
                    .ok()
                    .map(|version| version.commit)
            },
            async |commit, failed| {
                github::retry_webhook_read(
                    || async {
                        time::timeout(
                            CHECK_TIMEOUT,
                            release
                                .source
                                .inspect(&app_state.github_api, &commit, &failed),
                        )
                        .await
                        .unwrap_or(Err(github::GitHubError::Unavailable))
                    },
                    retry,
                )
                .await
            },
            async |previous| {
                github::retry_webhook_read(
                    || async {
                        time::timeout(
                            CHECK_TIMEOUT,
                            release
                                .source
                                .newer_green_agent(&app_state.github_api, previous.as_deref()),
                        )
                        .await
                        .unwrap_or(Err(github::GitHubError::Unavailable))
                    },
                    retry,
                )
                .await
            },
            async |commit, platform| resolve_rollout_pin(&app_state, &release, &commit, platform).await,
            async |commit| {
                darwin_migration_commit_eligible(&app_state, &release, &commit, retry).await
            },
            async |running_sha| {
                darwin_app_bundle_commit_eligible(&app_state, &release, &running_sha, retry).await
            },
            async |target_agent_sha, gate| {
                let signing_inspection = shared_for_signing
                    .get_or_init(|| async {
                        let watermarks = macos_auto::settled_watermarks(&app_state)
                            .await
                            .unwrap_or_default();
                        match github::retry_webhook_read(
                            || async {
                                time::timeout(
                                    CHECK_TIMEOUT,
                                    release.source.inspect_signing_inputs_since(
                                        &app_state.github_api,
                                        &watermarks,
                                    ),
                                )
                                .await
                                .unwrap_or(Err(github::GitHubError::Unavailable))
                            },
                            retry,
                        )
                        .await
                        {
                            Ok(inspection) => Some(inspection),
                            Err(error) => {
                                tracing::warn!(%error, "could not check CI signing inputs on main");
                                None
                            }
                        }
                    })
                    .await;

                let conn_server_tech_outcome = if let Some(inspection) = signing_inspection.as_ref() {
                    match macos_auto::reconcile_products(
                        &app_state,
                        release.settings.database_path(),
                        target_agent_sha.as_deref(),
                        inspection,
                        &[
                            SigningProduct::ConnServer,
                            SigningProduct::DarwinAgent,
                            SigningProduct::OrbitMacApp,
                            SigningProduct::RemoteControl,
                        ],
                        SigningTimeouts::default(),
                        || async {
                            let current = release
                                .settings
                                .current()
                                .ok()
                                .map(|version| version.commit);
                            gate.open(current.as_deref()).await
                        },
                        |candidate, staging_dir| {
                            let source = release.source.clone();
                            let api = app_state.github_api.clone();
                            let candidate = candidate.clone();
                            let staging_dir = staging_dir.to_path_buf();
                            async move {
                                source
                                    .download_signing_artifact_zip(&api, &candidate, &staging_dir)
                                    .await
                            }
                        },
                    )
                    .await
                    {
                        Ok(outcome) => outcome,
                        Err(err) => {
                            tracing::error!(%err, "automatic Conn Server/Orbit Agent signing reconcile failed");
                            macos_auto::ReconcileOutcome::Idle
                        }
                    }
                } else {
                    macos_auto::ReconcileOutcome::Idle
                };

                // Reconcile pinned Chromium (CEF) runtime strictly after Conn Server and Darwin
                // Orbit Agent inside its own error-isolated boundary so Chromium errors never block
                // Conn Server, Orbit Agent, Polar, or main Hub/fleet releases.
                let chromium_policy = chromium_auto::compiled_policy();
                let chromium_outcome = match chromium_auto::reconcile(
                    &app_state,
                    release.settings.database_path(),
                    target_agent_sha.as_deref(),
                    &chromium_policy,
                    SigningTimeouts::default(),
                    macos_auto::RecoveryPolicy::default(),
                    || async {
                        let current = release
                            .settings
                            .current()
                            .ok()
                            .map(|version| version.commit);
                        gate.open(current.as_deref()).await
                    },
                    || {
                        let source = release.source.clone();
                        let api = app_state.github_api.clone();
                        let policy = chromium_policy.clone();
                        async move {
                            github::retry_webhook_read(
                                || async {
                                    time::timeout(
                                        CHECK_TIMEOUT,
                                        source.inspect_chromium_release(&api, &policy),
                                    )
                                    .await
                                    .unwrap_or(Err(github::GitHubError::Unavailable))
                                },
                                retry,
                            )
                            .await
                        }
                    },
                    |staging_dir| {
                        let policy = chromium_policy.clone();
                        let staging_dir = staging_dir.to_path_buf();
                        async move {
                            github::release::chromium::download_chromium_upstream_tarball(
                                &policy,
                                &staging_dir,
                            )
                            .await
                        }
                    },
                    || {
                        let source = release.source.clone();
                        let api = app_state.github_api.clone();
                        let policy = chromium_policy.clone();
                        async move { source.inspect_chromium_release_asset(&api, &policy).await }
                    },
                    |source_commit, signed_bytes| {
                        let source = release.source.clone();
                        let api = app_state.github_api.clone();
                        let policy = chromium_policy.clone();
                        async move {
                            source
                                .publish_chromium_release_asset(
                                    &api,
                                    &policy,
                                    &source_commit,
                                    signed_bytes,
                                )
                                .await
                        }
                    },
                    |expected_sha, expected_bytes| {
                        let policy = chromium_policy.clone();
                        async move {
                            github::release::chromium::verify_public_chromium_download(
                                &policy,
                                &expected_sha,
                                expected_bytes,
                            )
                            .await
                        }
                    },
                )
                .await
                {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        tracing::error!(%err, "automatic Chromium runtime signing reconcile failed");
                        macos_auto::ReconcileOutcome::Idle
                    }
                };

                // Reconcile Conn Desktop strictly after Chromium in its own error-isolated
                // boundary reusing the single `signing_inspection` above (zero extra GitHub API
                // calls and zero fresh CEF network calls).
                let conn_mac_outcome = if let Some(inspection) = signing_inspection.as_ref() {
                    match macos_auto::reconcile_products(
                        &app_state,
                        release.settings.database_path(),
                        target_agent_sha.as_deref(),
                        inspection,
                        &[SigningProduct::ConnMac],
                        SigningTimeouts::default(),
                        || async {
                            let current = release
                                .settings
                                .current()
                                .ok()
                                .map(|version| version.commit);
                            gate.open(current.as_deref()).await
                        },
                        |candidate, staging_dir| {
                            let source = release.source.clone();
                            let api = app_state.github_api.clone();
                            let candidate = candidate.clone();
                            let staging_dir = staging_dir.to_path_buf();
                            async move {
                                source
                                    .download_signing_artifact_zip(&api, &candidate, &staging_dir)
                                    .await
                            }
                        },
                    )
                    .await
                    {
                        Ok(outcome) => outcome,
                        Err(err) => {
                            tracing::error!(%err, "automatic Conn signing reconcile failed");
                            macos_auto::ReconcileOutcome::Idle
                        }
                    }
                } else {
                    macos_auto::ReconcileOutcome::Idle
                };

                // Reconcile configured external-repo `macos_app` / `macos_binary` release pipelines
                // grouped by `(repository, branch, workflow_path)` inside an error-isolated
                // boundary so external repo failures NEVER pause Hub, Fleet, or Orbit releases.
                let external_outcome = reconcile_configured_external_pipelines(
                    &app_state,
                    &release,
                    &gate,
                    retry,
                )
                .await;

                // Reconcile automatic macOS app delivery (UpCloud S3 + `macos.app_install`) right
                // after Conn & external pipeline signing + S3 publish and on every normal
                // periodic/wake tick in its own error-isolated, non-blocking single-flight pass.
                let local_storage_root =
                    macos_auto::retention_storage_root(release.settings.database_path()).ok();
                app_delivery::spawn_reconcile(app_state.clone(), local_storage_root);

                Ok(merge_reconcile_outcomes(
                    merge_reconcile_outcomes(
                        merge_reconcile_outcomes(conn_server_tech_outcome, chromium_outcome),
                        conn_mac_outcome,
                    ),
                    external_outcome,
                ))
            },
            async |target_agent_sha, gate| {
                Ok(reconcile_configured_ios_pipelines(
                    &app_state,
                    &release,
                    target_agent_sha.as_deref(),
                    &gate,
                    retry,
                )
                .await)
            },
        )
        .await;
        let mut wake_handover_replicas = false;
        let pending = match result {
            Ok(Work::Hub(operation)) => {
                source_retry.reset();
                super::start(&app_state, operation);
                None
            }
            Ok(Work::Fleet(admitted)) => {
                source_retry.reset();
                let id = admitted.operation.id;
                admitted.start(&app_state);
                Some(WaitFor::Fleet(id))
            }
            Ok(Work::Recheck) => {
                source_retry.reset();
                continue;
            }
            Ok(Work::SourceUnavailable) => {
                wake_handover_replicas = true;
                let work =
                    resolve_source_retry(webhook_configured, &mut source_retry, Instant::now());
                work_to_wait_for(work)
            }
            Ok(work) => {
                source_retry.reset();
                wake_handover_replicas = !matches!(work, Work::WaitForFleet(_));
                work_to_wait_for(work)
            }
            Err(err) => {
                tracing::error!(%err, "check automatic Hub releases");
                wake_handover_replicas = true;
                None
            }
        };
        // Only when an actual automatic Hub handover tick did not launch a Linux fleet
        // converge (e.g. no eligible Linux nodes or a transient source error), wake deferred
        // replica refreshes at most once per handover SHA — never on steady-state ticks or timers.
        if wake_handover_replicas
            && let Some(sha) = handover_sha
            && woke_handover_replicas_for.as_deref() != Some(sha.as_str())
        {
            woke_handover_replicas_for = Some(sha);
            if let Some(retry_deferred) = app_state.hooks.retry_deferred_replicas {
                retry_deferred(app_state.clone());
            }
        }
        if let Some(pending) = pending {
            tokio::select! {
                () = wait(&release.wake, &mut fallback, webhook_configured) => {
                    source_retry.reset();
                }
                result = pending.ready(&app_state) => {
                    if let Err(err) = result {
                        tracing::error!(%err, "wait for fleet rollout");
                        wait(&release.wake, &mut fallback, webhook_configured).await;
                        source_retry.reset();
                    }
                }
            }
        } else {
            wait(&release.wake, &mut fallback, webhook_configured).await;
            source_retry.reset();
        }
    }
}

/// Rechecks the state that allowed an automatic admission before the source read.
struct Gate<'a> {
    revision: i64,
    sha: Option<&'a str>,
    current: &'a (dyn Fn() -> Option<String> + Send + Sync),
}

impl Gate<'_> {
    async fn open(&self) -> Result<bool> {
        Ok(state().await?.revision == self.revision
            && !records::active().await?
            && (self.current)().as_deref() == self.sha)
    }

    fn signing(&self) -> SigningGate {
        SigningGate {
            revision: self.revision,
            expected_sha: self.sha.map(str::to_owned),
        }
    }
}

/// Owned admission fence handed to automatic macOS signing reconciliation so it can recheck
/// automation revision, active release records, and deployed Hub SHA right before dispatch.
#[derive(Clone, Debug)]
pub(super) struct SigningGate {
    revision: i64,
    expected_sha: Option<String>,
}

impl SigningGate {
    pub(super) async fn open(&self, current_sha: Option<&str>) -> Result<bool> {
        Ok(state().await?.revision == self.revision
            && !records::active().await?
            && current_sha == self.expected_sha.as_deref())
    }
}

/// Read GitHub outside each transaction and fence admissions against concurrent control and release changes.
#[cfg(test)]
async fn tick<I, A, P>(
    app_state: &AppState,
    current: impl Fn() -> Option<String> + Send + Sync,
    inspect: impl FnOnce(String, HashSet<String>) -> I + Send,
    newer_agent: impl FnOnce(Option<String>) -> A + Send,
    resolve_pin: impl FnMut(String, github::release::Platform) -> P + Send,
) -> Result<Work>
where
    I: Future<Output = github::Result<Inspection>> + Send,
    A: Future<Output = github::Result<Option<String>>> + Send,
    P: Future<Output = ApiResult<fleet::ResolvedPin>> + Send,
{
    tick_with_signing(
        app_state,
        current,
        inspect,
        newer_agent,
        resolve_pin,
        async |_| Ok(fleet::MigrationEligibility::Eligible),
        async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
        async |_, _| Ok(ios_auto::IosDeliveryReconcileOutcome::idle()),
    )
    .await
}

#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "injectable GitHub, pin, migration, signing, and iOS delivery hooks for deterministic tests"
)]
async fn tick_with_signing<I, A, P, M, MF, S, R>(
    app_state: &AppState,
    current: impl Fn() -> Option<String> + Send + Sync,
    inspect: impl FnOnce(String, HashSet<String>) -> I + Send,
    newer_agent: impl FnOnce(Option<String>) -> A + Send,
    resolve_pin: impl FnMut(String, github::release::Platform) -> P + Send,
    darwin_migration_eligibility: M,
    reconcile_signing: impl FnOnce(Option<String>, SigningGate) -> S + Send,
    reconcile_ios_delivery: impl FnOnce(Option<String>, SigningGate) -> R + Send,
) -> Result<Work>
where
    I: Future<Output = github::Result<Inspection>> + Send,
    A: Future<Output = github::Result<Option<String>>> + Send,
    P: Future<Output = ApiResult<fleet::ResolvedPin>> + Send,
    M: FnMut(String) -> MF + Send,
    MF: Future<Output = Result<fleet::MigrationEligibility>> + Send,
    S: Future<Output = Result<macos_auto::ReconcileOutcome>> + Send,
    R: Future<Output = Result<ios_auto::IosDeliveryReconcileOutcome>> + Send,
{
    tick_with_signing_gates(
        app_state,
        current,
        inspect,
        newer_agent,
        resolve_pin,
        darwin_migration_eligibility,
        async |_| Ok(fleet::MigrationEligibility::Ineligible),
        reconcile_signing,
        reconcile_ios_delivery,
    )
    .await
}

/// Test wrapper accepting plain [`github::Result`] closures for `inspect` and `newer_agent`.
#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "injectable GitHub, pin, migration, app-bundle, signing, and iOS delivery hooks for deterministic tests"
)]
async fn tick_with_signing_gates<I, A, P, M, MF, B, BF, S, R>(
    app_state: &AppState,
    current: impl Fn() -> Option<String> + Send + Sync,
    inspect: impl FnOnce(String, HashSet<String>) -> I + Send,
    newer_agent: impl FnOnce(Option<String>) -> A + Send,
    resolve_pin: impl FnMut(String, github::release::Platform) -> P + Send,
    darwin_migration_eligibility: M,
    darwin_app_bundle_eligibility: B,
    reconcile_signing: impl FnOnce(Option<String>, SigningGate) -> S + Send,
    reconcile_ios_delivery: impl FnOnce(Option<String>, SigningGate) -> R + Send,
) -> Result<Work>
where
    I: Future<Output = github::Result<Inspection>> + Send,
    A: Future<Output = github::Result<Option<String>>> + Send,
    P: Future<Output = ApiResult<fleet::ResolvedPin>> + Send,
    M: FnMut(String) -> MF + Send,
    MF: Future<Output = Result<fleet::MigrationEligibility>> + Send,
    B: FnMut(String) -> BF + Send,
    BF: Future<Output = Result<fleet::MigrationEligibility>> + Send,
    S: Future<Output = Result<macos_auto::ReconcileOutcome>> + Send,
    R: Future<Output = Result<ios_auto::IosDeliveryReconcileOutcome>> + Send,
{
    tick_inner(
        app_state,
        current,
        inspect,
        newer_agent,
        resolve_pin,
        darwin_migration_eligibility,
        darwin_app_bundle_eligibility,
        reconcile_signing,
        reconcile_ios_delivery,
    )
    .await
}

/// Read GitHub outside each transaction and fence admissions against concurrent control and release changes,
/// then reconcile automatic macOS release signing and iOS delivery when enabled, adopted, unpaused, and idle.
#[expect(
    clippy::too_many_arguments,
    reason = "injectable GitHub, pin, migration, app-bundle, signing, and iOS delivery hooks for deterministic tests"
)]
async fn tick_inner<I, A, P, M, MF, B, BF, S, R>(
    app_state: &AppState,
    current: impl Fn() -> Option<String> + Send + Sync,
    inspect: impl FnOnce(String, HashSet<String>) -> I + Send,
    newer_agent: impl FnOnce(Option<String>) -> A + Send,
    resolve_pin: impl FnMut(String, github::release::Platform) -> P + Send,
    darwin_migration_eligibility: M,
    darwin_app_bundle_eligibility: B,
    reconcile_signing: impl FnOnce(Option<String>, SigningGate) -> S + Send,
    reconcile_ios_delivery: impl FnOnce(Option<String>, SigningGate) -> R + Send,
) -> Result<Work>
where
    I: Future<Output = github::Result<Inspection>> + Send,
    A: Future<Output = github::Result<Option<String>>> + Send,
    P: Future<Output = ApiResult<fleet::ResolvedPin>> + Send,
    M: FnMut(String) -> MF + Send,
    MF: Future<Output = Result<fleet::MigrationEligibility>> + Send,
    B: FnMut(String) -> BF + Send,
    BF: Future<Output = Result<fleet::MigrationEligibility>> + Send,
    S: Future<Output = Result<macos_auto::ReconcileOutcome>> + Send,
    R: Future<Output = Result<ios_auto::IosDeliveryReconcileOutcome>> + Send,
{
    let before = state().await?;
    if let Some(work) = fleet::settle(&before.fleet).await? {
        return Ok(work);
    }
    if !before.enabled || records::active().await? {
        return Ok(Work::Idle);
    }
    let fleet_pause = match &before.pause {
        None => None,
        Some(pause) if pause.reason == PauseReason::FleetRolloutFailed => Some(pause),
        // Safety invariant: never auto-resume Hub self-deploy failures, rollbacks, or manual
        // deploys. Only `fleet_rollout_failed` may auto-heal on a strictly newer verified commit.
        Some(_) => return Ok(Work::Idle),
    };
    let deployed = current();
    let mut gate = Gate {
        revision: before.revision,
        sha: deployed.as_deref(),
        current: &current,
    };
    let Some(sha) = &deployed else {
        if fleet_pause.is_none() {
            db::transaction(async |_| {
                if gate.open().await? {
                    save_tick(&Tick::new(TickResult::NotAdopted), None).await?;
                }
                Ok(())
            })
            .await?;
        }
        return Ok(Work::Idle);
    };

    let agent_sha = if let Some(pause) = fleet_pause {
        if let Some(due) = download_retry().await? {
            return Ok(Work::RetrySource(due));
        }
        let inspection = match inspect(sha.clone(), records::failed_commits().await?).await {
            Ok(inspection) => inspection,
            Err(error) => {
                tracing::warn!(%error, "could not check main for a newer release while paused");
                return Ok(source_error_work(&error));
            }
        };
        if let Some(target) = inspection
            .green
            .filter(|target| target != sha && target != &pause.sha)
        {
            let work = db::transaction(async |_| {
                if !gate.open().await? {
                    return Ok(Some(Work::Idle));
                }
                // The pause stays until the release it makes way for is admitted.
                if let Some(converge) = fleet::open_converge().await? {
                    return Ok(Some(Work::WaitForFleet(converge)));
                }
                let Some(node) = access::hub_node(app_state).await? else {
                    return Ok(Some(Work::Idle));
                };
                if !clear_fleet_pause(before.revision).await? {
                    return Ok(Some(Work::Idle));
                }
                tracing::info!(
                    paused_sha = %pause.sha,
                    new_sha = %target,
                    "auto-healing fleet_rollout_failed pause for newer verified green commit on main"
                );
                let (op, record) = records::admit(
                    &node,
                    Admission {
                        commit: &target,
                        previous: sha,
                        trigger: Trigger::Auto,
                        restore_from: None,
                    },
                )
                .await?;
                audit(
                    "hub:auto-release:deploy",
                    &node,
                    &record,
                    202,
                    json!({"sha": target}),
                )
                .await?;
                let mut check = Tick::new(TickResult::Queued);
                check.sha = Some(target);
                check.record = Some(record.id);
                save_tick(&check, Some(&inspection.head)).await?;
                Ok(Some(Work::Hub(op)))
            })
            .await?;
            if let Some(work) = work {
                return Ok(work);
            }
        }
        let paused_agent_sha = before.fleet.latest_agent_sha();
        let agent_baseline = paused_agent_sha
            .map(str::to_owned)
            .or_else(|| before.fleet.last_rolled_out_agent_sha.clone());
        let newer = match newer_agent(agent_baseline).await {
            Ok(newer) => newer.filter(|candidate| {
                candidate != &pause.sha
                    && Some(candidate.as_str()) != paused_agent_sha
                    && Some(candidate.as_str()) != before.fleet.last_rolled_out_agent_sha.as_deref()
            }),
            Err(error) => {
                tracing::warn!(%error, "could not check main for a newer agent release while paused");
                return Ok(source_error_work(&error));
            }
        };
        let Some(new_agent) = newer else {
            return Ok(Work::Idle);
        };
        let cleared = db::transaction(async |_| {
            if !gate.open().await? {
                return Ok(false);
            }
            clear_fleet_pause(before.revision).await
        })
        .await?;
        if !cleared {
            return Ok(Work::Idle);
        }
        tracing::info!(
            paused_sha = %pause.sha,
            paused_agent_sha = ?paused_agent_sha,
            new_agent_sha = %new_agent,
            "auto-healing fleet_rollout_failed pause for newer verified green agent commit on main"
        );
        gate.revision = before.revision + 1;
        Some(new_agent)
    } else {
        // Finish a verified automatic handover before admitting another Hub release, unless that handover only waits
        // for busy nodes: the newer release then brings its own.
        let handover = before.fleet.hub_changed(sha)
            && records::verified(sha)
                .await?
                .is_some_and(|record| record.trigger == Trigger::Auto)
            && db::list_nodes(None, i64::MAX as usize)
                .await?
                .iter()
                .any(|node| fleet::eligible(app_state, node) && fleet::converges(node));
        let waiting = handover && before.fleet.waits_for_nodes(sha);
        let download_retry = download_retry().await?;
        if !handover && let Some(due) = download_retry {
            return Ok(Work::RetrySource(due));
        }
        if download_retry.is_none() && (!handover || waiting) {
            let inspection = inspect(sha.clone(), records::failed_commits().await?).await;
            let work = db::transaction(async |_| {
                if !gate.open().await? {
                    return Ok(Some(Work::Idle));
                }
                match inspection {
                    Ok(inspection) => {
                        let mut check = Tick::new(TickResult::UpToDate);
                        let mut work = None;
                        if let Some(target) = inspection.green.filter(|target| target != sha) {
                            // Never restart the Hub under a converge. The release comes once it ended.
                            if let Some(converge) = fleet::open_converge().await? {
                                return Ok(Some(Work::WaitForFleet(converge)));
                            }
                            check.sha = Some(target.clone());
                            if let Some(node) = access::hub_node(app_state).await? {
                                let (op, record) = records::admit(
                                    &node,
                                    Admission {
                                        commit: &target,
                                        previous: sha,
                                        trigger: Trigger::Auto,
                                        restore_from: None,
                                    },
                                )
                                .await?;
                                audit(
                                    "hub:auto-release:deploy",
                                    &node,
                                    &record,
                                    202,
                                    json!({"sha": target}),
                                )
                                .await?;
                                check.result = TickResult::Queued;
                                check.record = Some(record.id);
                                work = Some(Work::Hub(op));
                            } else {
                                check.result = TickResult::NotAdopted;
                                work = Some(Work::Idle);
                            }
                        }
                        save_tick(&check, Some(&inspection.head)).await?;
                        Ok(work)
                    }
                    Err(error) => {
                        record_source_error(&error, None).await?;
                        Ok(Some(source_error_work(&error)))
                    }
                }
            })
            .await?;
            if let Some(work) = work {
                return Ok(work);
            }
        }

        let previous_agent = before.fleet.last_rolled_out_agent_sha.clone();
        match newer_agent(previous_agent.clone()).await {
            Ok(newer) => newer.or(previous_agent),
            Err(error) => {
                let work = db::transaction(async |_| {
                    if !gate.open().await? {
                        return Ok(Work::Idle);
                    }
                    record_source_error(&error, None).await?;
                    Ok(source_error_work(&error))
                })
                .await?;
                return Ok(work);
            }
        }
    };
    let rollout = fleet::roll_out(
        app_state,
        &before.fleet,
        sha,
        agent_sha.as_deref(),
        &gate,
        resolve_pin,
        darwin_migration_eligibility,
        darwin_app_bundle_eligibility,
    )
    .await?;
    if !matches!(rollout.work, Work::Idle) {
        return Ok(rollout.work);
    }
    if !gate.open().await? {
        return Ok(Work::Idle);
    }
    let ios_outcome = match reconcile_ios_delivery(agent_sha.clone(), gate.signing()).await {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::warn!(%error, "could not reconcile automated iOS delivery");
            ios_auto::IosDeliveryReconcileOutcome::idle()
        }
    };
    let ios_retry = ios_outcome.retry_after;
    if !gate.open().await? {
        return Ok(Work::Idle);
    }
    let signing_work = match reconcile_signing(agent_sha, gate.signing()).await? {
        macos_auto::ReconcileOutcome::Idle => Work::Idle,
        macos_auto::ReconcileOutcome::RecheckFleet => Work::Recheck,
        macos_auto::ReconcileOutcome::WaitForMiniNode => {
            match orbit_hub_core::macos_signing::signing_node_hint(app_state) {
                Some(node) => Work::Busy(vec![node]),
                None => Work::Idle,
            }
        }
        macos_auto::ReconcileOutcome::WaitForMiniSigning => Work::WaitForMacosSigning,
        macos_auto::ReconcileOutcome::WaitForMiniPresence(presence) => {
            Work::WaitForMiniPresence(presence)
        }
        macos_auto::ReconcileOutcome::RetryAfter { deadline, presence } => {
            Work::RetryMacosSigning { deadline, presence }
        }
    };
    Ok(combine_walker_work(
        signing_work,
        ios_retry,
        rollout.macos_wait,
    ))
}

fn merge_reconcile_outcomes(
    first: macos_auto::ReconcileOutcome,
    second: macos_auto::ReconcileOutcome,
) -> macos_auto::ReconcileOutcome {
    use macos_auto::ReconcileOutcome;
    match (first, second) {
        (ReconcileOutcome::RecheckFleet, _) | (_, ReconcileOutcome::RecheckFleet) => {
            ReconcileOutcome::RecheckFleet
        }
        (ReconcileOutcome::WaitForMiniSigning, _) | (_, ReconcileOutcome::WaitForMiniSigning) => {
            ReconcileOutcome::WaitForMiniSigning
        }
        (ReconcileOutcome::WaitForMiniNode, _) | (_, ReconcileOutcome::WaitForMiniNode) => {
            ReconcileOutcome::WaitForMiniNode
        }
        (
            ReconcileOutcome::RetryAfter {
                deadline: d1,
                presence: p1,
            },
            ReconcileOutcome::RetryAfter { deadline: d2, .. },
        ) => ReconcileOutcome::RetryAfter {
            deadline: d1.min(d2),
            presence: p1,
        },
        (ReconcileOutcome::RetryAfter { deadline, presence }, _)
        | (_, ReconcileOutcome::RetryAfter { deadline, presence }) => {
            ReconcileOutcome::RetryAfter { deadline, presence }
        }
        (ReconcileOutcome::WaitForMiniPresence(p), _)
        | (_, ReconcileOutcome::WaitForMiniPresence(p)) => ReconcileOutcome::WaitForMiniPresence(p),
        (ReconcileOutcome::Idle, ReconcileOutcome::Idle) => ReconcileOutcome::Idle,
    }
}

fn combine_walker_work(
    signing_work: Work,
    ios_retry: Option<Instant>,
    macos_wait: fleet::MacosWait,
) -> Work {
    if matches!(signing_work, Work::Recheck) {
        return Work::Recheck;
    }
    let merged = match ios_retry {
        None => signing_work,
        Some(ios_deadline) => match signing_work {
            Work::Idle => Work::RetryIosDelivery {
                deadline: ios_deadline,
            },
            Work::WaitForMiniPresence(presence) => Work::RetryMacosSigning {
                deadline: ios_deadline,
                presence,
            },
            Work::RetryMacosSigning { deadline, presence } => Work::RetryMacosSigning {
                deadline: deadline.min(ios_deadline),
                presence,
            },
            Work::Busy(nodes) => Work::BusyWithDeadline {
                nodes,
                deadline: ios_deadline,
            },
            Work::WaitForMacosSigning => Work::WaitForMacosSigningWithDeadline(ios_deadline),
            other => other,
        },
    };
    match macos_wait {
        fleet::MacosWait::Idle | fleet::MacosWait::DeferredRetryable => merged,
        fleet::MacosWait::Wait {
            nodes,
            presence,
            deadline: macos_deadline,
        } => match merged {
            Work::Idle => Work::WaitForMacosRollout {
                nodes,
                presence,
                signing: None,
                deadline: macos_deadline,
            },
            Work::RetryIosDelivery { deadline } => Work::WaitForMacosRollout {
                nodes,
                presence,
                signing: None,
                deadline: Some(match macos_deadline {
                    Some(d) => d.min(deadline),
                    None => deadline,
                }),
            },
            other => Work::WaitForMacosRollout {
                nodes,
                presence,
                signing: Some(Box::new(other)),
                deadline: macos_deadline,
            },
        },
    }
}

async fn record_source_error(error: &github::GitHubError, head: Option<&str>) -> Result<()> {
    tracing::warn!(%error, "could not check main for a release");
    let mut check = Tick::new(TickResult::SourceUnavailable);
    check.error_code = Some("hub.release_source_unavailable".into());
    check.message = Some(error.to_string());
    save_tick(&check, head).await
}

#[cfg(test)]
pub(super) async fn is_paused() -> Result<bool> {
    Ok(state().await?.pause.is_some())
}

#[cfg(test)]
pub(super) async fn tick_for_signing_test<I, A, P, S>(
    app_state: &AppState,
    current: impl Fn() -> Option<String> + Send + Sync,
    inspect: impl FnOnce(String, HashSet<String>) -> I + Send,
    newer_agent: impl FnOnce(Option<String>) -> A + Send,
    mut resolve_pin: impl FnMut(String, github::release::Platform) -> P + Send,
    reconcile_signing: impl FnOnce(Option<String>, SigningGate) -> S + Send,
) -> Result<bool>
where
    I: Future<Output = github::Result<Inspection>> + Send,
    A: Future<Output = github::Result<Option<String>>> + Send,
    P: Future<Output = ApiResult<db::tools::Release>> + Send,
    S: Future<Output = Result<macos_auto::ReconcileOutcome>> + Send,
{
    Ok(matches!(
        tick_with_signing(
            app_state,
            current,
            inspect,
            newer_agent,
            move |commit, platform| {
                let fut = resolve_pin(commit, platform);
                async move { fut.await.map(fleet::ResolvedPin::linux) }
            },
            async |_| Ok(fleet::MigrationEligibility::Eligible),
            reconcile_signing,
            async |_, _| Ok(ios_auto::IosDeliveryReconcileOutcome::idle()),
        )
        .await?,
        Work::Hub(_)
    ))
}

#[cfg(test)]
async fn tick_hub<I>(
    app_state: &AppState,
    current: impl Fn() -> Option<String> + Send + Sync,
    inspect: impl FnOnce(String, HashSet<String>) -> I + Send,
) -> Result<Option<Operation>>
where
    I: Future<Output = github::Result<Inspection>> + Send,
{
    match tick(
        app_state,
        current,
        inspect,
        async |_| -> github::Result<Option<String>> { panic!("unexpected agent lookup") },
        async |_, _| panic!("unexpected pin lookup"),
    )
    .await?
    {
        Work::Hub(op) => Ok(Some(op)),
        Work::Idle => Ok(None),
        work => panic!("unexpected work: {work:?}"),
    }
}

#[cfg(test)]
mod webhook_tests;

#[cfg(test)]
mod tests {
    use laravel::Application;

    use super::*;
    use crate::api::tests::{SERVING_NODE, record_serving};

    const CURRENT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const GREEN: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";

    #[laravel::test(app = crate::app::testing)]
    async fn tick_admits_a_native_release_and_does_not_admit_a_second(app: Application) {
        record_serving().await;
        let app_state = crate::api::tests::state(&app).await;
        change(Change::Enable).await.unwrap();
        let current = || Some(CURRENT.into());
        let op = tick_hub(&app_state, current, async |sha, failed: HashSet<String>| {
            assert_eq!(sha, CURRENT);
            assert!(failed.is_empty());
            Ok(Inspection {
                head: HEAD.into(),
                green: Some(GREEN.into()),
            })
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(op.kind, super::super::KIND);
        let rec = records::by_operation(op.id).await.unwrap().unwrap();
        assert_eq!(rec.trigger, Trigger::Auto);
        assert_eq!(rec.sha, GREEN);
        assert_eq!(rec.previous, CURRENT);
        let state = state().await.unwrap();
        assert_eq!(state.branch_head.as_deref(), Some(HEAD));
        let last = state.last_tick.unwrap();
        assert_eq!(last.result, TickResult::Queued);
        assert_eq!(last.record, Some(rec.id));
        assert!(
            tick_hub(&app_state, current, |_, _| async {
                panic!("a release is active")
            })
            .await
            .unwrap()
            .is_none()
        );
        let audit = db::activities::list(
            &db::activities::Filter {
                command: Some("hub:auto-release:deploy"),
                ..Default::default()
            },
            2,
        )
        .await
        .unwrap();
        assert_eq!(audit.len(), 1);
        assert_eq!(
            audit[0].operation_id.as_deref(),
            Some(op.id.to_string().as_str())
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn disabling_during_a_check_fences_its_admission(app: Application) {
        record_serving().await;
        let app_state = crate::api::tests::state(&app).await;
        change(Change::Enable).await.unwrap();

        let op = tick_hub(
            &app_state,
            || Some(CURRENT.into()),
            async |_, _| {
                change(Change::Disable).await.unwrap();
                change(Change::Enable).await.unwrap();
                Ok(Inspection {
                    head: GREEN.into(),
                    green: Some(GREEN.into()),
                })
            },
        )
        .await
        .unwrap();

        assert!(op.is_none());
        assert!(!records::active().await.unwrap());
        assert!(state().await.unwrap().last_tick.is_none());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn an_older_manual_deploy_pauses_before_switching_and_stays_paused(_app: Application) {
        orbit_hub_core::testing::record_serving().await;
        let (op, record) = db::transaction(async |_| {
            records::admit(
                SERVING_NODE,
                Admission {
                    commit: CURRENT,
                    trigger: Trigger::Deploy,
                    previous: GREEN,
                    restore_from: None,
                },
            )
            .await
        })
        .await
        .unwrap();
        super::super::begin(&record, &op.node, async { Ok(true) })
            .await
            .unwrap();
        let pause = state().await.unwrap().pause.unwrap();
        assert_eq!(pause.reason, PauseReason::ManualDeploy);
        assert_eq!(pause.sha, CURRENT);

        db::transaction(async |_| {
            let result = super::super::ResultRecord::verified("/test/backup".into());
            records::finish(op.id, &result, Utc::now()).await?;
            settled(&op.node, &records::by_operation(op.id).await?.unwrap()).await
        })
        .await
        .unwrap();
        assert_eq!(
            state().await.unwrap().pause.unwrap().record,
            Some(record.id)
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn both_signing_and_ios_delivery_walkers_run_safely_and_merge_retry_deadlines(
        app: Application,
    ) {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        record_serving().await;
        let app_state = crate::api::tests::state(&app).await;
        change(Change::Enable).await.unwrap();

        let signing_calls = Arc::new(AtomicUsize::new(0));
        let ios_calls = Arc::new(AtomicUsize::new(0));
        let earlier = Instant::now() + Duration::from_secs(15);
        let later = Instant::now() + Duration::from_secs(90);
        let snap = macos_auto::snapshot_mini_presence(&app_state);

        let sc = Arc::clone(&signing_calls);
        let ic = Arc::clone(&ios_calls);
        let work = tick_with_signing(
            &app_state,
            || Some(CURRENT.into()),
            async |_, _| {
                Ok(Inspection {
                    head: CURRENT.into(),
                    green: None,
                })
            },
            async |_| Ok(None),
            async |_, _| panic!("unexpected pin lookup"),
            async |_| Ok(fleet::MigrationEligibility::Eligible),
            async move |_, _| {
                sc.fetch_add(1, Ordering::SeqCst);
                Ok(macos_auto::ReconcileOutcome::RetryAfter {
                    deadline: later,
                    presence: snap,
                })
            },
            async move |_, _| {
                ic.fetch_add(1, Ordering::SeqCst);
                Ok(ios_auto::IosDeliveryReconcileOutcome::retry_after(earlier))
            },
        )
        .await
        .unwrap();

        assert_eq!(signing_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ios_calls.load(Ordering::SeqCst), 1);
        match work {
            Work::RetryMacosSigning { deadline, .. } => assert_eq!(deadline, earlier),
            other => {
                panic!("expected merged RetryMacosSigning with earlier deadline, got {other:?}")
            }
        }

        // An iOS delivery walker error must never block signing or pause release automation.
        let work = tick_with_signing(
            &app_state,
            || Some(CURRENT.into()),
            async |_, _| {
                Ok(Inspection {
                    head: CURRENT.into(),
                    green: None,
                })
            },
            async |_| Ok(None),
            async |_, _| panic!("unexpected pin lookup"),
            async |_| Ok(fleet::MigrationEligibility::Eligible),
            async |_, _| Ok(macos_auto::ReconcileOutcome::WaitForMiniSigning),
            async |_, _| Err(laravel::Error::msg("transient ios delivery db hiccup")),
        )
        .await
        .unwrap();
        assert!(matches!(work, Work::WaitForMacosSigning));
        assert!(!is_paused().await.unwrap());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn hub_rollback_release_failed_and_manual_pauses_are_never_auto_cleared_by_newer_commit(
        app: Application,
    ) {
        record_serving().await;
        let app_state = crate::api::tests::state(&app).await;
        let release = super::super::service().await.unwrap();
        change(Change::Enable).await.unwrap();
        let signal = GitHubWebhookSignal {
            repository: "hardimpactdev/orbit".into(),
            event: GitHubWebhookEvent::CheckSuite {
                branch: Some(BRANCH.into()),
                sha: HEAD.into(),
                conclusion: "success".into(),
            },
        };

        for reason in [
            PauseReason::Rollback,
            PauseReason::ReleaseFailed,
            PauseReason::ManualDeploy,
        ] {
            let (op, record) = db::transaction(async |_| {
                records::admit(
                    SERVING_NODE,
                    Admission {
                        commit: CURRENT,
                        trigger: Trigger::Deploy,
                        previous: CURRENT,
                        restore_from: None,
                    },
                )
                .await
            })
            .await
            .unwrap();
            db::transaction(async |_| {
                let res = super::super::ResultRecord::verified("/test/backup".into());
                records::finish(op.id, &res, Utc::now()).await?;
                pause(SERVING_NODE, &record, reason).await
            })
            .await
            .unwrap();

            assert_eq!(state().await.unwrap().pause.unwrap().reason, reason);
            // Webhooks must NOT wake automation while paused for non-fleet reasons.
            assert!(
                !webhook(&release, &signal).await.unwrap(),
                "{reason:?} pause must not be woken by webhook"
            );
            // Even when a strictly newer green commit exists on main, tick MUST stay Idle and
            // MUST NOT clear the pause (never even calling inspect/newer_agent).
            let work = tick(
                &app_state,
                || Some(CURRENT.into()),
                async |_, _| panic!("inspect must not run while paused for {reason:?}"),
                async |_| panic!("newer_agent must not run while paused for {reason:?}"),
                async |_, _| panic!("resolve_pin must not run while paused for {reason:?}"),
            )
            .await
            .unwrap();
            assert!(matches!(work, Work::Idle), "{reason:?}");
            assert_eq!(
                state().await.unwrap().pause.unwrap().reason,
                reason,
                "{reason:?} pause must never be auto-cleared"
            );

            // Even calling clear_fleet_pause directly MUST refuse non-fleet pauses at the SQL layer.
            let rev = state().await.unwrap().revision;
            assert!(
                !clear_fleet_pause(rev).await.unwrap(),
                "SQL guard must refuse clearing {reason:?}"
            );
            assert_eq!(state().await.unwrap().pause.unwrap().reason, reason);

            change(Change::Resume).await.unwrap();
        }

        // Contrast: a `fleet_rollout_failed` pause when enabled DOES wake on a green main webhook
        // and auto-heals when a strictly newer verified green commit arrives.
        db::transaction(async |_| pause_fleet(CURRENT, Some("role.converge_failed")).await)
            .await
            .unwrap();
        assert!(
            webhook(&release, &signal).await.unwrap(),
            "fleet_rollout_failed pause must wake on green main webhook to check for newer commit"
        );
        // Same commit stays paused.
        let work = tick(
            &app_state,
            || Some(CURRENT.into()),
            async |_, _| {
                Ok(Inspection {
                    head: CURRENT.into(),
                    green: Some(CURRENT.into()),
                })
            },
            async |_| Ok(None),
            async |_, _| panic!("unexpected pin lookup"),
        )
        .await
        .unwrap();
        assert!(matches!(work, Work::Idle));
        assert_eq!(
            state().await.unwrap().pause.unwrap().reason,
            PauseReason::FleetRolloutFailed
        );
        // Strictly newer green commit clears the pause and admits the Hub release.
        let work = tick(
            &app_state,
            || Some(CURRENT.into()),
            async |_, _| {
                Ok(Inspection {
                    head: HEAD.into(),
                    green: Some(GREEN.into()),
                })
            },
            async |_| panic!("newer Hub commit already admitted"),
            async |_, _| panic!("unexpected pin lookup"),
        )
        .await
        .unwrap();
        assert!(matches!(work, Work::Hub(_)));
        assert!(!is_paused().await.unwrap());
    }

    /// Settles the admitted release of [`GREEN`] as failed with `code`, `ago` seconds in the past.
    async fn fail_release(op: &mut Operation, code: &str, ago: i64) {
        let failed = super::super::ResultRecord::failed(code, "test".into());
        super::super::finish_hub_release(op, Ok(json!(failed)))
            .await
            .unwrap();
        db::sql("UPDATE hub_releases SET updated_at = ?2 WHERE operation_id = ?1")
            .unwrap()
            .bind(op.id.to_string())
            .bind(db::ts(Utc::now() - chrono::TimeDelta::seconds(ago)))
            .update()
            .await
            .unwrap();
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_broken_off_download_retries_the_same_commit_and_only_a_bad_build_pauses(
        app: Application,
    ) {
        use super::super::{HUB_DOWNLOAD_UNAVAILABLE, prepare_error};
        use anyhow::Context as _;
        use github::GitHubError;

        // The code follows the download's own error, through the context that names it.
        for (error, code) in [
            (GitHubError::Unavailable, HUB_DOWNLOAD_UNAVAILABLE),
            (
                GitHubError::Invalid("release asset checksum"),
                "hub.release_prepare_failed",
            ),
            (GitHubError::Missing, "hub.release_prepare_failed"),
            (
                github::release::DOWNLOAD_REFUSED,
                "hub.release_prepare_failed",
            ),
        ] {
            let failed = Err::<(), _>(error).context("download").unwrap_err();
            assert_eq!(prepare_error(&failed), code);
        }

        record_serving().await;
        let app_state = crate::api::tests::state(&app).await;
        change(Change::Enable).await.unwrap();
        let admit = async || {
            tick(
                &app_state,
                || Some(CURRENT.into()),
                async |_, failed: HashSet<String>| {
                    assert!(failed.is_empty(), "the commit stays a candidate");
                    Ok(Inspection {
                        head: GREEN.into(),
                        green: Some(GREEN.into()),
                    })
                },
                async |_| panic!("the Hub release comes first"),
                async |_, _| panic!("unexpected pin lookup"),
            )
            .await
            .unwrap()
        };
        for wait in [60_u64, 120, 300, 900, 900] {
            let Work::Hub(mut op) = admit().await else {
                panic!("the commit is released again once its wait is over");
            };
            fail_release(&mut op, HUB_DOWNLOAD_UNAVAILABLE, 0).await;
            let after = state().await.unwrap();
            assert!(after.pause.is_none());
            assert_eq!(
                after.last_tick.unwrap().result,
                TickResult::SourceUnavailable
            );
            let Work::RetrySource(due) = admit().await else {
                panic!("the retry waits");
            };
            // A newer commit would meet the same outage, so it waits as well.
            let newer = tick(
                &app_state,
                || Some(CURRENT.into()),
                async |_, _| panic!("{HEAD} is not looked for before the wait is over"),
                async |_| panic!("unexpected agent lookup"),
                async |_, _| panic!("unexpected pin lookup"),
            )
            .await
            .unwrap();
            assert!(matches!(newer, Work::RetrySource(_)), "{newer:?}");
            let left = due - Instant::now();
            assert!(
                left <= Duration::from_secs(wait) && left > Duration::from_secs(wait - 30),
                "{left:?} of {wait}"
            );
            fail_release(&mut op, HUB_DOWNLOAD_UNAVAILABLE, wait as i64 + 1).await;
        }

        // A build that is itself bad still pauses, and is no candidate again.
        let Work::Hub(mut op) = admit().await else {
            panic!("released again");
        };
        fail_release(&mut op, "hub.release_prepare_failed", 0).await;
        assert_eq!(
            state().await.unwrap().pause.unwrap().reason,
            PauseReason::ReleaseFailed
        );
        assert_eq!(
            records::failed_commits().await.unwrap(),
            HashSet::from([GREEN.to_owned()])
        );
        assert!(download_retry().await.unwrap().is_none());
    }

    /// Admits a release of [`GREEN`], settles it with what `release` gives and answers the code it paused with.
    async fn paused_by(
        release: impl AsyncFnOnce(&Record) -> super::super::ResultRecord,
    ) -> Option<String> {
        change(Change::Resume).await.unwrap();
        assert!(state().await.unwrap().pause.is_none());
        let (mut op, record) = db::transaction(async |_| {
            records::admit(
                SERVING_NODE,
                Admission {
                    commit: GREEN,
                    trigger: Trigger::Auto,
                    previous: CURRENT,
                    restore_from: None,
                },
            )
            .await
        })
        .await
        .unwrap();
        let result = release(&record).await;
        super::super::finish_hub_release(&mut op, Ok(json!(result)))
            .await
            .unwrap();
        let pause = state().await.unwrap().pause.unwrap();
        assert_eq!(pause.reason, PauseReason::ReleaseFailed);
        assert_eq!(pause.record, Some(record.id));
        pause.error_code
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_failed_release_after_its_download_pauses_with_its_own_code() {
        use super::super::ResultRecord;
        record_serving().await;
        for (outcome, code) in [
            (Outcome::Failed, "hub.release_journal_invalid"),
            (Outcome::Failed, "hub.release_swap_failed"),
            (Outcome::Failed, "hub.release_rollback_failed"),
            (Outcome::SwitchedBack, "hub.release_switched_back"),
        ] {
            let paused = paused_by(async |_| {
                ResultRecord::error(outcome, code, "test".into(), Some("/test/backup".into()))
            });
            assert_eq!(paused.await.as_deref(), Some(code));
        }
    }

    /// The release job itself, with GitHub answering: what is wrong with the build pauses, and the log says where the
    /// download failed without the token, the storage's signed URL or an answer's body.
    #[laravel::test(app = crate::app::testing)]
    async fn a_bad_hub_download_pauses_and_logs_its_stage_without_secrets() {
        use laravel::http::client;
        use orbit_hub_test_support::github::{TEST_KEY, store_app};
        use std::sync::{Arc, Mutex};
        use tracing::instrument::WithSubscriber as _;

        #[derive(Clone, Default)]
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        record_serving().await;
        store_app(TEST_KEY).await;
        let releases = tempfile::tempdir().unwrap();
        let mut service = (*super::super::service().await.unwrap()).clone();
        service.settings = service.settings.with_releases_in(releases.path());
        service.settings.retain_release(CURRENT, b"hub");

        let name = format!("orbit-hub-{GREEN}-linux-x86_64");
        let listing = json!([
            {"id": 1, "name": name, "size": 3, "state": "uploaded"},
            {"id": 2, "name": format!("{name}.sha256"), "size": 140, "state": "uploaded"},
        ]);
        let checksum = format!("{}  {name}\n", "0".repeat(64));
        let signed = || {
            client::response().status(302).header(
                "location",
                "https://127.0.0.1:1/hub?sig=synthetic-signature",
            )
        };
        let refused = || client::response().status(403).body("raw-github-body");
        for (listing, binary, logged) in [
            (json!([]), client::sequence(), &[][..]),
            (
                json!({"message": "raw-github-body"}),
                client::sequence(),
                &["asset listing: malformed answer"],
            ),
            (
                listing.clone(),
                client::sequence().push("abc"),
                &["invalid release asset checksum"],
            ),
            // The storage is out of reach once. The next attempt meets a refusal, with a token this release minted.
            (
                listing,
                client::sequence().push(signed()).push(refused()),
                &[
                    "asset storage: no complete answer",
                    "asset download: HTTP 403",
                ],
            ),
        ] {
            crate::github::read_cache::resolve().await.unwrap().clear();
            let _http = client::fake()
                .with("*/installation", json!({"id": 5}))
                .with(
                    "*/access_tokens",
                    json!({
                        "token": "synthetic-token", "permissions": {"contents": "read"},
                        "expires_at": (Utc::now() + chrono::TimeDelta::minutes(55)).to_rfc3339(),
                    }),
                )
                .with("*/releases/tags/builds-main", json!({"id": 1}))
                .with("*/releases/1/assets?*", listing)
                .with("*/releases/assets/2", checksum.clone())
                .with("*/releases/assets/1", binary)
                .prevent_stray_requests();
            let log = Log::default();
            let writer = log.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            let paused = paused_by(async |record| {
                let result = super::super::release(&service, "https://api.github.com", record)
                    .with_subscriber(subscriber)
                    .await;
                assert!(!format!("{result:?}").contains("synthetic"));
                assert!(!format!("{result:?}").contains("raw-github-body"));
                result
            })
            .await;
            assert_eq!(paused.as_deref(), Some("hub.release_prepare_failed"));
            let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
            for line in logged {
                assert!(log.contains(line), "{line} in {log}");
            }
            for secret in ["synthetic-token", "synthetic-signature", "raw-github-body"] {
                assert!(!log.contains(secret), "{secret} in {log}");
            }
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn transient_github_unavailable_returns_source_unavailable_and_backs_off_in_webhook_mode(
        app: Application,
    ) {
        record_serving().await;
        let app_state = crate::api::tests::state(&app).await;
        change(Change::Enable).await.unwrap();

        // Transient GitHub outage on inspect returns Work::SourceUnavailable.
        let work = tick(
            &app_state,
            || Some(CURRENT.into()),
            async |_, _| Err(github::GitHubError::Unavailable),
            async |_| panic!("newer_agent must not run after inspect error"),
            async |_, _| panic!("resolve_pin must not run"),
        )
        .await
        .unwrap();
        assert!(matches!(work, Work::SourceUnavailable), "{work:?}");
        let last = state().await.unwrap().last_tick.unwrap();
        assert_eq!(last.result, TickResult::SourceUnavailable);
        assert_eq!(
            last.error_code.as_deref(),
            Some("hub.release_source_unavailable")
        );

        // Transient GitHub outage on newer_agent also returns Work::SourceUnavailable.
        let work = tick(
            &app_state,
            || Some(CURRENT.into()),
            async |_, _| {
                Ok(Inspection {
                    head: HEAD.into(),
                    green: None,
                })
            },
            async |_| Err(github::GitHubError::Unavailable),
            async |_, _| panic!("resolve_pin must not run"),
        )
        .await
        .unwrap();
        assert!(matches!(work, Work::SourceUnavailable), "{work:?}");

        // Permanent config error (e.g., Missing GitHub App) stays Work::Idle (no retry loop).
        let work = tick(
            &app_state,
            || Some(CURRENT.into()),
            async |_, _| Err(github::GitHubError::Missing),
            async |_| panic!("newer_agent must not run"),
            async |_, _| panic!("resolve_pin must not run"),
        )
        .await
        .unwrap();
        assert!(matches!(work, Work::Idle), "{work:?}");

        // Transient GitHub outage while auto-healing a fleet_rollout_failed pause also retries.
        db::transaction(async |_| pause_fleet(CURRENT, Some("role.converge_failed")).await)
            .await
            .unwrap();
        let work = tick(
            &app_state,
            || Some(CURRENT.into()),
            async |_, _| Err(github::GitHubError::Unavailable),
            async |_| panic!("newer_agent must not run"),
            async |_, _| panic!("resolve_pin must not run"),
        )
        .await
        .unwrap();
        assert!(matches!(work, Work::SourceUnavailable), "{work:?}");

        // Verify bounded exponential backoff schedule in webhook mode and reset on recovery.
        let base = Instant::now();
        let mut backoff = SourceRetryBackoff::default();
        for expected_secs in [60, 120, 300, 900, 900] {
            let retry_work = resolve_source_retry(true, &mut backoff, base);
            match retry_work {
                Work::RetrySource(deadline) => {
                    assert_eq!(
                        deadline.duration_since(base),
                        Duration::from_secs(expected_secs)
                    );
                    assert!(matches!(
                        work_to_wait_for(Work::RetrySource(deadline)),
                        Some(WaitFor::SourceRetry(d)) if d == deadline
                    ));
                }
                other => panic!("expected RetrySource, got {other:?}"),
            }
        }
        // Reset on success or explicit wake restarts at 60s.
        backoff.reset();
        match resolve_source_retry(true, &mut backoff, base) {
            Work::RetrySource(deadline) => {
                assert_eq!(deadline.duration_since(base), Duration::from_secs(60));
            }
            other => panic!("expected reset RetrySource(60s), got {other:?}"),
        }
        // In polling mode (webhook_configured == false), fallback interval handles retries.
        assert!(matches!(
            resolve_source_retry(false, &mut backoff, base),
            Work::Idle
        ));
        assert_eq!(backoff, SourceRetryBackoff::default());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn webhook_wakes_on_enabled_external_release_pipeline_and_ignores_disabled_or_unrelated(
        _app: Application,
    ) {
        use orbit_hub_core::release_pipelines::{
            NodeSelector, PipelineIosDelivery, PipelineKind, PipelineSigning, PipelineSource,
            PipelineStorage, ReleasePipeline, upsert_release_pipeline,
        };
        use orbit_proto::macos_signing::TargetId;

        change(Change::Enable).await.unwrap();

        let make_pipeline = |id: &str, repo: &str, branch: &str, enabled: bool| ReleasePipeline {
            id: TargetId::parse(id).expect("id"),
            kind: PipelineKind::MacosApp,
            enabled,
            package: None,
            display_name: None,
            source: PipelineSource {
                repository: repo.into(),
                branch: branch.into(),
                workflow_path: ".github/workflows/release.yml".into(),
                gate_jobs: vec!["Required checks".into()],
                build_job: "Build Acme".into(),
                attest_job: "Attest Acme".into(),
                verify_job: "Verify Acme".into(),
                verify_steps: vec!["Verify build provenance attestation".into()],
                verified_artifact_prefix: "acme-verified".into(),
                stage_artifact_prefix: None,
                unpinned_bootstrap_step: None,
                build_job_implies_signing_intent: true,
                build_after_checks_verdict: true,
                allowed_build_runner_labels: vec![],
                max_inner_payload_bytes: None,
            },
            signing: Some(PipelineSigning {
                target_id: TargetId::parse(id).expect("target"),
                node_selector: NodeSelector::default(),
                commit_plist_key: Some("AcmeSourceCommit".into()),
                helpers: vec![],
                identifier: None,
            }),
            storage: Some(PipelineStorage {
                artifact_key: format!("macos/{id}"),
                archive_filename: format!("{id}-macos-arm64.zip"),
                max_releases: Some(3),
            }),
            delivery: None,
            ios_delivery: None,
        };

        upsert_release_pipeline(&make_pipeline("acme-app", "acme/desktop-app", "main", true))
            .await
            .expect("upsert enabled");
        upsert_release_pipeline(&ReleasePipeline {
            id: TargetId::parse("acme-ios").expect("ios id"),
            kind: PipelineKind::IosDevice,
            enabled: true,
            package: None,
            display_name: None,
            source: PipelineSource {
                repository: "acme/mobile-app".into(),
                branch: "main".into(),
                workflow_path: ".github/workflows/ios.yml".into(),
                gate_jobs: vec!["Required checks".into()],
                build_job: "Build Acme iOS".into(),
                attest_job: "Attest Acme iOS".into(),
                verify_job: "Verify Acme iOS".into(),
                verify_steps: vec!["Verify build provenance attestation".into()],
                verified_artifact_prefix: "acme-ios-verified".into(),
                stage_artifact_prefix: None,
                unpinned_bootstrap_step: None,
                build_job_implies_signing_intent: true,
                build_after_checks_verdict: true,
                allowed_build_runner_labels: vec![],
                max_inner_payload_bytes: None,
            },
            signing: None,
            storage: None,
            delivery: None,
            ios_delivery: Some(PipelineIosDelivery {
                target_id: TargetId::parse("acme-ios").expect("target"),
                device_alias: "primary-phone".into(),
                node_selector: NodeSelector::default(),
                cooldown_secs: 900,
                debounce_secs: 120,
                debounce_max_wait_secs: 360,
            }),
        })
        .await
        .expect("upsert enabled ios_device");
        upsert_release_pipeline(&make_pipeline(
            "acme-disabled",
            "acme/disabled-app",
            "main",
            false,
        ))
        .await
        .expect("upsert disabled");

        let release = super::super::service().await.unwrap();

        // 1. Enabled external repo CheckSuite success on matching branch wakes automation
        //    (both macos_app and ios_device pipelines).
        for repo in ["acme/desktop-app", "acme/mobile-app"] {
            let woke = webhook(
                &release,
                &GitHubWebhookSignal {
                    repository: repo.into(),
                    event: GitHubWebhookEvent::CheckSuite {
                        branch: Some("main".into()),
                        conclusion: "success".into(),
                        sha: HEAD.into(),
                    },
                },
            )
            .await
            .unwrap();
            assert!(woke, "expected webhook wake for {repo}");
        }

        // 2. Enabled external repo CheckRun success on matching gate job wakes automation.
        let woke_check = webhook(
            &release,
            &GitHubWebhookSignal {
                repository: "acme/desktop-app".into(),
                event: GitHubWebhookEvent::CheckRun {
                    name: "Required checks".into(),
                    branch: Some("main".into()),
                    conclusion: "success".into(),
                    sha: HEAD.into(),
                },
            },
        )
        .await
        .unwrap();
        assert!(woke_check);

        // 3. Wrong branch, disabled pipeline, non-success conclusion, or unrelated repo is ignored.
        for signal in [
            GitHubWebhookSignal {
                repository: "acme/desktop-app".into(),
                event: GitHubWebhookEvent::CheckSuite {
                    branch: Some("feature".into()),
                    conclusion: "success".into(),
                    sha: HEAD.into(),
                },
            },
            GitHubWebhookSignal {
                repository: "acme/disabled-app".into(),
                event: GitHubWebhookEvent::CheckSuite {
                    branch: Some("main".into()),
                    conclusion: "success".into(),
                    sha: HEAD.into(),
                },
            },
            GitHubWebhookSignal {
                repository: "acme/desktop-app".into(),
                event: GitHubWebhookEvent::CheckSuite {
                    branch: Some("main".into()),
                    conclusion: "failure".into(),
                    sha: HEAD.into(),
                },
            },
            GitHubWebhookSignal {
                repository: "unrelated/repo".into(),
                event: GitHubWebhookEvent::CheckSuite {
                    branch: Some("main".into()),
                    conclusion: "success".into(),
                    sha: HEAD.into(),
                },
            },
        ] {
            assert!(
                !webhook(&release, &signal).await.unwrap(),
                "expected no wake for repo={}",
                signal.repository
            );
        }
    }
}
