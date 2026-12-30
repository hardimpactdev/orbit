//! Fixed two-slot host-wide native macOS GitHub Actions Scale Set runtime.
//!
//! Enforces:
//! - Disabled-by-default trusted headless ARM64 macOS root (`euid 0`) controller spawning jobs
//!   exclusively as `ci-runner` (UID 503), with fail-closed production bootstrap verification
//! - Canonical root-owned host-wide exclusive `flock` across processes regardless of `state_dir`
//! - One-time startup recovery that cannot kill active jobs or run after admission begins
//! - Fixed two host-wide slots (`Slot0`, `Slot1`) across all projects irrespective of VM count;
//!   a third concurrent assignment fails immediately (`ci.slots_exhausted`) so it waits upstream
//! - Separate per-job `work`, `home`, `tmp`, `cache`, and privately staged `runner` directories
//!   (`0700`, created and removed via descriptor-relative `O_NOFOLLOW` operations; hygiene/collision
//!   avoidance only — concurrent UID-503 jobs share an OS security boundary)
//! - Bounded waits, bounded stdin handoff, bounded `poll`-driven pipe draining, pre-reap PGID
//!   teardown (preventing signals to recycled PIDs), and durable quarantine of escaped pipe
//!   holders or uncertain cleanup state

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use orbit_proto::{ActionError, ActionResult, action, is_order_id, rpc};
use serde::Deserialize as _;
use uuid::Uuid;
use zeroize::{Zeroize as _, Zeroizing};

use super::host::{
    Host, HostLock, ProcessGroupState, ProcessSignal, RunnerProcessesState, SpawnSpec,
    SpawnedProcess,
};
use super::policy::{
    NativeRunnerConfig, RunnerAccount, verify_config, verify_host_profile, verify_no_home_overlap,
    verify_primary_user, verify_runner_account,
};
use super::state::{
    DurableStore, LedgerRecord, QuarantineScope, RunRecordError, SlotLoad, SlotRecord,
};
use super::system::{RUNNER_PATH, SystemHost};
use super::types::{
    CancelOrderReply, CleanupDisposition, HOST_SLOT_COUNT, HostSlotSnapshot, JobAssignment,
    JobDirs, JobOutcome, MAX_OUTPUT_TAIL_BYTES, MacosCleanupEvidence, RUNNER_UID, RUNNER_USER,
    RunAssignment, ScalesetError, SlotId, SlotRecoveryOutcome, SlotStatus, StartupRecoveryReport,
    TARGET_MISMATCH_CODE, valid_run_id, valid_runner_name,
};

/// Grace period after `SIGTERM` before escalating to `SIGKILL` (capped by `cleanup / 4`).
const MAX_SIGTERM_GRACE: Duration = Duration::from_secs(2);

/// Maximum time waited for stdout/stderr reader threads to observe EOF after the process group is
/// killed. If any pipe remains open past this bound, an escaped descendant is assumed and the slot
/// is durably quarantined.
const PIPE_CLOSE_GRACE: Duration = Duration::from_millis(500);

/// Maximum bounded read-only grace period waited for transient detached `ci-runner` helpers or
/// reparented exiting zombies to finish exiting naturally before durably quarantining a slot
/// (capped by `cleanup / 4` and `cleanup_deadline`). Never sends any signal to unknown PIDs.
const MAX_TRANSIENT_PROCESS_GRACE: Duration = Duration::from_secs(2);

/// Bounded read-only grace period waited when a process-group or host-wide probe transiently
/// returns `Uncertain` (for example on macOS XNU right after reaping a process-group leader,
/// where `proc_listpgrppids` returns 0 while `kill(-pgid, 0)` momentarily returns `EPERM` before
/// kernel `pgdelete` finishes). Never sends signals; persistent `Uncertain` still fails closed.
const MAX_UNCERTAIN_PROBE_GRACE: Duration = Duration::from_millis(250);

/// Operator-facing safe recovery guidance included in quarantine diagnostics.
const OPERATOR_QUARANTINE_RECOVERY_HINT: &str = "safe recovery: inspect remaining ci-runner (uid 503) processes (ps -u ci-runner), wait for or stop only verified stray ci-runner helpers (never signal unrelated processes), remove leftover files under /opt/orbit-ci/jobs/<slot> only once zero ci-runner processes remain, or reboot; orbit-agent will automatically verify absence and clear quarantine on restart or next job admission";

/// Maximum time allowed for the private stdin JIT-config write before aborting the writer thread.
const STDIN_WRITE_MAX_WAIT: Duration = Duration::from_secs(5);

/// Poll slice used by pipe reader/writer threads so shutdown/cancellation is always bounded.
const IO_POLL_SLICE_MS: libc::c_int = 25;

/// Interval between ownership/absence probes and `try_wait` checks during bounded teardown.
const ABSENCE_PROBE_INTERVAL: Duration = Duration::from_millis(15);

/// Cleanup budget used during startup recovery when tearing down a verified-owned leftover PGID.
const STARTUP_RECOVERY_CLEANUP_BUDGET: Duration = Duration::from_secs(10);

/// Maximum bounded host-wide accounting scans when sibling slot state shifts mid-scan.
const MAX_ACCOUNTING_SCANS: usize = 4;

