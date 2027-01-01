//! The old binary runs this in a transient systemd unit, outside the Hub's cgroup.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Output, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use uuid::Uuid;

use super::install::{self, LAYOUT, Layout};
use super::{Outcome, ResultRecord, backup, broker_config, records};

pub(super) const ARG: &str = "release-swap";
const HEALTH_DEADLINE: Duration = Duration::from_secs(30);
const HEALTH_WINDOW: Duration = Duration::from_secs(3);
/// The most the Hub's `/health` answer may hold. It is a status and a version.
const HEALTH_BODY_LIMIT: usize = 64 * 1024;
const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(90);
const SWAP_TIMEOUT: Duration = Duration::from_secs(480);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Plan {
    pub operation: Uuid,
    /// The folder that holds the journal and both releases.
    pub root: PathBuf,
    /// Both are this Hub's own layout. A retained release reads them under these names, and refuses a plan without them.
    pub previous_layout: Layout,
    pub target_layout: Layout,
    pub previous: String,
    pub target: String,
    pub snapshot: PathBuf,
    pub restore_from: Option<PathBuf>,
    pub rollback: bool,
    pub database: PathBuf,
    pub health_url: String,
}

/// Why a verified result was withdrawn, beside the result in the journal: `boot.json` with `refused`, as the helper of a
/// retained release reads it too.
#[derive(Debug, Serialize, Deserialize)]
struct Withdrawn {
    refused: String,
}

/// How far a target came that renamed what the previous Hub reads, beside the result in the journal. The previous Hub
/// cannot read that database, so the target owns the way back until it has started ([`super::candidate`]).
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Upgrade {
    Started,
    Confirmed,
}

impl Plan {
    fn layout(&self) -> &Layout {
        &self.target_layout
    }

    pub(super) fn validate(&self) -> Result<()> {
        self.validate_in(&LAYOUT)
    }

