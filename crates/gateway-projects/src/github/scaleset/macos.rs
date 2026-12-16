//! Hub-side opt-in private native macOS GitHub Actions Scale Set orchestrator, shared per-repo
//! Scale Set session multiplexer, host-wide 2-slot coordinator, and durable restart recovery
//! (`ci:scaleset:macos-native`).
//!
//! Enforces:
//! - Explicit opt-in + separate private repository allowlist (`MacosNativePolicy`), never public
//!   `hardimpactdev/orbit` and never the Linux Sabre fixture
//! - Host-wide hard cap of 2 concurrent assignments on `nick` across all projects (no VM
//!   dependency), enforced durably via SQLite partial unique index + reactive watch wakeup (zero
//!   polling loops) so a third assignment waits for a verified available slot
//! - Repository-scoped GitHub App auth only (`repository_ids: [id]`, live `GET /repos/{owner}/{repo}`
//!   private visibility check, `POST /repos/{owner}/{repo}/actions/runners/registration-token`,
//!   no org token or org runner group widening)
//! - Shared Hub-owned Scale Set and session per `(repository_id, scale_set_name)` so two
//!   concurrent jobs in the same private repository with the same unique `orbit-ci-nick-*` label
//!   overlap cleanly while independent repositories run separate repo Scale Sets sharing the 2
//!   host-wide slots
//! - Sealed `RunAssignment::MacosNative` dispatch (zero Incus metadata, zeroized transient JSON)
//! - Independent cancellation per Operation, evidence-based `MacosCleanupEvidence` verification
//!   (never inferring cleanup from error codes alone), and durable per-slot quarantine across Hub
//!   restarts.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use chrono::Utc;
use laravel::http::client::reqwest::Method;
use orbit_gateway_core::AppState;
use orbit_gateway_core::db::scaleset_macos::{
    self as mdb, AssignmentPhase, NewSetRecord, SetPhase, SlotClaimOutcome,
};
use orbit_gateway_core::operations::{self, JobError, cancel};
use orbit_gateway_core::scaleset_macos::{
    MACOS_NATIVE_APPROVED_APP_ID, MACOS_NATIVE_APPROVED_INSTALLATION_ID,
    MACOS_NATIVE_APPROVED_ORGANIZATION, MACOS_NATIVE_APPROVED_ORGANIZATION_ID, MACOS_NATIVE_EVENT,
    MACOS_NATIVE_HOST_SLOT_COUNT, MACOS_NATIVE_NODE, MacosNativeAllowlistEntry,
    valid_macos_scale_set_name, validate_private_repository_identity,
};
use orbit_proto::action;
use orbit_proto::scaleset::{
    CleanupAttestation, MacosRunRequest, MacosRunResult, RunAssignment, RunOutcome,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock, oneshot, watch};
use tokio::time::Instant;
use uuid::Uuid;

use super::auth::{
    RepoInstallationPurpose, exchange_repo_actions_admin_token,
    mint_private_repo_actions_read_token, mint_private_repo_admin_token,
    verify_live_private_repository, verify_repo_installation,
};
use super::client::{
    DEFAULT_RUNNER_GROUP_ID, JobMessage, JobMessageBase, ScaleSetClient, ScaleSetSession,
};
use super::orchestrator::{verify_and_remove_runner_by_id, verify_and_remove_runner_by_name};
use super::{PrivateRepoTarget, RedactedSecret, ScaleSetError};
use crate::github::{Credentials, request, send};

const RECOVERY_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_SLICE_TIMEOUT: Duration = Duration::from_secs(5);
const COMPLETION_REST_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Validated, secret-free inputs for one private native macOS Scale Set assignment.
#[derive(Debug, Clone)]
pub struct MacosAssignmentConfig {
    pub run_id: String,
    pub node: String,
    pub host_slot: Option<u8>,
    pub approved_job: MacosApprovedJob,
    pub wait_timeout: Duration,
    pub job_timeout: Duration,
    pub teardown_timeout: Duration,
}

/// Exact approved private job tuple for a native macOS Scale Set assignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacosApprovedJob {
    pub target: PrivateRepoTarget,
    pub scale_set_name: String,
    pub workflow_path: String,
    pub git_ref: String,
    pub head_sha: String,
    pub run_id: i64,
    pub run_attempt: u32,
    pub job_name: String,
    pub job_id: i64,
    pub allowed_actors: Vec<String>,
}

impl MacosApprovedJob {
    /// Expected `jobWorkflowRef` from GitHub Actions Scale Set queue messages:
    /// `{owner}/{repo}/{workflow_path}@{git_ref}`.
    #[must_use]
    pub fn expected_workflow_ref(&self) -> String {
        format!(
            "{}/{}/{}@{}",
            self.target.organization, self.target.repository_name, self.workflow_path, self.git_ref
        )
    }

    /// Canonical `owner/name` repository slug.
    #[must_use]
    pub fn repository_full_name(&self) -> String {
        self.target.full_name()
    }
}

/// Secret-free summary returned by the Hub Operation on completion.
#[derive(Debug, Clone, Serialize)]
pub struct MacosAssignmentOutcome {
    pub run_id: String,
    pub node: String,
    pub host_slot: u8,
    pub scale_set_id: i64,
    pub scale_set_name: String,
    pub session_id: String,
    pub runner_request_id: i64,
    pub job_id: i64,
    pub job_name: String,
    pub runner_id: i64,
    pub runner_name: String,
    pub job_result: String,
    pub runner: MacosRunResult,
    pub teardown_verified: bool,
}

/// Process-wide Hub coordinator managing active shared repository Scale Set sessions for
/// `ci:scaleset:macos-native`.
#[derive(Clone, Default)]
pub struct MacosScaleSetHub {
    inner: Arc<MacosScaleSetHubInner>,
}