/// Native macOS GitHub Actions Scale Set runner managing two fixed host-wide slots.
pub struct NativeRunner<H: Host = SystemHost> {
    config: NativeRunnerConfig,
    store: DurableStore,
    host: H,
    /// Serializes quarantine-clear verification probes and directory cleanup so concurrent
    /// pre-admission checks do not duplicate scans or race directory removal.
    /// Lock order: `quarantine_clear_lock` -> `state`.
    quarantine_clear_lock: Mutex<()>,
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
    /// verifies it clean. Production execution remains disabled and fail-closed on
    /// [`SystemHost::verify_production_bootstrap`].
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
            quarantine_clear_lock: Mutex::new(()),
            state: Mutex::new(state),
        }
    }

    /// Returns a point-in-time snapshot of both fixed host-wide slots.
    #[must_use]
    pub fn status(&self) -> HostSlotSnapshot {
        let state = self.state.lock().expect("scaleset runtime lock poisoned");
        state.snapshot()
    }

    /// Returns whether startup recovery should run for this Orbit Agent instance (either native
    /// execution is explicitly opted in, or durable slot state exists on disk from a prior run).
    #[must_use]
    pub fn should_recover_on_startup(&self) -> bool {
        verify_config(&self.config).is_ok()
            || SlotId::ALL
                .into_iter()
                .any(|slot| !matches!(self.store.load_slot(slot), SlotLoad::Absent))
    }

    /// Triggers cancellation for an in-flight order (either during preflight or active slot
    /// execution) purely in memory without touching the host lock or disk.
    ///
    /// Returns `true` when the order was active in this runner and signaled immediately.
    #[must_use]
    pub fn signal_active_order(&self, order_id: &str) -> bool {
        let state = self.state.lock().expect("scaleset runtime lock poisoned");
        if let Some(handle) = state.active_cancels.get(order_id) {
            handle.trigger();
            return true;
        }
        false
    }

    /// Ensures this controller holds the canonical host-wide exclusive lock across processes
    /// regardless of `state_dir`.
    fn ensure_host_lock(&self) -> Result<(), ScalesetError> {
        let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
        if state.host_lock.is_some() {
            return Ok(());
        }
        let lock = self
            .host
            .acquire_host_lock()
            .map_err(ScalesetError::HostLockContended)?;
        state.host_lock = Some(lock);
        Ok(())
    }

    /// Reconciles durable slot records left behind by a previous process lifetime.
    ///
    /// - Acquires the canonical host-wide exclusive lock before touching any durable slot state.
    /// - Runs at most once before any job is admitted; any late call after startup or while jobs
    ///   have been admitted is refused with [`ScalesetError::RecoveryRefused`] and never touches
    ///   or kills active jobs.
    /// - Already-quarantined slots (and newly quarantined `Starting`/corrupt slots) keep their
    ///   durable quarantine record on disk while startup recovery runs read-only positive-absence
    ///   verification and directory cleanup via [`Self::try_clear_quarantine`]. If positive absence
    ///   and cleanup succeed (including after a verified reboot), the slot clears to free; if any
    ///   process or directory state remains live or uncertain, the durable quarantine record is
    ///   preserved untouched without signalling unrelated processes.
    /// - `Active` slots from a prior boot (different `boot_id`) clean up their `job_dir` via
    ///   descriptor-relative nofollow removal and release only after directory absence is
    ///   verified.
    /// - `Active` slots from the same boot verify `ci-runner` UID 503 ownership and leader start
    ///   time before every signal; uncertain ownership or recycled PIDs are never signalled and
    ///   fail closed into durable quarantine.
    ///
    /// # Errors
    ///
    /// Returns [`ScalesetError::HostLockContended`] if another controller holds the canonical host
    /// lock, or [`ScalesetError::RecoveryRefused`] if startup recovery already ran or jobs have
    /// already been admitted.
    pub fn recover_on_startup(&self) -> Result<StartupRecoveryReport, ScalesetError> {
        self.ensure_host_lock()?;

        {
            let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
            if state.phase != LifecyclePhase::Fresh
                || !state.in_preflight_orders.is_empty()
                || state
                    .slots
                    .iter()
                    .any(|entry| matches!(entry, SlotEntry::Active(_)))
            {
                return Err(ScalesetError::RecoveryRefused(
                    "startup recovery is one-time only and cannot run after startup or while jobs are active"
                        .into(),
                ));
            }
            state.phase = LifecyclePhase::Recovering;
        }

        let boot_id = self.host.probe_host().ok().map(|p| p.boot_id);
        let verified_runner_uid = self
            .host
            .probe_runner_account(RUNNER_USER)
            .ok()
            .and_then(|acct| verify_runner_account(acct).ok())
            .map(|a| a.uid);

        let mut outcomes = [
            (SlotId::Slot0, SlotRecoveryOutcome::Clean),
            (SlotId::Slot1, SlotRecoveryOutcome::Clean),
        ];
        let mut eligible_for_quarantine_clear = [false; HOST_SLOT_COUNT];
        let mut pending_same_boot = Vec::new();

        // Phase 1: classify each slot and terminate any verified-owned leftover same-boot PGIDs.
        for slot in SlotId::ALL {
            match self.recover_single_slot_phase1(slot, boot_id.as_deref(), verified_runner_uid) {
                Phase1Recovery::Resolved {
                    outcome,
                    try_clear_quarantine,
                } => {
                    outcomes[slot.index()] = (slot, outcome);
                    eligible_for_quarantine_clear[slot.index()] = try_clear_quarantine;
                }
                Phase1Recovery::PendingSameBootHostScan(pending) => {
                    pending_same_boot.push(pending);
                }
            }
        }

        // Phase 2: once all eligible same-boot Active PGIDs are dead, positively prove zero
        // unaccounted `ci-runner` processes exist anywhere on the host before freeing any
        // same-boot Active slot (catches detached `setsid` descendants and failed quarantine
        // persistence that left a stale `Active` record).
        if !pending_same_boot.is_empty() {
            let host_wide = match verified_runner_uid {
                Some(uid) => self.host.inspect_runner_processes(uid, &[]),
                None => RunnerProcessesState::Uncertain(format!(
                    "cannot verify {RUNNER_USER} uid {RUNNER_UID} for host-wide recovery scan"
                )),
            };
            for pending in pending_same_boot {
                let outcome = match &host_wide {
                    RunnerProcessesState::None => self.finish_active_slot_recovery(
                        pending.slot,
                        &pending.order_id,
                        &pending.run_id,
                        &pending.runner_name,
                        &pending.boot_id,
                        &pending.job_dir,
                    ),
                    RunnerProcessesState::SomeAlive => {
                        let reason = format!(
                            "unaccounted {RUNNER_USER} processes remain alive on boot {} during startup recovery; refusing to signal unknown PIDs or free slot",
                            pending.boot_id
                        );
                        self.quarantine_slot_record(
                            pending.slot,
                            Some(pending.order_id),
                            Some(pending.run_id),
                            Some(pending.runner_name),
                            QuarantineScope::UnknownProcessSameBoot {
                                boot_id: pending.boot_id,
                            },
                            Some(pending.job_dir),
                            &reason,
                        );
                        SlotRecoveryOutcome::Quarantined { reason }
                    }
                    RunnerProcessesState::Uncertain(detail) => {
                        let reason = format!(
                            "cannot positively prove host-wide {RUNNER_USER} process absence during startup recovery: {detail}"
                        );
                        self.quarantine_slot_record(
                            pending.slot,
                            Some(pending.order_id),
                            Some(pending.run_id),
                            Some(pending.runner_name),
                            QuarantineScope::UnknownProcessSameBoot {
                                boot_id: pending.boot_id,
                            },
                            Some(pending.job_dir),
                            &reason,
                        );
                        SlotRecoveryOutcome::Quarantined { reason }
                    }
                };
                outcomes[pending.slot.index()] = (pending.slot, outcome);
            }
        }

        // Phase 3: attempt read-only positive-absence verification and cleanup for pre-existing
        // quarantined slots (and durable quarantines persisted from interrupted Starting/Corrupt
        // records). Slots that just failed Active recovery in Phase 1/2 stay quarantined without
        // immediately re-probing in the same startup pass. Never sends signals; preserves durable
        // quarantine untouched if verification fails.
        for slot in SlotId::ALL {
            if !eligible_for_quarantine_clear[slot.index()] {
                continue;
            }
            let quarantined_run_id = {
                let state = self.state.lock().expect("scaleset runtime lock poisoned");
                match &state.slots[slot.index()] {
                    SlotEntry::Quarantined(entry) => Some(entry.run_id.clone()),
                    SlotEntry::Free | SlotEntry::Active(_) => None,
                }
            };
            let Some(run_id) = quarantined_run_id else {
                continue;
            };
            match self.try_clear_quarantine_inner(slot, true, None) {
                Ok(()) => {
                    tracing::info!(
                        %slot,
                        ?run_id,
                        "cleared quarantined macOS CI slot during startup recovery after positive absence verification"
                    );
                    outcomes[slot.index()] =
                        (slot, SlotRecoveryOutcome::ClearedQuarantine { run_id });
                }
                Err(err) => {
                    tracing::warn!(
                        %slot,
                        ?run_id,
                        blocker = %err,
                        recovery = OPERATOR_QUARANTINE_RECOVERY_HINT,
                        "macOS CI slot remained durably quarantined after startup verification"
                    );
                    let updated = match &outcomes[slot.index()].1 {
                        SlotRecoveryOutcome::RemainedQuarantined { reason } => {
                            SlotRecoveryOutcome::RemainedQuarantined {
                                reason: format!("{reason}; startup clear check blocked: {err}"),
                            }
                        }
                        SlotRecoveryOutcome::Quarantined { reason } => {
                            SlotRecoveryOutcome::Quarantined {
                                reason: format!("{reason}; startup clear check blocked: {err}"),
                            }
                        }
                        other => other.clone(),
                    };
                    outcomes[slot.index()] = (slot, updated);
                }
            }
        }

        {
            let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
            state.phase = LifecyclePhase::Running;
        }

        Ok(StartupRecoveryReport { slots: outcomes })
    }

    fn recover_single_slot_phase1(
        &self,
        slot: SlotId,
        current_boot_id: Option<&str>,
        runner_uid: Option<u32>,
    ) -> Phase1Recovery {
        match self.store.load_slot(slot) {
            SlotLoad::Absent => {
                let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
                if !matches!(state.slots[slot.index()], SlotEntry::Active(_)) {
                    state.slots[slot.index()] = SlotEntry::Free;
                }
                Phase1Recovery::Resolved {
                    outcome: SlotRecoveryOutcome::Clean,
                    try_clear_quarantine: false,
                }
            }
            SlotLoad::Corrupt(detail) => {
                let reason = format!("corrupt durable slot state: {detail}");
                self.quarantine_slot_record(
                    slot,
                    None,
                    None,
                    None,
                    QuarantineScope::UnknownBoot,
                    None,
                    &reason,
                );
                Phase1Recovery::Resolved {
                    outcome: SlotRecoveryOutcome::Quarantined { reason },
                    try_clear_quarantine: true,
                }
            }
            SlotLoad::Present(SlotRecord::Quarantined {
                order_id,
                run_id,
                runner_name,
                scope,
                job_dir,
                reason,
                quarantined_at,
            }) => {
                let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
                state.slots[slot.index()] = SlotEntry::Quarantined(QuarantineEntry {
                    order_id,
                    run_id,
                    runner_name,
                    scope,
                    job_dir,
                    reason: reason.clone(),
                    quarantined_at,
                });
                Phase1Recovery::Resolved {
                    outcome: SlotRecoveryOutcome::RemainedQuarantined { reason },
                    try_clear_quarantine: true,
                }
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
                    QuarantineScope::UnknownProcessSameBoot { boot_id },
                    Some(job_dir),
                    &reason,
                );
                Phase1Recovery::Resolved {
                    outcome: SlotRecoveryOutcome::Quarantined { reason },
                    try_clear_quarantine: true,
                }
            }
            SlotLoad::Present(SlotRecord::Active {
                order_id,
                run_id,
                runner_name,
                boot_id,
                pid,
                pgid,
                process_start_time,
                job_dir,
                ..
            }) => self.recover_active_slot_phase1(
                slot,
                &order_id,
                &run_id,
                &runner_name,
                &boot_id,
                pid,
                pgid,
                process_start_time,
                &job_dir,
                current_boot_id,
                runner_uid,
            ),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper unpacks durable Active slot fields during startup recovery"
    )]
    fn recover_active_slot_phase1(
        &self,
        slot: SlotId,
        order_id: &str,
        run_id: &str,
        runner_name: &str,
        record_boot_id: &str,
        pid: u32,
        pgid: i32,
        process_start_time: Option<u64>,
        job_dir: &Path,
        current_boot_id: Option<&str>,
        runner_uid: Option<u32>,
    ) -> Phase1Recovery {
        let leader = process_start_time.map(|t| (pid, t));
        let known_scope = QuarantineScope::KnownPgid {
            pgid,
            boot_id: record_boot_id.to_owned(),
            leader,
        };
        let unknown_scope = QuarantineScope::UnknownProcessSameBoot {
            boot_id: record_boot_id.to_owned(),
        };

        // Check durable order ledger first: if a prior cleanup failed and quarantine persistence
        // itself failed leaving a stale `Active` slot file behind, NEVER signal the stale PGID or
        // free the slot—fail closed immediately into `UnknownProcessSameBoot`.
        match self.store.load_order(order_id) {
            Ok(Some(LedgerRecord::Finished {
                cleanup_verified: false,
                ..
            })) => {
                let reason = format!(
                    "stale Active slot record found for order {order_id} whose cleanup was unverified (prior quarantine persistence failed)"
                );
                self.quarantine_slot_record(
                    slot,
                    Some(order_id.to_owned()),
                    Some(run_id.to_owned()),
                    Some(runner_name.to_owned()),
                    unknown_scope,
                    Some(job_dir.to_path_buf()),
                    &reason,
                );
                return Phase1Recovery::Resolved {
                    outcome: SlotRecoveryOutcome::Quarantined { reason },
                    try_clear_quarantine: false,
                };
            }
            Err(err) => {
                let reason = format!(
                    "cannot read durable order ledger for Active slot order {order_id}: {err}"
                );
                self.quarantine_slot_record(
                    slot,
                    Some(order_id.to_owned()),
                    Some(run_id.to_owned()),
                    Some(runner_name.to_owned()),
                    unknown_scope,
                    Some(job_dir.to_path_buf()),
                    &reason,
                );
                return Phase1Recovery::Resolved {
                    outcome: SlotRecoveryOutcome::Quarantined { reason },
                    try_clear_quarantine: false,
                };
            }
            Ok(_) => {}
        }

        let same_boot = match current_boot_id {
            Some(cur) if !cur.trim().is_empty() && !record_boot_id.trim().is_empty() => {
                cur == record_boot_id
            }
            _ => {
                let reason =
                    "cannot verify host boot_id during startup recovery; process ownership uncertain"
                        .to_owned();
                self.quarantine_slot_record(
                    slot,
                    Some(order_id.to_owned()),
                    Some(run_id.to_owned()),
                    Some(runner_name.to_owned()),
                    unknown_scope,
                    Some(job_dir.to_path_buf()),
                    &reason,
                );
                return Phase1Recovery::Resolved {
                    outcome: SlotRecoveryOutcome::Quarantined { reason },
                    try_clear_quarantine: false,
                };
            }
        };

        if !same_boot {
            // Verified reboot: every process from `record_boot_id` is positively absent.
            let outcome = self.finish_active_slot_recovery(
                slot,
                order_id,
                run_id,
                runner_name,
                record_boot_id,
                job_dir,
            );
            return Phase1Recovery::Resolved {
                outcome,
                try_clear_quarantine: false,
            };
        }

        let Some(uid) = runner_uid else {
            let reason = format!(
                "cannot verify {RUNNER_USER} uid {RUNNER_UID} ownership for leftover pgid {pgid} during startup recovery"
            );
            self.quarantine_slot_record(
                slot,
                Some(order_id.to_owned()),
                Some(run_id.to_owned()),
                Some(runner_name.to_owned()),
                unknown_scope,
                Some(job_dir.to_path_buf()),
                &reason,
            );
            return Phase1Recovery::Resolved {
                outcome: SlotRecoveryOutcome::Quarantined { reason },
                try_clear_quarantine: false,
            };
        };

        let deadline = Instant::now() + STARTUP_RECOVERY_CLEANUP_BUDGET;
        if let Err(reason) = self.verify_or_kill_recovery_pgid(pgid, uid, leader, deadline) {
            self.quarantine_slot_record(
                slot,
                Some(order_id.to_owned()),
                Some(run_id.to_owned()),
                Some(runner_name.to_owned()),
                known_scope,
                Some(job_dir.to_path_buf()),
                &reason,
            );
            return Phase1Recovery::Resolved {
                outcome: SlotRecoveryOutcome::Quarantined { reason },
                try_clear_quarantine: false,
            };
        }

        Phase1Recovery::PendingSameBootHostScan(PendingActiveRecovery {
            slot,
            order_id: order_id.to_owned(),
            run_id: run_id.to_owned(),
            runner_name: runner_name.to_owned(),
            boot_id: record_boot_id.to_owned(),
            job_dir: job_dir.to_path_buf(),
        })
    }

    fn finish_active_slot_recovery(
        &self,
        slot: SlotId,
        order_id: &str,
        run_id: &str,
        runner_name: &str,
        record_boot_id: &str,
        job_dir: &Path,
    ) -> SlotRecoveryOutcome {
        let scope = QuarantineScope::UnknownProcessSameBoot {
            boot_id: record_boot_id.to_owned(),
        };
        if let Err(reason) = self
            .validate_recovery_path(slot, run_id, runner_name, job_dir)
            .and_then(|()| self.remove_and_verify_dir_absent(job_dir))
            .and_then(|()| {
                self.store
                    .record_recovery(slot, order_id, run_id, runner_name)
            })
        {
            self.quarantine_slot_record(
                slot,
                Some(order_id.to_owned()),
                Some(run_id.to_owned()),
                Some(runner_name.to_owned()),
                scope,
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
                scope,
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

    fn validate_recovery_path(
        &self,
        slot: SlotId,
        run: &str,
        runner: &str,
        dir: &Path,
    ) -> Result<(), String> {
        if !valid_run_id(run)
            || !valid_runner_name(runner)
            || dir != self.expected_job_dir(slot, run)
        {
            return Err("inconsistent native slot cleanup identity".into());
        }
        Ok(())
    }

    /// Explicitly attempts to clear a quarantined slot after positively proving absence according
    /// to its [`QuarantineScope`] and verifying directory absence.
    ///
    /// - Never clears a same-boot `Starting`, escaped-pipe, or unknown-PGID quarantine unless zero
    ///   other slots are active AND host-wide inspection positively proves zero `ci-runner`
    ///   (UID 503) processes exist (or a verified reboot occurred).
    /// - Never signals uncertain processes; returns an error and leaves the slot quarantined if
    ///   positive absence cannot be proved.
    ///
    /// # Errors
    ///
    /// Returns [`ScalesetError::HostLockContended`] if another controller holds the canonical host
    /// lock, [`ScalesetError::CleanupUnverified`] if positive absence cannot be proved, or
    /// [`ScalesetError::StateError`] on persistence/probe failure.
    pub fn try_clear_quarantine(&self, slot: SlotId) -> Result<(), ScalesetError> {
        self.try_clear_quarantine_inner(slot, false, None)
    }

    fn try_clear_quarantine_inner(
        &self,
        slot: SlotId,
        during_startup_recovery: bool,
        expected_order: Option<&str>,
    ) -> Result<(), ScalesetError> {
        self.ensure_host_lock()?;

        let _clear_guard = self
            .quarantine_clear_lock
            .lock()
            .expect("scaleset quarantine clear lock poisoned");

        let (entry, any_active) = {
            let state = self.state.lock().expect("scaleset runtime lock poisoned");
            if !during_startup_recovery && state.phase == LifecyclePhase::Recovering {
                return Err(ScalesetError::StateError(
                    "cannot clear quarantine while startup recovery is running".into(),
                ));
            }
            let active = state
                .slots
                .iter()
                .any(|s| matches!(s, SlotEntry::Active(_)));
            let entry = match &state.slots[slot.index()] {
                SlotEntry::Quarantined(entry) => entry.clone(),
                SlotEntry::Free => return Ok(()),
                SlotEntry::Active(_) => {
                    return Err(ScalesetError::StateError(format!(
                        "{slot} is currently active, not quarantined"
                    )));
                }
            };
            if expected_order.is_some() && entry.order_id.as_deref() != expected_order {
                return Ok(());
            }
            (entry, active)
        };

        let identity = match (
            &entry.order_id,
            &entry.run_id,
            &entry.runner_name,
            &entry.job_dir,
        ) {
            (Some(order), Some(run), Some(runner), Some(dir)) => {
                self.validate_recovery_path(slot, run, runner, dir)
                    .map_err(ScalesetError::StateError)?;
                Some((order, run, runner))
            }
            (None, None, None, None) if matches!(entry.scope, QuarantineScope::UnknownBoot) => None,
            _ => {
                return Err(ScalesetError::StateError(
                    "incomplete quarantine record".into(),
                ));
            }
        };
        let current_boot = self
            .host
            .probe_host()
            .map_err(|err| ScalesetError::CleanupUnverified {
                slot,
                exit_code: None,
                detail: format!("cannot probe host boot_id to verify quarantine clear: {err}"),
            })?
            .boot_id;
        if current_boot.trim().is_empty() {
            return Err(ScalesetError::CleanupUnverified {
                slot,
                exit_code: None,
                detail: "host boot_id is empty; cannot verify quarantine clear".into(),
            });
        }

        let requires_zero_active_at_commit = match &entry.scope {
            QuarantineScope::KnownPgid { boot_id, .. }
            | QuarantineScope::UnknownProcessSameBoot { boot_id }
                if boot_id.trim().is_empty() =>
            {
                return Err(ScalesetError::StateError(
                    "missing quarantine boot identity".into(),
                ));
            }
            QuarantineScope::KnownPgid {
                pgid,
                boot_id,
                leader,
            } => {
                if current_boot == *boot_id {
                    let acct = self.host.probe_runner_account(RUNNER_USER).map_err(|err| {
                        ScalesetError::CleanupUnverified {
                            slot,
                            exit_code: None,
                            detail: format!("cannot verify {RUNNER_USER} account: {err}"),
                        }
                    })?;
                    let acct = verify_runner_account(acct).map_err(|err| {
                        ScalesetError::CleanupUnverified {
                            slot,
                            exit_code: None,
                            detail: format!(
                                "invalid runner account during quarantine clear: {err}"
                            ),
                        }
                    })?;
                    match self.host.inspect_process_group(*pgid, acct.uid, *leader) {
                        ProcessGroupState::Absent => {
                            self.require_positive_host_wide_runner_absence(slot, any_active)?;
                            true
                        }
                        ProcessGroupState::OwnedAlive => {
                            return Err(ScalesetError::CleanupUnverified {
                                slot,
                                exit_code: None,
                                detail: format!("process group {pgid} is still alive"),
                            });
                        }
                        ProcessGroupState::OwnedZombieOnly => {
                            return Err(ScalesetError::CleanupUnverified {
                                slot,
                                exit_code: None,
                                detail: format!(
                                    "process group {pgid} still has unreaped zombie members"
                                ),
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
                } else {
                    // Verified reboot: every process from `boot_id` is positively absent.
                    false
                }
            }
            QuarantineScope::UnknownProcessSameBoot { boot_id } => {
                if current_boot == *boot_id {
                    self.require_positive_host_wide_runner_absence(slot, any_active)?;
                    true
                } else {
                    // Verified reboot: every process from `boot_id` is positively absent.
                    false
                }
            }
            QuarantineScope::UnknownBoot => {
                self.require_positive_host_wide_runner_absence(slot, any_active)?;
                if entry.job_dir.is_none() {
                    match self.host.slot_dir_is_empty(&self.config.jobs_root, slot) {
                        Ok(true) => {}
                        Ok(false) => {
                            return Err(ScalesetError::CleanupUnverified {
                                slot,
                                exit_code: None,
                                detail: format!(
                                    "slot directory for {slot} is not empty after corrupt state"
                                ),
                            });
                        }
                        Err(err) => {
                            return Err(ScalesetError::CleanupUnverified {
                                slot,
                                exit_code: None,
                                detail: format!("cannot verify empty slot directory: {err}"),
                            });
                        }
                    }
                }
                true
            }
        };

        if let Some(job_dir) = &entry.job_dir
            && let Err(detail) = self.remove_and_verify_dir_absent(job_dir)
        {
            return Err(ScalesetError::CleanupUnverified {
                slot,
                exit_code: None,
                detail,
            });
        }

        let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
        if requires_zero_active_at_commit
            && state
                .slots
                .iter()
                .any(|s| matches!(s, SlotEntry::Active(_)))
        {
            return Err(ScalesetError::CleanupUnverified {
                slot,
                exit_code: None,
                detail:
                    "another slot became active while verifying unknown-PGID quarantine absence"
                        .into(),
            });
        }
        if let Some((order, run, runner)) = identity {
            self.store
                .record_recovery(slot, order, run, runner)
                .map_err(ScalesetError::StateError)?;
        }
        self.store
            .clear_slot(slot)
            .map_err(ScalesetError::StateError)?;
        if matches!(state.slots[slot.index()], SlotEntry::Quarantined(_)) {
            state.slots[slot.index()] = SlotEntry::Free;
        }
        Ok(())
    }

    /// Attempts read-only positive-absence verification and directory cleanup on any currently
    /// quarantined slot before job admission so slots stranded by transient helpers recover
    /// automatically once processes exit. Never signals any process and preserves uncertain
    /// quarantine durably on disk.
    fn try_clear_quarantined_slots_before_admission(&self) -> Vec<(SlotId, String)> {
        let quarantined_slots: Vec<SlotId> = {
            let state = self.state.lock().expect("scaleset runtime lock poisoned");
            SlotId::ALL
                .into_iter()
                .filter(|slot| matches!(state.slots[slot.index()], SlotEntry::Quarantined(_)))
                .collect()
        };
        if quarantined_slots.is_empty() {
            return Vec::new();
        }
        let mut blockers = Vec::new();
        for slot in quarantined_slots {
            match self.try_clear_quarantine_inner(slot, false, None) {
                Ok(()) => {
                    tracing::info!(
                        %slot,
                        "cleared quarantined macOS CI slot before job admission after positive absence verification"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        %slot,
                        blocker = %err,
                        recovery = OPERATOR_QUARANTINE_RECOVERY_HINT,
                        "quarantined macOS CI slot remained blocked before job admission"
                    );
                    blockers.push((slot, err.to_string()));
                }
            }
        }
        blockers
    }

    fn require_positive_host_wide_runner_absence(
        &self,
        slot: SlotId,
        any_active: bool,
    ) -> Result<(), ScalesetError> {
        if any_active {
            return Err(ScalesetError::CleanupUnverified {
                slot,
                exit_code: None,
                detail: "cannot positively prove unknown/escaped process absence on the same boot while another slot is active"
                    .into(),
            });
        }
        let acct = self.host.probe_runner_account(RUNNER_USER).map_err(|err| {
            ScalesetError::CleanupUnverified {
                slot,
                exit_code: None,
                detail: format!("cannot verify {RUNNER_USER} account: {err}"),
            }
        })?;
        let acct = verify_runner_account(acct).map_err(|err| ScalesetError::CleanupUnverified {
            slot,
            exit_code: None,
            detail: format!("invalid runner account for host-wide absence proof: {err}"),
        })?;
        match self.host.inspect_runner_processes(acct.uid, &[]) {
            RunnerProcessesState::None => Ok(()),
            RunnerProcessesState::SomeAlive => Err(ScalesetError::CleanupUnverified {
                slot,
                exit_code: None,
                detail: format!(
                    "processes owned by {RUNNER_USER} (uid {}) are still alive on this boot; refusing to clear unknown-PGID quarantine",
                    acct.uid
                ),
            }),
            RunnerProcessesState::Uncertain(detail) => Err(ScalesetError::CleanupUnverified {
                slot,
                exit_code: None,
                detail: format!(
                    "cannot positively prove absence of {RUNNER_USER} (uid {}) processes on this boot: {detail}",
                    acct.uid
                ),
            }),
        }
    }

    /// Called only while the macOS consumer holds the exclusive claim for this idle order.
    /// The Hub cannot send another job to trigger local recovery when both slots are blocked.
    /// Retry this order's quarantine here, then let its usual expired journal probe read the
    /// original failure with the new cleanup evidence. Never re-open the JIT payload.
    pub(crate) fn cancel_idle_order(
        &self,
        journal: &crate::journal::Journal,
        order: &str,
    ) -> Result<CancelOrderReply, String> {
        use crate::journal::Recall;
        use CancelOrderReply::{Fenced, Finished, Recovering};

        self.ensure_host_lock().map_err(|err| err.to_string())?;
        let kind = action::CI_SCALESET_RUN;
        let entry = journal.get(order).map_err(|err| err.to_string())?;
        if entry.as_ref().is_some_and(|e| e.kind != kind) {
            return Err("order kind mismatch".into());
        }

        let pending = {
            let state = self.state.lock().expect("scaleset runtime lock poisoned");
            SlotId::ALL.into_iter().find(|slot| {
                matches!(&state.slots[slot.index()],
                SlotEntry::Quarantined(q) if q.order_id.as_deref() == Some(order))
            })
        };
        let Some(entry) = entry else {
            // The common journal is pruned. A surviving native order is never a pre-start fence.
            if pending.is_some() || self.store.load_order(order)?.is_some() {
                return Ok(Recovering);
            }
            journal
                .put(
                    order,
                    kind,
                    &ActionResult::failure(Uuid::nil(), rpc::cancelled()),
                )
                .map_err(|err| err.to_string())?;
            return Ok(Fenced);
        };
        if let Some(slot) = pending {
            self.try_clear_quarantine_inner(slot, false, Some(order))
                .map_err(|err| err.to_string())?;
        }
        let ledger = self.store.load_order(order)?;
        let Some(LedgerRecord::Finished {
            order_id,
            run_id,
            runner_name,
            slot,
            cleanup_verified: true,
            ..
        }) = ledger
        else {
            // A genuine pre-start refusal or fence may have a receipt but no native ledger.
            return Ok(if ledger.is_none() && entry.result.is_some() {
                Finished
            } else {
                Recovering
            });
        };
        if order_id != order
            || !valid_runner_name(&runner_name)
            || !self.store.matches_run(order, &run_id, &runner_name, slot)?
        {
            return Ok(Recovering);
        }
        let Some(local_slot) = SlotId::ALL.get(usize::from(slot)) else {
            return Ok(Recovering);
        };
        if self
            .host
            .path_exists(&self.expected_job_dir(*local_slot, &run_id))?
        {
            return Ok(Recovering);
        }
        // A crash between saving the proof and removing the slot must be reconciled first.
        {
            let state = self.state.lock().expect("scaleset runtime lock poisoned");
            if state.phase == LifecyclePhase::Recovering
                || state.slots.iter().any(|s| match s {
                    SlotEntry::Active(a) => a.order_id == order || a.run_id == run_id,
                    SlotEntry::Quarantined(q) => {
                        q.order_id.as_deref() == Some(order) || q.run_id.as_ref() == Some(&run_id)
                    }
                    SlotEntry::Free => false,
                })
            {
                return Ok(Recovering);
            }
        }
        // recall turns a started at-most-once order into its normal interrupted failure.
        let Recall::Answer(mut result) =
            journal.recall(order, kind).map_err(|err| err.to_string())?
        else {
            return Ok(Recovering);
        };
        if result.ok {
            return Ok(Finished);
        }
        if !result.output.is_null() {
            let Ok(prior) = serde_json::from_value::<MacosCleanupEvidence>(result.output.clone())
            else {
                return Ok(Recovering);
            };
            if prior.run_id != run_id || prior.runner_name != runner_name {
                return Ok(Recovering);
            }
            if prior.cleanup_verified {
                return Ok(Finished);
            }
        }
        result.output = serde_json::to_value(MacosCleanupEvidence {
            run_id,
            runner_name,
            cleanup_verified: true,
            disposition: CleanupDisposition::RemovedAndAbsent,
        })
        .map_err(|err| err.to_string())?;
        journal
            .put(order, kind, &result)
            .map_err(|err| err.to_string())?;
        Ok(Finished)
    }

    /// Signals cancellation for one exact `order_id`, or durably fences it if it has not started.
    ///
    /// Acquires the canonical host-wide exclusive lock before reading or mutating any durable order
    /// state so a non-lock-holding controller cannot fence orders or race with the active
    /// controller. Never affects any other running order on the other host-wide slot.
    ///
    /// # Errors
    ///
    /// Returns [`ScalesetError::InvalidInput`] for an invalid order ID,
    /// [`ScalesetError::HostLockContended`] if another controller holds the canonical host lock, or
    /// [`ScalesetError::StateError`] if durable fencing fails.
    pub fn cancel_order(&self, order_id: &str) -> Result<CancelOrderReply, ScalesetError> {
        if !is_order_id(order_id) {
            return Err(ScalesetError::InvalidInput(
                "invalid order_id for cancellation".into(),
            ));
        }

        self.ensure_host_lock()?;

        let state = self.state.lock().expect("scaleset runtime lock poisoned");
        if let Some(handle) = state.active_cancels.get(order_id) {
            handle.trigger();
            return Ok(CancelOrderReply::Signaled);
        }

        match self
            .store
            .load_order(order_id)
            .map_err(ScalesetError::StateError)?
        {
            Some(LedgerRecord::Finished { .. }) => Ok(CancelOrderReply::Finished),
            Some(LedgerRecord::Started { .. }) => Ok(CancelOrderReply::Recovering),
            Some(LedgerRecord::Fenced { .. }) => Ok(CancelOrderReply::Fenced),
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
                Ok(CancelOrderReply::Fenced)
            }
        }
    }

    /// Handles an existing `operation.cancel` RPC call ([`rpc::CancelOrder`]) for a single order,
    /// returning the shared [`CancelOrderReply`] (`signaled`, `fenced`, `finished`, or
    /// `recovering`).
    ///
    /// # Errors
    ///
    /// Returns a coded error string matching [`rpc::Handler::cancel_order`] (`validation.failed`
    /// or `operation.cancel_failed`).
    pub fn cancel_order_rpc(&self, call: rpc::CancelOrder) -> Result<CancelOrderReply, String> {
        self.cancel_order(&call.id).map_err(|err| match err {
            ScalesetError::InvalidInput(_) => "validation.failed: invalid order id".to_owned(),
            other => format!("operation.cancel_failed: {other}"),
        })
    }

    /// Executes one opened [`action::CI_SCALESET_RUN`] order payload through this runner,
    /// immediately zeroizing `params` before execution begins.
    ///
    /// - Rejects [`RunAssignment::LinuxIncus`] immediately with [`TARGET_MISMATCH_CODE`] and no
    ///   cleanup evidence without touching the host lock or slots.
    /// - Borrows [`super::types::CommonAssignment`] from [`RunAssignment::MacosNative`], executes
    ///   via the evidence-checked execution path, and maps outcomes into redacted [`ActionResult`]
    ///   receipts carrying [`super::types::MacosRunResult`] on success or [`MacosCleanupEvidence`]
    ///   only when absence was durably proved under canonical ownership and the runtime state lock
    ///   or via verified teardown (and `Value::Null` otherwise so quarantine stays active).
    #[must_use]
    pub fn execute_order_action(
        &self,
        order_id: &str,
        action_id: Uuid,
        params: &mut serde_json::Value,
    ) -> ActionResult {
        self.execute_order_action_with_cancel(order_id, action_id, params, None)
    }

    /// Executes one opened [`action::CI_SCALESET_RUN`] order payload while observing an external
    /// in-flight cancellation flag (bridged from [`crate::macos::orders::InFlight`]) with zero race
    /// window between order claim and slot acquisition.
    #[must_use]
    pub fn execute_order_action_with_cancel(
        &self,
        order_id: &str,
        action_id: Uuid,
        params: &mut serde_json::Value,
        external_cancel: Option<Arc<AtomicBool>>,
    ) -> ActionResult {
        let parsed = RunAssignment::deserialize(&*params);
        orbit_proto::seal::zeroize_value(params);
        *params = serde_json::Value::Null;
        let assignment = match parsed {
            Ok(assignment) => assignment,
            Err(err) => {
                let msg = orbit_redact::redact_credentials(&format!(
                    "invalid ci.scaleset_run parameters: {err}"
                ));
                return ActionResult::failure(
                    action_id,
                    ActionError::coded("ci.scaleset_input_invalid", msg),
                );
            }
        };
        let req = match assignment {
            RunAssignment::MacosNative(req) => req,
            RunAssignment::LinuxIncus(_) => {
                return ActionResult::failure(
                    action_id,
                    ActionError::coded(
                        TARGET_MISMATCH_CODE,
                        "ci.scaleset_run target 'linux_incus' is not supported on a native macOS Orbit Agent",
                    ),
                );
            }
        };
        let common = req.common();
        let job = JobAssignment::from_common(order_id, common);
        match self.execute_inner(job, external_cancel.as_ref()) {
            Ok(outcome) => {
                let result = outcome.into_macos_result(common.run_id, common.runner_name);
                match serde_json::to_value(result) {
                    Ok(mut output) => {
                        orbit_redact::redact_command_output(action::CI_SCALESET_RUN, &mut output);
                        ActionResult::success(action_id, output)
                    }
                    Err(err) => ActionResult::failure(
                        action_id,
                        ActionError::from(orbit_redact::redact_credentials(&err.to_string())),
                    ),
                }
            }
            Err(ExecutionFailure {
                error,
                cleanup_disposition,
            }) => {
                let jit_secret = common.jit_config.expose();
                let redacted = error.into_action_error().map_message(|text| {
                    let mut needles = vec![jit_secret.to_owned()];
                    let without_jit = orbit_redact::redact_values(&text, &needles);
                    for needle in &mut needles {
                        needle.zeroize();
                    }
                    orbit_redact::redact_credentials(&without_jit)
                });
                let evidence = cleanup_disposition.and_then(|disposition| {
                    serde_json::to_value(MacosCleanupEvidence {
                        run_id: common.run_id.to_owned(),
                        runner_name: common.runner_name.to_owned(),
                        cleanup_verified: true,
                        disposition,
                    })
                    .ok()
                });
                match evidence {
                    Some(output) => ActionResult::failure_with_output(action_id, redacted, output),
                    None => ActionResult::failure(action_id, redacted),
                }
            }
        }
    }

    /// Executes one borrowed [`JobAssignment`] on an available fixed host-wide slot.
    ///
    /// # Errors
    ///
    /// Returns a typed [`ScalesetError`] on invalid input, disabled/untrusted/unsupported host,
    /// unverified production bootstrap, host-lock contention, full slots (`ci.slots_exhausted`,
    /// third waits upstream), replay refusal, cancellation, startup failure, timeout, execution
    /// failure, or unverified cleanup (which durably quarantines the slot).
    pub fn execute(&self, assignment: JobAssignment<'_>) -> Result<JobOutcome, ScalesetError> {
        self.execute_inner(assignment, None)
            .map_err(|failure| failure.error)
    }

    fn execute_inner(
        &self,
        assignment: JobAssignment<'_>,
        external_cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<JobOutcome, ExecutionFailure> {
        assignment
            .validate(&self.config.timeout_bounds)
            .map_err(|msg| {
                ExecutionFailure::unverified(ScalesetError::InvalidInput(msg.to_owned()))
            })?;

        if let Err(err) = verify_config(&self.config) {
            return Err(self.pre_claim_failure(&assignment, err, false));
        }

        self.ensure_host_lock()
            .map_err(ExecutionFailure::unverified)?;

        // Enforce durable + in-flight duplicate exclusion and cancellation fencing BEFORE running
        // any host/bootstrap preflight checks, keeping `(order_id, run_id)` excluded continuously
        // from before preflight through cleanup.
        let preflight = self.enter_preflight(&assignment, external_cancel)?;

        if let Err(err) = self.host.verify_production_bootstrap(
            &self.config.runner_entrypoint,
            &self.config.runner_source_dir,
        ) {
            return Err(self.pre_claim_failure(
                &assignment,
                ScalesetError::UnsupportedProductionBootstrap(err),
                true,
            ));
        }

        if preflight.cancel.is_cancelled() {
            return Err(self.preflight_cancelled(&assignment));
        }

        let primary_user = match self.config.primary_user.as_deref() {
            Some(name) => {
                let probed = match self.host.probe_primary_user(name) {
                    Ok(acct) => acct,
                    Err(err) => {
                        return Err(self.pre_claim_failure(
                            &assignment,
                            ScalesetError::InvalidRunnerAccount(format!(
                                "probe primary_user '{name}': {err}"
                            )),
                            true,
                        ));
                    }
                };
                match verify_primary_user(Some(name), probed) {
                    Ok(acct) => acct,
                    Err(err) => return Err(self.pre_claim_failure(&assignment, err, true)),
                }
            }
            None => None,
        };

        let profile = self.host.probe_host().map_err(|err| {
            ExecutionFailure::unverified(ScalesetError::StateError(format!(
                "probe host profile: {err}"
            )))
        })?;
        if let Err(err) = verify_host_profile(&profile, primary_user.as_ref()) {
            return Err(match err {
                ScalesetError::StateError(_) => ExecutionFailure::unverified(err),
                other => self.pre_claim_failure(&assignment, other, true),
            });
        }

        let account = match self.host.probe_runner_account(RUNNER_USER) {
            Ok(account) => account,
            Err(err) => {
                return Err(self.pre_claim_failure(
                    &assignment,
                    ScalesetError::InvalidRunnerAccount(format!("probe account: {err}")),
                    true,
                ));
            }
        };
        let account = match verify_runner_account(account) {
            Ok(account) => account,
            Err(err) => return Err(self.pre_claim_failure(&assignment, err, true)),
        };

        if let Err(err) = verify_no_home_overlap(&self.config, &account, primary_user.as_ref()) {
            return Err(self.pre_claim_failure(&assignment, err, true));
        }

        if let Err(err) = self
            .host
            .verify_personal_home_isolation(&account, primary_user.as_ref())
        {
            return Err(self.pre_claim_failure(
                &assignment,
                ScalesetError::PersonalHomeNotIsolated(err),
                true,
            ));
        }

        let entrypoint = match self
            .host
            .verify_runner_entrypoint(&self.config.runner_entrypoint)
        {
            Ok(entrypoint) => entrypoint,
            Err(err) => {
                return Err(self.pre_claim_failure(
                    &assignment,
                    ScalesetError::UntrustedRunnerInstall(err),
                    true,
                ));
            }
        };

        let runner_source = match self
            .host
            .verify_runner_source(&self.config.runner_source_dir)
        {
            Ok(runner_source) => runner_source,
            Err(err) => {
                return Err(self.pre_claim_failure(
                    &assignment,
                    ScalesetError::UntrustedRunnerInstall(err),
                    true,
                ));
            }
        };

        if let Err(err) = self.host.verify_jobs_root(&self.config.jobs_root) {
            return Err(self.pre_claim_failure(
                &assignment,
                ScalesetError::UntrustedRunnerInstall(err),
                true,
            ));
        }

        if preflight.cancel.is_cancelled() {
            return Err(self.preflight_cancelled(&assignment));
        }

        // Before admitting a new job, re-verify any quarantined slots so transient helpers that
        // exited after an earlier cleanup deadline recover cleanly without stranding the node.
        let quarantine_blockers = self.try_clear_quarantined_slots_before_admission();

        let claim = self.claim_slot(
            preflight,
            &assignment,
            &profile.boot_id,
            &quarantine_blockers,
        )?;

        if claim.cancel.is_cancelled() {
            return self
                .abort_before_spawn(claim, None, PreSpawnAbort::Cancelled)
                .map_err(ExecutionFailure::from_teardown);
        }
        let job_dirs = match self.host.prepare_job_dirs(
            &self.config.jobs_root,
            claim.slot,
            assignment.run_id,
            &runner_source,
            &account,
        ) {
            Ok(dirs) => dirs,
            Err(err) => {
                let expected_dir = self.expected_job_dir(claim.slot, assignment.run_id);
                return self
                    .abort_before_spawn(
                        claim,
                        Some(expected_dir),
                        PreSpawnAbort::StartupFailed(err),
                    )
                    .map_err(ExecutionFailure::from_teardown);
            }
        };

        if claim.cancel.is_cancelled() {
            return self
                .abort_before_spawn(claim, Some(job_dirs.root), PreSpawnAbort::Cancelled)
                .map_err(ExecutionFailure::from_teardown);
        }

        let spec = build_spawn_spec(entrypoint, &assignment, claim.slot, &job_dirs, &account);
        self.set_active_pgid_state(claim.slot, &claim.run_id, ActivePgid::Spawning);
        let spawned = match self.host.spawn_runner(&spec) {
            Ok(spawned) => spawned,
            Err(err) => {
                return self
                    .abort_before_spawn(
                        claim,
                        Some(job_dirs.root),
                        PreSpawnAbort::StartupFailed(format!("spawn runner: {err}")),
                    )
                    .map_err(ExecutionFailure::from_teardown);
            }
        };

        let start_time = self.host.process_start_time(spawned.pid);
        let leader = start_time.map(|t| (spawned.pid, t));

        // Persist Active{pid, pgid, start_time} durably before waiting.
        if let Err(err) =
            self.record_active_pgid(&claim, &job_dirs, spawned.pid, spawned.pgid, start_time)
        {
            self.set_active_pgid_state(claim.slot, &claim.run_id, ActivePgid::Pinned(spawned.pgid));
            let cleanup_deadline = Instant::now() + assignment.timeouts.cleanup;
            let mut spawned = spawned;
            let pre_reap = self
                .kill_pgid_before_reap(spawned.pgid, spawned.pid, account.uid, cleanup_deadline)
                .err();
            self.set_active_pgid_state(
                claim.slot,
                &claim.run_id,
                ActivePgid::Reaping(spawned.pgid),
            );
            let reaped = bounded_try_wait(&mut spawned.child, cleanup_deadline);
            self.set_active_pgid_state(
                claim.slot,
                &claim.run_id,
                ActivePgid::Drained(spawned.pgid),
            );
            let cleanup = self.finalize_post_reap_cleanup(
                claim.slot,
                spawned.pgid,
                account.uid,
                leader,
                &job_dirs.root,
                pre_reap,
                reaped.is_ok(),
                false,
                &claim.boot_id,
                assignment.timeouts.cleanup,
                cleanup_deadline,
            );
            return self
                .settle_execution_failure(
                    claim,
                    job_dirs.root,
                    cleanup,
                    FailedRun::StartupFailed(format!("persist active slot state: {err}")),
                )
                .map_err(ExecutionFailure::from_teardown);
        }

        let run_result = self.drive_process(
            claim.slot,
            &claim.run_id,
            spawned,
            &assignment,
            &claim.cancel,
            account.uid,
        );
        let cleanup = self.finalize_post_reap_cleanup(
            claim.slot,
            run_result.pgid,
            account.uid,
            leader,
            &job_dirs.root,
            run_result.pre_reap_error,
            run_result.child_reaped,
            run_result.escaped_pipe_open,
            &claim.boot_id,
            assignment.timeouts.cleanup,
            run_result.cleanup_deadline,
        );

        let redacted_tail =
            redact_runner_output(&run_result.raw_output, assignment.jit_config.expose());

        let settled = match run_result.stop {
            RunStop::Exited(exit_code) => {
                self.settle_normal_exit(claim, job_dirs.root, cleanup, exit_code, redacted_tail)
            }
            RunStop::Cancelled => self.settle_execution_failure(
                claim,
                job_dirs.root,
                cleanup,
                FailedRun::Cancelled("cancelled by order".into()),
            ),
            RunStop::TimedOut => self.settle_execution_failure(
                claim,
                job_dirs.root,
                cleanup,
                FailedRun::TimedOut {
                    timeout: assignment.timeouts.run,
                    output_tail: redacted_tail,
                },
            ),
            RunStop::WaitFailed(detail) => self.settle_execution_failure(
                claim,
                job_dirs.root,
                cleanup,
                FailedRun::ExecFailed(detail),
            ),
        };
        settled.map_err(ExecutionFailure::from_teardown)
    }

    fn pre_claim_failure(
        &self,
        assignment: &JobAssignment<'_>,
        error: ScalesetError,
        allow_own_preflight: bool,
    ) -> ExecutionFailure {
        let state = self.state.lock().expect("scaleset runtime lock poisoned");
        let disposition = self
            .prove_not_created_locked(&state, assignment, allow_own_preflight)
            .then_some(CleanupDisposition::NotCreated);
        ExecutionFailure::with_disposition(error, disposition)
    }

    fn preflight_cancelled(&self, assignment: &JobAssignment<'_>) -> ExecutionFailure {
        let state = self.state.lock().expect("scaleset runtime lock poisoned");
        let proved = self.prove_not_created_locked(&state, assignment, true);
        let disposition = proved.then_some(CleanupDisposition::NotCreated);
        let detail = if proved {
            "order was cancelled during preflight before execution started".into()
        } else {
            "order was cancelled during preflight; durable absence could not be verified".into()
        };
        ExecutionFailure::with_disposition(
            ScalesetError::Cancelled {
                cleanup_verified: proved,
                disposition,
                quarantined_slot: None,
                detail,
            },
            disposition,
        )
    }

    /// Enforces durable and in-flight duplicate exclusion + cancellation fencing BEFORE any host
    /// or bootstrap preflight probe runs, holding `(order_id, run_id)` excluded continuously until
    /// `claim_slot` transfers ownership into a slot or the returned [`PreflightGuard`] drops.
    fn enter_preflight<'a>(
        &'a self,
        assignment: &JobAssignment<'_>,
        external_cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<PreflightGuard<'a, H>, ExecutionFailure> {
        let mut state = self.state.lock().expect("scaleset runtime lock poisoned");

        if state.phase == LifecyclePhase::Recovering {
            return Err(ExecutionFailure::unverified(ScalesetError::StateError(
                "cannot admit jobs while startup recovery is running".into(),
            )));
        }

        // Refuse duplicate in-preflight, active, or slot-tracked order_id or run_id.
        if state.in_preflight_orders.contains(assignment.order_id)
            || state.active_cancels.contains_key(assignment.order_id)
            || state.slots.iter().any(|entry| match entry {
                SlotEntry::Active(active) => active.order_id == assignment.order_id,
                SlotEntry::Quarantined(q) => q.order_id.as_deref() == Some(assignment.order_id),
                SlotEntry::Free => false,
            })
        {
            return Err(ExecutionFailure::unverified(ScalesetError::ReplayRefused {
                code: "ci.scaleset_duplicate_order",
                detail: format!("order {} is already running", assignment.order_id),
            }));
        }
        if state.in_preflight_runs.contains(assignment.run_id)
            || state.slots.iter().any(|entry| match entry {
                SlotEntry::Active(active) => active.run_id == assignment.run_id,
                SlotEntry::Quarantined(q) => q.run_id.as_deref() == Some(assignment.run_id),
                SlotEntry::Free => false,
            })
        {
            return Err(ExecutionFailure::unverified(ScalesetError::ReplayRefused {
                code: "ci.scaleset_replay_refused",
                detail: format!("run {} is already running", assignment.run_id),
            }));
        }

        // Check durable order fence / replay ledger (fail closed on corrupt/unreadable ledger).
        match self
            .store
            .load_order(assignment.order_id)
            .map_err(|err| ExecutionFailure::unverified(ScalesetError::StateError(err)))?
        {
            Some(LedgerRecord::Fenced { .. }) => {
                let proved = self.prove_not_created_locked(&state, assignment, false);
                let disposition = proved.then_some(CleanupDisposition::NotCreated);
                let detail = if proved {
                    "order was cancelled before execution started".into()
                } else {
                    "order was cancelled before execution started; durable absence could not be verified"
                        .into()
                };
                return Err(ExecutionFailure::with_disposition(
                    ScalesetError::Cancelled {
                        cleanup_verified: proved,
                        disposition,
                        quarantined_slot: None,
                        detail,
                    },
                    disposition,
                ));
            }
            Some(LedgerRecord::Started { .. }) => {
                return Err(ExecutionFailure::unverified(ScalesetError::ReplayRefused {
                    code: "ci.scaleset_interrupted",
                    detail: format!(
                        "order {} already started in an earlier run; one-use JIT config cannot be replayed",
                        assignment.order_id
                    ),
                }));
            }
            Some(LedgerRecord::Finished { .. }) => {
                return Err(ExecutionFailure::unverified(ScalesetError::ReplayRefused {
                    code: "ci.scaleset_replay_refused",
                    detail: format!(
                        "order {} already finished; one-use JIT config cannot be replayed",
                        assignment.order_id
                    ),
                }));
            }
            None => {}
        }

        if self
            .store
            .has_run(assignment.run_id)
            .map_err(|err| ExecutionFailure::unverified(ScalesetError::StateError(err)))?
        {
            return Err(ExecutionFailure::unverified(ScalesetError::ReplayRefused {
                code: "ci.scaleset_replay_refused",
                detail: format!(
                    "run {} was already recorded on this host; one-use JIT config cannot be replayed",
                    assignment.run_id
                ),
            }));
        }

        // Fail closed immediately before preflight if any durable slot file on disk is corrupt.
        for slot in SlotId::ALL {
            if let SlotLoad::Corrupt(detail) = self.store.load_slot(slot) {
                return Err(ExecutionFailure::unverified(ScalesetError::StateError(
                    format!("ambiguous durable slot state for {slot}: {detail}"),
                )));
            }
        }

        let cancel = Arc::new(OrderCancelHandle::new());
        state
            .in_preflight_orders
            .insert(assignment.order_id.to_owned());
        state.in_preflight_runs.insert(assignment.run_id.to_owned());
        state
            .active_cancels
            .insert(assignment.order_id.to_owned(), Arc::clone(&cancel));

        if external_cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            cancel.trigger();
            let proved = self.prove_not_created_locked(&state, assignment, true);
            let disposition = proved.then_some(CleanupDisposition::NotCreated);
            state.in_preflight_orders.remove(assignment.order_id);
            state.in_preflight_runs.remove(assignment.run_id);
            state.active_cancels.remove(assignment.order_id);
            let detail = if proved {
                "order was cancelled before preflight started".into()
            } else {
                "order was cancelled before preflight started; durable absence could not be verified"
                    .into()
            };
            return Err(ExecutionFailure::with_disposition(
                ScalesetError::Cancelled {
                    cleanup_verified: proved,
                    disposition,
                    quarantined_slot: None,
                    detail,
                },
                disposition,
            ));
        }

        Ok(PreflightGuard {
            runner: self,
            order_id: assignment.order_id.to_owned(),
            run_id: assignment.run_id.to_owned(),
            cancel,
            disarmed: false,
        })
    }

    /// Positively proves durable absence (`NotCreated`) for `assignment` while holding both
    /// canonical host ownership (`state.host_lock.is_some()`) and the runtime state lock.
    ///
    /// Never acquires `host_lock` or creates any files/directories. Returns `false` whenever
    /// canonical ownership is absent, startup recovery is running, any slot is quarantined or
    /// corrupt/inconsistent on disk, `order_id` or `run_id` is active or recorded as started or
    /// finished, any durable state read fails, or any per-slot job directory exists or cannot be
    /// safely inspected.
    fn prove_not_created_locked(
        &self,
        state: &RuntimeState,
        assignment: &JobAssignment<'_>,
        allow_own_preflight: bool,
    ) -> bool {
        if state.host_lock.is_none() || state.phase == LifecyclePhase::Recovering {
            return false;
        }
        let own_preflight = allow_own_preflight
            && state.in_preflight_orders.contains(assignment.order_id)
            && state.in_preflight_runs.contains(assignment.run_id);
        if !own_preflight
            && (state.active_cancels.contains_key(assignment.order_id)
                || state.in_preflight_orders.contains(assignment.order_id)
                || state.in_preflight_runs.contains(assignment.run_id))
        {
            return false;
        }

        for slot in SlotId::ALL {
            match &state.slots[slot.index()] {
                SlotEntry::Free => {
                    if !matches!(self.store.load_slot(slot), SlotLoad::Absent) {
                        return false;
                    }
                }
                SlotEntry::Active(active) => {
                    if active.order_id == assignment.order_id || active.run_id == assignment.run_id
                    {
                        return false;
                    }
                    match self.store.load_slot(slot) {
                        SlotLoad::Absent => {
                            // Allowed only while an unrelated active slot is mid-`release_slot`
                            // right after clearing its durable slot file.
                        }
                        SlotLoad::Present(
                            SlotRecord::Starting {
                                order_id, run_id, ..
                            }
                            | SlotRecord::Active {
                                order_id, run_id, ..
                            },
                        ) => {
                            if order_id != active.order_id || run_id != active.run_id {
                                return false;
                            }
                        }
                        SlotLoad::Present(SlotRecord::Quarantined { .. })
                        | SlotLoad::Corrupt(_) => {
                            return false;
                        }
                    }
                }
                SlotEntry::Quarantined(_) => return false,
            }
        }

        match self.store.load_order(assignment.order_id) {
            Ok(None) => {}
            Ok(Some(LedgerRecord::Fenced { order_id, .. })) if order_id == assignment.order_id => {}
            Ok(Some(_)) | Err(_) => return false,
        }

        match self.store.has_run(assignment.run_id) {
            Ok(false) => {}
            Ok(true) | Err(_) => return false,
        }

        for slot in SlotId::ALL {
            let job_dir = self.expected_job_dir(slot, assignment.run_id);
            match self.host.path_exists(&job_dir) {
                Ok(false) => {}
                Ok(true) | Err(_) => return false,
            }
        }

        true
    }

    fn expected_job_dir(&self, slot: SlotId, run_id: &str) -> std::path::PathBuf {
        self.config.jobs_root.join(slot.label()).join(run_id)
    }

    fn claim_slot(
        &self,
        mut preflight: PreflightGuard<'_, H>,
        assignment: &JobAssignment<'_>,
        boot_id: &str,
        quarantine_blockers: &[(SlotId, String)],
    ) -> Result<SlotClaim, ExecutionFailure> {
        let mut state = self.state.lock().expect("scaleset runtime lock poisoned");

        if state.phase == LifecyclePhase::Recovering {
            return Err(ExecutionFailure::unverified(ScalesetError::StateError(
                "cannot admit jobs while startup recovery is running".into(),
            )));
        }

        if preflight.cancel.is_cancelled() {
            let proved = self.prove_not_created_locked(&state, assignment, true);
            let disposition = proved.then_some(CleanupDisposition::NotCreated);
            let detail = if proved {
                "order was cancelled before execution started".into()
            } else {
                "order was cancelled before execution started; durable absence could not be verified"
                    .into()
            };
            return Err(ExecutionFailure::with_disposition(
                ScalesetError::Cancelled {
                    cleanup_verified: proved,
                    disposition,
                    quarantined_slot: None,
                    detail,
                },
                disposition,
            ));
        }

        // Refuse duplicate slot-tracked order_id or run_id.
        if state.slots.iter().any(|entry| match entry {
            SlotEntry::Active(active) => active.order_id == assignment.order_id,
            SlotEntry::Quarantined(q) => q.order_id.as_deref() == Some(assignment.order_id),
            SlotEntry::Free => false,
        }) {
            return Err(ExecutionFailure::unverified(ScalesetError::ReplayRefused {
                code: "ci.scaleset_duplicate_order",
                detail: format!("order {} is already running", assignment.order_id),
            }));
        }
        if state.slots.iter().any(|entry| match entry {
            SlotEntry::Active(active) => active.run_id == assignment.run_id,
            SlotEntry::Quarantined(q) => q.run_id.as_deref() == Some(assignment.run_id),
            SlotEntry::Free => false,
        }) {
            return Err(ExecutionFailure::unverified(ScalesetError::ReplayRefused {
                code: "ci.scaleset_replay_refused",
                detail: format!("run {} is already running", assignment.run_id),
            }));
        }

        // Re-check durable order fence / replay ledger right before slot claim.
        match self
            .store
            .load_order(assignment.order_id)
            .map_err(|err| ExecutionFailure::unverified(ScalesetError::StateError(err)))?
        {
            Some(LedgerRecord::Fenced { .. }) => {
                let proved = self.prove_not_created_locked(&state, assignment, true);
                let disposition = proved.then_some(CleanupDisposition::NotCreated);
                let detail = if proved {
                    "order was cancelled before execution started".into()
                } else {
                    "order was cancelled before execution started; durable absence could not be verified"
                        .into()
                };
                return Err(ExecutionFailure::with_disposition(
                    ScalesetError::Cancelled {
                        cleanup_verified: proved,
                        disposition,
                        quarantined_slot: None,
                        detail,
                    },
                    disposition,
                ));
            }
            Some(LedgerRecord::Started { .. }) => {
                return Err(ExecutionFailure::unverified(ScalesetError::ReplayRefused {
                    code: "ci.scaleset_interrupted",
                    detail: format!(
                        "order {} already started in an earlier run; one-use JIT config cannot be replayed",
                        assignment.order_id
                    ),
                }));
            }
            Some(LedgerRecord::Finished { .. }) => {
                return Err(ExecutionFailure::unverified(ScalesetError::ReplayRefused {
                    code: "ci.scaleset_replay_refused",
                    detail: format!(
                        "order {} already finished; one-use JIT config cannot be replayed",
                        assignment.order_id
                    ),
                }));
            }
            None => {}
        }

        if self
            .store
            .has_run(assignment.run_id)
            .map_err(|err| ExecutionFailure::unverified(ScalesetError::StateError(err)))?
        {
            return Err(ExecutionFailure::unverified(ScalesetError::ReplayRefused {
                code: "ci.scaleset_replay_refused",
                detail: format!(
                    "run {} was already recorded on this host; one-use JIT config cannot be replayed",
                    assignment.run_id
                ),
            }));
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
            if active == 0 && quarantined > 0 {
                let mut diagnostics = state.snapshot().quarantine_diagnostics();
                for (blocked_slot, blocker) in quarantine_blockers {
                    diagnostics.push(format!("{blocked_slot} clear check: {blocker}"));
                }
                let detail = format!(
                    "{}; {OPERATOR_QUARANTINE_RECOVERY_HINT}",
                    diagnostics.join(" | ")
                );
                return Err(ExecutionFailure::unverified(
                    ScalesetError::SlotsQuarantined {
                        quarantined,
                        detail,
                    },
                ));
            }
            let disposition = self
                .prove_not_created_locked(&state, assignment, true)
                .then_some(CleanupDisposition::NotCreated);
            return Err(ExecutionFailure::with_disposition(
                ScalesetError::SlotsFull {
                    active,
                    quarantined,
                },
                disposition,
            ));
        };

        let started_at = Utc::now();
        let job_dir = self.expected_job_dir(slot, assignment.run_id);

        match self.store.record_run_started(
            assignment.run_id,
            assignment.order_id,
            assignment.runner_name,
            slot,
            started_at,
        ) {
            Ok(()) => {}
            Err(RunRecordError::AlreadyRecorded) => {
                return Err(ExecutionFailure::unverified(ScalesetError::ReplayRefused {
                    code: "ci.scaleset_replay_refused",
                    detail: format!(
                        "run {} was already recorded on this host",
                        assignment.run_id
                    ),
                }));
            }
            Err(RunRecordError::Io(err)) => {
                return Err(ExecutionFailure::unverified(ScalesetError::StateError(err)));
            }
        }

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
            .map_err(|err| ExecutionFailure::unverified(ScalesetError::StateError(err)))?;

        // Once any job is admitted, one-time startup recovery is permanently closed.
        state.phase = LifecyclePhase::Running;

        // Atomically transfer ownership of the cancel handle from `PreflightGuard` to `SlotClaim`.
        let cancel = preflight.disarm_locked(&mut state);
        state.slots[slot.index()] = SlotEntry::Active(ActiveEntry {
            order_id: assignment.order_id.to_owned(),
            run_id: assignment.run_id.to_owned(),
            runner_name: assignment.runner_name.to_owned(),
            pgid: ActivePgid::PreSpawn,
            started_at,
        });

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

    fn set_active_pgid_state(&self, slot: SlotId, run_id: &str, pgid_state: ActivePgid) {
        let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
        if let SlotEntry::Active(active) = &mut state.slots[slot.index()]
            && active.run_id == run_id
        {
            active.pgid = pgid_state;
        }
    }

    fn record_active_pgid(
        &self,
        claim: &SlotClaim,
        job_dirs: &JobDirs,
        pid: u32,
        pgid: i32,
        process_start_time: Option<u64>,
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
                process_start_time,
                job_dir: job_dirs.root.clone(),
                started_at: claim.started_at,
            },
        )?;
        self.set_active_pgid_state(claim.slot, &claim.run_id, ActivePgid::Pinned(pgid));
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
        let cleanup_ok = dir_result.and_then(|()| self.release_slot(&claim, None));
        if let Err(err) = &cleanup_ok {
            let scope = QuarantineScope::UnknownProcessSameBoot {
                boot_id: claim.boot_id.clone(),
            };
            let dir = self.expected_job_dir(claim.slot, &claim.run_id);
            self.quarantine_claim(&claim, scope, Some(dir), None, err);
        }
        match (reason, cleanup_ok) {
            (PreSpawnAbort::Cancelled, Ok(())) => Err(ScalesetError::Cancelled {
                cleanup_verified: true,
                disposition: Some(if maybe_dir.is_some() {
                    CleanupDisposition::RemovedAndAbsent
                } else {
                    CleanupDisposition::NotCreated
                }),
                quarantined_slot: None,
                detail: "cancelled before runner process spawned".into(),
            }),
            (PreSpawnAbort::Cancelled, Err(err)) => Err(ScalesetError::Cancelled {
                cleanup_verified: false,
                disposition: None,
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
        slot: SlotId,
        run_id: &str,
        mut spawned: SpawnedProcess,
        assignment: &JobAssignment<'_>,
        cancel: &Arc<OrderCancelHandle>,
        runner_uid: u32,
    ) -> DrivenProcess {
        let pgid = spawned.pgid;
        let pid = spawned.pid;
        let (tx, inbox) = mpsc::channel::<WaitEvent>();
        let stop_io = Arc::new(AtomicBool::new(false));
        let run_deadline = Instant::now() + assignment.timeouts.run;

        // Feed the one-use JIT config over the private anonymous stdin pipe with bounded poll/write,
        // then close and zeroize the buffer.
        let stdin_handle = spawned.child.stdin.take().map(|pipe| {
            let secret_line =
                Zeroizing::new(format!("{}\n", assignment.jit_config.expose()).into_bytes());
            let stop_stdin = Arc::clone(&stop_io);
            let stdin_deadline = run_deadline.min(Instant::now() + STDIN_WRITE_MAX_WAIT);
            spawn_bounded_stdin_writer(pipe, secret_line, stop_stdin, stdin_deadline)
        });

        let stdout_buf = Arc::new(Mutex::new(BoundedTail::new(MAX_OUTPUT_TAIL_BYTES)));
        let stderr_buf = Arc::new(Mutex::new(BoundedTail::new(MAX_OUTPUT_TAIL_BYTES)));
        let stop_draining = Arc::new(AtomicBool::new(false));
        let mut open_pipes = 0_usize;

        let stdout_handle = spawned.child.stdout.take().map(|pipe| {
            open_pipes += 1;
            spawn_bounded_pipe_drainer(
                pipe,
                Arc::clone(&stdout_buf),
                tx.clone(),
                Arc::clone(&stop_draining),
            )
        });
        let stderr_handle = spawned.child.stderr.take().map(|pipe| {
            open_pipes += 1;
            spawn_bounded_pipe_drainer(
                pipe,
                Arc::clone(&stderr_buf),
                tx.clone(),
                Arc::clone(&stop_draining),
            )
        });

        let exit_watcher = spawn_exit_watcher(pid, tx.clone());
        cancel.attach_sender(tx);

        let mut child_exited = false;
        let stop_reason = wait_until_done(
            &inbox,
            cancel,
            run_deadline,
            &mut child_exited,
            &mut open_pipes,
        );

        // Terminate the entire process group BEFORE reaping `spawned.child`. Because `spawned.child`
        // has not been reaped yet, `pgid == pid` stays pinned by its zombie and cannot be recycled
        // by the kernel to an unrelated process.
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

        // Verify all other members of `pgid` are dead BEFORE reaping the leader zombie so we never
        // send a signal after `pgid` could be recycled.
        let pre_reap_error = self
            .kill_pgid_before_reap(pgid, pid, runner_uid, cleanup_deadline)
            .err();

        // Wait bounded for stdout/stderr pipes to reach EOF after the process group is dead.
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

        // Always stop and join bounded I/O helper threads so no thread or read FD leaks.
        stop_io.store(true, Ordering::Release);
        stop_draining.store(true, Ordering::Release);
        cancel.detach_sender();

        if let Some(handle) = stdin_handle {
            let _ = handle.join();
        }
        if let Some(handle) = stdout_handle {
            let _ = handle.join();
        }
        if let Some(handle) = stderr_handle {
            let _ = handle.join();
        }

        // Each drainer looked at its pipe once more before it ended, so what is still open now is held by a
        // process, not waiting for a slow thread.
        while let Ok(ev) = inbox.try_recv() {
            if let WaitEvent::PipeClosed = ev {
                open_pipes = open_pipes.saturating_sub(1);
            }
        }
        let escaped_pipe_open = open_pipes > 0;

        // Mark PGID as `Reaping` BEFORE reaping `spawned.child` so sibling slots neither treat
        // a releasing PGID as pinned nor mistake this leader's momentary unreaped zombie for an
        // unaccounted process, then transition to `Drained` immediately once `try_wait` returns.
        self.set_active_pgid_state(slot, run_id, ActivePgid::Reaping(pgid));

        // Reap `spawned.child` strictly with bounded `try_wait()` (never unbounded `wait()`).
        let wait_status = bounded_try_wait(&mut spawned.child, cleanup_deadline);
        self.set_active_pgid_state(slot, run_id, ActivePgid::Drained(pgid));
        let child_reaped = wait_status.is_ok();
        if child_reaped {
            // `waitid(P_PID, pid, ..., WEXITED | WNOWAIT)` already returned or returns immediately.
            let _ = exit_watcher.join();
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
                Err(detail) => RunStop::WaitFailed(detail),
            },
        };

        DrivenProcess {
            pgid,
            stop,
            raw_output,
            pre_reap_error,
            child_reaped,
            escaped_pipe_open,
            cleanup_deadline,
        }
    }

    /// Terminates and verifies absence of all non-zombie members of `pgid` WHILE `leader_pid` is
    /// still unreaped (pinning `pgid` in the kernel so it cannot be recycled).
    fn kill_pgid_before_reap(
        &self,
        pgid: i32,
        leader_pid: u32,
        runner_uid: u32,
        deadline: Instant,
    ) -> Result<(), String> {
        let mut uncertain_grace_end: Option<Instant> = None;
        loop {
            match self
                .host
                .inspect_process_group_live(pgid, leader_pid, runner_uid)
            {
                ProcessGroupState::Absent => return Ok(()),
                ProcessGroupState::Uncertain(detail) => {
                    let now = Instant::now();
                    let grace_end = *uncertain_grace_end
                        .get_or_insert_with(|| (now + MAX_UNCERTAIN_PROBE_GRACE).min(deadline));
                    if now >= grace_end {
                        return Err(format!(
                            "pre-reap process group {pgid} state uncertain: {detail}"
                        ));
                    }
                    let step = ABSENCE_PROBE_INTERVAL.min(grace_end.saturating_duration_since(now));
                    if !step.is_zero() {
                        thread::sleep(step);
                    }
                }
                ProcessGroupState::OwnedZombieOnly => {
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "process group {pgid} still had unreaped zombie members at cleanup deadline"
                        ));
                    }
                    // All remaining members (non-leaders or an exiting leader) are already exiting
                    // (`P_LEXIT` / `P_LIST_EXITED`) or zombies awaiting exit completion / parent or
                    // `init` reap; do not call `kill(-pgid, SIGKILL)` (on macOS XNU `killpg1`,
                    // signalling a group with only exiting/zombie members returns `EPERM`).
                    let step = ABSENCE_PROBE_INTERVAL
                        .min(deadline.saturating_duration_since(Instant::now()));
                    if !step.is_zero() {
                        thread::sleep(step);
                    }
                }
                ProcessGroupState::OwnedAlive => {
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "process group {pgid} still had live members at cleanup deadline"
                        ));
                    }
                    if let Err(err) = self.host.signal_process_group(pgid, ProcessSignal::Kill) {
                        // On macOS XNU (`killpg1`), `kill(-pgid, SIGKILL)` returns `EPERM` if the
                        // last live member entered exit (`P_LEXIT` / `P_LIST_EXITED`), became a
                        // zombie, or disappeared after our ownership check while the unreaped
                        // leader still pins `pgid`. Re-inspect without ever equating `EPERM` with
                        // `Absent`.
                        match self
                            .host
                            .inspect_process_group_live(pgid, leader_pid, runner_uid)
                        {
                            ProcessGroupState::Absent => return Ok(()),
                            ProcessGroupState::OwnedZombieOnly => {}
                            ProcessGroupState::OwnedAlive => {
                                return Err(format!("SIGKILL process group {pgid}: {err}"));
                            }
                            ProcessGroupState::Uncertain(detail) => {
                                return Err(format!(
                                    "SIGKILL process group {pgid}: {err} ({detail})"
                                ));
                            }
                        }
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

    /// Post-reap verification and directory cleanup.
    ///
    /// Strictly read-only on processes (NEVER sends signals after the leader is reaped, and NEVER
    /// signals unknown PIDs). After verifying the job's own PGID is absent, runs conservative
    /// host-wide `ci-runner` process accounting against currently pinned active sibling PGIDs so a
    /// fully detached `setsid` descendant with closed pipes cannot silently produce verified
    /// cleanup.
    #[expect(
        clippy::too_many_arguments,
        reason = "combines bounded pre-reap, reap, pipe, post-reap, host-wide accounting, and directory verification into one typed outcome"
    )]
    fn finalize_post_reap_cleanup(
        &self,
        slot: SlotId,
        pgid: i32,
        runner_uid: u32,
        leader: Option<(u32, u64)>,
        job_dir: &Path,
        pre_reap_error: Option<String>,
        child_reaped: bool,
        escaped_pipe_open: bool,
        boot_id: &str,
        cleanup_budget: Duration,
        cleanup_deadline: Instant,
    ) -> Result<(), CleanupFailure> {
        let transient_grace = (cleanup_budget / 4).min(MAX_TRANSIENT_PROCESS_GRACE);
        let known_scope = QuarantineScope::KnownPgid {
            pgid,
            boot_id: boot_id.to_owned(),
            leader,
        };
        let unknown_scope = QuarantineScope::UnknownProcessSameBoot {
            boot_id: boot_id.to_owned(),
        };

        if escaped_pipe_open {
            // An escaped descendant (e.g. `setsid`) outside `pgid` held stdout/stderr open past
            // `PIPE_CLOSE_GRACE`. Unconditionally quarantine with `UnknownProcessSameBoot` so the
            // slot cannot be cleared on this boot without positive host-wide absence proof.
            return Err(CleanupFailure {
                scope: unknown_scope,
                detail: "escaped descendant held stdout/stderr pipe open past cleanup grace; slot quarantined"
                    .into(),
            });
        }

        if !child_reaped {
            return Err(CleanupFailure {
                scope: known_scope,
                detail: format!(
                    "runner child in process group {pgid} did not terminate before cleanup deadline"
                ),
            });
        }

        if let Some(detail) = pre_reap_error {
            return Err(CleanupFailure {
                scope: known_scope,
                detail,
            });
        }

        // Read-only post-reap verification: never signal after reap! Allow a bounded read-only
        // grace wait for `OwnedZombieOnly` (reparented zombies awaiting `init`/`launchd`
        // collection) and a short bounded read-only re-probe for transient `Uncertain` (e.g.
        // XNU `pgdelete` teardown between `proc_listpgrppids` and `kill(-pgid, 0)`). `OwnedAlive`
        // and any persistent `OwnedZombieOnly`/`Uncertain` fail closed and quarantine the slot.
        let mut zombie_grace_end: Option<Instant> = None;
        let mut uncertain_grace_end: Option<Instant> = None;
        let uncertain_grace = transient_grace.min(MAX_UNCERTAIN_PROBE_GRACE);
        loop {
            match self.host.inspect_process_group(pgid, runner_uid, leader) {
                ProcessGroupState::Absent => break,
                ProcessGroupState::OwnedAlive => {
                    return Err(CleanupFailure {
                        scope: known_scope,
                        detail: format!(
                            "process group {pgid} still observed alive after reap; refusing to signal potentially recycled PGID"
                        ),
                    });
                }
                ProcessGroupState::OwnedZombieOnly => {
                    let now = Instant::now();
                    let grace_end = *zombie_grace_end
                        .get_or_insert_with(|| (now + transient_grace).min(cleanup_deadline));
                    if now >= grace_end {
                        return Err(CleanupFailure {
                            scope: known_scope,
                            detail: format!(
                                "process group {pgid} still had unreaped zombie members after reap grace; refusing to free slot"
                            ),
                        });
                    }
                    let step = ABSENCE_PROBE_INTERVAL.min(grace_end.saturating_duration_since(now));
                    if !step.is_zero() {
                        thread::sleep(step);
                    }
                }
                ProcessGroupState::Uncertain(detail) => {
                    let now = Instant::now();
                    let grace_end = *uncertain_grace_end
                        .get_or_insert_with(|| (now + uncertain_grace).min(cleanup_deadline));
                    if now >= grace_end {
                        return Err(CleanupFailure {
                            scope: known_scope,
                            detail: format!(
                                "process group {pgid} state uncertain after reap: {detail}"
                            ),
                        });
                    }
                    let step = ABSENCE_PROBE_INTERVAL.min(grace_end.saturating_duration_since(now));
                    if !step.is_zero() {
                        thread::sleep(step);
                    }
                }
            }
        }

        // Conservative host-wide accounting with bounded read-only transient grace: catches fully
        // detached `setsid` descendants that closed all inherited pipes without immediately
        // quarantining transient build/runtime helpers that exit within the grace window. Never
        // signals unknown PIDs and never frees ambiguous slots.
        self.verify_no_unaccounted_runner_processes(
            slot,
            runner_uid,
            boot_id,
            transient_grace,
            cleanup_deadline,
        )?;

        self.remove_and_verify_dir_absent(job_dir)
            .map_err(|detail| CleanupFailure {
                scope: known_scope,
                detail,
            })
    }

    /// Positively verifies that zero `ci-runner` processes exist outside currently pinned active
    /// sibling slot PGIDs. Waits bounded (`transient_grace`, capped by `deadline`) without sending
    /// any signal so short-lived transient helpers can exit cleanly before failing closed into
    /// [`QuarantineScope::UnknownProcessSameBoot`].
    fn verify_no_unaccounted_runner_processes(
        &self,
        slot: SlotId,
        runner_uid: u32,
        boot_id: &str,
        transient_grace: Duration,
        deadline: Instant,
    ) -> Result<(), CleanupFailure> {
        let unknown_scope = || QuarantineScope::UnknownProcessSameBoot {
            boot_id: boot_id.to_owned(),
        };
        let mut sibling_shift_retries = 0_usize;
        let mut transient_grace_end: Option<Instant> = None;
        let mut uncertain_grace_end: Option<Instant> = None;
        let uncertain_grace = transient_grace.min(MAX_UNCERTAIN_PROBE_GRACE);

        loop {
            let pinned_siblings: Vec<(SlotId, String, i32)> = {
                let state = self.state.lock().expect("scaleset runtime lock poisoned");
                let mut transient_sibling = false;
                let mut pinned = Vec::new();
                for other in SlotId::ALL {
                    if other == slot {
                        continue;
                    }
                    if let SlotEntry::Active(active) = &state.slots[other.index()] {
                        match active.pgid {
                            ActivePgid::Spawning | ActivePgid::Reaping(_) => {
                                transient_sibling = true;
                            }
                            ActivePgid::Pinned(pgid) => {
                                pinned.push((other, active.run_id.clone(), pgid));
                            }
                            ActivePgid::PreSpawn | ActivePgid::Drained(_) => {}
                        }
                    }
                }
                if transient_sibling {
                    drop(state);
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(CleanupFailure {
                            scope: unknown_scope(),
                            detail: "overlapping slot remained in Spawning/Reaping state past cleanup deadline; cannot verify absence of detached runner processes".into(),
                        });
                    }
                    let step = ABSENCE_PROBE_INTERVAL.min(deadline.saturating_duration_since(now));
                    if !step.is_zero() {
                        thread::sleep(step);
                    }
                    continue;
                }
                pinned
            };

            let allowed_pgids: Vec<i32> =
                pinned_siblings.iter().map(|(_, _, pgid)| *pgid).collect();

            match self
                .host
                .inspect_runner_processes(runner_uid, &allowed_pgids)
            {
                RunnerProcessesState::None => {
                    if pinned_siblings.is_empty() {
                        return Ok(());
                    }
                    // Verify every excluded sibling PGID stayed pinned by the exact same unreaped
                    // run across the entire scan.
                    let siblings_unchanged = {
                        let state = self.state.lock().expect("scaleset runtime lock poisoned");
                        pinned_siblings.iter().all(|(other, run_id, pgid)| {
                            matches!(
                                &state.slots[other.index()],
                                SlotEntry::Active(active)
                                    if active.run_id == *run_id
                                        && active.pgid == ActivePgid::Pinned(*pgid)
                            )
                        })
                    };
                    if siblings_unchanged {
                        return Ok(());
                    }
                    sibling_shift_retries += 1;
                    if sibling_shift_retries < MAX_ACCOUNTING_SCANS && Instant::now() < deadline {
                        continue;
                    }
                    return Err(CleanupFailure {
                        scope: unknown_scope(),
                        detail: "overlapping slot state changed during detached-process accounting; refusing to free ambiguous slot".into(),
                    });
                }
                RunnerProcessesState::SomeAlive => {
                    // Check whether a sibling started spawning or pinned a new PGID mid-scan.
                    let sibling_spawned_mid_scan = {
                        let state = self.state.lock().expect("scaleset runtime lock poisoned");
                        SlotId::ALL.into_iter().filter(|&o| o != slot).any(|other| {
                            match &state.slots[other.index()] {
                                SlotEntry::Active(active) => match active.pgid {
                                    ActivePgid::Spawning | ActivePgid::Reaping(_) => true,
                                    ActivePgid::Pinned(pgid) => {
                                        !pinned_siblings.iter().any(|(s, r, p)| {
                                            *s == other && *r == active.run_id && *p == pgid
                                        })
                                    }
                                    ActivePgid::PreSpawn | ActivePgid::Drained(_) => false,
                                },
                                SlotEntry::Free | SlotEntry::Quarantined(_) => false,
                            }
                        })
                    };
                    if sibling_spawned_mid_scan
                        && sibling_shift_retries < MAX_ACCOUNTING_SCANS
                        && Instant::now() < deadline
                    {
                        sibling_shift_retries += 1;
                        continue;
                    }
                    let now = Instant::now();
                    let grace_end = *transient_grace_end
                        .get_or_insert_with(|| (now + transient_grace).min(deadline));
                    if now < grace_end {
                        let step =
                            ABSENCE_PROBE_INTERVAL.min(grace_end.saturating_duration_since(now));
                        if !step.is_zero() {
                            thread::sleep(step);
                        }
                        continue;
                    }
                    return Err(CleanupFailure {
                        scope: unknown_scope(),
                        detail: format!(
                            "unaccounted {RUNNER_USER} (uid {runner_uid}) process remained alive outside active slot process groups past {}ms cleanup grace (e.g. detached setsid descendant); refusing to signal unknown PID or free slot",
                            transient_grace.as_millis()
                        ),
                    });
                }
                RunnerProcessesState::Uncertain(detail) => {
                    let now = Instant::now();
                    let grace_end = *uncertain_grace_end
                        .get_or_insert_with(|| (now + uncertain_grace).min(deadline));
                    if now < grace_end {
                        let step =
                            ABSENCE_PROBE_INTERVAL.min(grace_end.saturating_duration_since(now));
                        if !step.is_zero() {
                            thread::sleep(step);
                        }
                        continue;
                    }
                    return Err(CleanupFailure {
                        scope: unknown_scope(),
                        detail: format!(
                            "cannot positively verify absence of detached {RUNNER_USER} (uid {runner_uid}) processes: {detail}"
                        ),
                    });
                }
            }
        }
    }

    /// Startup-recovery-only teardown of an orphaned same-boot PGID (runs under the exclusive host
    /// lock with zero active slots). Re-verifies ownership and leader start time before every
    /// signal so recycled PIDs or non-runner processes are never signalled.
    fn verify_or_kill_recovery_pgid(
        &self,
        pgid: i32,
        runner_uid: u32,
        expected_leader: Option<(u32, u64)>,
        deadline: Instant,
    ) -> Result<(), String> {
        let mut sent_term = false;
        loop {
            match self
                .host
                .inspect_process_group(pgid, runner_uid, expected_leader)
            {
                ProcessGroupState::Absent => return Ok(()),
                ProcessGroupState::Uncertain(detail) => {
                    return Err(format!("process group {pgid} state uncertain: {detail}"));
                }
                ProcessGroupState::OwnedZombieOnly => {
                    if expected_leader.is_none() {
                        return Err(format!(
                            "process group {pgid} has unreaped zombies on same boot without recorded leader start time; refusing to assume identity or free slot"
                        ));
                    }
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "process group {pgid} still had unreaped zombie members after startup recovery deadline"
                        ));
                    }
                    // Already exiting or zombie; wait bounded for exit completion / parent or
                    // `init` reap without calling `kill` (on macOS XNU `killpg1`, signalling a
                    // group with only exiting/zombie members returns `EPERM`).
                    let step = ABSENCE_PROBE_INTERVAL
                        .min(deadline.saturating_duration_since(Instant::now()));
                    if !step.is_zero() {
                        thread::sleep(step);
                    }
                }
                ProcessGroupState::OwnedAlive => {
                    if expected_leader.is_none() {
                        return Err(format!(
                            "process group {pgid} is alive on same boot without recorded leader start time; refusing to signal potentially recycled PGID"
                        ));
                    }
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "process group {pgid} still alive after startup recovery deadline"
                        ));
                    }
                    let sig = if !sent_term {
                        sent_term = true;
                        ProcessSignal::Terminate
                    } else {
                        ProcessSignal::Kill
                    };
                    if let Err(err) = self.host.signal_process_group(pgid, sig) {
                        match self
                            .host
                            .inspect_process_group(pgid, runner_uid, expected_leader)
                        {
                            ProcessGroupState::Absent => return Ok(()),
                            ProcessGroupState::OwnedZombieOnly => {}
                            ProcessGroupState::OwnedAlive => {
                                return Err(format!("signal process group {pgid}: {err}"));
                            }
                            ProcessGroupState::Uncertain(detail) => {
                                return Err(format!(
                                    "signal process group {pgid}: {err} ({detail})"
                                ));
                            }
                        }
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
        job_dir: std::path::PathBuf,
        cleanup: Result<(), CleanupFailure>,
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
                    let scope = QuarantineScope::UnknownProcessSameBoot {
                        boot_id: claim.boot_id.clone(),
                    };
                    self.quarantine_claim(&claim, scope, Some(job_dir), Some(exit_code), &err);
                    Err(ScalesetError::CleanupUnverified {
                        slot: claim.slot,
                        exit_code: Some(exit_code),
                        detail: err,
                    })
                }
            },
            Err(failure) => {
                self.quarantine_claim(
                    &claim,
                    failure.scope,
                    Some(job_dir),
                    Some(exit_code),
                    &failure.detail,
                );
                Err(ScalesetError::CleanupUnverified {
                    slot: claim.slot,
                    exit_code: Some(exit_code),
                    detail: failure.detail,
                })
            }
        }
    }

    fn settle_execution_failure(
        &self,
        claim: SlotClaim,
        job_dir: std::path::PathBuf,
        cleanup: Result<(), CleanupFailure>,
        failure: FailedRun,
    ) -> Result<JobOutcome, ScalesetError> {
        let (cleanup_verified, quarantined_slot, cleanup_detail) = match cleanup {
            Ok(()) => match self.release_slot(&claim, None) {
                Ok(()) => (true, None, None),
                Err(err) => {
                    let scope = QuarantineScope::UnknownProcessSameBoot {
                        boot_id: claim.boot_id.clone(),
                    };
                    self.quarantine_claim(&claim, scope, Some(job_dir), None, &err);
                    (false, Some(claim.slot), Some(err))
                }
            },
            Err(err) => {
                self.quarantine_claim(&claim, err.scope, Some(job_dir), None, &err.detail);
                (false, Some(claim.slot), Some(err.detail))
            }
        };

        let with_cleanup_detail = |base: String, detail: Option<String>| match detail {
            Some(detail) => format!("{base}; cleanup failed: {detail}"),
            None => base,
        };

        Err(match failure {
            FailedRun::Cancelled(detail) => ScalesetError::Cancelled {
                cleanup_verified,
                disposition: cleanup_verified.then_some(CleanupDisposition::RemovedAndAbsent),
                quarantined_slot,
                detail: with_cleanup_detail(detail, cleanup_detail),
            },
            FailedRun::TimedOut {
                timeout,
                output_tail,
            } => ScalesetError::TimedOut {
                timeout,
                cleanup_verified,
                quarantined_slot,
                cleanup_detail,
                output_tail,
            },
            FailedRun::StartupFailed(detail) => ScalesetError::StartupFailed {
                cleanup_verified,
                quarantined_slot,
                detail: with_cleanup_detail(detail, cleanup_detail),
            },
            FailedRun::ExecFailed(detail) => ScalesetError::ExecutionFailed {
                cleanup_verified,
                quarantined_slot,
                detail: with_cleanup_detail(detail, cleanup_detail),
            },
        })
    }

    fn release_slot(&self, claim: &SlotClaim, exit_code: Option<i64>) -> Result<(), String> {
        self.store.save_order(
            &claim.order_id,
            &LedgerRecord::Finished {
                order_id: claim.order_id.clone(),
                run_id: claim.run_id.clone(),
                runner_name: claim.runner_name.clone(),
                slot: u8::try_from(claim.slot.index()).unwrap_or(0),
                exit_code,
                cleanup_verified: true,
                finished_at: Utc::now(),
            },
        )?;
        self.store.clear_slot(claim.slot)?;
        let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
        state.active_cancels.remove(&claim.order_id);
        state.slots[claim.slot.index()] = SlotEntry::Free;
        Ok(())
    }

    fn quarantine_claim(
        &self,
        claim: &SlotClaim,
        scope: QuarantineScope,
        job_dir: Option<std::path::PathBuf>,
        exit_code: Option<i64>,
        reason: &str,
    ) {
        let _ = self.store.save_order(
            &claim.order_id,
            &LedgerRecord::Finished {
                order_id: claim.order_id.clone(),
                run_id: claim.run_id.clone(),
                runner_name: claim.runner_name.clone(),
                slot: u8::try_from(claim.slot.index()).unwrap_or(0),
                exit_code,
                cleanup_verified: false,
                finished_at: Utc::now(),
            },
        );
        self.quarantine_slot_record(
            claim.slot,
            Some(claim.order_id.clone()),
            Some(claim.run_id.clone()),
            Some(claim.runner_name.clone()),
            scope,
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
        scope: QuarantineScope,
        job_dir: Option<std::path::PathBuf>,
        reason: &str,
    ) {
        let quarantined_at = Utc::now();
        let record = SlotRecord::Quarantined {
            order_id: order_id.clone(),
            run_id: run_id.clone(),
            runner_name: runner_name.clone(),
            scope: scope.clone(),
            job_dir: job_dir.clone(),
            reason: reason.to_owned(),
            quarantined_at,
        };
        let effective_reason = match self.store.save_slot(slot, &record) {
            Ok(()) => reason.to_owned(),
            Err(err) => {
                tracing::error!(
                    slot = %slot,
                    %err,
                    "failed to persist durable slot quarantine record"
                );
                format!("{reason} (durable quarantine persistence failed: {err})")
            }
        };
        let mut state = self.state.lock().expect("scaleset runtime lock poisoned");
        state.slots[slot.index()] = SlotEntry::Quarantined(QuarantineEntry {
            order_id,
            run_id,
            runner_name,
            scope,
            job_dir,
            reason: effective_reason,
            quarantined_at,
        });
    }
}

