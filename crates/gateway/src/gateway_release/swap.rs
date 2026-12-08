//! The old binary runs this in a transient systemd unit, outside the Gateway's cgroup.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Output, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use uuid::Uuid;

use super::{Outcome, ResultRecord, backup, install};

const SERVICE: &str = "orbit-gateway.service";
pub(super) const ARG: &str = "release-swap";
const HEALTH_DEADLINE: Duration = Duration::from_secs(30);
const HEALTH_WINDOW: Duration = Duration::from_secs(3);
const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(90);
const SWAP_TIMEOUT: Duration = Duration::from_secs(480);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Plan {
    pub operation: Uuid,
    pub root: PathBuf,
    pub previous: String,
    pub target: String,
    pub snapshot: PathBuf,
    pub restore_from: Option<PathBuf>,
    pub database: PathBuf,
    pub health_url: String,
}

impl Plan {
    fn validate(&self) -> Result<()> {
        ensure!(
            install::is_hex(&self.previous, 40)
                && install::is_hex(&self.target, 40)
                && self.previous != self.target
                && self.root.is_absolute()
                && self.database.is_absolute(),
            "invalid Gateway swap plan"
        );
        Ok(())
    }

    fn result_path(&self) -> PathBuf {
        journal(&self.root, self.operation).join("result.json")
    }

    fn lock(&self) -> Result<File> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(journal(&self.root, self.operation).join("swap.lock"))?;
        lock.lock()?;
        Ok(lock)
    }

    fn started_path(&self) -> PathBuf {
        journal(&self.root, self.operation).join("started.json")
    }

    fn command(&self, recovery: bool) -> Command {
        let mut command = Command::new("systemd-run");
        let suffix = if recovery { "-recover" } else { "" };
        command
            .arg(format!(
                "--unit=orbit-gateway-release-{}{suffix}",
                self.operation
            ))
            .args([
                "--quiet",
                "--no-ask-password",
                "--collect",
                "--wait",
                "--property=Type=exec",
                "--property=RuntimeMaxSec=450",
                "--",
            ])
            .arg(install::binary(&self.root, &self.previous))
            .arg(ARG)
            .arg(plan_path(&self.root, self.operation));
        command
    }
}

pub(super) fn journal(root: &Path, operation: Uuid) -> PathBuf {
    root.join(".releases").join(operation.to_string())
}

pub(super) fn plan_path(root: &Path, operation: Uuid) -> PathBuf {
    journal(root, operation).join("plan.json")
}

async fn after_helper(plan: Plan) -> Result<Option<ResultRecord>> {
    // The restarted Gateway waits for the helper's lock. The helper can probe /health while
    // this task waits because startup only spawns the resumed Operation.
    timeout(
        SWAP_TIMEOUT,
        tokio::task::spawn_blocking(move || {
            let _lock = plan.lock()?;
            install::read_json(&plan.result_path())
        }),
    )
    .await??
}

pub(super) async fn dispatch(plan: &Plan) -> Result<ResultRecord> {
    let result = continue_swap(plan, async |plan| launch(plan, false).await).await;
    if result.is_err() && plan.started_path().try_exists()? {
        // A unit that exited without a result after starting the swap gets one recovery
        // attempt. The helper treats the intent marker as a request to put the old version back.
        return continue_swap(plan, async |plan| launch(plan, true).await).await;
    }
    result
}

async fn launch(plan: &Plan, recovery: bool) -> Result<()> {
    let out = command_output(plan.command(recovery), SWAP_TIMEOUT).await?;
    ensure!(
        out.status.success(),
        "transient Gateway swap unit failed ({})",
        out.status
    );
    Ok(())
}

async fn continue_swap(
    plan: &Plan,
    launch: impl AsyncFnOnce(&Plan) -> Result<()>,
) -> Result<ResultRecord> {
    if let Some(result) = after_helper(plan.clone()).await? {
        return Ok(result);
    }
    let started = launch(plan).await;
    // The helper may have exited after recording its result, or the unit may have been
    // started by the old Gateway just before it went down.
    if let Some(result) = after_helper(plan.clone()).await? {
        return Ok(result);
    }
    started?;
    anyhow::bail!("the transient Gateway swap unit left no result")
}

trait Host {
    fn flip(&mut self, commit: &str) -> Result<()>;
    async fn stop(&mut self) -> Result<()>;
    async fn restore(&mut self, source: &Path) -> Result<()>;
    async fn undo_restore(&mut self) -> Result<()>;
    async fn restart_and_probe(&mut self, commit: &str) -> Result<()>;
}

