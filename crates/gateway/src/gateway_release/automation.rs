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

use super::records::{self, Admission, Record, Trigger};
use super::{Outcome, agent_assets, release_id};
use crate::db::{self, Operation, Result, activities::NewActivity};
use crate::github::release::{BRANCH, BUILDS_TAG, CHECK_TIMEOUT, Inspection};
use crate::{
    AppState, access,
    api::{ApiResult, converge},
    github,
};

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
    Recheck,
}

enum WaitFor {
    Fleet(Uuid),
    Nodes(Vec<String>),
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
        let result = tick(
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
}

/// Read GitHub outside each transaction and fence admissions against concurrent control and release changes.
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
    fleet::roll_out(
        gateway,
        &before.fleet,
        sha,
        agent_sha.as_deref(),
        &gate,
        resolve_pin,
    )
    .await
}

async fn record_source_error(error: &github::GitHubError) -> Result<()> {
    tracing::warn!(%error, "could not check main for a release");
    let mut check = Tick::new(TickResult::SourceUnavailable);
    check.error_code = Some("gateway.release_source_unavailable".into());
    check.message = Some(error.to_string());
    save_tick(&check, None).await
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
}
