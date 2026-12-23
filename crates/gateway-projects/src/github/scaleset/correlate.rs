//! Fail-closed job correlation for bounded single-job Scale Set proofs.
//!
//! Correlates BOTH the `actions/scaleset` v0.5.0 queue message AND GitHub's Actions REST API
//! (`GET /repos/{owner}/{repo}/actions/runs/{run_id}/attempts/{run_attempt}` and `.../jobs`) so
//! repository ID, workflow path, git ref, head SHA, run ID, run attempt, actor/event (for private
//! scope), and exact job identity are verified with zero ambiguity before any JIT configuration is
//! minted.

use std::time::Duration;

use laravel::http::client::reqwest::Method;
use orbit_gateway_core::operations::cancel;
use serde::Deserialize;
use tokio::time::Instant;
use uuid::Uuid;

use super::client::{
    JobMessageBase, message_type_category, parse_non_nil_queue_uuid, queue_job_id_category,
    runner_request_id_category,
};
use super::{
    PRIVATE_PROOF_EVENT, PRIVATE_PROOF_GIT_REF, PRIVATE_PROOF_HEAD_SHA, PRIVATE_PROOF_JOB_NAME,
    PRIVATE_PROOF_ORGANIZATION, PRIVATE_PROOF_ORGANIZATION_ID, PRIVATE_PROOF_RUN_ATTEMPT,
    PRIVATE_PROOF_SCALE_SET_NAME, PRIVATE_PROOF_WORKFLOW_PATH, RedactedSecret, ScaleSetError,
    ScaleSetScope, configured_private_proof_actor,
};
use crate::github::{request, send};

const COMPLETION_REST_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// The exact approved synthetic job tuple that the proof Scale Set is permitted to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedJob {
    pub scope: ScaleSetScope,
    pub organization: String,
    pub installation_id: i64,
    pub repository_owner: String,
    pub repository_name: String,
    pub repository_id: i64,
    pub workflow_path: String,
    pub git_ref: String,
    pub head_sha: String,
    pub run_id: i64,
    pub run_attempt: u32,
    pub job_name: String,
    pub job_id: Option<i64>,
    pub scale_set_label: String,
}

impl ApprovedJob {
    /// Expected `jobWorkflowRef` format from GitHub Actions Scale Set messages:
    /// `{owner}/{repo}/{workflow_path}@{git_ref}`.
    #[must_use]
    pub fn expected_workflow_ref(&self) -> String {
        format!(
            "{}/{}/{}@{}",
            self.repository_owner, self.repository_name, self.workflow_path, self.git_ref
        )
    }

    /// Expected `owner/name` repository slug.
    #[must_use]
    pub fn repository_full_name(&self) -> String {
        format!("{}/{}", self.repository_owner, self.repository_name)
    }
}

/// Verified GitHub Actions job identity returned after REST correlation succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedJob {
    pub job_id: i64,
    pub job_name: String,
}

/// Authoritative queue correlation identity for a single Scale Set proof job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueJobIdentity {
    /// Standard positive `runnerRequestId > 0` identity (all public proofs, plus private proofs
    /// when GitHub delivers `JobAvailable` or positive-ID `JobAssigned`).
    RequestId {
        runner_request_id: i64,
        queue_job_id: Option<String>,
    },
    /// Pinned private-only direct `JobAssigned` with explicit numeric `runnerRequestId == 0`,
    /// identified solely by a valid non-nil hyphenated `jobId` UUID. Never acquirable via
    /// `acquirejobs`.
    DirectAssignedUuid(Uuid),
}

impl QueueJobIdentity {
    /// Returns the positive `runnerRequestId` when present, or `None` for direct zero-ID
    /// `JobAssigned` deliveries (matching nullable `ci_scaleset_proofs.runner_request_id`).
    #[must_use]
    pub const fn positive_request_id(&self) -> Option<i64> {
        match self {
            Self::RequestId {
                runner_request_id, ..
            } => Some(*runner_request_id),
            Self::DirectAssignedUuid(_) => None,
        }
    }

    /// Returns the correlated queue `jobId` string when present.
    #[must_use]
    pub fn queue_job_id_string(&self) -> Option<String> {
        match self {
            Self::RequestId { queue_job_id, .. } => queue_job_id.clone(),
            Self::DirectAssignedUuid(uuid) => Some(uuid.to_string()),
        }
    }

    /// Safe static diagnostic category for this identity.
    #[must_use]
    pub const fn id_category(&self) -> &'static str {
        match self {
            Self::RequestId { .. } => "positive",
            Self::DirectAssignedUuid(_) => "zero_uuid",
        }
    }
}

/// Classification of a post-dispatch Scale Set queue message against the dispatched job identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CompletionIdentityMatch {
    /// Message belongs to the exact dispatched job under the same identity mode.
    SameJob,
    /// Message switches identity modes (positive vs zero+UUID) or carries negative/missing/malformed IDs.
    ConflictingIdentity(String),
    /// Message belongs to a distinct foreign job (including an unrelated zero-ID UUID).
    ForeignJob(String),
}