    fn validate_in(&self, layout: &Layout) -> Result<()> {
        ensure!(
            install::is_hex(&self.previous, 40)
                && install::is_hex(&self.target, 40)
                && self.previous != self.target
                && self.database.is_absolute()
                && self.snapshot.is_absolute()
                && self
                    .restore_from
                    .as_ref()
                    .is_none_or(|path| path.is_absolute())
                && (self.restore_from.is_none() || self.rollback)
                && self.root == layout.root
                && self.previous_layout == *layout
                && self.target_layout == *layout,
            "invalid Hub swap plan"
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

    fn withdrawn_path(&self) -> PathBuf {
        journal(&self.root, self.operation).join("boot.json")
    }

    // An earlier Hub waits on a journal's `upgrade.json` whoever serves, so this has another name.
    fn upgrade_path(&self) -> PathBuf {
        journal(&self.root, self.operation).join("target-upgrade.json")
    }

    fn previous_batch_path(&self) -> PathBuf {
        journal(&self.root, self.operation).join("previous-batch.json")
    }

    /// The last batch of migrations that the previous Hub ran itself, which a target records before it upgrades.
    pub(super) fn previous_batch(&self) -> Result<i64> {
        install::read_json(&self.previous_batch_path())?
            .context("the release does not say what it upgraded from")
    }

    pub(super) fn record_previous_batch(&self, batch: i64) -> Result<()> {
        install::write_json(&self.previous_batch_path(), &batch)
    }

    pub(super) fn upgrade(&self) -> Result<Option<Upgrade>> {
        install::read_json(&self.upgrade_path())
    }

    pub(super) fn record_upgrade(&self, upgrade: &Upgrade) -> Result<()> {
        install::write_json(&self.upgrade_path(), upgrade)?;
        File::open(journal(&self.root, self.operation))?.sync_all()?;
        Ok(())
    }

    /// Whether `exe` is the installed binary this release switches to.
    pub(super) fn is_target(&self, exe: &Path) -> bool {
        install::binary(self.layout(), &self.target)
            .canonicalize()
            .is_ok_and(|binary| exe.canonicalize().is_ok_and(|exe| exe == binary))
    }

    /// Whether the Hub `version` is a target that has not confirmed its upgrade. The previous Hub waits for nothing: it
    /// serves only after such a target gave way.
    fn awaits_start(&self, version: &str) -> Result<bool> {
        Ok(version == self.target && self.upgrade()? == Some(Upgrade::Started))
    }

    /// Withdraws a verified result: whichever Hub resumes the Operation now finds an interrupted swap to recover.
    pub(super) fn withdraw(&self, reason: String) -> Result<()> {
        if self.restore_from.is_some() {
            backup::recover_original(&self.database, self.operation)?;
        }
        install::write_json(&self.withdrawn_path(), &Withdrawn { refused: reason })?;
        match std::fs::remove_file(self.result_path()) {
            // A Hub that was stopped here withdraws again.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            result => result?,
        }
        File::open(journal(&self.root, self.operation))?.sync_all()?;
        Ok(())
    }

    /// The launching release's binary runs the helper, also for the recovery.
    fn command(&self, recovery: bool) -> Command {
        let mut command = Command::new("systemd-run");
        let suffix = if recovery { "-recover" } else { "" };
        let layout = self.layout();
        command
            .arg(format!(
                "--unit={}-release-{}{suffix}",
                layout.unit(),
                self.operation
            ))
            .args([
                "--quiet",
                "--no-ask-password",
                "--collect",
                "--wait",
                "--property=Type=exec",
                "--property=RuntimeMaxSec=450",
            ]);
        // A transient unit starts without the Hub's environment, and the helper validates the plan
        // against its own layout.
        if layout.prefix() != orbit_proto::DEFAULT_NAME_PREFIX {
            command.arg(format!(
                "--setenv={}={}",
                install::PREFIX_ENV,
                layout.prefix()
            ));
        }
        command
            .arg("--")
            .arg(install::binary(layout, &self.previous))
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

/// Either Hub can resume the same Operation. Never prepare a second plan
/// when the launching Hub has already created a journal.
pub(super) fn find_plan(layout: &Layout, operation: Uuid) -> Result<Option<Plan>> {
    if !journal(&layout.root, operation).try_exists()? {
        return Ok(None);
    }
    read_plan(&plan_path(&layout.root, operation), layout).map(Some)
}

pub(super) fn resume(rec: &records::Record) -> Result<Option<Plan>> {
    let plan = find_plan(&LAYOUT, rec.operation_id)?;
    if let Some(plan) = &plan {
        ensure!(
            plan.previous == rec.previous
                && plan.target == rec.sha
                && plan.restore_from == rec.restore_from
                && plan.rollback == (rec.trigger == records::Trigger::Rollback),
            "Hub swap plan conflicts with the admitted release"
        );
    }
    Ok(plan)
}

async fn after_helper(plan: Plan) -> Result<Option<ResultRecord>> {
    // The restarted Hub waits for the helper's lock. The helper can probe /health while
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
    plan.validate()?;
    let result = run_swap(plan).await?;
    settle(plan, &result);
    // The Operation settles only once an upgraded target has started, or the previous Hub settles it instead.
    while plan.awaits_start(super::VERSION)? {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(result)
}

/// Puts the previous Hub back after the result was withdrawn. This stops the target, which is this process. The previous
/// Hub then settles the new result.
pub(super) async fn recover(plan: &Plan) -> Result<ResultRecord> {
    continue_swap(plan, async |plan| launch(plan, true).await).await
}

/// Waits until the target serves `/health` as the helper requires it.
pub(super) async fn serves(plan: &Plan) -> Result<()> {
    timeout(HEALTH_DEADLINE, System::new(plan)?.probe(&plan.target))
        .await
        .context("the upgraded Hub did not serve /health")
}

/// Drops the database a restore replaced: with this result nothing can switch back any more.
fn settle(plan: &Plan, result: &ResultRecord) {
    if plan.restore_from.is_some()
        && result.outcome != Outcome::Failed
        && let Err(err) = backup::forget_original(&plan.database, plan.operation)
    {
        tracing::warn!(operation = %plan.operation, %err, "could not drop the replaced Hub database");
    }
}

async fn run_swap(plan: &Plan) -> Result<ResultRecord> {
    let recovery = plan.started_path().try_exists()?;
    let result = continue_swap(plan, async |plan| launch(plan, recovery).await).await;
    if !recovery && result.is_err() && plan.started_path().try_exists()? {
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
        "transient Hub swap unit failed ({})",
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
    // started by the old Hub just before it went down.
    if let Some(result) = after_helper(plan.clone()).await? {
        return Ok(result);
    }
    started?;
    anyhow::bail!("the transient Hub swap unit left no result")
}

/// Whether `systemctl show` says that no process of the unit runs.
fn is_stopped(success: bool, properties: &str) -> Result<bool> {
    let value = |key| properties.lines().find_map(|line| line.strip_prefix(key));
    // A missing unit can report not-found with a nonzero exit status.
    let missing = value("LoadState=") == Some("not-found");
    ensure!(success || missing, "could not query the Hub unit");
    let no_process = match value("MainPID=") {
        Some(pid) => pid == "0",
        None => missing,
    };
    Ok(no_process && matches!(value("ActiveState="), Some("inactive" | "failed")))
}

/// The Hub's unit and files. The unit runs whatever release `current` selects, also when the host boots.
trait Host {
    async fn is_stopped(&mut self) -> Result<bool>;
    async fn check_running(&mut self, commit: &str) -> Result<()>;
    async fn apply_broker_config(&mut self, commit: &str) -> Result<()>;
    fn flip(&mut self, commit: &str) -> Result<()>;
    async fn stop(&mut self) -> Result<()>;
    async fn restore(&mut self, source: &Path) -> Result<()>;
    async fn undo_restore(&mut self) -> Result<()>;
    async fn restart_and_probe(&mut self, commit: &str) -> Result<()>;
}

/// `interrupted` says why an already started swap only recovers the previous Hub.
async fn switch(plan: &Plan, host: &mut impl Host, interrupted: Option<&str>) -> ResultRecord {
    // Apply and reload the Hub host's own NATS broker config before flipping the Hub symlink
    // or starting the new Hub. Rolling back the Hub does not revert the broker config because
    // the newer broker config is a superset that the older Hub accepts.
    if interrupted.is_none()
        && !plan.rollback
        && let Err(err) = host.apply_broker_config(&plan.target).await
    {
        return ResultRecord::error(
            Outcome::Failed,
            "hub.release_swap_failed",
            format!("Could not apply the Hub's NATS broker config. {err:#}"),
            Some(plan.snapshot.clone()),
        );
    }
    let candidate = async {
        if let Some(reason) = interrupted {
            anyhow::bail!("{reason}");
        }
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
            // If stop fails, confirm the target is down before replacing SQLite.
            if let Err(stop) = host.stop().await
                && !host.is_stopped().await?
            {
                return Err(stop.context("could not confirm the target Hub stopped"));
            }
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
            "hub.release_switched_back",
            format!("The previous Hub is serving again. {err:#}"),
            snapshot,
        ),
        Err(recovery) => ResultRecord::error(
            Outcome::Failed,
            "hub.release_rollback_failed",
            format!("The release failed ({err:#}). Recovery failed ({recovery:#})."),
            snapshot,
        ),
    }
}

struct System<'a> {
    plan: &'a Plan,
    http: reqwest::Client,
    hub_pid: Option<u32>,
}

impl Host for System<'_> {
    async fn is_stopped(&mut self) -> Result<bool> {
        let output = systemctl_output(&[
            "show",
            "--property=LoadState,ActiveState,MainPID",
            &self.plan.layout().service,
        ])
        .await?;
        is_stopped(
            output.status.success(),
            std::str::from_utf8(&output.stdout)?,
        )
    }

    async fn check_running(&mut self, commit: &str) -> Result<()> {
        let layout = self.plan.layout();
        self.hub_pid = Some(
            service_pid(layout)
                .await
                .filter(|&pid| runs_binary(pid, &install::binary(layout, commit)))
                .context("the Hub's unit is not running the selected Hub binary")?,
        );
        Ok(())
    }

    async fn apply_broker_config(&mut self, commit: &str) -> Result<()> {
        let pid = self
            .hub_pid
            .context("running Hub process ID is unavailable")?;
        let new_binary = install::binary(self.plan.layout(), commit);
        broker_config::apply_on_host(&new_binary, pid, &self.plan.database, false).await?;
        Ok(())
    }

    fn flip(&mut self, commit: &str) -> Result<()> {
        install::flip(&self.plan.layout().root, commit)
    }

    async fn stop(&mut self) -> Result<()> {
        systemctl(&["stop", &self.plan.layout().service]).await?;
        Ok(())
    }

    async fn restore(&mut self, source: &Path) -> Result<()> {
        backup::restore(&self.plan.database, source, self.plan.operation).await
    }

    async fn undo_restore(&mut self) -> Result<()> {
        backup::undo_restore(&self.plan.database, self.plan.operation).await
    }

    async fn restart_and_probe(&mut self, commit: &str) -> Result<()> {
        let service = &self.plan.layout().service;
        let _ = systemctl(&["reset-failed", service]).await;
        systemctl(&["restart", service]).await?;
        timeout(HEALTH_DEADLINE, self.probe(commit))
            .await
            .with_context(|| format!("Hub did not serve /health at commit {commit}"))?;
        Ok(())
    }
}

impl<'a> System<'a> {
    fn new(plan: &'a Plan) -> Result<Self> {
        Ok(Self {
            plan,
            http: orbit_http::hardened_client(Duration::from_secs(2), Duration::from_secs(2))
                .timeout(Duration::from_secs(2))
                .build()?,
            hub_pid: None,
        })
    }

    async fn probe(&self, commit: &str) {
        let layout = self.plan.layout();
        let mut ticks = interval(Duration::from_secs(1));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut healthy = None;
        loop {
            ticks.tick().await;
            let Some(pid) = service_pid(layout).await else {
                healthy = None;
                continue;
            };
            if !runs_binary(pid, &install::binary(layout, commit)) {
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

async fn service_pid(layout: &Layout) -> Option<u32> {
    let output = systemctl(&["show", "--property=MainPID", "--value", &layout.service])
        .await
        .ok()?;
    std::str::from_utf8(&output)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|&pid| pid != 0)
}

/// The Hub's unit, `<prefix>-hub.service`, when its main process is this Hub.
pub(crate) async fn serving_unit() -> Result<&'static str> {
    unit_of(&LAYOUT, service_pid(&LAYOUT).await, std::process::id())
}

/// The Hub's unit and its main process, for a command that is not the Hub itself.
pub(crate) async fn running_unit() -> Result<(&'static str, u32)> {
    let service = LAYOUT.service.as_str();
    let pid = service_pid(&LAYOUT)
        .await
        .with_context(|| format!("{service} does not run on this host"))?;
    Ok((service, pid))
}

fn unit_of(layout: &Layout, main_pid: Option<u32>, pid: u32) -> Result<&str> {
    ensure!(
        main_pid == Some(pid),
        "{} does not run this Hub",
        layout.service
    );
    Ok(&layout.service)
}

fn runs_binary(pid: u32, binary: &Path) -> bool {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"));
    exe.is_ok_and(|exe| binary.canonicalize().is_ok_and(|path| path == exe))
}

async fn systemctl_output(args: &[&str]) -> Result<Output> {
    let mut command = Command::new("systemctl");
    command.arg("--no-ask-password").args(args);
    command_output(command, SYSTEMCTL_TIMEOUT).await
}

pub(crate) async fn systemctl(args: &[&str]) -> Result<Vec<u8>> {
    let output = systemctl_output(args).await?;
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

fn read_plan(path: &Path, layout: &Layout) -> Result<Plan> {
    let plan: Plan = install::read_json(path)?.context("missing Hub swap plan")?;
    plan.validate_in(layout)?;
    ensure!(
        path == plan_path(&plan.root, plan.operation),
        "misplaced Hub swap plan"
    );
    Ok(plan)
}

async fn worker(path: &Path, layout: &Layout) -> Result<()> {
    let plan = read_plan(path, layout)?;
    run_worker(&plan, &mut System::new(&plan)?).await
}

async fn run_worker(plan: &Plan, host: &mut impl Host) -> Result<()> {
    let _lock = plan.lock()?;
    if plan.result_path().is_file() {
        return Ok(());
    }
    let started = plan.started_path();
    let interrupted = match install::read_json::<bool>(&started)? {
        None => false,
        Some(true) => true,
        Some(false) => anyhow::bail!("invalid Hub swap marker"),
    };
    if !interrupted {
        let layout = plan.layout();
        let current = install::current(layout)?;
        ensure!(
            current.commit == plan.previous,
            "the Hub current link changed before the swap"
        );
        let target = install::read_version(layout, install::release_id(&plan.target))?;
        ensure!(
            target.commit == plan.target,
            "the target Hub release changed before the swap"
        );
        host.check_running(&plan.previous).await?;
        install::write_json(&started, &true)?;
    }
    let reason = match install::read_json::<Withdrawn>(&plan.withdrawn_path())? {
        Some(withdrawn) => withdrawn.refused,
        None => "the release swap was interrupted".into(),
    };
    let result = switch(plan, host, interrupted.then_some(reason.as_str())).await;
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
        .and_then(|runtime| runtime.block_on(worker(path, &LAYOUT)));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!(
                "orbit-hub release swap: {}",
                orbit_redact::redact_credentials(&format!("{err:#}"))
            );
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(layout: &Layout) -> Plan {
        let operation = Uuid::new_v4();
        let root = &layout.root;
        std::fs::create_dir_all(journal(root, operation)).unwrap();
        Plan {
            operation,
            root: root.clone(),
            previous_layout: layout.clone(),
            target_layout: layout.clone(),
            previous: "a".repeat(40),
            target: "b".repeat(40),
            snapshot: root.join("snapshot"),
            restore_from: None,
            rollback: false,
            database: root.join("hub.db"),
            health_url: "http://127.0.0.1:8080/health".into(),
        }
    }

    /// [`plan`] with both releases retained, the previous one selected and the plan in its journal.
    fn installed(layout: &Layout, rollback: bool) -> Plan {
        let mut plan = plan(layout);
        plan.rollback = rollback;
        for commit in [&plan.previous, &plan.target] {
            let source = layout.root.join("artifacts").join(commit);
            std::fs::create_dir_all(&source).unwrap();
            std::fs::write(source.join("orbit-hub"), b"abc").unwrap();
            std::fs::write(
                source.join("sha256"),
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            )
            .unwrap();
            assert!(install::stage_local(layout, commit).unwrap());
        }
        install::flip(&layout.root, &plan.previous).unwrap();
        install::write_json(&plan_path(&plan.root, plan.operation), &plan).unwrap();
        find_plan(layout, plan.operation).unwrap().unwrap()
    }

    /// The plan as the retained releases in `<prefix>-hub` write and read it: both sides of a rollback have to agree.
    #[test]
    fn a_plan_keeps_the_form_retained_releases_read_and_launches_the_previous_hub() {
        let written = include_str!("fixtures/swap-plan.json");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plan.json");
        std::fs::write(&path, written).unwrap();
        let plan: Plan = install::read_json(&path).unwrap().unwrap();
        plan.validate_in(&install::layout(Path::new("/opt"), "orbit"))
            .unwrap();
        install::write_json(&path, &plan).unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), written.trim_end());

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
                        "--unit=orbit-hub-release-83f207a4-482a-4162-b6d9-25033ba02b30{suffix}"
                    )
                    .as_str(),
                    "--quiet",
                    "--no-ask-password",
                    "--collect",
                    "--wait",
                    "--property=Type=exec",
                    "--property=RuntimeMaxSec=450",
                    "--",
                    "/opt/orbit-hub/aaaaaaaaaaaa/bin/orbit-hub",
                    "release-swap",
                    "/opt/orbit-hub/.releases/83f207a4-482a-4162-b6d9-25033ba02b30/plan.json",
                ]
            );
        }
    }

