//! Native Hub releases. The SQLite record admits one Operation, and the old binary's
//! transient unit owns the switch until it publishes a durable result.

pub(crate) mod agent_assets;
pub(crate) mod app_delivery;
pub(crate) mod automation;
pub(crate) mod backup;
pub(crate) mod broker_config;
pub(crate) mod candidate;
pub(crate) mod conn_server;
mod install;
pub(crate) mod ios_delivery;
pub(crate) mod macos_signing;
pub(crate) mod records;
pub(crate) mod release_storage;
mod swap;

use std::fs;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;

use crate::operations::JobResult;
use anyhow::{Context as _, Result, ensure};
use chrono::Utc;
use orbit_proto::stream;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    AppState, db,
    operations::{self, Job, JobError, db_err},
};

use install::{LAYOUTS, Layout};
pub(crate) use install::{Version, is_hex, release_id};

pub use orbit_hub_core::operations::kinds::HUB_RELEASE as KIND;
use orbit_hub_core::release_assets::HUB_DOWNLOAD_UNAVAILABLE;
pub(crate) const FAILED: &str = "hub.release_failed";
pub(crate) const SWAP_ARG: &str = swap::ARG;
pub(crate) use swap::{main as run_helper, running_unit, serving_unit, systemctl};

/// The commit a release build is stamped with: `ORBIT_HUB_BUILD_COMMIT`, else `ORBIT_GATEWAY_BUILD_COMMIT`.
///
/// Read in this crate, which nothing depends on, and in no crate below it: Cargo rebuilds a crate when a variable
/// it reads at compile time changes, and every release has another commit.
const BUILD_COMMIT: Option<&str> = match option_env!("ORBIT_HUB_BUILD_COMMIT") {
    Some(commit) => Some(commit),
    None => option_env!("ORBIT_GATEWAY_BUILD_COMMIT"),
};

// Cargo unifies features across selected packages. A stamped Hub must never
// ship the loopback-only provider client from a test dependency.
const _: () = assert!(
    BUILD_COMMIT.is_none() || !orbit_hub_core::TEST_FIXTURES,
    "build the Hub release without test-fixtures"
);

pub(crate) const VERSION: &str = match BUILD_COMMIT {
    Some(commit) => commit,
    None => env!("CARGO_PKG_VERSION"),
};

#[derive(Deserialize, Serialize)]
pub(crate) struct Health {
    pub status: String,
    pub version: String,
}

/// The Hub's health check on its own host, for its `ORBIT_LISTEN`.
pub(crate) fn health_url(listen: &str) -> Result<String> {
    let (host, port) = crate::app::listen_address(listen)?;
    let host = match host.as_str() {
        "0.0.0.0" => "127.0.0.1".into(),
        "::" => "[::1]".into(),
        host if host.contains(':') => format!("[{host}]"),
        _ => host,
    };
    Ok(format!("http://{host}:{port}/health"))
}

#[derive(Clone)]
pub(crate) struct Settings {
    /// Where retained and staged releases are looked up.
    layouts: &'static [Layout; 2],
    /// The layout this Hub serves from.
    layout: &'static Layout,
    database: PathBuf,
    health_url: String,
    keep: usize,
}

impl Settings {
    pub fn from_config(db: &str, listen: &str, keep: usize) -> Result<Self> {
        Ok(Self {
            layouts: &LAYOUTS,
            layout: install::running(&LAYOUTS, &std::env::current_exe()?),
            database: std::path::absolute(db)?,
            health_url: health_url(listen)?,
            keep,
        })
    }

    pub fn current(&self) -> Result<Version> {
        ensure!(
            cfg!(target_os = "linux"),
            "Hub releases require Linux systemd"
        );
        let current = install::current(self.layout)?;
        let binary = install::binary(self.layout, &current.commit).canonicalize()?;
        ensure!(
            current.commit == VERSION && std::env::current_exe()?.canonicalize()? == binary,
            "the Hub is not running from the selected release"
        );
        Ok(current)
    }

    pub fn needs_download(&self, commit: &str) -> bool {
        matches!(install::select(self.layouts, commit), Ok(None))
    }

    pub fn version(&self, id: &str) -> Result<Version> {
        ensure!(is_hex(id, 12), "invalid release version");
        let mut found = None;
        for layout in self.layouts {
            if layout.root.join(id).try_exists()? {
                ensure!(found.is_none(), "conflicting Hub release layouts");
                found = Some(install::read_version(layout, id)?);
            }
        }
        found.context("missing Hub release")
    }

    /// Whether the retained release `commit` can serve from this Hub's database, or a backup of it.
    pub fn reads_database(&self, commit: &str) -> Result<bool> {
        let layout = install::select(self.layouts, commit)?.context("missing Hub release")?;
        candidate::reads_database(&install::binary(layout, commit))
    }

    pub(crate) fn database_path(&self) -> &std::path::Path {
        &self.database
    }

    /// These settings with every release looked up below `base`.
    #[cfg(test)]
    pub(crate) fn with_releases_in(mut self, base: &std::path::Path) -> Self {
        self.layouts = Box::leak(Box::new(install::layouts(base, "orbit")));
        self.layout = &self.layouts[0];
        self
    }