#[derive(Default)]
struct MacosScaleSetHubInner {
    drivers: Mutex<HashMap<ScaleSetKey, Arc<RepoScaleSetDriver>>>,
    key_locks: Mutex<HashMap<ScaleSetKey, Arc<Mutex<()>>>>,
    recovery_locks: Mutex<HashMap<Uuid, Arc<Mutex<()>>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ScaleSetKey {
    repository_id: i64,
    scale_set_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct JobKey {
    workflow_run_id: i64,
    job_display_name: String,
}

#[derive(Debug, Clone)]
struct MatchedQueueJob {
    runner_request_id: i64,
    queue_job_id: String,
    needs_acquire: bool,
    message_id: i64,
}

struct WaiterEntry {
    approved: MacosApprovedJob,
    tx: oneshot::Sender<Result<MatchedQueueJob, ScaleSetError>>,
}

struct InFlightEntry {
    approved: MacosApprovedJob,
    queue_job_id: String,
    runner_id: i64,
    runner_name: String,
    completion_tx: Option<oneshot::Sender<Result<String, ScaleSetError>>>,
    buffered_completion: Option<Result<String, ScaleSetError>>,
}

#[derive(Default)]
struct DriverState {
    attached_count: usize,
    waiters: HashMap<JobKey, WaiterEntry>,
    deferred_available: HashMap<JobKey, MatchedQueueJob>,
    in_flight: HashMap<i64, InFlightEntry>,
    pending_acks: HashMap<i64, usize>,
    fatal_error: Option<ScaleSetError>,
}

struct RepoScaleSetDriver {
    key: ScaleSetKey,
    set_record_id: Uuid,
    scale_set_id: i64,
    scale_set_name: String,
    runner_group_id: i64,
    session_id: String,
    client: Arc<ScaleSetClient>,
    session: Arc<RwLock<ScaleSetSession>>,
    state: Arc<Mutex<DriverState>>,
    max_capacity: Arc<AtomicU32>,
    shutdown: watch::Sender<bool>,
    poll_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl MacosScaleSetHub {
    async fn key_lock(&self, key: &ScaleSetKey) -> Arc<Mutex<()>> {
        let mut locks = self.inner.key_locks.lock().await;
        Arc::clone(
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    async fn recovery_lock(&self, set_record_id: Uuid) -> Arc<Mutex<()>> {
        let mut locks = self.inner.recovery_locks.lock().await;
        Arc::clone(
            locks
                .entry(set_record_id)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    /// Attaches one slot-holding assignment to the Hub-owned Scale Set driver for
    /// `(repository_id, scale_set_name)`, creating the repository Scale Set & session if none is
    /// currently active.
    async fn attach(
        &self,
        api: &str,
        node: &str,
        run_id: &str,
        target: &PrivateRepoTarget,
        scale_set_name: &str,
        repo_admin_token: &RedactedSecret,
    ) -> Result<Arc<RepoScaleSetDriver>, ScaleSetError> {
        let key = ScaleSetKey {
            repository_id: target.repository_id,
            scale_set_name: scale_set_name.to_owned(),
        };
        let key_lock = self.key_lock(&key).await;
        let _guard = key_lock.lock().await;

        // Join an already-active healthy driver for this exact (repository_id, scale_set_name).
        {
            let drivers = self.inner.drivers.lock().await;
            if let Some(driver) = drivers.get(&key) {
                let mut st = driver.state.lock().await;
                if st.fatal_error.is_none() && st.attached_count > 0 {
                    st.attached_count += 1;
                    let cap = u32::try_from(st.attached_count.min(MACOS_NATIVE_HOST_SLOT_COUNT))
                        .unwrap_or(2);
                    driver.max_capacity.store(cap, Ordering::Release);
                    return Ok(Arc::clone(driver));
                }
            }
        }

        // Refuse if a previous Scale Set incarnation is quarantined in SQLite.
        if let Some(existing) = mdb::active_or_quarantined_set(target.repository_id, scale_set_name)
            .await
            .map_err(|err| {
                ScaleSetError::UpstreamUnavailable(format!("read macos set state: {err}"))
            })?
        {
            return Err(ScaleSetError::Quarantined(format!(
                "Scale Set {} for {} has an uncleaned prior record ({:?}): {}",
                scale_set_name,
                target.full_name(),
                existing.phase,
                existing
                    .quarantine_reason
                    .as_deref()
                    .unwrap_or("awaiting verified cleanup")
            )));
        }

        let admin_auth = exchange_repo_actions_admin_token(api, target, repo_admin_token).await?;
        let client = Arc::new(ScaleSetClient::new(api.to_owned(), admin_auth));

        // Never hijack or modify an existing foreign Scale Set with the requested name.
        if client
            .find_scale_set_by_name(DEFAULT_RUNNER_GROUP_ID, scale_set_name)
            .await?
            .is_some()
        {
            return Err(ScaleSetError::ScaleSetExists(format!(
                "Scale Set {scale_set_name} already exists; refusing to hijack or modify it"
            )));
        }

        let set_record_id = Uuid::new_v4();
        let owner_name = format!("orbit-gateway-{run_id}");
        mdb::insert_set(
            &NewSetRecord {
                id: set_record_id,
                node,
                organization: &target.organization,
                organization_id: target.organization_id,
                installation_id: target.installation_id,
                repository: &target.full_name(),
                repository_id: target.repository_id,
                scale_set_name,
                runner_group_id: DEFAULT_RUNNER_GROUP_ID,
                owner_name: &owner_name,
            },
            Utc::now(),
        )
        .await
        .map_err(|err| {
            ScaleSetError::UpstreamUnavailable(format!("persist macos set intent: {err}"))
        })?;

        let scale_set = match client
            .create_scale_set(scale_set_name, DEFAULT_RUNNER_GROUP_ID)
            .await
        {
            Ok(ss) => ss,
            Err(ScaleSetError::ScaleSetExists(msg)) => {
                // Definitively rejected with 409: foreign Scale Set owns this name; created nothing.
                let _ = mdb::mark_set_cleaned(set_record_id, Utc::now()).await;
                return Err(ScaleSetError::ScaleSetExists(msg));
            }
            Err(err) => {
                // Ambiguous create failure: verify absent by name; quarantine if found.
                let verify = client
                    .find_scale_set_by_name(DEFAULT_RUNNER_GROUP_ID, scale_set_name)
                    .await;
                match verify {
                    Ok(None) => {
                        let _ = mdb::mark_set_cleaned(set_record_id, Utc::now()).await;
                    }
                    Ok(Some(found)) => {
                        let reason = format!(
                            "ambiguous Scale Set {} (id {}) exists after failed create; refusing to delete",
                            found.name, found.id
                        );
                        let _ = mdb::mark_set_quarantined(set_record_id, &reason, Utc::now()).await;
                    }
                    Err(lookup_err) => {
                        let reason = format!(
                            "could not verify Scale Set absence after failed create: {lookup_err}"
                        );
                        let _ = mdb::mark_set_quarantined(set_record_id, &reason, Utc::now()).await;
                    }
                }
                return Err(err);
            }
        };

        if let Err(err) =
            mdb::record_set_scale_set_id(set_record_id, scale_set.id, Utc::now()).await
        {
            let _ = verified_set_teardown(
                &client,
                set_record_id,
                Some(scale_set.id),
                None,
                scale_set_name,
                DEFAULT_RUNNER_GROUP_ID,
            )
            .await;
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "persist macos scale_set_id: {err}"
            )));
        }

        if let Err(err) =
            mdb::set_set_phase(set_record_id, SetPhase::CreatingSession, Utc::now()).await
        {
            let _ = verified_set_teardown(
                &client,
                set_record_id,
                Some(scale_set.id),
                None,
                scale_set_name,
                DEFAULT_RUNNER_GROUP_ID,
            )
            .await;
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "persist macos creating_session phase: {err}"
            )));
        }

        let session = match client.create_session(scale_set.id, &owner_name).await {
            Ok(session) => session,
            Err(err) => {
                let _ = verified_set_teardown(
                    &client,
                    set_record_id,
                    Some(scale_set.id),
                    None,
                    scale_set_name,
                    DEFAULT_RUNNER_GROUP_ID,
                )
                .await;
                return Err(err);
            }
        };

        if let Err(err) =
            mdb::record_set_session_id(set_record_id, &session.session_id, Utc::now()).await
        {
            let _ = verified_set_teardown(
                &client,
                set_record_id,
                Some(scale_set.id),
                Some(&session.session_id),
                scale_set_name,
                DEFAULT_RUNNER_GROUP_ID,
            )
            .await;
            return Err(ScaleSetError::UpstreamUnavailable(format!(
                "persist macos session_id: {err}"
            )));
        }

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let session_id = session.session_id.clone();
        let driver = Arc::new(RepoScaleSetDriver {
            key: key.clone(),
            set_record_id,
            scale_set_id: scale_set.id,
            scale_set_name: scale_set_name.to_owned(),
            runner_group_id: DEFAULT_RUNNER_GROUP_ID,
            session_id,
            client,
            session: Arc::new(RwLock::new(session)),
            state: Arc::new(Mutex::new(DriverState {
                attached_count: 1,
                ..DriverState::default()
            })),
            max_capacity: Arc::new(AtomicU32::new(1)),
            shutdown: shutdown_tx,
            poll_task: Mutex::new(None),
        });

        let poll_handle = laravel::task::spawn(run_poll_loop(Arc::clone(&driver), shutdown_rx));
        *driver.poll_task.lock().await = Some(poll_handle);

        self.inner
            .drivers
            .lock()
            .await
            .insert(key, Arc::clone(&driver));
        Ok(driver)
    }

    /// Detaches one assignment from `driver`. If this was the LAST attached assignment, stops the
    /// poll loop and performs ownership-verified teardown of the Scale Set and session.
    async fn detach(
        &self,
        driver: &Arc<RepoScaleSetDriver>,
        job_key: &JobKey,
        runner_request_id: Option<i64>,
        teardown_timeout: Duration,
    ) -> Result<(), ScaleSetError> {
        let key_lock = self.key_lock(&driver.key).await;
        let _guard = key_lock.lock().await;

        let is_last = {
            let mut st = driver.state.lock().await;
            st.waiters.remove(job_key);
            if let Some(req_id) = runner_request_id {
                st.in_flight.remove(&req_id);
            }
            st.attached_count = st.attached_count.saturating_sub(1);
            let cap =
                u32::try_from(st.attached_count.min(MACOS_NATIVE_HOST_SLOT_COUNT)).unwrap_or(0);
            driver.max_capacity.store(cap, Ordering::Release);
            st.attached_count == 0
        };

        if !is_last {
            return Ok(());
        }

        // Remove from active drivers map so a subsequent assignment creates a fresh Scale Set.
        {
            let mut drivers = self.inner.drivers.lock().await;
            if drivers
                .get(&driver.key)
                .is_some_and(|existing| Arc::ptr_eq(existing, driver))
            {
                drivers.remove(&driver.key);
            }
        }

        let _ = driver.shutdown.send(true);
        if let Some(handle) = driver.poll_task.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        }

        match tokio::time::timeout(
            teardown_timeout,
            verified_set_teardown(
                &driver.client,
                driver.set_record_id,
                Some(driver.scale_set_id),
                Some(&driver.session_id),
                &driver.scale_set_name,
                driver.runner_group_id,
            ),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => {
                let reason = "native macOS Scale Set session/set teardown timed out";
                let _ = mdb::mark_set_quarantined(driver.set_record_id, reason, Utc::now()).await;
                Err(ScaleSetError::Quarantined(reason.into()))
            }
        }
    }
}

impl RepoScaleSetDriver {
    /// Registers a waiter for `approved`'s job message and waits reactively until it arrives,
    /// times out, is cancelled, or an unexpected/untrusted job or upstream error occurs.
    async fn wait_for_job(
        &self,
        approved: &MacosApprovedJob,
        deadline: Instant,
    ) -> Result<MatchedQueueJob, JobError> {
        let key = JobKey {
            workflow_run_id: approved.run_id,
            job_display_name: approved.job_name.clone(),
        };
        let rx = {
            let mut st = self.state.lock().await;
            if let Some(err) = &st.fatal_error {
                return Err(err.clone().into_job_error());
            }
            if let Some(deferred) = st.deferred_available.remove(&key) {
                return Ok(deferred);
            }
            let (tx, rx) = oneshot::channel();
            st.waiters.insert(
                key.clone(),
                WaiterEntry {
                    approved: approved.clone(),
                    tx,
                },
            );
            rx
        };

        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            self.state.lock().await.waiters.remove(&key);
            return Err(ScaleSetError::WaitTimeout.into_job_error());
        };
        if remaining.is_zero() {
            self.state.lock().await.waiters.remove(&key);
            return Err(ScaleSetError::WaitTimeout.into_job_error());
        }

        let waited = cancel::wait(async {
            match tokio::time::timeout(remaining, rx).await {
                Ok(Ok(Ok(matched))) => Ok(matched),
                Ok(Ok(Err(err))) => Err(err.into_job_error()),
                Ok(Err(_)) => Err(ScaleSetError::UpstreamUnavailable(
                    "Scale Set poll loop stopped before job arrived".into(),
                )
                .into_job_error()),
                Err(_) => Err(ScaleSetError::WaitTimeout.into_job_error()),
            }
        })
        .await;

        if waited.is_err() {
            self.state.lock().await.waiters.remove(&key);
        }
        waited
    }

    /// Acquires `runner_request_id` using the shared session's queue token (refreshing cleanly on
    /// `401` without blocking concurrent polls).
    async fn acquire_job(&self, runner_request_id: i64) -> Result<(), ScaleSetError> {
        let mut snap = self.session.read().await.clone();
        let original_token = snap.message_queue_access_token.clone();
        let res = self
            .client
            .acquire_job(self.scale_set_id, &mut snap, runner_request_id)
            .await;
        if snap.message_queue_access_token != original_token {
            *self.session.write().await = snap;
        }
        res
    }

    /// Decrements the pending-acknowledgement counter for `message_id` and deletes the message on
    /// GitHub once every verified job in that batch has been acquired.
    async fn ack_message_part(&self, message_id: i64) -> Result<(), ScaleSetError> {
        let should_delete = {
            let mut st = self.state.lock().await;
            match st.pending_acks.get_mut(&message_id) {
                Some(rem) if *rem > 1 => {
                    *rem -= 1;
                    false
                }
                Some(_) => {
                    st.pending_acks.remove(&message_id);
                    true
                }
                None => false,
            }
        };
        if should_delete {
            self.delete_message(message_id).await?;
        }
        Ok(())
    }

    async fn delete_message(&self, message_id: i64) -> Result<(), ScaleSetError> {
        let mut snap = self.session.read().await.clone();
        let original_token = snap.message_queue_access_token.clone();
        let res = self
            .client
            .delete_message(self.scale_set_id, &mut snap, message_id)
            .await;
        if snap.message_queue_access_token != original_token {
            *self.session.write().await = snap;
        }
        res
    }

    /// Registers an in-flight dispatched runner so `JobStarted` and `JobCompleted` messages are
    /// verified and buffered even if they arrive before the Technician receipt returns.
    async fn register_in_flight(
        &self,
        runner_request_id: i64,
        approved: MacosApprovedJob,
        queue_job_id: String,
        runner_id: i64,
        runner_name: String,
    ) {
        let mut st = self.state.lock().await;
        st.in_flight.insert(
            runner_request_id,
            InFlightEntry {
                approved,
                queue_job_id,
                runner_id,
                runner_name,
                completion_tx: None,
                buffered_completion: None,
            },
        );
    }

    /// Waits reactively for authoritative `JobCompleted("succeeded")` for `runner_request_id`.
    async fn wait_for_completion(
        &self,
        runner_request_id: i64,
        deadline: Instant,
    ) -> Result<String, JobError> {
        let rx = {
            let mut st = self.state.lock().await;
            if let Some(entry) = st.in_flight.get_mut(&runner_request_id) {
                if let Some(done) = entry.buffered_completion.take() {
                    return done.map_err(ScaleSetError::into_job_error);
                }
                let (tx, rx) = oneshot::channel();
                entry.completion_tx = Some(tx);
                rx
            } else {
                return Err(ScaleSetError::CompletionUnverified(
                    "dispatched job is no longer registered for completion observation".into(),
                )
                .into_job_error());
            }
        };

        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(ScaleSetError::CompletionUnverified(
                "timed out waiting for authoritative GitHub JobCompleted after runner exit 0"
                    .into(),
            )
            .into_job_error());
        };
        if remaining.is_zero() {
            return Err(ScaleSetError::CompletionUnverified(
                "timed out waiting for authoritative GitHub JobCompleted after runner exit 0"
                    .into(),
            )
            .into_job_error());
        }

        cancel::wait(async {
            match tokio::time::timeout(remaining, rx).await {
                Ok(Ok(Ok(result))) => Ok(result),
                Ok(Ok(Err(err))) => Err(err.into_job_error()),
                Ok(Err(_)) => Err(ScaleSetError::CompletionUnverified(
                    "Scale Set poll loop stopped before JobCompleted arrived".into(),
                )
                .into_job_error()),
                Err(_) => Err(ScaleSetError::CompletionUnverified(
                    "timed out waiting for authoritative GitHub JobCompleted after runner exit 0"
                        .into(),
                )
                .into_job_error()),
            }
        })
        .await
    }
}

