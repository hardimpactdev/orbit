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

use super::install::{self, LAYOUTS, Layout};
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
    /// The launching root owns the journal, including after a successful handover.
    pub root: PathBuf,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "layout"
    )]
    pub previous_layout: Option<Layout>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "layout"
    )]
    pub target_layout: Option<Layout>,
    pub previous: String,
    pub target: String,
    pub snapshot: PathBuf,
    pub restore_from: Option<PathBuf>,
    #[serde(default)]
    pub rollback: bool,
    pub database: PathBuf,
    pub health_url: String,
}

/// What became of the start at boot, beside the result in the journal.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Boot {
    /// The helper that verified the target also gave it the start at boot.
    HandedOver,
    /// The target could not take it, so its verified result was withdrawn. Holds the reason.
    Refused(String),
}

/// How far a target came that renamed what the previous Hub reads, beside the result in the journal. The previous Hub
/// cannot read that database, so the target owns the way back until it has started ([`super::candidate`]).
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Upgrade {
    Started,
    Confirmed,
}

// Omission denotes a legacy plan. An explicit null is a corrupt layout.
fn layout<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<Layout>, D::Error> {
    Layout::deserialize(de).map(Some)
}

impl Plan {
    fn previous_layout(&self) -> &Layout {
        self.previous_layout
            .as_ref()
            .unwrap_or_else(|| install::legacy(&LAYOUTS))
    }

    fn target_layout(&self) -> &Layout {
        self.target_layout
            .as_ref()
            .unwrap_or_else(|| install::legacy(&LAYOUTS))
    }

    pub(super) fn validate(&self) -> Result<()> {
        self.validate_in(&LAYOUTS)
    }