    /// Retains `commit` with `binary`, as a finished release leaves it.
    #[cfg(test)]
    pub(crate) fn retain_release(&self, commit: &str, binary: &[u8]) {
        use sha2::Digest as _;
        fs::create_dir_all(&self.layout.root).expect("create the release root");
        let source = self.layout.root.join("source");
        fs::write(&source, binary).expect("write the release binary");
        let sha256 = format!("{:x}", sha2::Sha256::digest(binary));
        install::stage(self.layout, commit, &source, &sha256).expect("retain the release");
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
    let target = install::select(settings.layouts, &rec.sha)?.unwrap_or(settings.layout);
    let sha = rec.sha.clone();
    match rec.trigger {
        records::Trigger::Deploy | records::Trigger::Auto => {
            if !tokio::task::spawn_blocking(move || install::stage_local(target, &sha)).await?? {
                ensure!(target == settings.layout, "staged Hub release disappeared");
                let download = service
                    .source
                    .download(
                        api,
                        crate::github::release::Binary::Hub,
                        &rec.sha,
                        &target.root,
                    )
                    .await
                    .context("download the Hub release from builds-main")?
                    .context("no Hub binary was published for this commit")?;
                let sha = rec.sha.clone();
                tokio::task::spawn_blocking(move || {
                    install::stage(target, &sha, download.file.path(), &download.sha256)
                })
                .await??;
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

    let binary = install::binary(target, &rec.sha);
    ensure!(
        tokio::task::spawn_blocking(move || candidate::reads_database(&binary)).await??,
        "release {} is from before the Hub's records were renamed and cannot read its database",
        release_id(&rec.sha)
    );

    let snapshot = settings
        .layout
        .root
        .join(release_id(&rec.previous))
        .join("backups")
        .join(rec.operation_id.to_string());
    backup::snapshot(&snapshot)
        .await
        .context("back up the Hub database")?;
    if let Some(source) = &rec.restore_from {
        backup::check_restore(source, &snapshot).context("check the previous release backup")?;
    }
    // A plan within the legacy layout names none, so an older retained release can still read it.
    let legacy = install::legacy(&LAYOUTS);
    let explicit = settings.layout != legacy || target != legacy;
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

/// A download that broke off says nothing about the build, unlike a wrong checksum or any other preparation failure.
fn prepare_error(err: &anyhow::Error) -> &'static str {
    match err.downcast_ref() {
        Some(crate::github::GitHubError::Unavailable) => HUB_DOWNLOAD_UNAVAILABLE,
        _ => "hub.release_prepare_failed",
    }
}

async fn release(service: &Service, api: &str, rec: &records::Record) -> ResultRecord {
    let settings = &service.settings;
    let plan = match swap::resume(rec, settings.layout) {
        Ok(Some(plan)) => plan,
        Ok(None) => match prepare(service, api, rec).await {
            Ok(plan) => plan,
            Err(err) => {
                return ResultRecord::failed(prepare_error(&err), format!("{err:#}"));
            }
        },
        Err(err) => {
            return ResultRecord::failed("hub.release_journal_invalid", format!("{err:#}"));
        }
    };
    let result = match swap::dispatch(&plan).await {
        Ok(result) => result,
        Err(err) => ResultRecord::error(
            Outcome::Failed,
            "hub.release_swap_failed",
            format!("{err:#}"),
            Some(plan.snapshot.clone()),
        ),
    };
    if let Err(err) = retain(settings, rec, result.outcome).await {
        tracing::warn!(operation = %rec.operation_id, %err, "could not prune Hub releases");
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
    use orbit_hub_core::state::hub_var;
    Settings::new(
        &hub_var("ORBIT_HUB_RELEASE_REPOSITORY").unwrap_or_else(|_| DEFAULT_REPOSITORY.into()),
        hub_var("ORBIT_HUB_RELEASE_CHECK").unwrap_or_else(|_| DEFAULT_CHECK.into()),
    )
    .context("invalid ORBIT_HUB_RELEASE_REPOSITORY or ORBIT_HUB_RELEASE_CHECK (or their ORBIT_GATEWAY_* names)")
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
            .ok_or_else(|| JobError::coded(FAILED, "Hub release record is missing"))?;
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
        // An automatic release only moves forward. Any other target may be a Hub from before the rename, which cannot
        // start while the receipts are read under their present name.
        let result = if rec.trigger != records::Trigger::Auto
            && rec.previous == VERSION
            && let Err(err) = state
                .bus
                .read_receipts_from(stream::LEGACY_HUB_RECEIPTS)
                .await
        {
            ResultRecord::failed("hub.release_prepare_failed", err)
        } else {
            release(&release_service, &state.github_api, &rec).await
        };
        // Whoever gets here serves on: the verified target, or the Hub that keeps or takes its place back.
        settle_receipts(&state).await;
        serde_json::to_value(result).map_err(|err| JobError::coded(FAILED, err))
    })
}

/// Hands the receipts over to [`stream::HUB_RECEIPTS`], now that no release can switch back to a Hub that reads them under
/// the former name. When it does not work out, this Hub keeps reading them there; its next start or release tries again.
async fn settle_receipts(state: &AppState) {
    if let Err(err) = state.bus.read_receipts_from(stream::HUB_RECEIPTS).await {
        tracing::warn!(%err, "could not hand the receipts over");
    }
}

/// [`settle_receipts`] at start, unless a release is still open: its Operation does it once it settled.
pub(crate) async fn settle_receipts_at_start(state: AppState) {
    match records::active().await {
        Ok(false) => settle_receipts(&state).await,
        Ok(true) => {}
        Err(err) => tracing::warn!(%err, "could not read the open Hub release"),
    }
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
pub async fn finish_hub_release(op: &mut db::Operation, outcome: JobResult) -> db::Result<()> {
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
                .unwrap_or(crate::hub_release::FAILED);
            let message = result.message.as_deref().unwrap_or("Hub release failed.");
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
