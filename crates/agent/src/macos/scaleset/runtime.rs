//! Fixed two-slot host-wide native macOS GitHub Actions Scale Set runtime.
//!
//! Enforces:
//! - Disabled-by-default trusted headless ARM64 `ci-runner` (UID 503) admission
//! - Fixed two host-wide slots (`Slot0`, `Slot1`) across all projects irrespective of VM count;
//!   a third concurrent assignment fails immediately (`ci.slots_exhausted`) so it waits upstream
//! - Private per-job `work`, `home`, `tmp`, and `cache` directories (`0700`)
//! - Safe child process groups with private zeroized stdin secret handoff (never in logs, `argv`,
//!   initial `envp`, or persistent files)
//! - Independent per-order cancellation and pre-start cancellation fencing
//! - Verified process-group and directory absence before slot release, durable uncertain slot
//!   quarantine, and safe restart/replay handling

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use orbit_proto::is_order_id;
use zeroize::Zeroizing;

use super::host::{Host, ProcessGroupState, ProcessSignal, SpawnSpec, SpawnedProcess};
use super::policy::{
    NativeRunnerConfig, RunnerAccount, verify_config, verify_host_profile, verify_runner_account,
};
use super::state::{DurableStore, LedgerRecord, RunRecordError, SlotLoad, SlotRecord};
use super::system::{RUNNER_PATH, SystemHost};
use super::types::{
    CancelOutcome, HOST_SLOT_COUNT, HostSlotSnapshot, JobAssignment, JobDirs, JobOutcome,
    MAX_OUTPUT_TAIL_BYTES, RUNNER_USER, ScalesetError, SlotId, SlotRecoveryOutcome, SlotStatus,
    StartupRecoveryReport,
};

/// Grace period after `SIGTERM` before escalating to `SIGKILL` (capped by `cleanup / 4`).
const MAX_SIGTERM_GRACE: Duration = Duration::from_secs(2);

/// Maximum time waited for stdout/stderr reader threads to close after the process group is
/// killed. Guards against an escaped grandchild holding pipe FDs open.
const PIPE_CLOSE_GRACE: Duration = Duration::from_millis(250);

/// Interval between ownership/absence probes while waiting for kernel process-group teardown.
const ABSENCE_PROBE_INTERVAL: Duration = Duration::from_millis(15);

/// Cleanup budget used during startup recovery when tearing down a verified-owned leftover PGID.
const STARTUP_RECOVERY_CLEANUP_BUDGET: Duration = Duration::from_secs(10);

/// Native macOS GitHub Actions Scale Set runner managing two fixed host-wide slots.
pub struct NativeRunner<H: Host = SystemHost> {
    config: NativeRunnerConfig,
    store: DurableStore,
    host: H,
    state: Mutex<RuntimeState>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<NativeRunner<SystemHost>>();
};

impl NativeRunner<SystemHost> {
    /// Creates a production [`NativeRunner`] backed by [`SystemHost`] and `state_dir`.
    ///
    /// Existing durable slot records are loaded immediately so any quarantined or unrecovered
    /// slot remains closed until [`Self::recover_on_startup`] or [`Self::try_clear_quarantine`]
    /// verifies it clean.
    #[must_use]
    pub fn new(state_dir: &Path, config: NativeRunnerConfig) -> Self {
        Self::with_host(state_dir, config, SystemHost::new())
    }
}

impl<H: Host> NativeRunner<H> {
    /// Creates a [`NativeRunner`] with an injected [`Host`] implementation (used by offline tests
    /// with real local Unix subprocesses).
    #[must_use]
    pub fn with_host(state_dir: &Path, config: NativeRunnerConfig, host: H) -> Self {
        let store = DurableStore::new(state_dir);
        let state = RuntimeState::load_fail_closed(&store);
        Self {
            config,
            store,
            host,
            state: Mutex::new(state),
        }
    }

    /// Returns a point-in-time snapshot of both fixed host-wide slots.
    #[must_use]
    pub fn status(&self) -> HostSlotSnapshot {
        let state = self.state.lock().expect("scaleset runtime lock poisoned");
        state.snapshot()
    }

    /// Reconciles durable slot records left behind by a previous process lifetime.
    ///
    /// - Already-quarantined slots stay quarantined.
    /// - `Starting` slots (crash before PGID recorded) and corrupt slot files fail closed into
    ///   durable quarantine.
    /// - `Active` slots from a prior boot (different `boot_id`) clean up their `job_dir` and
    ///   release only after directory absence is verified.
    /// - `Active` slots from the same boot verify `ci-runner` UID 503 ownership before signalling;
    ///   uncertain ownership or unverified teardown fails closed into durable quarantine.
    pub fn recover_on_startup(&self) -> StartupRecoveryReport {
        let boot_id = self.host.probe_host().ok().map(|p| p.boot_id);
        let runner_uid = self
            .host
            .probe_runner_account(RUNNER_USER)
            .ok()
            .flatten()
            .map(|a| a.uid);

        let mut outcomes = [
            (SlotId::Slot0, SlotRecoveryOutcome::Clean),
            (SlotId::Slot1, SlotRecoveryOutcome::Clean),
        ];

        for slot in SlotId::ALL {
            let outcome = self.recover_single_slot(slot, boot_id.as_deref(), runner_uid);
            outcomes[slot.index()] = (slot, outcome);
        }

        StartupRecoveryReport { slots: outcomes }
    }

