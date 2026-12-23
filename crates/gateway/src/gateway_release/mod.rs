//! Native Gateway releases. The SQLite record admits one Operation, and the old binary's
//! transient unit owns the switch until it publishes a durable result.

pub(crate) mod agent_assets;
pub(crate) mod app_delivery;
pub(crate) mod automation;
pub(crate) mod backup;
mod broker_config;
mod install;
pub(crate) mod ios_delivery;
pub(crate) mod macos_signing;
pub(crate) mod records;
pub(crate) mod release_storage;
pub(crate) mod station;
mod swap;

use std::fs;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;

use crate::operations::JobResult;
use anyhow::{Context as _, Result, ensure};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    AppState, db,
    operations::{self, Job, JobError, db_err},
};

use install::{LAYOUTS, Layout};
pub(crate) use install::{Version, is_hex, release_id};

pub use orbit_gateway_core::operations::kinds::GATEWAY_RELEASE as KIND;
pub(crate) const FAILED: &str = "gateway.release_failed";
pub(crate) const SWAP_ARG: &str = swap::ARG;
pub(crate) use swap::main as run_helper;

pub(crate) const VERSION: &str = match option_env!("ORBIT_GATEWAY_BUILD_COMMIT") {
    Some(commit) => commit,
    None => env!("CARGO_PKG_VERSION"),
};

#[derive(Deserialize, Serialize)]
pub(crate) struct Health {
    pub status: String,
    pub version: String,
}

#[derive(Clone)]
pub(crate) struct Settings {
    layout: &'static Layout,
    database: PathBuf,
    health_url: String,
    keep: usize,
}

impl Settings {
    pub fn from_config(db: &str, listen: &str, keep: usize) -> Result<Self> {
        let (host, port) = crate::app::listen_address(listen)?;
        let host = match host.as_str() {
            "0.0.0.0" => "127.0.0.1".into(),
            "::" => "[::1]".into(),
            host if host.contains(':') => format!("[{host}]"),
            _ => host,
        };
        Ok(Self {
            layout: &LAYOUTS[0],
            database: std::path::absolute(db)?,
            health_url: format!("http://{host}:{port}/health"),
            keep,
        })
    }

    pub fn current(&self) -> Result<Version> {
        ensure!(
            cfg!(target_os = "linux"),
            "Gateway releases require Linux systemd"
        );
        let current = install::current(self.layout)?;
        let binary = install::binary(self.layout, &current.commit).canonicalize()?;
        ensure!(
            current.commit == VERSION && std::env::current_exe()?.canonicalize()? == binary,
            "the Gateway is not running from the selected release"
        );
        Ok(current)
    }

    pub fn needs_download(&self, commit: &str) -> bool {
        matches!(install::select(&*LAYOUTS, commit), Ok(None))
    }

    pub fn version(&self, id: &str) -> Result<Version> {
        ensure!(is_hex(id, 12), "invalid release version");
        let mut found = None;
        for layout in LAYOUTS.iter() {
            if layout.root.join(id).try_exists()? {
                ensure!(found.is_none(), "conflicting Gateway release layouts");
                found = Some(install::read_version(layout, id)?);
            }
        }
        found.context("missing Gateway release")
    }

    pub(crate) fn database_path(&self) -> &std::path::Path {
        &self.database
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Queued,
    Running,
    Verified,
    SwitchedBack,
    Failed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Verified => "verified",
            Self::SwitchedBack => "switched_back",
            Self::Failed => "failed",
        }
    }

    pub fn parse(outcome: &str) -> Option<Self> {
        [
            Self::Queued,
            Self::Running,
            Self::Verified,
            Self::SwitchedBack,
            Self::Failed,
        ]
        .into_iter()
        .find(|value| value.as_str() == outcome)
    }

    pub fn finished(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }
}

/// Persisted by the helper, then copied to the Operation and the release record together.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ResultRecord {
    pub outcome: Outcome,
    pub error_code: Option<String>,
    pub message: Option<String>,
    pub snapshot: Option<PathBuf>,
}

impl ResultRecord {
    fn verified(snapshot: PathBuf) -> Self {
        Self {
            outcome: Outcome::Verified,
            error_code: None,
            message: None,
            snapshot: Some(snapshot),
        }
    }

    fn error(outcome: Outcome, code: &str, message: String, snapshot: Option<PathBuf>) -> Self {
        Self {
            outcome,
            error_code: Some(code.to_owned()),
            message: Some(orbit_redact::redact_credentials(&message)),
            snapshot,
        }
    }

    pub fn failed(code: &str, message: String) -> Self {
        Self::error(Outcome::Failed, code, message, None)
    }
}