async fn run_poll_loop(driver: Arc<RepoScaleSetDriver>, mut shutdown: watch::Receiver<bool>) {
    let mut last_message_id: i64 = 0;
    let mut seen_message_ids: HashSet<i64> = HashSet::new();

    loop {
        if *shutdown.borrow() {
            break;
        }
        let max_capacity = driver.max_capacity.load(Ordering::Acquire).clamp(1, 2);
        let mut snap = driver.session.read().await.clone();
        let original_token = snap.message_queue_access_token.clone();

        let poll_res = tokio::select! {
            biased;
            _ = shutdown.wait_for(|&stopped| stopped) => break,
            res = driver.client.get_message(
                driver.scale_set_id,
                &mut snap,
                last_message_id,
                max_capacity,
                POLL_SLICE_TIMEOUT,
            ) => res,
        };

        if snap.message_queue_access_token != original_token {
            *driver.session.write().await = snap;
        }

        let message = match poll_res {
            Ok(Some(msg)) => msg,
            Ok(None) => continue,
            Err(err) => {
                fail_all_waiters(&driver, err).await;
                break;
            }
        };

        last_message_id = last_message_id.max(message.message_id);
        if !seen_message_ids.insert(message.message_id) {
            let _ = driver.delete_message(message.message_id).await;
            continue;
        }

        if let Err(err) = process_message_batch(&driver, message).await {
            // Untrusted/foreign job or protocol violation: never acquire or mint JIT; fail any
            // pending job waiters immediately while leaving already-running sibling jobs intact
            // unless their own completion failed.
            fail_pending_job_waiters(&driver, err).await;
        }
    }
}

enum ClassifiedJob {
    AvailableOrAssigned {
        key: JobKey,
        runner_request_id: i64,
        queue_job_id: String,
        needs_acquire: bool,
    },
    RedeliveredInFlight,
    StartedOk,
    Completed {
        runner_request_id: i64,
        outcome: Result<String, ScaleSetError>,
    },
}

async fn process_message_batch(
    driver: &Arc<RepoScaleSetDriver>,
    message: super::client::ScaleSetMessage,
) -> Result<(), ScaleSetError> {
    let mut actions = Vec::with_capacity(message.jobs.len());
    let mut batch_seen_jobs: HashMap<JobKey, (i64, String, bool)> = HashMap::new();

    // First pass: validate EVERY entry in the batch before mutating state or acknowledging.
    for job_msg in &message.jobs {
        match job_msg {
            JobMessage::Available(base) | JobMessage::Assigned(base) => {
                let needs_acquire = matches!(job_msg, JobMessage::Available(_));
                let in_flight_check = {
                    let st = driver.state.lock().await;
                    st.in_flight
                        .get(&base.runner_request_id)
                        .map(|entry| (entry.approved.clone(), entry.queue_job_id.clone()))
                };
                if let Some((approved, expected_qid)) = in_flight_check {
                    verify_macos_job_message(&approved, base)?;
                    if !base.job_id.trim().is_empty() && base.job_id.trim() != expected_qid {
                        return Err(ScaleSetError::CorrelationMismatch(format!(
                            "redelivered job {} had mismatched queue jobId {:?} (expected {expected_qid:?})",
                            base.runner_request_id, base.job_id
                        )));
                    }
                    actions.push(ClassifiedJob::RedeliveredInFlight);
                    continue;
                }

                let key = JobKey {
                    workflow_run_id: base.workflow_run_id,
                    job_display_name: base.job_display_name.clone(),
                };
                let approved = resolve_approved_for_queue_message(driver, &key).await?;
                verify_macos_job_message(&approved, base)?;
                let queue_job_id = base.job_id.trim().to_owned();

                if let Some((existing_req, existing_qid, existing_acquire)) =
                    batch_seen_jobs.get_mut(&key)
                {
                    if *existing_req != base.runner_request_id || *existing_qid != queue_job_id {
                        return Err(ScaleSetError::CorrelationMismatch(format!(
                            "conflicting duplicate job delivery for {:?} ({existing_req}/{existing_qid} vs {}/{queue_job_id})",
                            key.job_display_name, base.runner_request_id
                        )));
                    }
                    *existing_acquire = *existing_acquire && needs_acquire;
                } else {
                    batch_seen_jobs.insert(
                        key.clone(),
                        (base.runner_request_id, queue_job_id.clone(), needs_acquire),
                    );
                    actions.push(ClassifiedJob::AvailableOrAssigned {
                        key,
                        runner_request_id: base.runner_request_id,
                        queue_job_id,
                        needs_acquire,
                    });
                }
            }
            JobMessage::Started(base) => {
                let st = driver.state.lock().await;
                let Some(entry) = st.in_flight.get(&base.runner_request_id) else {
                    return Err(ScaleSetError::UnexpectedJob(format!(
                        "unexpected JobStarted {} arrived without matching dispatched assignment",
                        base.runner_request_id
                    )));
                };
                if let Some(rid) = base.runner_id
                    && rid != entry.runner_id
                {
                    return Err(ScaleSetError::CorrelationMismatch(format!(
                        "JobStarted runnerId {rid} does not match dispatched runner {}",
                        entry.runner_id
                    )));
                }
                if let Some(rname) = base.runner_name.as_deref()
                    && !rname.is_empty()
                    && rname != entry.runner_name
                {
                    return Err(ScaleSetError::CorrelationMismatch(format!(
                        "JobStarted runnerName {rname:?} does not match dispatched runner {:?}",
                        entry.runner_name
                    )));
                }
                if !base.job_id.trim().is_empty() && base.job_id.trim() != entry.queue_job_id {
                    return Err(ScaleSetError::CorrelationMismatch(format!(
                        "JobStarted jobId {:?} does not match dispatched queue jobId {:?}",
                        base.job_id, entry.queue_job_id
                    )));
                }
                actions.push(ClassifiedJob::StartedOk);
            }
            JobMessage::Completed(base) => {
                let st = driver.state.lock().await;
                let Some(entry) = st.in_flight.get(&base.runner_request_id) else {
                    return Err(ScaleSetError::UnexpectedJob(format!(
                        "unexpected foreign JobCompleted {} arrived without matching dispatched assignment",
                        base.runner_request_id
                    )));
                };
                let outcome = verify_macos_job_completed(
                    &entry.approved,
                    base.runner_request_id,
                    &entry.queue_job_id,
                    entry.runner_id,
                    &entry.runner_name,
                    base,
                );
                actions.push(ClassifiedJob::Completed {
                    runner_request_id: base.runner_request_id,
                    outcome,
                });
            }
            JobMessage::Unknown(kind) => {
                return Err(ScaleSetError::UpstreamUnavailable(format!(
                    "unexpected Scale Set job message type {kind:?}"
                )));
            }
        }
    }

    // Second pass: deliver verified messages and track pending acks.
    let mut newly_matched_count = 0usize;
    {
        let mut st = driver.state.lock().await;
        for action in actions {
            match action {
                ClassifiedJob::AvailableOrAssigned {
                    key,
                    runner_request_id,
                    queue_job_id,
                    needs_acquire,
                } => {
                    let final_needs_acquire = batch_seen_jobs
                        .get(&key)
                        .map_or(needs_acquire, |(_, _, acq)| *acq);
                    let matched = MatchedQueueJob {
                        runner_request_id,
                        queue_job_id,
                        needs_acquire: final_needs_acquire,
                        message_id: message.message_id,
                    };
                    newly_matched_count += 1;
                    if let Some(waiter) = st.waiters.remove(&key) {
                        let _ = waiter.tx.send(Ok(matched));
                    } else {
                        st.deferred_available.insert(key, matched);
                    }
                }
                ClassifiedJob::Completed {
                    runner_request_id,
                    outcome,
                } => {
                    if let Some(entry) = st.in_flight.get_mut(&runner_request_id) {
                        if let Some(tx) = entry.completion_tx.take() {
                            let _ = tx.send(outcome);
                        } else {
                            entry.buffered_completion = Some(outcome);
                        }
                    }
                }
                ClassifiedJob::RedeliveredInFlight | ClassifiedJob::StartedOk => {}
            }
        }
        if newly_matched_count > 0 {
            st.pending_acks
                .insert(message.message_id, newly_matched_count);
        }
    }

    if newly_matched_count == 0 {
        let _ = driver.delete_message(message.message_id).await;
    }
    Ok(())
}

async fn resolve_approved_for_queue_message(
    driver: &Arc<RepoScaleSetDriver>,
    key: &JobKey,
) -> Result<MacosApprovedJob, ScaleSetError> {
    {
        let st = driver.state.lock().await;
        if let Some(waiter) = st.waiters.get(key) {
            return Ok(waiter.approved.clone());
        }
    }
    let durable = mdb::find_active_assignment_for_message(
        driver.key.repository_id,
        &driver.scale_set_name,
        key.workflow_run_id,
        &key.job_display_name,
    )
    .await
    .map_err(|err| {
        ScaleSetError::UpstreamUnavailable(format!("lookup active macos assignment: {err}"))
    })?;
    let Some(rec) = durable else {
        return Err(ScaleSetError::UnexpectedJob(format!(
            "unapproved job {:?} (run {}) arrived on Scale Set {}; refusing admission",
            key.job_display_name, key.workflow_run_id, driver.scale_set_name
        )));
    };
    let target = PrivateRepoTarget::from_durable_macos_record(
        &rec.organization,
        rec.organization_id,
        rec.installation_id,
        &rec.repository,
        rec.repository_id,
    )?;
    Ok(MacosApprovedJob {
        target,
        scale_set_name: rec.scale_set_name,
        workflow_path: rec.workflow_path,
        git_ref: rec.git_ref,
        head_sha: rec.head_sha,
        run_id: rec.workflow_run_id,
        run_attempt: rec.run_attempt,
        job_name: rec.job_name,
        job_id: rec.job_id,
        allowed_actors: Vec::new(),
    })
}

