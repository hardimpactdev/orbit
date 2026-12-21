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

use super::{Outcome, ResultRecord, backup, broker_config, install};

const SERVICE: &str = "orbit-gateway.service";
pub(super) const ARG: &str = "release-swap";
const HEALTH_DEADLINE: Duration = Duration::from_secs(30);
const HEALTH_WINDOW: Duration = Duration::from_secs(3);
/// The most the Gateway's `/health` answer may hold. It is a status and a version.
const HEALTH_BODY_LIMIT: usize = 64 * 1024;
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
    #[serde(default)]
    pub rollback: bool,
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
    async fn apply_broker_config(&mut self, commit: &str) -> Result<()>;
    fn flip(&mut self, commit: &str) -> Result<()>;
    async fn stop(&mut self) -> Result<()>;
    async fn restore(&mut self, source: &Path) -> Result<()>;
    async fn undo_restore(&mut self) -> Result<()>;
    async fn restart_and_probe(&mut self, commit: &str) -> Result<()>;
}

async fn switch(plan: &Plan, host: &mut impl Host, interrupted: bool) -> ResultRecord {
    // Apply and reload the Hub host's own NATS broker config before flipping the Gateway symlink
    // or starting the new Hub. Rolling back the Hub does not revert the broker config because
    // the newer broker config is a superset that the older Hub accepts.
    if !interrupted
        && !plan.rollback
        && let Err(err) = host.apply_broker_config(&plan.target).await
    {
        return ResultRecord::error(
            Outcome::Failed,
            "gateway.release_swap_failed",
            format!("Could not apply the Hub's NATS broker config. {err:#}"),
            Some(plan.snapshot.clone()),
        );
    }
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
    // Switching back to the previous Hub intentionally keeps any applied broker config in place:
    // the newer broker config is a superset that the previous Hub accepts.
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
    gateway_pid: Option<u32>,
}