    fn recover_single_slot(
        &self,
        slot: SlotId,
        current_boot_id: Option<&str>,
        runner_uid: Option<u32>,
    ) -> SlotRecoveryOutcome {
        match self.store.load_slot(slot) {
            SlotLoad::Absent => {
                let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
                if !matches!(state.slots[slot.index()], SlotEntry::Active(_)) {
                    state.slots[slot.index()] = SlotEntry::Free;
                }
                SlotRecoveryOutcome::Clean
            }
            SlotLoad::Corrupt(detail) => {
                let reason = format!("corrupt durable slot state: {detail}");
                self.quarantine_slot_record(slot, None, None, None, None, None, None, &reason);
                SlotRecoveryOutcome::Quarantined { reason }
            }
            SlotLoad::Present(SlotRecord::Quarantined {
                order_id,
                run_id,
                runner_name,
                boot_id,
                pgid,
                job_dir,
                reason,
                quarantined_at,
            }) => {
                let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
                state.slots[slot.index()] = SlotEntry::Quarantined(QuarantineEntry {
                    order_id,
                    run_id,
                    runner_name,
                    boot_id,
                    pgid,
                    job_dir,
                    reason: reason.clone(),
                    quarantined_at,
                });
                SlotRecoveryOutcome::RemainedQuarantined { reason }
            }
            SlotLoad::Present(SlotRecord::Starting {
                order_id,
                run_id,
                runner_name,
                boot_id,
                job_dir,
                ..
            }) => {
                let reason =
                    "agent restarted while slot startup was in progress; child process state is uncertain"
                        .to_owned();
                self.quarantine_slot_record(
                    slot,
                    Some(order_id),
                    Some(run_id),
                    Some(runner_name),
                    Some(boot_id),
                    None,
                    Some(job_dir),
                    &reason,
                );
                SlotRecoveryOutcome::Quarantined { reason }
            }
            SlotLoad::Present(SlotRecord::Active {
                order_id,
                run_id,
                runner_name,
                boot_id,
                pgid,
                job_dir,
                ..
            }) => self.recover_active_slot(
                slot,
                &order_id,
                &run_id,
                &runner_name,
                &boot_id,
                pgid,
                &job_dir,
                current_boot_id,
                runner_uid,
            ),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper unpacks the durable Active slot fields during startup recovery"
    )]
    fn recover_active_slot(
        &self,
        slot: SlotId,
        order_id: &str,
        run_id: &str,
        runner_name: &str,
        record_boot_id: &str,
        pgid: i32,
        job_dir: &Path,
        current_boot_id: Option<&str>,
        runner_uid: Option<u32>,
    ) -> SlotRecoveryOutcome {
        let same_boot = match current_boot_id {
            Some(cur) if !cur.is_empty() => cur == record_boot_id,
            _ => {
                let reason =
                    "cannot verify host boot_id during startup recovery; process ownership uncertain"
                        .to_owned();
                self.quarantine_slot_record(
                    slot,
                    Some(order_id.to_owned()),
                    Some(run_id.to_owned()),
                    Some(runner_name.to_owned()),
                    Some(record_boot_id.to_owned()),
                    Some(pgid),
                    Some(job_dir.to_path_buf()),
                    &reason,
                );
                return SlotRecoveryOutcome::Quarantined { reason };
            }
        };

        if same_boot {
            let Some(uid) = runner_uid else {
                let reason = format!(
                    "cannot verify {RUNNER_USER} ownership for leftover pgid {pgid} during startup recovery"
                );
                self.quarantine_slot_record(
                    slot,
                    Some(order_id.to_owned()),
                    Some(run_id.to_owned()),
                    Some(runner_name.to_owned()),
                    Some(record_boot_id.to_owned()),
                    Some(pgid),
                    Some(job_dir.to_path_buf()),
                    &reason,
                );
                return SlotRecoveryOutcome::Quarantined { reason };
            };

            let deadline = Instant::now() + STARTUP_RECOVERY_CLEANUP_BUDGET;
            if let Err(reason) = self.verify_or_kill_owned_pgid(pgid, uid, deadline) {
                self.quarantine_slot_record(
                    slot,
                    Some(order_id.to_owned()),
                    Some(run_id.to_owned()),
                    Some(runner_name.to_owned()),
                    Some(record_boot_id.to_owned()),
                    Some(pgid),
                    Some(job_dir.to_path_buf()),
                    &reason,
                );
                return SlotRecoveryOutcome::Quarantined { reason };
            }
        }

        if let Err(reason) = self.remove_and_verify_dir_absent(job_dir) {
            self.quarantine_slot_record(
                slot,
                Some(order_id.to_owned()),
                Some(run_id.to_owned()),
                Some(runner_name.to_owned()),
                Some(record_boot_id.to_owned()),
                Some(pgid),
                Some(job_dir.to_path_buf()),
                &reason,
            );
            return SlotRecoveryOutcome::Quarantined { reason };
        }

        if let Err(err) = self.store.clear_slot(slot) {
            let reason = format!("cannot clear recovered slot file: {err}");
            self.quarantine_slot_record(
                slot,
                Some(order_id.to_owned()),
                Some(run_id.to_owned()),
                Some(runner_name.to_owned()),
                Some(record_boot_id.to_owned()),
                Some(pgid),
                Some(job_dir.to_path_buf()),
                &reason,
            );
            return SlotRecoveryOutcome::Quarantined { reason };
        }

        {
            let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
            state.slots[slot.index()] = SlotEntry::Free;
        }
        SlotRecoveryOutcome::RecoveredToFree {
            run_id: run_id.to_owned(),
        }
    }

    /// Explicitly attempts to clear a quarantined slot after verifying that any recorded process
    /// group (on the same boot) is absent and any recorded job directory is removed and absent.
    ///
    /// Never signals uncertain processes; returns an error and leaves the slot quarantined if
    /// absence cannot be verified.
    ///
    /// # Errors
    ///
    /// Returns [`ScalesetError::CleanupUnverified`] if process-group or directory absence still
    /// cannot be verified, or [`ScalesetError::StateError`] on persistence failure.
    pub fn try_clear_quarantine(&self, slot: SlotId) -> Result<(), ScalesetError> {
        let entry = {
            let state = self.state.lock().expect("scaleset runtime lock poisoned");
            match &state.slots[slot.index()] {
                SlotEntry::Quarantined(entry) => entry.clone(),
                SlotEntry::Free => return Ok(()),
                SlotEntry::Active(_) => {
                    return Err(ScalesetError::StateError(format!(
                        "{slot} is currently active, not quarantined"
                    )));
                }
            }
        };

        if let Some(pgid) = entry.pgid {
            let current_boot = self.host.probe_host().ok().map(|p| p.boot_id);
            let same_boot = match (current_boot.as_deref(), entry.boot_id.as_deref()) {
                (Some(cur), Some(rec)) => cur == rec,
                _ => true,
            };
            if same_boot {
                let uid = self
                    .host
                    .probe_runner_account(RUNNER_USER)
                    .ok()
                    .flatten()
                    .map_or(super::types::RUNNER_UID, |a| a.uid);
                match self.host.inspect_process_group(pgid, uid) {
                    ProcessGroupState::Absent => {}
                    ProcessGroupState::OwnedAlive => {
                        return Err(ScalesetError::CleanupUnverified {
                            slot,
                            exit_code: None,
                            detail: format!("process group {pgid} is still alive"),
                        });
                    }
                    ProcessGroupState::Uncertain(detail) => {
                        return Err(ScalesetError::CleanupUnverified {
                            slot,
                            exit_code: None,
                            detail: format!("process group {pgid} absence uncertain: {detail}"),
                        });
                    }
                }
            }
        }

        if let Some(job_dir) = &entry.job_dir
            && let Err(detail) = self.remove_and_verify_dir_absent(job_dir)
        {
            return Err(ScalesetError::CleanupUnverified {
                slot,
                exit_code: None,
                detail,
            });
        }

        self.store
            .clear_slot(slot)
            .map_err(ScalesetError::StateError)?;
        let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
        if matches!(state.slots[slot.index()], SlotEntry::Quarantined(_)) {
            state.slots[slot.index()] = SlotEntry::Free;
        }
        Ok(())
    }

