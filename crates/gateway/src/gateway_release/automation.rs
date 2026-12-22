use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_gateway_core::state::{GitHubWebhookEvent, GitHubWebhookSignal};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    sync::Notify,
    time::{self, Instant, Interval, MissedTickBehavior},
};
use uuid::Uuid;

use super::app_delivery;
use super::macos_signing::auto as macos_auto;
use super::macos_signing::chromium as chromium_auto;
use super::polar as polar_auto;
use super::records::{self, Admission, Record, Trigger};
use super::station as station_auto;
use super::{Outcome, agent_assets, release_id};
use crate::db::{self, Operation, Result, activities::NewActivity};
use crate::github::release::{
    BRANCH, BUILDS_TAG, CHECK_TIMEOUT, CHECKS_VERDICT_JOB_NAME, Inspection,
    REQUIRED_CHECKS_JOB_NAME, SigningProduct,
};
use crate::{
    AppState, access,
    api::{ApiResult, converge},
    github,
    locks::{Key, ResourceKind},
};
use orbit_gateway_core::{
    api::constant_time_eq,
    macos_signing::{SigningTimeouts, hub_caller, lookup_retained_darwin_technician},
    release_assets::DARWIN_ASSET_NOT_READY,
};
use orbit_proto::macos_signing::{SIGNING_HOST, is_valid_source_commit};
use orbit_proto::polar_release::ApprovedPolarApp;

pub(super) mod fleet;
pub(crate) mod promoted;

const PERIOD: Duration = Duration::from_secs(5 * 60);
/// Bounded exponential backoff for transient GitHub unavailability (`GitHubError::Unavailable`) in
/// webhook mode so auto-release recovers automatically without needing another webhook.
const SOURCE_RETRY_BACKOFFS: [Duration; 4] = [
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
    Duration::from_secs(900),
];
const PATH: &str = "/api/v1/gateway/release-automation";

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

#[derive(Debug)]
enum InspectError {
    Source {
        error: github::GitHubError,
        head: Option<String>,
    },
    Promotion {
        code: &'static str,
        message: String,
        head: Option<String>,
    },
}

impl InspectError {
    fn from_select(error: promoted::SelectError, head: Option<String>) -> Self {
        match error {
            promoted::SelectError::Source(error) => Self::Source { error, head },
            promoted::SelectError::Promotion { code, message } => Self::Promotion {
                code,
                message,
                head,
            },
        }
    }
}

impl std::fmt::Display for InspectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Source { error, .. } => error.fmt(f),
            Self::Promotion { message, .. } => f.write_str(message),
        }
    }
}

impl From<github::GitHubError> for InspectError {
    fn from(error: github::GitHubError) -> Self {
        Self::Source { error, head: None }
    }
}

fn source_error_work(error: &github::GitHubError) -> Work {
    if *error == github::GitHubError::Unavailable {
        Work::SourceUnavailable
    } else {
        Work::Idle
    }
}

fn inspect_error_work(error: &InspectError) -> Work {
    match error {
        InspectError::Source { error, .. } => source_error_work(error),
        InspectError::Promotion { .. } => Work::Idle,
    }
}

fn select_error_work(error: &promoted::SelectError) -> Work {
    match error {
        promoted::SelectError::Source(error) => source_error_work(error),
        promoted::SelectError::Promotion { .. } => Work::Idle,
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
    /// The macOS node whose Technician or Station install failed terminally
    /// ([`PauseReason::MacInstallFailed`] only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    node: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PauseReason {
    ReleaseFailed,
    FleetRolloutFailed,
    /// A macOS Technician or Station install, signature, receipt or health check failed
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
        FROM gateway_release_automation WHERE id = 1",
    )?
    .select_one()
    .await?
    .ok_or_else(|| laravel::Error::msg("Gateway release automation state is missing"))?;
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
    laravel::Error::msg(format!("Gateway release automation state: {err}"))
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
                "UPDATE gateway_release_automation
                SET enabled = 1, revision = revision + 1 WHERE id = 1 AND enabled = 0"
            }
            Change::Disable => {
                "UPDATE gateway_release_automation
                SET enabled = 0, revision = revision + 1 WHERE id = 1 AND enabled = 1"
            }
            Change::Resume => {
                "UPDATE gateway_release_automation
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
    db::sql(
        "UPDATE gateway_release_automation SET pause = ?1, revision = revision + 1 WHERE id = 1",
    )?
    .bind(serde_json::to_string(&pause).map_err(json_error)?)
    .update()
    .await?;
    audit(
        "gateway:auto-release:pause",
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
        "UPDATE gateway_release_automation SET pause = ?1, revision = revision + 1
        WHERE id = 1 AND pause IS NULL",
    )?
    .bind(serde_json::to_string(&pause).map_err(json_error)?)
    .update()
    .await?;
    Ok(())
}

/// Whether a [`PauseReason::MacInstallFailed`] pause is set. Station delivery reads it before each
/// dispatch, so a terminal Station failure stops delivery to every other Mac until resumed.
pub(super) async fn mac_install_paused() -> Result<bool> {
    let found: Option<i64> = db::sql(
        "SELECT 1 FROM gateway_release_automation
         WHERE id = 1 AND json_extract(pause, '$.reason') = 'mac_install_failed'",
    )?
    .scalar()
    .await?;
    Ok(found.is_some())
}

/// Durably pauses automatic rollout after a terminal macOS Technician or Station install,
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
        "UPDATE gateway_release_automation SET pause = ?1, revision = revision + 1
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
        "UPDATE gateway_release_automation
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
    if matches!(record.outcome, Outcome::SwitchedBack | Outcome::Failed) {
        pause(node, record, PauseReason::ReleaseFailed).await?;
    }
    if record.trigger == Trigger::Auto
        && let Some(mut tick) = state().await?.last_tick
        && tick.record == Some(record.id)
    {
        tick.result = if record.outcome == Outcome::Verified {
            TickResult::Released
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
        "UPDATE gateway_release_automation SET last_tick = ?1,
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
        target_type: Some("gateway_release".into()),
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
    polar_auto::polar_wake().notify_one();
    station_auto::notify_webhook();
    if let Ok(release) = super::service().await {
        release.wake.notify_one();
    }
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
    let is_orbit_repo = release.source.matches_repository(&signal.repository);
    let is_external_signing_repo =
        !is_orbit_repo && SigningProduct::is_external_signing_repository(&signal.repository);
    if !is_orbit_repo && !is_external_signing_repo {
        return Ok(false);
    }
    let matches = if is_orbit_repo {
        match &signal.event {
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
                    && name == &release.source.check
                    && branch.as_deref() == Some(BRANCH)
            }
            Event::Release { tag } => tag == BUILDS_TAG,
            _ => false,
        }
    } else {
        // Allowlisted external Apple signing repositories (for example `hardimpactdev/annotator`):
        // wake only the signing reconciler on green `CheckSuite` or `CheckRun`
        // (`Checks verdict` / `Required checks`) on `main`, keeping Orbit's own Gateway/fleet
        // release and promotion loop strictly scoped to `hardimpactdev/orbit`.
        match &signal.event {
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
                    && (name == CHECKS_VERDICT_JOB_NAME || name == REQUIRED_CHECKS_JOB_NAME)
                    && branch.as_deref() == Some(BRANCH)
            }
            _ => false,
        }
    };
    let current = state().await?;
    if matches && (current.running() || (is_orbit_repo && current.can_auto_heal_fleet_pause())) {
        if current.running() {
            polar_auto::polar_wake().notify_one();
            if is_orbit_repo {
                station_auto::notify_webhook();
            }
        }
        release.wake.notify_one();
        return Ok(true);
    }
    Ok(false)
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
    Gateway(Operation),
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
    RetryPolar {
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
    PolarRetry(Instant),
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
        Work::RetryPolar { deadline } => Some(WaitFor::PolarRetry(deadline)),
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
        Work::Idle
        | Work::SourceUnavailable
        | Work::Recheck
        | Work::Gateway(_)
        | Work::Fleet(_) => None,
    }
}