/// Builds a secret-free [`SpawnSpec`] with separate per-job paths, private staged runner paths,
/// and allowlisted environment variables.
fn build_spawn_spec(
    entrypoint: std::path::PathBuf,
    assignment: &JobAssignment<'_>,
    slot: SlotId,
    dirs: &JobDirs,
    account: &RunnerAccount,
) -> SpawnSpec {
    let runner_exec = dirs.runner.join("run.sh");
    let mut env = BTreeMap::new();
    env.insert("HOME".into(), dirs.home.to_string_lossy().into_owned());
    // Redirect macOS CoreFoundation / Foundation (`NSHomeDirectory`, `~/Library/Caches`,
    // `~/Library/Developer`) into the per-job home instead of `/Users/ci-runner`.
    env.insert(
        "CFFIXED_USER_HOME".into(),
        dirs.home.to_string_lossy().into_owned(),
    );
    // Xcode Run Script phases reset `HOME` to the account's home but keep these, so rustup and
    // Cargo still find the job's toolchains there.
    env.insert(
        "RUSTUP_HOME".into(),
        dirs.home.join(".rustup").to_string_lossy().into_owned(),
    );
    env.insert(
        "CARGO_HOME".into(),
        dirs.home.join(".cargo").to_string_lossy().into_owned(),
    );
    env.insert("TMPDIR".into(), dirs.tmp.to_string_lossy().into_owned());
    env.insert("TEMP".into(), dirs.tmp.to_string_lossy().into_owned());
    env.insert("TMP".into(), dirs.tmp.to_string_lossy().into_owned());
    env.insert(
        "RUNNER_TEMP".into(),
        dirs.tmp.to_string_lossy().into_owned(),
    );
    env.insert(
        "RUNNER_TOOL_CACHE".into(),
        dirs.cache.to_string_lossy().into_owned(),
    );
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
        "XDG_STATE_HOME".into(),
        dirs.home
            .join(".local")
            .join("state")
            .to_string_lossy()
            .into_owned(),
    );
    // Scope per-job Apple / Homebrew / compiler / .NET / git caches inside `dirs.{home,cache,tmp}`
    // to prevent collisions between the two concurrent UID 503 slots and avoid leaving residue
    // under `/Users/ci-runner`.
    env.insert(
        "CLANG_MODULE_CACHE_PATH".into(),
        dirs.cache
            .join("clang-module-cache")
            .to_string_lossy()
            .into_owned(),
    );
    env.insert(
        "SWIFTPM_MODULECACHE_OVERRIDE".into(),
        dirs.cache
            .join("swift-module-cache")
            .to_string_lossy()
            .into_owned(),
    );
    env.insert(
        "HOMEBREW_CACHE".into(),
        dirs.cache.join("homebrew").to_string_lossy().into_owned(),
    );
    env.insert(
        "HOMEBREW_TEMP".into(),
        dirs.tmp.join("homebrew").to_string_lossy().into_owned(),
    );
    env.insert(
        "HOMEBREW_LOGS".into(),
        dirs.tmp
            .join("homebrew-logs")
            .to_string_lossy()
            .into_owned(),
    );
    env.insert(
        "DOTNET_CLI_HOME".into(),
        dirs.home.to_string_lossy().into_owned(),
    );
    env.insert(
        "GIT_CONFIG_GLOBAL".into(),
        dirs.home.join(".gitconfig").to_string_lossy().into_owned(),
    );
    env.insert(
        "NPM_CONFIG_CACHE".into(),
        dirs.cache.join("npm").to_string_lossy().into_owned(),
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
    env.insert(
        "ORBIT_CI_RUNNER_DIR".into(),
        dirs.runner.to_string_lossy().into_owned(),
    );
    env.insert(
        "ORBIT_CI_RUNNER_EXEC".into(),
        runner_exec.to_string_lossy().into_owned(),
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
    env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    env.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
    env.insert("HOMEBREW_NO_AUTO_UPDATE".into(), "1".into());
    env.insert("HOMEBREW_NO_ENV_HINTS".into(), "1".into());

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
    let mut needles = vec![jit_config.to_owned()];
    let without_jit = orbit_redact::redact_values(text, &needles);
    for needle in &mut needles {
        needle.zeroize();
    }
    orbit_redact::redact_tail_bytes(&without_jit, MAX_OUTPUT_TAIL_BYTES)
}

enum Phase1Recovery {
    Resolved {
        outcome: SlotRecoveryOutcome,
        try_clear_quarantine: bool,
    },
    PendingSameBootHostScan(PendingActiveRecovery),
}

struct PendingActiveRecovery {
    slot: SlotId,
    order_id: String,
    run_id: String,
    runner_name: String,
    boot_id: String,
    job_dir: std::path::PathBuf,
}

#[derive(Debug)]
struct ExecutionFailure {
    error: ScalesetError,
    cleanup_disposition: Option<CleanupDisposition>,
}

impl ExecutionFailure {
    fn unverified(error: ScalesetError) -> Self {
        Self {
            error,
            cleanup_disposition: None,
        }
    }

    fn with_disposition(
        error: ScalesetError,
        cleanup_disposition: Option<CleanupDisposition>,
    ) -> Self {
        Self {
            error,
            cleanup_disposition,
        }
    }

    fn from_teardown(error: ScalesetError) -> Self {
        let cleanup_disposition = error.cleanup_disposition();
        Self {
            error,
            cleanup_disposition,
        }
    }
}

#[derive(Debug)]
struct CleanupFailure {
    scope: QuarantineScope,
    detail: String,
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
pub(super) enum WaitEvent {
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
    pre_reap_error: Option<String>,
    child_reaped: bool,
    escaped_pipe_open: bool,
    cleanup_deadline: Instant,
}

/// RAII guard keeping `(order_id, run_id)` excluded during preflight until either transferred
/// atomically into [`SlotClaim`] or dropped on pre-claim exit.
struct PreflightGuard<'a, H: Host> {
    runner: &'a NativeRunner<H>,
    order_id: String,
    run_id: String,
    cancel: Arc<OrderCancelHandle>,
    disarmed: bool,
}

impl<H: Host> PreflightGuard<'_, H> {
    fn disarm_locked(&mut self, state: &mut RuntimeState) -> Arc<OrderCancelHandle> {
        self.disarmed = true;
        state.in_preflight_orders.remove(&self.order_id);
        state.in_preflight_runs.remove(&self.run_id);
        Arc::clone(&self.cancel)
    }
}