    #[test]
    fn a_hub_restarts_only_the_prefixed_unit_that_runs_it() {
        let layout = install::layout(Path::new("/opt"), "orbit-alt");
        let unit = |main_pid| unit_of(&layout, main_pid, 42);
        assert_eq!(unit(Some(42)).unwrap(), "orbit-alt-hub.service");
        assert!(unit(Some(7)).is_err());
        assert!(unit(None).is_err());
    }

    #[test]
    fn only_a_unit_without_a_process_is_stopped() {
        for (success, properties, stopped) in [
            (
                true,
                "LoadState=loaded\nActiveState=inactive\nMainPID=0\n",
                true,
            ),
            (
                true,
                "LoadState=loaded\nActiveState=failed\nMainPID=0\n",
                true,
            ),
            (false, "LoadState=not-found\nActiveState=inactive\n", true),
            (
                true,
                "LoadState=loaded\nActiveState=active\nMainPID=42\n",
                false,
            ),
            (
                true,
                "LoadState=loaded\nActiveState=deactivating\nMainPID=0\n",
                false,
            ),
            (true, "LoadState=loaded\nActiveState=inactive\n", false),
        ] {
            assert_eq!(
                is_stopped(success, properties).unwrap(),
                stopped,
                "{properties}"
            );
        }
        assert!(is_stopped(false, "").is_err());
    }