    /// Signals cancellation for one exact `order_id`, or durably fences it if it has not started.
    ///
    /// Never affects any other running order on the other host-wide slot.
    ///
    /// # Errors
    ///
    /// Returns [`ScalesetError::InvalidInput`] for an invalid order ID or
    /// [`ScalesetError::StateError`] if durable fencing fails.
    pub fn cancel_order(&self, order_id: &str) -> Result<CancelOutcome, ScalesetError> {
        if !is_order_id(order_id) {
            return Err(ScalesetError::InvalidInput(
                "invalid order_id for cancellation".into(),
            ));
        }

        let state = self.state.lock().expect("scaleset runtime lock poisoned");
        if let Some(handle) = state.active_cancels.get(order_id) {
            handle.trigger();
            return Ok(CancelOutcome::Signaled);
        }

        match self
            .store
            .load_order(order_id)
            .map_err(ScalesetError::StateError)?
        {
            Some(LedgerRecord::Finished { .. }) => Ok(CancelOutcome::AlreadyFinished),
            Some(LedgerRecord::Started { .. }) => Ok(CancelOutcome::Recovering),
            Some(LedgerRecord::Fenced { .. }) => Ok(CancelOutcome::Fenced),
            None => {
                self.store
                    .save_order(
                        order_id,
                        &LedgerRecord::Fenced {
                            order_id: order_id.to_owned(),
                            fenced_at: Utc::now(),
                        },
                    )
                    .map_err(ScalesetError::StateError)?;
                Ok(CancelOutcome::Fenced)
            }
        }
    }

    /// Executes one borrowed [`JobAssignment`] on an available fixed host-wide slot.
    ///
    /// # Errors
    ///
    /// Returns a typed [`ScalesetError`] on invalid input, disabled/untrusted/unsupported host,
    /// full slots (`ci.slots_exhausted`, third waits upstream), replay refusal, cancellation,
    /// startup failure, timeout, execution failure, or unverified cleanup (which durably
    /// quarantines the slot).
    pub fn execute(&self, assignment: JobAssignment<'_>) -> Result<JobOutcome, ScalesetError> {
        assignment
            .validate(&self.config.timeout_bounds)
            .map_err(|msg| ScalesetError::InvalidInput(msg.to_owned()))?;

        verify_config(&self.config)?;

        let profile = self
            .host
            .probe_host()
            .map_err(|err| ScalesetError::StateError(format!("probe host profile: {err}")))?;
        verify_host_profile(&profile)?;

        let account = self
            .host
            .probe_runner_account(RUNNER_USER)
            .map_err(|err| ScalesetError::InvalidRunnerAccount(format!("probe account: {err}")))?;
        let account = verify_runner_account(account)?;

        let entrypoint = self
            .host
            .verify_runner_entrypoint(&self.config.runner_entrypoint)
            .map_err(ScalesetError::UntrustedRunnerInstall)?;

        let claim = self.claim_slot(&assignment, &profile.boot_id)?;

        // Prepare private per-job work/home/tmp/cache directories.
        if claim.cancel.is_cancelled() {
            return self.abort_before_spawn(claim, None, PreSpawnAbort::Cancelled);
        }
        let job_dirs = match self.host.prepare_job_dirs(
            &self.config.jobs_root,
            claim.slot,
            assignment.run_id,
            &account,
        ) {
            Ok(dirs) => dirs,
            Err(err) => {
                let expected_dir = self.expected_job_dir(claim.slot, assignment.run_id);
                return self.abort_before_spawn(
                    claim,
                    Some(expected_dir),
                    PreSpawnAbort::StartupFailed(err),
                );
            }
        };

        if claim.cancel.is_cancelled() {
            return self.abort_before_spawn(claim, Some(job_dirs.root), PreSpawnAbort::Cancelled);
        }

        let spec = build_spawn_spec(entrypoint, &assignment, claim.slot, &job_dirs, &account);
        let spawned = match self.host.spawn_runner(&spec) {
            Ok(spawned) => spawned,
            Err(err) => {
                return self.abort_before_spawn(
                    claim,
                    Some(job_dirs.root),
                    PreSpawnAbort::StartupFailed(format!("spawn runner: {err}")),
                );
            }
        };

        // Persist Active{pid, pgid} durably before waiting.
        if let Err(err) = self.record_active_pgid(&claim, &job_dirs, spawned.pid, spawned.pgid) {
            let cleanup_deadline = Instant::now() + assignment.timeouts.cleanup;
            let mut spawned = spawned;
            let _ = self
                .host
                .signal_process_group(spawned.pgid, ProcessSignal::Kill);
            let _ = spawned.child.wait();
            let cleanup = self.verify_and_clean_after_reap(
                spawned.pgid,
                account.uid,
                &job_dirs.root,
                cleanup_deadline,
            );
            return self.settle_execution_failure(
                claim,
                Some(spawned.pgid),
                job_dirs.root,
                cleanup,
                FailedRun::StartupFailed(format!("persist active slot state: {err}")),
            );
        }

        let run_result = self.drive_process(spawned, &assignment, &claim.cancel, account.uid);
        let cleanup_deadline = Instant::now() + assignment.timeouts.cleanup;
        let cleanup = self.verify_and_clean_after_reap(
            run_result.pgid,
            account.uid,
            &job_dirs.root,
            cleanup_deadline,
        );

        let redacted_tail =
            redact_runner_output(&run_result.raw_output, assignment.jit_config.expose());

        match run_result.stop {
            RunStop::Exited(exit_code) => self.settle_normal_exit(
                claim,
                run_result.pgid,
                job_dirs.root,
                cleanup,
                exit_code,
                redacted_tail,
            ),
            RunStop::Cancelled => self.settle_execution_failure(
                claim,
                Some(run_result.pgid),
                job_dirs.root,
                cleanup,
                FailedRun::Cancelled("cancelled by order".into()),
            ),
            RunStop::TimedOut => self.settle_execution_failure(
                claim,
                Some(run_result.pgid),
                job_dirs.root,
                cleanup,
                FailedRun::TimedOut {
                    timeout: assignment.timeouts.run,
                    output_tail: redacted_tail,
                },
            ),
            RunStop::WaitFailed(detail) => self.settle_execution_failure(
                claim,
                Some(run_result.pgid),
                job_dirs.root,
                cleanup,
                FailedRun::ExecFailed(detail),
            ),
        }
    }