fn non_empty_trimmed(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Classifies a post-dispatch queue message (`JobAvailable`, `JobAssigned`, `JobStarted`,
/// `JobCompleted`) against `dispatched` using safe static diagnostics only (never echoing raw
/// upstream payloads or secrets).
#[must_use]
pub(crate) fn classify_completion_identity(
    dispatched: &QueueJobIdentity,
    message: &JobMessageBase,
) -> CompletionIdentityMatch {
    let msg_type = message_type_category(&message.message_type);
    let req_cat = runner_request_id_category(message.runner_request_id);
    let jid_cat = queue_job_id_category(&message.job_id);

    match dispatched {
        QueueJobIdentity::DirectAssignedUuid(expected_uuid) => {
            if message.runner_request_id < 0 {
                return CompletionIdentityMatch::ConflictingIdentity(format!(
                    "Scale Set {msg_type} has negative runnerRequestId (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
                ));
            }
            if message.runner_request_id > 0 {
                if parse_non_nil_queue_uuid(&message.job_id) == Some(*expected_uuid) {
                    return CompletionIdentityMatch::ConflictingIdentity(format!(
                        "Scale Set {msg_type} switched identity from direct zero_uuid to positive runnerRequestId (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
                    ));
                }
                return CompletionIdentityMatch::ForeignJob(format!(
                    "unexpected foreign {msg_type} arrived while observing direct zero_uuid job (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
                ));
            }
            match parse_non_nil_queue_uuid(&message.job_id) {
                Some(incoming) if incoming == *expected_uuid => CompletionIdentityMatch::SameJob,
                Some(_) => CompletionIdentityMatch::ForeignJob(format!(
                    "unexpected foreign zero-ID {msg_type} with distinct jobId UUID arrived while observing direct zero_uuid job (messageType={msg_type}, runnerRequestId=zero, jobId=valid_uuid)"
                )),
                None => CompletionIdentityMatch::ConflictingIdentity(format!(
                    "Scale Set {msg_type} with zero runnerRequestId lacks valid non-nil jobId UUID (messageType={msg_type}, runnerRequestId=zero, jobId={jid_cat})"
                )),
            }
        }
        QueueJobIdentity::RequestId {
            runner_request_id: expected_id,
            queue_job_id,
        } => {
            if message.runner_request_id < 0 {
                return CompletionIdentityMatch::ConflictingIdentity(format!(
                    "Scale Set {msg_type} has negative runnerRequestId (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
                ));
            }
            if message.runner_request_id == 0 {
                let same_queue_job = queue_job_id.as_deref().is_some_and(|expected_qid| {
                    !message.job_id.trim().is_empty()
                        && (message.job_id == expected_qid
                            || parse_non_nil_queue_uuid(&message.job_id)
                                .zip(parse_non_nil_queue_uuid(expected_qid))
                                .is_some_and(|(a, b)| a == b))
                });
                if same_queue_job {
                    return CompletionIdentityMatch::ConflictingIdentity(format!(
                        "Scale Set {msg_type} switched identity from positive runnerRequestId to zero (messageType={msg_type}, runnerRequestId=zero, jobId={jid_cat})"
                    ));
                }
                return CompletionIdentityMatch::ForeignJob(format!(
                    "unexpected foreign zero-ID {msg_type} arrived while observing positive runnerRequestId (messageType={msg_type}, runnerRequestId=zero, jobId={jid_cat})"
                ));
            }
            if message.runner_request_id == *expected_id {
                CompletionIdentityMatch::SameJob
            } else {
                CompletionIdentityMatch::ForeignJob(format!(
                    "unexpected foreign {msg_type} arrived while observing positive runnerRequestId (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
                ))
            }
        }
    }
}

/// Verifies a Scale Set `JobAvailable` / `JobAssigned` message against [`ApprovedJob`] and returns
/// its authoritative [`QueueJobIdentity`]. Fails closed on any field mismatch, negative ID, zero
/// `JobAvailable`, public zero ID, or private direct zero `JobAssigned` without a valid non-nil
/// `jobId` UUID.
pub fn verify_job_message(
    approved: &ApprovedJob,
    message: &JobMessageBase,
) -> Result<QueueJobIdentity, ScaleSetError> {
    let msg_type = message_type_category(&message.message_type);
    let req_cat = runner_request_id_category(message.runner_request_id);
    let jid_cat = queue_job_id_category(&message.job_id);

    if !matches!(
        message.message_type.as_str(),
        "JobAvailable" | "JobAssigned"
    ) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set job message has unsupported type for assignment correlation (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
        )));
    }

    let identity = if message.runner_request_id < 0 {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set job message has negative runnerRequestId (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
        )));
    } else if message.runner_request_id == 0 {
        if approved.scope != ScaleSetScope::PrivateRepository {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "Scale Set job message has non-positive runnerRequestId in public scope (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
            )));
        }
        if message.message_type != "JobAssigned" {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "Scale Set zero runnerRequestId is only permitted for private direct JobAssigned (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
            )));
        }
        verify_private_job_pins(approved)?;
        let Some(job_uuid) = parse_non_nil_queue_uuid(&message.job_id) else {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "Scale Set private direct JobAssigned with zero runnerRequestId requires a valid non-nil jobId UUID (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
            )));
        };
        QueueJobIdentity::DirectAssignedUuid(job_uuid)
    } else {
        QueueJobIdentity::RequestId {
            runner_request_id: message.runner_request_id,
            queue_job_id: non_empty_trimmed(&message.job_id),
        }
    };

    if !message
        .owner_name
        .eq_ignore_ascii_case(&approved.repository_owner)
        || !message
            .repository_name
            .eq_ignore_ascii_case(&approved.repository_name)
    {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set job repository {}/{} does not match approved {} (messageType={msg_type}, runnerRequestId={req_cat})",
            message.owner_name,
            message.repository_name,
            approved.repository_full_name()
        )));
    }
    if message.workflow_run_id != approved.run_id {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set workflowRunId {} does not match approved {} (messageType={msg_type}, runnerRequestId={req_cat})",
            message.workflow_run_id, approved.run_id
        )));
    }
    if !workflow_ref_matches(&message.job_workflow_ref, approved) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set jobWorkflowRef {:?} does not match approved {:?} (messageType={msg_type}, runnerRequestId={req_cat})",
            message.job_workflow_ref,
            approved.expected_workflow_ref()
        )));
    }
    if message.job_display_name != approved.job_name {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set jobDisplayName {:?} does not match approved {:?} (messageType={msg_type}, runnerRequestId={req_cat})",
            message.job_display_name, approved.job_name
        )));
    }
    if approved.scope == ScaleSetScope::PrivateRepository {
        verify_private_job_pins(approved)?;
        if message.event_name != PRIVATE_PROOF_EVENT {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "Scale Set job eventName {:?} does not match pinned {PRIVATE_PROOF_EVENT:?} (messageType={msg_type}, runnerRequestId={req_cat})",
                message.event_name
            )));
        }
        if message.job_id.trim().is_empty() {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "Scale Set job message missing queue jobId (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
            )));
        }
        if message.request_labels.len() != 1
            || message.request_labels[0] != approved.scale_set_label
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "Scale Set job requestLabels {:?} must contain only the sole pinned label {:?} (messageType={msg_type}, runnerRequestId={req_cat})",
                message.request_labels, approved.scale_set_label
            )));
        }
    } else if !message
        .request_labels
        .iter()
        .any(|label| label == &approved.scale_set_label)
    {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "Scale Set job requestLabels do not include this proof's unique Scale Set label (messageType={msg_type}, runnerRequestId={req_cat})"
        )));
    }
    Ok(identity)
}

