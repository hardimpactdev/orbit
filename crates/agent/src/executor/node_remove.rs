//! `node.remove`: the node leaves the fleet.
//!
//! Order of steps (ported from Orbit's `apps/agent/src/commands/agent_footprint.rs` `remove` and
//! the old PHP Hub's `app/Domain/Nodes/RustNodeRemovalPlan.php` `departing`):
//!
//! 1. [`node_remove`] checks preconditions without touching the agent's state folder (`seal.key`,
//!    `journal/`, config, credentials, or unit), so the executor bus can journal the result,
//!    publish the receipt to JetStream, acknowledge the order, and flush NATS.
//! 2. After the receipt is stored, [`stop_self`] writes a removal [`Plan`] and starts the
//!    transient unit `<prefix>-agent-remove.service` outside the agent's cgroup
//!    (`orbit-agent node-remove-finish <plan>`), as `agent_install` does for self-updates.
//! 3. Inside that transient unit, [`finish`] stops the agent unit first and verifies it is no
//!    longer active before removing the unit file, the firewall's boot unit and Rex's unit, reloading systemd, and deleting the agent's
//!    credentials, config, and state folder (`seal.key` and `journal/`). If stopping fails or the
//!    unit stays active, no state is deleted so the still-running agent remains consistent and
//!    retryable. Rex must stop next, for the same reason: when it does not, everything else stays,
//!    the plan too, and running the same command again finishes the removal.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use orbit_command::BoundedCommand;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use orbit_agent::remote_control_terminal::linux as rex;
use orbit_agent_tools::agent_install::under_systemd;

use super::{Context, tools};

/// The argument that runs this binary in its transient unit to finish `node.remove`:
/// `orbit-agent node-remove-finish <plan>`.
pub const FINISH_ARG: &str = "node-remove-finish";

/// How long one `systemctl` command in the removal unit may take. A stop waits up to systemd's 90 seconds for the unit's
/// processes, such as what still runs in a Terminal.
const COMMAND_LIMIT: Duration = Duration::from_secs(120);

/// How often the removal tries to stop Rex, and how long it waits in between. A busy host can refuse a stop once, and the
/// Hub, which has its answer, sends no second order.
const REX_STOP_TRIES: usize = 3;
const REX_STOP_RETRY: Duration = Duration::from_secs(2);

/// Whether `node.remove` also deletes the agent's `inet` nftables tables, `<prefix>_firewall` and
/// `<prefix>_firewall_observe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirewallCleanup {
    Keep,
    Remove,
}

impl FirewallCleanup {
    fn from_params(params: &Value) -> Result<Self, String> {
        match params.get("remove_firewall") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(Self::Keep),
            Some(Value::Bool(true)) => Ok(Self::Remove),
            Some(_) => Err("params.remove_firewall must be a boolean".into()),
        }
    }

    /// Reads the requested cleanup from the journaled `node.remove` receipt output.
    #[must_use]
    pub fn from_result(result: &orbit_proto::ActionResult) -> Self {
        if result.output["remove_firewall"].as_bool() == Some(true) {
            Self::Remove
        } else {
            Self::Keep
        }
    }
}

/// What the transient removal unit needs after the `node.remove` receipt is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// The agent's systemd unit (`ORBIT_AGENT_UNIT`).
    pub unit: String,
    /// The unit file (`/etc/systemd/system/<unit>`).
    pub unit_file: PathBuf,
    /// The unit that loads the firewall before the network starts ([`super::firewall::boot`]). It goes in any case, also
    /// when the firewall tables stay.
    pub boot_unit: String,
    /// Its unit file.
    pub boot_unit_file: PathBuf,
    /// The unit of the Remote Control Terminal ([`rex::UNIT`]). It goes once the relay in front of it is gone with the
    /// agent. The state folders of its accounts stay.
    pub rex_unit: String,
    /// Its unit file.
    pub rex_unit_file: PathBuf,
    /// The agent environment file (`/etc/<prefix>/agent.env`).
    pub env_file: PathBuf,
    /// The node's NATS credentials file (`ORBIT_NATS_CREDENTIALS`).
    pub nats_credentials: PathBuf,
    /// The `/etc/<prefix>` folder, removed only when empty.
    pub etc_dir: PathBuf,
    /// The agent's state folder (`/var/lib/<prefix>/agent`), holding `seal.key` and `journal/`.
    pub state: PathBuf,
    /// The results journal folder (`ORBIT_AGENT_JOURNAL`, usually `<state>/journal`).
    pub journal: PathBuf,
    /// The `/var/lib/<prefix>` folder, removed only when empty.
    pub lib_dir: PathBuf,
    /// The agent's `inet` nftables tables to delete once it has stopped, if any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub firewall_tables: Vec<String>,
}