    fn expected_job_dir(&self, slot: SlotId, run_id: &str) -> std::path::PathBuf {
        self.config.jobs_root.join(slot.label()).join(run_id)
    }

    fn claim_slot(
        &self,
        assignment: &JobAssignment<'_>,
        boot_id: &str,
    ) -> Result<SlotClaim, ScalesetError> {
        let mut state = self.state.lock().expect("scaleset runtime lock poisoned");

        // Refuse duplicate in-flight order_id or run_id.
        if state.active_cancels.contains_key(assignment.order_id) {
            return Err(ScalesetError::ReplayRefused {
                code: "ci.scaleset_duplicate_order",
                detail: format!("order {} is already running", assignment.order_id),
            });
        }
        if state.slots.iter().any(|entry| {
            matches!(entry, SlotEntry::Active(active) if active.run_id == assignment.run_id)
        }) {
            return Err(ScalesetError::ReplayRefused {
                code: "ci.scaleset_replay_refused",
                detail: format!("run {} is already running", assignment.run_id),
            });
        }

        // Check durable order fence / replay ledger.
        match self
            .store
            .load_order(assignment.order_id)
            .map_err(ScalesetError::StateError)?
        {
            Some(LedgerRecord::Fenced { .. }) => {
                return Err(ScalesetError::Cancelled {
                    cleanup_verified: true,
                    quarantined_slot: None,
                    detail: "order was cancelled before execution started".into(),
                });
            }
            Some(LedgerRecord::Started { .. }) => {
                return Err(ScalesetError::ReplayRefused {
                    code: "ci.scaleset_interrupted",
                    detail: format!(
                        "order {} already started in an earlier run; one-use JIT config cannot be replayed",
                        assignment.order_id
                    ),
                });
            }
            Some(LedgerRecord::Finished { .. }) => {
                return Err(ScalesetError::ReplayRefused {
                    code: "ci.scaleset_replay_refused",
                    detail: format!(
                        "order {} already finished; one-use JIT config cannot be replayed",
                        assignment.order_id
                    ),
                });
            }
            None => {}
        }

        if self
            .store
            .has_run(assignment.run_id)
            .map_err(ScalesetError::StateError)?
        {
            return Err(ScalesetError::ReplayRefused {
                code: "ci.scaleset_replay_refused",
                detail: format!(
                    "run {} was already recorded on this host; one-use JIT config cannot be replayed",
                    assignment.run_id
                ),
            });
        }

        // Acquire one of the two fixed host-wide slots; third waits upstream immediately.
        let Some(slot) = SlotId::ALL
            .into_iter()
            .find(|slot| matches!(state.slots[slot.index()], SlotEntry::Free))
        else {
            let active = state
                .slots
                .iter()
                .filter(|s| matches!(s, SlotEntry::Active(_)))
                .count();
            let quarantined = state
                .slots
                .iter()
                .filter(|s| matches!(s, SlotEntry::Quarantined(_)))
                .count();
            return Err(ScalesetError::SlotsFull {
                active,
                quarantined,
            });
        };

        let started_at = Utc::now();
        let job_dir = self.expected_job_dir(slot, assignment.run_id);

        match self.store.record_run_started(
            assignment.run_id,
            assignment.order_id,
            slot,
            started_at,
        ) {
            Ok(()) => {}
            Err(RunRecordError::AlreadyRecorded) => {
                return Err(ScalesetError::ReplayRefused {
                    code: "ci.scaleset_replay_refused",
                    detail: format!(
                        "run {} was already recorded on this host",
                        assignment.run_id
                    ),
                });
            }
            Err(RunRecordError::Io(err)) => return Err(ScalesetError::StateError(err)),
        }

        self.store
            .save_order(
                assignment.order_id,
                &LedgerRecord::Started {
                    order_id: assignment.order_id.to_owned(),
                    run_id: assignment.run_id.to_owned(),
                    slot: u8::try_from(slot.index()).unwrap_or(0),
                    started_at,
                },
            )
            .map_err(ScalesetError::StateError)?;

        self.store
            .save_slot(
                slot,
                &SlotRecord::Starting {
                    order_id: assignment.order_id.to_owned(),
                    run_id: assignment.run_id.to_owned(),
                    runner_name: assignment.runner_name.to_owned(),
                    boot_id: boot_id.to_owned(),
                    job_dir,
                    started_at,
                },
            )
            .map_err(ScalesetError::StateError)?;

        let cancel = Arc::new(OrderCancelHandle::new());
        state.slots[slot.index()] = SlotEntry::Active(ActiveEntry {
            order_id: assignment.order_id.to_owned(),
            run_id: assignment.run_id.to_owned(),
            runner_name: assignment.runner_name.to_owned(),
            pgid: None,
            started_at,
        });
        state
            .active_cancels
            .insert(assignment.order_id.to_owned(), Arc::clone(&cancel));

        Ok(SlotClaim {
            slot,
            order_id: assignment.order_id.to_owned(),
            run_id: assignment.run_id.to_owned(),
            runner_name: assignment.runner_name.to_owned(),
            boot_id: boot_id.to_owned(),
            started_at,
            cancel,
        })
    }

    fn record_active_pgid(
        &self,
        claim: &SlotClaim,
        job_dirs: &JobDirs,
        pid: u32,
        pgid: i32,
    ) -> Result<(), String> {
        self.store.save_slot(
            claim.slot,
            &SlotRecord::Active {
                order_id: claim.order_id.clone(),
                run_id: claim.run_id.clone(),
                runner_name: claim.runner_name.clone(),
                boot_id: claim.boot_id.clone(),
                pid,
                pgid,
                job_dir: job_dirs.root.clone(),
                started_at: claim.started_at,
            },
        )?;
        let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
        if let SlotEntry::Active(active) = &mut state.slots[claim.slot.index()] {
            active.pgid = Some(pgid);
        }
        Ok(())
    }