impl<H: Host> Drop for PreflightGuard<'_, H> {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let mut state = self
            .runner
            .state
            .lock()
            .expect("scaleset runtime lock poisoned");
        state.in_preflight_orders.remove(&self.order_id);
        state.in_preflight_runs.remove(&self.run_id);
        state.active_cancels.remove(&self.order_id);
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LifecyclePhase {
    Fresh,
    Recovering,
    Running,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivePgid {
    PreSpawn,
    Spawning,
    Pinned(i32),
    Reaping(i32),
    Drained(i32),
}

impl ActivePgid {
    fn recorded(self) -> Option<i32> {
        match self {
            Self::PreSpawn | Self::Spawning => None,
            Self::Pinned(pgid) | Self::Reaping(pgid) | Self::Drained(pgid) => Some(pgid),
        }
    }
}

#[derive(Debug, Clone)]
struct ActiveEntry {
    order_id: String,
    run_id: String,
    runner_name: String,
    pgid: ActivePgid,
    started_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct QuarantineEntry {
    order_id: Option<String>,
    run_id: Option<String>,
    runner_name: Option<String>,
    scope: QuarantineScope,
    job_dir: Option<std::path::PathBuf>,
    reason: String,
    quarantined_at: DateTime<Utc>,
}

impl QuarantineEntry {
    fn recorded_pgid(&self) -> Option<i32> {
        match &self.scope {
            QuarantineScope::KnownPgid { pgid, .. } => Some(*pgid),
            QuarantineScope::UnknownProcessSameBoot { .. } | QuarantineScope::UnknownBoot => None,
        }
    }
}

#[derive(Debug, Clone)]
enum SlotEntry {
    Free,
    Active(ActiveEntry),
    Quarantined(QuarantineEntry),
}

struct RuntimeState {
    host_lock: Option<HostLock>,
    phase: LifecyclePhase,
    slots: [SlotEntry; HOST_SLOT_COUNT],
    active_cancels: HashMap<String, Arc<OrderCancelHandle>>,
    in_preflight_orders: HashSet<String>,
    in_preflight_runs: HashSet<String>,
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
                    scope: QuarantineScope::UnknownBoot,
                    job_dir: None,
                    reason: format!("corrupt durable slot state: {detail}"),
                    quarantined_at: Utc::now(),
                }),
                SlotLoad::Present(SlotRecord::Quarantined {
                    order_id,
                    run_id,
                    runner_name,
                    scope,
                    job_dir,
                    reason,
                    quarantined_at,
                }) => SlotEntry::Quarantined(QuarantineEntry {
                    order_id,
                    run_id,
                    runner_name,
                    scope,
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
                    scope: QuarantineScope::UnknownProcessSameBoot { boot_id },
                    job_dir: Some(job_dir),
                    reason: "unrecovered starting slot from prior process lifetime".into(),
                    quarantined_at: started_at,
                }),
                SlotLoad::Present(SlotRecord::Active {
                    order_id,
                    run_id,
                    runner_name,
                    boot_id,
                    job_dir,
                    started_at,
                    ..
                }) => SlotEntry::Quarantined(QuarantineEntry {
                    order_id: Some(order_id),
                    run_id: Some(run_id),
                    runner_name: Some(runner_name),
                    // Treat unrecovered `Active` records conservatively as unknown-process scope
                    // until `recover_on_startup` reconciles them, so a failed quarantine
                    // persistence leaving `Active` on disk cannot be cleared by PGID-only check.
                    scope: QuarantineScope::UnknownProcessSameBoot { boot_id },
                    job_dir: Some(job_dir),
                    reason: "unrecovered active slot awaiting startup recovery".into(),
                    quarantined_at: started_at,
                }),
            };
        }
        Self {
            host_lock: None,
            phase: LifecyclePhase::Fresh,
            slots,
            active_cancels: HashMap::new(),
            in_preflight_orders: HashSet::new(),
            in_preflight_runs: HashSet::new(),
        }
    }

    fn snapshot(&self) -> HostSlotSnapshot {
        let to_status = |entry: &SlotEntry| match entry {
            SlotEntry::Free => SlotStatus::Free,
            SlotEntry::Active(active) => SlotStatus::Active {
                order_id: active.order_id.clone(),
                run_id: active.run_id.clone(),
                runner_name: active.runner_name.clone(),
                pgid: active.pgid.recorded(),
                started_at: active.started_at,
            },
            SlotEntry::Quarantined(q) => SlotStatus::Quarantined {
                order_id: q.order_id.clone(),
                run_id: q.run_id.clone(),
                pgid: q.recorded_pgid(),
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
pub(super) struct BoundedTail {
    buf: Vec<u8>,
    limit: usize,
}

impl BoundedTail {
    pub(super) fn new(limit: usize) -> Self {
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

    pub(super) fn take_lossy(&mut self) -> String {
        let bytes = std::mem::take(&mut self.buf);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

fn set_nonblocking(fd: libc::c_int) {
    // SAFETY: `fcntl(F_GETFL)` / `fcntl(F_SETFL)` on a valid open pipe file descriptor.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

/// Writes the zeroized JIT config to the child's stdin pipe using non-blocking I/O + `poll()`,
/// guaranteeing bounded exit even if the child ignores stdin or an escaped descendant inherits it.
fn spawn_bounded_stdin_writer(
    mut pipe: std::process::ChildStdin,
    secret_line: Zeroizing<Vec<u8>>,
    stop: Arc<AtomicBool>,
    deadline: Instant,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let fd = pipe.as_raw_fd();
        set_nonblocking(fd);
        let mut written = 0_usize;
        while written < secret_line.len() && !stop.load(Ordering::Acquire) {
            if Instant::now() >= deadline {
                break;
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: `pfd` points to 1 valid `pollfd` struct.
            let rc = unsafe { libc::poll(&raw mut pfd, 1, IO_POLL_SLICE_MS) };
            if rc < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if rc == 0 {
                continue;
            }
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                break;
            }
            match pipe.write(&secret_line[written..]) {
                Ok(0) => break,
                Ok(n) => written += n,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) => {}
                Err(_) => break,
            }
        }
        drop(pipe);
        drop(secret_line);
    })
}

/// Drains a child stdout/stderr pipe using `poll()` with short slices so an escaped descendant
/// holding the write end open can never block or leak the drainer thread. After `stop` it still reads
/// what the pipe holds, without waiting, so a closed pipe is reported however late the thread ran.
pub(super) fn spawn_bounded_pipe_drainer<R: io::Read + std::os::fd::AsRawFd + Send + 'static>(
    mut reader: R,
    tail: Arc<Mutex<BoundedTail>>,
    tx: Sender<WaitEvent>,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let fd = reader.as_raw_fd();
        set_nonblocking(fd);
        let mut chunk = [0_u8; 4096];
        let mut saw_eof = false;
        // More than a full pipe holds, yet an end to a descendant that never stops writing.
        let mut final_reads = 32;
        loop {
            let mut wait_ms = IO_POLL_SLICE_MS;
            if stop.load(Ordering::Acquire) {
                if final_reads == 0 {
                    break;
                }
                final_reads -= 1;
                wait_ms = 0;
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` points to 1 valid `pollfd` struct.
            let rc = unsafe { libc::poll(&raw mut pfd, 1, wait_ms) };
            if rc < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                saw_eof = true;
                break;
            }
            if rc == 0 {
                if wait_ms == 0 {
                    break;
                }
                continue;
            }
            match reader.read(&mut chunk) {
                Ok(0) => {
                    saw_eof = true;
                    break;
                }
                Ok(n) => {
                    tail.lock()
                        .expect("output tail lock poisoned")
                        .push(&chunk[..n]);
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) =>
                {
                    if (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                        saw_eof = true;
                        break;
                    }
                }
                Err(_) => {
                    saw_eof = true;
                    break;
                }
            }
        }
        if saw_eof {
            let _ = tx.send(WaitEvent::PipeClosed);
        }
    })
}

/// Reaps `child` with strictly bounded `try_wait()` polling up to `deadline`.
fn bounded_try_wait(
    child: &mut std::process::Child,
    deadline: Instant,
) -> Result<std::process::ExitStatus, String> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    return Err("timed out waiting to reap runner child process".into());
                }
                let step =
                    ABSENCE_PROBE_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
                if !step.is_zero() {
                    thread::sleep(step);
                }
            }
            Err(err) => return Err(format!("try_wait on runner process failed: {err}")),
        }
    }
}

/// Watches for child exit via `waitid(P_PID, pid, ..., WEXITED | WNOWAIT)` without reaping it,
/// keeping `pgid` reserved until process-group teardown completes.
fn spawn_exit_watcher(pid: u32, tx: Sender<WaitEvent>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let id = libc::id_t::from(pid);
        loop {
            // SAFETY: `siginfo_t` is plain old data; all zeros is valid.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: `info` is valid and writable; `WNOWAIT` leaves child waitable for `try_wait`.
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
