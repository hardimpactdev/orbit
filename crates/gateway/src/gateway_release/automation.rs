use std::collections::HashSet;
use std::path::PathBuf;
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

use super::macos_signing::auto as macos_auto;
use super::macos_signing::chromium as chromium_auto;
use super::polar as polar_auto;
use super::records::{self, Admission, Record, Trigger};
use super::{Outcome, agent_assets, release_id};
use crate::db::{self, Operation, Result, activities::NewActivity};
use crate::github::release::{BRANCH, BUILDS_TAG, CHECK_TIMEOUT, Inspection, SigningProduct};
use crate::{
    AppState, access,
    api::{ApiResult, converge},
    github,
    locks::{Key, ResourceKind},
};
use orbit_gateway_core::macos_signing::SigningTimeouts;
use orbit_proto::macos_signing::SIGNING_HOST;

mod fleet;

const PERIOD: Duration = Duration::from_secs(5 * 60);
const PATH: &str = "/api/v1/gateway/release-automation";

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
    fn running(&self) -> bool {
        self.enabled && self.pause.is_none()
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PauseReason {
    ReleaseFailed,
    FleetRolloutFailed,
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
    if !release.source.matches_repository(&signal.repository) {
        return Ok(false);
    }
    let matches = match &signal.event {
        Event::CheckSuite {
            branch, conclusion, ..
        } => conclusion == "success" && branch.as_deref() == Some(BRANCH),
        Event::CheckRun {
            name, conclusion, ..
        } => conclusion == "success" && name == &release.source.check,
        Event::Release { tag } => tag == BUILDS_TAG,
        _ => false,
    };
    if matches && state().await?.running() {
        polar_auto::polar_wake().notify_one();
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
            Self::PolarRetry(deadline) => {
                time::sleep_until(deadline).await;
                Ok(())
            }
        }
    }
}