async fn prepare(service: &Service, api: &str, rec: &records::Record) -> Result<swap::Plan> {
    ensure!(
        is_hex(&rec.sha, 40) && is_hex(&rec.previous, 40),
        "invalid recorded release commit"
    );
    let settings = &service.settings;
    let target = install::select(&*LAYOUTS, &rec.sha)?.unwrap_or(settings.layout);
    let sha = rec.sha.clone();
    match rec.trigger {
        records::Trigger::Deploy | records::Trigger::Auto => {
            if !tokio::task::spawn_blocking(move || install::stage_local(target, &sha)).await?? {
                ensure!(
                    target == settings.layout,
                    "staged Gateway release disappeared"
                );
                let download = service
                    .source
                    .download(
                        api,
                        crate::github::release::Binary::Gateway,
                        &rec.sha,
                        &target.root,
                    )
                    .await
                    .context("download the Gateway release from builds-main")?
                    .context("no Gateway binary was published for this commit")?;
                if rec.trigger == records::Trigger::Auto {
                    check_promoted_gateway(&rec.sha, &download.sha256).await?;
                }
                let sha = rec.sha.clone();
                tokio::task::spawn_blocking(move || {
                    install::stage(target, &sha, download.file.path(), &download.sha256)
                })
                .await??;
            }
            if rec.trigger == records::Trigger::Auto {
                // The staged binary, downloaded now or earlier, is the one the swap installs.
                let sha = rec.sha.clone();
                let staged = tokio::task::spawn_blocking(move || {
                    install::read_version(target, release_id(&sha))
                })
                .await??;
                check_promoted_gateway(&rec.sha, &staged.sha256).await?;
            }
        }
        records::Trigger::Rollback => {
            tokio::task::spawn_blocking(move || {
                let version = install::read_version(target, release_id(&sha))?;
                ensure!(version.commit == sha, "the rollback version changed");
                install::verify(&install::binary(target, &sha), &version.sha256)
            })
            .await??;
        }
    }

    let snapshot = settings
        .layout
        .root
        .join(release_id(&rec.previous))
        .join("backups")
        .join(rec.operation_id.to_string());
    backup::snapshot(&snapshot)
        .await
        .context("back up the Gateway database")?;
    if let Some(source) = &rec.restore_from {
        backup::check_restore(source, &snapshot).context("check the previous release backup")?;
    }
    let explicit = settings.layout != &LAYOUTS[0] || target != &LAYOUTS[0];
    let plan = swap::Plan {
        operation: rec.operation_id,
        root: settings.layout.root.clone(),
        previous_layout: explicit.then(|| settings.layout.clone()),
        target_layout: explicit.then(|| target.clone()),
        previous: rec.previous.clone(),
        target: rec.sha.clone(),
        snapshot,
        restore_from: rec.restore_from.clone(),
        rollback: rec.trigger == records::Trigger::Rollback,
        database: settings.database.canonicalize()?,
        health_url: settings.health_url.clone(),
    };
    plan.validate()?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(swap::journal(&plan.root, rec.operation_id))?;
    install::write_json(&swap::plan_path(&plan.root, rec.operation_id), &plan)?;
    Ok(plan)
}

/// Refuses an automatic Gateway release of the promoted Hub commit whose binary is not the promoted
/// `hub-linux-x86_64` digest.
async fn check_promoted_gateway(sha: &str, sha256: &str) -> Result<()> {
    automation::promoted::check_digest(automation::promoted::HUB, sha, sha256)
        .await
        .map_err(anyhow::Error::msg)
}

async fn release(service: &Service, api: &str, rec: &records::Record) -> ResultRecord {
    let settings = &service.settings;
    let plan = match swap::resume(rec, settings.layout) {
        Ok(Some(plan)) => plan,
        Ok(None) => match prepare(service, api, rec).await {
            Ok(plan) => plan,
            Err(err) => {
                return ResultRecord::failed("gateway.release_prepare_failed", format!("{err:#}"));
            }
        },
        Err(err) => {
            return ResultRecord::failed("gateway.release_journal_invalid", format!("{err:#}"));
        }
    };
    let result = match swap::dispatch(&plan).await {
        Ok(result) => result,
        Err(err) => ResultRecord::error(
            Outcome::Failed,
            "gateway.release_swap_failed",
            format!("{err:#}"),
            Some(plan.snapshot.clone()),
        ),
    };
    if let Err(err) = retain(settings, rec, result.outcome).await {
        tracing::warn!(operation = %rec.operation_id, %err, "could not prune Gateway releases");
    }
    result
}

