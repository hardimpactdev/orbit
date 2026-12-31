//! UniFFI Swift/iOS bridge over the GPUI-free `conn-client`, `conn-orbit`, `conn-state`, and
//! `conn-theme` core.
//!
//! Hand-written code in this crate stays free of `unsafe`; only the UniFFI proc-macro
//! scaffolding generates FFI boundary code.

mod agent_links;
pub use agent_links::{
    FfiAgentLinkCaptureIssue, FfiAgentLinkConversation, FfiAgentLinkDisposition, FfiAgentLinkError,
    FfiAgentLinkHistory, FfiAgentLinkHistoryReason, FfiAgentLinkHistoryState, FfiAgentLinkMessage,
    FfiAgentLinkMessageKind, FfiAgentLinkRevocation, FfiAgentLinkRevocationReason,
    FfiAgentLinkRole, FfiAgentLinkTarget, FfiAgentLinkTranscript, FfiLiveAgentLink,
};
mod approvals;
mod brief_proposal;
pub use brief_proposal::{
    FfiBriefDeliverable, FfiBriefFieldError, FfiBriefFileChange, FfiBriefGuardrail,
    FfiBriefGuardrailKind, FfiBriefProposal, FfiBriefProposalEdit, FfiBriefProposalFields,
    FfiBriefReadiness, FfiBriefReadinessIssue, FfiBriefSubtask, brief_proposal_fields,
    brief_proposal_revalidate,
};
mod coalesce;
mod composer;
mod core;
mod details;
mod feed;
mod inbox;
pub use feed::{
    FfiChangedFileRow, FfiCodeSpan, FfiConnToolIcon, FfiConnToolLabel, FfiFeedDetail, FfiFilePatch,
    FfiPatchLine, FfiReviewExcerpt, FfiSetupStage, FfiWorktreeSetup, WorktreeSetupFeed,
    changed_file_rows, conn_tool_label, highlight_code, parse_file_patches,
};
pub use inbox::{FfiThreadKey, inbox_attention};
mod mcp_app;
mod model_picker;
pub use mcp_app::{FfiMcpToolInfo, ThreadMcpApp};
mod offline;
mod open_thread;
pub use crate::open_thread::{
    FfiOpenActivity, FfiOpenGoal, FfiOpenGoalStatus, FfiOpenRequest, FfiOpenRequestKind,
    FfiOpenThreadState, connection_lost,
};
mod orbit;
mod orbit_panels;
mod outbox;
mod phone_board;
mod phone_tasks;
pub use crate::orbit_panels::{
    FfiOrbitPanel, FfiPanelBridgeError, FfiPanelBridgeHeader, FfiPanelBridgeRequest,
    FfiPanelBridgeResponse, FfiPanelHostAction, FfiPanelHostActionRequest,
};
pub use crate::outbox::{FfiOutboxRow, FfiOutboxState};
pub use crate::phone_tasks::{FfiTaskDraftSubmission, FfiTaskRunner, FfiTaskSubmitError};
mod project_sync;
mod questions;
mod queued;
mod review_coordinates;
pub use crate::review_coordinates::{
    FfiReviewCoordinateRefusal, FfiReviewCoordinateRequest, FfiReviewCoordinates,
    FfiReviewLineKind, FfiReviewLinePosition, FfiReviewLineSelection, FfiReviewOmittedFile,
    FfiReviewPatch, FfiReviewRevision, FfiReviewSide, map_review_coordinates,
};
mod session;
mod theme;
mod types;
mod voice_call;
pub use crate::voice_call::{FfiVoiceCallEnd, FfiVoiceCallError, FfiVoiceCallEvent, VoiceCall};

uniffi::setup_scaffolding!();

static SHARED_RUNTIME: std::sync::OnceLock<Result<tokio::runtime::Runtime, String>> =
    std::sync::OnceLock::new();

/// Shared process-wide Tokio runtime backing every [`ConnCore`] and [`OrbitCore`] instance.
///
/// Using one shared pool (3 worker threads) eliminates per-scope thread-pool proliferation on iOS
/// while keeping cache directories, outboxes, connections, and sign-out lifecycles strictly
/// isolated per core.
pub(crate) fn shared_runtime() -> Result<&'static tokio::runtime::Runtime, FfiError> {
    SHARED_RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(3)
                .thread_name("conn-ffi-rt")
                .enable_all()
                .build()
                .map_err(|err| format!("failed to build shared tokio runtime: {err}"))
        })
        .as_ref()
        .map_err(|message| FfiError::Connection {
            message: message.clone(),
        })
}