    fn abort_before_spawn(
        &self,
        claim: SlotClaim,
        maybe_dir: Option<std::path::PathBuf>,
        reason: PreSpawnAbort,
    ) -> Result<JobOutcome, ScalesetError> {
        let dir_result = match &maybe_dir {
            Some(dir) => self.remove_and_verify_dir_absent(dir),
            None => Ok(()),
        };
        let cleanup_ok = match dir_result {
            Ok(()) => self.release_slot(&claim, None),
            Err(err) => {
                self.quarantine_claim(&claim, None, maybe_dir.clone(), &err);
                Err(err)
            }
        };
        match (reason, cleanup_ok) {
            (PreSpawnAbort::Cancelled, Ok(())) => Err(ScalesetError::Cancelled {
                cleanup_verified: true,
                quarantined_slot: None,
                detail: "cancelled before runner process spawned".into(),
            }),
            (PreSpawnAbort::Cancelled, Err(err)) => Err(ScalesetError::Cancelled {
                cleanup_verified: false,
                quarantined_slot: Some(claim.slot),
                detail: format!("cancelled before spawn; cleanup failed: {err}"),
            }),
            (PreSpawnAbort::StartupFailed(detail), Ok(())) => Err(ScalesetError::StartupFailed {
                cleanup_verified: true,
                quarantined_slot: None,
                detail,
            }),
            (PreSpawnAbort::StartupFailed(detail), Err(err)) => Err(ScalesetError::StartupFailed {
                cleanup_verified: false,
                quarantined_slot: Some(claim.slot),
                detail: format!("{detail}; cleanup failed: {err}"),
            }),
        }
    }