fn verify_private_job_pins(approved: &ApprovedJob) -> Result<(), ScaleSetError> {
    if approved.workflow_path != PRIVATE_PROOF_WORKFLOW_PATH
        || approved.git_ref != PRIVATE_PROOF_GIT_REF
        || !approved
            .head_sha
            .eq_ignore_ascii_case(PRIVATE_PROOF_HEAD_SHA)
        || approved.job_name != PRIVATE_PROOF_JOB_NAME
        || approved.scale_set_label != PRIVATE_PROOF_SCALE_SET_NAME
        || approved.run_attempt != PRIVATE_PROOF_RUN_ATTEMPT
        || approved.job_id.is_none_or(|id| id <= 0)
    {
        return Err(ScaleSetError::CorrelationMismatch(
            "approved private job tuple does not match pinned workflow/ref/SHA/job/label/attempt"
                .into(),
        ));
    }
    Ok(())
}

/// Verifies a `JobStarted` Scale Set message against the dispatched [`QueueJobIdentity`] and
/// runner identity. Enforces strict runner, queue job ID/UUID, repository, workflow, and event
/// checks in private scope while keeping existing public behavior intact.
pub fn verify_job_started(
    approved: &ApprovedJob,
    dispatched: &QueueJobIdentity,
    expected_runner_id: i64,
    expected_runner_name: &str,
    message: &JobMessageBase,
) -> Result<(), ScaleSetError> {
    let msg_type = message_type_category(&message.message_type);
    let req_cat = runner_request_id_category(message.runner_request_id);
    let jid_cat = queue_job_id_category(&message.job_id);

    if message.message_type != "JobStarted" {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "expected JobStarted message (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
        )));
    }
    match classify_completion_identity(dispatched, message) {
        CompletionIdentityMatch::SameJob => {}
        CompletionIdentityMatch::ConflictingIdentity(msg) => {
            return Err(ScaleSetError::CorrelationMismatch(msg));
        }
        CompletionIdentityMatch::ForeignJob(msg) => {
            return Err(ScaleSetError::UnexpectedJob(msg));
        }
    }

    if approved.scope == ScaleSetScope::PrivateRepository {
        verify_private_lifecycle_fields(
            approved,
            dispatched,
            expected_runner_id,
            expected_runner_name,
            message,
            "JobStarted",
        )?;
    } else {
        if let Some(runner_id) = message.runner_id
            && runner_id != expected_runner_id
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobStarted runnerId {runner_id} does not match dispatched runner {expected_runner_id}"
            )));
        }
        if let Some(runner_name) = message.runner_name.as_deref()
            && !runner_name.is_empty()
            && runner_name != expected_runner_name
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobStarted runnerName {runner_name:?} does not match dispatched runner {expected_runner_name:?}"
            )));
        }
        if let QueueJobIdentity::RequestId {
            queue_job_id: Some(expected_qid),
            ..
        } = dispatched
            && !message.job_id.trim().is_empty()
            && message.job_id != *expected_qid
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobStarted jobId {:?} does not match dispatched queue jobId {expected_qid:?}",
                message.job_id
            )));
        }
    }

    Ok(())
}

/// Verifies an authoritative `JobCompleted` Scale Set message for our dispatched
/// [`QueueJobIdentity`] and runner identity.
///
/// Runner exit `0` alone never certifies GitHub job success: the completion event MUST match the
/// dispatched identity (positive `runnerRequestId` or private direct `0 + UUID`), runner/job/
/// repository identity fields, and carry an explicit `"succeeded"` conclusion. Missing conclusion,
/// non-successful conclusion, or identity mismatch all fail closed.
pub fn verify_job_completed(
    approved: &ApprovedJob,
    dispatched: &QueueJobIdentity,
    expected_runner_id: i64,
    expected_runner_name: &str,
    message: &JobMessageBase,
) -> Result<String, ScaleSetError> {
    let msg_type = message_type_category(&message.message_type);
    let req_cat = runner_request_id_category(message.runner_request_id);
    let jid_cat = queue_job_id_category(&message.job_id);

    if message.message_type != "JobCompleted" {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "expected JobCompleted message (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
        )));
    }
    match classify_completion_identity(dispatched, message) {
        CompletionIdentityMatch::SameJob => {}
        CompletionIdentityMatch::ConflictingIdentity(msg) => {
            return Err(ScaleSetError::CorrelationMismatch(msg));
        }
        CompletionIdentityMatch::ForeignJob(msg) => {
            return Err(ScaleSetError::UnexpectedJob(msg));
        }
    }

    if approved.scope == ScaleSetScope::PrivateRepository {
        verify_private_lifecycle_fields(
            approved,
            dispatched,
            expected_runner_id,
            expected_runner_name,
            message,
            "JobCompleted",
        )?;
    } else {
        let QueueJobIdentity::RequestId {
            queue_job_id: dispatched_queue_job_id,
            ..
        } = dispatched
        else {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "direct zero_uuid identity is not permitted in public scope (messageType={msg_type}, runnerRequestId={req_cat}, jobId={jid_cat})"
            )));
        };
        if let Some(runner_id) = message.runner_id
            && runner_id != expected_runner_id
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted runnerId {runner_id} does not match dispatched runner {expected_runner_id}"
            )));
        }
        if let Some(runner_name) = message.runner_name.as_deref()
            && !runner_name.is_empty()
            && runner_name != expected_runner_name
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted runnerName {runner_name:?} does not match dispatched runner {expected_runner_name:?}"
            )));
        }
        if let Some(expected_queue_job_id) = dispatched_queue_job_id.as_deref()
            && !message.job_id.is_empty()
            && message.job_id != expected_queue_job_id
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted jobId {:?} does not match dispatched queue jobId {:?}",
                message.job_id, expected_queue_job_id
            )));
        }
        if message.workflow_run_id != 0 && message.workflow_run_id != approved.run_id {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted workflowRunId {} does not match approved {}",
                message.workflow_run_id, approved.run_id
            )));
        }
        if !message.owner_name.is_empty()
            && !message
                .owner_name
                .eq_ignore_ascii_case(&approved.repository_owner)
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted ownerName {:?} does not match approved {:?}",
                message.owner_name, approved.repository_owner
            )));
        }
        if !message.repository_name.is_empty()
            && !message
                .repository_name
                .eq_ignore_ascii_case(&approved.repository_name)
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted repositoryName {:?} does not match approved {:?}",
                message.repository_name, approved.repository_name
            )));
        }
        if !message.job_display_name.is_empty() && message.job_display_name != approved.job_name {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted jobDisplayName {:?} does not match approved {:?}",
                message.job_display_name, approved.job_name
            )));
        }
        if !message.job_workflow_ref.is_empty()
            && !workflow_ref_matches(&message.job_workflow_ref, approved)
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "JobCompleted jobWorkflowRef {:?} does not match approved {:?}",
                message.job_workflow_ref,
                approved.expected_workflow_ref()
            )));
        }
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