async fn switch(plan: &Plan, host: &mut impl Host, interrupted: bool) -> ResultRecord {
    let candidate = async {
        ensure!(!interrupted, "the release swap was interrupted");
        if let Some(source) = &plan.restore_from {
            host.stop().await?;
            host.restore(source).await?;
        }
        host.flip(&plan.target)?;
        host.restart_and_probe(&plan.target).await
    }
    .await;
    let Err(err) = candidate else {
        return ResultRecord::verified(plan.snapshot.clone());
    };
    let recovery: Result<()> = async {
        if plan.restore_from.is_some() {
            host.stop().await?;
            host.undo_restore().await?;
        }
        host.flip(&plan.previous)?;
        host.restart_and_probe(&plan.previous).await
    }
    .await;
    let snapshot = Some(plan.snapshot.clone());
    match recovery {
        Ok(()) => ResultRecord::error(
            Outcome::SwitchedBack,
            "gateway.release_switched_back",
            format!("The previous Gateway is serving again. {err:#}"),
            snapshot,
        ),
        Err(recovery) => ResultRecord::error(
            Outcome::Failed,
            "gateway.release_rollback_failed",
            format!("The release failed ({err:#}). Recovery failed ({recovery:#})."),
            snapshot,
        ),
    }
}

struct System<'a> {
    plan: &'a Plan,
    http: reqwest::Client,
}

impl Host for System<'_> {
    fn flip(&mut self, commit: &str) -> Result<()> {
        install::flip(&self.plan.root, commit)
    }

    async fn stop(&mut self) -> Result<()> {
        systemctl(&["stop", SERVICE]).await?;
        Ok(())
    }

    async fn restore(&mut self, source: &Path) -> Result<()> {
        backup::restore(&self.plan.database, source, self.plan.operation).await
    }

    async fn undo_restore(&mut self) -> Result<()> {
        backup::undo_restore(&self.plan.database, self.plan.operation).await
    }

    async fn restart_and_probe(&mut self, commit: &str) -> Result<()> {
        let _ = systemctl(&["reset-failed", SERVICE]).await;
        systemctl(&["restart", SERVICE]).await?;
        timeout(HEALTH_DEADLINE, self.probe(commit))
            .await
            .with_context(|| format!("Gateway did not serve /health at commit {commit}"))?;
        Ok(())
    }
}

impl System<'_> {
    async fn probe(&self, commit: &str) {
        let mut ticks = interval(Duration::from_secs(1));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut healthy = None;
        loop {
            ticks.tick().await;
            let Some(pid) = service_pid().await else {
                healthy = None;
                continue;
            };
            if !runs_binary(pid, &install::binary(&self.plan.root, commit)) {
                healthy = None;
                continue;
            }
            let version = async {
                self.http
                    .get(&self.plan.health_url)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<super::Health>()
                    .await
            }
            .await;
            if !version.is_ok_and(|health| health.status == "ok" && health.version == commit) {
                healthy = None;
                continue;
            }
            match healthy {
                Some((previous, since)) if pid == previous => {
                    if Instant::now() - since >= HEALTH_WINDOW {
                        return;
                    }
                }
                _ => healthy = Some((pid, Instant::now())),
            }
        }
    }
}

async fn service_pid() -> Option<u32> {
    let output = systemctl(&["show", "--property=MainPID", "--value", SERVICE])
        .await
        .ok()?;
    std::str::from_utf8(&output)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|&pid| pid != 0)
}

fn runs_binary(pid: u32, binary: &Path) -> bool {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"));
    exe.is_ok_and(|exe| binary.canonicalize().is_ok_and(|path| path == exe))
}

async fn systemctl(args: &[&str]) -> Result<Vec<u8>> {
    let mut command = Command::new("systemctl");
    command.arg("--no-ask-password").args(args);
    let output = command_output(command, SYSTEMCTL_TIMEOUT).await?;
    ensure!(
        output.status.success(),
        "systemctl {} failed ({})",
        args[0],
        output.status
    );
    Ok(output.stdout)
}

async fn command_output(mut command: Command, budget: Duration) -> Result<Output> {
    let output = timeout(
        budget,
        command
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("systemd command timed out")??;
    Ok(output)
}

async fn worker(path: &Path) -> Result<()> {
    let plan: Plan = install::read_json(path)?.context("missing Gateway swap plan")?;
    plan.validate()?;
    let _lock = plan.lock()?;
    if plan.result_path().is_file() {
        return Ok(());
    }
    let started = plan.started_path();
    let interrupted = install::read_json::<bool>(&started)?.is_some();
    laravel_core::tls::install_crypto_provider();
    let mut host = System {
        plan: &plan,
        http: reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(2))
            .build()?,
    };
    if !interrupted {
        let current = install::current(&plan.root)?;
        ensure!(
            current.commit == plan.previous,
            "the Gateway current link changed before the swap"
        );
        ensure!(
            service_pid()
                .await
                .is_some_and(|pid| runs_binary(pid, &install::binary(&plan.root, &plan.previous))),
            "orbit-gateway.service is not running the selected Gateway binary"
        );
        install::write_json(&started, &true)?;
    }
    let result = switch(&plan, &mut host, interrupted).await;
    install::write_json(&plan.result_path(), &result)?;
    if plan.restore_from.is_some() && result.outcome != Outcome::Failed {
        backup::forget_original(&plan.database, plan.operation)?;
    }
    Ok(())
}

pub(crate) fn main(path: &Path) -> ExitCode {
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(anyhow::Error::from)
        .and_then(|runtime| runtime.block_on(worker(path)));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("orbit-gateway release swap: {err:#}");
            ExitCode::FAILURE
        }
    }
}