pub(crate) async fn run(gateway: AppState, release: super::Service) {
    let mut fallback = None;
    loop {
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
        let result = tick_with_signing(
            &gateway,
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
                                .inspect(&gateway.github_api, &commit, &failed),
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
                                .newer_green_agent(&gateway.github_api, previous.as_deref()),
                        )
                        .await
                        .unwrap_or(Err(github::GitHubError::Unavailable))
                    },
                    retry,
                )
                .await
            },
            async |commit, platform| {
                agent_assets::rollout_pin(&release.source, &gateway.github_api, &commit, platform)
                    .await
            },
            async |target_agent_sha, gate| {
                let watermarks = macos_auto::settled_watermarks(&gateway)
                    .await
                    .unwrap_or_default();
                let signing_inspection = match github::retry_webhook_read(
                    || async {
                        time::timeout(
                            CHECK_TIMEOUT,
                            release
                                .source
                                .inspect_signing_inputs_since(&gateway.github_api, &watermarks),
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
                };

                let station_tech_outcome = if let Some(inspection) = signing_inspection.as_ref() {
                    match macos_auto::reconcile_products(
                        &gateway,
                        release.settings.database_path(),
                        target_agent_sha.as_deref(),
                        inspection,
                        &[
                            SigningProduct::AgentStation,
                            SigningProduct::DarwinTechnician,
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

                Ok(merge_reconcile_outcomes(
                    merge_reconcile_outcomes(station_tech_outcome, chromium_outcome),
                    commander_outcome,
                ))
            },
            async |target_agent_sha, gate| {
                let inspection = github::retry_webhook_read(
                    || async {
                        time::timeout(
                            CHECK_TIMEOUT,
                            release.source.inspect_polar_release(&gateway.github_api),
                        )
                        .await
                        .unwrap_or(Err(github::GitHubError::Unavailable))
                    },
                    retry,
                )
                .await;
                let inspection = match inspection {
                    Ok(inspection) => inspection,
                    Err(error) => {
                        tracing::warn!(%error, "could not check CI Polar authorization on main");
                        return Ok(polar_auto::PolarReconcileOutcome::RetryAfter(
                            Instant::now() + polar_auto::INSPECT_RETRY_BACKOFF,
                        ));
                    }
                };
                polar_auto::reconcile(
                    &gateway,
                    target_agent_sha.as_deref(),
                    &inspection,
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
            },
        )
        .await;
        let pending = match result {
            Ok(Work::Gateway(operation)) => {
                super::start(&gateway, operation);
                None
            }
            Ok(Work::Fleet(admitted)) => {
                let id = admitted.operation.id;
                admitted.start(&gateway);
                Some(WaitFor::Fleet(id))
            }
            Ok(Work::WaitForFleet(id)) => Some(WaitFor::Fleet(id)),
            Ok(Work::Busy(nodes)) => Some(WaitFor::Nodes(nodes)),
            Ok(Work::BusyWithDeadline { nodes, deadline }) => {
                Some(WaitFor::NodesWithDeadline { nodes, deadline })
            }
            Ok(Work::WaitForMacosSigning) => Some(WaitFor::MacosSigning),
            Ok(Work::WaitForMacosSigningWithDeadline(deadline)) => {
                Some(WaitFor::MacosSigningWithDeadline(deadline))
            }
            Ok(Work::WaitForMiniPresence(presence)) => Some(WaitFor::MiniPresence(presence)),
            Ok(Work::RetryMacosSigning { deadline, presence }) => {
                Some(WaitFor::MacosSigningRetry { deadline, presence })
            }
            Ok(Work::RetryPolar { deadline }) => Some(WaitFor::PolarRetry(deadline)),
            Ok(Work::Recheck) => continue,
            Ok(Work::Idle) => None,
            Err(err) => {
                tracing::error!(%err, "check automatic Gateway releases");
                None
            }
        };
        if let Some(pending) = pending {
            tokio::select! {
                () = wait(&release.wake, &mut fallback, webhook_configured) => {}
                result = pending.ready(&gateway) => {
                    if let Err(err) = result {
                        tracing::error!(%err, "wait for fleet rollout");
                        wait(&release.wake, &mut fallback, webhook_configured).await;
                    }
                }
            }
        } else {
            wait(&release.wake, &mut fallback, webhook_configured).await;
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
    P: Future<Output = ApiResult<db::tools::Release>> + Send,
{
    tick_with_signing(
        gateway,
        current,
        inspect,
        newer_agent,
        resolve_pin,
        async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
        async |_, _| Ok(polar_auto::PolarReconcileOutcome::Idle),
    )
    .await
}

/// Read GitHub outside each transaction and fence admissions against concurrent control and release changes,
/// then reconcile automatic macOS release signing and Polar delivery when enabled, adopted, unpaused, and idle.
async fn tick_with_signing<I, A, P, S, R>(
    gateway: &AppState,
    current: impl Fn() -> Option<String> + Send + Sync,
    inspect: impl FnOnce(String, HashSet<String>) -> I + Send,
    newer_agent: impl FnOnce(Option<String>) -> A + Send,
    resolve_pin: impl FnMut(String, github::release::Platform) -> P + Send,
    reconcile_signing: impl FnOnce(Option<String>, SigningGate) -> S + Send,
    reconcile_polar: impl FnOnce(Option<String>, SigningGate) -> R + Send,
) -> Result<Work>
where
    I: Future<Output = github::Result<Inspection>> + Send,
    A: Future<Output = github::Result<Option<String>>> + Send,
    P: Future<Output = ApiResult<db::tools::Release>> + Send,
    S: Future<Output = Result<macos_auto::ReconcileOutcome>> + Send,
    R: Future<Output = Result<polar_auto::PolarReconcileOutcome>> + Send,
{
    let before = state().await?;
    if let Some(work) = fleet::settle(&before.fleet).await? {
        return Ok(work);
    }
    if !before.running() || records::active().await? {
        return Ok(Work::Idle);
    }
    let deployed = current();
    let gate = Gate {
        revision: before.revision,
        sha: deployed.as_deref(),
        current: &current,
    };
    let Some(sha) = &deployed else {
        db::transaction(async |_| {
            if gate.open().await? {
                save_tick(&Tick::new(TickResult::NotAdopted), None).await?;
            }
            Ok(())
        })
        .await?;
        return Ok(Work::Idle);
    };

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
                Err(error) => {
                    record_source_error(&error).await?;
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
    let agent_sha = match newer_agent(previous_agent.clone()).await {
        Ok(newer) => newer.or(previous_agent),
        Err(error) => {
            db::transaction(async |_| {
                if gate.open().await? {
                    record_source_error(&error).await?;
                }
                Ok(())
            })
            .await?;
            return Ok(Work::Idle);
        }
    };
    let work = fleet::roll_out(
        gateway,
        &before.fleet,
        sha,
        agent_sha.as_deref(),
        &gate,
        resolve_pin,
    )
    .await?;
    if !matches!(work, Work::Idle) {
        return Ok(work);
    }
    if !gate.open().await? {
        return Ok(Work::Idle);
    }
    let polar_outcome = match reconcile_polar(agent_sha.clone(), gate.signing()).await {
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
    let signing_work = match reconcile_signing(agent_sha, gate.signing()).await? {
        macos_auto::ReconcileOutcome::Idle => Work::Idle,
        macos_auto::ReconcileOutcome::WaitForMiniNode => Work::Busy(vec![SIGNING_HOST.into()]),
        macos_auto::ReconcileOutcome::WaitForMiniSigning => Work::WaitForMacosSigning,
        macos_auto::ReconcileOutcome::WaitForMiniPresence(presence) => {
            Work::WaitForMiniPresence(presence)
        }
        macos_auto::ReconcileOutcome::RetryAfter { deadline, presence } => {
            Work::RetryMacosSigning { deadline, presence }
        }
    };
    Ok(combine_walker_work(signing_work, polar_retry))
}

fn merge_reconcile_outcomes(
    first: macos_auto::ReconcileOutcome,
    second: macos_auto::ReconcileOutcome,
) -> macos_auto::ReconcileOutcome {
    use macos_auto::ReconcileOutcome;
    match (first, second) {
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

fn combine_walker_work(signing_work: Work, polar_retry: Option<Instant>) -> Work {
    let Some(polar_deadline) = polar_retry else {
        return signing_work;
    };
    match signing_work {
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
    }
}

async fn record_source_error(error: &github::GitHubError) -> Result<()> {
    tracing::warn!(%error, "could not check main for a release");
    let mut check = Tick::new(TickResult::SourceUnavailable);
    check.error_code = Some("gateway.release_source_unavailable".into());
    check.message = Some(error.to_string());
    save_tick(&check, None).await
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
    resolve_pin: impl FnMut(String, github::release::Platform) -> P + Send,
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
            resolve_pin,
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
        async |_| panic!("unexpected agent lookup"),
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
            async |_, _| Ok(macos_auto::ReconcileOutcome::WaitForMiniSigning),
            async |_, _| Err(laravel::Error::msg("transient polar db hiccup")),
        )
        .await
        .unwrap();
        assert!(matches!(work, Work::WaitForMacosSigning));
        assert!(!is_paused().await.unwrap());
    }
}
