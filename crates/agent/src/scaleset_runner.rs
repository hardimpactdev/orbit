//! Executes a single bounded GitHub Actions Scale Set job inside a disposable unprivileged Incus
//! container (`action::CI_SCALESET_RUN`) with durable fail-closed restart reconciliation and
//! strict non-mutating ACL/profile protection.
//!
//! Security and lifecycle invariants:
//! - Dedicated restricted `<prefix>-ci` (`orbit-ci`) ACL and profile: egress ONLY to the node's
//!   bridge egress proxy (`orbit-proxy` on port 3128), reject-all default egress and ingress,
//!   port/IPv4/MAC filtering, `security.privileged=false`, `security.nesting=false`, isolated
//!   unprivileged ID map, zero host mounts, and bounded CPU/memory/process/disk limits.
//! - Pre-existing Incus ACLs or profiles that are unowned, drifted from the exact allowed
//!   config/rules/devices, or shared with any foreign resource are REFUSED WITHOUT MUTATION.
//! - Durable non-secret intent/ownership record is atomically persisted in `target.state_dir`
//!   BEFORE calling `instance_create`, updated on container creation/cleanup, and removed ONLY
//!   after identity-verified deletion reads back absent. Ambiguous/failed cleanup or identity
//!   mismatch quarantines the Technician against new CI proofs across restarts.
//! - Startup reconciliation (`reconcile_interrupted`) inspects ONLY durable intent records and
//!   reconciles each exact owned container by all four identity markers (`OWNER_KEY`,
//!   `RUN_ID_KEY`, `user.source_image`, `FINGERPRINT_KEY`) — never a broad Incus sweep.
//! - Safe reconciliation boundaries (no blanket override):
//!   - Failed or cancelled executions return [`RunFailure`], carrying explicit assignment-bound
//!     [`CleanupEvidence`] ONLY when the Technician either refused before `instance_create` on a
//!     clear durable store (`CleanupDisposition::NotCreated`) or completed identity-checked removal,
//!     confirmed read-back absence from Incus, and deleted the durable intent record
//!     (`CleanupDisposition::RemovedAndAbsent`).
//!   - Any incomplete teardown, Incus error during cleanup, identity mismatch, corrupted state,
//!     or already-quarantined Technician emits `cleanup: None` and keeps quarantine active across
//!     restarts; there is no blanket override or force-clear switch.
//! - Hands the one-use JIT config to a root-owned in-guest bootstrap script solely over the private
//!   Incus exec stdin WebSocket stream, which exports `ACTIONS_RUNNER_INPUT_JITCONFIG` (Runner
//!   2.339.0 `CommandSettings.cs`) and `exec`s `./run.sh </dev/null` as the unprivileged `runner`
//!   user. Never puts the JIT config in `argv`, Incus config, host files, logs, or receipts.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead};
use std::net::Ipv4Addr;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use orbit_incus::{
    AclQuery, AclRead, AclRequest, AclRule, CreateRequest, FileOwner, FilePath, Local,
    LocalCommand, OutputCancel, PoolQuery, Power, ProfileQuery, ProfileRead, ProfileRequest,
    RootDisk,
};
use orbit_proto::scaleset::{
    BOOTSTRAP_PATH, CleanupDisposition, CleanupEvidence, MAX_OUTPUT_TAIL_BYTES, OWNER_KEY,
    OWNER_VALUE, RUN_ID_KEY, RUNNER_GID, RUNNER_UID, RUNNER_WORKDIR, RunRequest, RunResult,
    valid_run_id,
};
use orbit_proto::{ActionError, ActionResult, action, rpc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::{Zeroize as _, Zeroizing};

/// Incus configuration key stamping the exact verified SHA-256 runner image fingerprint onto
/// containers owned by `action::CI_SCALESET_RUN`.
pub const FINGERPRINT_KEY: &str = "user.orbit.ci-scaleset-fingerprint";

const ACL_DESCRIPTION: &str = "Orbit CI: restricted egress proxy boundary";
const PROFILE_DESCRIPTION: &str = "Orbit CI: restricted unprivileged runner profile";
const PROFILE_TIMEOUT_MS: u64 = 60_000;
const CREATE_TIMEOUT_SECS: u64 = 120;
const BOOTSTRAP_TIMEOUT_SECS: u64 = 60;
const RECONCILE_TIMEOUT_SECS: u64 = 60;
const EGRESS_PROXY_PORT: u16 = 3128;

/// Protected root-owned in-guest bootstrap script.
///
/// Reads the one-use JIT config from stdin, exports `ACTIONS_RUNNER_INPUT_JITCONFIG` (consumed by
/// GitHub Actions Runner 2.339.0 `CommandSettings.cs`), unsets the temporary variable, closes
/// stdin, and `exec`s `./run.sh` with zero secrets in `argv`.
pub const BOOTSTRAP_SCRIPT: &str = r#"#!/bin/sh
set -eu
umask 077
if [ ! -x ./run.sh ]; then
    echo "orbit-ci-bootstrap: runner ./run.sh missing or not executable" >&2
    exit 65
fi
IFS= read -r jit_config || [ -n "${jit_config:-}" ]
if [ -z "${jit_config:-}" ]; then
    echo "orbit-ci-bootstrap: missing jit config" >&2
    exit 64
fi
export ACTIONS_RUNNER_INPUT_JITCONFIG="$jit_config"
unset jit_config
exec ./run.sh </dev/null
"#;

/// Local Incus environment and durable state folder resolved for a disposable CI runner.
#[derive(Debug, Clone)]
pub struct IncusTarget {
    pub socket: Option<String>,
    pub prefix: String,
    pub project: String,
    pub pool: String,
    pub bridge: String,
    pub bridge_gateway: Ipv4Addr,
    pub isolated: bool,
    /// Root-only durable state directory storing strictly non-secret intent/ownership records.
    pub state_dir: PathBuf,
}

impl IncusTarget {
    /// Dedicated CI ACL name (`orbit-ci` for default prefix `orbit`).
    #[must_use]
    pub fn ci_acl_name(&self) -> String {
        format!("{}-ci", self.prefix)
    }

    /// Dedicated restricted CI profile name (`orbit-ci` for default prefix `orbit`).
    #[must_use]
    pub fn ci_profile_name(&self) -> String {
        format!("{}-ci", self.prefix)
    }

    fn local(&self) -> Local {
        match &self.socket {
            Some(socket) => Local::at(socket),
            None => Local::default(),
        }
    }

    fn expected_profile_url(&self) -> String {
        let name = self.ci_profile_name();
        if self.project == "default" {
            format!("/1.0/profiles/{name}")
        } else {
            format!("/1.0/profiles/{name}?project={}", self.project)
        }
    }
}

/// Durable lifecycle phase of one Technician CI runner intent record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TechnicianPhase {
    /// Non-secret intent persisted BEFORE calling `instance_create`.
    IntentRecorded,
    /// `instance_create` completed; container exists with our four identity markers.
    ContainerCreated,
    /// Runner finished or aborted; verifying exact identity and deleting container.
    CleaningUp,
    /// Cleanup failed, identity mismatched, or state corrupted; blocks all future CI proofs.
    Quarantined,
}

/// Strictly non-secret durable ownership and intent record written atomically to `state_dir`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableRunRecord {
    pub version: u32,
    pub run_id: String,
    pub project: String,
    pub container_name: String,
    pub runner_name: String,
    pub image_alias: String,
    pub image_fingerprint: String,
    pub owner_key: String,
    pub owner_value: String,
    pub run_id_key: String,
    pub fingerprint_key: String,
    pub phase: TechnicianPhase,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub quarantine_reason: Option<String>,
}

/// Summary returned by [`reconcile_interrupted`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Number of interrupted owned containers verified absent / cleaned up.
    pub cleaned: usize,
    /// Number of quarantined or corrupted records remaining (blocking new CI proofs).
    pub quarantined: usize,
}

/// Failed or cancelled `ci.scaleset_run` outcome preserving the primary error alongside optional
/// explicit assignment-bound [`CleanupEvidence`].
///
/// `cleanup` is `Some(...)` ONLY when container absence for this exact assignment was verified
/// (never created on a clear Technician, or identity-checked removal read back absent with durable
/// intent cleared). Uncertain cleanup, identity mismatch, or pre-existing quarantine ALWAYS sets
/// `cleanup: None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFailure {
    pub error: ActionError,
    pub cleanup: Option<Box<CleanupEvidence>>,
}

impl RunFailure {
    /// Constructs a failure carrying explicit verified-cleanup evidence bound to this assignment.
    #[must_use]
    pub fn verified(error: ActionError, evidence: CleanupEvidence) -> Self {
        Self {
            error,
            cleanup: Some(Box::new(evidence)),
        }
    }

    /// Constructs a failure with NO verified-cleanup evidence (forces Hub quarantine).
    #[must_use]
    pub fn unverified(error: ActionError) -> Self {
        Self {
            error,
            cleanup: None,
        }
    }
}

fn cleanup_evidence(request: &RunRequest, disposition: CleanupDisposition) -> CleanupEvidence {
    let common = request.common();
    CleanupEvidence {
        run_id: common.run_id.to_owned(),
        container_name: request.container_name.clone(),
        runner_name: common.runner_name.to_owned(),
        image_alias: request.image_alias.clone(),
        image_fingerprint: request.image_fingerprint.clone(),
        cleanup_verified: true,
        disposition,
    }
}

