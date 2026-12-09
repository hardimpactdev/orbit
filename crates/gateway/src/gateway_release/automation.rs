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
use super::{Outcome, release_id};
use crate::db::{self, Operation, Result, activities::NewActivity};
use crate::github::release::{BRANCH, BUILDS_TAG, CHECK_TIMEOUT, Inspection};
use crate::{AppState, access, github};

const PERIOD: Duration = Duration::from_secs(5 * 60);
const PATH: &str = "/api/v1/gateway/release-automation";

#[derive(Debug)]
pub(crate) struct State {
    enabled: bool,
    revision: i64,
    pause: Option<Pause>,
    last_tick: Option<Tick>,
    branch_head: Option<String>,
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
}

#[derive(Debug, Serialize, Deserialize)]
struct Pause {
    reason: PauseReason,
    since: DateTime<Utc>,
    record: i64,
    release: String,
    sha: String,
    error_code: Option<String>,
    snapshot: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PauseReason {
    ReleaseFailed,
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
        record: record.id,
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

pub(super) async fn wake_after_commit() -> Result<()> {
    laravel::db::after_commit(|| async {
        if let Ok(release) = super::service().await {
            release.wake.notify_one();
        }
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

pub(crate) async fn run(gateway: AppState, release: super::Service) {
    let mut fallback = None;
    let mut webhook_configured = true;
    loop {
        match db::github::webhook_configured().await {
            Ok(configured) => webhook_configured = configured,
            Err(_) => tracing::error!("automatic Gateway releases: read GitHub webhook mode"),
        }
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
                    |error| webhook_configured && *error == github::GitHubError::Unavailable,
                )
                .await
            },
        )
        .await;
        match result {
            Ok(Some(operation)) => super::start(&gateway, operation),
            Ok(None) => {}
            Err(err) => tracing::error!(%err, "check automatic Gateway releases"),
        }
        wait(&release.wake, &mut fallback, webhook_configured).await;
    }
}

/// Read GitHub outside the transaction. Recheck the controls and live revision at admission
/// so a disable, pause or manual release during a check takes effect immediately.
async fn tick<F>(
    gateway: &AppState,
    current: impl Fn() -> Option<String> + Send + Sync,
    inspect: impl FnOnce(String, HashSet<String>) -> F + Send,
) -> Result<Option<Operation>>
where
    F: Future<Output = github::Result<Inspection>> + Send,
{
    let before = state().await?;
    if !before.running() || records::active().await? {
        return Ok(None);
    }
    let deployed = current();
    let mut head = None;
    let mut check = Tick::new(TickResult::NotAdopted);
    if let Some(sha) = &deployed {
        let failed = records::failed_commits().await?;
        match inspect(sha.clone(), failed).await {
            Ok(inspection) => {
                head = Some(inspection.head);
                check.result = TickResult::UpToDate;
                check.sha = inspection.green;
            }
            Err(err) => {
                tracing::warn!(%err, "could not check main for a Gateway release");
                check.result = TickResult::SourceUnavailable;
                check.error_code = Some("gateway.release_source_unavailable".into());
                check.message = Some(err.to_string());
            }
        }
    }
    db::transaction(async move |_| {
        if state().await?.revision != before.revision
            || records::active().await?
            || current() != deployed
        {
            return Ok(None);
        }
        let mut operation = None;
        if let (Some(sha), Some(previous)) = (&check.sha, &deployed)
            && sha != previous
            && let Some(node) = access::gateway_node(gateway).await?
        {
            let (op, record) = records::admit(
                &node,
                Admission {
                    commit: sha,
                    previous,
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
                json!({"sha": sha}),
            )
            .await?;
            check.result = TickResult::Queued;
            check.record = Some(record.id);
            operation = Some(op);
        } else if check.sha.is_some() {
            check.result = TickResult::NotAdopted;
        }
        save_tick(&check, head.as_deref()).await?;
        Ok(operation)
    })
    .await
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
        let op = tick(&gateway, current, async |sha, failed: HashSet<String>| {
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
            tick(&gateway, current, |_, _| async {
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

        let op = tick(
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
        assert_eq!(state().await.unwrap().pause.unwrap().record, record.id);
    }
}