impl Plan {
    /// Builds the removal plan for this agent's configured prefix, unit, and state paths.
    pub fn from_context(ctx: &Context, firewall: FirewallCleanup) -> Result<Self, String> {
        if !valid_unit_name(&ctx.agent_unit) {
            return Err(format!("invalid agent unit name: {}", ctx.agent_unit));
        }
        let etc_dir = PathBuf::from(ctx.roles.etc());
        let state = PathBuf::from(&ctx.roles.state);
        Ok(Self {
            unit: ctx.agent_unit.clone(),
            unit_file: PathBuf::from("/etc/systemd/system").join(&ctx.agent_unit),
            boot_unit: super::firewall::boot::unit(&ctx.roles.prefix),
            boot_unit_file: super::firewall::boot::file(&ctx.roles.prefix),
            rex_unit: rex::UNIT.into(),
            rex_unit_file: rex::unit_file(),
            env_file: etc_dir.join("agent.env"),
            nats_credentials: ctx.nats_credentials.clone(),
            etc_dir,
            state,
            journal: ctx.journal_dir.clone(),
            lib_dir: PathBuf::from(ctx.roles.lib()),
            firewall_tables: match firewall {
                FirewallCleanup::Keep => Vec::new(),
                FirewallCleanup::Remove => super::firewall::tables(&ctx.roles.prefix).into(),
            },
        })
    }
}

/// Whether `unit` is a plain systemd unit name with no path traversal.
pub fn valid_unit_name(unit: &str) -> bool {
    !unit.is_empty()
        && !unit.starts_with('.')
        && !unit.starts_with('-')
        && !unit.contains('/')
        && !unit.contains('\0')
}

/// Where [`stop_self`] writes the transient removal plan inside the agent's state folder.
pub fn plan_path(state: &Path) -> PathBuf {
    state.join("node-remove-plan.json")
}

/// Validates that the node can leave the fleet without touching the agent's state folder.
/// The actual stop and cleanup happen in [`stop_self`] after the receipt is stored.
pub fn node_remove(ctx: &Context, params: &Value) -> Result<Value, String> {
    let firewall = FirewallCleanup::from_params(params)?;
    Plan::from_context(ctx, firewall)?;
    let systemd = under_systemd();
    if systemd && swap_active(ctx) {
        return Err("node.busy: an agent update is in progress".into());
    }
    Ok(json!({
        "systemd": systemd,
        "unit": ctx.agent_unit,
        "stopping": systemd,
        "remove_firewall": firewall == FirewallCleanup::Remove,
    }))
}

fn swap_active(ctx: &Context) -> bool {
    let swap_unit = tools::install_node(ctx).swap_unit;
    quiet("systemctl", &["is-active", "--quiet", "--", &swap_unit])
}

/// The host boundary for stopping the agent unit and reloading systemd. Tests use a fake.
pub trait Host {
    /// Stops `unit` (`systemctl stop -- <unit>`). Returns whether the command succeeded.
    fn stop(&mut self, unit: &str) -> bool;
    /// Whether `unit` is still active or transitioning (`ActiveState` other than `inactive` or `failed`).
    fn is_active(&mut self, unit: &str) -> bool;
    /// Waits before another try to stop Rex.
    fn pause(&mut self);
    /// Disables `unit` (`systemctl disable -- <unit>`). Returns whether the command succeeded.
    fn disable(&mut self, unit: &str) -> bool;
    /// Reloads systemd (`systemctl daemon-reload`). Returns whether the command succeeded.
    fn daemon_reload(&mut self) -> bool;
    /// Clears any failed state on `unit` (`systemctl reset-failed -- <unit>`).
    fn reset_failed(&mut self, unit: &str);
    /// Deletes the `inet` nftables table `table` when present, leaving all other tables intact.
    fn remove_firewall_table(&mut self, table: &str) -> Result<(), String>;
}

struct System;

fn quiet(program: &str, args: &[&str]) -> bool {
    let mut command = BoundedCommand::new(program, COMMAND_LIMIT);
    command.args(args).discard_stdout().discard_stderr();
    command.run().is_ok_and(|out| out.success())
}

impl Host for System {
    fn stop(&mut self, unit: &str) -> bool {
        quiet("systemctl", &["stop", "--", unit])
    }

    fn is_active(&mut self, unit: &str) -> bool {
        let mut command = BoundedCommand::new("systemctl", COMMAND_LIMIT);
        command
            .args(["show", "--property=ActiveState", "--value", "--", unit])
            .discard_stderr()
            .stdout_limit(4096);
        let Ok(out) = command.run() else {
            // Fail safe: if systemd cannot be queried, assume the agent may still be running.
            return true;
        };
        if !out.status.success() {
            return true;
        }
        let state = String::from_utf8_lossy(&out.stdout);
        !matches!(state.trim(), "inactive" | "failed")
    }

    fn pause(&mut self) {
        std::thread::sleep(REX_STOP_RETRY);
    }

    fn disable(&mut self, unit: &str) -> bool {
        quiet("systemctl", &["disable", "--", unit])
    }

    fn daemon_reload(&mut self) -> bool {
        quiet("systemctl", &["daemon-reload"])
    }

    fn reset_failed(&mut self, unit: &str) {
        let _ = quiet("systemctl", &["reset-failed", "--", unit]);
    }

    fn remove_firewall_table(&mut self, table: &str) -> Result<(), String> {
        use orbit_firewall::store::Netfilter as _;
        let live = orbit_firewall::kernel::NodeNetfilter
            .read(table)
            .map_err(|err| err.to_string())?;
        if !live.present {
            return Ok(());
        }
        orbit_firewall::kernel::NodeNetfilter
            .remove(table)
            .map_err(|err| err.to_string())
    }
}

/// Runs after the `node.remove` receipt is stored and acknowledged. Outside systemd (local runs)
/// it keeps both the agent and its state intact.
pub fn stop_self(ctx: &Context, firewall: FirewallCleanup) {
    stop_self_with(ctx, firewall, under_systemd(), launch_transient);
}