fn verify_private_lifecycle_fields(
    approved: &ApprovedJob,
    dispatched: &QueueJobIdentity,
    expected_runner_id: i64,
    expected_runner_name: &str,
    message: &JobMessageBase,
    event_label: &'static str,
) -> Result<(), ScaleSetError> {
    let req_cat = runner_request_id_category(message.runner_request_id);
    let jid_cat = queue_job_id_category(&message.job_id);

    verify_private_job_pins(approved)?;
    if message.runner_id != Some(expected_runner_id) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "{event_label} runnerId {:?} does not match dispatched runner {expected_runner_id} (messageType={event_label}, runnerRequestId={req_cat})",
            message.runner_id
        )));
    }
    if message.runner_name.as_deref() != Some(expected_runner_name) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "{event_label} runnerName {:?} does not match dispatched runner {expected_runner_name:?} (messageType={event_label}, runnerRequestId={req_cat})",
            message.runner_name
        )));
    }
    match dispatched {
        QueueJobIdentity::DirectAssignedUuid(expected_uuid) => {
            if message.runner_request_id != 0
                || parse_non_nil_queue_uuid(&message.job_id) != Some(*expected_uuid)
            {
                return Err(ScaleSetError::CorrelationMismatch(format!(
                    "{event_label} direct zero_uuid identity mismatch (messageType={event_label}, runnerRequestId={req_cat}, jobId={jid_cat})"
                )));
            }
        }
        QueueJobIdentity::RequestId { queue_job_id, .. } => {
            let Some(expected_queue_job_id) =
                queue_job_id.as_deref().filter(|s| !s.trim().is_empty())
            else {
                return Err(ScaleSetError::CorrelationMismatch(format!(
                    "missing dispatched queue jobId for private {event_label} verification"
                )));
            };
            if message.job_id.trim().is_empty() || message.job_id != expected_queue_job_id {
                return Err(ScaleSetError::CorrelationMismatch(format!(
                    "{event_label} jobId mismatch (messageType={event_label}, runnerRequestId={req_cat}, jobId={jid_cat})"
                )));
            }
        }
    }
    if message.workflow_run_id != approved.run_id {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "{event_label} workflowRunId {} does not match approved {} (messageType={event_label}, runnerRequestId={req_cat})",
            message.workflow_run_id, approved.run_id
        )));
    }
    if !message
        .owner_name
        .eq_ignore_ascii_case(&approved.repository_owner)
        || !message
            .repository_name
            .eq_ignore_ascii_case(&approved.repository_name)
    {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "{event_label} repository {}/{} does not match approved {} (messageType={event_label}, runnerRequestId={req_cat})",
            message.owner_name,
            message.repository_name,
            approved.repository_full_name()
        )));
    }
    if message.job_display_name != approved.job_name {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "{event_label} jobDisplayName {:?} does not match approved {:?} (messageType={event_label}, runnerRequestId={req_cat})",
            message.job_display_name, approved.job_name
        )));
    }
    if !workflow_ref_matches(&message.job_workflow_ref, approved) {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "{event_label} jobWorkflowRef {:?} does not match approved {:?} (messageType={event_label}, runnerRequestId={req_cat})",
            message.job_workflow_ref,
            approved.expected_workflow_ref()
        )));
    }
    if message.event_name != PRIVATE_PROOF_EVENT {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "{event_label} eventName {:?} does not match pinned {PRIVATE_PROOF_EVENT:?} (messageType={event_label}, runnerRequestId={req_cat})",
            message.event_name
        )));
    }
    Ok(())
}