/// Converts a [`execute`] outcome into the wire [`ActionResult`] receipt, applying the standard
/// credential/command-output redaction and attaching assignment-bound [`CleanupEvidence`] in
/// `output` on verified-clean failures.
#[must_use]
pub fn to_action_result(id: Uuid, outcome: Result<RunResult, RunFailure>) -> ActionResult {
    match outcome {
        Ok(result) => match serde_json::to_value(result) {
            Ok(mut output) => {
                orbit_redact::redact_command_output(action::CI_SCALESET_RUN, &mut output);
                ActionResult::success(id, output)
            }
            Err(err) => ActionResult::failure(id, ActionError::from(err.to_string())),
        },
        Err(RunFailure { error, cleanup }) => {
            let redacted = error.map_message(|text| orbit_redact::redact_credentials(&text));
            match cleanup.and_then(|evidence| serde_json::to_value(evidence).ok()) {
                Some(output) => ActionResult::failure_with_output(id, redacted, output),
                None => ActionResult::failure(id, redacted),
            }
        }
    }
}

struct StateStore<'a> {
    dir: &'a Path,
}

impl<'a> StateStore<'a> {
    fn open(dir: &'a Path) -> Result<Self, ActionError> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|err| {
                ActionError::coded(
                    "ci.scaleset_state_error",
                    format!("open CI state dir: {err}"),
                )
            })?;
        Ok(Self { dir })
    }

    fn record_path(&self, run_id: &str) -> Result<PathBuf, ActionError> {
        if !valid_run_id(run_id) {
            return Err(ActionError::coded(
                "ci.scaleset_input_invalid",
                "invalid run_id for durable state path",
            ));
        }
        Ok(self.dir.join(format!("{run_id}.json")))
    }

    fn write(&self, record: &DurableRunRecord) -> Result<(), ActionError> {
        let path = self.record_path(&record.run_id)?;
        let bytes = serde_json::to_vec(record).map_err(|err| {
            ActionError::coded(
                "ci.scaleset_state_error",
                format!("encode CI durable record: {err}"),
            )
        })?;
        orbit_atomic_file::Publish::new(0o600)
            .write(&path, &bytes)
            .map_err(|err| {
                ActionError::coded(
                    "ci.scaleset_state_error",
                    format!("persist CI durable record: {err}"),
                )
            })
    }

    fn remove(&self, run_id: &str) -> Result<(), ActionError> {
        let path = self.record_path(run_id)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(ActionError::coded(
                "ci.scaleset_state_error",
                format!("remove CI durable record: {err}"),
            )),
        }
    }

    /// Reads every entry in `state_dir`. Any unreadable or corrupted file returns `Err` so the
    /// caller fails closed into quarantine rather than ignoring damaged state.
    fn list_entries(&self) -> io::Result<Vec<(PathBuf, Result<DurableRunRecord, String>)>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(self.dir)? {
            let entry = entry?;
            let path = entry.path();
            let parsed = fs::read(&path)
                .map_err(|err| format!("read {}: {err}", path.display()))
                .and_then(|bytes| {
                    serde_json::from_slice::<DurableRunRecord>(&bytes).map_err(|err| {
                        format!("corrupted durable record {}: {err}", path.display())
                    })
                });
            out.push((path, parsed));
        }
        Ok(out)
    }

    /// Enforces fail-closed single-proof / quarantine admission before any Incus call.
    fn require_clear_for_admission(&self) -> Result<(), ActionError> {
        let entries = self.list_entries().map_err(|err| {
            ActionError::coded(
                "ci.scaleset_quarantined",
                format!("cannot read CI durable state directory: {err}"),
            )
        })?;
        let mut busy: Option<DurableRunRecord> = None;
        for (_, item) in entries {
            match item {
                Err(err) => {
                    return Err(ActionError::coded(
                        "ci.scaleset_quarantined",
                        format!("CI runner state is corrupted; refusing new proof: {err}"),
                    ));
                }
                Ok(rec) if rec.phase == TechnicianPhase::Quarantined => {
                    return Err(ActionError::coded(
                        "ci.scaleset_quarantined",
                        format!(
                            "previous CI proof {} is quarantined pending cleanup verification: {}",
                            rec.run_id,
                            rec.quarantine_reason
                                .as_deref()
                                .unwrap_or("ambiguous outcome")
                        ),
                    ));
                }
                Ok(rec) => {
                    busy.get_or_insert(rec);
                }
            }
        }
        if let Some(rec) = busy {
            return Err(ActionError::coded(
                "ci.scaleset_busy",
                format!(
                    "another CI proof ({}, phase {:?}) is still active or uncleaned (Max 1)",
                    rec.run_id, rec.phase
                ),
            ));
        }
        Ok(())
    }
}

/// Safely reconciles interrupted owned CI runner containers on Technician startup by reading ONLY
/// durable non-secret intent records from `target.state_dir` (never a broad Incus sweep).
///
/// - Absent container -> removes durable record (`cleaned += 1`).
/// - Container present with ALL four matching identity markers (`OWNER_KEY`, `RUN_ID_KEY`,
///   `user.source_image`, `FINGERPRINT_KEY`) -> force-stops, deletes, confirms absent, removes
///   durable record (`cleaned += 1`).
/// - Container present with ANY mismatched marker -> NEVER touches or deletes it; transitions
///   record to `Quarantined` (`quarantined += 1`).
/// - Incus error or corrupted record -> preserves/marks `Quarantined` (`quarantined += 1`).
pub fn reconcile_interrupted(target: &IncusTarget) -> ReconcileReport {
    let mut report = ReconcileReport::default();
    if !target.state_dir.exists() {
        return report;
    }
    let Ok(store) = StateStore::open(&target.state_dir) else {
        tracing::error!(dir = %target.state_dir.display(), "failed to open CI durable state dir during startup reconciliation");
        report.quarantined += 1;
        return report;
    };
    let entries = match store.list_entries() {
        Ok(entries) => entries,
        Err(err) => {
            tracing::error!(%err, "failed to read CI durable state dir during startup reconciliation");
            report.quarantined += 1;
            return report;
        }
    };

    for (path, item) in entries {
        let mut record = match item {
            Ok(rec) => rec,
            Err(reason) => {
                tracing::error!(path = %path.display(), %reason, "corrupted CI durable record blocks new proofs");
                report.quarantined += 1;
                continue;
            }
        };
        if record.phase == TechnicianPhase::Quarantined {
            tracing::warn!(
                run_id = %record.run_id,
                container = %record.container_name,
                reason = ?record.quarantine_reason,
                "preserving quarantined CI durable record on startup"
            );
            report.quarantined += 1;
            continue;
        }

        let rec_target = IncusTarget {
            project: record.project.clone(),
            ..target.clone()
        };
        let cleanup = cleanup_owned_container(
            &rec_target,
            &record.container_name,
            &record.run_id,
            &record.image_alias,
            &record.image_fingerprint,
            Duration::from_secs(RECONCILE_TIMEOUT_SECS),
        );
        match cleanup {
            Ok(()) => {
                if let Err(err) = store.remove(&record.run_id) {
                    tracing::error!(
                        run_id = %record.run_id,
                        code = %err.code(),
                        "failed to remove cleaned CI durable record"
                    );
                    report.quarantined += 1;
                } else {
                    tracing::info!(
                        run_id = %record.run_id,
                        container = %record.container_name,
                        "reconciled interrupted owned CI container on startup"
                    );
                    report.cleaned += 1;
                }
            }
            Err(err) => {
                tracing::error!(
                    run_id = %record.run_id,
                    container = %record.container_name,
                    code = %err.code(),
                    "failed to reconcile interrupted CI container; quarantining"
                );
                record.phase = TechnicianPhase::Quarantined;
                record.updated_at = Utc::now();
                record.quarantine_reason = Some(format!("{}: {}", err.code(), err.message()));
                let _ = store.write(&record);
                report.quarantined += 1;
            }
        }
    }

    report
}