fn stop_self_with(
    ctx: &Context,
    firewall: FirewallCleanup,
    systemd: bool,
    launch: impl FnOnce(&str, &str, &Path) -> io::Result<bool>,
) {
    if !systemd {
        tracing::info!("node removed; not running under systemd, so the agent keeps running");
        return;
    }
    let plan = match Plan::from_context(ctx, firewall) {
        Ok(plan) => plan,
        Err(err) => {
            tracing::error!(%err, "cannot build node removal plan; keeping agent state intact");
            return;
        }
    };
    let path = plan_path(&plan.state);
    let body = match serde_json::to_vec(&plan) {
        Ok(body) => body,
        Err(err) => {
            tracing::error!(%err, "cannot encode node removal plan; keeping agent state intact");
            return;
        }
    };
    if let Err(err) = orbit_agent_tools::write_file(&path, &body, 0o600) {
        tracing::error!(%err, path = %path.display(), "cannot write node removal plan; keeping agent state intact");
        return;
    }
    let remove_unit = format!("{}-agent-remove", ctx.roles.prefix);
    tracing::info!(
        unit = %plan.unit,
        remove_unit = %remove_unit,
        "node removed; starting transient removal unit"
    );
    match launch(&remove_unit, &ctx.roles.agent.path, &path) {
        Ok(true) => {}
        Ok(false) => {
            let _ = remove_file_if_present(&path);
            tracing::error!(
                unit = %plan.unit,
                remove_unit = %remove_unit,
                "transient removal unit did not start; keeping agent state intact"
            );
        }
        Err(err) => {
            let _ = remove_file_if_present(&path);
            tracing::error!(
                %err,
                unit = %plan.unit,
                remove_unit = %remove_unit,
                "could not start transient removal unit; keeping agent state intact"
            );
        }
    }
}

fn launch_transient(remove_unit: &str, binary: &str, plan_file: &Path) -> io::Result<bool> {
    // A previous failed transient unit stays loaded until reset; clear it so retries start cleanly.
    quiet(
        "systemctl",
        &["reset-failed", "--", &format!("{remove_unit}.service")],
    );
    // systemd starts the finish step in its own unit, outside this process group: `systemd-run` returns once it started.
    let mut command = BoundedCommand::new("systemd-run", COMMAND_LIMIT);
    command
        .arg(format!("--unit={remove_unit}"))
        .args([
            "--collect",
            "--quiet",
            "--property=Type=exec",
            "--property=CollectMode=inactive-or-failed",
        ])
        .arg(binary)
        .arg(FINISH_ARG)
        .arg(plan_file)
        .discard_stdout()
        .discard_stderr();
    match command.run() {
        Ok(out) => Ok(out.success()),
        Err(orbit_command::Error::Spawn(err) | orbit_command::Error::Wait(err)) => Err(err),
        Err(err) => Err(io::Error::other(format!("systemd-run {err}"))),
    }
}

/// Entry point of `orbit-agent node-remove-finish <plan>` in its transient unit.
pub fn finish_main(plan_file: &Path) -> ExitCode {
    let bytes = match fs::read(plan_file) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::error!(%err, path = %plan_file.display(), "could not read node removal plan");
            return ExitCode::FAILURE;
        }
    };
    let plan: Plan = match serde_json::from_slice(&bytes) {
        Ok(plan) => plan,
        Err(err) => {
            tracing::error!(%err, path = %plan_file.display(), "invalid node removal plan");
            return ExitCode::FAILURE;
        }
    };
    match finish(&plan, plan_file, &mut System) {
        Ok(()) => {
            tracing::info!(unit = %plan.unit, "node removal finished");
            ExitCode::SUCCESS
        }
        Err(err) => {
            tracing::error!(unit = %plan.unit, %err, "node removal failed");
            ExitCode::FAILURE
        }
    }
}