fn workflow_ref_matches(actual: &str, approved: &ApprovedJob) -> bool {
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
    owner.eq_ignore_ascii_case(&approved.repository_owner)
        && repo.eq_ignore_ascii_case(&approved.repository_name)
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

/// Correlates the approved synthetic job against GitHub's Actions REST API using a strictly
/// repo-scoped `actions: read` token. Fails closed on any mismatch, redirect, or ambiguity.
pub async fn verify_github_run_and_job(
    api: &str,
    actions_read_token: &RedactedSecret,
    approved: &ApprovedJob,
) -> Result<VerifiedJob, ScaleSetError> {
    if approved.scope == ScaleSetScope::PrivateRepository {
        verify_private_job_pins(approved)?;
    }
    let repo_path = format!(
        "/repos/{}/{}",
        approved.repository_owner, approved.repository_name
    );
    let attempt_path = format!(
        "{repo_path}/actions/runs/{}/attempts/{}",
        approved.run_id, approved.run_attempt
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
    verify_run_attempt(approved, &run)?;

    let page = fetch_workflow_jobs_page(api, actions_read_token, &attempt_path).await?;
    select_single_job(approved, &page)
}

/// Verifies authoritative job completion in GitHub's Actions REST API for a private repository
/// proof (`status == "completed"`, `conclusion == "success"`, exact single job, runner ID/name,
/// SHA, sole label, and run/attempt). Polls bounded until `deadline` to absorb brief eventual
/// consistency between the Actions message queue and GitHub REST API.
pub async fn verify_github_job_completed(
    api: &str,
    actions_read_token: &RedactedSecret,
    approved: &ApprovedJob,
    expected_job_id: i64,
    expected_runner_id: i64,
    expected_runner_name: &str,
    deadline: Instant,
) -> Result<(), ScaleSetError> {
    verify_private_job_pins(approved)?;
    let attempt_path = format!(
        "/repos/{}/{}/actions/runs/{}/attempts/{}",
        approved.repository_owner, approved.repository_name, approved.run_id, approved.run_attempt
    );
    loop {
        let page = fetch_workflow_jobs_page(api, actions_read_token, &attempt_path).await?;
        match check_private_rest_job_completed(
            approved,
            &page,
            expected_job_id,
            expected_runner_id,
            expected_runner_name,
        )? {
            RestJobCompletion::Succeeded => return Ok(()),
            RestJobCompletion::Pending => {}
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

enum RestJobCompletion {
    Pending,
    Succeeded,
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

fn verify_run_attempt(
    approved: &ApprovedJob,
    run: &WorkflowRunAttempt,
) -> Result<(), ScaleSetError> {
    if run.id != approved.run_id || run.run_attempt != approved.run_attempt {
        return Err(ScaleSetError::CorrelationMismatch(
            "GitHub workflow run ID or attempt does not match approved tuple".into(),
        ));
    }
    if run.repository.id != approved.repository_id
        || !run
            .repository
            .full_name
            .eq_ignore_ascii_case(&approved.repository_full_name())
    {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow run repository {} ({}) does not match approved {} ({})",
            run.repository.full_name,
            run.repository.id,
            approved.repository_full_name(),
            approved.repository_id
        )));
    }
    let Some(head_repo) = &run.head_repository else {
        return Err(ScaleSetError::CorrelationMismatch(
            "workflow run missing head_repository identity".into(),
        ));
    };
    if head_repo.id != approved.repository_id
        || !head_repo
            .full_name
            .eq_ignore_ascii_case(&approved.repository_full_name())
    {
        return Err(ScaleSetError::CorrelationMismatch(
            "workflow run head_repository does not match approved repository (refusing fork)"
                .into(),
        ));
    }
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

    if approved.scope == ScaleSetScope::PrivateRepository {
        verify_private_job_pins(approved)?;
        if run.event.as_deref() != Some(PRIVATE_PROOF_EVENT) {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "workflow run event {:?} does not match pinned {PRIVATE_PROOF_EVENT:?}",
                run.event
            )));
        }
        let Some(pinned_actor) = configured_private_proof_actor() else {
            return Err(ScaleSetError::NotAuthorized(
                "private repository proof actor is not configured (set ORBIT_PRIVATE_PROOF_ACTOR)"
                    .into(),
            ));
        };
        let actor_ok = run
            .actor
            .as_ref()
            .and_then(|a| a.login.as_deref())
            .is_some_and(|login| login.eq_ignore_ascii_case(&pinned_actor));
        if !actor_ok {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "workflow run actor does not match pinned actor {pinned_actor:?}"
            )));
        }
        if let Some(triggering) = &run.triggering_actor
            && !triggering
                .login
                .as_deref()
                .is_some_and(|login| login.eq_ignore_ascii_case(&pinned_actor))
        {
            return Err(ScaleSetError::CorrelationMismatch(format!(
                "workflow run triggering_actor does not match pinned actor {pinned_actor:?}"
            )));
        }
        verify_private_run_repository(&run.repository, "repository")?;
        verify_private_run_repository(head_repo, "head_repository")?;
    }
    Ok(())
}

fn verify_private_run_repository(repo: &RunRepository, field: &str) -> Result<(), ScaleSetError> {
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
    if owner.id != Some(PRIVATE_PROOF_ORGANIZATION_ID)
        || !owner
            .login
            .as_deref()
            .is_some_and(|login| login.eq_ignore_ascii_case(PRIVATE_PROOF_ORGANIZATION))
    {
        return Err(ScaleSetError::CorrelationMismatch(format!(
            "workflow run {field} owner does not match pinned organization identity"
        )));
    }
    Ok(())
}

fn select_single_job(
    approved: &ApprovedJob,
    page: &WorkflowJobsPage,
) -> Result<VerifiedJob, ScaleSetError> {
    if approved.scope == ScaleSetScope::PrivateRepository {
        verify_private_job_pins(approved)?;
        if page.total_count != 1 || page.jobs.len() != 1 {
            return Err(ScaleSetError::AmbiguousJob(format!(
                "private proof workflow run attempt must contain exactly 1 job (got total_count={}, jobs={})",
                page.total_count,
                page.jobs.len()
            )));
        }
    }
    let matches: Vec<&WorkflowJob> = page
        .jobs
        .iter()
        .filter(|job| {
            job.name == approved.job_name && approved.job_id.is_none_or(|wanted| job.id == wanted)
        })
        .collect();
    match matches.as_slice() {
        [] => Err(ScaleSetError::CorrelationMismatch(
            "no job in the approved workflow run attempt matched the approved job selector".into(),
        )),
        [job] => {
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
            if approved.scope == ScaleSetScope::PrivateRepository {
                if job.labels.len() != 1 || job.labels[0] != approved.scale_set_label {
                    return Err(ScaleSetError::CorrelationMismatch(format!(
                        "matched private workflow job labels {:?} must contain only the sole pinned label {:?}",
                        job.labels, approved.scale_set_label
                    )));
                }
            } else if !job
                .labels
                .iter()
                .any(|label| label == &approved.scale_set_label)
            {
                return Err(ScaleSetError::CorrelationMismatch(
                    "matched workflow job labels do not target this proof's unique Scale Set"
                        .into(),
                ));
            }
            Ok(VerifiedJob {
                job_id: job.id,
                job_name: job.name.clone(),
            })
        }
        _ => Err(ScaleSetError::AmbiguousJob(format!(
            "{} jobs matched selector {:?}; failing closed on ambiguity",
            matches.len(),
            approved.job_name
        ))),
    }
}