/// Executes one validated [`RunRequest`] against `target`.
///
/// Both the Technician daemon (`executor::scaleset::run_action`) and isolated integration tests
/// call this exact function so production code is exercised end-to-end without duplication.
pub fn execute(
    target: &IncusTarget,
    request: &RunRequest,
    cancel: &OutputCancel,
) -> Result<RunResult, RunFailure> {
    request.validate().map_err(|msg| {
        RunFailure::unverified(ActionError::coded("ci.scaleset_input_invalid", msg))
    })?;
    let common = request.common();

    let store = StateStore::open(&target.state_dir).map_err(RunFailure::unverified)?;
    store
        .require_clear_for_admission()
        .map_err(RunFailure::unverified)?;

    let not_created = |err: ActionError| {
        RunFailure::verified(
            err,
            cleanup_evidence(request, CleanupDisposition::NotCreated),
        )
    };

    if cancel.is_cancelled() {
        return Err(not_created(rpc::cancelled()));
    }

    ensure_and_verify_ci_profile(target).map_err(&not_created)?;
    verify_runner_image(target, &request.image_alias, &request.image_fingerprint)
        .map_err(&not_created)?;
    refuse_if_container_exists(target, &request.container_name).map_err(&not_created)?;

    let pool_driver = read_pool_driver(target).map_err(&not_created)?;
    let root_disk = matches!(pool_driver.as_deref(), Some("zfs" | "btrfs")).then(|| RootDisk {
        pool: target.pool.clone(),
        size: format!("{}GiB", request.limits.root_disk_gib),
    });

    let mut config = BTreeMap::from([
        ("security.privileged".into(), "false".into()),
        ("security.nesting".into(), "false".into()),
        ("limits.cpu".into(), request.limits.cpu.to_string()),
        (
            "limits.memory".into(),
            format!("{}MiB", request.limits.memory_mib),
        ),
        (
            "limits.processes".into(),
            request.limits.processes.to_string(),
        ),
        (OWNER_KEY.into(), OWNER_VALUE.into()),
        (RUN_ID_KEY.into(), common.run_id.to_owned()),
        (FINGERPRINT_KEY.into(), request.image_fingerprint.clone()),
    ]);
    if target.isolated {
        config.insert("security.idmap.isolated".into(), "true".into());
    }

    // Persist strictly non-secret ownership & intent BEFORE calling `instance_create`.
    let now = Utc::now();
    let mut record = DurableRunRecord {
        version: 1,
        run_id: common.run_id.to_owned(),
        project: target.project.clone(),
        container_name: request.container_name.clone(),
        runner_name: common.runner_name.to_owned(),
        image_alias: request.image_alias.clone(),
        image_fingerprint: request.image_fingerprint.clone(),
        owner_key: OWNER_KEY.into(),
        owner_value: OWNER_VALUE.into(),
        run_id_key: RUN_ID_KEY.into(),
        fingerprint_key: FINGERPRINT_KEY.into(),
        phase: TechnicianPhase::IntentRecorded,
        created_at: now,
        updated_at: now,
        quarantine_reason: None,
    };
    store.write(&record).map_err(RunFailure::unverified)?;

    // Arm cleanup guard ONLY after confirming the container did not already exist and persisting
    // intent. The guard verifies all four identity markers before stopping or deleting anything.
    let mut cleanup = CleanupGuard::armed(
        target,
        &request.container_name,
        common.run_id,
        &request.image_alias,
        &request.image_fingerprint,
        common.timeouts.cleanup,
    );

    if let Err(err) = orbit_incus::instance_create(&CreateRequest {
        socket: target.socket.clone(),
        project: target.project.clone(),
        name: request.container_name.clone(),
        image: request.image_alias.clone(),
        config,
        profiles: Some(vec![target.ci_profile_name()]),
        root: root_disk,
        timeout_seconds: CREATE_TIMEOUT_SECS,
    }) {
        let create_err = ActionError::coded(
            "ci.runner_create_failed",
            format!("create CI runner container: {}", err.code),
        );
        // Verify whether Incus partially created the container and clean up or quarantine.
        return match settle_durable_cleanup(&store, &mut record, cleanup.verify_and_remove()) {
            Ok(()) => Err(RunFailure::verified(
                create_err,
                cleanup_evidence(request, CleanupDisposition::RemovedAndAbsent),
            )),
            Err(cleanup_err) => {
                tracing::error!(
                    container = %request.container_name,
                    run_id = %request.run_id,
                    cleanup_code = %cleanup_err.code(),
                    "CI runner cleanup failed after container create error; record quarantined"
                );
                Err(RunFailure::unverified(create_err))
            }
        };
    }

    record.phase = TechnicianPhase::ContainerCreated;
    record.updated_at = Utc::now();
    if let Err(state_err) = store.write(&record) {
        return match settle_durable_cleanup(&store, &mut record, cleanup.verify_and_remove()) {
            Ok(()) => Err(RunFailure::verified(
                state_err,
                cleanup_evidence(request, CleanupDisposition::RemovedAndAbsent),
            )),
            Err(cleanup_err) => {
                tracing::error!(
                    container = %request.container_name,
                    run_id = %request.run_id,
                    cleanup_code = %cleanup_err.code(),
                    "CI runner cleanup failed after state write error; record quarantined"
                );
                Err(RunFailure::unverified(state_err))
            }
        };
    }

    let run_outcome = start_bootstrap_and_run(target, request, cancel);

    record.phase = TechnicianPhase::CleaningUp;
    record.updated_at = Utc::now();
    let _ = store.write(&record);

    let cleanup_outcome = cleanup.verify_and_remove();
    let cleanup_settled = settle_durable_cleanup(&store, &mut record, cleanup_outcome);

    match (run_outcome, cleanup_settled) {
        (Ok((exit_code, output_tail)), Ok(())) => Ok(RunResult {
            run_id: request.run_id.clone(),
            container_name: request.container_name.clone(),
            runner_name: request.runner_name.clone(),
            image_alias: request.image_alias.clone(),
            image_fingerprint: request.image_fingerprint.clone(),
            exit_code,
            cleanup_verified: true,
            output_tail,
        }),
        (Ok(_), Err(cleanup_err)) => Err(RunFailure::unverified(cleanup_err)),
        (Err(run_err), Ok(())) => Err(RunFailure::verified(
            run_err,
            cleanup_evidence(request, CleanupDisposition::RemovedAndAbsent),
        )),
        (Err(run_err), Err(cleanup_err)) => {
            tracing::error!(
                container = %request.container_name,
                run_id = %request.run_id,
                cleanup_code = %cleanup_err.code(),
                "CI runner cleanup failed after execution error; record quarantined"
            );
            Err(RunFailure::unverified(run_err))
        }
    }
}

fn settle_durable_cleanup(
    store: &StateStore<'_>,
    record: &mut DurableRunRecord,
    cleanup_outcome: Result<(), ActionError>,
) -> Result<(), ActionError> {
    match cleanup_outcome {
        Ok(()) => store.remove(&record.run_id),
        Err(err) => {
            record.phase = TechnicianPhase::Quarantined;
            record.updated_at = Utc::now();
            record.quarantine_reason = Some(format!("{}: {}", err.code(), err.message()));
            let _ = store.write(record);
            Err(err)
        }
    }
}

fn start_bootstrap_and_run(
    target: &IncusTarget,
    request: &RunRequest,
    cancel: &OutputCancel,
) -> Result<(i64, String), ActionError> {
    if cancel.is_cancelled() {
        return Err(rpc::cancelled());
    }
    let local = target.local();
    let start_deadline = Instant::now() + Duration::from_secs(BOOTSTRAP_TIMEOUT_SECS);
    local
        .power(
            &target.project,
            &request.container_name,
            Power::Start,
            start_deadline,
        )
        .map_err(|err| {
            ActionError::coded(
                "ci.runner_start_failed",
                format!("start CI runner container: {}", err.code),
            )
        })?;

    if cancel.is_cancelled() {
        return Err(rpc::cancelled());
    }
    let bootstrap_path = FilePath::new(&target.project, &request.container_name, BOOTSTRAP_PATH)
        .map_err(|err| ActionError::coded("ci.runner_bootstrap_failed", err.code))?;
    local
        .publish_file(
            bootstrap_path,
            FileOwner {
                uid: 0,
                gid: 0,
                mode: 0o755,
            },
            BOOTSTRAP_SCRIPT.as_bytes(),
            Instant::now() + Duration::from_secs(BOOTSTRAP_TIMEOUT_SECS),
        )
        .map_err(|err| {
            ActionError::coded(
                "ci.runner_bootstrap_failed",
                format!("install protected CI bootstrap: {}", err.code),
            )
        })?;

    if cancel.is_cancelled() {
        return Err(rpc::cancelled());
    }
    let common = request.common();
    let stdin_line = Zeroizing::new(format!("{}\n", common.jit_config.expose()));
    let argv = [BOOTSTRAP_PATH.to_owned()];
    let cmd = LocalCommand {
        argv: &argv,
        uid: RUNNER_UID,
        gid: RUNNER_GID,
        cwd: RUNNER_WORKDIR,
        stdin: Some(stdin_line.as_bytes()),
        max_output: MAX_OUTPUT_TAIL_BYTES,
    };
    let exec_deadline = Instant::now() + common.timeouts.run;
    let executed = local.exec_read_stdout_cancellable(
        &target.project,
        &request.container_name,
        &cmd,
        exec_deadline,
        cancel,
        bounded_tail,
    );
    drop(stdin_line);

    if cancel.is_cancelled() {
        return Err(rpc::cancelled());
    }

    let executed = executed.map_err(|err| {
        if err.code == "incus.operation_timeout" {
            ActionError::coded(
                "ci.runner_timeout",
                format!(
                    "CI runner exceeded its {}s execution budget",
                    common.timeouts.run.as_secs()
                ),
            )
        } else {
            ActionError::coded(
                "ci.runner_exec_failed",
                format!("CI runner execution failed: {}", err.code),
            )
        }
    })?;

    let mut combined = String::from_utf8_lossy(&executed.stdout).into_owned();
    if !executed.stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&String::from_utf8_lossy(&executed.stderr));
    }
    let redacted = redact_runner_output(&combined, common.jit_config.expose());
    combined.zeroize();
    Ok((executed.code, redacted))
}