    fn validate_in(&self, layouts: &[Layout; 2]) -> Result<()> {
        let legacy = install::legacy(layouts);
        let previous = self.previous_layout.as_ref().unwrap_or(legacy);
        let target = self.target_layout.as_ref().unwrap_or(legacy);
        ensure!(
            install::is_hex(&self.previous, 40)
                && install::is_hex(&self.target, 40)
                && self.previous != self.target
                && self.root.is_absolute()
                && self.database.is_absolute()
                && self.snapshot.is_absolute()
                && self
                    .restore_from
                    .as_ref()
                    .is_none_or(|path| path.is_absolute())
                && (self.previous_layout.is_none() || self.restore_from.is_none() || self.rollback)
                && self.previous_layout.is_some() == self.target_layout.is_some()
                && self.root == previous.root
                && layouts.contains(previous)
                && layouts.contains(target),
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

    fn boot_path(&self) -> PathBuf {
        journal(&self.root, self.operation).join("boot.json")
    }

    // An earlier Hub waits on a journal's `upgrade.json` whoever serves, so this has another name.
    fn upgrade_path(&self) -> PathBuf {
        journal(&self.root, self.operation).join("target-upgrade.json")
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
        install::binary(self.target_layout(), &self.target)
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
        install::write_json(&self.boot_path(), &Boot::Refused(reason))?;
        match std::fs::remove_file(self.result_path()) {
            // A Hub that was stopped here withdraws again.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            result => result?,
        }
        File::open(journal(&self.root, self.operation))?.sync_all()?;
        Ok(())
    }

    /// The launching release's binary runs the helper. A running target of the other layout recovers with its own,
    /// because a retained launching release may not know how to hand back the start at boot.
    fn command(&self, recovery: bool, running: &str) -> Command {
        let (runner, commit) =
            if recovery && self.previous_layout() != self.target_layout() && running == self.target
            {
                (self.target_layout(), &self.target)
            } else {
                (self.previous_layout(), &self.previous)
            };
        let mut command = Command::new("systemd-run");
        let suffix = if recovery { "-recover" } else { "" };
        let launching = self.previous_layout();
        command
            .arg(format!(
                "--unit={}-release-{}{suffix}",
                launching.unit(),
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
        // against its own layouts.
        if launching.prefix() != orbit_proto::DEFAULT_NAME_PREFIX {
            command.arg(format!(
                "--setenv={}={}",
                install::PREFIX_ENV,
                launching.prefix()
            ));
        }
        command
            .arg("--")
            .arg(install::binary(runner, commit))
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

/// Either service can resume the same Operation. Never prepare a second plan
/// when the launching service has already created a journal.
pub(super) fn find_plan(layouts: &[Layout; 2], operation: Uuid) -> Result<Option<Plan>> {
    let mut found = None;
    for layout in layouts {
        let dir = journal(&layout.root, operation);
        if !dir.try_exists()? {
            continue;
        }
        ensure!(found.is_none(), "conflicting Hub release journals");
        found = Some(read_plan(&dir.join("plan.json"), layouts)?);
    }
    Ok(found)
}

pub(super) fn resume(rec: &records::Record, serving: &Layout) -> Result<Option<Plan>> {
    let plan = find_plan(&LAYOUTS, rec.operation_id)?;
    if let Some(plan) = &plan {
        ensure!(
            (serving == plan.previous_layout() || serving == plan.target_layout())
                && plan.previous == rec.previous
                && plan.target == rec.sha
                && plan.restore_from == rec.restore_from
                && (plan.previous_layout.is_none()
                    || plan.rollback == (rec.trigger == records::Trigger::Rollback)),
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
    if let Some(result) = settle_boot(plan, result, &mut System::new(plan)?).await? {
        // The Operation settles only once an upgraded target has started, or the previous Hub settles it instead.
        while plan.awaits_start(super::VERSION)? {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        return Ok(result);
    }
    recover(plan).await.context(
        "the target Hub could not take over the start at boot, and its recovery did not run",
    )
}

/// Puts the previous Hub back after the result was withdrawn. This stops the target, which is this process. The previous
/// Hub then settles the new result.
pub(super) async fn recover(plan: &Plan) -> Result<ResultRecord> {
    continue_swap(plan, async |plan| launch(plan, true).await).await
}

/// Waits until the target serves `/health` as the helper requires it.
pub(super) async fn serves(plan: &Plan) -> Result<()> {
    timeout(
        HEALTH_DEADLINE,
        System::new(plan)?.probe(plan.target_layout(), &plan.target),
    )
    .await
    .context("the upgraded Hub did not serve /health")
}

/// A verified result is final once the target starts at boot. A helper of a retained release from before
/// [`select_boot`] leaves that to the target. None when the target could not take it: the result is withdrawn.
async fn settle_boot(
    plan: &Plan,
    result: ResultRecord,
    host: &mut impl Host,
) -> Result<Option<ResultRecord>> {
    let provisional = result.outcome == Outcome::Verified
        && plan.previous_layout() != plan.target_layout()
        && install::read_json(&plan.boot_path())? != Some(Boot::HandedOver);
    if provisional
        && let Err(err) = select_boot(host, plan.target_layout(), plan.previous_layout()).await
    {
        let reason = format!("could not make the target Hub start at boot: {err:#}");
        tracing::error!(operation = %plan.operation, "{reason}; switching back");
        plan.withdraw(reason)?;
        return Ok(None);
    }
    // Nothing can switch back any more.
    if plan.restore_from.is_some()
        && result.outcome != Outcome::Failed
        && let Err(err) = backup::forget_original(&plan.database, plan.operation)
    {
        tracing::warn!(operation = %plan.operation, %err, "could not drop the replaced Hub database");
    }
    Ok(Some(result))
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
    let out = command_output(plan.command(recovery, super::VERSION), SWAP_TIMEOUT).await?;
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

struct UnitState {
    loaded: bool,
    stopped: bool,
}

impl UnitState {
    fn from_show(success: bool, properties: &str) -> Result<Self> {
        let value = |key| properties.lines().find_map(|line| line.strip_prefix(key));
        let load = value("LoadState=");
        // A missing unit can report not-found with a nonzero exit status.
        let missing = load == Some("not-found");
        ensure!(success || missing, "could not query the target Hub unit");
        let no_process = match value("MainPID=") {
            Some(pid) => pid == "0",
            None => missing,
        };
        Ok(Self {
            loaded: load == Some("loaded"),
            stopped: no_process && matches!(value("ActiveState="), Some("inactive" | "failed")),
        })
    }
}

trait Host {
    async fn unit_state(&mut self, layout: &Layout) -> Result<UnitState>;
    async fn check_running(&mut self, layout: &Layout, commit: &str) -> Result<()>;
    async fn apply_broker_config(&mut self, commit: &str) -> Result<()>;
    fn flip(&mut self, layout: &Layout, commit: &str) -> Result<()>;
    async fn stop(&mut self, layout: &Layout) -> Result<()>;
    async fn restore(&mut self, source: &Path) -> Result<()>;
    async fn undo_restore(&mut self) -> Result<()>;
    async fn restart_and_probe(&mut self, layout: &Layout, commit: &str) -> Result<()>;
    async fn starts_at_boot(&mut self, layout: &Layout) -> Result<bool>;
    async fn enable(&mut self, layout: &Layout) -> Result<()>;
    async fn disable(&mut self, layout: &Layout) -> Result<()>;
}

/// Hands the start at boot from `other` to `selected`, so a reboot keeps the release that serves. A host that starts
/// neither at boot stays that way. `selected` comes first: a crash in between leaves both, never none.
async fn select_boot(host: &mut impl Host, selected: &Layout, other: &Layout) -> Result<()> {
    if selected != other && host.starts_at_boot(other).await? {
        host.enable(selected).await?;
        host.disable(other).await?;
    }
    Ok(())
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
    let previous = plan.previous_layout();
    let target = plan.target_layout();
    let candidate = async {
        if let Some(reason) = interrupted {
            anyhow::bail!("{reason}");
        }
        if previous != target || plan.restore_from.is_some() {
            host.stop(previous).await?;
        }
        if let Some(source) = &plan.restore_from {
            host.restore(source).await?;
        }
        host.flip(target, &plan.target)?;
        host.restart_and_probe(target, &plan.target).await?;
        select_boot(host, target, previous)
            .await
            .context("could not make the target Hub start at boot")
    }
    .await;
    let Err(err) = candidate else {
        return ResultRecord::verified(plan.snapshot.clone());
    };
    // Switching back to the previous Hub intentionally keeps any applied broker config in place:
    // the newer broker config is a superset that the previous Hub accepts.
    let recovery: Result<()> = async {
        // A unit can disappear after preflight. If stop fails, confirm the
        // target is down before replacing SQLite or starting another writer.
        if (previous != target || plan.restore_from.is_some())
            && let Err(stop) = host.stop(target).await
            && !host.unit_state(target).await?.stopped
        {
            return Err(stop.context("could not confirm the target Hub stopped"));
        }
        if plan.restore_from.is_some() {
            host.undo_restore().await?;
        }
        host.flip(previous, &plan.previous)?;
        // Serving again comes first, also when the boot selection cannot be put back.
        let boot = select_boot(host, previous, target).await;
        host.restart_and_probe(previous, &plan.previous).await?;
        boot.context("could not make the previous Hub start at boot")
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
    async fn unit_state(&mut self, layout: &Layout) -> Result<UnitState> {
        let output = systemctl_output(&[
            "show",
            "--property=LoadState,ActiveState,MainPID",
            &layout.service,
        ])
        .await?;
        UnitState::from_show(
            output.status.success(),
            std::str::from_utf8(&output.stdout)?,
        )
    }

    async fn check_running(&mut self, layout: &Layout, commit: &str) -> Result<()> {
        self.hub_pid = Some(
            service_pid(layout)
                .await
                .filter(|&pid| runs_binary(pid, &install::binary(layout, commit)))
                .context("the previous unit is not running the selected Hub binary")?,
        );
        Ok(())
    }

    async fn apply_broker_config(&mut self, commit: &str) -> Result<()> {
        let pid = self
            .hub_pid
            .context("running Hub process ID is unavailable")?;
        let new_binary = install::binary(self.plan.target_layout(), commit);
        broker_config::apply_on_host(&new_binary, pid, &self.plan.database, false).await?;
        Ok(())
    }

    fn flip(&mut self, layout: &Layout, commit: &str) -> Result<()> {
        install::flip(&layout.root, commit)
    }

    async fn stop(&mut self, layout: &Layout) -> Result<()> {
        systemctl(&["stop", &layout.service]).await?;
        Ok(())
    }

    async fn restore(&mut self, source: &Path) -> Result<()> {
        backup::restore(&self.plan.database, source, self.plan.operation).await
    }

    async fn undo_restore(&mut self) -> Result<()> {
        backup::undo_restore(&self.plan.database, self.plan.operation).await
    }

    async fn restart_and_probe(&mut self, layout: &Layout, commit: &str) -> Result<()> {
        let _ = systemctl(&["reset-failed", &layout.service]).await;
        systemctl(&["restart", &layout.service]).await?;
        timeout(HEALTH_DEADLINE, self.probe(layout, commit))
            .await
            .with_context(|| format!("Hub did not serve /health at commit {commit}"))?;
        Ok(())
    }

    async fn starts_at_boot(&mut self, layout: &Layout) -> Result<bool> {
        let state = systemctl(&[
            "show",
            "--property=UnitFileState",
            "--value",
            &layout.service,
        ])
        .await?;
        Ok(state.trim_ascii() == b"enabled")
    }

    async fn enable(&mut self, layout: &Layout) -> Result<()> {
        systemctl(&["enable", &layout.service]).await?;
        Ok(())
    }

    async fn disable(&mut self, layout: &Layout) -> Result<()> {
        systemctl(&["disable", &layout.service]).await?;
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

    async fn probe(&self, layout: &Layout, commit: &str) {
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

/// The unit whose main process is this Hub: `<prefix>-hub.service` or `<prefix>-gateway.service`.
pub(crate) async fn serving_unit() -> Result<&'static str> {
    let main_pids = [
        service_pid(&LAYOUTS[0]).await,
        service_pid(&LAYOUTS[1]).await,
    ];
    unit_of(&LAYOUTS, main_pids, std::process::id())
}

/// The one Hub unit that runs on this host and its main process, for a command that is not the Hub itself.
pub(crate) async fn running_unit() -> Result<(&'static str, u32)> {
    let mut running = Vec::new();
    for layout in LAYOUTS.iter() {
        if let Some(pid) = service_pid(layout).await {
            running.push((layout.service.as_str(), pid));
        }
    }
    ensure!(
        running.len() == 1,
        "expected {} or {} to run on this host, found {} running",
        LAYOUTS[0].service,
        LAYOUTS[1].service,
        running.len()
    );
    Ok(running[0])
}

fn unit_of(layouts: &[Layout; 2], main_pids: [Option<u32>; 2], pid: u32) -> Result<&str> {
    layouts
        .iter()
        .zip(main_pids)
        .find(|(_, main)| *main == Some(pid))
        .map(|(layout, _)| layout.service.as_str())
        .with_context(|| {
            format!(
                "neither {} nor {} runs this Hub",
                layouts[0].service, layouts[1].service
            )
        })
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

fn read_plan(path: &Path, layouts: &[Layout; 2]) -> Result<Plan> {
    let plan: Plan = install::read_json(path)?.context("missing Hub swap plan")?;
    plan.validate_in(layouts)?;
    ensure!(
        path == plan_path(&plan.root, plan.operation),
        "misplaced Hub swap plan"
    );
    Ok(plan)
}

async fn worker(path: &Path, layouts: &[Layout; 2]) -> Result<()> {
    let plan = read_plan(path, layouts)?;
    for layout in layouts.iter().filter(|l| l.root != plan.root) {
        ensure!(
            !journal(&layout.root, plan.operation).try_exists()?,
            "conflicting Hub release journals"
        );
    }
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
        let previous = plan.previous_layout();
        let current = install::current(previous)?;
        ensure!(
            current.commit == plan.previous,
            "the Hub current link changed before the swap"
        );
        let target =
            install::read_version(plan.target_layout(), install::release_id(&plan.target))?;
        ensure!(
            target.commit == plan.target,
            "the target Hub release changed before the swap"
        );
        host.check_running(previous, &plan.previous).await?;
        if previous != plan.target_layout() {
            ensure!(
                host.unit_state(plan.target_layout()).await?.loaded,
                "the target Hub unit is not loaded"
            );
        }
        install::write_json(&started, &true)?;
    }
    let reason = match install::read_json(&plan.boot_path())? {
        Some(Boot::Refused(reason)) => reason,
        _ => "the release swap was interrupted".into(),
    };
    let result = switch(plan, host, interrupted.then_some(reason.as_str())).await;
    if result.outcome == Outcome::Verified && plan.previous_layout() != plan.target_layout() {
        install::write_json(&plan.boot_path(), &Boot::HandedOver)?;
    }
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
        .and_then(|runtime| runtime.block_on(worker(path, &LAYOUTS)));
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

    fn plan(root: &Path) -> Plan {
        let operation = Uuid::new_v4();
        std::fs::create_dir_all(journal(root, operation)).unwrap();
        Plan {
            operation,
            root: root.into(),
            previous_layout: None,
            target_layout: None,
            previous: "a".repeat(40),
            target: "b".repeat(40),
            snapshot: root.join("snapshot"),
            restore_from: None,
            rollback: false,
            database: root.join("hub.db"),
            health_url: "http://127.0.0.1:8080/health".into(),
        }
    }

    #[test]
    fn pre_rollback_plan_still_launches_the_previous_hub_for_swap_and_recovery() {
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
            let command = plan.command(recovery, &plan.previous);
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

    #[test]
    fn a_hub_restarts_only_the_prefixed_unit_that_runs_it() {
        let layouts = install::layouts(Path::new("/opt"), "orbit-alt");
        let unit = |main_pids| unit_of(&layouts, main_pids, 42);
        assert_eq!(unit([Some(42), None]).unwrap(), "orbit-alt-hub.service");
        assert_eq!(
            unit([Some(7), Some(42)]).unwrap(),
            "orbit-alt-gateway.service"
        );
        assert!(unit([Some(7), None]).is_err());
    }

    /// The helper's unit has no Hub environment, so a coexisting Hub hands it the prefix.
    #[test]
    fn a_prefixed_hub_launches_a_helper_that_accepts_its_plan() {
        let dir = tempfile::tempdir().unwrap();
        let layouts = install::layouts(dir.path(), "orbit-alt");
        for rollback in [false, true] {
            let plan = bridge(&layouts, rollback);
            let command = plan.command(true, &plan.previous);
            let args: Vec<_> = command
                .as_std()
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect();
            let name = if rollback { "hub" } else { "gateway" };
            assert_eq!(
                args[0],
                format!("--unit=orbit-alt-{name}-release-{}-recover", plan.operation)
            );
            let setenv = args
                .iter()
                .position(|arg| *arg == "--setenv=ORBIT_NAME_PREFIX=orbit-alt")
                .unwrap();
            assert_eq!(args[setenv + 1], "--");
            plan.validate_in(&layouts).unwrap();
            plan.validate_in(&install::layouts(dir.path(), "orbit"))
                .unwrap_err();
        }
    }

    #[tokio::test]
    async fn worker_rejects_corrupt_and_invalid_plans_before_locking_or_calling_systemd() {
        let dir = tempfile::tempdir().unwrap();
        let layouts = install::layouts(dir.path(), "orbit");
        let root = &install::legacy(&layouts).root;
        let plan = plan(root);
        let path = plan_path(root, plan.operation);
        let reject = async || {
            let before = std::fs::read(&path).unwrap();
            let error = FORBID_SYSTEMD
                .scope((), worker(&path, &layouts))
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
        ] {
            install::write_json(&path, &plan).unwrap();
            read_plan(&path, &layouts).expect("a legacy plan in the launching journal is valid");
            install::write_json(&path, &invalid).unwrap();
            assert_eq!(reject().await.to_string(), "invalid Hub swap plan");
        }
    }

    #[tokio::test]
    async fn invalid_layouts_are_rejected_before_locking_or_calling_systemd() {
        let dir = tempfile::tempdir().unwrap();
        let mut plan = plan(dir.path());
        let path = plan_path(dir.path(), plan.operation);
        let [hub, former] = &*LAYOUTS;
        plan.root = former.root.clone();
        plan.previous_layout = Some(former.clone());
        plan.target_layout = Some(hub.clone());
        plan.validate().unwrap();
        let valid = serde_json::to_value(&plan).unwrap();
        for (field, value) in [
            ("previous_layout", serde_json::Value::Null),
            (
                "target_layout",
                serde_json::json!({"service":"orbit-hub.service"}),
            ),
            ("root", serde_json::json!("/opt/orbit-hub")),
            ("binary", serde_json::json!("../bin/orbit-hub")),
            ("service", serde_json::json!("orbit-gateway.service")),
            ("root_dir", serde_json::json!("/opt/orbit-gateway")),
        ] {
            let mut json = valid.clone();
            if matches!(field, "binary" | "service" | "root_dir") {
                json["target_layout"][field] = value;
            } else {
                json[field] = value;
            }
            install::write_json(&path, &json).unwrap();
            FORBID_SYSTEMD
                .scope((), worker(&path, &LAYOUTS))
                .await
                .unwrap_err();
            if let Ok(invalid) = serde_json::from_value::<Plan>(json) {
                invalid.validate().unwrap_err();
                FORBID_SYSTEMD
                    .scope((), dispatch(&invalid))
                    .await
                    .unwrap_err();
            }
            assert!(!path.with_file_name("swap.lock").exists());
        }
        plan.previous_layout = None;
        plan.validate().unwrap_err();
        // Even a valid plan at the wrong journal path must be refused.
        install::write_json(&path, &valid).unwrap();
        FORBID_SYSTEMD
            .scope((), worker(&path, &LAYOUTS))
            .await
            .unwrap_err();
        assert!(!path.with_file_name("swap.lock").exists());
    }

    #[derive(Default)]
    struct Fake {
        events: Vec<String>,
        units: Vec<String>,
        flip_links: bool,
        missing_unit: Option<String>,
        stop_failure: Option<String>,
        database: Option<(PathBuf, Uuid)>,
        unhealthy: Vec<String>,
        broker_config_error: Option<String>,
        /// The units that start at boot, and the one systemctl call about them that fails once.
        enabled: std::collections::BTreeSet<String>,
        boot_failure: Option<&'static str>,
    }

    impl Fake {
        /// What a reboot starts: the one enabled unit, at the release its layout selects.
        fn boot(&self, layouts: &[Layout; 2]) -> (String, String) {
            let enabled: Vec<_> = layouts
                .iter()
                .filter(|layout| self.enabled.contains(&layout.service))
                .collect();
            assert_eq!(enabled.len(), 1, "{:?}", self.enabled);
            assert!(self.boot_failure.is_none(), "the failure never happened");
            let commit = install::current(enabled[0]).unwrap().commit;
            (enabled[0].service.clone(), commit)
        }

        fn boot_call(&mut self, name: &str) -> Result<()> {
            ensure!(
                self.boot_failure
                    .take_if(|failing| *failing == name)
                    .is_none(),
                "systemctl {name} failed"
            );
            Ok(())
        }
    }

    impl Host for Fake {
        async fn starts_at_boot(&mut self, layout: &Layout) -> Result<bool> {
            self.boot_call("show")?;
            Ok(self.enabled.contains(&layout.service))
        }

        async fn enable(&mut self, layout: &Layout) -> Result<()> {
            self.boot_call("enable")?;
            self.enabled.insert(layout.service.clone());
            Ok(())
        }

        async fn disable(&mut self, layout: &Layout) -> Result<()> {
            self.boot_call("disable")?;
            self.enabled.remove(&layout.service);
            Ok(())
        }

        async fn unit_state(&mut self, layout: &Layout) -> Result<UnitState> {
            self.units.push(format!("state {}", layout.service));
            if self.missing_unit.as_ref() == Some(&layout.service) {
                UnitState::from_show(false, "LoadState=not-found\nActiveState=inactive\n")
            } else if self.stop_failure.as_ref() == Some(&layout.service) {
                UnitState::from_show(true, "LoadState=loaded\nActiveState=active\nMainPID=42\n")
            } else {
                UnitState::from_show(true, "LoadState=loaded\nActiveState=inactive\nMainPID=0\n")
            }
        }

        async fn check_running(&mut self, layout: &Layout, commit: &str) -> Result<()> {
            assert!(install::binary(layout, commit).is_file());
            self.units.push(format!("show {}", layout.service));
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

        fn flip(&mut self, layout: &Layout, commit: &str) -> Result<()> {
            if self.flip_links {
                install::flip(&layout.root, commit)?;
            }
            self.events.push(format!("flip:{commit}"));
            Ok(())
        }

        async fn stop(&mut self, layout: &Layout) -> Result<()> {
            self.units.push(format!("stop {}", layout.service));
            self.events.push("stop".into());
            ensure!(
                self.missing_unit.as_ref() != Some(&layout.service)
                    && self.stop_failure.as_ref() != Some(&layout.service),
                "target unit stop failed"
            );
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

        async fn restart_and_probe(&mut self, layout: &Layout, commit: &str) -> Result<()> {
            self.units.push(format!("restart {}", layout.service));
            ensure!(
                self.missing_unit.as_ref() != Some(&layout.service),
                "target unit restart failed"
            );
            self.events.push(format!("probe:{commit}"));
            ensure!(
                !self.unhealthy.iter().any(|bad| bad == commit),
                "unhealthy Hub"
            );
            Ok(())
        }
    }

    fn bridge(layouts: &[Layout; 2], rollback: bool) -> Plan {
        let [hub, former] = layouts;
        let (previous, target) = if rollback {
            (hub, former)
        } else {
            (former, hub)
        };
        let mut plan = plan(&previous.root);
        plan.previous_layout = Some(previous.clone());
        plan.target_layout = Some(target.clone());
        plan.rollback = rollback;
        if rollback {
            std::mem::swap(&mut plan.previous, &mut plan.target);
        }
        for (layout, commit) in [(previous, &plan.previous), (target, &plan.target)] {
            let source = layout.root.join("artifacts").join(commit);
            std::fs::create_dir_all(&source).unwrap();
            std::fs::write(
                source.join(layout.binary.strip_prefix("bin/").unwrap()),
                b"abc",
            )
            .unwrap();
            std::fs::write(
                source.join("sha256"),
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            )
            .unwrap();
            let selected = install::select(layouts, commit).unwrap().unwrap();
            assert_eq!(selected, layout);
            assert!(install::stage_local(selected, commit).unwrap());
            std::fs::remove_dir_all(source).unwrap();
            assert_eq!(install::select(layouts, commit).unwrap(), Some(layout));
        }
        install::flip(&previous.root, &plan.previous).unwrap();
        install::write_json(&plan_path(&plan.root, plan.operation), &plan).unwrap();
        find_plan(layouts, plan.operation).unwrap().unwrap()
    }

    #[tokio::test]
    async fn missing_target_refuses_before_swap_intent_or_stopping_the_previous_service() {
        let dir = tempfile::tempdir().unwrap();
        let plan = bridge(&install::layouts(dir.path(), "orbit"), false);
        let mut host = Fake {
            missing_unit: Some(plan.target_layout().service.clone()),
            ..Fake::default()
        };
        let error = run_worker(&plan, &mut host).await.unwrap_err();
        assert_eq!(error.to_string(), "the target Hub unit is not loaded");
        assert!(!plan.started_path().exists());
        assert_eq!(
            host.units,
            ["show orbit-gateway.service", "state orbit-hub.service"]
        );
        assert!(host.events.is_empty());
    }

    #[tokio::test]
    async fn failed_target_restart_and_stop_still_recover_the_previous_service() {
        for interrupted in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let plan = bridge(&install::layouts(dir.path(), "orbit"), false);
            let mut host = Fake {
                missing_unit: Some(plan.target_layout().service.clone()),
                flip_links: true,
                ..Fake::default()
            };
            let result = if interrupted {
                install::write_json(&plan.started_path(), &true).unwrap();
                run_worker(&plan, &mut host).await.unwrap();
                after_helper(plan.clone()).await.unwrap().unwrap()
            } else {
                // Model a target disappearing between the preflight and restart.
                switch(&plan, &mut host, None).await
            };
            assert_eq!(result.outcome, Outcome::SwitchedBack);
            assert_eq!(
                result.error_code.as_deref(),
                Some("hub.release_switched_back")
            );
            if !interrupted {
                assert!(host.units.starts_with(&[
                    "stop orbit-gateway.service".into(),
                    "restart orbit-hub.service".into(),
                ]));
            }
            assert!(host.units.ends_with(&[
                "stop orbit-hub.service".into(),
                "state orbit-hub.service".into(),
                "restart orbit-gateway.service".into(),
            ]));
        }
    }

    #[tokio::test]
    async fn recovery_never_replaces_sqlite_while_the_target_is_running() {
        let dir = tempfile::tempdir().unwrap();
        let mut plan = bridge(&install::layouts(dir.path(), "orbit"), true);
        plan.restore_from = Some(dir.path().join("backup"));
        let mut host = Fake {
            stop_failure: Some(plan.target_layout().service.clone()),
            ..Fake::default()
        };
        let result = switch(&plan, &mut host, Some("interrupted")).await;
        assert_eq!(result.outcome, Outcome::Failed);
        assert_eq!(host.events, ["stop"]);
        assert_eq!(
            host.units,
            ["stop orbit-gateway.service", "state orbit-gateway.service"]
        );
    }

    #[tokio::test]
    async fn cross_layout_deploy_and_rollback_keep_the_launchers_journal() {
        let dir = tempfile::tempdir().unwrap();
        let layouts = install::layouts(dir.path(), "orbit");
        for rollback in [false, true] {
            let plan = bridge(&layouts, rollback);
            let previous = plan.previous_layout();
            let target = plan.target_layout();
            let path = plan_path(&previous.root, plan.operation);
            for recovery in [false, true] {
                let cmd = plan.command(recovery, &plan.previous);
                let args: Vec<_> = cmd.as_std().get_args().collect();
                let suffix = if recovery { "-recover" } else { "" };
                assert_eq!(
                    args[0].to_str().unwrap(),
                    format!(
                        "--unit={}-release-{}{suffix}",
                        previous.unit(),
                        plan.operation
                    )
                );
                assert!(
                    !args
                        .iter()
                        .any(|arg| arg.to_str().unwrap().starts_with("--setenv"))
                );
                assert_eq!(
                    args[args.len() - 3],
                    install::binary(previous, &plan.previous)
                );
                assert_eq!(args.last().unwrap(), &path.as_os_str());
            }
            let mut host = Fake {
                flip_links: true,
                ..Fake::default()
            };
            run_worker(&plan, &mut host).await.unwrap();
            assert_eq!(
                host.units,
                [
                    format!("show {}", previous.service),
                    format!("state {}", target.service),
                    format!("stop {}", previous.service),
                    format!("restart {}", target.service),
                ]
            );
            assert_eq!(install::current(target).unwrap().commit, plan.target);
            assert_eq!(install::current(previous).unwrap().commit, plan.previous);
            assert!(path.with_file_name("swap.lock").is_file());
            assert!(!journal(&target.root, plan.operation).exists());
            let resumed = find_plan(&layouts, plan.operation).unwrap().unwrap();
            let result = continue_swap(&resumed, async |_| panic!("already settled"))
                .await
                .unwrap();
            assert_eq!(result.outcome, Outcome::Verified);
            std::fs::create_dir_all(journal(&target.root, plan.operation)).unwrap();
            assert!(find_plan(&layouts, plan.operation).is_err());
        }
    }

    #[tokio::test]
    async fn a_reboot_starts_the_release_that_a_cross_layout_switch_left_serving() {
        for prefix in ["orbit", "orbit-alt"] {
            for rollback in [false, true] {
                let run = async |change: fn(&Plan, &mut Fake)| {
                    let dir = tempfile::tempdir().unwrap();
                    let layouts = install::layouts(dir.path(), prefix);
                    let plan = bridge(&layouts, rollback);
                    let mut host = Fake {
                        flip_links: true,
                        enabled: [plan.previous_layout().service.clone()].into(),
                        ..Fake::default()
                    };
                    change(&plan, &mut host);
                    run_worker(&plan, &mut host).await.unwrap();
                    let result = after_helper(plan.clone()).await.unwrap().unwrap();
                    let service = |layout: &Layout| layout.service.clone();
                    let ends = (
                        (service(plan.previous_layout()), plan.previous.clone()),
                        (service(plan.target_layout()), plan.target.clone()),
                    );
                    (result.outcome, host.boot(&layouts), ends)
                };

                let (outcome, boot, (_, target)) = run(|_, _| {}).await;
                assert_eq!((outcome, boot), (Outcome::Verified, target));

                for change in [
                    (|plan, host| host.unhealthy.push(plan.target.clone())) as fn(&Plan, &mut Fake),
                    |_, host| host.boot_failure = Some("show"),
                    |_, host| host.boot_failure = Some("enable"),
                    |_, host| host.boot_failure = Some("disable"),
                    // The host lost power after the target took over the boot, before the result.
                    |plan, host| {
                        install::flip(&plan.target_layout().root, &plan.target).unwrap();
                        install::write_json(&plan.started_path(), &true).unwrap();
                        host.enabled = [plan.target_layout().service.clone()].into();
                    },
                    // The same, between enabling the one and disabling the other.
                    |plan, host| {
                        install::flip(&plan.target_layout().root, &plan.target).unwrap();
                        install::write_json(&plan.started_path(), &true).unwrap();
                        host.enabled.insert(plan.target_layout().service.clone());
                    },
                ] {
                    let (outcome, boot, (previous, _)) = run(change).await;
                    assert_eq!((outcome, boot), (Outcome::SwitchedBack, previous));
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

    /// A retained Hub from before `select_boot` moved the host to the Hub's layout, as it leaves the journal:
    /// verified, with its own unit still the one that starts at boot, and without the original of a restore.
    async fn verified_by_an_old_helper(layouts: &[Layout; 2], restore: bool) -> (Plan, Fake) {
        let mut plan = bridge(layouts, false);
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
                let bridged = journal(&plan.root, plan.operation);
                std::fs::rename(bridged, journal(&plan.root, op.id)).unwrap();
                plan.operation = op.id;
                plan.rollback = true;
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
        install::flip(&plan.target_layout().root, &plan.target).unwrap();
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
        let verified = ResultRecord::verified(plan.snapshot.clone());
        install::write_json(&plan.result_path(), &verified).unwrap();
        if restore {
            std::fs::remove_file(backup::original_path(&plan.database, plan.operation)).unwrap();
        }
        let host = Fake {
            flip_links: true,
            enabled: [plan.previous_layout().service.clone()].into(),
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
    async fn an_old_helpers_verified_result_is_final_only_once_the_target_starts_at_boot() {
        for prefix in ["orbit", "orbit-alt"] {
            for restore in [false, true] {
                for failure in [None, Some("show"), Some("enable"), Some("disable")] {
                    let dir = tempfile::tempdir().unwrap();
                    let layouts = install::layouts(dir.path(), prefix);
                    let [hub, former] = &layouts;
                    let (plan, mut host) = verified_by_an_old_helper(&layouts, restore).await;
                    host.boot_failure = failure;
                    let read = async || after_helper(plan.clone()).await.unwrap();

                    let verified = read().await.unwrap();
                    let settled = settle_boot(&plan, verified, &mut host).await.unwrap();
                    let Some(call) = failure else {
                        assert_eq!(settled.unwrap().outcome, Outcome::Verified);
                        let boot = (hub.service.clone(), plan.target.clone());
                        assert_eq!(host.boot(&layouts), boot);
                        assert_eq!(numbers(&plan.database).is_empty(), restore);
                        assert!(leftovers(&plan).is_empty());
                        continue;
                    };
                    // From here on no Hub that resumes this Operation can settle it as verified.
                    assert!(settled.is_none());
                    assert!(read().await.is_none());

                    let result =
                        continue_swap(&plan, async |plan| run_worker(plan, &mut host).await)
                            .await
                            .unwrap();
                    assert_eq!(result.outcome, Outcome::SwitchedBack);
                    let message = result.message.unwrap();
                    assert!(
                        message.contains(&format!("systemctl {call} failed")),
                        "{message}"
                    );
                    assert_eq!(read().await.unwrap().outcome, Outcome::SwitchedBack);
                    let boot = (former.service.clone(), plan.previous.clone());
                    assert_eq!(host.boot(&layouts), boot);
                    let stop = host
                        .units
                        .iter()
                        .position(|unit| *unit == format!("stop {}", hub.service));
                    let start = host
                        .units
                        .iter()
                        .position(|unit| *unit == format!("restart {}", former.service));
                    assert!(stop.unwrap() < start.unwrap(), "{:?}", host.units);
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
        let layouts = install::layouts(dir.path(), "orbit");
        let (plan, mut host) = verified_by_an_old_helper(&layouts, true).await;
        backup::forget_original(&plan.database, plan.operation).unwrap();
        host.boot_failure = Some("enable");
        let verified = after_helper(plan.clone()).await.unwrap().unwrap();
        let error = settle_boot(&plan, verified, &mut host).await.unwrap_err();
        assert!(error.to_string().contains("not held"), "{error:#}");
        // The target keeps serving what it serves.
        assert!(numbers(&plan.database).is_empty());
    }

    #[tokio::test]
    async fn a_target_that_the_helper_made_start_at_boot_is_never_switched_back() {
        let dir = tempfile::tempdir().unwrap();
        let layouts = install::layouts(dir.path(), "orbit");
        let plan = bridge(&layouts, false);
        let mut host = Fake {
            flip_links: true,
            enabled: [plan.previous_layout().service.clone()].into(),
            ..Fake::default()
        };
        run_worker(&plan, &mut host).await.unwrap();
        let verified = after_helper(plan.clone()).await.unwrap().unwrap();
        host.boot_failure = Some("show");
        let settled = settle_boot(&plan, verified, &mut host).await.unwrap();
        assert_eq!(settled.unwrap().outcome, Outcome::Verified);
        assert_eq!(
            host.boot_failure,
            Some("show"),
            "systemd was not asked again"
        );
    }

    #[test]
    fn a_running_target_recovers_with_its_own_binary_under_the_launchers_unit() {
        let dir = tempfile::tempdir().unwrap();
        let plan = bridge(&install::layouts(dir.path(), "orbit"), false);
        let runner = |recovery, running: &str| {
            let command = plan.command(recovery, running);
            let args: Vec<_> = command.as_std().get_args().map(PathBuf::from).collect();
            let unit = args[0].to_str().unwrap().to_owned();
            (unit, args[args.len() - 3].clone())
        };
        let unit = format!("--unit=orbit-gateway-release-{}-recover", plan.operation);
        let target = install::binary(plan.target_layout(), &plan.target);
        assert_eq!(runner(true, &plan.target), (unit.clone(), target));
        let previous = install::binary(plan.previous_layout(), &plan.previous);
        assert_eq!(runner(true, &plan.previous), (unit, previous.clone()));
        assert_eq!(runner(false, &plan.target).1, previous);
    }

    #[tokio::test]
    async fn failed_or_interrupted_cross_layout_restore_recovers_the_original_sqlite_file() {
        use std::os::unix::fs::MetadataExt as _;
        for interrupted in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let layouts = install::layouts(dir.path(), "orbit");
            let mut plan = bridge(&layouts, true);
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
                install::flip(&plan.target_layout().root, &plan.target).unwrap();
            }
            let mut host = Fake {
                unhealthy: vec![plan.target.clone()],
                flip_links: true,
                database: Some((plan.database.clone(), plan.operation)),
                ..Fake::default()
            };
            let resumed = find_plan(&layouts, plan.operation).unwrap().unwrap();
            let result = continue_swap(&resumed, async |plan| run_worker(plan, &mut host).await)
                .await
                .unwrap();
            assert_eq!(result.outcome, Outcome::SwitchedBack);
            assert_eq!(host.events.contains(&"restore".to_string()), !interrupted);
            assert!(host.events.contains(&"undo".to_string()));
            assert!(host.units.ends_with(&[
                "stop orbit-gateway.service".into(),
                "restart orbit-hub.service".into()
            ]));
            assert_eq!(inode(), original);
            assert!(!journal(&plan.target_layout().root, plan.operation).exists());
            let replay = continue_swap(&resumed, async |_| panic!("recovery already completed"))
                .await
                .unwrap();
            assert_eq!(replay.outcome, Outcome::SwitchedBack);
        }
    }

    #[tokio::test]
    async fn forward_release_applies_and_reloads_broker_config_before_starting_new_hub() {
        let root = tempfile::tempdir().unwrap();
        let plan = plan(root.path());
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
        let plan = plan(root.path());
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
        let mut plan = plan(root.path());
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
        let plan = plan(root.path());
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
        let mut plan = plan(root.path());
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
        let plan = plan(root.path());
        let journal = root
            .path()
            .join(".releases")
            .join(plan.operation.to_string());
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
        let plan = plan(root.path());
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