    fn drive_process(
        &self,
        mut spawned: SpawnedProcess,
        assignment: &JobAssignment<'_>,
        cancel: &Arc<OrderCancelHandle>,
        _runner_uid: u32,
    ) -> DrivenProcess {
        let pgid = spawned.pgid;
        let pid = spawned.pid;
        let (tx, inbox) = mpsc::channel::<WaitEvent>();

        // Feed the one-use JIT config over the private anonymous stdin pipe, then close and wipe.
        let stdin_handle = spawned.child.stdin.take().map(|mut pipe| {
            let secret_line =
                Zeroizing::new(format!("{}\n", assignment.jit_config.expose()).into_bytes());
            thread::spawn(move || {
                let _ = pipe.write_all(&secret_line);
                drop(pipe);
                drop(secret_line);
            })
        });

        let stdout_buf = Arc::new(Mutex::new(BoundedTail::new(MAX_OUTPUT_TAIL_BYTES)));
        let stderr_buf = Arc::new(Mutex::new(BoundedTail::new(MAX_OUTPUT_TAIL_BYTES)));
        let mut open_pipes = 0_usize;

        let stdout_handle = spawned.child.stdout.take().map(|pipe| {
            open_pipes += 1;
            spawn_pipe_drainer(pipe, Arc::clone(&stdout_buf), tx.clone())
        });
        let stderr_handle = spawned.child.stderr.take().map(|pipe| {
            open_pipes += 1;
            spawn_pipe_drainer(pipe, Arc::clone(&stderr_buf), tx.clone())
        });

        let exit_watcher = spawn_exit_watcher(pid, tx.clone());
        cancel.attach_sender(tx);

        let run_deadline = Instant::now() + assignment.timeouts.run;
        let mut child_exited = false;
        let stop_reason = wait_until_done(
            &inbox,
            cancel,
            run_deadline,
            &mut child_exited,
            &mut open_pipes,
        );

        // Terminate the process group cleanly before reaping the direct child. Because the direct
        // child has not been reaped yet, `pgid` remains reserved by its zombie and cannot be
        // recycled to an unrelated process.
        let cleanup_deadline = Instant::now() + assignment.timeouts.cleanup;
        match stop_reason {
            WaitStop::Cancelled | WaitStop::TimedOut => {
                let _ = self
                    .host
                    .signal_process_group(pgid, ProcessSignal::Terminate);
                let grace_budget = (assignment.timeouts.cleanup / 4).min(MAX_SIGTERM_GRACE);
                let sigterm_until = (Instant::now() + grace_budget).min(cleanup_deadline);
                while !child_exited && Instant::now() < sigterm_until {
                    let remain = sigterm_until.saturating_duration_since(Instant::now());
                    match inbox.recv_timeout(remain) {
                        Ok(WaitEvent::Exited) => child_exited = true,
                        Ok(WaitEvent::PipeClosed) => open_pipes = open_pipes.saturating_sub(1),
                        Ok(WaitEvent::Cancelled) | Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                let _ = self.host.signal_process_group(pgid, ProcessSignal::Kill);
            }
            WaitStop::Exited => {
                // Kill any stray background grandchildren still sitting in this job's process
                // group while the direct child zombie still pins `pgid`.
                let _ = self.host.signal_process_group(pgid, ProcessSignal::Kill);
            }
        }

        // Wait briefly for output pipes to close now that the process group has been signalled.
        let pipe_until = (Instant::now() + PIPE_CLOSE_GRACE).min(cleanup_deadline);
        while (!child_exited || open_pipes > 0) && Instant::now() < pipe_until {
            let remain = pipe_until.saturating_duration_since(Instant::now());
            match inbox.recv_timeout(remain) {
                Ok(WaitEvent::Exited) => child_exited = true,
                Ok(WaitEvent::PipeClosed) => open_pipes = open_pipes.saturating_sub(1),
                Ok(WaitEvent::Cancelled) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        cancel.detach_sender();
        let wait_status = spawned.child.wait();
        let _ = exit_watcher.join();
        if let Some(handle) = stdin_handle {
            let _ = handle.join();
        }
        if open_pipes == 0 {
            if let Some(handle) = stdout_handle {
                let _ = handle.join();
            }
            if let Some(handle) = stderr_handle {
                let _ = handle.join();
            }
        }

        let stdout = stdout_buf
            .lock()
            .expect("stdout buffer lock poisoned")
            .take_lossy();
        let stderr = stderr_buf
            .lock()
            .expect("stderr buffer lock poisoned")
            .take_lossy();
        let mut raw_output = stdout;
        if !stderr.is_empty() {
            if !raw_output.is_empty() && !raw_output.ends_with('\n') {
                raw_output.push('\n');
            }
            raw_output.push_str(&stderr);
        }

        let stop = match stop_reason {
            WaitStop::Cancelled => RunStop::Cancelled,
            WaitStop::TimedOut => RunStop::TimedOut,
            WaitStop::Exited => match wait_status {
                Ok(status) => {
                    use std::os::unix::process::ExitStatusExt as _;
                    let code = status
                        .code()
                        .map(i64::from)
                        .or_else(|| status.signal().map(|sig| 128 + i64::from(sig)))
                        .unwrap_or(-1);
                    RunStop::Exited(code)
                }
                Err(err) => RunStop::WaitFailed(format!("wait on runner process failed: {err}")),
            },
        };

        DrivenProcess {
            pgid,
            stop,
            raw_output,
        }
    }

    fn verify_and_clean_after_reap(
        &self,
        pgid: i32,
        runner_uid: u32,
        job_dir: &Path,
        deadline: Instant,
    ) -> Result<(), String> {
        self.verify_or_kill_owned_pgid(pgid, runner_uid, deadline)?;
        self.remove_and_verify_dir_absent(job_dir)
    }

    fn verify_or_kill_owned_pgid(
        &self,
        pgid: i32,
        runner_uid: u32,
        deadline: Instant,
    ) -> Result<(), String> {
        let mut sent_term = false;
        loop {
            match self.host.inspect_process_group(pgid, runner_uid) {
                ProcessGroupState::Absent => return Ok(()),
                ProcessGroupState::Uncertain(detail) => {
                    return Err(format!("process group {pgid} state uncertain: {detail}"));
                }
                ProcessGroupState::OwnedAlive => {
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "process group {pgid} still alive after cleanup deadline"
                        ));
                    }
                    let sig = if !sent_term {
                        sent_term = true;
                        ProcessSignal::Terminate
                    } else {
                        ProcessSignal::Kill
                    };
                    if let Err(err) = self.host.signal_process_group(pgid, sig) {
                        return Err(format!("signal process group {pgid}: {err}"));
                    }
                    let step = ABSENCE_PROBE_INTERVAL
                        .min(deadline.saturating_duration_since(Instant::now()));
                    if !step.is_zero() {
                        thread::sleep(step);
                    }
                }
            }
        }
    }

    fn remove_and_verify_dir_absent(&self, job_dir: &Path) -> Result<(), String> {
        self.host.remove_job_dir(job_dir)?;
        match self.host.path_exists(job_dir) {
            Ok(false) => Ok(()),
            Ok(true) => Err(format!(
                "job directory {} still exists after removal",
                job_dir.display()
            )),
            Err(err) => Err(format!(
                "cannot verify absence of job directory {}: {err}",
                job_dir.display()
            )),
        }
    }

    fn settle_normal_exit(
        &self,
        claim: SlotClaim,
        pgid: i32,
        job_dir: std::path::PathBuf,
        cleanup: Result<(), String>,
        exit_code: i64,
        output_tail: String,
    ) -> Result<JobOutcome, ScalesetError> {
        match cleanup {
            Ok(()) => match self.release_slot(&claim, Some(exit_code)) {
                Ok(()) => Ok(JobOutcome {
                    slot: claim.slot,
                    exit_code,
                    cleanup_verified: true,
                    output_tail,
                }),
                Err(err) => {
                    self.quarantine_claim(&claim, Some(pgid), Some(job_dir), &err);
                    Err(ScalesetError::CleanupUnverified {
                        slot: claim.slot,
                        exit_code: Some(exit_code),
                        detail: err,
                    })
                }
            },
            Err(detail) => {
                self.quarantine_claim(&claim, Some(pgid), Some(job_dir), &detail);
                Err(ScalesetError::CleanupUnverified {
                    slot: claim.slot,
                    exit_code: Some(exit_code),
                    detail,
                })
            }
        }
    }

    fn settle_execution_failure(
        &self,
        claim: SlotClaim,
        pgid: Option<i32>,
        job_dir: std::path::PathBuf,
        cleanup: Result<(), String>,
        failure: FailedRun,
    ) -> Result<JobOutcome, ScalesetError> {
        let (cleanup_verified, quarantined_slot) = match cleanup {
            Ok(()) => match self.release_slot(&claim, None) {
                Ok(()) => (true, None),
                Err(err) => {
                    self.quarantine_claim(&claim, pgid, Some(job_dir), &err);
                    (false, Some(claim.slot))
                }
            },
            Err(err) => {
                self.quarantine_claim(&claim, pgid, Some(job_dir), &err);
                (false, Some(claim.slot))
            }
        };

        Err(match failure {
            FailedRun::Cancelled(detail) => ScalesetError::Cancelled {
                cleanup_verified,
                quarantined_slot,
                detail,
            },
            FailedRun::TimedOut {
                timeout,
                output_tail,
            } => ScalesetError::TimedOut {
                timeout,
                cleanup_verified,
                quarantined_slot,
                output_tail,
            },
            FailedRun::StartupFailed(detail) => ScalesetError::StartupFailed {
                cleanup_verified,
                quarantined_slot,
                detail,
            },
            FailedRun::ExecFailed(detail) => ScalesetError::ExecutionFailed {
                cleanup_verified,
                quarantined_slot,
                detail,
            },
        })
    }

    fn release_slot(&self, claim: &SlotClaim, exit_code: Option<i64>) -> Result<(), String> {
        self.store.clear_slot(claim.slot)?;
        let _ = self.store.save_order(
            &claim.order_id,
            &LedgerRecord::Finished {
                order_id: claim.order_id.clone(),
                run_id: claim.run_id.clone(),
                slot: u8::try_from(claim.slot.index()).unwrap_or(0),
                exit_code,
                cleanup_verified: true,
                finished_at: Utc::now(),
            },
        );
        let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
        state.active_cancels.remove(&claim.order_id);
        state.slots[claim.slot.index()] = SlotEntry::Free;
        Ok(())
    }

    fn quarantine_claim(
        &self,
        claim: &SlotClaim,
        pgid: Option<i32>,
        job_dir: Option<std::path::PathBuf>,
        reason: &str,
    ) {
        let _ = self.store.save_order(
            &claim.order_id,
            &LedgerRecord::Finished {
                order_id: claim.order_id.clone(),
                run_id: claim.run_id.clone(),
                slot: u8::try_from(claim.slot.index()).unwrap_or(0),
                exit_code: None,
                cleanup_verified: false,
                finished_at: Utc::now(),
            },
        );
        self.quarantine_slot_record(
            claim.slot,
            Some(claim.order_id.clone()),
            Some(claim.run_id.clone()),
            Some(claim.runner_name.clone()),
            Some(claim.boot_id.clone()),
            pgid,
            job_dir,
            reason,
        );
        let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
        state.active_cancels.remove(&claim.order_id);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper persists all optional diagnostic fields of a quarantined slot"
    )]
    fn quarantine_slot_record(
        &self,
        slot: SlotId,
        order_id: Option<String>,
        run_id: Option<String>,
        runner_name: Option<String>,
        boot_id: Option<String>,
        pgid: Option<i32>,
        job_dir: Option<std::path::PathBuf>,
        reason: &str,
    ) {
        let quarantined_at = Utc::now();
        let record = SlotRecord::Quarantined {
            order_id: order_id.clone(),
            run_id: run_id.clone(),
            runner_name: runner_name.clone(),
            boot_id: boot_id.clone(),
            pgid,
            job_dir: job_dir.clone(),
            reason: reason.to_owned(),
            quarantined_at,
        };
        if let Err(err) = self.store.save_slot(slot, &record) {
            tracing::error!(
                slot = %slot,
                %err,
                "failed to persist durable slot quarantine record"
            );
        }
        let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
        state.slots[slot.index()] = SlotEntry::Quarantined(QuarantineEntry {
            order_id,
            run_id,
            runner_name,
            boot_id,
            pgid,
            job_dir,
            reason: reason.to_owned(),
            quarantined_at,
        });
    }
}