fn redact_runner_output(text: &str, jit_config: &str) -> String {
    let mut needles = vec![jit_config.to_owned()];
    let without_jit = orbit_redact::redact_values(text, &needles);
    for needle in &mut needles {
        needle.zeroize();
    }
    orbit_redact::redact_tail_bytes(&without_jit, MAX_OUTPUT_TAIL_BYTES)
}

fn bounded_tail(reader: &mut dyn BufRead) -> io::Result<Vec<u8>> {
    let mut output = Vec::with_capacity(MAX_OUTPUT_TAIL_BYTES);
    let mut chunk = [0_u8; 4096];
    loop {
        let count = reader.read(&mut chunk)?;
        if count == 0 {
            return Ok(output);
        }
        let excess = (output.len() + count).saturating_sub(MAX_OUTPUT_TAIL_BYTES);
        if excess > 0 {
            output.drain(..excess);
        }
        output.extend_from_slice(&chunk[..count]);
    }
}

fn expected_acl_config() -> BTreeMap<String, String> {
    BTreeMap::from([(OWNER_KEY.into(), OWNER_VALUE.into())])
}

fn ci_egress_rules(gateway: Ipv4Addr) -> Vec<AclRule> {
    vec![AclRule {
        action: "allow".into(),
        state: "enabled".into(),
        description: "Orbit CI: node egress proxy only".into(),
        destination: format!("{gateway}/32"),
        protocol: "tcp".into(),
        destination_port: EGRESS_PROXY_PORT.to_string(),
        ..AclRule::default()
    }]
}

fn ci_nic(bridge: &str, acl_name: &str) -> BTreeMap<String, String> {
    [
        ("type", "nic"),
        ("name", "eth0"),
        ("network", bridge),
        ("security.port_isolation", "true"),
        ("security.ipv4_filtering", "true"),
        ("security.mac_filtering", "true"),
        ("security.acls", acl_name),
        ("security.acls.default.egress.action", "reject"),
        ("security.acls.default.ingress.action", "reject"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect()
}

fn ci_no_proxy(gateway: &str) -> String {
    let mut list = format!("localhost,127.0.0.1,::1,{gateway}");
    for domain in orbit_proxy::DEFAULT_PRIVATE_TLDS {
        list.push_str(",.");
        list.push_str(domain);
    }
    list
}

fn expected_profile_config(gateway: Ipv4Addr) -> BTreeMap<String, String> {
    let gateway = gateway.to_string();
    let proxy = format!("http://{gateway}:{EGRESS_PROXY_PORT}");
    let no_proxy = ci_no_proxy(&gateway);
    BTreeMap::from([
        (OWNER_KEY.into(), OWNER_VALUE.into()),
        ("security.privileged".into(), "false".into()),
        ("security.nesting".into(), "false".into()),
        ("environment.HTTP_PROXY".into(), proxy.clone()),
        ("environment.HTTPS_PROXY".into(), proxy.clone()),
        ("environment.http_proxy".into(), proxy.clone()),
        ("environment.https_proxy".into(), proxy),
        ("environment.NO_PROXY".into(), no_proxy.clone()),
        ("environment.no_proxy".into(), no_proxy),
        ("environment.NODE_USE_ENV_PROXY".into(), "1".into()),
    ])
}

fn expected_profile_devices(
    pool: &str,
    bridge: &str,
    acl_name: &str,
) -> BTreeMap<String, BTreeMap<String, String>> {
    BTreeMap::from([
        (
            "root".into(),
            BTreeMap::from([
                ("type".into(), "disk".into()),
                ("path".into(), "/".into()),
                ("pool".into(), pool.to_owned()),
            ]),
        ),
        ("eth0".into(), ci_nic(bridge, acl_name)),
    ])
}

/// Ensures (ONLY when absent) and strictly verifies the dedicated restricted `orbit-ci` ACL and
/// profile.
///
/// If either the ACL or profile already exists and is unowned, shared with any foreign resource,
/// or drifted in ANY description/config/rule/device field, refuses immediately WITHOUT mutating
/// Incus so existing Sabre infrastructure is never altered.
pub fn ensure_and_verify_ci_profile(target: &IncusTarget) -> Result<(), ActionError> {
    let acl_name = target.ci_acl_name();
    let profile_name = target.ci_profile_name();
    let expected_acl_cfg = expected_acl_config();
    let expected_egress = ci_egress_rules(target.bridge_gateway);
    let expected_profile_url = target.expected_profile_url();

    // 1. Inspect ACL READ-ONLY first; NEVER mutate an existing ACL.
    let acl_query = AclQuery {
        socket: target.socket.clone(),
        project: "default".into(),
        name: acl_name.clone(),
        timeout_ms: PROFILE_TIMEOUT_MS,
    };
    match orbit_incus::acl_read(&acl_query).map_err(|err| {
        ActionError::coded(
            "ci.runner_profile_failed",
            format!("read CI ACL {acl_name}: {}", err.code),
        )
    })? {
        AclRead::Absent => {
            orbit_incus::acl_ensure(&AclRequest {
                socket: target.socket.clone(),
                project: "default".into(),
                name: acl_name.clone(),
                timeout_ms: PROFILE_TIMEOUT_MS,
                description: ACL_DESCRIPTION.into(),
                config: expected_acl_cfg.clone(),
                egress: expected_egress.clone(),
                ingress: Vec::new(),
                ..AclRequest::default()
            })
            .map_err(|err| {
                ActionError::coded(
                    "ci.runner_profile_failed",
                    format!("create CI ACL {acl_name}: {}", err.code),
                )
            })?;
            let read_back = orbit_incus::acl_read(&acl_query).map_err(|err| {
                ActionError::coded(
                    "ci.runner_profile_invalid",
                    format!("verify CI ACL {acl_name}: {}", err.code),
                )
            })?;
            verify_ci_acl(
                &acl_name,
                read_back,
                &expected_acl_cfg,
                &expected_egress,
                &expected_profile_url,
            )?;
        }
        present => {
            verify_ci_acl(
                &acl_name,
                present,
                &expected_acl_cfg,
                &expected_egress,
                &expected_profile_url,
            )?;
        }
    }

    // 2. Inspect Profile READ-ONLY first; NEVER mutate an existing profile.
    let expected_cfg = expected_profile_config(target.bridge_gateway);
    let expected_devs = expected_profile_devices(&target.pool, &target.bridge, &acl_name);
    let profile_query = ProfileQuery {
        socket: target.socket.clone(),
        project: target.project.clone(),
        name: profile_name.clone(),
        timeout_ms: PROFILE_TIMEOUT_MS,
    };
    match orbit_incus::profile_read(&profile_query).map_err(|err| {
        ActionError::coded(
            "ci.runner_profile_failed",
            format!("read CI profile {profile_name}: {}", err.code),
        )
    })? {
        ProfileRead::Absent => {
            orbit_incus::profile_ensure(&ProfileRequest {
                socket: target.socket.clone(),
                project: target.project.clone(),
                name: profile_name.clone(),
                timeout_ms: PROFILE_TIMEOUT_MS,
                description: Some(PROFILE_DESCRIPTION.into()),
                config: expected_cfg.clone(),
                devices: expected_devs.clone(),
                host_sources: Vec::new(),
                ..ProfileRequest::default()
            })
            .map_err(|err| {
                ActionError::coded(
                    "ci.runner_profile_failed",
                    format!("create CI profile {profile_name}: {}", err.code),
                )
            })?;
            let read_back = orbit_incus::profile_read(&profile_query).map_err(|err| {
                ActionError::coded(
                    "ci.runner_profile_invalid",
                    format!("verify CI profile {profile_name}: {}", err.code),
                )
            })?;
            verify_ci_profile(&profile_name, read_back, &expected_cfg, &expected_devs)?;
        }
        present => {
            verify_ci_profile(&profile_name, present, &expected_cfg, &expected_devs)?;
        }
    }

    Ok(())
}

fn verify_ci_acl(
    acl_name: &str,
    read: AclRead,
    expected_config: &BTreeMap<String, String>,
    expected_egress: &[AclRule],
    expected_profile_url: &str,
) -> Result<(), ActionError> {
    let AclRead::Present {
        description,
        config,
        ingress,
        egress,
        used_by,
        ..
    } = read
    else {
        return Err(ActionError::coded(
            "ci.runner_profile_invalid",
            format!("CI ACL {acl_name} is absent"),
        ));
    };

    if config.get(OWNER_KEY).map(String::as_str) != Some(OWNER_VALUE) {
        return Err(ActionError::coded(
            "ci.runner_acl_unowned",
            format!("CI ACL {acl_name} lacks Orbit CI ownership marker; refusing without mutation"),
        ));
    }

    if used_by.iter().any(|u| u != expected_profile_url) {
        return Err(ActionError::coded(
            "ci.runner_acl_shared",
            format!(
                "CI ACL {acl_name} is referenced by unexpected resource(s); refusing without mutation"
            ),
        ));
    }

    if description != ACL_DESCRIPTION
        || config != *expected_config
        || !ingress.is_empty()
        || egress != expected_egress
    {
        return Err(ActionError::coded(
            "ci.runner_acl_drifted",
            format!(
                "CI ACL {acl_name} drifted from strict allowed egress-proxy rules/config; refusing without mutation"
            ),
        ));
    }

    Ok(())
}

fn verify_ci_profile(
    profile_name: &str,
    read: ProfileRead,
    expected_config: &BTreeMap<String, String>,
    expected_devices: &BTreeMap<String, BTreeMap<String, String>>,
) -> Result<(), ActionError> {
    let ProfileRead::Present {
        description,
        config,
        devices,
        used_by,
        ..
    } = read
    else {
        return Err(ActionError::coded(
            "ci.runner_profile_invalid",
            format!("CI profile {profile_name} is absent"),
        ));
    };

    if config.get(OWNER_KEY).map(String::as_str) != Some(OWNER_VALUE) {
        return Err(ActionError::coded(
            "ci.runner_profile_unowned",
            format!(
                "CI profile {profile_name} lacks Orbit CI ownership marker; refusing without mutation"
            ),
        ));
    }

    if !used_by.is_empty() {
        return Err(ActionError::coded(
            "ci.runner_profile_shared",
            format!(
                "CI profile {profile_name} is currently in use ({} user(s)); refusing without mutation",
                used_by.len()
            ),
        ));
    }

    if description != PROFILE_DESCRIPTION
        || config != *expected_config
        || devices != *expected_devices
    {
        return Err(ActionError::coded(
            "ci.runner_profile_drifted",
            format!(
                "CI profile {profile_name} drifted from strict allowed config/devices; refusing without mutation"
            ),
        ));
    }

    Ok(())
}

fn verify_runner_image(
    target: &IncusTarget,
    image_alias: &str,
    expected_fingerprint: &str,
) -> Result<(), ActionError> {
    let local = target.local();
    let deadline = Instant::now() + Duration::from_secs(30);
    let alias = local
        .image_alias(&target.project, image_alias, deadline)
        .map_err(|err| {
            ActionError::coded(
                "ci.runner_image_unverified",
                format!("read runner image alias {image_alias}: {}", err.code),
            )
        })?
        .ok_or_else(|| {
            ActionError::coded(
                "ci.runner_image_unverified",
                format!("runner image alias {image_alias} does not exist"),
            )
        })?;
    if alias.fingerprint != expected_fingerprint {
        return Err(ActionError::coded(
            "ci.runner_image_unverified",
            format!(
                "runner image alias {image_alias} fingerprint mismatch (expected {expected_fingerprint})"
            ),
        ));
    }
    let exists = local
        .image_exists(&target.project, expected_fingerprint, deadline)
        .map_err(|err| {
            ActionError::coded(
                "ci.runner_image_unverified",
                format!("verify runner image {expected_fingerprint}: {}", err.code),
            )
        })?;
    if !exists {
        return Err(ActionError::coded(
            "ci.runner_image_unverified",
            format!("runner image {expected_fingerprint} is absent"),
        ));
    }
    Ok(())
}

fn refuse_if_container_exists(
    target: &IncusTarget,
    container_name: &str,
) -> Result<(), ActionError> {
    let deadline = Instant::now() + Duration::from_secs(30);
    match target
        .local()
        .builder(&target.project, container_name, deadline)
        .map_err(|err| ActionError::coded("ci.incus_unavailable", err.code))?
    {
        None => Ok(()),
        Some(_) => Err(ActionError::coded(
            "ci.runner_name_exists",
            format!("container {container_name} already exists; refusing to reuse or overwrite it"),
        )),
    }
}

fn read_pool_driver(target: &IncusTarget) -> Result<Option<String>, ActionError> {
    let read = orbit_incus::pool_read(&PoolQuery {
        socket: target.socket.clone(),
        pool: target.pool.clone(),
        timeout_ms: 30_000,
    });
    match read {
        Ok(pool) => Ok(Some(pool.driver)),
        Err(err) if err.code == "incus.pool_missing" => Ok(None),
        Err(err) => Err(ActionError::coded(
            "ci.incus_unavailable",
            format!("read storage pool {}: {}", target.pool, err.code),
        )),
    }
}

/// RAII cleanup guard ensuring disposable CI containers are verified for run ownership and
/// removed on every exit path, including timeout, failure, cancellation, or unwind.
struct CleanupGuard<'a> {
    target: &'a IncusTarget,
    container_name: String,
    run_id: String,
    image_alias: String,
    image_fingerprint: String,
    cleanup_timeout: Duration,
    armed: bool,
}

impl<'a> CleanupGuard<'a> {
    fn armed(
        target: &'a IncusTarget,
        container_name: &str,
        run_id: &str,
        image_alias: &str,
        image_fingerprint: &str,
        cleanup_timeout: Duration,
    ) -> Self {
        Self {
            target,
            container_name: container_name.to_owned(),
            run_id: run_id.to_owned(),
            image_alias: image_alias.to_owned(),
            image_fingerprint: image_fingerprint.to_owned(),
            cleanup_timeout,
            armed: true,
        }
    }

    fn verify_and_remove(&mut self) -> Result<(), ActionError> {
        if !self.armed {
            return Ok(());
        }
        self.armed = false;
        cleanup_owned_container(
            self.target,
            &self.container_name,
            &self.run_id,
            &self.image_alias,
            &self.image_fingerprint,
            self.cleanup_timeout,
        )
    }
}

impl Drop for CleanupGuard<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Err(err) = self.verify_and_remove()
        {
            tracing::error!(
                container = %self.container_name,
                run_id = %self.run_id,
                code = %err.code(),
                "best-effort CI runner cleanup failed on drop"
            );
        }
    }
}