    /// The helper's unit has no Hub environment, so a coexisting Hub hands it the prefix.
    #[test]
    fn a_prefixed_hub_launches_a_helper_that_accepts_its_plan() {
        let dir = tempfile::tempdir().unwrap();
        let layout = install::layout(dir.path(), "orbit-alt");
        let other = install::layout(dir.path(), "orbit");
        for rollback in [false, true] {
            let plan = installed(&layout, rollback);
            let command = plan.command(true);
            let args: Vec<_> = command
                .as_std()
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect();
            assert_eq!(
                args[0],
                format!("--unit=orbit-alt-hub-release-{}-recover", plan.operation)
            );
            let setenv = args
                .iter()
                .position(|arg| *arg == "--setenv=ORBIT_NAME_PREFIX=orbit-alt")
                .unwrap();
            assert_eq!(args[setenv + 1], "--");
            // The Hub without a prefix neither takes this plan nor finds its journal.
            plan.validate_in(&other).unwrap_err();
            assert!(find_plan(&other, plan.operation).unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn worker_rejects_corrupt_and_invalid_plans_before_locking_or_calling_systemd() {
        let dir = tempfile::tempdir().unwrap();
        let layout = install::layout(dir.path(), "orbit");
        let root = &layout.root;
        let plan = plan(&layout);
        let path = plan_path(root, plan.operation);
        let reject = async || {
            let before = std::fs::read(&path).unwrap();
            let error = FORBID_SYSTEMD
                .scope((), worker(&path, &layout))
                .await
                .unwrap_err();
            assert_eq!(std::fs::read(&path).unwrap(), before);
            // Only .releases/<operation>/plan.json may exist, even for a dangling flip.
            assert_eq!(
                std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
                1
            );
            assert_eq!(std::fs::read_dir(root).unwrap().count(), 1);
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
                ..plan.clone()
            },
            Plan {
                restore_from: Some("/backup".into()),
                ..plan.clone()
            },
        ] {
            install::write_json(&path, &plan).unwrap();
            read_plan(&path, &layout).expect("the plan in its journal is valid");
            install::write_json(&path, &invalid).unwrap();
            assert_eq!(reject().await.to_string(), "invalid Hub swap plan");
        }
    }

    /// A plan without a layout, or for one this Hub does not have, changes nothing: not the journal, the selected
    /// release or a unit. Whoever finds it refuses it: the helper, the Hub that resumes the release and the one that
    /// would launch the helper.
    #[tokio::test]
    async fn absent_and_unsupported_layouts_are_refused_before_anything_changes() {
        let dir = tempfile::tempdir().unwrap();
        let layout = install::layout(dir.path(), "orbit");
        let plan = installed(&layout, false);
        let path = plan_path(&layout.root, plan.operation);
        let valid = serde_json::to_value(&plan).unwrap();
        let unsupported = serde_json::json!({
            "root": dir.path().join("orbit-other"),
            "binary": "bin/orbit-other",
            "service": "orbit-other.service",
        });
        let mut plans = Vec::new();
        for side in ["previous_layout", "target_layout"] {
            let mut absent = valid.clone();
            absent.as_object_mut().unwrap().remove(side).unwrap();
            plans.push(absent);
            for value in [
                serde_json::Value::Null,
                serde_json::json!({"service": "orbit-hub.service"}),
                unsupported.clone(),
            ] {
                let mut json = valid.clone();
                json[side] = value;
                plans.push(json);
            }
            for (field, value) in unsupported.as_object().unwrap() {
                let mut json = valid.clone();
                json[side][field] = value.clone();
                plans.push(json);
            }
        }
        let mut neither = valid.clone();
        for side in ["previous_layout", "target_layout"] {
            neither.as_object_mut().unwrap().remove(side).unwrap();
        }
        plans.push(neither);
        let mut both = valid.clone();
        both["previous_layout"] = unsupported.clone();
        both["target_layout"] = unsupported.clone();
        plans.push(both.clone());
        both["root"] = unsupported["root"].clone();
        plans.push(both);

        for json in plans {
            install::write_json(&path, &json).unwrap();
            let before = std::fs::read(&path).unwrap();
            FORBID_SYSTEMD
                .scope((), worker(&path, &layout))
                .await
                .expect_err(&json.to_string());
            assert!(find_plan(&layout, plan.operation).is_err(), "{json}");
            if let Ok(invalid) = serde_json::from_value::<Plan>(json) {
                invalid.validate_in(&layout).unwrap_err();
                FORBID_SYSTEMD
                    .scope((), dispatch(&invalid))
                    .await
                    .unwrap_err();
            }
            assert_eq!(std::fs::read(&path).unwrap(), before);
            let left = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
            assert_eq!(left, 1, "only the plan is in its journal");
            assert_eq!(install::current(&layout).unwrap().commit, plan.previous);
        }

        // Even a valid plan at the wrong journal path must be refused.
        let misplaced = path.with_file_name("other.json");
        install::write_json(&misplaced, &valid).unwrap();
        let error = FORBID_SYSTEMD
            .scope((), worker(&misplaced, &layout))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "misplaced Hub swap plan");
        assert!(!path.with_file_name("swap.lock").exists());
    }

    /// A finished release from a layout this Hub does not have: its files are not here and its plan is refused, and it
    /// is still in the history with everything it recorded.
    #[laravel::test(app = crate::app::testing)]
    async fn a_finished_release_of_an_unsupported_layout_stays_in_the_history(
        app: laravel::Application,
    ) {
        use crate::api::tests::{HubRequests as _, SERVING_NODE, record_serving};

        record_serving().await;
        let dir = tempfile::tempdir().unwrap();
        let layout = install::layout(dir.path(), "orbit");
        let mut plan = installed(&layout, false);
        plan.snapshot = dir.path().join("orbit-other/aaaaaaaaaaaa/backups/1");
        let (mut op, record) = records::admit(
            SERVING_NODE,
            records::Admission {
                commit: &plan.target,
                trigger: records::Trigger::Deploy,
                previous: &plan.previous,
                restore_from: None,
            },
        )
        .await
        .unwrap();
        let result = ResultRecord::verified(plan.snapshot.clone());
        crate::hub_release::finish_hub_release(&mut op, Ok(serde_json::json!(result)))
            .await
            .unwrap();
        let mut json = serde_json::to_value(&plan).unwrap();
        for side in ["previous_layout", "target_layout"] {
            json.as_object_mut().unwrap().remove(side).unwrap();
        }
        std::fs::create_dir_all(journal(&layout.root, op.id)).unwrap();
        install::write_json(&plan_path(&layout.root, op.id), &json).unwrap();
        assert!(find_plan(&layout, op.id).is_err());

        app.get("/api/v1/hub/releases")
            .await
            .assert_ok()
            .assert_json_path("data.0.id", record.id)
            .assert_json_path("data.0.outcome", "verified")
            .assert_json_path("data.0.snapshot", plan.snapshot.to_str().unwrap());
        app.get(format!("/api/v1/hub/releases/{}", record.id))
            .await
            .assert_ok()
            .assert_json_path("data.sha", plan.target.as_str())
            .assert_json_path("data.previous", install::release_id(&plan.previous));
    }

    #[derive(Default)]
    struct Fake {
        events: Vec<String>,
        /// Flips `current` in this layout, too.
        links: Option<Layout>,
        /// `systemctl stop` fails, and whether the Hub still runs then.
        stop_failure: Option<bool>,
        database: Option<(PathBuf, Uuid)>,
        unhealthy: Vec<String>,
        broker_config_error: Option<String>,
    }

    impl Host for Fake {
        async fn is_stopped(&mut self) -> Result<bool> {
            Ok(self.stop_failure != Some(true))
        }

        async fn check_running(&mut self, _: &str) -> Result<()> {
            Ok(())
        }

        async fn apply_broker_config(&mut self, commit: &str) -> Result<()> {
            self.events.push(format!("broker_config:{commit}"));
            if let Some(err) = &self.broker_config_error {
                anyhow::bail!("{err}");
            }
            self.events.push("broker_reload".into());
            Ok(())
        }

        fn flip(&mut self, commit: &str) -> Result<()> {
            if let Some(layout) = &self.links {
                install::flip(&layout.root, commit)?;
            }
            self.events.push(format!("flip:{commit}"));
            Ok(())
        }

        async fn stop(&mut self) -> Result<()> {
            self.events.push("stop".into());
            ensure!(self.stop_failure.is_none(), "unit stop failed");
            Ok(())
        }

        async fn restore(&mut self, source: &Path) -> Result<()> {
            if let Some((db, operation)) = &self.database {
                backup::restore(db, source, *operation).await?;
            }
            self.events.push("restore".into());
            Ok(())
        }

        async fn undo_restore(&mut self) -> Result<()> {
            if let Some((db, operation)) = &self.database {
                backup::undo_restore(db, *operation).await?;
            }
            self.events.push("undo".into());
            Ok(())
        }

        async fn restart_and_probe(&mut self, commit: &str) -> Result<()> {
            self.events.push(format!("probe:{commit}"));
            ensure!(
                !self.unhealthy.iter().any(|bad| bad == commit),
                "unhealthy Hub"
            );
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_missing_target_release_is_refused_before_the_swap_intent() {
        let dir = tempfile::tempdir().unwrap();
        let layout = install::layout(dir.path(), "orbit");
        let plan = installed(&layout, false);
        std::fs::remove_dir_all(layout.root.join(install::release_id(&plan.target))).unwrap();
        let mut host = Fake::default();
        run_worker(&plan, &mut host).await.unwrap_err();
        assert!(!plan.started_path().exists());
        assert!(host.events.is_empty());
        assert_eq!(install::current(&layout).unwrap().commit, plan.previous);
    }

    /// `systemctl stop` can fail for a unit that is down all the same. Then the previous Hub still gets its database
    /// and its place back.
    #[tokio::test]
    async fn a_failed_stop_of_a_hub_that_is_down_still_recovers_the_previous_one() {
        for interrupted in [None, Some("interrupted")] {
            let dir = tempfile::tempdir().unwrap();
            let layout = install::layout(dir.path(), "orbit");
            let mut plan = installed(&layout, true);
            plan.restore_from = Some(dir.path().join("backup"));
            let mut host = Fake {
                stop_failure: Some(false),
                ..Fake::default()
            };
            let result = switch(&plan, &mut host, interrupted).await;
            assert_eq!(result.outcome, Outcome::SwitchedBack);
            assert_eq!(
                result.error_code.as_deref(),
                Some("hub.release_switched_back")
            );
            assert!(host.events.ends_with(&[
                "stop".into(),
                "undo".into(),
                format!("flip:{}", plan.previous),
                format!("probe:{}", plan.previous),
            ]));
        }
    }

    #[tokio::test]
    async fn recovery_never_replaces_sqlite_while_the_target_is_running() {
        let dir = tempfile::tempdir().unwrap();
        let mut plan = installed(&install::layout(dir.path(), "orbit"), true);
        plan.restore_from = Some(dir.path().join("backup"));
        let mut host = Fake {
            stop_failure: Some(true),
            ..Fake::default()
        };
        let result = switch(&plan, &mut host, Some("interrupted")).await;
        assert_eq!(result.outcome, Outcome::Failed);
        assert_eq!(host.events, ["stop"]);
    }

    /// The unit runs what `current` selects, also when the host boots. So after a deploy, a rollback and every way back
    /// from one, a reboot starts the release that serves.
    #[tokio::test]
    async fn a_reboot_starts_the_release_that_a_switch_left_serving() {
        for prefix in ["orbit", "orbit-alt"] {
            for rollback in [false, true] {
                let run = async |change: fn(&Plan, &mut Fake)| {
                    let dir = tempfile::tempdir().unwrap();
                    let layout = install::layout(dir.path(), prefix);
                    let plan = installed(&layout, rollback);
                    let mut host = Fake {
                        links: Some(layout.clone()),
                        ..Fake::default()
                    };
                    change(&plan, &mut host);
                    run_worker(&plan, &mut host).await.unwrap();
                    assert!(plan.result_path().with_file_name("swap.lock").is_file());
                    // Whichever Hub starts finds the journal and settles that result, without a second swap.
                    let resumed = find_plan(&layout, plan.operation).unwrap().unwrap();
                    let result = continue_swap(&resumed, async |_| panic!("already settled"))
                        .await
                        .unwrap();
                    let served = format!("probe:{}", install::current(&layout).unwrap().commit);
                    assert_eq!(host.events.last(), Some(&served));
                    (result.outcome, served, plan)
                };

                let (outcome, served, plan) = run(|_, _| {}).await;
                assert_eq!(outcome, Outcome::Verified);
                assert_eq!(served, format!("probe:{}", plan.target));

                for change in [
                    (|plan, host| host.unhealthy.push(plan.target.clone())) as fn(&Plan, &mut Fake),
                    // The host lost power before the target was selected.
                    |plan, _| install::write_json(&plan.started_path(), &true).unwrap(),
                    // The same, after that and before the result.
                    |plan, _| {
                        install::write_json(&plan.started_path(), &true).unwrap();
                        install::flip(&plan.root, &plan.target).unwrap();
                    },
                ] {
                    let (outcome, served, plan) = run(change).await;
                    assert_eq!(outcome, Outcome::SwitchedBack);
                    assert_eq!(served, format!("probe:{}", plan.previous));
                }
            }
        }
    }

    fn numbers(database: &Path) -> Vec<i64> {
        let db = rusqlite::Connection::open(database).unwrap();
        let mut query = db.prepare("SELECT n FROM sample").unwrap();
        let rows = query.query_map([], |row| row.get(0)).unwrap();
        rows.collect::<rusqlite::Result<_>>().unwrap()
    }

    /// A target that a helper verified, and that holds the original of a restore as it does before it answers healthy.
    async fn verified(layout: &Layout, restore: bool) -> (Plan, Fake) {
        let mut plan = installed(layout, restore);
        let source = plan.root.join("restored");
        for folder in [&source, &plan.snapshot] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let app = crate::app::tool(
            plan.database.to_str().unwrap(),
            orbit_hub_core::access::WireGuardNetwork::testing(),
        );
        app.scope(async || {
            let write = async |sql: &'static str| {
                crate::db::sql(sql).unwrap().statement().await.unwrap();
            };
            crate::app::migrate().await.unwrap();
            orbit_hub_core::testing::ensure_node("hub").await;
            write("CREATE TABLE sample (n INTEGER)").await;
            backup::vacuum(&source.join(backup::DATABASE))
                .await
                .unwrap();
            write("INSERT INTO sample VALUES (1)").await;
            if restore {
                let admission = records::Admission {
                    commit: &plan.target,
                    trigger: records::Trigger::Rollback,
                    previous: &plan.previous,
                    restore_from: Some(source.clone()),
                };
                let (op, _) = records::admit("hub", admission).await.unwrap();
                let prepared = journal(&plan.root, plan.operation);
                std::fs::rename(prepared, journal(&plan.root, op.id)).unwrap();
                plan.operation = op.id;
                plan.restore_from = Some(source.clone());
                install::write_json(&plan_path(&plan.root, plan.operation), &plan).unwrap();
            }
            backup::vacuum(&plan.snapshot.join(backup::DATABASE))
                .await
                .unwrap();
            // The Hub serves until the helper stops it, so its backup lacks this write.
            write("INSERT INTO sample VALUES (2)").await;
            laravel::db::default_connection().unwrap().close().await;
        })
        .await;
        drop(app);
        install::write_json(&plan.started_path(), &true).unwrap();
        if restore {
            backup::restore(&plan.database, &source, plan.operation)
                .await
                .unwrap();
        }
        install::flip(&plan.root, &plan.target).unwrap();
        // The target starts, and only then answers healthy.
        let app = crate::app::tool(
            plan.database.to_str().unwrap(),
            orbit_hub_core::access::WireGuardNetwork::testing(),
        );
        app.scope(async || {
            backup::hold_original(&plan.database).await.unwrap();
            laravel::db::default_connection().unwrap().close().await;
        })
        .await;
        drop(app);
        let result = ResultRecord::verified(plan.snapshot.clone());
        install::write_json(&plan.result_path(), &result).unwrap();
        if restore {
            std::fs::remove_file(backup::original_path(&plan.database, plan.operation)).unwrap();
        }
        let host = Fake {
            links: Some(layout.clone()),
            database: Some((plan.database.clone(), plan.operation)),
            ..Fake::default()
        };
        (plan, host)
    }

    /// The databases of a release that are still beside the live one.
    fn leftovers(plan: &Plan) -> Vec<String> {
        std::fs::read_dir(plan.database.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with(".orbit-release-"))
            .collect()
    }

    #[tokio::test]
    async fn a_verified_result_is_final_until_the_target_withdraws_it() {
        for prefix in ["orbit", "orbit-alt"] {
            for restore in [false, true] {
                for withdrawn in [false, true] {
                    let dir = tempfile::tempdir().unwrap();
                    let layout = install::layout(dir.path(), prefix);
                    let (plan, mut host) = verified(&layout, restore).await;
                    let read = async || after_helper(plan.clone()).await.unwrap();

                    if !withdrawn {
                        settle(&plan, &read().await.unwrap());
                        assert_eq!(read().await.unwrap().outcome, Outcome::Verified);
                        assert_eq!(install::current(&layout).unwrap().commit, plan.target);
                        assert_eq!(numbers(&plan.database).is_empty(), restore);
                        assert!(leftovers(&plan).is_empty());
                        continue;
                    }
                    plan.withdraw("the start failed".into()).unwrap();
                    // From here on no Hub that resumes this Operation can settle it as verified.
                    assert!(read().await.is_none());
                    let marker = std::fs::read_to_string(plan.withdrawn_path()).unwrap();
                    assert_eq!(marker, r#"{"refused":"the start failed"}"#);

                    let result =
                        continue_swap(&plan, async |plan| run_worker(plan, &mut host).await)
                            .await
                            .unwrap();
                    assert_eq!(result.outcome, Outcome::SwitchedBack);
                    let message = result.message.unwrap();
                    assert!(message.contains("the start failed"), "{message}");
                    assert_eq!(read().await.unwrap().outcome, Outcome::SwitchedBack);
                    assert_eq!(install::current(&layout).unwrap().commit, plan.previous);
                    assert_eq!(host.events.contains(&"stop".into()), restore);
                    // Also the write from after this release's backup, whether or not a restore replaced it.
                    assert_eq!(numbers(&plan.database), [1, 2]);
                    assert_eq!(numbers(&plan.snapshot.join(backup::DATABASE)), [1]);
                    assert!(leftovers(&plan).is_empty());
                }
            }
        }
    }

    #[tokio::test]
    async fn a_release_is_never_withdrawn_onto_its_older_backup() {
        let dir = tempfile::tempdir().unwrap();
        let layout = install::layout(dir.path(), "orbit");
        let (plan, _) = verified(&layout, true).await;
        backup::forget_original(&plan.database, plan.operation).unwrap();
        let error = plan.withdraw("the start failed".into()).unwrap_err();
        assert!(error.to_string().contains("not held"), "{error:#}");
        // The target keeps serving what it serves.
        let result = after_helper(plan.clone()).await.unwrap().unwrap();
        assert_eq!(result.outcome, Outcome::Verified);
        assert!(numbers(&plan.database).is_empty());
    }

    #[tokio::test]
    async fn failed_or_interrupted_restore_recovers_the_original_sqlite_file() {
        use std::os::unix::fs::MetadataExt as _;
        for interrupted in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let layout = install::layout(dir.path(), "orbit");
            let mut plan = installed(&layout, true);
            let source = dir.path().join("backup");
            std::fs::create_dir(&source).unwrap();
            let app = crate::app::tool(
                plan.database.to_str().unwrap(),
                orbit_hub_core::access::WireGuardNetwork::testing(),
            );
            app.scope(async || {
                crate::app::migrate().await.unwrap();
                backup::vacuum(&source.join(backup::DATABASE))
                    .await
                    .unwrap();
                laravel::db::default_connection().unwrap().close().await;
            })
            .await;
            drop(app);
            let inode = || std::fs::metadata(&plan.database).unwrap().ino();
            let original = inode();
            plan.restore_from = Some(source.clone());
            install::write_json(&plan_path(&plan.root, plan.operation), &plan).unwrap();
            if interrupted {
                install::write_json(&plan.started_path(), &true).unwrap();
                backup::restore(&plan.database, &source, plan.operation)
                    .await
                    .unwrap();
                assert_ne!(inode(), original);
                install::flip(&plan.root, &plan.target).unwrap();
            }
            let mut host = Fake {
                unhealthy: vec![plan.target.clone()],
                links: Some(layout.clone()),
                database: Some((plan.database.clone(), plan.operation)),
                ..Fake::default()
            };
            let resumed = find_plan(&layout, plan.operation).unwrap().unwrap();
            let result = continue_swap(&resumed, async |plan| run_worker(plan, &mut host).await)
                .await
                .unwrap();
            assert_eq!(result.outcome, Outcome::SwitchedBack);
            assert_eq!(host.events.contains(&"restore".to_string()), !interrupted);
            assert!(host.events.ends_with(&[
                "stop".into(),
                "undo".into(),
                format!("flip:{}", plan.previous),
                format!("probe:{}", plan.previous),
            ]));
            assert_eq!(inode(), original);
            assert_eq!(install::current(&layout).unwrap().commit, plan.previous);
            let replay = continue_swap(&resumed, async |_| panic!("recovery already completed"))
                .await
                .unwrap();
            assert_eq!(replay.outcome, Outcome::SwitchedBack);
        }
    }

    #[tokio::test]
    async fn forward_release_applies_and_reloads_broker_config_before_starting_new_hub() {
        let root = tempfile::tempdir().unwrap();
        let plan = plan(&install::layout(root.path(), "orbit"));
        let mut host = Fake::default();
        let outcome = switch(&plan, &mut host, None).await;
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
        let plan = plan(&install::layout(root.path(), "orbit"));
        let mut host = Fake {
            broker_config_error: Some("nats-server -t failed Bearer synthetic-bridge-value".into()),
            ..Fake::default()
        };
        let outcome = switch(&plan, &mut host, None).await;
        assert_eq!(outcome.outcome, Outcome::Failed);
        assert_eq!(
            outcome.error_code.as_deref(),
            Some("hub.release_swap_failed")
        );
        assert!(
            outcome
                .message
                .as_deref()
                .unwrap()
                .contains("nats-server -t failed")
        );
        assert!(!outcome.message.unwrap().contains("synthetic-bridge-value"));
        assert_eq!(host.events, [format!("broker_config:{}", plan.target)]);
    }

    #[tokio::test]
    async fn explicit_rollback_does_not_revert_broker_config() {
        let root = tempfile::tempdir().unwrap();
        let mut plan = plan(&install::layout(root.path(), "orbit"));
        plan.rollback = true;
        let mut host = Fake::default();
        let outcome = switch(&plan, &mut host, None).await;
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
        let plan = plan(&install::layout(root.path(), "orbit"));
        let mut host = Fake {
            unhealthy: vec![plan.target.clone()],
            ..Fake::default()
        };
        let outcome = switch(&plan, &mut host, None).await;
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
        let mut plan = plan(&install::layout(root.path(), "orbit"));
        plan.rollback = true;
        plan.restore_from = Some(root.path().join("previous-backup"));
        let mut host = Fake {
            unhealthy: vec![plan.target.clone()],
            ..Fake::default()
        };
        let result = switch(&plan, &mut host, None).await;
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
        let result = switch(&plan, &mut host, Some("interrupted")).await;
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
        let plan = plan(&install::layout(root.path(), "orbit"));
        let journal = journal(&plan.root, plan.operation);
        install::write_json(&journal.join("started.json"), &true).unwrap();
        let mut host = Fake::default();
        let recovered = continue_swap(&plan, async |plan| {
            let interrupted = install::read_json::<bool>(&plan.started_path())?.is_some();
            let reason = interrupted.then_some("the release swap was interrupted");
            let result = switch(plan, &mut host, reason).await;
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
            Some("hub.release_switched_back")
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
    async fn a_resumed_hub_consumes_the_result_of_the_helper_it_did_not_launch() {
        let root = tempfile::tempdir().unwrap();
        let plan = plan(&install::layout(root.path(), "orbit"));
        let lock = plan.lock().unwrap();
        let wait = tokio::spawn({
            let plan = plan.clone();
            async move { continue_swap(&plan, async |_| panic!("a second unit must not start")).await }
        });
        let result = switch(&plan, &mut Fake::default(), None).await;
        install::write_json(&plan.result_path(), &result).unwrap();
        drop(lock);
        let resumed = wait.await.unwrap().unwrap();
        assert_eq!(resumed.outcome, Outcome::Verified);
        assert_eq!(resumed.snapshot, Some(plan.snapshot));
    }
}