async fn fail_pending_job_waiters(driver: &Arc<RepoScaleSetDriver>, err: ScaleSetError) {
    let mut st = driver.state.lock().await;
    for (_, waiter) in st.waiters.drain() {
        let _ = waiter.tx.send(Err(err.clone()));
    }
}

async fn fail_all_waiters(driver: &Arc<RepoScaleSetDriver>, err: ScaleSetError) {
    let mut st = driver.state.lock().await;
    st.fatal_error = Some(err.clone());
    for (_, waiter) in st.waiters.drain() {
        let _ = waiter.tx.send(Err(err.clone()));
    }
    for entry in st.in_flight.values_mut() {
        if let Some(tx) = entry.completion_tx.take() {
            let _ = tx.send(Err(err.clone()));
        } else if entry.buffered_completion.is_none() {
            entry.buffered_completion = Some(Err(err.clone()));
        }
    }
}

fn db_job_err(err: impl std::fmt::Display) -> JobError {
    JobError::coded(
        "scaleset.state_error",
        format!("persist native macOS Scale Set state: {err}"),
    )
}

fn wake_slot_waiters(state: &AppState) {
    state.macos_scaleset_slot_wake.send_modify(|v| {
        *v = v.wrapping_add(1);
    });
}

/// Executes one opt-in private native macOS Scale Set assignment inside a Hub Operation.
pub async fn run_macos_assignment(
    state: &AppState,
    hub: &MacosScaleSetHub,
    operation_id: Uuid,
    cfg: MacosAssignmentConfig,
) -> Result<MacosAssignmentOutcome, JobError> {
    let wait_deadline = Instant::now() + cfg.wait_timeout;

    // 1. If admitted in `waiting_slot` (both host-wide slots were busy), wait reactively for a
    //    verified available slot on `nick` without polling.
    let host_slot = match cfg.host_slot {
        Some(slot) => slot,
        None => match wait_for_verified_slot(state, operation_id, &cfg.node, wait_deadline).await {
            Ok(slot) => slot,
            Err(err) => {
                // Never claimed a host slot, never created GitHub resources, never sent an order.
                let _ = mdb::mark_assignment_cleaned(operation_id, Utc::now()).await;
                wake_slot_waiters(state);
                return Err(err);
            }
        },
    };

    let api = state.github_api.as_ref();
    let (repo_admin_token, actions_read_token) =
        match prepare_private_repo_tokens(api, &cfg.approved_job.target).await {
            Ok(pair) => pair,
            Err(err) => {
                let _ = mdb::mark_assignment_cleaned(operation_id, Utc::now()).await;
                wake_slot_waiters(state);
                return Err(err.into_job_error());
            }
        };

    let driver = match hub
        .attach(
            api,
            &cfg.node,
            &cfg.run_id,
            &cfg.approved_job.target,
            &cfg.approved_job.scale_set_name,
            &repo_admin_token,
        )
        .await
    {
        Ok(driver) => driver,
        Err(err) => {
            let _ = mdb::mark_assignment_cleaned(operation_id, Utc::now()).await;
            wake_slot_waiters(state);
            return Err(err.into_job_error());
        }
    };

    if let Err(err) = mdb::bind_assignment_set(
        operation_id,
        driver.set_record_id,
        driver.scale_set_id,
        Utc::now(),
    )
    .await
    {
        let job_key = JobKey {
            workflow_run_id: cfg.approved_job.run_id,
            job_display_name: cfg.approved_job.job_name.clone(),
        };
        let _ = cancel::settling(hub.detach(&driver, &job_key, None, cfg.teardown_timeout)).await;
        let _ = mdb::mark_assignment_cleaned(operation_id, Utc::now()).await;
        wake_slot_waiters(state);
        return Err(db_job_err(err));
    }

    let mut owned = OwnedAssignment {
        runner_request_id: None,
        generate_jit_attempted: false,
        runner_name: None,
        runner_id: None,
        technician_cleanup_verified: true,
    };

    let outcome = execute_on_driver(
        state,
        operation_id,
        api,
        host_slot,
        &driver,
        &actions_read_token,
        &cfg,
        wait_deadline,
        &mut owned,
    )
    .await;

    // Unconditional bounded settling teardown on all paths: verify own runner absent on GitHub,
    // detach from shared repo Scale Set driver (which deletes session + Scale Set iff last).
    let _ = mdb::set_assignment_phase(operation_id, AssignmentPhase::TearingDown, Utc::now()).await;
    let job_key = JobKey {
        workflow_run_id: cfg.approved_job.run_id,
        job_display_name: cfg.approved_job.job_name.clone(),
    };
    let hub_teardown = cancel::settling(async {
        let mut first_err: Option<ScaleSetError> = None;

        if let Some(runner_id) = owned.runner_id {
            match tokio::time::timeout(
                cfg.teardown_timeout,
                verify_and_remove_runner_by_id(
                    &driver.client,
                    driver.scale_set_id,
                    runner_id,
                    owned.runner_name.as_deref(),
                ),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    first_err.get_or_insert(err);
                }
                Err(_) => {
                    first_err.get_or_insert_with(|| {
                        ScaleSetError::Quarantined(
                            "ephemeral macOS runner absence check timed out".into(),
                        )
                    });
                }
            }
        } else if owned.generate_jit_attempted {
            if let Some(runner_name) = owned.runner_name.as_deref() {
                match tokio::time::timeout(
                    cfg.teardown_timeout,
                    verify_and_remove_runner_by_name(
                        &driver.client,
                        driver.scale_set_id,
                        runner_name,
                    ),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        first_err.get_or_insert(err);
                    }
                    Err(_) => {
                        first_err.get_or_insert_with(|| {
                            ScaleSetError::Quarantined(
                                "interrupted macOS runner absence check timed out".into(),
                            )
                        });
                    }
                }
            } else {
                first_err.get_or_insert_with(|| {
                    ScaleSetError::Quarantined(
                        "interrupted JIT generation missing persisted runner_name".into(),
                    )
                });
            }
        }

        if let Err(err) = hub
            .detach(
                &driver,
                &job_key,
                owned.runner_request_id,
                cfg.teardown_timeout,
            )
            .await
        {
            first_err.get_or_insert(err);
        }

        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    })
    .await;

    let hub_clean = hub_teardown.is_ok();
    let tech_clean = owned.technician_cleanup_verified;
    let now = Utc::now();

    if hub_clean && tech_clean {
        if let Err(err) = mdb::mark_assignment_cleaned(operation_id, now).await {
            tracing::error!(run_id = %cfg.run_id, %err, "failed to mark macOS assignment cleaned");
            return Err(db_job_err(err));
        }
        wake_slot_waiters(state);
    } else {
        let mut reasons = Vec::new();
        if let Err(err) = &hub_teardown {
            reasons.push(format!("hub cleanup unverified: {err}"));
        }
        if !tech_clean {
            reasons.push("technician macos_native slot cleanup unverified or ambiguous".into());
        }
        let reason = reasons.join("; ");
        if let Err(err) =
            mdb::mark_assignment_quarantined(operation_id, hub_clean, tech_clean, &reason, now)
                .await
        {
            tracing::error!(run_id = %cfg.run_id, %err, "failed to persist macOS quarantine state");
        }
        // Wake waiting assignments so if both slots are now quarantined, waiters fail closed.
        wake_slot_waiters(state);
        return match outcome {
            Ok(_) => Err(ScaleSetError::Quarantined(reason).into_job_error()),
            Err(run_err) => {
                tracing::error!(
                    run_id = %cfg.run_id,
                    host_slot,
                    quarantine_reason = %reason,
                    primary_code = %run_err.code(),
                    "native macOS Scale Set assignment quarantined after execution error"
                );
                Err(run_err)
            }
        };
    }

    match outcome {
        Ok(mut res) => {
            res.teardown_verified = true;
            Ok(res)
        }
        Err(err) => Err(err),
    }
}

struct OwnedAssignment {
    runner_request_id: Option<i64>,
    generate_jit_attempted: bool,
    runner_name: Option<String>,
    runner_id: Option<i64>,
    technician_cleanup_verified: bool,
}