/// Verifies all four ownership identity markers on `container_name`, force-stops if running,
/// deletes it, and confirms it reads back as absent. Refuses to touch any container whose identity
/// markers do not match `(OWNER_VALUE, run_id, image_alias, image_fingerprint)`.
pub fn cleanup_owned_container(
    target: &IncusTarget,
    container_name: &str,
    run_id: &str,
    image_alias: &str,
    image_fingerprint: &str,
    timeout: Duration,
) -> Result<(), ActionError> {
    let deadline = Instant::now() + timeout;
    let local = target.local();
    let Some(container) = local
        .builder(&target.project, container_name, deadline)
        .map_err(|err| ActionError::coded("ci.runner_cleanup_failed", err.code))?
    else {
        return Ok(());
    };

    let owner_ok = container.config.get(OWNER_KEY).map(String::as_str) == Some(OWNER_VALUE);
    let run_ok = container.config.get(RUN_ID_KEY).map(String::as_str) == Some(run_id);
    let image_ok = container
        .config
        .get("user.source_image")
        .map(String::as_str)
        == Some(image_alias);
    let fp_ok =
        container.config.get(FINGERPRINT_KEY).map(String::as_str) == Some(image_fingerprint);
    if !(owner_ok && run_ok && image_ok && fp_ok) {
        return Err(ActionError::coded(
            "ci.runner_cleanup_identity_mismatch",
            format!(
                "refusing to delete container {container_name}: ownership identity does not match run {run_id}"
            ),
        ));
    }

    if !container.is_stopped() {
        local
            .power(&target.project, container_name, Power::Kill, deadline)
            .map_err(|err| {
                ActionError::coded(
                    "ci.runner_cleanup_failed",
                    format!("force-stop CI runner {container_name}: {}", err.code),
                )
            })?;
    }

    local
        .delete_instance(&target.project, container_name, deadline)
        .map_err(|err| {
            ActionError::coded(
                "ci.runner_cleanup_failed",
                format!("delete CI runner {container_name}: {}", err.code),
            )
        })?;

    match local
        .builder(&target.project, container_name, deadline)
        .map_err(|err| ActionError::coded("ci.runner_cleanup_failed", err.code))?
    {
        None => Ok(()),
        Some(_) => Err(ActionError::coded(
            "ci.runner_cleanup_failed",
            format!("CI runner {container_name} still exists after deletion"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use orbit_incus::fake::{ExecReply, Fake};
    use orbit_proto::scaleset::{JitConfig, ResourceLimits};
    use serde_json::json;

    use super::*;

    const FP: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const CANARY_JIT: &str = "eyJ0b2tlbiI6InNlY3JldC1qaXQtY2FuYXJ5LTk4NzY1NDMyMSJ9";

    fn setup_fake_incus() -> (Fake, tempfile::TempDir, IncusTarget) {
        let fake = Fake::new();
        let state_tmp = tempfile::tempdir().expect("state tempdir");
        fake.insert(
            "/1.0/projects/orbit-instances",
            json!({
                "name": "orbit-instances",
                "config": {
                    "features.profiles": "true",
                    "features.images": "true",
                    "restricted": "true",
                    "restricted.containers.privilege": "isolated"
                }
            }),
        );
        fake.insert(
            "/1.0/storage-pools/orbit-instances",
            json!({"name": "orbit-instances", "driver": "btrfs", "config": {}}),
        );
        fake.insert(
            "/1.0/images/aliases/orbit-ci-runner-2.339.0?project=orbit-instances",
            json!({"name": "orbit-ci-runner-2.339.0", "target": FP}),
        );
        fake.insert(
            &format!("/1.0/images/{FP}?project=orbit-instances"),
            json!({"fingerprint": FP}),
        );
        let target = IncusTarget {
            socket: Some(fake.socket()),
            prefix: "orbit".into(),
            project: "orbit-instances".into(),
            pool: "orbit-instances".into(),
            bridge: "orbitinst0".into(),
            bridge_gateway: Ipv4Addr::new(10, 253, 0, 1),
            isolated: true,
            state_dir: state_tmp.path().join("ci-scaleset"),
        };
        (fake, state_tmp, target)
    }

    fn sample_request() -> RunRequest {
        RunRequest {
            run_id: "proof-run-42".into(),
            container_name: "orbit-ci-proof42".into(),
            runner_name: "orbit-ci-runner-42".into(),
            image_alias: "orbit-ci-runner-2.339.0".into(),
            image_fingerprint: FP.into(),
            jit_config: JitConfig::try_new(CANARY_JIT.into()).unwrap(),
            limits: ResourceLimits::default(),
            timeout_seconds: 30,
            cleanup_timeout_seconds: 30,
        }
    }

    #[test]
    fn full_lifecycle_uses_restricted_profile_private_stdin_handoff_and_verified_cleanup() {
        let (fake, _tmp, target) = setup_fake_incus();
        fake.on_exec(|_instance, argv| {
            if argv.first().map(String::as_str) == Some("mv") {
                return ExecReply {
                    code: 0,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                };
            }
            ExecReply {
                code: 0,
                stdout: format!(
                    "Runner 2.339.0 completed\nACTIONS_RUNNER_INPUT_JITCONFIG={CANARY_JIT}\n"
                )
                .into_bytes(),
                stderr: b"ghs_abcdefghijklmnopqrstuvwxyz123456\n".to_vec(),
            }
        });

        let req = sample_request();
        let cancel = OutputCancel::default();
        let res = execute(&target, &req, &cancel).expect("execution succeeds");
        assert_eq!(res.exit_code, 0);
        assert!(res.cleanup_verified);
        assert!(!res.output_tail.contains(CANARY_JIT), "{}", res.output_tail);
        assert!(
            !res.output_tail
                .contains("ghs_abcdefghijklmnopqrstuvwxyz123456"),
            "{}",
            res.output_tail
        );
        assert!(res.output_tail.contains("Runner 2.339.0 completed"));

        // Durable intent record was removed after verified cleanup.
        assert_eq!(
            fs::read_dir(&target.state_dir).unwrap().count(),
            0,
            "durable intent file must be removed after verified cleanup"
        );

        // Verify restricted orbit-ci ACL & profile carry ownership markers and exact shape.
        let acl = fake
            .doc("/1.0/network-acls/orbit-ci?project=default")
            .expect("orbit-ci ACL created");
        assert_eq!(acl["config"][OWNER_KEY], OWNER_VALUE);
        assert_eq!(acl["egress"].as_array().unwrap().len(), 1);
        assert_eq!(acl["egress"][0]["destination"], "10.253.0.1/32");
        assert_eq!(acl["egress"][0]["destination_port"], "3128");
        assert_eq!(acl["ingress"].as_array().unwrap().len(), 0);

        let profile = fake
            .doc("/1.0/profiles/orbit-ci?project=orbit-instances")
            .expect("orbit-ci profile created");
        assert_eq!(profile["config"][OWNER_KEY], OWNER_VALUE);
        assert_eq!(profile["config"]["security.privileged"], "false");
        assert_eq!(profile["config"]["security.nesting"], "false");
        assert_eq!(profile["devices"]["eth0"]["security.acls"], "orbit-ci");
        assert_eq!(
            profile["devices"]["eth0"]["security.acls.default.egress.action"],
            "reject"
        );
        assert_eq!(
            profile["devices"]["eth0"]["security.acls.default.ingress.action"],
            "reject"
        );
        assert_eq!(profile["devices"].as_object().unwrap().len(), 2);

        // Verify container was created with ONLY orbit-ci profile, unprivileged bounds, all four
        // identity markers, and zero secrets in any Incus API call or argv.
        let calls = fake.calls();
        for call in &calls {
            let serialized = serde_json::to_string(&call.body).unwrap();
            assert!(
                !serialized.contains(CANARY_JIT),
                "JIT config leaked into Incus call {} {}: {serialized}",
                call.method,
                call.target
            );
        }
        let create = calls
            .iter()
            .find(|c| c.method == "POST" && c.target == "/1.0/instances?project=orbit-instances")
            .expect("instance created");
        assert_eq!(create.body["profiles"], json!(["orbit-ci"]));
        assert_eq!(create.body["config"]["security.privileged"], "false");
        assert_eq!(create.body["config"]["security.nesting"], "false");
        assert_eq!(create.body["config"]["security.idmap.isolated"], "true");
        assert_eq!(create.body["config"][OWNER_KEY], OWNER_VALUE);
        assert_eq!(create.body["config"][RUN_ID_KEY], "proof-run-42");
        assert_eq!(create.body["config"][FINGERPRINT_KEY], FP);

        // Verify bootstrap exec used unprivileged uid/gid 1001, zero secrets in argv, and passed
        // JIT config solely over private stdin WebSocket.
        let bootstrap_exec = calls
            .iter()
            .find(|c| {
                c.method == "POST"
                    && c.target == "/1.0/instances/orbit-ci-proof42/exec?project=orbit-instances"
                    && c.body["command"] == json!([BOOTSTRAP_PATH])
            })
            .expect("bootstrap exec recorded");
        assert_eq!(bootstrap_exec.body["user"], RUNNER_UID);
        assert_eq!(bootstrap_exec.body["group"], RUNNER_GID);
        assert_eq!(bootstrap_exec.body["cwd"], RUNNER_WORKDIR);

        let stdins = fake.exec_stdins();
        let (_, _, handed_off) = stdins
            .iter()
            .find(|(inst, argv, _)| {
                inst == "orbit-ci-proof42" && argv == &[BOOTSTRAP_PATH.to_owned()]
            })
            .expect("stdin handoff recorded");
        assert_eq!(
            String::from_utf8_lossy(handed_off),
            format!("{CANARY_JIT}\n")
        );

        // Verify container was deleted and is absent.
        assert!(
            fake.doc("/1.0/instances/orbit-ci-proof42?project=orbit-instances")
                .is_none(),
            "disposable CI container must be removed"
        );

        // A second run reuses the exact owned ACL & profile READ-ONLY (zero PUTs/POSTs on ACL/profile).
        let before_second = fake.calls().len();
        let mut second = sample_request();
        second.run_id = "proof-run-43".into();
        second.container_name = "orbit-ci-proof43".into();
        execute(&target, &second, &cancel)
            .expect("second execution succeeds without mutating ACL/profile");
        let second_calls = &fake.calls()[before_second..];
        assert!(
            !second_calls
                .iter()
                .any(|c| matches!(c.method.as_str(), "POST" | "PUT" | "PATCH")
                    && (c.target.starts_with("/1.0/network-acls")
                        || c.target.starts_with("/1.0/profiles"))),
            "owned matching ACL/profile must never be mutated: {second_calls:?}"
        );
    }

    #[test]
    fn refuses_unowned_shared_or_drifted_acl_and_profile_without_mutation() {
        // 1. Unowned pre-existing ACL -> refused with zero writes.
        {
            let (fake, _tmp, target) = setup_fake_incus();
            let acl_key = "/1.0/network-acls/orbit-ci?project=default";
            let foreign_acl = json!({
                "name": "orbit-ci",
                "description": "Sabre manual ACL",
                "config": {},
                "ingress": [],
                "egress": [{"action": "allow", "state": "enabled", "destination": "0.0.0.0/0"}],
                "used_by": []
            });
            fake.insert(acl_key, foreign_acl.clone());

            let err = execute(&target, &sample_request(), &OutputCancel::default()).unwrap_err();
            assert_eq!(err.error.code(), "ci.runner_acl_unowned");
            assert_eq!(
                err.cleanup.as_ref().map(|c| c.disposition),
                Some(CleanupDisposition::NotCreated)
            );
            assert_eq!(fake.doc(acl_key).unwrap(), foreign_acl);
            assert!(
                !fake.calls().iter().any(|c| c.method != "GET"),
                "no mutation allowed on unowned ACL"
            );
        }

        // 2. Owned ACL shared with another profile/Sabre container -> refused with zero writes.
        {
            let (fake, _tmp, target) = setup_fake_incus();
            let acl_key = "/1.0/network-acls/orbit-ci?project=default";
            let shared_acl = json!({
                "name": "orbit-ci",
                "description": ACL_DESCRIPTION,
                "config": {OWNER_KEY: OWNER_VALUE},
                "ingress": [],
                "egress": ci_egress_rules(target.bridge_gateway),
                "used_by": [
                    "/1.0/profiles/orbit-ci?project=orbit-instances",
                    "/1.0/profiles/sabre-prod?project=orbit-instances"
                ]
            });
            fake.insert(acl_key, shared_acl.clone());

            let err = execute(&target, &sample_request(), &OutputCancel::default()).unwrap_err();
            assert_eq!(err.error.code(), "ci.runner_acl_shared");
            assert_eq!(
                err.cleanup.as_ref().map(|c| c.disposition),
                Some(CleanupDisposition::NotCreated)
            );
            assert_eq!(fake.doc(acl_key).unwrap(), shared_acl);
            assert!(!fake.calls().iter().any(|c| c.method != "GET"));
        }

        // 3. Owned ACL drifted (extra ingress rule or extra config key) -> refused with zero writes.
        {
            let (fake, _tmp, target) = setup_fake_incus();
            let acl_key = "/1.0/network-acls/orbit-ci?project=default";
            let drifted_acl = json!({
                "name": "orbit-ci",
                "description": ACL_DESCRIPTION,
                "config": {OWNER_KEY: OWNER_VALUE, "user.extra": "drift"},
                "ingress": [],
                "egress": ci_egress_rules(target.bridge_gateway),
                "used_by": []
            });
            fake.insert(acl_key, drifted_acl.clone());

            let err = execute(&target, &sample_request(), &OutputCancel::default()).unwrap_err();
            assert_eq!(err.error.code(), "ci.runner_acl_drifted");
            assert_eq!(
                err.cleanup.as_ref().map(|c| c.disposition),
                Some(CleanupDisposition::NotCreated)
            );
            assert_eq!(fake.doc(acl_key).unwrap(), drifted_acl);
            assert!(!fake.calls().iter().any(|c| c.method != "GET"));
        }

        // 4. Unowned pre-existing profile -> refused with zero profile writes.
        {
            let (fake, _tmp, target) = setup_fake_incus();
            let acl_key = "/1.0/network-acls/orbit-ci?project=default";
            fake.insert(
                acl_key,
                json!({
                    "name": "orbit-ci",
                    "description": ACL_DESCRIPTION,
                    "config": {OWNER_KEY: OWNER_VALUE},
                    "ingress": [],
                    "egress": ci_egress_rules(target.bridge_gateway),
                    "used_by": []
                }),
            );
            let prof_key = "/1.0/profiles/orbit-ci?project=orbit-instances";
            let unowned_prof = json!({
                "name": "orbit-ci",
                "project": "orbit-instances",
                "description": "Sabre existing profile",
                "config": {"security.privileged": "false"},
                "devices": {},
                "used_by": []
            });
            fake.insert(prof_key, unowned_prof.clone());

            let err = execute(&target, &sample_request(), &OutputCancel::default()).unwrap_err();
            assert_eq!(err.error.code(), "ci.runner_profile_unowned");
            assert_eq!(
                err.cleanup.as_ref().map(|c| c.disposition),
                Some(CleanupDisposition::NotCreated)
            );
            assert_eq!(fake.doc(prof_key).unwrap(), unowned_prof);
            assert!(!fake.calls().iter().any(|c| c.method != "GET"));
        }

        // 5. Owned profile currently used_by an existing container -> refused with zero writes.
        {
            let (fake, _tmp, target) = setup_fake_incus();
            fake.insert(
                "/1.0/network-acls/orbit-ci?project=default",
                json!({
                    "name": "orbit-ci",
                    "description": ACL_DESCRIPTION,
                    "config": {OWNER_KEY: OWNER_VALUE},
                    "ingress": [],
                    "egress": ci_egress_rules(target.bridge_gateway),
                    "used_by": []
                }),
            );
            let prof_key = "/1.0/profiles/orbit-ci?project=orbit-instances";
            let shared_prof = json!({
                "name": "orbit-ci",
                "project": "orbit-instances",
                "description": PROFILE_DESCRIPTION,
                "config": expected_profile_config(target.bridge_gateway),
                "devices": expected_profile_devices(&target.pool, &target.bridge, "orbit-ci"),
                "used_by": ["/1.0/instances/sabre-live?project=orbit-instances"]
            });
            fake.insert(prof_key, shared_prof.clone());

            let err = execute(&target, &sample_request(), &OutputCancel::default()).unwrap_err();
            assert_eq!(err.error.code(), "ci.runner_profile_shared");
            assert_eq!(
                err.cleanup.as_ref().map(|c| c.disposition),
                Some(CleanupDisposition::NotCreated)
            );
            assert_eq!(fake.doc(prof_key).unwrap(), shared_prof);
            assert!(!fake.calls().iter().any(|c| c.method != "GET"));
        }

        // 6. Owned profile drifted (extra config key like environment.LD_PRELOAD or extra device) -> refused without mutation.
        {
            let (fake, _tmp, target) = setup_fake_incus();
            fake.insert(
                "/1.0/network-acls/orbit-ci?project=default",
                json!({
                    "name": "orbit-ci",
                    "description": ACL_DESCRIPTION,
                    "config": {OWNER_KEY: OWNER_VALUE},
                    "ingress": [],
                    "egress": ci_egress_rules(target.bridge_gateway),
                    "used_by": []
                }),
            );
            let prof_key = "/1.0/profiles/orbit-ci?project=orbit-instances";
            let mut drifted_cfg = expected_profile_config(target.bridge_gateway);
            drifted_cfg.insert("environment.LD_PRELOAD".into(), "/tmp/evil.so".into());
            let drifted_prof = json!({
                "name": "orbit-ci",
                "project": "orbit-instances",
                "description": PROFILE_DESCRIPTION,
                "config": drifted_cfg,
                "devices": expected_profile_devices(&target.pool, &target.bridge, "orbit-ci"),
                "used_by": []
            });
            fake.insert(prof_key, drifted_prof.clone());

            let err = execute(&target, &sample_request(), &OutputCancel::default()).unwrap_err();
            assert_eq!(err.error.code(), "ci.runner_profile_drifted");
            assert_eq!(
                err.cleanup.as_ref().map(|c| c.disposition),
                Some(CleanupDisposition::NotCreated)
            );
            assert_eq!(fake.doc(prof_key).unwrap(), drifted_prof);
            assert!(!fake.calls().iter().any(|c| c.method != "GET"));
        }
    }

    #[test]
    fn refuses_existing_container_name_without_touching_or_deleting_it() {
        let (fake, _tmp, target) = setup_fake_incus();
        let existing_key = "/1.0/instances/orbit-ci-proof42?project=orbit-instances";
        fake.insert(
            existing_key,
            json!({
                "name": "orbit-ci-proof42",
                "status": "Running",
                "config": {"user.source_image": "some-other-image"}
            }),
        );

        let err = execute(&target, &sample_request(), &OutputCancel::default()).unwrap_err();
        assert_eq!(err.error.code(), "ci.runner_name_exists");
        assert_eq!(
            err.cleanup.as_ref().map(|c| c.disposition),
            Some(CleanupDisposition::NotCreated)
        );
        assert!(
            fake.doc(existing_key).is_some(),
            "pre-existing container must never be deleted"
        );
        assert!(
            !fake.calls().iter().any(|c| c.method == "DELETE"),
            "no delete call may run on existing-name refusal"
        );
    }

    #[test]
    fn refuses_missing_or_mismatched_image_fingerprint() {
        let (fake, _tmp, target) = setup_fake_incus();
        let mut bad = sample_request();
        bad.image_fingerprint = "f".repeat(64);
        let err = execute(&target, &bad, &OutputCancel::default()).unwrap_err();
        assert_eq!(err.error.code(), "ci.runner_image_unverified");
        assert_eq!(
            err.cleanup.as_ref().map(|c| c.disposition),
            Some(CleanupDisposition::NotCreated)
        );
        assert!(
            !fake
                .calls()
                .iter()
                .any(|c| c.target.starts_with("/1.0/instances?")),
            "no container may be created when image fingerprint mismatches"
        );
    }

    #[test]
    fn cleanup_refuses_to_delete_container_with_mismatched_identity_markers() {
        let (fake, _tmp, target) = setup_fake_incus();
        let key = "/1.0/instances/orbit-ci-proof42?project=orbit-instances";
        fake.insert(
            key,
            json!({
                "name": "orbit-ci-proof42",
                "status": "Running",
                "config": {
                    "user.source_image": "orbit-ci-runner-2.339.0",
                    OWNER_KEY: OWNER_VALUE,
                    RUN_ID_KEY: "proof-run-42",
                    FINGERPRINT_KEY: "f".repeat(64)
                }
            }),
        );

        let err = cleanup_owned_container(
            &target,
            "orbit-ci-proof42",
            "proof-run-42",
            "orbit-ci-runner-2.339.0",
            FP,
            Duration::from_secs(10),
        )
        .unwrap_err();
        assert_eq!(err.code(), "ci.runner_cleanup_identity_mismatch");
        assert!(
            fake.doc(key).is_some(),
            "container with mismatched fingerprint marker must never be deleted"
        );
    }

    #[test]
    fn startup_reconcile_cleans_exact_owned_container_and_never_sweeps_foreign_containers() {
        let (fake, _tmp, target) = setup_fake_incus();
        let store = StateStore::open(&target.state_dir).unwrap();
        let now = Utc::now();

        // Interrupted owned container left running after Technician crash.
        let owned_key = "/1.0/instances/orbit-ci-crashed1?project=orbit-instances";
        fake.insert(
            owned_key,
            json!({
                "name": "orbit-ci-crashed1",
                "status": "Running",
                "config": {
                    "user.source_image": "orbit-ci-runner-2.339.0",
                    OWNER_KEY: OWNER_VALUE,
                    RUN_ID_KEY: "proof-crashed-1",
                    FINGERPRINT_KEY: FP
                }
            }),
        );
        // Foreign container with orbit-ci-* prefix NOT in durable intent store -> MUST NEVER BE SWEPT!
        let foreign_key = "/1.0/instances/orbit-ci-foreign99?project=orbit-instances";
        fake.insert(
            foreign_key,
            json!({
                "name": "orbit-ci-foreign99",
                "status": "Running",
                "config": {
                    "user.source_image": "orbit-ci-runner-2.339.0",
                    OWNER_KEY: OWNER_VALUE,
                    RUN_ID_KEY: "other-run",
                    FINGERPRINT_KEY: FP
                }
            }),
        );
        store
            .write(&DurableRunRecord {
                version: 1,
                run_id: "proof-crashed-1".into(),
                project: target.project.clone(),
                container_name: "orbit-ci-crashed1".into(),
                runner_name: "orbit-ci-runner-crashed1".into(),
                image_alias: "orbit-ci-runner-2.339.0".into(),
                image_fingerprint: FP.into(),
                owner_key: OWNER_KEY.into(),
                owner_value: OWNER_VALUE.into(),
                run_id_key: RUN_ID_KEY.into(),
                fingerprint_key: FINGERPRINT_KEY.into(),
                phase: TechnicianPhase::ContainerCreated,
                created_at: now,
                updated_at: now,
                quarantine_reason: None,
            })
            .unwrap();

        let report = reconcile_interrupted(&target);
        assert_eq!(
            report,
            ReconcileReport {
                cleaned: 1,
                quarantined: 0
            }
        );
        assert!(
            fake.doc(owned_key).is_none(),
            "owned interrupted container must be removed"
        );
        assert!(
            fake.doc(foreign_key).is_some(),
            "foreign container must never be swept or deleted"
        );
        assert!(
            !fake
                .calls()
                .iter()
                .any(|c| c.target == "/1.0/instances?project=orbit-instances" && c.method == "GET"),
            "reconcile must never perform a broad container list sweep"
        );
        assert_eq!(fs::read_dir(&target.state_dir).unwrap().count(), 0);
    }

    #[test]
    fn startup_reconcile_quarantines_on_identity_mismatch_and_blocks_future_runs() {
        let (fake, _tmp, target) = setup_fake_incus();
        let store = StateStore::open(&target.state_dir).unwrap();
        let now = Utc::now();

        // Container at same name belongs to a different run -> NEVER delete, MUST quarantine!
        let foreign_key = "/1.0/instances/orbit-ci-proof42?project=orbit-instances";
        fake.insert(
            foreign_key,
            json!({
                "name": "orbit-ci-proof42",
                "status": "Running",
                "config": {
                    "user.source_image": "sabre-app-image",
                    OWNER_KEY: "foreign-owner",
                    RUN_ID_KEY: "sabre-prod"
                }
            }),
        );
        store
            .write(&DurableRunRecord {
                version: 1,
                run_id: "proof-interrupted-42".into(),
                project: target.project.clone(),
                container_name: "orbit-ci-proof42".into(),
                runner_name: "orbit-ci-runner-42".into(),
                image_alias: "orbit-ci-runner-2.339.0".into(),
                image_fingerprint: FP.into(),
                owner_key: OWNER_KEY.into(),
                owner_value: OWNER_VALUE.into(),
                run_id_key: RUN_ID_KEY.into(),
                fingerprint_key: FINGERPRINT_KEY.into(),
                phase: TechnicianPhase::IntentRecorded,
                created_at: now,
                updated_at: now,
                quarantine_reason: None,
            })
            .unwrap();

        let report = reconcile_interrupted(&target);
        assert_eq!(
            report,
            ReconcileReport {
                cleaned: 0,
                quarantined: 1
            }
        );
        assert!(
            fake.doc(foreign_key).is_some(),
            "foreign container must remain untouched"
        );
        assert!(!fake.calls().iter().any(|c| c.method == "DELETE"));

        // Any new execute() is refused while quarantined with NO verified-cleanup evidence.
        let err = execute(&target, &sample_request(), &OutputCancel::default()).unwrap_err();
        assert_eq!(err.error.code(), "ci.scaleset_quarantined");
        assert!(err.cleanup.is_none());
    }

    #[test]
    fn corrupted_durable_state_file_quarantines_and_blocks_admission() {
        let (_fake, _tmp, target) = setup_fake_incus();
        fs::create_dir_all(&target.state_dir).unwrap();
        fs::write(target.state_dir.join("broken.json"), b"{corrupt").unwrap();

        let report = reconcile_interrupted(&target);
        assert_eq!(report.quarantined, 1);

        let err = execute(&target, &sample_request(), &OutputCancel::default()).unwrap_err();
        assert_eq!(err.error.code(), "ci.scaleset_quarantined");
        assert!(err.cleanup.is_none());
    }

    #[test]
    fn cancellation_still_cleans_up_created_container() {
        let (fake, _tmp, target) = setup_fake_incus();
        let signal = Arc::new(OutputCancel::default());
        let cancel_on_exec = Arc::clone(&signal);
        fake.on_exec(move |_inst, argv| {
            if argv.first().map(String::as_str) == Some("mv") {
                // Simulate cancellation arriving right after bootstrap install before runner exec.
                cancel_on_exec.cancel();
            }
            ExecReply {
                code: 0,
                stdout: Vec::new(),
                stderr: Vec::new(),
            }
        });

        let req = sample_request();
        let err = execute(&target, &req, &signal).unwrap_err();
        assert_eq!(err.error.code(), rpc::CANCELLED);
        let ev = err
            .cleanup
            .expect("verified cleanup evidence must accompany cancelled run after removal");
        assert_eq!(ev.disposition, CleanupDisposition::RemovedAndAbsent);
        assert!(ev.matches_assignment(
            &req.run_id,
            &req.container_name,
            &req.runner_name,
            &req.image_alias,
            &req.image_fingerprint,
        ));
        assert!(
            fake.doc("/1.0/instances/orbit-ci-proof42?project=orbit-instances")
                .is_none(),
            "cancelled run must still delete its disposable container"
        );
        assert_eq!(fs::read_dir(&target.state_dir).unwrap().count(), 0);
    }

    #[test]
    fn failure_receipt_carries_verified_cleanup_on_start_failure_and_timeout_but_omits_on_failed_delete()
     {
        // 1. Start failure + verified cleanup -> preserves ci.runner_start_failed with RemovedAndAbsent evidence.
        {
            let (fake, _tmp, target) = setup_fake_incus();
            fake.fail_next_start("simulated start error");
            let req = sample_request();
            let err = execute(&target, &req, &OutputCancel::default()).unwrap_err();
            assert_eq!(err.error.code(), "ci.runner_start_failed");
            let ev = err.cleanup.as_ref().expect("verified cleanup evidence");
            assert_eq!(ev.disposition, CleanupDisposition::RemovedAndAbsent);
            assert!(ev.matches_assignment(
                &req.run_id,
                &req.container_name,
                &req.runner_name,
                &req.image_alias,
                &req.image_fingerprint,
            ));
            let receipt = to_action_result(Uuid::nil(), Err(err));
            assert!(!receipt.ok);
            assert_eq!(
                receipt.error_code.as_deref(),
                Some("ci.runner_start_failed")
            );
            let parsed: CleanupEvidence = serde_json::from_value(receipt.output).unwrap();
            assert_eq!(parsed.disposition, CleanupDisposition::RemovedAndAbsent);
            assert_eq!(fs::read_dir(&target.state_dir).unwrap().count(), 0);
        }

        // 2. Runner timeout + verified cleanup -> preserves ci.runner_timeout with RemovedAndAbsent evidence.
        {
            let (fake, _tmp, target) = setup_fake_incus();
            fake.on_exec(|_inst, _argv| ExecReply {
                code: 0,
                stdout: Vec::new(),
                stderr: Vec::new(),
            });
            fake.timeout_next_exec(BOOTSTRAP_PATH);
            let mut req = sample_request();
            req.timeout_seconds = 5;
            let err = execute(&target, &req, &OutputCancel::default()).unwrap_err();
            assert_eq!(err.error.code(), "ci.runner_timeout");
            let ev = err.cleanup.as_ref().expect("verified cleanup evidence");
            assert_eq!(ev.disposition, CleanupDisposition::RemovedAndAbsent);
            assert!(ev.matches_assignment(
                &req.run_id,
                &req.container_name,
                &req.runner_name,
                &req.image_alias,
                &req.image_fingerprint,
            ));
            assert_eq!(fs::read_dir(&target.state_dir).unwrap().count(), 0);
        }

        // 3. Start failure + failed delete -> omits CleanupEvidence and quarantines Technician.
        {
            let (fake, _tmp, target) = setup_fake_incus();
            fake.fail_next_start("simulated start error");
            fake.fail_instance_deletes();
            let req = sample_request();
            let err = execute(&target, &req, &OutputCancel::default()).unwrap_err();
            assert_eq!(err.error.code(), "ci.runner_start_failed");
            assert!(
                err.cleanup.is_none(),
                "incomplete teardown must emit no cleanup evidence"
            );
            let receipt = to_action_result(Uuid::nil(), Err(err));
            assert!(!receipt.ok);
            assert!(receipt.output.is_null());
            // Technician itself is now quarantined against future runs.
            let next = execute(&target, &req, &OutputCancel::default()).unwrap_err();
            assert_eq!(next.error.code(), "ci.scaleset_quarantined");
            assert!(next.cleanup.is_none());
        }
    }
}