/// Builds a secret-free [`SpawnSpec`] with strictly isolated per-job paths and allowlisted env.
fn build_spawn_spec(
    entrypoint: std::path::PathBuf,
    assignment: &JobAssignment<'_>,
    slot: SlotId,
    dirs: &JobDirs,
    account: &RunnerAccount,
) -> SpawnSpec {
    let mut env = BTreeMap::new();
    env.insert("HOME".into(), dirs.home.to_string_lossy().into_owned());
    env.insert("TMPDIR".into(), dirs.tmp.to_string_lossy().into_owned());
    env.insert("TEMP".into(), dirs.tmp.to_string_lossy().into_owned());
    env.insert("TMP".into(), dirs.tmp.to_string_lossy().into_owned());
    env.insert(
        "XDG_CACHE_HOME".into(),
        dirs.cache.to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_CONFIG_HOME".into(),
        dirs.home.join(".config").to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_DATA_HOME".into(),
        dirs.home
            .join(".local")
            .join("share")
            .to_string_lossy()
            .into_owned(),
    );
    env.insert(
        "ORBIT_CI_WORK_DIR".into(),
        dirs.work.to_string_lossy().into_owned(),
    );
    env.insert(
        "ORBIT_CI_HOME_DIR".into(),
        dirs.home.to_string_lossy().into_owned(),
    );
    env.insert(
        "ORBIT_CI_TMP_DIR".into(),
        dirs.tmp.to_string_lossy().into_owned(),
    );
    env.insert(
        "ORBIT_CI_CACHE_DIR".into(),
        dirs.cache.to_string_lossy().into_owned(),
    );
    env.insert("ORBIT_CI_RUN_ID".into(), assignment.run_id.to_owned());
    env.insert(
        "ORBIT_CI_RUNNER_NAME".into(),
        assignment.runner_name.to_owned(),
    );
    env.insert("ORBIT_CI_SLOT".into(), slot.index().to_string());
    env.insert("USER".into(), account.username.clone());
    env.insert("LOGNAME".into(), account.username.clone());
    env.insert("PATH".into(), RUNNER_PATH.to_owned());
    env.insert("LANG".into(), "en_US.UTF-8".into());
    env.insert("LC_ALL".into(), "en_US.UTF-8".into());

    SpawnSpec {
        program: entrypoint,
        args: Vec::new(),
        current_dir: dirs.work.clone(),
        env,
        account: account.clone(),
    }
}

/// Redacts the exact JIT config value and all generic credential patterns, keeping the bounded
/// tail of diagnostics.
pub(crate) fn redact_runner_output(text: &str, jit_config: &str) -> String {
    let without_jit = orbit_redact::redact_values(text, &[jit_config.to_owned()]);
    orbit_redact::redact_tail_bytes(&without_jit, MAX_OUTPUT_TAIL_BYTES)
}

#[derive(Debug)]
enum PreSpawnAbort {
    Cancelled,
    StartupFailed(String),
}

#[derive(Debug)]
enum FailedRun {
    Cancelled(String),
    TimedOut {
        timeout: Duration,
        output_tail: String,
    },
    StartupFailed(String),
    ExecFailed(String),
}

#[derive(Debug, Clone, Copy)]
enum WaitEvent {
    Exited,
    PipeClosed,
    Cancelled,
}

#[derive(Debug, Clone, Copy)]
enum WaitStop {
    Exited,
    Cancelled,
    TimedOut,
}

#[derive(Debug)]
enum RunStop {
    Exited(i64),
    Cancelled,
    TimedOut,
    WaitFailed(String),
}

struct DrivenProcess {
    pgid: i32,
    stop: RunStop,
    raw_output: String,
}

struct SlotClaim {
    slot: SlotId,
    order_id: String,
    run_id: String,
    runner_name: String,
    boot_id: String,
    started_at: DateTime<Utc>,
    cancel: Arc<OrderCancelHandle>,
}

/// Per-order cancellation handle with instant channel wakeup (zero polling sleeps).
struct OrderCancelHandle {
    cancelled: AtomicBool,
    sender: Mutex<Option<Sender<WaitEvent>>>,
}

impl OrderCancelHandle {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            sender: Mutex::new(None),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn trigger(&self) {
        self.cancelled.store(true, Ordering::Release);
        let guard = self.sender.lock().expect("cancel sender lock poisoned");
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(WaitEvent::Cancelled);
        }
    }

    fn attach_sender(&self, tx: Sender<WaitEvent>) {
        let mut guard = self.sender.lock().expect("cancel sender lock poisoned");
        if self.cancelled.load(Ordering::Acquire) {
            let _ = tx.send(WaitEvent::Cancelled);
        }
        *guard = Some(tx);
    }

    fn detach_sender(&self) {
        let mut guard = self.sender.lock().expect("cancel sender lock poisoned");
        *guard = None;
    }
}