async fn wait_for_verified_slot(
    state: &AppState,
    operation_id: Uuid,
    node: &str,
    deadline: Instant,
) -> Result<u8, JobError> {
    let mut rx = state.macos_scaleset_slot_wake.subscribe();
    loop {
        rx.borrow_and_update();
        let outcome = orbit_gateway_core::db::transaction(async |_| {
            mdb::try_claim_host_slot(operation_id, node, Utc::now()).await
        })
        .await
        .map_err(db_job_err)?;

        match outcome {
            SlotClaimOutcome::Claimed(slot) => return Ok(slot),
            SlotClaimOutcome::AllQuarantined => {
                return Err(ScaleSetError::Quarantined(format!(
                    "all {MACOS_NATIVE_HOST_SLOT_COUNT} host-wide slots on {node} are quarantined pending verified cleanup"
                ))
                .into_job_error());
            }
            SlotClaimOutcome::Wait => {}
        }

        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(ScaleSetError::WaitTimeout.into_job_error());
        };
        if remaining.is_zero() {
            return Err(ScaleSetError::WaitTimeout.into_job_error());
        }

        cancel::wait(async {
            match tokio::time::timeout(remaining, rx.changed()).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(_)) => Err(ScaleSetError::WaitTimeout.into_job_error()),
                Err(_) => Err(ScaleSetError::WaitTimeout.into_job_error()),
            }
        })
        .await?;
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "assignment execution binds Gateway state, operation ID, host slot, shared driver, read token, config, deadline, and teardown ownership"
)]
async fn execute_on_driver(
    state: &AppState,
    operation_id: Uuid,
    api: &str,
    host_slot: u8,
    driver: &Arc<RepoScaleSetDriver>,
    actions_read_token: &RedactedSecret,
    cfg: &MacosAssignmentConfig,
    wait_deadline: Instant,
    owned: &mut OwnedAssignment,
) -> Result<MacosAssignmentOutcome, JobError> {
    // 1. Wait reactively for this assignment's exact correlated queue job.
    let matched = driver
        .wait_for_job(&cfg.approved_job, wait_deadline)
        .await?;

    // 2. Verify against GitHub Actions REST API (run attempt, actor, private repo/head_repo, exact
    //    job ID & name, sole unique label) and fresh live private repository visibility check.
    verify_macos_github_run_and_job(api, actions_read_token, &cfg.approved_job)
        .await
        .map_err(ScaleSetError::into_job_error)?;
    verify_live_private_repository(api, actions_read_token, &cfg.approved_job.target)
        .await
        .map_err(ScaleSetError::into_job_error)?;

    // 3. Persist acquiring intent BEFORE calling `acquirejobs`, then acknowledge the message part.
    if matched.needs_acquire {
        mdb::record_acquiring_job(operation_id, matched.runner_request_id, Utc::now())
            .await
            .map_err(db_job_err)?;
        driver
            .acquire_job(matched.runner_request_id)
            .await
            .map_err(ScaleSetError::into_job_error)?;
    }
    owned.runner_request_id = Some(matched.runner_request_id);
    driver
        .ack_message_part(matched.message_id)
        .await
        .map_err(ScaleSetError::into_job_error)?;

    // 4. Persist deterministic `runner_name` BEFORE calling `generatejitconfig`.
    let short_id = &Uuid::new_v4().simple().to_string()[..12];
    let runner_name = format!("orbit-ci-nick-{short_id}");
    mdb::record_generating_jit(operation_id, &runner_name, Utc::now())
        .await
        .map_err(db_job_err)?;
    owned.generate_jit_attempted = true;
    owned.runner_name = Some(runner_name.clone());

    let generated = driver
        .client
        .generate_jit_config(driver.scale_set_id, &runner_name)
        .await
        .map_err(ScaleSetError::into_job_error)?;
    owned.runner_id = Some(generated.runner.id);

    // Register in-flight BEFORE sending the order so fast `JobCompleted` messages are buffered.
    driver
        .register_in_flight(
            matched.runner_request_id,
            cfg.approved_job.clone(),
            matched.queue_job_id,
            generated.runner.id,
            generated.runner.name.clone(),
        )
        .await;

    struct ZeroizingValue(serde_json::Value);
    impl Drop for ZeroizingValue {
        fn drop(&mut self) {
            orbit_proto::seal::zeroize_value(&mut self.0);
        }
    }

    let assignment = RunAssignment::MacosNative(MacosRunRequest {
        run_id: cfg.run_id.clone(),
        runner_name: generated.runner.name.clone(),
        jit_config: generated.jit_config,
        timeout_seconds: cfg.job_timeout.as_secs(),
        cleanup_timeout_seconds: cfg.teardown_timeout.as_secs(),
    });
    assignment
        .validate()
        .map_err(|msg| JobError::coded("ci.scaleset_input_invalid", msg))?;

    let mut order_params = ZeroizingValue(
        serde_json::to_value(&assignment)
            .map_err(|err| JobError::from(format!("encode macos ci.scaleset_run: {err}")))?,
    );
    drop(assignment);

    // 5. Persist returned `runner_id` and deterministic `order_id` BEFORE dispatching sealed order.
    let order_id = operations::step_order_id(action::CI_SCALESET_RUN, "run");
    mdb::record_dispatching_order(operation_id, generated.runner.id, &order_id, Utc::now())
        .await
        .map_err(db_job_err)?;
    owned.technician_cleanup_verified = false;

    let raw_params = std::mem::take(&mut order_params.0);
    drop(order_params);

    // Transport errors, timeouts, or lost replies return `Err` and leave
    // `owned.technician_cleanup_verified == false` (quarantining this host slot).
    let receipt = operations::send_order_receipt(
        state,
        &cfg.node,
        action::CI_SCALESET_RUN,
        raw_params,
        order_id,
    )
    .await?;

    if !receipt.ok {
        let verified_cleanup = serde_json::from_value::<CleanupAttestation>(receipt.output.clone())
            .ok()
            .is_some_and(|attestation| match attestation {
                CleanupAttestation::MacosNative(ev) => {
                    ev.matches_assignment(&cfg.run_id, &generated.runner.name)
                }
                CleanupAttestation::LinuxIncus(_) => false,
            });
        if verified_cleanup
            && mdb::mark_technician_cleanup_verified(operation_id, None, None, Utc::now())
                .await
                .is_ok()
        {
            owned.technician_cleanup_verified = true;
        }
        return Err(match receipt.into_result() {
            Err(err) => err,
            Ok(_) => JobError::coded(
                "ci.scaleset_receipt_invalid",
                "Technician returned a malformed macos_native failure receipt",
            ),
        });
    }

    let runner_result = match serde_json::from_value::<RunOutcome>(receipt.output) {
        Ok(RunOutcome::MacosNative(res)) => res,
        Ok(RunOutcome::LinuxIncus(_)) | Err(_) => {
            return Err(JobError::coded(
                "ci.scaleset_receipt_invalid",
                "Technician returned an invalid or non-macos_native ci.scaleset_run receipt",
            ));
        }
    };

    let valid_slot_label = matches!(runner_result.slot.as_str(), "slot-0" | "slot-1");
    if runner_result.run_id != cfg.run_id
        || runner_result.runner_name != generated.runner.name
        || !valid_slot_label
    {
        return Err(JobError::coded(
            "ci.scaleset_receipt_invalid",
            "Technician macos_native receipt did not match the dispatched assignment",
        ));
    }

    if runner_result.cleanup_verified {
        mdb::mark_technician_cleanup_verified(
            operation_id,
            Some(&runner_result.slot),
            Some(AssignmentPhase::WaitingCompletion),
            Utc::now(),
        )
        .await
        .map_err(db_job_err)?;
        owned.technician_cleanup_verified = true;
    } else {
        return Err(JobError::coded(
            "ci.runner_cleanup_failed",
            "Technician did not verify native macOS slot cleanup",
        ));
    }

    if runner_result.exit_code != 0 {
        return Err(JobError::coded(
            "ci.runner_nonzero_exit",
            format!(
                "native macOS CI runner exited with code {} (cleanup_verified={})",
                runner_result.exit_code, runner_result.cleanup_verified
            ),
        ));
    }

    // 6. Require authoritative `JobCompleted("succeeded")` + GitHub REST job completion.
    let completion_deadline = Instant::now() + cfg.teardown_timeout.min(Duration::from_secs(30));
    let job_result = driver
        .wait_for_completion(matched.runner_request_id, completion_deadline)
        .await?;

    verify_macos_github_job_completed(
        api,
        actions_read_token,
        &cfg.approved_job,
        generated.runner.id,
        &generated.runner.name,
        completion_deadline,
    )
    .await
    .map_err(ScaleSetError::into_job_error)?;

    Ok(MacosAssignmentOutcome {
        run_id: cfg.run_id.clone(),
        node: cfg.node.clone(),
        host_slot,
        scale_set_id: driver.scale_set_id,
        scale_set_name: driver.scale_set_name.clone(),
        session_id: driver.session_id.clone(),
        runner_request_id: matched.runner_request_id,
        job_id: cfg.approved_job.job_id,
        job_name: cfg.approved_job.job_name.clone(),
        runner_id: generated.runner.id,
        runner_name: generated.runner.name,
        job_result,
        runner: runner_result,
        teardown_verified: false,
    })
}