/// Stops the agent unit and verifies it is inactive before deleting the unit file, config,
/// credentials, and state folder (`seal.key` and `journal/`).
///
/// If stopping fails or the unit remains active, only `plan_file` is deleted and all agent state
/// stays intact so the running agent remains consistent and retryable. If Rex does not stop, nothing is deleted at all:
/// `plan_file` is what a retry needs.
pub fn finish(plan: &Plan, plan_file: &Path, host: &mut impl Host) -> Result<(), String> {
    if !valid_unit_name(&plan.unit) {
        let _ = remove_file_if_present(plan_file);
        return Err(format!("invalid agent unit name: {}", plan.unit));
    }
    if !host.stop(&plan.unit) {
        let _ = remove_file_if_present(plan_file);
        return Err(format!(
            "could not stop {}; agent state kept intact",
            plan.unit
        ));
    }
    if host.is_active(&plan.unit) {
        let _ = remove_file_if_present(plan_file);
        return Err(format!(
            "{} is still active after stop; agent state kept intact",
            plan.unit
        ));
    }

    let has_rex = plan.rex_unit_file.exists();
    if has_rex && !stop_rex(&plan.rex_unit, host) {
        return Err(format!(
            "{} is still active; nothing was deleted. Finish with: orbit-agent {FINISH_ARG} {}",
            plan.rex_unit,
            plan_file.display()
        ));
    }

    let mut errors = Vec::new();
    let has_boot_unit = plan.boot_unit_file.exists();
    if has_boot_unit && !host.stop(&plan.boot_unit) {
        errors.push(format!("stop {}", plan.boot_unit));
    }
    let others = [
        (has_boot_unit, &plan.boot_unit, &plan.boot_unit_file),
        (has_rex, &plan.rex_unit, &plan.rex_unit_file),
    ];
    let others = others.into_iter().filter(|(present, ..)| *present);
    for (_, unit, file) in others.clone() {
        if !host.disable(unit) {
            errors.push(format!("disable {unit}"));
        }
        if let Err(err) = remove_file_if_present(file) {
            errors.push(format!("remove {}: {err}", file.display()));
        }
    }
    if plan.unit_file.exists() && !host.disable(&plan.unit) {
        errors.push(format!("disable {}", plan.unit));
    }
    if let Err(err) = remove_file_if_present(&plan.unit_file) {
        errors.push(format!("remove {}: {err}", plan.unit_file.display()));
    }
    if !host.daemon_reload() {
        errors.push("systemctl daemon-reload".into());
    }
    host.reset_failed(&plan.unit);
    for (_, unit, _) in others {
        host.reset_failed(unit);
    }
    for table in &plan.firewall_tables {
        if let Err(err) = host.remove_firewall_table(table) {
            errors.push(format!("remove firewall table {table}: {err}"));
        }
    }

    for path in [&plan.env_file, &plan.nats_credentials] {
        if let Err(err) = remove_file_if_present(path) {
            errors.push(format!("remove {}: {err}", path.display()));
        }
    }
    let _ = remove_file_if_present(plan_file);
    if let Err(err) = remove_dir_all_if_present(&plan.state) {
        errors.push(format!("remove {}: {err}", plan.state.display()));
    }
    if plan.journal != plan.state
        && !plan.journal.starts_with(&plan.state)
        && let Err(err) = remove_dir_all_if_present(&plan.journal)
    {
        errors.push(format!("remove {}: {err}", plan.journal.display()));
    }
    // Remove prefix parent folders only when empty, so other role data or files stay.
    let _ = fs::remove_dir(&plan.etc_dir);
    let _ = fs::remove_dir(&plan.lib_dir);

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Stops Rex, and answers whether systemd says so. What the stop command itself answers does not count: it can fail with
/// Rex running, and time out with Rex about to end.
fn stop_rex(unit: &str, host: &mut impl Host) -> bool {
    for attempt in 1..=REX_STOP_TRIES {
        host.stop(unit);
        if !host.is_active(unit) {
            return true;
        }
        if attempt < REX_STOP_TRIES {
            host.pause();
        }
    }
    false
}

fn remove_file_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn remove_dir_all_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials;
    use crate::executor::journal::Journal;
    use orbit_proto::{ActionRequest, ActionResult, Order, action};
    use uuid::Uuid;

    struct Fixture {
        root: tempfile::TempDir,
        plan: Plan,
        plan_file: PathBuf,
        seal_path: PathBuf,
    }

    impl Fixture {
        /// Builds a half-set-up node fixture: seal key, failed `node.setup` journal record,
        /// locks, agent config, NATS credentials, and systemd unit file.
        fn failed_setup_node() -> Self {
            let root = tempfile::tempdir().unwrap();
            let etc_dir = root.path().join("etc/orbit");
            let lib_dir = root.path().join("var/lib/orbit");
            let state = lib_dir.join("agent");
            let journal_dir = state.join("journal");
            let unit_dir = root.path().join("etc/systemd/system");
            fs::create_dir_all(&etc_dir).unwrap();
            fs::create_dir_all(&unit_dir).unwrap();

            let seal_path = credentials::seal_key_path(&state.to_string_lossy());
            credentials::seal_key(&seal_path).unwrap();
            let journal = Journal::open(&journal_dir).unwrap();
            journal
                .put(
                    "setup-op.0",
                    action::NODE_SETUP,
                    &ActionResult::failure(Uuid::nil(), "gnupg: apt-get install failed"),
                )
                .unwrap();
            fs::write(state.join("heartbeat.json"), b"{}").unwrap();
            fs::write(state.join("roles.lock"), b"").unwrap();
            fs::write(state.join("sshd.lock"), b"").unwrap();

            let unit = "orbit-agent.service".to_owned();
            let unit_file = unit_dir.join(&unit);
            let env_file = etc_dir.join("agent.env");
            let nats_credentials = etc_dir.join("nats.nkey");
            fs::write(&unit_file, b"[Unit]\n").unwrap();
            fs::write(&env_file, b"ORBIT_NODE=n1\n").unwrap();
            fs::write(&nats_credentials, b"SUFAKE\n").unwrap();

            let plan_file = plan_path(&state);
            let boot_unit = super::super::firewall::boot::unit("orbit");
            let plan = Plan {
                unit,
                unit_file,
                boot_unit_file: unit_dir.join(&boot_unit),
                boot_unit,
                rex_unit_file: unit_dir.join(rex::UNIT),
                rex_unit: rex::UNIT.into(),
                env_file,
                nats_credentials,
                etc_dir,
                state,
                journal: journal_dir,
                lib_dir,
                firewall_tables: Vec::new(),
            };
            orbit_agent_tools::write_file(&plan_file, &serde_json::to_vec(&plan).unwrap(), 0o600)
                .unwrap();

            Self {
                root,
                plan,
                plan_file,
                seal_path,
            }
        }
    }

    struct FakeHost {
        stop_ok: bool,
        still_active: bool,
        disable_ok: bool,
        reload_ok: bool,
        calls: Vec<String>,
        /// Paths that must still exist when `stop` and `is_active` run.
        must_exist_while_running: Vec<PathBuf>,
        /// Rex runs, and this many of the next stops of it fail.
        rex_active: bool,
        rex_stops_fail: usize,
    }

    impl FakeHost {
        fn healthy(must_exist_while_running: Vec<PathBuf>) -> Self {
            Self {
                stop_ok: true,
                still_active: false,
                disable_ok: true,
                reload_ok: true,
                calls: Vec::new(),
                must_exist_while_running,
                rex_active: false,
                rex_stops_fail: 0,
            }
        }

        fn assert_state_intact(&self, phase: &str) {
            for path in &self.must_exist_while_running {
                assert!(
                    path.exists(),
                    "{} was deleted before {phase} finished",
                    path.display()
                );
            }
        }
    }

    impl Host for FakeHost {
        fn stop(&mut self, unit: &str) -> bool {
            self.assert_state_intact("stop");
            self.calls.push(format!("stop {unit}"));
            if unit == rex::UNIT {
                if self.rex_stops_fail > 0 {
                    self.rex_stops_fail -= 1;
                    return false;
                }
                self.rex_active = false;
            }
            self.stop_ok
        }

        fn is_active(&mut self, unit: &str) -> bool {
            self.assert_state_intact("is_active");
            self.calls.push(format!("is_active {unit}"));
            if unit == rex::UNIT {
                return self.rex_active;
            }
            self.still_active
        }

        fn pause(&mut self) {
            self.calls.push("pause".into());
        }

        fn disable(&mut self, unit: &str) -> bool {
            self.calls.push(format!("disable {unit}"));
            self.disable_ok
        }

        fn daemon_reload(&mut self) -> bool {
            self.calls.push("daemon-reload".into());
            self.reload_ok
        }

        fn reset_failed(&mut self, unit: &str) {
            self.calls.push(format!("reset-failed {unit}"));
        }

        fn remove_firewall_table(&mut self, table: &str) -> Result<(), String> {
            self.calls.push(format!("remove-firewall {table}"));
            Ok(())
        }
    }

    #[test]
    fn node_remove_keeps_state_intact_until_receipt_is_journaled() {
        let mut ctx = crate::executor::tests::ctx();
        let state_dir = PathBuf::from(&ctx.roles.state);
        let seal_path = credentials::seal_key_path(&ctx.roles.state);
        let seal = credentials::seal_key(&seal_path).unwrap();
        let journal = Journal::open(&ctx.journal_dir).unwrap();
        // Record a failed node.setup from an earlier node:add.
        journal
            .put(
                "add-op.0",
                action::NODE_SETUP,
                &ActionResult::failure(Uuid::nil(), "node.setup: gnupg failed"),
            )
            .unwrap();
        ctx.agent_unit = "orbit-agent.service".into();

        // Dispatch node.remove: must answer ok without deleting seal.key or journal/.
        let req = ActionRequest {
            id: Uuid::new_v4(),
            kind: action::NODE_REMOVE.into(),
            params: json!({}),
        };
        let res = crate::executor::dispatch(&ctx, &req);
        assert!(res.ok, "{res:?}");
        assert!(
            seal_path.exists(),
            "seal.key must survive node.remove action"
        );
        assert!(
            ctx.journal_dir.exists(),
            "journal dir must survive node.remove action"
        );

        // The bus can still journal the node.remove receipt and open later sealed orders.
        journal
            .put("remove-op.0", action::NODE_REMOVE, &res)
            .unwrap();
        assert_eq!(
            journal
                .get("remove-op.0")
                .unwrap()
                .and_then(|entry| entry.result),
            Some(res)
        );
        let follow_up = Order::sealed(
            "ping-op.0".into(),
            action::PING.into(),
            &ctx.node,
            &json!({}),
            chrono::Utc::now() + chrono::Duration::minutes(1),
            &seal.public(),
        )
        .unwrap();
        assert_eq!(follow_up.open(&ctx.node, &seal).unwrap(), json!({}));

        let _ = fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn finish_stops_agent_before_deleting_state_on_failed_setup_node() {
        let f = Fixture::failed_setup_node();
        let mut host = FakeHost::healthy(vec![
            f.seal_path.clone(),
            f.plan.journal.clone(),
            f.plan.env_file.clone(),
            f.plan.nats_credentials.clone(),
            f.plan.unit_file.clone(),
        ]);

        finish(&f.plan, &f.plan_file, &mut host).unwrap();

        assert_eq!(
            host.calls,
            [
                "stop orbit-agent.service",
                "is_active orbit-agent.service",
                "disable orbit-agent.service",
                "daemon-reload",
                "reset-failed orbit-agent.service",
            ]
        );
        assert!(!f.plan.unit_file.exists());
        assert!(!f.plan.env_file.exists());
        assert!(!f.plan.nats_credentials.exists());
        assert!(!f.plan.state.exists());
        assert!(!f.plan.journal.exists());
        assert!(!f.plan.etc_dir.exists());
        assert!(!f.plan.lib_dir.exists());
    }

    #[test]
    fn finish_keeps_agent_state_intact_and_retryable_when_stop_fails() {
        let f = Fixture::failed_setup_node();
        let mut host = FakeHost {
            stop_ok: false,
            ..FakeHost::healthy(vec![f.seal_path.clone(), f.plan.journal.clone()])
        };

        let err = finish(&f.plan, &f.plan_file, &mut host).unwrap_err();
        assert!(err.contains("could not stop"), "{err}");
        assert_eq!(host.calls, ["stop orbit-agent.service"]);
        assert!(
            !f.plan_file.exists(),
            "stale plan file is cleaned up on stop failure"
        );
        assert!(f.seal_path.exists(), "seal.key stays intact");
        assert!(f.plan.journal.exists(), "journal stays intact");
        assert!(f.plan.unit_file.exists(), "unit file stays intact");
        assert!(f.plan.env_file.exists(), "agent.env stays intact");
        assert!(f.plan.nats_credentials.exists(), "nats.nkey stays intact");

        // The still-running agent can still journal new results and open sealed orders.
        let seal = credentials::seal_key(&f.seal_path).unwrap();
        let journal = Journal::open(&f.plan.journal).unwrap();
        assert!(journal.get("setup-op.0").unwrap().is_some());
        journal
            .put(
                "retry-op.0",
                action::PING,
                &ActionResult::success(Uuid::nil(), json!({"retry": true})),
            )
            .unwrap();
        let order = Order::sealed(
            "retry-op.1".into(),
            action::NODE_REMOVE.into(),
            "n1",
            &json!({}),
            chrono::Utc::now() + chrono::Duration::minutes(1),
            &seal.public(),
        )
        .unwrap();
        assert_eq!(order.open("n1", &seal).unwrap(), json!({}));

        // Retrying finish once stop succeeds cleans up everything.
        orbit_agent_tools::write_file(&f.plan_file, &serde_json::to_vec(&f.plan).unwrap(), 0o600)
            .unwrap();
        let mut retry_host = FakeHost::healthy(vec![f.seal_path.clone(), f.plan.journal.clone()]);
        finish(&f.plan, &f.plan_file, &mut retry_host).unwrap();
        assert!(!f.plan.state.exists());
        assert!(!f.plan.unit_file.exists());
    }

    #[test]
    fn finish_refuses_to_delete_state_while_unit_remains_active() {
        let f = Fixture::failed_setup_node();
        let mut host = FakeHost {
            still_active: true,
            ..FakeHost::healthy(vec![f.seal_path.clone(), f.plan.journal.clone()])
        };

        let err = finish(&f.plan, &f.plan_file, &mut host).unwrap_err();
        assert!(err.contains("still active"), "{err}");
        assert_eq!(
            host.calls,
            ["stop orbit-agent.service", "is_active orbit-agent.service"]
        );
        assert!(f.seal_path.exists());
        assert!(f.plan.journal.exists());
        assert!(f.plan.unit_file.exists());
        assert!(f.plan.env_file.exists());
        assert!(f.plan.nats_credentials.exists());
    }

    #[test]
    fn finish_keeps_non_empty_parent_folders_and_removes_custom_journal() {
        let mut f = Fixture::failed_setup_node();
        let custom_journal = f.root.path().join("custom-journal");
        Journal::open(&custom_journal).unwrap();
        f.plan.journal = custom_journal.clone();
        let sibling_etc = f.plan.etc_dir.join("caddy");
        let sibling_lib = f.plan.lib_dir.join("caddy");
        fs::create_dir_all(&sibling_etc).unwrap();
        fs::create_dir_all(&sibling_lib).unwrap();

        let mut host = FakeHost::healthy(vec![f.seal_path.clone(), custom_journal.clone()]);
        finish(&f.plan, &f.plan_file, &mut host).unwrap();

        assert!(!f.plan.state.exists());
        assert!(!custom_journal.exists());
        assert!(sibling_etc.exists(), "unrelated /etc/<prefix> data stays");
        assert!(
            sibling_lib.exists(),
            "unrelated /var/lib/<prefix> data stays"
        );
    }

    #[test]
    fn stop_self_keeps_state_intact_outside_systemd_or_on_launch_failure() {
        let ctx = crate::executor::tests::ctx();
        let state = PathBuf::from(&ctx.roles.state);
        let seal_path = credentials::seal_key_path(&ctx.roles.state);
        credentials::seal_key(&seal_path).unwrap();
        Journal::open(&ctx.journal_dir).unwrap();

        let mut launched = false;
        stop_self_with(&ctx, FirewallCleanup::Keep, false, |_, _, _| {
            launched = true;
            Ok(true)
        });
        assert!(!launched);
        assert!(seal_path.exists());
        assert!(ctx.journal_dir.exists());

        stop_self_with(&ctx, FirewallCleanup::Keep, true, |_, _, _| Ok(false));
        assert!(
            !plan_path(&state).exists(),
            "failed launch cleans up its temporary plan file"
        );
        assert!(seal_path.exists(), "failed launch keeps seal.key");
        assert!(ctx.journal_dir.exists(), "failed launch keeps journal");

        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn finish_deletes_both_firewall_tables_only_when_requested_and_after_stop() {
        let mut ctx = crate::executor::tests::ctx();
        ctx.agent_unit = "orbit-agent.service".into();

        // Default params keep the firewall tables.
        let keep_res = crate::executor::dispatch(
            &ctx,
            &ActionRequest {
                id: Uuid::new_v4(),
                kind: action::NODE_REMOVE.into(),
                params: json!({}),
            },
        );
        assert!(keep_res.ok, "{keep_res:?}");
        assert_eq!(keep_res.output["remove_firewall"], false);
        assert_eq!(
            FirewallCleanup::from_result(&keep_res),
            FirewallCleanup::Keep
        );
        assert_eq!(
            Plan::from_context(&ctx, FirewallCleanup::Keep)
                .unwrap()
                .firewall_tables,
            Vec::<String>::new()
        );

        // `remove_firewall: true` schedules deletion of the policy and the observation table.
        let remove_res = crate::executor::dispatch(
            &ctx,
            &ActionRequest {
                id: Uuid::new_v4(),
                kind: action::NODE_REMOVE.into(),
                params: json!({"remove_firewall": true}),
            },
        );
        assert!(remove_res.ok, "{remove_res:?}");
        assert_eq!(remove_res.output["remove_firewall"], true);
        assert_eq!(
            FirewallCleanup::from_result(&remove_res),
            FirewallCleanup::Remove
        );
        assert_eq!(
            Plan::from_context(&ctx, FirewallCleanup::Remove)
                .unwrap()
                .firewall_tables,
            ["orbit_firewall", "orbit_firewall_observe"]
        );

        // Non-boolean `remove_firewall` is refused.
        let invalid = crate::executor::dispatch(
            &ctx,
            &ActionRequest {
                id: Uuid::new_v4(),
                kind: action::NODE_REMOVE.into(),
                params: json!({"remove_firewall": "yes"}),
            },
        );
        assert!(!invalid.ok);

        // `finish` removes the firewall tables only after confirming the unit is stopped.
        let mut f = Fixture::failed_setup_node();
        f.plan.firewall_tables = super::super::firewall::tables("orbit").into();
        let mut host = FakeHost::healthy(vec![f.seal_path.clone(), f.plan.journal.clone()]);
        finish(&f.plan, &f.plan_file, &mut host).unwrap();
        assert_eq!(
            host.calls,
            [
                "stop orbit-agent.service",
                "is_active orbit-agent.service",
                "disable orbit-agent.service",
                "daemon-reload",
                "reset-failed orbit-agent.service",
                "remove-firewall orbit_firewall",
                "remove-firewall orbit_firewall_observe",
            ]
        );

        // When stopping fails, no firewall table is touched.
        let mut f_fail = Fixture::failed_setup_node();
        f_fail.plan.firewall_tables = super::super::firewall::tables("orbit").into();
        let mut host_fail = FakeHost {
            stop_ok: false,
            ..FakeHost::healthy(vec![f_fail.seal_path.clone()])
        };
        assert!(finish(&f_fail.plan, &f_fail.plan_file, &mut host_fail).is_err());
        assert_eq!(host_fail.calls, ["stop orbit-agent.service"]);

        let _ = fs::remove_dir_all(&ctx.roles.state);
    }

    /// Without its agent and state the unit could only fail at every boot, so it goes also when the tables stay. The unit of
    /// another installation on the node does not.
    #[test]
    fn finish_deletes_the_firewall_boot_unit_also_when_the_tables_stay() {
        let mut ctx = crate::executor::tests::ctx();
        ctx.agent_unit = "orbit-alt-agent.service".into();
        ctx.roles.prefix = "orbit-alt".into();
        for firewall in [FirewallCleanup::Keep, FirewallCleanup::Remove] {
            let plan = Plan::from_context(&ctx, firewall).unwrap();
            assert_eq!(plan.boot_unit, "orbit-alt-agent-firewall.service");
            assert_eq!(
                plan.boot_unit_file,
                Path::new("/etc/systemd/system/orbit-alt-agent-firewall.service")
            );
        }

        let f = Fixture::failed_setup_node();
        assert!(f.plan.firewall_tables.is_empty());
        let other = f
            .plan
            .boot_unit_file
            .with_file_name("orbit-alt-agent-firewall.service");
        for file in [&f.plan.boot_unit_file, &other] {
            fs::write(file, b"[Unit]\n").unwrap();
        }
        let mut host = FakeHost::healthy(vec![f.seal_path.clone()]);
        finish(&f.plan, &f.plan_file, &mut host).unwrap();
        assert_eq!(
            host.calls,
            [
                "stop orbit-agent.service",
                "is_active orbit-agent.service",
                "stop orbit-agent-firewall.service",
                "disable orbit-agent-firewall.service",
                "disable orbit-agent.service",
                "daemon-reload",
                "reset-failed orbit-agent.service",
                "reset-failed orbit-agent-firewall.service",
            ]
        );
        assert!(!f.plan.boot_unit_file.exists() && other.exists());

        // An agent that goes on running keeps it.
        let f = Fixture::failed_setup_node();
        fs::write(&f.plan.boot_unit_file, b"[Unit]\n").unwrap();
        let mut host = FakeHost {
            stop_ok: false,
            ..FakeHost::healthy(Vec::new())
        };
        finish(&f.plan, &f.plan_file, &mut host).unwrap_err();
        assert!(f.plan.boot_unit_file.exists());
    }

    /// Rex is only reachable through the relay in the agent, so it goes after the agent. What its accounts kept stays, and
    /// so do the units of the Rex package.
    #[test]
    fn finish_removes_the_terminals_unit_after_the_agent_and_keeps_its_state() {
        let mut ctx = crate::executor::tests::ctx();
        ctx.agent_unit = "orbit-agent.service".into();
        let plan = Plan::from_context(&ctx, FirewallCleanup::Keep).unwrap();
        assert_eq!(plan.rex_unit, "orbit-rex.service");
        assert_eq!(
            plan.rex_unit_file,
            Path::new("/etc/systemd/system/orbit-rex.service")
        );

        let f = Fixture::failed_setup_node();
        let theirs = ["rex.service", "rex.socket", "rex-login-server.service"]
            .map(|unit| f.plan.rex_unit_file.with_file_name(unit));
        for file in theirs.iter().chain([&f.plan.rex_unit_file]) {
            fs::write(file, b"[Unit]\n").unwrap();
        }
        let sessions = f.root.path().join("var/lib/orbit-rex/orbit/sessions");
        fs::create_dir_all(sessions.parent().unwrap()).unwrap();
        fs::write(&sessions, b"kept").unwrap();
        let mut host = FakeHost {
            rex_active: true,
            ..FakeHost::healthy(vec![f.seal_path.clone(), f.plan.rex_unit_file.clone()])
        };
        finish(&f.plan, &f.plan_file, &mut host).unwrap();
        assert_eq!(
            host.calls,
            [
                "stop orbit-agent.service",
                "is_active orbit-agent.service",
                "stop orbit-rex.service",
                "is_active orbit-rex.service",
                "disable orbit-rex.service",
                "disable orbit-agent.service",
                "daemon-reload",
                "reset-failed orbit-agent.service",
                "reset-failed orbit-rex.service",
            ]
        );
        assert!(!f.plan.rex_unit_file.exists() && !f.plan.state.exists());
        assert!(theirs.iter().all(|unit| unit.exists()));
        assert_eq!(fs::read(&sessions).unwrap(), b"kept");

        // The agent goes on running, and its Terminal with it.
        let f = Fixture::failed_setup_node();
        fs::write(&f.plan.rex_unit_file, b"[Unit]\n").unwrap();
        let mut host = FakeHost {
            still_active: true,
            ..FakeHost::healthy(vec![f.plan.rex_unit_file.clone()])
        };
        finish(&f.plan, &f.plan_file, &mut host).unwrap_err();
        assert!(f.plan.rex_unit_file.exists());
        assert!(!host.calls.iter().any(|call| call.contains("rex")));
    }

    /// Nothing but the unit's name leads to a Rex that still runs, so the unit and the plan outlive a failed stop.
    #[test]
    fn finish_keeps_everything_for_a_retry_while_the_terminals_unit_is_active() {
        let mut f = Fixture::failed_setup_node();
        f.plan.firewall_tables = vec!["orbit_firewall".into()];
        fs::write(&f.plan_file, serde_json::to_vec(&f.plan).unwrap()).unwrap();
        let theirs = f.plan.rex_unit_file.with_file_name("rex.service");
        for file in [&theirs, &f.plan.rex_unit_file, &f.plan.boot_unit_file] {
            fs::write(file, b"[Unit]\n").unwrap();
        }
        let sessions = f.root.path().join("var/lib/orbit-rex/orbit/sessions");
        fs::create_dir_all(sessions.parent().unwrap()).unwrap();
        fs::write(&sessions, b"kept").unwrap();
        let kept = vec![
            f.plan.rex_unit_file.clone(),
            f.plan.boot_unit_file.clone(),
            f.plan.unit_file.clone(),
            f.plan.env_file.clone(),
            f.plan.nats_credentials.clone(),
            f.plan.journal.clone(),
            f.seal_path.clone(),
            f.plan_file.clone(),
        ];
        let running = |rex_stops_fail| FakeHost {
            rex_active: true,
            rex_stops_fail,
            ..FakeHost::healthy(kept.clone())
        };

        let mut host = running(REX_STOP_TRIES);
        let error = finish(&f.plan, &f.plan_file, &mut host).unwrap_err();
        assert!(
            error.contains("orbit-rex.service is still active")
                && error.contains(&f.plan_file.display().to_string()),
            "{error}"
        );
        host.assert_state_intact("the failed removal");
        let agent = ["stop orbit-agent.service", "is_active orbit-agent.service"];
        let stop = ["stop orbit-rex.service", "is_active orbit-rex.service"];
        let tried = [&agent[..], &stop, &["pause"], &stop, &["pause"], &stop].concat();
        assert_eq!(host.calls, tried);

        // The plan on the disk is all that the same command needs. This time one stop fails.
        let plan: Plan = serde_json::from_slice(&fs::read(&f.plan_file).unwrap()).unwrap();
        let mut host = running(1);
        finish(&plan, &f.plan_file, &mut host).unwrap();
        assert!(!host.rex_active);
        let rest = [
            "stop orbit-agent-firewall.service",
            "disable orbit-agent-firewall.service",
            "disable orbit-rex.service",
            "disable orbit-agent.service",
            "daemon-reload",
            "reset-failed orbit-agent.service",
            "reset-failed orbit-agent-firewall.service",
            "reset-failed orbit-rex.service",
            "remove-firewall orbit_firewall",
        ];
        assert_eq!(
            host.calls,
            [&agent[..], &stop, &["pause"], &stop, &rest].concat()
        );
        assert!(kept.iter().all(|path| !path.exists()));
        assert!(theirs.exists());
        assert_eq!(fs::read(&sessions).unwrap(), b"kept");
    }

    #[test]
    fn rejects_invalid_unit_names() {
        for bad in ["", "../evil.service", "-flag.service", "a/b.service"] {
            assert!(!valid_unit_name(bad), "{bad:?}");
        }
        assert!(valid_unit_name("orbit-agent.service"));
        assert!(valid_unit_name("orbit-alt-agent.service"));
    }
}