#[derive(Debug, Clone)]
struct ActiveEntry {
    order_id: String,
    run_id: String,
    runner_name: String,
    pgid: Option<i32>,
    started_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct QuarantineEntry {
    order_id: Option<String>,
    run_id: Option<String>,
    runner_name: Option<String>,
    boot_id: Option<String>,
    pgid: Option<i32>,
    job_dir: Option<std::path::PathBuf>,
    reason: String,
    quarantined_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
enum SlotEntry {
    Free,
    Active(ActiveEntry),
    Quarantined(QuarantineEntry),
}

struct RuntimeState {
    slots: [SlotEntry; HOST_SLOT_COUNT],
    active_cancels: HashMap<String, Arc<OrderCancelHandle>>,
}

impl RuntimeState {
    /// Loads existing slot records fail-closed: any persisted `Quarantined`, unrecovered
    /// `Starting`/`Active`, or corrupt file keeps that slot unavailable until
    /// `recover_on_startup` or `try_clear_quarantine` verifies it clean.
    fn load_fail_closed(store: &DurableStore) -> Self {
        let mut slots = [SlotEntry::Free, SlotEntry::Free];
        for slot in SlotId::ALL {
            slots[slot.index()] = match store.load_slot(slot) {
                SlotLoad::Absent => SlotEntry::Free,
                SlotLoad::Corrupt(detail) => SlotEntry::Quarantined(QuarantineEntry {
                    order_id: None,
                    run_id: None,
                    runner_name: None,
                    boot_id: None,
                    pgid: None,
                    job_dir: None,
                    reason: format!("corrupt durable slot state: {detail}"),
                    quarantined_at: Utc::now(),
                }),
                SlotLoad::Present(SlotRecord::Quarantined {
                    order_id,
                    run_id,
                    runner_name,
                    boot_id,
                    pgid,
                    job_dir,
                    reason,
                    quarantined_at,
                }) => SlotEntry::Quarantined(QuarantineEntry {
                    order_id,
                    run_id,
                    runner_name,
                    boot_id,
                    pgid,
                    job_dir,
                    reason,
                    quarantined_at,
                }),
                SlotLoad::Present(SlotRecord::Starting {
                    order_id,
                    run_id,
                    runner_name,
                    boot_id,
                    job_dir,
                    started_at,
                }) => SlotEntry::Quarantined(QuarantineEntry {
                    order_id: Some(order_id),
                    run_id: Some(run_id),
                    runner_name: Some(runner_name),
                    boot_id: Some(boot_id),
                    pgid: None,
                    job_dir: Some(job_dir),
                    reason: "unrecovered starting slot from prior process lifetime".into(),
                    quarantined_at: started_at,
                }),
                SlotLoad::Present(SlotRecord::Active {
                    order_id,
                    run_id,
                    runner_name,
                    boot_id,
                    pgid,
                    job_dir,
                    started_at,
                    ..
                }) => SlotEntry::Quarantined(QuarantineEntry {
                    order_id: Some(order_id),
                    run_id: Some(run_id),
                    runner_name: Some(runner_name),
                    boot_id: Some(boot_id),
                    pgid: Some(pgid),
                    job_dir: Some(job_dir),
                    reason: "unrecovered active slot awaiting startup recovery".into(),
                    quarantined_at: started_at,
                }),
            };
        }
        Self {
            slots,
            active_cancels: HashMap::new(),
        }
    }

    fn snapshot(&self) -> HostSlotSnapshot {
        let to_status = |entry: &SlotEntry| match entry {
            SlotEntry::Free => SlotStatus::Free,
            SlotEntry::Active(active) => SlotStatus::Active {
                order_id: active.order_id.clone(),
                run_id: active.run_id.clone(),
                runner_name: active.runner_name.clone(),
                pgid: active.pgid,
                started_at: active.started_at,
            },
            SlotEntry::Quarantined(q) => SlotStatus::Quarantined {
                order_id: q.order_id.clone(),
                run_id: q.run_id.clone(),
                pgid: q.pgid,
                job_dir: q.job_dir.clone(),
                reason: q.reason.clone(),
                quarantined_at: q.quarantined_at,
            },
        };
        HostSlotSnapshot {
            slots: [
                (SlotId::Slot0, to_status(&self.slots[0])),
                (SlotId::Slot1, to_status(&self.slots[1])),
            ],
        }
    }
}

/// Bounded ring/tail byte buffer keeping the last `limit` bytes without unbounded RAM growth.
struct BoundedTail {
    buf: Vec<u8>,
    limit: usize,
}

impl BoundedTail {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::with_capacity(limit.min(4096)),
            limit,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if self.limit == 0 || chunk.is_empty() {
            return;
        }
        if chunk.len() >= self.limit {
            self.buf.clear();
            self.buf
                .extend_from_slice(&chunk[chunk.len() - self.limit..]);
            return;
        }
        let excess = (self.buf.len() + chunk.len()).saturating_sub(self.limit);
        if excess > 0 {
            self.buf.drain(..excess);
        }
        self.buf.extend_from_slice(chunk);
    }

    fn take_lossy(&mut self) -> String {
        let bytes = std::mem::take(&mut self.buf);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

fn spawn_pipe_drainer<R: io::Read + Send + 'static>(
    mut reader: R,
    tail: Arc<Mutex<BoundedTail>>,
    tx: Sender<WaitEvent>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut chunk = [0_u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    tail.lock()
                        .expect("output tail lock poisoned")
                        .push(&chunk[..n]);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = tx.send(WaitEvent::PipeClosed);
    })
}

/// Watches for child exit via `waitid(P_PID, pid, ..., WEXITED | WNOWAIT)` without reaping it,
/// keeping `pgid` reserved until process-group teardown completes.
fn spawn_exit_watcher(pid: u32, tx: Sender<WaitEvent>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let id = libc::id_t::from(pid);
        loop {
            // SAFETY: `siginfo_t` is plain old data; all zeros is valid.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: `info` is valid and writable; `WNOWAIT` leaves child waitable for `Child::wait`.
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    id,
                    &raw mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if rc == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
        let _ = tx.send(WaitEvent::Exited);
    })
}

fn wait_until_done(
    inbox: &Receiver<WaitEvent>,
    cancel: &OrderCancelHandle,
    deadline: Instant,
    child_exited: &mut bool,
    open_pipes: &mut usize,
) -> WaitStop {
    loop {
        if cancel.is_cancelled() {
            return WaitStop::Cancelled;
        }
        if *child_exited {
            return WaitStop::Exited;
        }
        let now = Instant::now();
        if now >= deadline {
            return WaitStop::TimedOut;
        }
        let wait = deadline.saturating_duration_since(now);
        match inbox.recv_timeout(wait) {
            Ok(WaitEvent::Exited) => {
                *child_exited = true;
                return WaitStop::Exited;
            }
            Ok(WaitEvent::PipeClosed) => {
                *open_pipes = open_pipes.saturating_sub(1);
            }
            Ok(WaitEvent::Cancelled) => return WaitStop::Cancelled,
            Err(RecvTimeoutError::Timeout) => return WaitStop::TimedOut,
            Err(RecvTimeoutError::Disconnected) => {
                *child_exited = true;
                return WaitStop::Exited;
            }
        }
    }
}
