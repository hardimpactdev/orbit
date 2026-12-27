//! An admitted maintenance operation owns one stopped disk and at most
//! one running VM. Keep its UUIDs beyond the lifetime of the order worker.
//! The Hub releases the pool only after a fenced inventory readback.

use chrono::{DateTime, Utc};
use orbit_agent::provider_cli::Target;
use orbit_agent_tools::agent_install::{
    runtime::{APP_BUNDLE_AGENT, APP_BUNDLE_NAME},
    write_json,
};
use orbit_proto::{
    ActionError, ActionRequest, ActionResult, action,
    provider_cli::ApprovedSet,
    provider_template::{Inspect, Inspection, Receipt, Refresh},
    role_settings::MAX_CONCURRENT_VMS_LIMIT,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs, io,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use uuid::Uuid;

use super::super::{
    names::{PROVIDER_PREFIX, is_converge_clone, is_ephemeral_clone, orbit_clone_instance},
    parse::{parse_list, unique_identity},
};
use super::{
    CONN_READY_SECS, CONN_RESTART_SCRIPT, CmdOutput, ConnState, DELIVERY_TIMEOUT,
    GUEST_CONN_LAUNCH_AGENT, GUEST_CONN_LEGACY_LAUNCH_AGENT, GUEST_CONN_STATE, GUEST_MODEL_ENV,
    GuestFile, Host, INSTALL_FILES, VmEntry, VmpalCommand, checked, guest_command,
    guest_environment, isolate, list, proxy_environment, restart_conn, start_vm, stop_vm,
    stopped_identity, validate_template_name, verified,
};
use crate::cli::{ProviderFailure, ProviderPhase};
use crate::journal::Journal;
use crate::macos::providers::template::PROVIDER_CLIS;

const PENDING: &str = "provider-template.pending";
const REFUSED: &str = "template authorization or inventory mismatch";
const CLEANUP: &str = "template cleanup unconfirmed";
const UNLISTED: &str = "template inventory unavailable";
const BUSY: &str = "Mac is busy";
const RESERVED: &str = "Mac has reserved task VMs";
/// How long an inspection waits for a just deleted task VM to leave VMPal's list. Well inside the
/// 30 seconds the Hub gives the inspection.
const INSPECT_WAIT: Duration = Duration::from_secs(5);
type Check<T> = Result<T, &'static str>;

pub(in crate::macos) struct Worker<'a> {
    pub host: &'a dyn Host,
    pub owner: u32,
    pub state: &'a Path,
    pub node: &'a str,
    pub order: &'a str,
    pub expires_at: DateTime<Utc>,
    pub cancel: &'a AtomicBool,
}