/// Fail-closed Hub restart recovery for a `ci.scaleset_macos_native` Operation left `running` when
/// the Gateway stopped.
///
/// NEVER replays the job, NEVER mints a new JIT config, and NEVER resends `ci.scaleset_run`.
/// Reconciles ONLY resources with exact persisted ownership and keeps any slot whose Technician or
/// Hub cleanup cannot be verified durably quarantined across restarts.
pub async fn resume_interrupted_macos_assignment(
    state: AppState,
    operation_id: Uuid,
) -> Result<serde_json::Value, JobError> {
    let hub = laravel::container::resolve::<MacosScaleSetHub>()
        .await
        .map(|h| (*h).clone())
        .unwrap_or_default();
    let Some(record) = mdb::get_assignment(operation_id)
        .await
        .map_err(db_job_err)?
    else {
        return Err(ScaleSetError::Quarantined(
            "interrupted ci.scaleset_macos_native missing durable ownership record".into(),
        )
        .into_job_error());
    };

    if record.phase == AssignmentPhase::Cleaned {
        return Err(JobError::coded(
            "scaleset.interrupted_recovered",
            "Gateway restarted after native macOS assignment cleanup was already verified; not replayed",
        ));
    }
    if record.phase == AssignmentPhase::Quarantined {
        return Err(
            ScaleSetError::Quarantined(record.quarantine_reason.unwrap_or_else(|| {
                "native macOS Scale Set assignment is quarantined pending cleanup verification"
                    .into()
            }))
            .into_job_error(),
        );
    }

    let tech_clean = record.technician_cleanup_verified
        || (!record.phase.may_have_dispatched_order() && record.order_id.is_none());

    if record.node != MACOS_NATIVE_NODE || record.runner_group_id != DEFAULT_RUNNER_GROUP_ID {
        let reason = format!(
            "durable native macOS assignment had unapproved node {:?} or runner_group_id {}",
            record.node, record.runner_group_id
        );
        mdb::mark_assignment_quarantined(operation_id, false, tech_clean, &reason, Utc::now())
            .await
            .map_err(db_job_err)?;
        wake_slot_waiters(&state);
        return Err(ScaleSetError::Quarantined(reason).into_job_error());
    }
    if !valid_macos_scale_set_name(&record.scale_set_name) {
        let reason = format!(
            "durable native macOS assignment had invalid scale_set_name {:?}",
            record.scale_set_name
        );
        mdb::mark_assignment_quarantined(operation_id, false, tech_clean, &reason, Utc::now())
            .await
            .map_err(db_job_err)?;
        wake_slot_waiters(&state);
        return Err(ScaleSetError::Quarantined(reason).into_job_error());
    }

    let target = match PrivateRepoTarget::from_durable_macos_record(
        &record.organization,
        record.organization_id,
        record.installation_id,
        &record.repository,
        record.repository_id,
    ) {
        Ok(target) => target,
        Err(err) => {
            let reason = format!("durable native macOS target failed pin validation: {err}");
            mdb::mark_assignment_quarantined(operation_id, false, tech_clean, &reason, Utc::now())
                .await
                .map_err(db_job_err)?;
            wake_slot_waiters(&state);
            return Err(ScaleSetError::Quarantined(reason).into_job_error());
        }
    };

    // Interrupted while still waiting for a slot: zero GitHub or Technician side effects.
    if record.phase == AssignmentPhase::WaitingSlot && record.host_slot.is_none() {
        mdb::mark_assignment_cleaned(operation_id, Utc::now())
            .await
            .map_err(db_job_err)?;
        wake_slot_waiters(&state);
        return Err(JobError::coded(
            "scaleset.interrupted_recovered",
            format!(
                "Gateway restarted while native macOS assignment {} waited for a host slot; cleaned with no replay",
                record.run_id
            ),
        ));
    }

    let no_github_side_effects = record.set_record_id.is_none()
        && record.scale_set_id.is_none()
        && record.runner_id.is_none()
        && !record.phase.may_have_generated_jit();

    let mut _set_recovery_guard: Option<tokio::sync::OwnedMutexGuard<()>> = None;

    let hub_teardown: Result<(), ScaleSetError> = if no_github_side_effects {
        verify_private_repo_live_for_recovery(state.github_api.as_ref(), &target)
            .await
            .map_err(|err| {
                ScaleSetError::Quarantined(format!(
                    "Hub restart recovery failed live private repository validation: {err}"
                ))
            })
    } else {
        let _ =
            mdb::set_assignment_phase(operation_id, AssignmentPhase::TearingDown, Utc::now()).await;
        match prepare_private_repo_admin_client(state.github_api.as_ref(), &target).await {
            Ok(client) => {
                let mut first_err: Option<ScaleSetError> = None;

                // 1. Verify this assignment's own ephemeral runner is absent.
                if let Some(scale_set_id) = record.scale_set_id {
                    if let Some(runner_id) = record.runner_id {
                        match tokio::time::timeout(
                            RECOVERY_TEARDOWN_TIMEOUT,
                            verify_and_remove_runner_by_id(
                                &client,
                                scale_set_id,
                                runner_id,
                                record.runner_name.as_deref(),
                            ),
                        )
                        .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(err)) => {
                                first_err.get_or_insert(err);
                            }
                            Err(_) => {
                                first_err.get_or_insert_with(|| {
                                    ScaleSetError::Quarantined(
                                        "Hub restart recovery runner verification timed out".into(),
                                    )
                                });
                            }
                        }
                    } else if record.phase.may_have_generated_jit() {
                        if let Some(runner_name) = record.runner_name.as_deref() {
                            match tokio::time::timeout(
                                RECOVERY_TEARDOWN_TIMEOUT,
                                verify_and_remove_runner_by_name(
                                    &client,
                                    scale_set_id,
                                    runner_name,
                                ),
                            )
                            .await
                            {
                                Ok(Ok(())) => {}
                                Ok(Err(err)) => {
                                    first_err.get_or_insert(err);
                                }
                                Err(_) => {
                                    first_err.get_or_insert_with(|| {
                                        ScaleSetError::Quarantined(
                                            "Hub restart recovery runner-by-name verification timed out"
                                                .into(),
                                        )
                                    });
                                }
                            }
                        } else {
                            first_err.get_or_insert_with(|| {
                                ScaleSetError::Quarantined(
                                    "interrupted JIT generation missing persisted runner_name"
                                        .into(),
                                )
                            });
                        }
                    }
                }

                // 2. Serialize teardown of the linked Scale Set incarnation AND final assignment
                //    phase transition across sibling recovering assignments so the last sibling
                //    always observes `others == 0` and performs `verified_set_teardown`.
                if let Some(set_id) = record.set_record_id {
                    let lock = hub.recovery_lock(set_id).await;
                    _set_recovery_guard = Some(lock.lock_owned().await);
                    match mdb::get_set(set_id).await {
                        Ok(Some(set_rec)) if set_rec.phase == SetPhase::Cleaned => {}
                        Ok(Some(set_rec)) if set_rec.phase == SetPhase::Quarantined => {
                            first_err.get_or_insert_with(|| {
                                ScaleSetError::Quarantined(
                                    set_rec.quarantine_reason.unwrap_or_else(|| {
                                        "linked Scale Set incarnation is quarantined".into()
                                    }),
                                )
                            });
                        }
                        Ok(Some(set_rec)) => {
                            let others =
                                mdb::count_other_active_assignments_for_set(set_id, operation_id)
                                    .await
                                    .unwrap_or(0);
                            if others == 0 {
                                match tokio::time::timeout(
                                    RECOVERY_TEARDOWN_TIMEOUT,
                                    verified_set_teardown(
                                        &client,
                                        set_rec.id,
                                        set_rec.scale_set_id,
                                        set_rec.session_id.as_deref(),
                                        &set_rec.scale_set_name,
                                        set_rec.runner_group_id,
                                    ),
                                )
                                .await
                                {
                                    Ok(Ok(())) => {}
                                    Ok(Err(err)) => {
                                        first_err.get_or_insert(err);
                                    }
                                    Err(_) => {
                                        let reason =
                                            "Hub restart recovery Scale Set teardown timed out";
                                        let _ = mdb::mark_set_quarantined(
                                            set_rec.id,
                                            reason,
                                            Utc::now(),
                                        )
                                        .await;
                                        first_err.get_or_insert_with(|| {
                                            ScaleSetError::Quarantined(reason.into())
                                        });
                                    }
                                }
                            }
                        }
                        Ok(None) => {
                            first_err.get_or_insert_with(|| {
                                ScaleSetError::Quarantined(
                                    "linked macOS Scale Set ownership record missing on restart"
                                        .into(),
                                )
                            });
                        }
                        Err(err) => {
                            first_err.get_or_insert_with(|| {
                                ScaleSetError::Quarantined(format!(
                                    "could not load linked macOS Scale Set record: {err}"
                                ))
                            });
                        }
                    }
                }

                match first_err {
                    Some(err) => Err(err),
                    None => Ok(()),
                }
            }
            Err(err) => {
                let reason = format!(
                    "Hub restart recovery could not authenticate to GitHub to verify cleanup: {err}"
                );
                if let Some(set_id) = record.set_record_id {
                    let lock = hub.recovery_lock(set_id).await;
                    _set_recovery_guard = Some(lock.lock_owned().await);
                    if let Ok(Some(set_rec)) = mdb::get_set(set_id).await
                        && set_rec.phase != SetPhase::Cleaned
                    {
                        let _ = mdb::mark_set_quarantined(set_id, &reason, Utc::now()).await;
                    }
                }
                Err(ScaleSetError::Quarantined(reason))
            }
        }
    };

    let hub_clean = hub_teardown.is_ok();
    let now = Utc::now();
    if hub_clean && tech_clean {
        mdb::mark_assignment_cleaned(operation_id, now)
            .await
            .map_err(db_job_err)?;
        drop(_set_recovery_guard);
        wake_slot_waiters(&state);
        Err(JobError::coded(
            "scaleset.interrupted_recovered",
            format!(
                "Gateway restarted during native macOS assignment {}; verified cleanup completed with no replay",
                record.run_id
            ),
        ))
    } else {
        let mut reasons = Vec::new();
        if let Err(err) = hub_teardown {
            reasons.push(format!("hub recovery failed: {err}"));
        }
        if !tech_clean {
            reasons.push(format!(
                "Gateway restarted while macos_native ci.scaleset_run ({}) was in flight on {} (slot {:?}); Technician cleanup unverified",
                record.run_id, record.node, record.host_slot
            ));
        }
        let reason = reasons.join("; ");
        mdb::mark_assignment_quarantined(operation_id, hub_clean, tech_clean, &reason, now)
            .await
            .map_err(db_job_err)?;
        drop(_set_recovery_guard);
        wake_slot_waiters(&state);
        Err(ScaleSetError::Quarantined(reason).into_job_error())
    }
}

async fn verified_set_teardown(
    client: &ScaleSetClient,
    set_record_id: Uuid,
    scale_set_id: Option<i64>,
    session_id: Option<&str>,
    scale_set_name: &str,
    runner_group_id: i64,
) -> Result<(), ScaleSetError> {
    let _ = mdb::set_set_phase(set_record_id, SetPhase::TearingDown, Utc::now()).await;

    let Some(scale_set_id) = scale_set_id else {
        return match client
            .find_scale_set_by_name(runner_group_id, scale_set_name)
            .await
        {
            Ok(None) => {
                let _ = mdb::mark_set_cleaned(set_record_id, Utc::now()).await;
                Ok(())
            }
            Ok(Some(found)) => {
                let reason = format!(
                    "ambiguous Scale Set {} (id {}) exists without persisted ID; refusing to delete",
                    found.name, found.id
                );
                let _ = mdb::mark_set_quarantined(set_record_id, &reason, Utc::now()).await;
                Err(ScaleSetError::Quarantined(reason))
            }
            Err(err) => {
                let reason = format!("could not verify Scale Set absence: {err}");
                let _ = mdb::mark_set_quarantined(set_record_id, &reason, Utc::now()).await;
                Err(err)
            }
        };
    };

    let scale_set_present = match client.get_scale_set_by_id(scale_set_id).await {
        Ok(None) => false,
        Ok(Some(ss)) => {
            if ss.id != scale_set_id
                || ss.name != scale_set_name
                || ss.runner_group_id != runner_group_id
            {
                let reason = format!(
                    "Scale Set id {scale_set_id} belongs to {:?} (group {}), expected {:?} (group {}); refusing to delete foreign resource",
                    ss.name, ss.runner_group_id, scale_set_name, runner_group_id
                );
                let _ = mdb::mark_set_quarantined(set_record_id, &reason, Utc::now()).await;
                return Err(ScaleSetError::Quarantined(reason));
            }
            true
        }
        Err(err) => {
            let reason = format!("could not verify Scale Set ownership: {err}");
            let _ = mdb::mark_set_quarantined(set_record_id, &reason, Utc::now()).await;
            return Err(err);
        }
    };

    let mut first_error: Option<ScaleSetError> = None;

    if scale_set_present
        && let Some(session_id) = session_id
        && let Err(err) = client.delete_session(scale_set_id, session_id).await
    {
        first_error.get_or_insert(err);
    }

    if scale_set_present {
        if let Err(err) = client.delete_scale_set(scale_set_id).await {
            first_error.get_or_insert(err);
        } else {
            match client.get_scale_set_by_id(scale_set_id).await {
                Ok(None) => {}
                Ok(Some(_)) => {
                    first_error.get_or_insert_with(|| {
                        ScaleSetError::Quarantined(format!(
                            "Scale Set {scale_set_id} still exists after deletion"
                        ))
                    });
                }
                Err(err) => {
                    first_error.get_or_insert(err);
                }
            }
        }
    }

    match first_error {
        None => {
            let _ = mdb::mark_set_cleaned(set_record_id, Utc::now()).await;
            Ok(())
        }
        Some(err) => {
            let _ = mdb::mark_set_quarantined(set_record_id, &err.to_string(), Utc::now()).await;
            Err(err)
        }
    }
}

async fn prepare_private_repo_tokens(
    api: &str,
    target: &PrivateRepoTarget,
) -> Result<(RedactedSecret, RedactedSecret), ScaleSetError> {
    let credentials = Credentials::stored()
        .await
        .map_err(|_| ScaleSetError::AppMissing)?;
    verify_repo_installation(api, &credentials, target, RepoInstallationPurpose::ProofRun).await?;
    let repo_admin_token = mint_private_repo_admin_token(api, &credentials, target).await?;
    verify_live_private_repository(api, &repo_admin_token, target).await?;
    let actions_read_token =
        mint_private_repo_actions_read_token(api, &credentials, target).await?;
    Ok((repo_admin_token, actions_read_token))
}