/// When the process started (Unix ms), for the `sync.*` perf lines (`CONN_PERF_LOG_FILE`).
#[uniffi::export]
pub fn perf_set_process_start(epoch_ms: f64) {
    conn_client::perf::set_process_start(epoch_ms);
}

/// A named point on the launch path from Swift (`mark.<stage>`), for the perf log only.
#[uniffi::export]
pub fn perf_mark(stage: String) {
    conn_client::perf::mark(&stage);
}

pub use crate::approvals::{FfiApprovalOption, FfiButtonTone, FfiPendingApproval};
pub use crate::composer::{
    FfiComposerFile, FfiComposerLimits, FfiComposerTarget, FfiEncodedImage, FfiImageCodec,
    FfiImageInfo, FfiUploadListener, FfiUploadStatus, composer_restore_draft,
};
pub use crate::core::{ConnCore, CoreListener, FfiPullRequestOperation};
pub use crate::details::{
    FfiThreadAgentState, FfiThreadDetails, FfiThreadDetailsAgent, FfiThreadPullRequest,
    FfiThreadPullRequestState, FfiVcsSummary, thread_link,
};
pub use crate::model_picker::{
    FfiDraftModel, FfiModelControl, FfiModelPicker, FfiModelPickerRow, FfiModelPickerSection,
    FfiModelPickerTarget, FfiModelSave, FfiModelValue,
};
pub use crate::offline::{FfiPromptMarker, OfflineReader};
pub use crate::orbit::{
    FfiAgentRole, FfiAgentState, FfiAttentionKind, FfiChangeTone, FfiConversationRef,
    FfiHubTaskState, FfiImplementerMode, FfiInsightCard, FfiInsightId, FfiInsightTrendPoint,
    FfiInsightsPeriod, FfiOrbitAppearance, FfiOrbitAppearanceMode, FfiOrbitBinding,
    FfiOrbitBoundProfile, FfiOrbitBranch, FfiOrbitBranchInstance, FfiOrbitBranchPullRequest,
    FfiOrbitBranchSelection, FfiOrbitBranches, FfiOrbitConnectFailure, FfiOrbitConnectOutcome,
    FfiOrbitCustomTheme, FfiOrbitEnvironment, FfiOrbitInstanceNameCheck,
    FfiOrbitInstanceNameReason, FfiOrbitMe, FfiOrbitPowerState, FfiOrbitProfile,
    FfiOrbitProfileSettings, FfiOrbitProject, FfiOrbitProjectCheck, FfiOrbitProjectCheckStatus,
    FfiOrbitProjectTarget, FfiOrbitReservation, FfiOrbitReservationState, FfiOrbitSession,
    FfiOrbitTargetStatus, FfiOrbitThemeSlot, FfiOrbitThemeSlotSource, FfiOrbitWorkspace,
    FfiPullRequestState, FfiStartedOrbitThread, FfiStatusTone, FfiSubtaskCounts, FfiTaskAction,
    FfiTaskAgent, FfiTaskAttention, FfiTaskBoardLane, FfiTaskConnServer, FfiTaskDetail,
    FfiTaskEnvironmentState, FfiTaskInsightsStrip, FfiTaskLabelTone, FfiTaskLane, FfiTaskMetrics,
    FfiTaskObjective, FfiTaskPower, FfiTaskProject, FfiTaskPullRequest, FfiTaskReadinessIssue,
    FfiTaskSetup, FfiTaskStartWaiting, FfiTaskStatus, FfiTaskSummary, FfiTaskTodoReadiness,
    FfiTaskWorkspace, FfiTasksBoard, FfiTasksBoardQuery, FfiTasksLiveStatus, OrbitCore,
    OrbitListener, orbit_derive_instance_name, orbit_workspace_matches_project,
};
pub use crate::phone_board::{
    FfiPhoneDonePage, FfiPhoneNotice, FfiPhoneTaskLane, FfiPhoneTaskRow, FfiPhoneTasks,
    FfiPhoneTasksView, FfiTaskDot, FfiTaskLaneCounts, decode_phone_tasks_cache,
    encode_phone_tasks_cache, phone_tasks_append_done, phone_tasks_cache_scope,
    phone_tasks_error_text, phone_tasks_view, task_receipt_row,
};
pub use crate::project_sync::{
    FfiCachedProjectIdentity, FfiOrbitProjectIconFace, FfiProjectIdentityOrigin,
    FfiProjectIdentityStatus, hub_filings_of, hub_filings_of_cached, orbit_project_icon_face,
    orbit_project_identity_color, orbit_project_monogram,
};
pub use crate::questions::{
    FfiPendingQuestion, FfiQuestionDraft, FfiQuestionPanel, FfiQuestionPanelOption, FfiTextFits,
    question_answers, question_context_clamp, question_panel, question_set_custom_answer,
    question_toggle_option,
};
pub use crate::session::{
    ConnSession, FfiLinkRoute, FfiSessionPhase, FfiSessionState, FfiSessionTarget, SessionListener,
};
pub use crate::theme::{
    FfiAppearance, FfiColor, FfiShellGeometry, FfiThemeSummary, FfiThemeTokens, builtin_themes,
    custom_theme_tokens, theme_tokens,
};
pub use crate::types::{
    FfiApprovalDecision, FfiAttachment, FfiConnectionStatus, FfiCredential, FfiError,
    FfiItemStatus, FfiOrbitErrorReason, FfiProject, FfiSavedSession, FfiSecretRequestStatus,
    FfiSendMode, FfiShellSnapshot, FfiThreadActivity, FfiThreadAppend, FfiThreadOrbitTask,
    FfiThreadSnapshot, FfiThreadSummary, FfiTimelineEntry, FfiTurnAgent, FfiTurnAgents,
    FfiTurnCheckpointFile, FfiTurnItemStatus, FfiUserInputAnswer, FfiUserInputAnswerValue,
    FfiUserInputOption, FfiUserInputQuestion, FfiUserInputSubmission, FfiWorkGroupTiming,
};

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ConnCore>();
    assert_send_sync::<OrbitCore>();
    assert_send_sync::<FfiAppearance>();
    assert_send_sync::<FfiColor>();
    assert_send_sync::<FfiShellGeometry>();
    assert_send_sync::<FfiThemeSummary>();
    assert_send_sync::<FfiThemeTokens>();
    assert_send_sync::<FfiCredential>();
    assert_send_sync::<FfiConnectionStatus>();
    assert_send_sync::<FfiSendMode>();
    assert_send_sync::<FfiApprovalDecision>();
    assert_send_sync::<FfiThreadActivity>();
    assert_send_sync::<FfiProject>();
    assert_send_sync::<FfiThreadSummary>();
    assert_send_sync::<FfiThreadOrbitTask>();
    assert_send_sync::<FfiShellSnapshot>();
    assert_send_sync::<FfiItemStatus>();
    assert_send_sync::<FfiTurnItemStatus>();
    assert_send_sync::<FfiSecretRequestStatus>();
    assert_send_sync::<FfiAttachment>();
    assert_send_sync::<FfiUserInputOption>();
    assert_send_sync::<FfiUserInputQuestion>();
    assert_send_sync::<FfiUserInputAnswer>();
    assert_send_sync::<FfiUserInputAnswerValue>();
    assert_send_sync::<FfiUserInputSubmission>();
    assert_send_sync::<FfiTurnCheckpointFile>();
    assert_send_sync::<FfiWorkGroupTiming>();
    assert_send_sync::<FfiTimelineEntry>();
    assert_send_sync::<FfiThreadSnapshot>();
    assert_send_sync::<FfiOpenThreadState>();
    assert_send_sync::<FfiOrbitErrorReason>();
    assert_send_sync::<FfiError>();
    assert_send_sync::<FfiOrbitMe>();
    assert_send_sync::<FfiOrbitEnvironment>();
    assert_send_sync::<FfiOrbitBoundProfile>();
    assert_send_sync::<FfiOrbitProject>();
    assert_send_sync::<FfiOrbitPanel>();
    assert_send_sync::<FfiOrbitReservation>();
    assert_send_sync::<FfiOrbitProjectTarget>();
    assert_send_sync::<FfiStartedOrbitThread>();
    assert_send_sync::<FfiHubTaskState>();
    assert_send_sync::<FfiTaskTodoReadiness>();
    assert_send_sync::<FfiTaskStartWaiting>();
    assert_send_sync::<FfiTasksBoard>();
    assert_send_sync::<FfiTaskDetail>();
    assert_send_sync::<FfiPhoneTasks>();
    assert_send_sync::<FfiPhoneTaskRow>();
    assert_send_sync::<FfiPhoneTasksView>();
};

#[cfg(test)]
mod runtime_tests {
    use super::*;

    #[test]
    fn shared_runtime_reuses_one_process_wide_tokio_pool() {
        let first = shared_runtime().expect("shared runtime");
        let second = shared_runtime().expect("shared runtime");
        assert!(
            std::ptr::eq(first, second),
            "ConnCore and OrbitCore must share one process-wide Tokio runtime"
        );
    }
}