impl Host for System<'_> {
    async fn apply_broker_config(&mut self, commit: &str) -> Result<()> {
        let pid = self
            .gateway_pid
            .context("running Gateway process ID is unavailable")?;
        let new_binary = install::binary(&self.plan.root, commit);
        broker_config::apply_on_host(&new_binary, pid, &self.plan.database).await?;
        Ok(())
    }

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
                let response = self
                    .http
                    .get(&self.plan.health_url)
                    .send()
                    .await
                    .ok()?
                    .error_for_status()
                    .ok()?;
                orbit_http::read_bounded_json::<super::Health>(response, HEALTH_BODY_LIMIT)
                    .await
                    .ok()
            }
            .await;
            if !version.is_some_and(|health| health.status == "ok" && health.version == commit) {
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

#[cfg(test)]
tokio::task_local! {
    static FORBID_SYSTEMD: ();
}

async fn command_output(mut command: Command, budget: Duration) -> Result<Output> {
    // A best-effort systemctl call could discard an error, so fail before spawning.
    #[cfg(test)]
    assert!(
        FORBID_SYSTEMD.try_with(|_| ()).is_err(),
        "unexpected systemd command while rejecting a swap plan"
    );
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
    let mut host = System {
        plan: &plan,
        http: orbit_http::hardened_client(Duration::from_secs(2), Duration::from_secs(2))
            .timeout(Duration::from_secs(2))
            .build()?,
        gateway_pid: None,
    };
    if !interrupted {
        let current = install::current(&plan.root)?;
        ensure!(
            current.commit == plan.previous,
            "the Gateway current link changed before the swap"
        );
        let pid = service_pid()
            .await
            .filter(|&pid| runs_binary(pid, &install::binary(&plan.root, &plan.previous)))
            .context("orbit-gateway.service is not running the selected Gateway binary")?;
        host.gateway_pid = Some(pid);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(root: &Path) -> Plan {
        let operation = Uuid::new_v4();
        std::fs::create_dir_all(journal(root, operation)).unwrap();
        Plan {
            operation,
            root: root.into(),
            previous: "a".repeat(40),
            target: "b".repeat(40),
            snapshot: root.join("snapshot"),
            restore_from: None,
            rollback: false,
            database: root.join("gateway.db"),
            health_url: "http://127.0.0.1:8080/health".into(),
        }
    }

    #[test]
    fn pre_rollback_plan_still_launches_the_previous_gateway_for_swap_and_recovery() {
        let legacy = include_str!("fixtures/pre-rollback-plan.json");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plan.json");
        std::fs::write(&path, legacy).unwrap();
        let plan: Plan = install::read_json(&path).unwrap().unwrap();
        plan.validate().unwrap();
        assert!(!plan.rollback);
        install::write_json(&path, &plan).unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            legacy
                .trim_end()
                .replace(r#""database":"#, r#""rollback":false,"database":"#)
        );

        for (recovery, suffix) in [(false, ""), (true, "-recover")] {
            let command = plan.command(recovery);
            let command = command.as_std();
            assert_eq!(command.get_program(), "systemd-run");
            let args: Vec<_> = command
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect();
            assert_eq!(
                args,
                [
                    format!(
                        "--unit=orbit-gateway-release-83f207a4-482a-4162-b6d9-25033ba02b30{suffix}"
                    )
                    .as_str(),
                    "--quiet",
                    "--no-ask-password",
                    "--collect",
                    "--wait",
                    "--property=Type=exec",
                    "--property=RuntimeMaxSec=450",
                    "--",
                    "/opt/orbit-gateway/aaaaaaaaaaaa/bin/orbit-gateway",
                    "release-swap",
                    "/opt/orbit-gateway/.releases/83f207a4-482a-4162-b6d9-25033ba02b30/plan.json",
                ]
            );
        }
    }

    #[tokio::test]
    async fn worker_rejects_corrupt_and_invalid_plans_before_locking_or_calling_systemd() {
        let root = tempfile::tempdir().unwrap();
        let plan = plan(root.path());
        let path = plan_path(root.path(), plan.operation);
        let reject = async || {
            let before = std::fs::read(&path).unwrap();
            let error = FORBID_SYSTEMD.scope((), worker(&path)).await.unwrap_err();
            assert_eq!(std::fs::read(&path).unwrap(), before);
            // Only .releases/<operation>/plan.json may exist, even for a dangling flip.
            assert_eq!(
                std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
                1
            );
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
            error
        };

        std::fs::write(&path, b"{").unwrap();
        assert!(reject().await.is::<serde_json::Error>());
        for invalid in [
            Plan {
                previous: "bad".into(),
                ..plan.clone()
            },
            Plan {
                target: plan.previous.clone(),
                ..plan.clone()
            },
            Plan {
                database: "relative.db".into(),
                ..plan
            },
        ] {
            install::write_json(&path, &invalid).unwrap();
            assert_eq!(reject().await.to_string(), "invalid Gateway swap plan");
        }
    }

    #[derive(Default)]
    struct Fake {
        events: Vec<String>,
        unhealthy: Vec<String>,
        broker_config_error: Option<String>,
    }

    impl Host for Fake {
        async fn apply_broker_config(&mut self, commit: &str) -> Result<()> {
            self.events.push(format!("broker_config:{commit}"));
            if let Some(err) = &self.broker_config_error {
                anyhow::bail!("{err}");
            }
            self.events.push("broker_reload".into());
            Ok(())
        }

        fn flip(&mut self, commit: &str) -> Result<()> {
            self.events.push(format!("flip:{commit}"));
            Ok(())
        }

        async fn stop(&mut self) -> Result<()> {
            self.events.push("stop".into());
            Ok(())
        }

        async fn restore(&mut self, _source: &Path) -> Result<()> {
            self.events.push("restore".into());
            Ok(())
        }

        async fn undo_restore(&mut self) -> Result<()> {
            self.events.push("undo".into());
            Ok(())
        }

        async fn restart_and_probe(&mut self, commit: &str) -> Result<()> {
            self.events.push(format!("probe:{commit}"));
            ensure!(
                !self.unhealthy.iter().any(|bad| bad == commit),
                "unhealthy Gateway"
            );
            Ok(())
        }
    }

    #[tokio::test]
    async fn forward_release_applies_and_reloads_broker_config_before_starting_new_hub() {
        let root = tempfile::tempdir().unwrap();
        let plan = plan(root.path());
        let mut host = Fake::default();
        let outcome = switch(&plan, &mut host, false).await;
        assert_eq!(outcome.outcome, Outcome::Verified);
        assert_eq!(
            host.events,
            [
                format!("broker_config:{}", plan.target),
                "broker_reload".into(),
                format!("flip:{}", plan.target),
                format!("probe:{}", plan.target),
            ]
        );
    }

    #[tokio::test]
    async fn broker_config_failure_fails_before_swap_so_old_hub_keeps_running() {
        let root = tempfile::tempdir().unwrap();
        let plan = plan(root.path());
        let mut host = Fake {
            broker_config_error: Some("nats-server -t failed".into()),
            ..Fake::default()
        };
        let outcome = switch(&plan, &mut host, false).await;
        assert_eq!(outcome.outcome, Outcome::Failed);
        assert_eq!(
            outcome.error_code.as_deref(),
            Some("gateway.release_swap_failed")
        );
        assert!(
            outcome
                .message
                .as_deref()
                .unwrap()
                .contains("nats-server -t failed")
        );
        assert_eq!(host.events, [format!("broker_config:{}", plan.target)]);
    }

    #[tokio::test]
    async fn explicit_rollback_does_not_revert_broker_config() {
        let root = tempfile::tempdir().unwrap();
        let mut plan = plan(root.path());
        plan.rollback = true;
        let mut host = Fake::default();
        let outcome = switch(&plan, &mut host, false).await;
        assert_eq!(outcome.outcome, Outcome::Verified);
        assert_eq!(
            host.events,
            [
                format!("flip:{}", plan.target),
                format!("probe:{}", plan.target),
            ]
        );
    }

    #[tokio::test]
    async fn a_bad_deploy_switches_back_without_touching_the_database() {
        let root = tempfile::tempdir().unwrap();
        let plan = plan(root.path());
        let mut host = Fake {
            unhealthy: vec![plan.target.clone()],
            ..Fake::default()
        };
        let outcome = switch(&plan, &mut host, false).await;
        assert_eq!(outcome.outcome, Outcome::SwitchedBack);
        assert_eq!(
            host.events,
            [
                format!("broker_config:{}", plan.target),
                "broker_reload".into(),
                format!("flip:{}", plan.target),
                format!("probe:{}", plan.target),
                format!("flip:{}", plan.previous),
                format!("probe:{}", plan.previous),
            ]
        );
    }

    #[tokio::test]
    async fn a_failed_explicit_restore_reinstates_the_original_database_before_restarting() {
        let root = tempfile::tempdir().unwrap();
        let mut plan = plan(root.path());
        plan.rollback = true;
        plan.restore_from = Some(root.path().join("previous-backup"));
        let mut host = Fake {
            unhealthy: vec![plan.target.clone()],
            ..Fake::default()
        };
        let result = switch(&plan, &mut host, false).await;
        assert_eq!(result.outcome, Outcome::SwitchedBack);
        assert_eq!(
            host.events,
            [
                "stop".into(),
                "restore".into(),
                format!("flip:{}", plan.target),
                format!("probe:{}", plan.target),
                "stop".into(),
                "undo".into(),
                format!("flip:{}", plan.previous),
                format!("probe:{}", plan.previous),
            ]
        );

        host.events.clear();
        host.unhealthy = vec![plan.previous.clone()];
        let result = switch(&plan, &mut host, true).await;
        assert_eq!(result.outcome, Outcome::Failed);
        assert_eq!(
            host.events,
            [
                "stop".into(),
                "undo".into(),
                format!("flip:{}", plan.previous),
                format!("probe:{}", plan.previous),
            ]
        );
    }

    #[tokio::test]
    async fn interrupted_swap_replays_the_recorded_recovery_without_relaunching() {
        let root = tempfile::tempdir().unwrap();
        let plan = plan(root.path());
        let journal = root
            .path()
            .join(".releases")
            .join(plan.operation.to_string());
        install::write_json(&journal.join("started.json"), &true).unwrap();
        let mut host = Fake::default();
        let recovered = continue_swap(&plan, async |plan| {
            let interrupted = install::read_json::<bool>(&plan.started_path())?.is_some();
            let result = switch(plan, &mut host, interrupted).await;
            install::write_json(&journal.join("result.json"), &result)?;
            anyhow::bail!("unit exited after recording recovery")
        })
        .await
        .unwrap();
        assert_eq!(
            host.events,
            [
                format!("flip:{}", plan.previous),
                format!("probe:{}", plan.previous)
            ]
        );
        assert_eq!(recovered.outcome, Outcome::SwitchedBack);
        assert_eq!(
            recovered.error_code.as_deref(),
            Some("gateway.release_switched_back")
        );
        assert_eq!(recovered.snapshot.as_ref(), Some(&plan.snapshot));
        assert!(
            recovered
                .message
                .as_deref()
                .unwrap()
                .contains("the release swap was interrupted")
        );

        let replay = continue_swap(&plan, async |_| panic!("recovery already completed"))
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_vec(&replay).unwrap(),
            serde_json::to_vec(&recovered).unwrap()
        );
    }

    #[tokio::test]
    async fn a_resumed_gateway_consumes_the_result_of_the_helper_it_did_not_launch() {
        let root = tempfile::tempdir().unwrap();
        let plan = plan(root.path());
        let lock = plan.lock().unwrap();
        let wait = tokio::spawn({
            let plan = plan.clone();
            async move { continue_swap(&plan, async |_| panic!("a second unit must not start")).await }
        });
        let result = switch(&plan, &mut Fake::default(), false).await;
        install::write_json(&plan.result_path(), &result).unwrap();
        drop(lock);
        let resumed = wait.await.unwrap().unwrap();
        assert_eq!(resumed.outcome, Outcome::Verified);
        assert_eq!(resumed.snapshot, Some(plan.snapshot));
    }
}