async fn verify_private_repo_live_for_recovery(
    api: &str,
    target: &PrivateRepoTarget,
) -> Result<(), ScaleSetError> {
    let credentials = Credentials::stored()
        .await
        .map_err(|_| ScaleSetError::AppMissing)?;
    verify_repo_installation(api, &credentials, target, RepoInstallationPurpose::Recovery).await?;
    let repo_admin_token = mint_private_repo_admin_token(api, &credentials, target).await?;
    verify_live_private_repository(api, &repo_admin_token, target).await
}

async fn prepare_private_repo_admin_client(
    api: &str,
    target: &PrivateRepoTarget,
) -> Result<ScaleSetClient, ScaleSetError> {
    let credentials = Credentials::stored()
        .await
        .map_err(|_| ScaleSetError::AppMissing)?;
    verify_repo_installation(api, &credentials, target, RepoInstallationPurpose::Recovery).await?;
    let repo_admin_token = mint_private_repo_admin_token(api, &credentials, target).await?;
    verify_live_private_repository(api, &repo_admin_token, target).await?;
    let admin_auth = exchange_repo_actions_admin_token(api, target, &repo_admin_token).await?;
    Ok(ScaleSetClient::new(api.to_owned(), admin_auth))
}

impl PrivateRepoTarget {
    /// Constructs a verified [`PrivateRepoTarget`] from an allowlisted native macOS entry.
    pub fn from_macos_allowlist(entry: &MacosNativeAllowlistEntry) -> Result<Self, ScaleSetError> {
        entry.validate().map_err(ScaleSetError::NotAuthorized)?;
        Ok(Self {
            app_id: MACOS_NATIVE_APPROVED_APP_ID,
            organization: MACOS_NATIVE_APPROVED_ORGANIZATION.to_owned(),
            organization_id: MACOS_NATIVE_APPROVED_ORGANIZATION_ID,
            installation_id: MACOS_NATIVE_APPROVED_INSTALLATION_ID,
            repository_name: entry.repository_name().to_owned(),
            repository_id: entry.repository_id,
        })
    }

    /// Constructs a verified [`PrivateRepoTarget`] from a durable SQLite macOS record, enforcing
    /// immutable org/installation pins and permanent public/Sabre repository exclusions.
    pub fn from_durable_macos_record(
        organization: &str,
        organization_id: i64,
        installation_id: i64,
        repository: &str,
        repository_id: i64,
    ) -> Result<Self, ScaleSetError> {
        if !organization.eq_ignore_ascii_case(MACOS_NATIVE_APPROVED_ORGANIZATION) {
            return Err(ScaleSetError::NotAuthorized(format!(
                "organization {organization:?} does not match approved {MACOS_NATIVE_APPROVED_ORGANIZATION}"
            )));
        }
        if organization_id != MACOS_NATIVE_APPROVED_ORGANIZATION_ID {
            return Err(ScaleSetError::NotAuthorized(format!(
                "organization_id {organization_id} does not match approved {MACOS_NATIVE_APPROVED_ORGANIZATION_ID}"
            )));
        }
        if installation_id != MACOS_NATIVE_APPROVED_INSTALLATION_ID {
            return Err(ScaleSetError::NotAuthorized(format!(
                "installation_id {installation_id} does not match approved {MACOS_NATIVE_APPROVED_INSTALLATION_ID}"
            )));
        }
        validate_private_repository_identity(organization, repository, repository_id)
            .map_err(ScaleSetError::NotAuthorized)?;
        let (_, repo_name) = repository.split_once('/').ok_or_else(|| {
            ScaleSetError::NotAuthorized("repository must be in owner/name form".into())
        })?;
        Ok(Self {
            app_id: MACOS_NATIVE_APPROVED_APP_ID,
            organization: MACOS_NATIVE_APPROVED_ORGANIZATION.to_owned(),
            organization_id: MACOS_NATIVE_APPROVED_ORGANIZATION_ID,
            installation_id: MACOS_NATIVE_APPROVED_INSTALLATION_ID,
            repository_name: repo_name.to_owned(),
            repository_id,
        })
    }
}

/// Verifies a Scale Set `JobAvailable` / `JobAssigned` message against a native macOS approved
/// private job tuple. Fails closed on any mismatch or untrusted field.
pub fn verify_macos_job_message(
    approved: &MacosApprovedJob,
    message: &JobMessageBase,
) -> Result<(), ScaleSetError> {
    if message.runner_request_id <= 0 {
        return Err(ScaleSetError::CorrelationMismatch(
            "Scale Set job message has non-positive runnerRequestId".into(),
        ));
    }
    if !message
        .owner_name
        .eq_ignore_ascii_case(&approved.target.organization)
        || !message
            .repository_name
            .eq_ignore_ascii_case(&approved.target.repository_name)
    {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set job repository {}/{} does not match approved {}",
            message.owner_name,
            message.repository_name,
            approved.repository_full_name()
        )));
    }
    if message.workflow_run_id != approved.run_id {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set workflowRunId {} does not match approved {}",
            message.workflow_run_id, approved.run_id
        )));
    }
    if !macos_workflow_ref_matches(&message.job_workflow_ref, approved) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set jobWorkflowRef {:?} does not match approved {:?}",
            message.job_workflow_ref,
            approved.expected_workflow_ref()
        )));
    }
    if message.job_display_name != approved.job_name {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set jobDisplayName {:?} does not match approved {:?}",
            message.job_display_name, approved.job_name
        )));
    }
    if message.event_name != MACOS_NATIVE_EVENT {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set job eventName {:?} does not match pinned {MACOS_NATIVE_EVENT:?}",
            message.event_name
        )));
    }
    if message.job_id.trim().is_empty() {
        return Err(ScaleSetError::CorrelationMismatch(
            "Scale Set job message missing queue jobId".into(),
        ));
    }
    if message.request_labels.len() != 1 || message.request_labels[0] != approved.scale_set_name {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set job requestLabels {:?} must contain only the sole pinned label {:?}",
            message.request_labels, approved.scale_set_name
        )));
    }
    Ok(())
}

/// Verifies an authoritative `JobCompleted` Scale Set message for a dispatched native macOS job.
pub fn verify_macos_job_completed(
    approved: &MacosApprovedJob,
    dispatched_request_id: i64,
    dispatched_queue_job_id: &str,
    expected_runner_id: i64,
    expected_runner_name: &str,
    message: &JobMessageBase,
) -> Result<String, ScaleSetError> {
    if message.runner_request_id != dispatched_request_id {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "JobCompleted runnerRequestId {} does not match dispatched {}",
            message.runner_request_id, dispatched_request_id
        )));
    }
    if message.runner_id != Some(expected_runner_id) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "JobCompleted runnerId {:?} does not match dispatched runner {expected_runner_id}",
            message.runner_id
        )));
    }
    if message.runner_name.as_deref() != Some(expected_runner_name) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "JobCompleted runnerName {:?} does not match dispatched runner {expected_runner_name:?}",
            message.runner_name
        )));
    }
    if message.job_id.trim().is_empty() || message.job_id.trim() != dispatched_queue_job_id {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "JobCompleted jobId {:?} does not match dispatched queue jobId {dispatched_queue_job_id:?}",
            message.job_id
        )));
    }
    if message.workflow_run_id != approved.run_id {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "JobCompleted workflowRunId {} does not match approved {}",
            message.workflow_run_id, approved.run_id
        )));
    }
    if !message
        .owner_name
        .eq_ignore_ascii_case(&approved.target.organization)
        || !message
            .repository_name
            .eq_ignore_ascii_case(&approved.target.repository_name)
    {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "JobCompleted repository {}/{} does not match approved {}",
            message.owner_name,
            message.repository_name,
            approved.repository_full_name()
        )));
    }
    if message.job_display_name != approved.job_name {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "JobCompleted jobDisplayName {:?} does not match approved {:?}",
            message.job_display_name, approved.job_name
        )));
    }
    if !macos_workflow_ref_matches(&message.job_workflow_ref, approved) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "JobCompleted jobWorkflowRef {:?} does not match approved {:?}",
            message.job_workflow_ref,
            approved.expected_workflow_ref()
        )));
    }
    if message.event_name != MACOS_NATIVE_EVENT {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "JobCompleted eventName {:?} does not match pinned {MACOS_NATIVE_EVENT:?}",
            message.event_name
        )));
    }
    let raw_result = message
        .result
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ScaleSetError::CompletionUnverified(
                "GitHub JobCompleted omitted an authoritative job conclusion".into(),
            )
        })?;
    if !raw_result.eq_ignore_ascii_case("succeeded") {
        return Err(ScaleSetError::JobNotSucceeded(format!(
            "GitHub Actions reported non-successful job conclusion {raw_result:?} despite runner exit 0"
        )));
    }
    Ok(raw_result.to_owned())
}