async fn retain(settings: &Settings, rec: &records::Record, outcome: Outcome) -> Result<()> {
    let way_back;
    let pinned = match outcome {
        Outcome::Verified => [rec.sha.as_str(), rec.previous.as_str()],
        Outcome::SwitchedBack => {
            way_back = records::verified(&rec.previous)
                .await
                .map_err(|err| anyhow::anyhow!("{err}"))?
                .map(|last| last.previous);
            [
                rec.previous.as_str(),
                way_back.as_deref().unwrap_or(&rec.previous),
            ]
        }
        _ => return Ok(()),
    };
    let installed = records::retained_order()
        .await
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    install::prune(settings.layout, pinned, &installed, settings.keep)
}

#[derive(Clone)]
pub(crate) struct Service {
    pub settings: Settings,
    pub source: crate::github::release::Settings,
    pub wake: std::sync::Arc<tokio::sync::Notify>,
}

pub(crate) async fn service() -> db::Result<laravel::container::Inject<Service>> {
    laravel::container::resolve::<Service>().await
}

pub(crate) fn source_from_env() -> Result<crate::github::release::Settings> {
    use crate::github::release::{DEFAULT_CHECK, DEFAULT_REPOSITORY, Settings};
    Settings::new(
        &std::env::var("ORBIT_GATEWAY_RELEASE_REPOSITORY")
            .unwrap_or_else(|_| DEFAULT_REPOSITORY.into()),
        std::env::var("ORBIT_GATEWAY_RELEASE_CHECK").unwrap_or_else(|_| DEFAULT_CHECK.into()),
    )
    .context("invalid ORBIT_GATEWAY_RELEASE_REPOSITORY or ORBIT_GATEWAY_RELEASE_CHECK")
}

pub(crate) fn start(state: &AppState, operation: db::Operation) {
    let job = job(state, &operation);
    operations::run(state, operation, |_| job);
}

pub(crate) fn job(state: &AppState, operation: &db::Operation) -> Job {
    let state = state.clone();
    let id = operation.id;
    let node = operation.node.clone();
    Box::pin(async move {
        let release_service = service()
            .await
            .map_err(|err| JobError::coded(FAILED, db_err(err)))?;
        let rec = records::by_operation(id)
            .await
            .map_err(|err| JobError::coded(FAILED, db_err(err)))?
            .ok_or_else(|| JobError::coded(FAILED, "Gateway release record is missing"))?;
        begin(&rec, &node, async {
            tokio::time::timeout(
                crate::github::release::CHECK_TIMEOUT,
                release_service
                    .source
                    .manual_is_older(&state.github_api, &rec.sha, &rec.previous),
            )
            .await
            .unwrap_or(Err(crate::github::GitHubError::Unavailable))
        })
        .await
        .map_err(|err| JobError::coded(FAILED, db_err(err)))?;
        let result = release(&release_service, &state.github_api, &rec).await;
        serde_json::to_value(result).map_err(|err| JobError::coded(FAILED, err))
    })
}

async fn begin<F>(record: &records::Record, node: &str, older: F) -> db::Result<()>
where
    F: Future<Output = crate::github::Result<bool>> + Send,
{
    if record.outcome != Outcome::Queued {
        return Ok(());
    }
    // If GitHub cannot tell whether this is a pin, require an explicit resume.
    let manual_pin =
        record.trigger == records::Trigger::Deploy && !matches!(older.await, Ok(false));
    db::transaction(async move |_| {
        if manual_pin {
            automation::pause(node, record, automation::PauseReason::ManualDeploy).await?;
        }
        records::mark_running(record.operation_id).await
    })
    .await
}

/// The release and its Operation settle together, including the swap outcome when it failed.
pub async fn finish_gateway_release(op: &mut db::Operation, outcome: JobResult) -> db::Result<()> {
    use crate::operations::{JobError, conclude};

    let (result, job_error) = match outcome {
        Ok(value) => (
            serde_json::from_value::<ResultRecord>(value)
                .map_err(|err| laravel::Error::msg(err.to_string()))?,
            None,
        ),
        Err(err) => (
            ResultRecord::failed(err.code(), err.message().to_owned()),
            Some(err),
        ),
    };
    let value = json!(result);
    if result.outcome == Outcome::Verified {
        conclude(op, Ok(value));
    } else {
        let error = job_error.unwrap_or_else(|| {
            let code = result
                .error_code
                .as_deref()
                .unwrap_or(crate::gateway_release::FAILED);
            let message = result
                .message
                .as_deref()
                .unwrap_or("Gateway release failed.");
            JobError::coded(code, message)
        });
        conclude(op, Err(error));
        op.result = Some(value);
    }
    let finished = op.finished_at.unwrap_or_else(Utc::now);
    db::transaction(async |_| {
        records::finish(op.id, &result, finished).await?;
        if let Some(record) = records::by_operation(op.id).await? {
            automation::settled(&op.node, &record).await?;
        }
        db::finish_operation_in_tx(op).await?;
        automation::wake_after_commit().await
    })
    .await
}