fn check_private_rest_job_completed(
    approved: &ApprovedJob,
    page: &WorkflowJobsPage,
    expected_job_id: i64,
    expected_runner_id: i64,
    expected_runner_name: &str,
) -> Result<RestJobCompletion, ScaleSetError> {
    if page.total_count != 1 || page.jobs.len() != 1 {
        return Err(ScaleSetError::AmbiguousJob(format!(
            "private proof workflow run attempt must contain exactly 1 job on completion (got total_count={}, jobs={})",
            page.total_count,
            page.jobs.len()
        )));
    }
    let job = &page.jobs[0];
    if job.id != expected_job_id
        || job.run_id != approved.run_id
        || job.run_attempt != approved.run_attempt
        || !job.head_sha.eq_ignore_ascii_case(&approved.head_sha)
        || job.name != approved.job_name
        || job.labels.len() != 1
        || job.labels[0] != approved.scale_set_label
    {
        return Err(ScaleSetError::CorrelationMismatch(
            "REST workflow job identity diverged during completion verification".into(),
        ));
    }
    match job.status.as_str() {
        "queued" | "in_progress" => Ok(RestJobCompletion::Pending),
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
                        "GitHub REST completed job omitted a conclusion".into(),
                    )
                })?;
            if !conclusion.eq_ignore_ascii_case("success") {
                return Err(ScaleSetError::JobNotSucceeded(format!(
                    "GitHub REST workflow job reported non-successful conclusion {conclusion:?}"
                )));
            }
            Ok(RestJobCompletion::Succeeded)
        }
        other => Err(ScaleSetError::CompletionUnverified(format!(
            "GitHub REST workflow job reported unexpected status {other:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use orbit_proto::scaleset::{
        APPROVED_INSTALLATION_ID, APPROVED_ORGANIZATION, APPROVED_REPOSITORY_ID,
    };

    use super::*;

    fn approved() -> ApprovedJob {
        ApprovedJob {
            scope: ScaleSetScope::PublicOrganization,
            organization: APPROVED_ORGANIZATION.into(),
            installation_id: APPROVED_INSTALLATION_ID,
            repository_owner: "hardimpactdev".into(),
            repository_name: "orbit".into(),
            repository_id: APPROVED_REPOSITORY_ID,
            workflow_path: ".github/workflows/ci-scaleset-proof.yml".into(),
            git_ref: "refs/heads/ci-scaleset-sabre".into(),
            head_sha: "9f633bb01234567890abcdef1234567890abcdef".into(),
            run_id: 777_001,
            run_attempt: 1,
            job_name: "synthetic-proof-job".into(),
            job_id: Some(888_001),
            scale_set_label: "orbit-ci-proof-abc".into(),
        }
    }

    fn private_approved() -> ApprovedJob {
        ApprovedJob {
            scope: ScaleSetScope::PrivateRepository,
            organization: PRIVATE_PROOF_ORGANIZATION.into(),
            installation_id: super::super::PRIVATE_PROOF_INSTALLATION_ID,
            repository_owner: PRIVATE_PROOF_ORGANIZATION.into(),
            repository_name: super::super::PRIVATE_PROOF_REPOSITORY_NAME.into(),
            repository_id: super::super::PRIVATE_PROOF_REPOSITORY_ID,
            workflow_path: PRIVATE_PROOF_WORKFLOW_PATH.into(),
            git_ref: PRIVATE_PROOF_GIT_REF.into(),
            head_sha: PRIVATE_PROOF_HEAD_SHA.into(),
            run_id: 777_001,
            run_attempt: PRIVATE_PROOF_RUN_ATTEMPT,
            job_name: PRIVATE_PROOF_JOB_NAME.into(),
            job_id: Some(888_001),
            scale_set_label: PRIVATE_PROOF_SCALE_SET_NAME.into(),
        }
    }

    fn good_msg() -> JobMessageBase {
        JobMessageBase {
            message_type: "JobAvailable".into(),
            runner_request_id: 501,
            repository_name: "orbit".into(),
            owner_name: "hardimpactdev".into(),
            job_id: "job-guid-1".into(),
            job_display_name: "synthetic-proof-job".into(),
            workflow_run_id: 777_001,
            job_workflow_ref:
                "hardimpactdev/orbit/.github/workflows/ci-scaleset-proof.yml@refs/heads/ci-scaleset-sabre"
                    .into(),
            event_name: "workflow_dispatch".into(),
            request_labels: vec!["orbit-ci-proof-abc".into()],
            runner_id: None,
            runner_name: None,
            result: None,
            acquire_job_url: None,
        }
    }

    #[test]
    fn message_correlation_rejects_any_mismatched_field() {
        let a = approved();
        assert!(verify_job_message(&a, &good_msg()).is_ok());

        let mut wrong_repo = good_msg();
        wrong_repo.repository_name = "other".into();
        assert!(matches!(
            verify_job_message(&a, &wrong_repo),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        let mut wrong_run = good_msg();
        wrong_run.workflow_run_id = 777_002;
        assert!(matches!(
            verify_job_message(&a, &wrong_run),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        let mut wrong_ref = good_msg();
        wrong_ref.job_workflow_ref =
            "hardimpactdev/orbit/.github/workflows/ci-scaleset-proof.yml@refs/heads/main".into();
        assert!(matches!(
            verify_job_message(&a, &wrong_ref),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        let mut wrong_wf = good_msg();
        wrong_wf.job_workflow_ref =
            "hardimpactdev/orbit/.github/workflows/other.yml@refs/heads/ci-scaleset-sabre".into();
        assert!(matches!(
            verify_job_message(&a, &wrong_wf),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        let mut wrong_job = good_msg();
        wrong_job.job_display_name = "other-job".into();
        assert!(matches!(
            verify_job_message(&a, &wrong_job),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        let mut wrong_label = good_msg();
        wrong_label.request_labels = vec!["different-label".into()];
        assert!(matches!(
            verify_job_message(&a, &wrong_label),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));
    }

    #[test]
    fn rest_job_selection_fails_closed_on_ambiguity_or_fork_or_wrong_repo_id() {
        let mut a = approved();
        a.job_id = None;
        let mk_job = |id: i64| WorkflowJob {
            id,
            run_id: a.run_id,
            run_attempt: a.run_attempt,
            head_sha: a.head_sha.clone(),
            name: a.job_name.clone(),
            status: "queued".into(),
            conclusion: None,
            runner_id: None,
            runner_name: None,
            labels: vec![a.scale_set_label.clone()],
        };
        let one_page = WorkflowJobsPage {
            total_count: 1,
            jobs: vec![mk_job(10)],
        };
        assert_eq!(select_single_job(&a, &one_page).unwrap().job_id, 10);
        let two_page = WorkflowJobsPage {
            total_count: 2,
            jobs: vec![mk_job(10), mk_job(11)],
        };
        assert!(matches!(
            select_single_job(&a, &two_page),
            Err(ScaleSetError::AmbiguousJob(_))
        ));

        let good_run = WorkflowRunAttempt {
            id: a.run_id,
            run_attempt: a.run_attempt,
            event: None,
            actor: None,
            triggering_actor: None,
            path: a.workflow_path.clone(),
            head_branch: Some("ci-scaleset-sabre".into()),
            head_sha: a.head_sha.clone(),
            repository: RunRepository {
                id: APPROVED_REPOSITORY_ID,
                full_name: "hardimpactdev/orbit".into(),
                private: None,
                visibility: None,
                owner: None,
            },
            head_repository: Some(RunRepository {
                id: APPROVED_REPOSITORY_ID,
                full_name: "hardimpactdev/orbit".into(),
                private: None,
                visibility: None,
                owner: None,
            }),
        };
        assert!(verify_run_attempt(&a, &good_run).is_ok());

        let fork_run = WorkflowRunAttempt {
            head_repository: Some(RunRepository {
                id: 999_999,
                full_name: "attacker/orbit".into(),
                private: None,
                visibility: None,
                owner: None,
            }),
            ..good_run
        };
        assert!(matches!(
            verify_run_attempt(&a, &fork_run),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));
    }

    #[test]
    fn private_correlation_enforces_sole_label_event_actor_single_job_and_queue_identity() {
        let a = private_approved();
        let good_private_msg = || JobMessageBase {
            message_type: "JobAvailable".into(),
            runner_request_id: 601,
            repository_name: super::super::PRIVATE_PROOF_REPOSITORY_NAME.into(),
            owner_name: PRIVATE_PROOF_ORGANIZATION.into(),
            job_id: "queue-job-guid-1".into(),
            job_display_name: PRIVATE_PROOF_JOB_NAME.into(),
            workflow_run_id: a.run_id,
            job_workflow_ref: a.expected_workflow_ref(),
            event_name: PRIVATE_PROOF_EVENT.into(),
            request_labels: vec![PRIVATE_PROOF_SCALE_SET_NAME.into()],
            runner_id: None,
            runner_name: None,
            result: None,
            acquire_job_url: None,
        };
        assert!(verify_job_message(&a, &good_private_msg()).is_ok());

        // Non-sole labels rejected for private scope.
        let mut extra_label = good_private_msg();
        extra_label.request_labels.push("self-hosted".into());
        assert!(matches!(
            verify_job_message(&a, &extra_label),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        // Non-workflow_dispatch event rejected.
        let mut push_event = good_private_msg();
        push_event.event_name = "push".into();
        assert!(matches!(
            verify_job_message(&a, &push_event),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        // Missing queue jobId rejected.
        let mut missing_qid = good_private_msg();
        missing_qid.job_id.clear();
        assert!(matches!(
            verify_job_message(&a, &missing_qid),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        // Wrong or unconfigured actor rejected on REST workflow run attempt.
        let test_actor = "ci-operator";
        let good_private_run = || WorkflowRunAttempt {
            id: a.run_id,
            run_attempt: 1,
            event: Some(PRIVATE_PROOF_EVENT.into()),
            actor: Some(RunActor {
                login: Some(test_actor.into()),
            }),
            triggering_actor: Some(RunActor {
                login: Some(test_actor.into()),
            }),
            path: PRIVATE_PROOF_WORKFLOW_PATH.into(),
            head_branch: Some("main".into()),
            head_sha: PRIVATE_PROOF_HEAD_SHA.into(),
            repository: RunRepository {
                id: a.repository_id,
                full_name: a.repository_full_name(),
                private: Some(true),
                visibility: Some("private".into()),
                owner: Some(RunRepositoryOwner {
                    id: Some(PRIVATE_PROOF_ORGANIZATION_ID),
                    login: Some(PRIVATE_PROOF_ORGANIZATION.into()),
                }),
            },
            head_repository: Some(RunRepository {
                id: a.repository_id,
                full_name: a.repository_full_name(),
                private: Some(true),
                visibility: Some("private".into()),
                owner: Some(RunRepositoryOwner {
                    id: Some(PRIVATE_PROOF_ORGANIZATION_ID),
                    login: Some(PRIVATE_PROOF_ORGANIZATION.into()),
                }),
            }),
        };
        crate::github::scaleset::with_test_private_proof_actor(None, || {
            assert!(matches!(
                verify_run_attempt(&a, &good_private_run()),
                Err(ScaleSetError::NotAuthorized(_))
            ));
        });
        crate::github::scaleset::with_test_private_proof_actor(Some(test_actor), || {
            assert!(verify_run_attempt(&a, &good_private_run()).is_ok());

            let mut wrong_actor = good_private_run();
            wrong_actor.actor = Some(RunActor {
                login: Some("other-writer".into()),
            });
            assert!(matches!(
                verify_run_attempt(&a, &wrong_actor),
                Err(ScaleSetError::CorrelationMismatch(_))
            ));

            let mut public_repo = good_private_run();
            public_repo.repository.private = Some(false);
            assert!(matches!(
                verify_run_attempt(&a, &public_repo),
                Err(ScaleSetError::NotAuthorized(_))
            ));
        });

        // Multi-job workflow run attempt rejected even when only one job matches name/id.
        let matching_job = WorkflowJob {
            id: 888_001,
            run_id: a.run_id,
            run_attempt: 1,
            head_sha: PRIVATE_PROOF_HEAD_SHA.into(),
            name: PRIVATE_PROOF_JOB_NAME.into(),
            status: "queued".into(),
            conclusion: None,
            runner_id: None,
            runner_name: None,
            labels: vec![PRIVATE_PROOF_SCALE_SET_NAME.into()],
        };
        let extra_job = WorkflowJob {
            id: 888_002,
            name: "other-job".into(),
            ..matching_job.clone()
        };
        assert!(matches!(
            select_single_job(
                &a,
                &WorkflowJobsPage {
                    total_count: 2,
                    jobs: vec![matching_job.clone(), extra_job],
                }
            ),
            Err(ScaleSetError::AmbiguousJob(_))
        ));

        // Strict private JobCompleted requires matching queue jobId + runnerId + runnerName.
        let dispatched_positive = QueueJobIdentity::RequestId {
            runner_request_id: 601,
            queue_job_id: Some("queue-job-guid-1".into()),
        };
        let mut completed = good_private_msg();
        completed.message_type = "JobCompleted".into();
        completed.runner_id = Some(500);
        completed.runner_name = Some("orbit-ci-runner-abc".into());
        completed.result = Some("succeeded".into());
        assert!(
            verify_job_completed(
                &a,
                &dispatched_positive,
                500,
                "orbit-ci-runner-abc",
                &completed
            )
            .is_ok()
        );
        let mut wrong_qid = completed.clone();
        wrong_qid.job_id = "different-guid".into();
        assert!(matches!(
            verify_job_completed(
                &a,
                &dispatched_positive,
                500,
                "orbit-ci-runner-abc",
                &wrong_qid
            ),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));
    }

    #[test]
    fn direct_zero_runner_request_id_allowed_only_for_pinned_private_job_assigned_with_non_nil_uuid()
     {
        let public = approved();
        let private = private_approved();
        let valid_uuid = "0b6f1c2e-6a1d-5c3e-9f4a-2d7e8b1c3a5f";
        let foreign_uuid = "99999999-8888-4777-8666-555555555555";

        let private_direct = || JobMessageBase {
            message_type: "JobAssigned".into(),
            runner_request_id: 0,
            repository_name: super::super::PRIVATE_PROOF_REPOSITORY_NAME.into(),
            owner_name: PRIVATE_PROOF_ORGANIZATION.into(),
            job_id: valid_uuid.into(),
            job_display_name: PRIVATE_PROOF_JOB_NAME.into(),
            workflow_run_id: private.run_id,
            job_workflow_ref: private.expected_workflow_ref(),
            event_name: PRIVATE_PROOF_EVENT.into(),
            request_labels: vec![PRIVATE_PROOF_SCALE_SET_NAME.into()],
            runner_id: None,
            runner_name: None,
            result: None,
            acquire_job_url: None,
        };

        let expected_uuid = Uuid::parse_str(valid_uuid).unwrap();
        let identity = verify_job_message(&private, &private_direct())
            .expect("pinned private direct JobAssigned 0+UUID must pass");
        assert_eq!(
            identity,
            QueueJobIdentity::DirectAssignedUuid(expected_uuid)
        );
        assert_eq!(identity.positive_request_id(), None);

        // Public scope must NEVER accept zero JobAssigned, even with a valid UUID.
        let mut public_zero = good_msg();
        public_zero.message_type = "JobAssigned".into();
        public_zero.runner_request_id = 0;
        public_zero.job_id = valid_uuid.into();
        assert!(matches!(
            verify_job_message(&public, &public_zero),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        // Zero JobAvailable is ALWAYS rejected (even in private scope with valid UUID).
        let mut zero_available = private_direct();
        zero_available.message_type = "JobAvailable".into();
        assert!(matches!(
            verify_job_message(&private, &zero_available),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        // Negative runnerRequestId is ALWAYS rejected.
        let mut negative_assigned = private_direct();
        negative_assigned.runner_request_id = -1;
        assert!(matches!(
            verify_job_message(&private, &negative_assigned),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        // Missing, nil, malformed, or non-UUID jobId rejected on zero JobAssigned.
        for bad_jid in [
            "",
            "   ",
            "00000000-0000-0000-0000-000000000000",
            "not-a-uuid",
            "0b6f1c2e6a1d5c3e9f4a2d7e8b1c3a5f",
            " 0b6f1c2e-6a1d-5c3e-9f4a-2d7e8b1c3a5f ",
        ] {
            let mut bad = private_direct();
            bad.job_id = bad_jid.into();
            assert!(
                matches!(
                    verify_job_message(&private, &bad),
                    Err(ScaleSetError::CorrelationMismatch(_))
                ),
                "bad jobId {bad_jid:?} must be rejected"
            );
        }

        // Start & completion use UUID identity; foreign zero UUID and switched positive ID fail closed.
        let mut started = private_direct();
        started.message_type = "JobStarted".into();
        started.runner_id = Some(500);
        started.runner_name = Some("orbit-ci-runner-abc".into());
        assert!(
            verify_job_started(&private, &identity, 500, "orbit-ci-runner-abc", &started).is_ok()
        );

        let mut completed = started.clone();
        completed.message_type = "JobCompleted".into();
        completed.result = Some("succeeded".into());
        assert_eq!(
            verify_job_completed(&private, &identity, 500, "orbit-ci-runner-abc", &completed)
                .unwrap(),
            "succeeded"
        );

        let mut foreign_zero_completed = completed.clone();
        foreign_zero_completed.job_id = foreign_uuid.into();
        assert!(matches!(
            classify_completion_identity(&identity, &foreign_zero_completed),
            CompletionIdentityMatch::ForeignJob(_)
        ));
        assert!(matches!(
            verify_job_completed(
                &private,
                &identity,
                500,
                "orbit-ci-runner-abc",
                &foreign_zero_completed
            ),
            Err(ScaleSetError::UnexpectedJob(_))
        ));

        let mut switched_positive = completed.clone();
        switched_positive.runner_request_id = 501;
        assert!(matches!(
            classify_completion_identity(&identity, &switched_positive),
            CompletionIdentityMatch::ConflictingIdentity(_)
        ));
        assert!(matches!(
            verify_job_completed(
                &private,
                &identity,
                500,
                "orbit-ci-runner-abc",
                &switched_positive
            ),
            Err(ScaleSetError::CorrelationMismatch(_))
        ));

        // Reverse switch: dispatched positive ID receiving zero with same queue jobId -> ConflictingIdentity.
        let positive_dispatched = QueueJobIdentity::RequestId {
            runner_request_id: 501,
            queue_job_id: Some(valid_uuid.into()),
        };
        assert!(matches!(
            classify_completion_identity(&positive_dispatched, &completed),
            CompletionIdentityMatch::ConflictingIdentity(_)
        ));
    }
}