pub(in crate::macos) fn allow_task(state: &Path) -> Result<(), ActionError> {
    if !matches!(state.join(PENDING).try_exists(), Ok(false)) {
        return Err(ActionError::coded("node.busy", CLEANUP));
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct Run {
    refresh: Refresh,
    work: Option<Uuid>,
    verify: Option<Uuid>,
    /// The clone that may hold the agent app. Saved before the first byte is copied.
    delivery: Option<Uuid>,
    owner: u32,
    stage: Stage,
}

#[derive(Serialize, Deserialize, PartialEq)]
enum Stage {
    Preparing,
    VerifiedUnchanged,
    Promoting,
}

impl Run {
    fn name(&self, role: &str) -> String {
        format!(
            "{PROVIDER_PREFIX}{role}-{}",
            self.refresh.request.operation_id.simple()
        )
    }

    fn source(&self) -> &str {
        &self.refresh.request.target.name
    }

    /// The archive and the folder of the agent app in a clone's home. The names follow from the
    /// operation, so a restarted worker finds them too.
    fn delivery_paths(&self) -> [String; 2] {
        let id = self.refresh.request.operation_id.simple();
        ["archive", "app"].map(|part| format!("orbit-provider-{part}-{id}"))
    }

    fn save(&self, state: &Path) -> Check<()> {
        write_json(&state.join(PENDING), self).map_err(|_| CLEANUP)
    }
}

fn absent(vms: &[VmEntry], name: &str) -> bool {
    !vms.iter().any(|vm| vm.name.eq_ignore_ascii_case(name))
}

fn missing(vms: &[VmEntry], id: Uuid) -> bool {
    !vms.iter()
        .any(|vm| vm.id.as_deref().and_then(|s| s.parse().ok()) == Some(id))
}

impl Worker<'_> {
    fn live(&self) -> Check<()> {
        if self.cancel.load(Ordering::Acquire) || Utc::now() >= self.expires_at {
            return Err("template order cancelled or expired");
        }
        Ok(())
    }

    fn inventory(&self) -> Check<Vec<VmEntry>> {
        list(self.host).map_err(|_| UNLISTED)
    }

    fn idle(&self) -> Check<Vec<VmEntry>> {
        self.live()?;
        self.vacant(self.inventory()?)
    }

    /// `vms`, when none of them runs or belongs to a task and no port is reserved.
    fn vacant(&self, vms: Vec<VmEntry>) -> Check<Vec<VmEntry>> {
        if vms.iter().any(|vm| {
            !vm.is_stopped()
                || orbit_clone_instance(&vm.name).is_some()
                || is_converge_clone(&vm.name)
        }) {
            return Err(BUSY);
        }
        if !super::super::Ports::new(self.state)
            .is_empty()
            .unwrap_or(false)
        {
            return Err(RESERVED);
        }
        Ok(vms)
    }

    /// [`Self::idle`] with a list that stops at `deadline`, or once the host is cancelled.
    fn idle_by(&self, deadline: Instant) -> Check<Vec<VmEntry>> {
        self.live()?;
        let listed = self
            .host
            .run_until(&VmpalCommand::List, deadline)
            .ok()
            .filter(|output| output.success)
            .and_then(|output| parse_list(&output.stdout).ok());
        match listed {
            Some(vms) => self.vacant(vms),
            None => {
                self.live()?;
                Err(UNLISTED)
            }
        }
    }

    /// Checks again for up to `wait` while the Mac is busy. No list outlives the order, and one that
    /// is still open when the wait ends leaves the last refusal standing.
    fn idle_within(&self, wait: Duration) -> Check<Vec<VmEntry>> {
        let left = (self.expires_at - Utc::now()).to_std().unwrap_or_default();
        let now = Instant::now();
        let expiry = now + left;
        let deadline = expiry.min(now + wait);
        let mut answer = self.idle_by(expiry);
        while matches!(answer, Err(BUSY | RESERVED)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(250));
            match self.idle_by(deadline) {
                Err(UNLISTED) if Instant::now() >= deadline => break,
                next => answer = next,
            }
        }
        answer
    }

    fn inspect(&self, request: Inspect, wait: Duration) -> Check<Inspection> {
        let target = &request.target;
        if Target::native() != Some(Target::DarwinArm64)
            || target.node != self.node
            || self.node.is_empty()
            || request.operation_id.is_nil()
            || validate_template_name(&target.name).is_err()
            || is_ephemeral_clone(&target.name)
            || target.recipe_revision.trim().is_empty()
            || target.provider_clis().is_none()
            || !(1..=MAX_CONCURRENT_VMS_LIMIT).contains(&target.max_concurrent_vms)
            || allow_task(self.state).is_err()
        {
            return Err(REFUSED);
        }
        let template_id =
            stopped_identity(&self.idle_within(wait)?, &target.name).ok_or(REFUSED)?;
        Ok(Inspection {
            refresh: Refresh {
                request,
                template_id,
            },
            stopped: true,
            running_vms: 0,
        })
    }

    pub(in crate::macos) fn dispatch(
        &self,
        request: ActionRequest,
        resuming: bool,
    ) -> ActionResult {
        let id = request.id;
        let result = self.execute(request, resuming);
        match result {
            Ok(result) => result,
            Err(error) => {
                ActionResult::failure(id, ActionError::coded("provider_template.failed", error))
            }
        }
    }

    fn execute(&self, request: ActionRequest, resuming: bool) -> Check<ActionResult> {
        self.live()?;
        let id = request.id;
        if request.kind == action::PROVIDER_TEMPLATE_INSPECT {
            let inspect: Inspect = serde_json::from_value(request.params).map_err(|_| REFUSED)?;
            if self.order != format!("{}.provider-template.inspect.0", inspect.operation_id) {
                return Err(REFUSED);
            }
            return Ok(ActionResult::success(
                id,
                json!(self.inspect(inspect, INSPECT_WAIT)?),
            ));
        }
        let refresh: Refresh = serde_json::from_value(request.params).map_err(|_| REFUSED)?;
        let op = refresh.request.operation_id;
        let reconcile = request.kind == action::PROVIDER_TEMPLATE_RECONCILE;
        if op.is_nil()
            || refresh.template_id.is_nil()
            || refresh.request.target.node != self.node
            || validate_template_name(&refresh.request.target.name).is_err()
            || is_ephemeral_clone(&refresh.request.target.name)
        {
            return Err(REFUSED);
        }
        if reconcile {
            let step = self
                .order
                .strip_prefix(&format!("{op}.provider-template.reconcile."))
                .ok_or(REFUSED)?;
            if step.len() != 32 || Uuid::parse_str(step).is_err() {
                return Err(REFUSED);
            }
        } else if request.kind != action::PROVIDER_TEMPLATE_REFRESH
            || self.order != format!("{op}.provider-template.refresh.refresh")
        {
            return Err(REFUSED);
        }
        let journal =
            Journal::open(&crate::macos::nats::journal_dir(self.state)).map_err(|_| REFUSED)?;
        let fence = format!("{op}.provider-template.fenced.0");
        let pending = self.state.join(PENDING);
        let saved: Option<Run> = match fs::read(&pending) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes).map_err(|_| CLEANUP)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            _ => return Err(CLEANUP),
        };
        let fenced = journal.get(&fence).map_err(|_| CLEANUP)?;
        if !reconcile && !resuming && (saved.is_some() || fenced.is_some()) {
            return Err(REFUSED);
        }
        let saved = match (saved, fenced) {
            (None, Some(entry)) => Some(
                serde_json::from_value(entry.result.ok_or(CLEANUP)?.output).map_err(|_| CLEANUP)?,
            ),
            (saved, _) => saved,
        };
        let mut run = match saved {
            Some(run) if run.refresh == refresh && run.owner == self.owner => run,
            Some(_) => return Err(REFUSED),
            None => Run {
                refresh: refresh.clone(),
                work: None,
                verify: None,
                delivery: None,
                owner: self.owner,
                stage: Stage::Preparing,
            },
        };
        let mut failure = None;
        if !reconcile && !resuming {
            self.authorize(&journal, &run)?;
            run.save(self.state)?;
            failure = self.refresh(&mut run).err();
        }
        // A separate journal key cannot be overwritten by a late delivery's
        // journal.start. It outlives the stream, even after pending is gone.
        // Still attempt cleanup on a storage failure, retaining the hold.
        let fenced = journal
            .put(
                &fence,
                action::PROVIDER_TEMPLATE_RECONCILE,
                &ActionResult::success(id, json!(run)),
            )
            .is_ok();
        self.finish(&run, id, reconcile, fenced, failure)
    }

    fn finish(
        &self,
        run: &Run,
        id: Uuid,
        reconcile: bool,
        fenced: bool,
        failure: Option<&'static str>,
    ) -> Check<ActionResult> {
        let settled = self.settle(run);
        let promoted = settled.as_ref().is_ok_and(|done| *done);
        let clean = fenced
            && settled.is_ok()
            && match fs::remove_file(self.state.join(PENDING)) {
                Ok(()) => true,
                Err(e) => e.kind() == io::ErrorKind::NotFound,
            };
        let running_clones = if clean {
            0
        } else {
            let vms = self.inventory()?;
            vms.iter()
                .filter(|vm| {
                    let id = vm.id.as_deref().and_then(|s| s.parse::<Uuid>().ok());
                    !vm.is_stopped() && id.is_some() && (id == run.work || id == run.verify)
                })
                .count() as u32
        };
        let output = json!(Receipt {
            refresh: run.refresh.clone(),
            verified_and_promoted: promoted,
            cleanup_confirmed: clean,
            running_clones
        });
        if clean && (reconcile || promoted) {
            return Ok(ActionResult::success(id, output));
        }
        let error = if self.cancel.load(Ordering::Acquire) {
            ActionError::coded(orbit_proto::rpc::CANCELLED, "template refresh cancelled")
        } else {
            ActionError::coded(
                "provider_template.failed",
                if clean {
                    failure.unwrap_or("template refresh interrupted")
                } else {
                    CLEANUP
                },
            )
        };
        Ok(ActionResult::failure_with_output(id, error, output))
    }

    fn authorize(&self, journal: &Journal, run: &Run) -> Check<()> {
        let refresh = &run.refresh;
        let op = refresh.request.operation_id;
        let inspection = journal
            .get(&format!("{op}.provider-template.inspect.0"))
            .map_err(|_| REFUSED)?
            .filter(|e| e.kind == action::PROVIDER_TEMPLATE_INSPECT)
            .and_then(|e| e.result)
            .filter(|r| r.ok)
            .ok_or(REFUSED)?;
        if inspection.output
            != json!(Inspection {
                refresh: refresh.clone(),
                stopped: true,
                running_vms: 0
            })
            || self
                .inspect(refresh.request.clone(), Duration::ZERO)?
                .refresh
                != *refresh
        {
            return Err(REFUSED);
        }
        let vms = self.idle()?;
        if ["work", "verify", "previous"]
            .iter()
            .any(|role| !absent(&vms, &run.name(role)))
        {
            return Err(REFUSED);
        }
        Ok(())
    }

    fn refresh(&self, run: &mut Run) -> Check<()> {
        // One archive for both phases, made before any clone exists.
        let app = self.host.agent_archive()?;
        let work = run.name("work");
        let verify = run.name("verify");
        let candidate = self.clone_vm(run, &work, run.source(), run.refresh.template_id)?;
        run.work = Some(candidate);
        run.save(self.state)?;
        let (identity, changed) = self.boot(run, &work, candidate, ProviderPhase::Install, &app)?;
        let proof = self.clone_vm(run, &verify, &work, candidate)?;
        run.verify = Some(proof);
        run.save(self.state)?;
        let (fresh, _) = self.boot(run, &verify, proof, ProviderPhase::Verify, &app)?;
        if fresh == identity {
            return Err("verification inherited Conn identity");
        }
        self.remove(run, &verify, Some(proof))?;
        let vms = self.idle()?;
        if stopped_identity(&vms, run.source()) != Some(run.refresh.template_id)
            || stopped_identity(&vms, &work) != Some(candidate)
            || !absent(&vms, &verify)
            || !missing(&vms, proof)
        {
            return Err(REFUSED);
        }
        // An arbitrary stopped disk with matching binaries has no proof
        // that its proxy files and identity were sealed by this workflow.
        if !changed && verified::read(self.state, run.source(), run.refresh.template_id).is_some() {
            run.stage = Stage::VerifiedUnchanged;
            return Ok(());
        }
        run.stage = Stage::Promoting;
        run.save(self.state)?;
        self.live()?;
        self.rename(run.source(), run.refresh.template_id, &run.name("previous"))?;
        self.live()?;
        self.rename(&work, candidate, run.source())
    }

    fn clone_vm(&self, run: &Run, name: &str, from: &str, source: Uuid) -> Check<Uuid> {
        let before = self.idle()?;
        if stopped_identity(&before, run.source()) != Some(run.refresh.template_id)
            || stopped_identity(&before, from) != Some(source)
            || !absent(&before, name)
        {
            return Err(REFUSED);
        }
        checked(
            self.host,
            &VmpalCommand::Clone {
                template: from.into(),
                clone: name.into(),
            },
        )
        .map_err(|_| "template clone failed")?;
        // A successful clone may appear in inventory a little later. Only
        // bind a new, unambiguous identity. Never adopt a pre-existing VM.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let after = self.inventory()?;
            if !absent(&after, name) {
                let id = stopped_identity(&after, name).ok_or(CLEANUP)?;
                return missing(&before, id).then_some(id).ok_or(REFUSED);
            }
            if Instant::now() >= deadline {
                return Err(CLEANUP);
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn boot(
        &self,
        run: &mut Run,
        name: &str,
        id: Uuid,
        phase: ProviderPhase,
        app: &[u8],
    ) -> Check<(String, bool)> {
        let guest = Bound {
            host: self.host,
            name,
            id,
        };
        checked(&guest, &VmpalCommand::Isolate { name: name.into() })
            .and_then(|_| isolate(&guest, name))
            .map_err(|_| "template isolation failed")?;
        let vms = self.idle()?;
        if stopped_identity(&vms, run.source()) != Some(run.refresh.template_id)
            || stopped_identity(&vms, &run.name("work")) != run.work
            || stopped_identity(&vms, name) != Some(id)
        {
            return Err(REFUSED);
        }
        self.live()?;
        start_vm(self.host, name, &[]).map_err(|_| "template start failed")?;
        self.live()?;
        if phase == ProviderPhase::Install {
            install_proxy(&guest, name)?;
            restart_conn(&guest, name, ConnState::Fresh)
                .map_err(|_| "template Conn restart failed")?;
        }
        let environment = guest_environment(&guest, name, CONN_READY_SECS)
            .map_err(|_| "template Conn unready")?;
        self.live()?;
        run.delivery = Some(id);
        run.save(self.state)?;
        let set = run.refresh.request.target.provider_clis().ok_or(REFUSED)?;
        let changed = run_agent(&guest, name, phase, set, app, &run.delivery_paths())?;
        self.clear_delivery(run, name, id)?;
        run.delivery = None;
        run.save(self.state)?;
        if phase == ProviderPhase::Install {
            checked(
                &guest,
                &guest_command(
                    name,
                    DELIVERY_TIMEOUT,
                    &[
                        "/bin/sh",
                        "-c",
                        CONN_RESTART_SCRIPT,
                        "orbit-guest",
                        GUEST_CONN_LAUNCH_AGENT,
                        GUEST_CONN_LEGACY_LAUNCH_AGENT,
                        GUEST_CONN_STATE,
                        "scrub",
                    ],
                ),
            )
            .map_err(|_| "template identity scrub failed")?;
        }
        stop_vm(&guest, name).map_err(|_| "template stop failed")?;
        if stopped_identity(&self.inventory()?, name) != Some(id) {
            return Err("template VM still running");
        }
        Ok((environment.id, changed))
    }

    fn rename(&self, name: &str, id: Uuid, to: &str) -> Check<()> {
        let before = self.inventory()?;
        if !absent(&before, to) || stopped_identity(&before, name) != Some(id) {
            return Err(CLEANUP);
        }
        // A lost response is ambiguous. Inventory is authoritative.
        let _ = self.host.run(&VmpalCommand::Rename {
            name: name.into(),
            to: to.into(),
        });
        let after = self.inventory()?;
        if !absent(&after, name) || stopped_identity(&after, to) != Some(id) {
            return Err("template rename failed");
        }
        Ok(())
    }

    /// Takes the agent app and its archive out of the running clone `id`. Every stop of a clone that
    /// may hold them comes after this.
    fn clear_delivery(&self, run: &Run, name: &str, id: Uuid) -> Check<()> {
        let guest = Bound {
            host: self.host,
            name,
            id,
        };
        let [archive, folder] = run.delivery_paths();
        let command = guest_command(
            name,
            DELIVERY_TIMEOUT,
            &["/bin/rm", "-rf", "--", &archive, &folder],
        );
        // One lost VMPal call on a busy Mac must not cost the refresh or hide why it failed.
        for _ in 0..2 {
            if checked(&guest, &command).is_ok() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        checked(&guest, &command).map(|_| ()).map_err(|_| CLEANUP)
    }

    fn remove(&self, run: &Run, name: &str, owned: Option<Uuid>) -> Check<()> {
        let vms = self.inventory()?;
        if absent(&vms, name) {
            return owned
                .is_none_or(|id| missing(&vms, id))
                .then_some(())
                .ok_or(CLEANUP);
        }
        let (vm, id) = unique_identity(&vms, name).ok_or(CLEANUP)?;
        if Some(id) != owned {
            return Err(CLEANUP);
        }
        if !vm.is_stopped() {
            // A clone that still holds the app keeps running, and the hold stays for the next readback.
            if run.delivery == Some(id) {
                self.clear_delivery(run, name, id)?;
            }
            let _ = self.host.run(&VmpalCommand::Stop {
                name: name.into(),
                force: true,
            });
        }
        if stopped_identity(&self.inventory()?, name) != Some(id) {
            return Err(CLEANUP);
        }
        let deleted = self
            .host
            .run(&VmpalCommand::DeleteStopped { name: name.into() })
            .is_ok_and(|result| result.success);
        // VMPal can list the old row briefly after deletion. Wait for
        // disappearance only, never issue a second delete by name.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let after = self.inventory()?;
            if absent(&after, name) && missing(&after, id) {
                return Ok(());
            }
            if !deleted || stopped_identity(&after, name) != Some(id) || Instant::now() >= deadline
            {
                return Err(CLEANUP);
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    // Never replay an install or boot. A crash between renames restores
    // the source. After both, the verified disk already owns the name.
    fn settle(&self, run: &Run) -> Check<bool> {
        let work = run.name("work");
        let verify = run.name("verify");
        let previous = run.name("previous");
        let old = run.refresh.template_id;
        let source = run.source();
        let mut promoted = false;
        if run.stage == Stage::Promoting {
            let vms = self.inventory()?;
            let active = stopped_identity(&vms, source);
            if stopped_identity(&vms, &previous) == Some(old) {
                if absent(&vms, source) {
                    self.rename(&previous, old, source)?;
                } else if active == Some(run.work.ok_or(CLEANUP)?) {
                    promoted = true;
                } else {
                    return Err(CLEANUP);
                }
            } else if active != Some(old) {
                return Err(CLEANUP);
            }
        }
        let removed = self.remove(run, &verify, run.verify);
        if !promoted {
            self.remove(run, &work, run.work)?;
        }
        removed?;
        let vms = self.inventory()?;
        if !absent(&vms, &work)
            || !absent(&vms, &verify)
            || (run.stage == Stage::Promoting
                && if promoted {
                    stopped_identity(&vms, source) != run.work
                        || stopped_identity(&vms, &previous) != Some(old)
                } else {
                    stopped_identity(&vms, source) != Some(old)
                })
        {
            return Err(CLEANUP);
        }
        let unchanged =
            run.stage == Stage::VerifiedUnchanged && stopped_identity(&vms, source) == Some(old);
        // New tasks clone this disk from here on, and only while the Hub approves this set. A refresh from before the
        // approved set proves none.
        if (promoted || unchanged)
            && let Some(set) = run.refresh.request.target.provider_clis()
        {
            let disk = if promoted {
                run.work.ok_or(CLEANUP)?
            } else {
                old
            };
            verified::record(self.state, source, disk, set.digest()).map_err(|_| CLEANUP)?;
        }
        Ok(promoted || unchanged)
    }
}

// VMPal addresses by name. Re-bind every guest operation to the recorded
// UUID so a same-name replacement cannot receive files, boot or be stopped.
struct Bound<'a> {
    host: &'a dyn Host,
    name: &'a str,
    id: Uuid,
}
impl Bound<'_> {
    fn check(&self, stopped: bool) -> Result<(), String> {
        let vms = list(self.host)?;
        if unique_identity(&vms, self.name).is_some_and(|(vm, id)| {
            id == self.id
                && if stopped {
                    vm.is_stopped()
                } else {
                    vm.state
                        .as_deref()
                        .is_some_and(|s| s.eq_ignore_ascii_case("running"))
                }
        }) {
            Ok(())
        } else {
            Err(REFUSED.into())
        }
    }
}
impl Host for Bound<'_> {
    fn run(&self, command: &VmpalCommand) -> Result<CmdOutput, String> {
        if !matches!(command, VmpalCommand::List) {
            self.check(!matches!(
                command,
                VmpalCommand::Exec { .. } | VmpalCommand::Stop { .. }
            ))?;
        }
        self.host.run(command)
    }
    fn copy_in(&self, name: &str, path: &str, bytes: &[u8]) -> Result<CmdOutput, String> {
        self.check(false)?;
        self.host.copy_in(name, path, bytes)
    }
}

fn install_proxy(host: &dyn Host, name: &str) -> Check<()> {
    let file = GuestFile::new("proxy");
    let proxy = proxy_environment();
    if !host
        .copy_in(name, file.name(), proxy.as_bytes())
        .is_ok_and(|o| o.success)
    {
        return Err("template proxy copy failed");
    }
    checked(
        host,
        &guest_command(
            name,
            DELIVERY_TIMEOUT,
            &[
                "/bin/sh",
                "-c",
                INSTALL_FILES,
                "orbit-guest",
                file.name(),
                GUEST_MODEL_ENV,
                "",
                ".zshenv",
                "0600",
                &proxy.len().to_string(),
            ],
        ),
    )
    .map_err(|_| "template proxy setup failed")?;
    Ok(())
}

/// Runs the agent from its complete signed app in the clone. The caller removes the delivery.
fn run_agent(
    host: &dyn Host,
    name: &str,
    phase: ProviderPhase,
    set: &ApprovedSet,
    app: &[u8],
    [archive, folder]: &[String; 2],
) -> Check<bool> {
    if !host
        .copy_in(name, archive, app)
        .is_ok_and(|output| output.success)
    {
        return Err("cannot copy the agent app to the guest");
    }
    let step = |command: &[&str], reason| {
        checked(host, &guest_command(name, DELIVERY_TIMEOUT, command)).map_err(|_| reason)
    };
    step(
        &["/usr/bin/ditto", "-x", "-k", archive, folder],
        "cannot unpack the agent app in the guest",
    )?;
    step(
        &[
            "/usr/bin/codesign",
            "--verify",
            "--deep",
            "--strict",
            &format!("{folder}/{APP_BUNDLE_NAME}"),
        ],
        "the agent app failed its signature check in the guest",
    )?;
    let proxy = proxy_environment();
    // The approved set the guest installs. It names public vendor downloads and their digests only.
    let approved = format!(
        "{PROVIDER_CLIS}={}",
        serde_json::to_string(set).map_err(|_| "cannot encode the approved provider CLIs")?
    );
    let agent = format!("./{folder}/{APP_BUNDLE_AGENT}");
    let mut command = vec!["/usr/bin/env"];
    command.extend(proxy.lines());
    command.extend([
        approved.as_str(),
        agent.as_str(),
        "--provider-template-guest",
        match phase {
            ProviderPhase::Install => "install",
            ProviderPhase::Verify => "verify",
        },
    ]);
    let output = host
        .run(&guest_command(name, Duration::from_mins(35), &command))
        .map_err(|_| "the agent did not finish in the guest")?;
    if !output.success {
        return Err(guest_failure(output.code));
    }
    match output.stdout.trim() {
        "updated" if phase == ProviderPhase::Install => Ok(true),
        "verified" => Ok(false),
        _ => Err("invalid template guest result"),
    }
}

/// Why the guest agent failed, from its exit code alone. VMPal answers 124 when its own timeout ended
/// the command, and 128 plus the signal when a signal did.
fn guest_failure(code: Option<i32>) -> &'static str {
    match code {
        Some(124) => "the agent did not finish in the guest",
        Some(129..=159) => "the agent was killed in the guest",
        code => code
            .and_then(ProviderFailure::from_code)
            .map_or("the agent failed in the guest", ProviderFailure::reason),
    }
}

#[cfg(test)]
mod tests;