fn macos_workflow_ref_matches(actual: &str, approved: &MacosApprovedJob) -> bool {
    let Some((repo_and_path, git_ref)) = actual.split_once('@') else {
        return false;
    };
    if git_ref != approved.git_ref {
        return false;
    }
    let mut parts = repo_and_path.splitn(3, '/');
    let (Some(owner), Some(repo), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    owner.eq_ignore_ascii_case(&approved.target.organization)
        && repo.eq_ignore_ascii_case(&approved.target.repository_name)
        && path == approved.workflow_path
}

#[derive(Deserialize)]
struct WorkflowRunAttempt {
    id: i64,
    run_attempt: u32,
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    actor: Option<RunActor>,
    #[serde(default)]
    triggering_actor: Option<RunActor>,
    path: String,
    head_branch: Option<String>,
    head_sha: String,
    repository: RunRepository,
    head_repository: Option<RunRepository>,
}

#[derive(Deserialize)]
struct RunActor {
    #[serde(default)]
    login: Option<String>,
}

#[derive(Deserialize)]
struct RunRepository {
    id: i64,
    full_name: String,
    #[serde(default)]
    private: Option<bool>,
    #[serde(default)]
    visibility: Option<String>,
    #[serde(default)]
    owner: Option<RunRepositoryOwner>,
}

#[derive(Deserialize)]
struct RunRepositoryOwner {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    login: Option<String>,
}

#[derive(Deserialize)]
struct WorkflowJobsPage {
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    jobs: Vec<WorkflowJob>,
}

#[derive(Clone, Deserialize)]
struct WorkflowJob {
    id: i64,
    run_id: i64,
    run_attempt: u32,
    head_sha: String,
    name: String,
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    runner_id: Option<i64>,
    #[serde(default)]
    runner_name: Option<String>,
    #[serde(default)]
    labels: Vec<String>,
}

/// Correlates a native macOS private assignment against GitHub's Actions REST API (`attempts` and
/// `jobs?per_page=100`). Supports multi-job workflow runs while strictly requiring exact unique
/// `(job_id, job_name)`, sole pinned label, private repository & head_repository, `workflow_dispatch`,
/// and allowlisted actor/triggering_actor.
async fn verify_macos_github_run_and_job(
    api: &str,
    actions_read_token: &RedactedSecret,
    approved: &MacosApprovedJob,
) -> Result<(), ScaleSetError> {
    let attempt_path = format!(
        "/repos/{}/{}/actions/runs/{}/attempts/{}",
        approved.target.organization,
        approved.target.repository_name,
        approved.run_id,
        approved.run_attempt
    );
    let run_resp =
        send(request(Method::GET, api, &attempt_path).token(actions_read_token.expose()))
            .await
            .map_err(|_| {
                ScaleSetError::UpstreamUnavailable(
                    "could not fetch GitHub workflow run attempt".into(),
                )
            })?;
    let run_status = run_resp.status().as_u16();
    if (300..400).contains(&run_status) {
        return Err(ScaleSetError::NotAuthorized(
            "GitHub redirected workflow run attempt lookup; failing closed".into(),
        ));
    }
    if run_status == 404 {
        return Err(ScaleSetError::CorrelationMismatch(
            "approved workflow run attempt does not exist on GitHub".into(),
        ));
    }
    if !run_resp.successful() {
        return Err(ScaleSetError::UpstreamUnavailable(format!(
            "workflow run attempt read failed (HTTP {run_status})"
        )));
    }
    let run: WorkflowRunAttempt = run_resp.json().map_err(|_| {
        ScaleSetError::UpstreamUnavailable("malformed workflow run attempt response".into())
    })?;

    verify_macos_run_attempt(approved, &run)?;
    let page = fetch_workflow_jobs_page(api, actions_read_token, &attempt_path).await?;
    verify_macos_runnable_job(approved, &page)
}

async fn verify_macos_github_job_completed(
    api: &str,
    actions_read_token: &RedactedSecret,
    approved: &MacosApprovedJob,
    expected_runner_id: i64,
    expected_runner_name: &str,
    deadline: Instant,
) -> Result<(), ScaleSetError> {
    let attempt_path = format!(
        "/repos/{}/{}/actions/runs/{}/attempts/{}",
        approved.target.organization,
        approved.target.repository_name,
        approved.run_id,
        approved.run_attempt
    );
    loop {
        let page = fetch_workflow_jobs_page(api, actions_read_token, &attempt_path).await?;
        let matches: Vec<&WorkflowJob> = page
            .jobs
            .iter()
            .filter(|job| job.id == approved.job_id)
            .collect();
        let [job] = matches.as_slice() else {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "REST completion expected exactly 1 job with id {}, found {}",
                approved.job_id,
                matches.len()
            )));
        };
        if job.run_id != approved.run_id
            || job.run_attempt != approved.run_attempt
            || !job.head_sha.eq_ignore_ascii_case(&approved.head_sha)
            || job.name != approved.job_name
            || job.labels.len() != 1
            || job.labels[0] != approved.scale_set_name
        {
            return Err(ScaleSetError::CorrelationMismatch(
                "REST workflow job identity diverged during completion verification".into(),
            ));
        }
        match job.status.as_str() {
            "queued" | "in_progress" => {}
            "completed" => {
                if job.runner_id != Some(expected_runner_id)
                    || job.runner_name.as_deref() != Some(expected_runner_name)
                {
                    return Err(ScaleSetError::CorrelationMismatch(format!(
                        "REST completed job runner ({:?}, {:?}) does not match dispatched runner ({expected_runner_id}, {expected_runner_name:?})",
                        job.runner_id, job.runner_name
                    )));
                }
                let conclusion = job
                    .conclusion
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ScaleSetError::CompletionUnverified(
                            "GitHub REST completed job omitted conclusion".into(),
                        )
                    })?;
                if !conclusion.eq_ignore_ascii_case("success") {
                    return Err(ScaleSetError::JobNotSucceeded(format!(
                        "GitHub REST reported non-success job conclusion {conclusion:?}"
                    )));
                }
                return Ok(());
            }
            other => {
                return Err(ScaleSetError::CompletionUnverified(format!(
                    "unexpected GitHub REST job status {other:?} during completion verification"
                )));
            }
        }

        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(ScaleSetError::CompletionUnverified(
                "timed out waiting for GitHub REST workflow job completion after JobCompleted"
                    .into(),
            ));
        };
        if remaining.is_zero() {
            return Err(ScaleSetError::CompletionUnverified(
                "timed out waiting for GitHub REST workflow job completion after JobCompleted"
                    .into(),
            ));
        }
        let wait = remaining.min(COMPLETION_REST_POLL_INTERVAL);
        cancel::wait(async {
            tokio::time::sleep(wait).await;
            Ok(())
        })
        .await
        .map_err(|_| ScaleSetError::Cancelled)?;
    }
}

async fn fetch_workflow_jobs_page(
    api: &str,
    actions_read_token: &RedactedSecret,
    attempt_path: &str,
) -> Result<WorkflowJobsPage, ScaleSetError> {
    let jobs_path = format!("{attempt_path}/jobs?per_page=100");
    let jobs_resp = send(request(Method::GET, api, &jobs_path).token(actions_read_token.expose()))
        .await
        .map_err(|_| {
            ScaleSetError::UpstreamUnavailable("could not fetch GitHub workflow run jobs".into())
        })?;
    let status = jobs_resp.status().as_u16();
    if (300..400).contains(&status) {
        return Err(ScaleSetError::NotAuthorized(
            "GitHub redirected workflow run jobs lookup; failing closed".into(),
        ));
    }
    if !jobs_resp.successful() {
        return Err(ScaleSetError::UpstreamUnavailable(format!(
            "workflow run jobs read failed (HTTP {status})"
        )));
    }
    let page: WorkflowJobsPage = jobs_resp.json().map_err(|_| {
        ScaleSetError::UpstreamUnavailable("malformed workflow run jobs response".into())
    })?;
    if page.total_count > page.jobs.len() {
        return Err(ScaleSetError::AmbiguousJob(
            "workflow run attempt has more than 100 jobs; refusing ambiguous correlation".into(),
        ));
    }
    Ok(page)
}

fn verify_macos_run_attempt(
    approved: &MacosApprovedJob,
    run: &WorkflowRunAttempt,
) -> Result<(), ScaleSetError> {
    if run.id != approved.run_id || run.run_attempt != approved.run_attempt {
        return Err(ScaleSetError::CorrelationMismatch(
            "GitHub workflow run ID or attempt does not match approved tuple".into(),
        ));
    }
    verify_private_run_repo(&approved.target, &run.repository, "repository")?;
    let Some(head_repo) = &run.head_repository else {
        return Err(ScaleSetError::CorrelationMismatch(
            "workflow run missing head_repository identity".into(),
        ));
    };
    verify_private_run_repo(&approved.target, head_repo, "head_repository")?;

    if run.path != approved.workflow_path {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow path {:?} does not match approved {:?}",
            run.path, approved.workflow_path
        )));
    }
    if !run.head_sha.eq_ignore_ascii_case(&approved.head_sha) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow head_sha {} does not match approved {}",
            run.head_sha, approved.head_sha
        )));
    }
    let expected_branch_or_tag = approved
        .git_ref
        .strip_prefix("refs/heads/")
        .or_else(|| approved.git_ref.strip_prefix("refs/tags/"));
    if expected_branch_or_tag.is_none() || run.head_branch.as_deref() != expected_branch_or_tag {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow head_branch {:?} does not match approved ref {:?}",
            run.head_branch, approved.git_ref
        )));
    }
    if run.event.as_deref() != Some(MACOS_NATIVE_EVENT) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow run event {:?} does not match pinned {MACOS_NATIVE_EVENT:?}",
            run.event
        )));
    }
    let actor_ok = run
        .actor
        .as_ref()
        .and_then(|a| a.login.as_deref())
        .is_some_and(|login| {
            approved
                .allowed_actors
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(login))
        });
    if !actor_ok {
        return Err(ScaleSetError::CorrelationMismatch(
            "workflow run actor is not in the allowlisted actors for this repository".into(),
        ));
    }
    if let Some(triggering) = &run.triggering_actor
        && !triggering.login.as_deref().is_some_and(|login| {
            approved
                .allowed_actors
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(login))
        })
    {
        return Err(ScaleSetError::CorrelationMismatch(
            "workflow run triggering_actor is not in the allowlisted actors for this repository"
                .into(),
        ));
    }
    Ok(())
}

fn verify_private_run_repo(
    target: &PrivateRepoTarget,
    repo: &RunRepository,
    field: &str,
) -> Result<(), ScaleSetError> {
    if repo.id != target.repository_id || !repo.full_name.eq_ignore_ascii_case(&target.full_name())
    {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow run {field} {} ({}) does not match approved {} ({})",
            repo.full_name,
            repo.id,
            target.full_name(),
            target.repository_id
        )));
    }
    if repo.private != Some(true)
        || repo
            .visibility
            .as_deref()
            .is_some_and(|vis| vis != "private")
    {
        return Err(ScaleSetError::NotAuthorized(format!(
            "workflow run {field} is not private"
        )));
    }
    let Some(owner) = &repo.owner else {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow run {field} missing owner identity"
        )));
    };
    if owner.id != Some(target.organization_id)
        || !owner
            .login
            .as_deref()
            .is_some_and(|login| login.eq_ignore_ascii_case(&target.organization))
    {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow run {field} owner does not match pinned organization identity"
        )));
    }
    Ok(())
}

fn verify_macos_runnable_job(
    approved: &MacosApprovedJob,
    page: &WorkflowJobsPage,
) -> Result<(), ScaleSetError> {
    let same_name_count = page
        .jobs
        .iter()
        .filter(|job| job.name == approved.job_name)
        .count();
    if same_name_count > 1 {
        return Err(ScaleSetError::AmbiguousJob(format!(
            "{same_name_count} jobs in run attempt share name {:?}; refusing ambiguous routing",
            approved.job_name
        )));
    }
    let matches: Vec<&WorkflowJob> = page
        .jobs
        .iter()
        .filter(|job| job.id == approved.job_id && job.name == approved.job_name)
        .collect();
    let [job] = matches.as_slice() else {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "no single job matched approved (job_id={}, job_name={:?})",
            approved.job_id, approved.job_name
        )));
    };
    if job.id <= 0
        || job.run_id != approved.run_id
        || job.run_attempt != approved.run_attempt
        || !job.head_sha.eq_ignore_ascii_case(&approved.head_sha)
    {
        return Err(ScaleSetError::CorrelationMismatch(
            "matched workflow job metadata disagrees with approved run/attempt/head".into(),
        ));
    }
    if !matches!(job.status.as_str(), "queued" | "in_progress") {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "matched workflow job is in non-runnable status {:?}",
            job.status
        )));
    }
    if job.labels.len() != 1 || job.labels[0] != approved.scale_set_name {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "matched private workflow job labels {:?} must contain only the sole pinned label {:?}",
            job.labels, approved.scale_set_name
        )));
    }
    Ok(())
}