async fn wait_for_mini_presence_change(
    gateway: &AppState,
    initial: macos_auto::MiniPresenceSnapshot,
) {
    let mut changes = gateway.presence.changes();
    loop {
        if macos_auto::snapshot_mini_presence(gateway) != initial {
            return;
        }
        if changes.changed().await.is_err() {
            return;
        }
    }
}

async fn wait_for_macos_signing(gateway: &AppState) {
    let mut releases = gateway.locks.releases(None);
    while gateway
        .locks
        .held(&Key::new(ResourceKind::MacosSigning, SIGNING_HOST))
    {
        if !releases.next().await {
            break;
        }
    }
}

impl WaitFor {
    async fn ready(self, gateway: &AppState) -> Result<()> {
        match self {
            Self::Fleet(id) => {
                let mut releases = gateway.locks.releases(None);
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
            Self::Nodes(names) => fleet::wait_until_available(gateway, &names).await,
            Self::NodesWithDeadline { nodes, deadline } => {
                tokio::select! {
                    () = time::sleep_until(deadline) => Ok(()),
                    res = fleet::wait_until_available(gateway, &nodes) => res,
                }
            }
            Self::MacosSigning => {
                wait_for_macos_signing(gateway).await;
                Ok(())
            }
            Self::MacosSigningWithDeadline(deadline) => {
                tokio::select! {
                    () = time::sleep_until(deadline) => {}
                    () = wait_for_macos_signing(gateway) => {}
                }
                Ok(())
            }
            Self::MiniPresence(initial) => {
                wait_for_mini_presence_change(gateway, initial).await;
                Ok(())
            }
            Self::MacosSigningRetry { deadline, presence } => {
                tokio::select! {
                    () = time::sleep_until(deadline) => {}
                    () = wait_for_mini_presence_change(gateway, presence) => {}
                }
                Ok(())
            }
            Self::PolarRetry(deadline)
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
                let macos_fut = fleet::wait_until_macos_ready(gateway, &nodes, &presence);
                match (signing, deadline) {
                    (Some(signing), Some(deadline)) => {
                        tokio::select! {
                            res = macos_fut => res,
                            res = Box::pin(signing.ready(gateway)) => res,
                            () = time::sleep_until(deadline) => Ok(()),
                        }
                    }
                    (Some(signing), None) => {
                        tokio::select! {
                            res = macos_fut => res,
                            res = Box::pin(signing.ready(gateway)) => res,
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
    gateway: &AppState,
    release: &super::Service,
    commit: &str,
    platform: github::release::Platform,
) -> ApiResult<fleet::ResolvedPin> {
    let pin =
        agent_assets::rollout_pin(&release.source, &gateway.github_api, commit, platform).await?;
    match platform {
        github::release::Platform::LinuxX86_64 => Ok(fleet::ResolvedPin::linux(pin)),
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
            let hub = hub_caller(gateway)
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
            let retained = lookup_retained_darwin_technician(gateway, &hub, commit, &storage_root)
                .await
                .map_err(|err| match err {
                    orbit_gateway_core::macos_signing::SignError::InProgress { .. } => not_ready(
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
            // The signing provenance binds the promoted unsigned signing input to this signed
            // archive; the rollout compares it with the promoted entry, never the archive digest.
            let signing_input = agent_assets::retained_signing_input_sha256(&retained).await?;
            Ok(
                fleet::ResolvedPin::darwin(pin, retained.binary_sha256().as_str().to_owned())
                    .with_signing_input(signing_input),
            )
        }
    }
}

/// Whether `head` equals or descends from `base` on protected `refs/heads/main`, with the
/// automation's timeout and webhook retry.
async fn descends_on_main(
    gateway: &AppState,
    release: &super::Service,
    head: String,
    base: String,
    retry: impl Fn(&github::GitHubError) -> bool + Copy,
) -> github::Result<bool> {
    github::retry_webhook_read(
        || async {
            time::timeout(
                CHECK_TIMEOUT,
                release
                    .source
                    .is_same_or_descendant_on_main(&gateway.github_api, &head, &base),
            )
            .await
            .unwrap_or(Err(github::GitHubError::Unavailable))
        },
        retry,
    )
    .await
}

/// Verifies that `sha` equals `required_base` or is a proven descendant on protected
/// `refs/heads/main`. Transient GitHub/source errors return
/// [`fleet::MigrationEligibility::RetryableError`] so automation defers safely with retry rather
/// than entering permanent `Idle`.
async fn darwin_commit_descends_on_main(
    gateway: &AppState,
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
                    &gateway.github_api,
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
    gateway: &AppState,
    release: &super::Service,
    sha: &str,
    retry: impl Fn(&github::GitHubError) -> bool + Copy,
) -> Result<fleet::MigrationEligibility> {
    darwin_commit_descends_on_main(
        gateway,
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
    gateway: &AppState,
    release: &super::Service,
    running_sha: &str,
    retry: impl Fn(&github::GitHubError) -> bool + Copy,
) -> Result<fleet::MigrationEligibility> {
    darwin_commit_descends_on_main(
        gateway,
        release,
        running_sha,
        macos_auto::DARWIN_APP_BUNDLE_CAPABLE_COMMIT,
        retry,
    )
    .await
}

/// Returns the running Gateway commit when an automatic handover fleet rollout is still pending
/// for it (the exact state where `finish_operation_in_tx` defers `retry_deferred_replicas` so a
/// handover `node.converge` can start first).
async fn pending_auto_handover_sha(release: &super::Service) -> Option<String> {
    let sha = release.settings.current().ok()?.commit;
    let before = state().await.ok()?;
    if !before.running() || !before.fleet.gateway_changed(&sha) {
        return None;
    }
    records::verified(&sha)
        .await
        .ok()
        .flatten()
        .is_some_and(|record| record.trigger == Trigger::Auto)
        .then_some(sha)
}

pub(crate) async fn run(gateway: AppState, release: super::Service) {
    let mut fallback = None;
    let mut source_retry = SourceRetryBackoff::default();
    let mut woke_handover_replicas_for: Option<String> = None;
    loop {
        // Trigger Linux Station discovery, S3 mirroring, and scoped `app-dev` rollout in a
        // non-blocking, single-flight coalesced, error-isolated background task on every webhook
        // wakeup and periodic tick so Station sync never delays Gateway/Agent/Signing rollouts.
        station_auto::spawn_reconcile(gateway.clone(), release.clone());
        // Finish publishing the active promotion as CI's baseline (asset, then variable) when a
        // step is still owed, such as a variable write that waited for the App permission.
        promoted::publish_baseline(&gateway.github_api, &release.source, Utc::now()).await;
        let handover_sha = pending_auto_handover_sha(&release).await;
        let webhook_configured =
            match db::github::webhook_events_ready(db::github::RELEASE_EVENTS).await {
                Ok(configured) => configured,
                Err(_) => {
                    tracing::error!("automatic Gateway releases: read GitHub webhook mode");
                    false
                }
            };
        let retry = |error: &github::GitHubError| {
            webhook_configured && *error == github::GitHubError::Unavailable
        };
        let shared_signing_inspection: Arc<
            tokio::sync::OnceCell<Option<github::release::SigningInspection>>,
        > = Arc::new(tokio::sync::OnceCell::new());
        let shared_external_inspections: Arc<
            tokio::sync::Mutex<HashMap<&'static str, Option<github::release::SigningInspection>>>,
        > = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let shared_for_signing = Arc::clone(&shared_signing_inspection);
        let shared_for_polar = Arc::clone(&shared_signing_inspection);
        let shared_ext_for_signing = Arc::clone(&shared_external_inspections);
        let shared_ext_for_polar = Arc::clone(&shared_external_inspections);
        let result = tick_inner(
            &gateway,
            || {
                release
                    .settings
                    .current()
                    .ok()
                    .map(|version| version.commit)
            },
            async |commit, failed| {
                let mut inspection = github::retry_webhook_read(
                    || async {
                        time::timeout(
                            CHECK_TIMEOUT,
                            release
                                .source
                                .inspect(&gateway.github_api, &commit, &failed),
                        )
                        .await
                        .unwrap_or(Err(github::GitHubError::Unavailable))
                    },
                    retry,
                )
                .await
                .map_err(|error| InspectError::Source { error, head: None })?;
                // The promoted Hub build once a promotion is active, never an independent newer
                // green one; latest green only before the Hub's first promotion.
                let green = inspection.green.take();
                let head = inspection.head.clone();
                inspection.green = promoted::select(
                    promoted::HUB,
                    Some(&commit),
                    |sha| failed.contains(sha),
                    async || Ok(green),
                    async |head, base| descends_on_main(&gateway, &release, head, base, retry).await,
                )
                .await
                .map_err(|err| InspectError::from_select(err, Some(head)))?;
                Ok(inspection)
            },
            async |previous| {
                // The promoted Linux Technician once a promotion is active; latest green only
                // before the Hub's first promotion.
                promoted::select(
                    promoted::TECHNICIAN_LINUX,
                    previous.as_deref(),
                    |_| false,
                    async || {
                        github::retry_webhook_read(
                            || async {
                                time::timeout(
                                    CHECK_TIMEOUT,
                                    release.source.newer_green_agent(
                                        &gateway.github_api,
                                        previous.as_deref(),
                                    ),
                                )
                                .await
                                .unwrap_or(Err(github::GitHubError::Unavailable))
                            },
                            retry,
                        )
                        .await
                    },
                    async |head, base| descends_on_main(&gateway, &release, head, base, retry).await,
                )
                .await
            },
            async |commit, platform| resolve_rollout_pin(&gateway, &release, &commit, platform).await,
            async |commit| {
                darwin_migration_commit_eligible(&gateway, &release, &commit, retry).await
            },
            async |running_sha| {
                darwin_app_bundle_commit_eligible(&gateway, &release, &running_sha, retry).await
            },
            async |target_agent_sha, gate| {
                let signing_inspection = shared_for_signing
                    .get_or_init(|| async {
                        let watermarks = macos_auto::settled_watermarks(&gateway)
                            .await
                            .unwrap_or_default();
                        match github::retry_webhook_read(
                            || async {
                                time::timeout(
                                    CHECK_TIMEOUT,
                                    release.source.inspect_signing_inputs_since(
                                        &gateway.github_api,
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

                let station_tech_outcome = if let Some(inspection) = signing_inspection.as_ref() {
                    match macos_auto::reconcile_products(
                        &gateway,
                        release.settings.database_path(),
                        target_agent_sha.as_deref(),
                        inspection,
                        &[
                            SigningProduct::AgentStation,
                            SigningProduct::DarwinTechnician,
                            SigningProduct::OrbitApp,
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
                            let api = gateway.github_api.clone();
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
                            tracing::error!(%err, "automatic Station/Technician signing reconcile failed");
                            macos_auto::ReconcileOutcome::Idle
                        }
                    }
                } else {
                    macos_auto::ReconcileOutcome::Idle
                };

                // Reconcile pinned Chromium (CEF) runtime strictly after Station and Darwin
                // Technician inside its own error-isolated boundary so Chromium errors never block
                // Station, Technician, Polar, or main Gateway/fleet releases.
                let chromium_policy = chromium_auto::compiled_policy();
                let chromium_outcome = match chromium_auto::reconcile(
                    &gateway,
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
                        let api = gateway.github_api.clone();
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
                        let api = gateway.github_api.clone();
                        let policy = chromium_policy.clone();
                        async move { source.inspect_chromium_release_asset(&api, &policy).await }
                    },
                    |source_commit, signed_bytes| {
                        let source = release.source.clone();
                        let api = gateway.github_api.clone();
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

                // Reconcile Commander Desktop strictly after Chromium in its own error-isolated
                // boundary reusing the single `signing_inspection` above (zero extra GitHub API
                // calls and zero fresh CEF network calls).
                let commander_outcome = if let Some(inspection) = signing_inspection.as_ref() {
                    match macos_auto::reconcile_products(
                        &gateway,
                        release.settings.database_path(),
                        target_agent_sha.as_deref(),
                        inspection,
                        &[SigningProduct::Commander],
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
                            let api = gateway.github_api.clone();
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
                            tracing::error!(%err, "automatic Commander signing reconcile failed");
                            macos_auto::ReconcileOutcome::Idle
                        }
                    }
                } else {
                    macos_auto::ReconcileOutcome::Idle
                };

                // Reconcile each distinct external Apple signing repository independently in its
                // own error-isolated boundary so a missing GitHub App installation, unmerged
                // workflow, or transient error on an external repo never blocks
                // `hardimpactdev/orbit` signing or delivery.
                let mut external_outcome = macos_auto::ReconcileOutcome::Idle;
                let external_watermarks = macos_auto::settled_watermarks(&gateway)
                    .await
                    .unwrap_or_default();
                for (external_repo, external_products) in macos_auto::external_signing_groups() {
                    let inspected = match github::retry_webhook_read(
                        || async {
                            time::timeout(
                                CHECK_TIMEOUT,
                                release.source.inspect_signing_inputs_for_repo(
                                    &gateway.github_api,
                                    external_repo,
                                    &external_watermarks,
                                ),
                            )
                            .await
                            .unwrap_or(Err(github::GitHubError::Unavailable))
                        },
                        retry,
                    )
                    .await
                    {
                        Ok(mut inspection) => {
                            // Cache the raw external repo inspection (preserving the external
                            // repo's own `main_commits`) so Polar reconciliation for external apps
                            // like `hardimpactdev/operator` reuses it with zero duplicate API calls.
                            shared_ext_for_signing
                                .lock()
                                .await
                                .insert(external_repo, Some(inspection.clone()));
                            // `main_commits` inside `reconcile_products` is used solely to check
                            // `mini`'s Orbit Technician ancestry on `hardimpactdev/orbit`, never
                            // against an external repository's commit SHAs.
                            if let Some(orbit_inspection) = signing_inspection.as_ref() {
                                inspection.main_commits = orbit_inspection.main_commits.clone();
                            } else {
                                inspection.main_commits.clear();
                            }
                            Some(inspection)
                        }
                        Err(github::GitHubError::NotInstalled) => {
                            shared_ext_for_signing
                                .lock()
                                .await
                                .insert(external_repo, None);
                            tracing::debug!(
                                repository = external_repo,
                                "GitHub App not installed on external signing repository; skipping"
                            );
                            None
                        }
                        Err(error) => {
                            tracing::warn!(
                                repository = external_repo,
                                %error,
                                "could not check external CI signing inputs on main"
                            );
                            None
                        }
                    };
                    if let Some(inspection) = inspected.as_ref() {
                        let outcome = match macos_auto::reconcile_products(
                            &gateway,
                            release.settings.database_path(),
                            target_agent_sha.as_deref(),
                            inspection,
                            &external_products,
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
                                let api = gateway.github_api.clone();
                                let candidate = candidate.clone();
                                let staging_dir = staging_dir.to_path_buf();
                                async move {
                                    source
                                        .download_signing_artifact_zip(
                                            &api,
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
                                    repository = external_repo,
                                    %err,
                                    "automatic external Apple signing reconcile failed"
                                );
                                macos_auto::ReconcileOutcome::Idle
                            }
                        };
                        external_outcome = merge_reconcile_outcomes(external_outcome, outcome);
                    }
                }

                // Reconcile automatic macOS app delivery (UpCloud S3 + `macos.app_install`) right
                // after Commander + external app signing + S3 publish and on every normal
                // periodic/wake tick in its own error-isolated, non-blocking single-flight
                // background pass.
                let local_storage_root =
                    macos_auto::retention_storage_root(release.settings.database_path()).ok();
                app_delivery::spawn_reconcile(gateway.clone(), local_storage_root);

                Ok(merge_reconcile_outcomes(
                    merge_reconcile_outcomes(
                        merge_reconcile_outcomes(station_tech_outcome, chromium_outcome),
                        commander_outcome,
                    ),
                    external_outcome,
                ))
            },
            async |target_agent_sha, gate| {
                let signing_inspection = shared_for_polar
                    .get_or_init(|| async {
                        let watermarks = macos_auto::settled_watermarks(&gateway)
                            .await
                            .unwrap_or_default();
                        match github::retry_webhook_read(
                            || async {
                                time::timeout(
                                    CHECK_TIMEOUT,
                                    release.source.inspect_signing_inputs_since(
                                        &gateway.github_api,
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
                let commander_outcome = if let Some(inspection) = signing_inspection.as_ref() {
                    polar_auto::reconcile_app(
                        &gateway,
                        ApprovedPolarApp::Commander,
                        target_agent_sha.as_deref(),
                        inspection,
                        false,
                        || async {
                            let current = release
                                .settings
                                .current()
                                .ok()
                                .map(|version| version.commit);
                            gate.open(current.as_deref()).await
                        },
                    )
                    .await?
                } else {
                    polar_auto::PolarReconcileOutcome::RetryAfter(
                        Instant::now() + polar_auto::INSPECT_RETRY_BACKOFF,
                    )
                };

                // Reconcile every external Polar iOS app (`Operator`, `Vault`, ...) independently
                // in its own error-isolated boundary, reusing any already-inspected external repo
                // `SigningInspection` from the macOS signing pass (zero duplicate API calls for
                // repos like `hardimpactdev/operator` and `hardimpactdev/vault` that ship both
                // macOS and Polar iOS products) and inspecting any Polar-only external repo cleanly
                // without creating empty `mini` signing groups.
                let mut combined_outcome = commander_outcome;
                let mut external_watermarks: Option<github::release::SigningSettledWatermarks> =
                    None;
                for ext_app in ApprovedPolarApp::ALL {
                    if ext_app.is_commander() {
                        continue;
                    }
                    let ext_repo = ext_app.repository();
                    let cached_ext = shared_ext_for_polar.lock().await.get(ext_repo).cloned();
                    let ext_inspection = match cached_ext {
                        Some(existing) => existing,
                        None => {
                            let watermarks = match external_watermarks.as_ref() {
                                Some(wm) => wm,
                                None => {
                                    let loaded = macos_auto::settled_watermarks(&gateway)
                                        .await
                                        .unwrap_or_default();
                                    external_watermarks.insert(loaded)
                                }
                            };
                            match github::retry_webhook_read(
                                || async {
                                    time::timeout(
                                        CHECK_TIMEOUT,
                                        release.source.inspect_signing_inputs_for_repo(
                                            &gateway.github_api,
                                            ext_repo,
                                            watermarks,
                                        ),
                                    )
                                    .await
                                    .unwrap_or(Err(github::GitHubError::Unavailable))
                                },
                                retry,
                            )
                            .await
                            {
                                Ok(inspection) => {
                                    shared_ext_for_polar
                                        .lock()
                                        .await
                                        .insert(ext_repo, Some(inspection.clone()));
                                    Some(inspection)
                                }
                                Err(github::GitHubError::NotInstalled) => {
                                    shared_ext_for_polar.lock().await.insert(ext_repo, None);
                                    tracing::debug!(
                                        app = ext_app.slug(),
                                        repository = ext_repo,
                                        "GitHub App not installed on external Polar repository; skipping"
                                    );
                                    None
                                }
                                Err(error) => {
                                    tracing::warn!(
                                        app = ext_app.slug(),
                                        repository = ext_repo,
                                        %error,
                                        "could not check external Polar iOS CI signing inputs on main"
                                    );
                                    None
                                }
                            }
                        }
                    };
                    let ext_outcome = if let Some(inspection) = ext_inspection.as_ref() {
                        match polar_auto::reconcile_app(
                            &gateway,
                            ext_app,
                            target_agent_sha.as_deref(),
                            inspection,
                            false,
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
                                    app = ext_app.slug(),
                                    %err,
                                    "automatic external Polar iOS reconcile failed"
                                );
                                polar_auto::PolarReconcileOutcome::Idle
                            }
                        }
                    } else {
                        polar_auto::PolarReconcileOutcome::Idle
                    };
                    combined_outcome = merge_polar_outcomes(combined_outcome, ext_outcome);
                }

                Ok(combined_outcome)
            },
        )
        .await;
        let mut wake_handover_replicas = false;
        let pending = match result {
            Ok(Work::Gateway(operation)) => {
                source_retry.reset();
                super::start(&gateway, operation);
                None
            }
            Ok(Work::Fleet(admitted)) => {
                source_retry.reset();
                let id = admitted.operation.id;
                admitted.start(&gateway);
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
                tracing::error!(%err, "check automatic Gateway releases");
                wake_handover_replicas = true;
                None
            }
        };
        // Only when an actual automatic Gateway handover tick did not launch a Linux fleet
        // converge (e.g. no eligible Linux nodes or a transient source error), wake deferred
        // replica refreshes at most once per handover SHA — never on steady-state ticks or timers.
        if wake_handover_replicas
            && let Some(sha) = handover_sha
            && woke_handover_replicas_for.as_deref() != Some(sha.as_str())
        {
            woke_handover_replicas_for = Some(sha);
            if let Some(retry_deferred) = gateway.hooks.retry_deferred_replicas {
                retry_deferred(gateway.clone());
            }
        }
        if let Some(pending) = pending {
            tokio::select! {
                () = wait(&release.wake, &mut fallback, webhook_configured) => {
                    source_retry.reset();
                }
                result = pending.ready(&gateway) => {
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
/// automation revision, active release records, and deployed Gateway SHA right before dispatch.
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
    gateway: &AppState,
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
        gateway,
        current,
        inspect,
        newer_agent,
        resolve_pin,
        async |_| Ok(fleet::MigrationEligibility::Eligible),
        async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
        async |_, _| Ok(polar_auto::PolarReconcileOutcome::Idle),
    )
    .await
}

#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "injectable GitHub, pin, migration, signing, and Polar hooks for deterministic tests"
)]
async fn tick_with_signing<I, A, P, M, MF, S, R>(
    gateway: &AppState,
    current: impl Fn() -> Option<String> + Send + Sync,
    inspect: impl FnOnce(String, HashSet<String>) -> I + Send,
    newer_agent: impl FnOnce(Option<String>) -> A + Send,
    resolve_pin: impl FnMut(String, github::release::Platform) -> P + Send,
    darwin_migration_eligibility: M,
    reconcile_signing: impl FnOnce(Option<String>, SigningGate) -> S + Send,
    reconcile_polar: impl FnOnce(Option<String>, SigningGate) -> R + Send,
) -> Result<Work>
where
    I: Future<Output = github::Result<Inspection>> + Send,
    A: Future<Output = github::Result<Option<String>>> + Send,
    P: Future<Output = ApiResult<fleet::ResolvedPin>> + Send,
    M: FnMut(String) -> MF + Send,
    MF: Future<Output = Result<fleet::MigrationEligibility>> + Send,
    S: Future<Output = Result<macos_auto::ReconcileOutcome>> + Send,
    R: Future<Output = Result<polar_auto::PolarReconcileOutcome>> + Send,
{
    tick_with_signing_gates(
        gateway,
        current,
        inspect,
        newer_agent,
        resolve_pin,
        darwin_migration_eligibility,
        async |_| Ok(fleet::MigrationEligibility::Ineligible),
        reconcile_signing,
        reconcile_polar,
    )
    .await
}

/// Test wrapper accepting plain [`github::Result`] closures for `inspect` and `newer_agent`.
#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "injectable GitHub, pin, migration, app-bundle, signing, and Polar hooks for deterministic tests"
)]
async fn tick_with_signing_gates<I, A, P, M, MF, B, BF, S, R>(
    gateway: &AppState,
    current: impl Fn() -> Option<String> + Send + Sync,
    inspect: impl FnOnce(String, HashSet<String>) -> I + Send,
    newer_agent: impl FnOnce(Option<String>) -> A + Send,
    resolve_pin: impl FnMut(String, github::release::Platform) -> P + Send,
    darwin_migration_eligibility: M,
    darwin_app_bundle_eligibility: B,
    reconcile_signing: impl FnOnce(Option<String>, SigningGate) -> S + Send,
    reconcile_polar: impl FnOnce(Option<String>, SigningGate) -> R + Send,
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
    R: Future<Output = Result<polar_auto::PolarReconcileOutcome>> + Send,
{
    tick_inner(
        gateway,
        current,
        move |sha, failed| {
            let fut = inspect(sha, failed);
            async move { fut.await.map_err(InspectError::from) }
        },
        move |previous| {
            let fut = newer_agent(previous);
            async move { fut.await.map_err(promoted::SelectError::from) }
        },
        resolve_pin,
        darwin_migration_eligibility,
        darwin_app_bundle_eligibility,
        reconcile_signing,
        reconcile_polar,
    )
    .await
}

/// Read GitHub outside each transaction and fence admissions against concurrent control and release changes,
/// then reconcile automatic macOS release signing and Polar delivery when enabled, adopted, unpaused, and idle.
#[expect(
    clippy::too_many_arguments,
    reason = "injectable GitHub, pin, migration, app-bundle, signing, and Polar hooks for deterministic tests"
)]
async fn tick_inner<I, A, P, M, MF, B, BF, S, R>(
    gateway: &AppState,
    current: impl Fn() -> Option<String> + Send + Sync,
    inspect: impl FnOnce(String, HashSet<String>) -> I + Send,
    newer_agent: impl FnOnce(Option<String>) -> A + Send,
    resolve_pin: impl FnMut(String, github::release::Platform) -> P + Send,
    darwin_migration_eligibility: M,
    darwin_app_bundle_eligibility: B,
    reconcile_signing: impl FnOnce(Option<String>, SigningGate) -> S + Send,
    reconcile_polar: impl FnOnce(Option<String>, SigningGate) -> R + Send,
) -> Result<Work>
where
    I: Future<Output = std::result::Result<Inspection, InspectError>> + Send,
    A: Future<Output = std::result::Result<Option<String>, promoted::SelectError>> + Send,
    P: Future<Output = ApiResult<fleet::ResolvedPin>> + Send,
    M: FnMut(String) -> MF + Send,
    MF: Future<Output = Result<fleet::MigrationEligibility>> + Send,
    B: FnMut(String) -> BF + Send,
    BF: Future<Output = Result<fleet::MigrationEligibility>> + Send,
    S: Future<Output = Result<macos_auto::ReconcileOutcome>> + Send,
    R: Future<Output = Result<polar_auto::PolarReconcileOutcome>> + Send,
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
        // Safety invariant: never auto-resume Gateway self-deploy failures, rollbacks, or manual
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
        let inspection = match inspect(sha.clone(), records::failed_commits().await?).await {
            Ok(inspection) => inspection,
            Err(error) => {
                tracing::warn!(%error, "could not check main for a newer release while paused");
                return Ok(inspect_error_work(&error));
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
                let Some(node) = access::gateway_node(gateway).await? else {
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
                    "gateway:auto-release:deploy",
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
                Ok(Some(Work::Gateway(op)))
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
                return Ok(select_error_work(&error));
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
        // Finish a verified automatic handover before admitting another Gateway release.
        let handover = before.fleet.gateway_changed(sha)
            && records::verified(sha)
                .await?
                .is_some_and(|record| record.trigger == Trigger::Auto)
            && db::list_nodes(None, i64::MAX as usize)
                .await?
                .iter()
                .any(|node| fleet::eligible(gateway, node) && fleet::converges(node));
        if !handover {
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
                            check.sha = Some(target.clone());
                            if let Some(node) = access::gateway_node(gateway).await? {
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
                                    "gateway:auto-release:deploy",
                                    &node,
                                    &record,
                                    202,
                                    json!({"sha": target}),
                                )
                                .await?;
                                check.result = TickResult::Queued;
                                check.record = Some(record.id);
                                work = Some(Work::Gateway(op));
                            } else {
                                check.result = TickResult::NotAdopted;
                                work = Some(Work::Idle);
                            }
                        }
                        save_tick(&check, Some(&inspection.head)).await?;
                        Ok(work)
                    }
                    Err(InspectError::Source { error, head }) => {
                        record_source_error(&error, head.as_deref()).await?;
                        Ok(Some(source_error_work(&error)))
                    }
                    Err(InspectError::Promotion {
                        code,
                        message,
                        head,
                    }) => {
                        record_promotion_error(code, &message, head.as_deref()).await?;
                        Ok(Some(Work::Idle))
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
                    match &error {
                        promoted::SelectError::Source(source) => {
                            record_source_error(source, None).await?;
                            Ok(source_error_work(source))
                        }
                        promoted::SelectError::Promotion { code, message } => {
                            record_promotion_error(code, message, None).await?;
                            Ok(Work::Idle)
                        }
                    }
                })
                .await?;
                return Ok(work);
            }
        }
    };
    let rollout = fleet::roll_out(
        gateway,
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
    // macOS signing and Polar wait on the macOS Technician target, which under a promotion is the
    // promoted `technician-darwin-arm64` entry rather than the Linux one.
    let macos_agent_sha = rollout.darwin_sha.clone().or(agent_sha);
    let polar_outcome = match reconcile_polar(macos_agent_sha.clone(), gate.signing()).await {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::warn!(%error, "could not reconcile automated Polar delivery");
            polar_auto::PolarReconcileOutcome::Idle
        }
    };
    let polar_retry = match polar_outcome {
        polar_auto::PolarReconcileOutcome::RetryAfter(deadline) => Some(deadline),
        polar_auto::PolarReconcileOutcome::Idle | polar_auto::PolarReconcileOutcome::Started(_) => {
            None
        }
    };
    if !gate.open().await? {
        return Ok(Work::Idle);
    }
    let signing_work = match reconcile_signing(macos_agent_sha, gate.signing()).await? {
        macos_auto::ReconcileOutcome::Idle => Work::Idle,
        macos_auto::ReconcileOutcome::RecheckFleet => Work::Recheck,
        macos_auto::ReconcileOutcome::WaitForMiniNode => Work::Busy(vec![SIGNING_HOST.into()]),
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
        polar_retry,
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

fn merge_polar_outcomes(
    first: polar_auto::PolarReconcileOutcome,
    second: polar_auto::PolarReconcileOutcome,
) -> polar_auto::PolarReconcileOutcome {
    use polar_auto::PolarReconcileOutcome;
    match (first, second) {
        (PolarReconcileOutcome::RetryAfter(d1), PolarReconcileOutcome::RetryAfter(d2)) => {
            PolarReconcileOutcome::RetryAfter(d1.min(d2))
        }
        (PolarReconcileOutcome::RetryAfter(deadline), _)
        | (_, PolarReconcileOutcome::RetryAfter(deadline)) => {
            PolarReconcileOutcome::RetryAfter(deadline)
        }
        (PolarReconcileOutcome::Started(id), _) | (_, PolarReconcileOutcome::Started(id)) => {
            PolarReconcileOutcome::Started(id)
        }
        (PolarReconcileOutcome::Idle, PolarReconcileOutcome::Idle) => PolarReconcileOutcome::Idle,
    }
}

fn combine_walker_work(
    signing_work: Work,
    polar_retry: Option<Instant>,
    macos_wait: fleet::MacosWait,
) -> Work {
    if matches!(signing_work, Work::Recheck) {
        return Work::Recheck;
    }
    let merged = match polar_retry {
        None => signing_work,
        Some(polar_deadline) => match signing_work {
            Work::Idle => Work::RetryPolar {
                deadline: polar_deadline,
            },
            Work::WaitForMiniPresence(presence) => Work::RetryMacosSigning {
                deadline: polar_deadline,
                presence,
            },
            Work::RetryMacosSigning { deadline, presence } => Work::RetryMacosSigning {
                deadline: deadline.min(polar_deadline),
                presence,
            },
            Work::Busy(nodes) => Work::BusyWithDeadline {
                nodes,
                deadline: polar_deadline,
            },
            Work::WaitForMacosSigning => Work::WaitForMacosSigningWithDeadline(polar_deadline),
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
            Work::RetryPolar { deadline } => Work::WaitForMacosRollout {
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
    check.error_code = Some("gateway.release_source_unavailable".into());
    check.message = Some(error.to_string());
    save_tick(&check, head).await
}

async fn record_promotion_error(
    code: &'static str,
    message: &str,
    head: Option<&str>,
) -> Result<()> {
    tracing::warn!(%code, %message, "could not read promoted release for automatic release");
    let mut check = Tick::new(TickResult::Failed);
    check.error_code = Some(code.into());
    check.message = Some(message.into());
    save_tick(&check, head).await
}

#[cfg(test)]
pub(super) async fn is_paused() -> Result<bool> {
    Ok(state().await?.pause.is_some())
}

#[cfg(test)]
pub(super) async fn tick_for_signing_test<I, A, P, S>(
    gateway: &AppState,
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
            gateway,
            current,
            inspect,
            newer_agent,
            move |commit, platform| {
                let fut = resolve_pin(commit, platform);
                async move { fut.await.map(fleet::ResolvedPin::linux) }
            },
            async |_| Ok(fleet::MigrationEligibility::Eligible),
            reconcile_signing,
            async |_, _| Ok(polar_auto::PolarReconcileOutcome::Idle),
        )
        .await?,
        Work::Gateway(_)
    ))
}

#[cfg(test)]
async fn tick_gateway<I>(
    gateway: &AppState,
    current: impl Fn() -> Option<String> + Send + Sync,
    inspect: impl FnOnce(String, HashSet<String>) -> I + Send,
) -> Result<Option<Operation>>
where
    I: Future<Output = github::Result<Inspection>> + Send,
{
    match tick(
        gateway,
        current,
        inspect,
        async |_| -> github::Result<Option<String>> { panic!("unexpected agent lookup") },
        async |_, _| panic!("unexpected pin lookup"),
    )
    .await?
    {
        Work::Gateway(op) => Ok(Some(op)),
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
        let gateway = crate::api::tests::state(&app).await;
        change(Change::Enable).await.unwrap();
        let current = || Some(CURRENT.into());
        let op = tick_gateway(&gateway, current, async |sha, failed: HashSet<String>| {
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
            tick_gateway(&gateway, current, |_, _| async {
                panic!("a release is active")
            })
            .await
            .unwrap()
            .is_none()
        );
        let audit = db::activities::list(
            &db::activities::Filter {
                command: Some("gateway:auto-release:deploy"),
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
        let gateway = crate::api::tests::state(&app).await;
        change(Change::Enable).await.unwrap();

        let op = tick_gateway(
            &gateway,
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
    async fn both_signing_and_polar_walkers_run_safely_and_merge_retry_deadlines(app: Application) {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        record_serving().await;
        let gateway = crate::api::tests::state(&app).await;
        change(Change::Enable).await.unwrap();

        let signing_calls = Arc::new(AtomicUsize::new(0));
        let polar_calls = Arc::new(AtomicUsize::new(0));
        let earlier = Instant::now() + Duration::from_secs(15);
        let later = Instant::now() + Duration::from_secs(90);
        let snap = macos_auto::snapshot_mini_presence(&gateway);

        let sc = Arc::clone(&signing_calls);
        let pc = Arc::clone(&polar_calls);
        let work = tick_with_signing(
            &gateway,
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
                pc.fetch_add(1, Ordering::SeqCst);
                Ok(polar_auto::PolarReconcileOutcome::RetryAfter(earlier))
            },
        )
        .await
        .unwrap();

        assert_eq!(signing_calls.load(Ordering::SeqCst), 1);
        assert_eq!(polar_calls.load(Ordering::SeqCst), 1);
        match work {
            Work::RetryMacosSigning { deadline, .. } => assert_eq!(deadline, earlier),
            other => {
                panic!("expected merged RetryMacosSigning with earlier deadline, got {other:?}")
            }
        }

        // A Polar walker error must never block signing or pause release automation.
        let work = tick_with_signing(
            &gateway,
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
            async |_, _| Err(laravel::Error::msg("transient polar db hiccup")),
        )
        .await
        .unwrap();
        assert!(matches!(work, Work::WaitForMacosSigning));
        assert!(!is_paused().await.unwrap());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn gateway_rollback_release_failed_and_manual_pauses_are_never_auto_cleared_by_newer_commit(
        app: Application,
    ) {
        record_serving().await;
        let gateway = crate::api::tests::state(&app).await;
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
                &gateway,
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
            &gateway,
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
        // Strictly newer green commit clears the pause and admits the Gateway release.
        let work = tick(
            &gateway,
            || Some(CURRENT.into()),
            async |_, _| {
                Ok(Inspection {
                    head: HEAD.into(),
                    green: Some(GREEN.into()),
                })
            },
            async |_| panic!("newer gateway commit already admitted"),
            async |_, _| panic!("unexpected pin lookup"),
        )
        .await
        .unwrap();
        assert!(matches!(work, Work::Gateway(_)));
        assert!(!is_paused().await.unwrap());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn unpromoted_hub_selects_latest_green_for_gateway_release(app: Application) {
        record_serving().await;
        let gateway = crate::api::tests::state(&app).await;
        change(Change::Enable).await.unwrap();

        let work = tick_inner(
            &gateway,
            || Some(CURRENT.into()),
            async |commit, failed| {
                let mut inspection = Inspection {
                    head: HEAD.into(),
                    green: Some(GREEN.into()),
                };
                let green = inspection.green.take();
                let head = inspection.head.clone();
                inspection.green = promoted::select(
                    promoted::HUB,
                    Some(&commit),
                    |sha| failed.contains(sha),
                    async || Ok(green),
                    async |_, _| panic!("no ancestry check without a promotion"),
                )
                .await
                .map_err(|err| InspectError::from_select(err, Some(head)))?;
                Ok(inspection)
            },
            async |_| panic!("gateway release already admitted"),
            async |_, _| panic!("resolve_pin must not run"),
            async |_| Ok(fleet::MigrationEligibility::Eligible),
            async |_| Ok(fleet::MigrationEligibility::Ineligible),
            async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
            async |_, _| Ok(polar_auto::PolarReconcileOutcome::Idle),
        )
        .await
        .unwrap();

        let Work::Gateway(op) = work else {
            panic!("expected latest-green Gateway release when unpromoted, got {work:?}");
        };
        let rec = records::by_operation(op.id).await.unwrap().unwrap();
        assert_eq!(rec.sha, GREEN);
        assert_eq!(state().await.unwrap().branch_head.as_deref(), Some(HEAD));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn corrupt_active_promotion_records_truthful_error_and_preserves_branch_head(
        app: Application,
    ) {
        record_serving().await;
        let gateway = crate::api::tests::state(&app).await;
        change(Change::Enable).await.unwrap();

        let mut corrupt: serde_json::Value =
            serde_json::from_slice(&promoted::tests::promoted_manifest()).unwrap();
        corrupt["artifacts"]
            .as_object_mut()
            .unwrap()
            .remove(promoted::DNS);
        promoted::tests::store(
            &orbit_gateway_projects::github::release::manifest::canonical(&corrupt),
        )
        .await;

        let work = tick_inner(
            &gateway,
            || Some(CURRENT.into()),
            async |commit, failed| {
                let mut inspection = Inspection {
                    head: HEAD.into(),
                    green: Some(GREEN.into()),
                };
                let green = inspection.green.take();
                let head = inspection.head.clone();
                inspection.green = promoted::select(
                    promoted::HUB,
                    Some(&commit),
                    |sha| failed.contains(sha),
                    async || Ok(green),
                    async |_, _| panic!("no ancestry check for corrupt promotion"),
                )
                .await
                .map_err(|err| InspectError::from_select(err, Some(head)))?;
                Ok(inspection)
            },
            async |_| panic!("newer_agent must not run after inspect promotion error"),
            async |_, _| panic!("resolve_pin must not run"),
            async |_| Ok(fleet::MigrationEligibility::Eligible),
            async |_| Ok(fleet::MigrationEligibility::Ineligible),
            async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
            async |_, _| Ok(polar_auto::PolarReconcileOutcome::Idle),
        )
        .await
        .unwrap();

        assert!(matches!(work, Work::Idle), "{work:?}");
        assert!(!records::active().await.unwrap());
        let after_inspect = state().await.unwrap();
        assert_eq!(
            after_inspect.branch_head.as_deref(),
            Some(HEAD),
            "branch_head read from GitHub must be preserved when promotion selection fails"
        );
        let last = after_inspect.last_tick.unwrap();
        assert_eq!(last.result, TickResult::Failed);
        assert_eq!(last.error_code.as_deref(), Some(promoted::RELEASE_INVALID));
        let message = last.message.unwrap_or_default();
        assert!(
            message.contains("read the active promoted release"),
            "expected truthful promotion error message, got: {message}"
        );
        assert!(
            !message.contains("GitHub did not give a usable answer"),
            "must never disguise promotion errors as GitHub unavailability: {message}"
        );

        // Same truthfulness when `newer_agent` fails due to a corrupt active promotion.
        let work = tick_inner(
            &gateway,
            || Some(CURRENT.into()),
            async |_, _| {
                Ok(Inspection {
                    head: HEAD.into(),
                    green: None,
                })
            },
            async |previous| {
                promoted::select(
                    promoted::TECHNICIAN_LINUX,
                    previous.as_deref(),
                    |_| false,
                    async || panic!("legacy must not run for corrupt promotion"),
                    async |_, _| panic!("no ancestry check for corrupt promotion"),
                )
                .await
            },
            async |_, _| panic!("resolve_pin must not run"),
            async |_| Ok(fleet::MigrationEligibility::Eligible),
            async |_| Ok(fleet::MigrationEligibility::Ineligible),
            async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
            async |_, _| Ok(polar_auto::PolarReconcileOutcome::Idle),
        )
        .await
        .unwrap();
        assert!(matches!(work, Work::Idle), "{work:?}");
        let after_agent = state().await.unwrap();
        assert_eq!(after_agent.branch_head.as_deref(), Some(HEAD));
        let last = after_agent.last_tick.unwrap();
        assert_eq!(last.result, TickResult::Failed);
        assert_eq!(last.error_code.as_deref(), Some(promoted::RELEASE_INVALID));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn transient_github_unavailable_returns_source_unavailable_and_backs_off_in_webhook_mode(
        app: Application,
    ) {
        record_serving().await;
        let gateway = crate::api::tests::state(&app).await;
        change(Change::Enable).await.unwrap();

        // Transient GitHub outage on inspect returns Work::SourceUnavailable.
        let work = tick(
            &gateway,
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
            Some("gateway.release_source_unavailable")
        );

        // Transient GitHub outage on newer_agent also returns Work::SourceUnavailable.
        let work = tick(
            &gateway,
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
            &gateway,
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
            &gateway,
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
    async fn external_annotator_webhook_wakes_signing_only_for_green_main_checks(
        _app: Application,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("orbit.sqlite");
        let settings =
            super::super::Settings::from_config(db_path.to_str().unwrap(), "127.0.0.1:0", 3)
                .unwrap();
        let service = super::super::Service {
            settings,
            source: github::release::Settings::new(
                "hardimpactdev/orbit",
                REQUIRED_CHECKS_JOB_NAME.into(),
            )
            .unwrap(),
            wake: Arc::new(Notify::new()),
        };

        change(Change::Enable).await.unwrap();

        let mk = |repo: &str, event: GitHubWebhookEvent| GitHubWebhookSignal {
            repository: repo.to_owned(),
            event,
        };

        // Green CheckSuite on hardimpactdev/annotator main wakes signing.
        assert!(
            webhook(
                &service,
                &mk(
                    "hardimpactdev/annotator",
                    GitHubWebhookEvent::CheckSuite {
                        branch: Some("main".into()),
                        sha: GREEN.into(),
                        conclusion: "success".into(),
                    }
                )
            )
            .await
            .unwrap()
        );

        // Green Checks verdict and Required checks on hardimpactdev/annotator main wake signing.
        for check_name in [CHECKS_VERDICT_JOB_NAME, REQUIRED_CHECKS_JOB_NAME] {
            assert!(
                webhook(
                    &service,
                    &mk(
                        "hardimpactdev/annotator",
                        GitHubWebhookEvent::CheckRun {
                            name: check_name.into(),
                            branch: Some("main".into()),
                            sha: GREEN.into(),
                            conclusion: "success".into(),
                        }
                    )
                )
                .await
                .unwrap(),
                "{check_name} on annotator main must wake"
            );
        }

        // Unrelated check run, non-main branch, failed suite, Release event, or unapproved repo are ignored.
        for (label, ignored) in [
            (
                "unrelated check run",
                mk(
                    "hardimpactdev/annotator",
                    GitHubWebhookEvent::CheckRun {
                        name: "Lint".into(),
                        branch: Some("main".into()),
                        sha: GREEN.into(),
                        conclusion: "success".into(),
                    },
                ),
            ),
            (
                "non-main branch",
                mk(
                    "hardimpactdev/annotator",
                    GitHubWebhookEvent::CheckSuite {
                        branch: Some("feature".into()),
                        sha: GREEN.into(),
                        conclusion: "success".into(),
                    },
                ),
            ),
            (
                "failed check suite",
                mk(
                    "hardimpactdev/annotator",
                    GitHubWebhookEvent::CheckSuite {
                        branch: Some("main".into()),
                        sha: GREEN.into(),
                        conclusion: "failure".into(),
                    },
                ),
            ),
            (
                "external release tag",
                mk(
                    "hardimpactdev/annotator",
                    GitHubWebhookEvent::Release {
                        tag: BUILDS_TAG.into(),
                    },
                ),
            ),
            (
                "unapproved repository",
                mk(
                    "hardimpactdev/unknown",
                    GitHubWebhookEvent::CheckSuite {
                        branch: Some("main".into()),
                        sha: GREEN.into(),
                        conclusion: "success".into(),
                    },
                ),
            ),
        ] {
            assert!(
                !webhook(&service, &ignored).await.unwrap(),
                "expected ignored signal: {label}"
            );
        }

        // External repo webhook must NOT wake/auto-heal an Orbit fleet_rollout_failed pause.
        db::transaction(async |_| pause_fleet(CURRENT, Some("role.converge_failed")).await)
            .await
            .unwrap();
        assert!(
            !webhook(
                &service,
                &mk(
                    "hardimpactdev/annotator",
                    GitHubWebhookEvent::CheckSuite {
                        branch: Some("main".into()),
                        sha: GREEN.into(),
                        conclusion: "success".into(),
                    }
                )
            )
            .await
            .unwrap()
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn external_operator_webhook_wakes_signing_only_for_green_main_checks(_app: Application) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("orbit.sqlite");
        let settings =
            super::super::Settings::from_config(db_path.to_str().unwrap(), "127.0.0.1:0", 3)
                .unwrap();
        let service = super::super::Service {
            settings,
            source: github::release::Settings::new(
                "hardimpactdev/orbit",
                REQUIRED_CHECKS_JOB_NAME.into(),
            )
            .unwrap(),
            wake: Arc::new(Notify::new()),
        };

        change(Change::Enable).await.unwrap();

        let mk = |repo: &str, event: GitHubWebhookEvent| GitHubWebhookSignal {
            repository: repo.to_owned(),
            event,
        };

        // Green CheckSuite and gate CheckRuns on hardimpactdev/operator main wake signing.
        assert!(
            webhook(
                &service,
                &mk(
                    "hardimpactdev/operator",
                    GitHubWebhookEvent::CheckSuite {
                        branch: Some("main".into()),
                        sha: GREEN.into(),
                        conclusion: "success".into(),
                    }
                )
            )
            .await
            .unwrap()
        );
        for check_name in [CHECKS_VERDICT_JOB_NAME, REQUIRED_CHECKS_JOB_NAME] {
            assert!(
                webhook(
                    &service,
                    &mk(
                        "hardimpactdev/operator",
                        GitHubWebhookEvent::CheckRun {
                            name: check_name.into(),
                            branch: Some("main".into()),
                            sha: GREEN.into(),
                            conclusion: "success".into(),
                        }
                    )
                )
                .await
                .unwrap(),
                "{check_name} on operator main must wake"
            );
        }

        // Unrelated check run, non-main branch, failed suite, and Release event are ignored.
        for (label, ignored) in [
            (
                "unrelated check run",
                mk(
                    "hardimpactdev/operator",
                    GitHubWebhookEvent::CheckRun {
                        name: "Lint".into(),
                        branch: Some("main".into()),
                        sha: GREEN.into(),
                        conclusion: "success".into(),
                    },
                ),
            ),
            (
                "non-main branch",
                mk(
                    "hardimpactdev/operator",
                    GitHubWebhookEvent::CheckSuite {
                        branch: Some("feature".into()),
                        sha: GREEN.into(),
                        conclusion: "success".into(),
                    },
                ),
            ),
            (
                "failed check suite",
                mk(
                    "hardimpactdev/operator",
                    GitHubWebhookEvent::CheckSuite {
                        branch: Some("main".into()),
                        sha: GREEN.into(),
                        conclusion: "failure".into(),
                    },
                ),
            ),
            (
                "external release tag",
                mk(
                    "hardimpactdev/operator",
                    GitHubWebhookEvent::Release {
                        tag: BUILDS_TAG.into(),
                    },
                ),
            ),
        ] {
            assert!(
                !webhook(&service, &ignored).await.unwrap(),
                "expected ignored signal: {label}"
            );
        }

        // Verify external_signing_groups discovers annotator, operator, and vault independently
        // (and hardimpactdev/vault reuses the single external SigningInspection for both macOS
        // signing and Polar iOS).
        let groups = macos_auto::external_signing_groups();
        assert!(groups.contains(&("hardimpactdev/operator", vec![SigningProduct::Operator])));
        assert!(groups.contains(&("hardimpactdev/vault", vec![SigningProduct::Vault])));
        assert!(
            groups.iter().all(|(_, products)| !products.is_empty()),
            "every external mini signing group must be non-empty: {groups:?}"
        );

        // Green CheckSuite and gate CheckRuns on hardimpactdev/vault main wake signing/Polar,
        // while non-main branches and unrelated checks are ignored.
        assert!(
            webhook(
                &service,
                &mk(
                    "hardimpactdev/vault",
                    GitHubWebhookEvent::CheckSuite {
                        branch: Some("main".into()),
                        sha: GREEN.into(),
                        conclusion: "success".into(),
                    }
                )
            )
            .await
            .unwrap()
        );
        for check_name in [CHECKS_VERDICT_JOB_NAME, REQUIRED_CHECKS_JOB_NAME] {
            assert!(
                webhook(
                    &service,
                    &mk(
                        "hardimpactdev/vault",
                        GitHubWebhookEvent::CheckRun {
                            name: check_name.into(),
                            branch: Some("main".into()),
                            sha: GREEN.into(),
                            conclusion: "success".into(),
                        }
                    )
                )
                .await
                .unwrap(),
                "{check_name} on vault main must wake"
            );
        }
        assert!(
            !webhook(
                &service,
                &mk(
                    "hardimpactdev/vault",
                    GitHubWebhookEvent::CheckSuite {
                        branch: Some("feature".into()),
                        sha: GREEN.into(),
                        conclusion: "success".into(),
                    }
                )
            )
            .await
            .unwrap()
        );
    }
}
