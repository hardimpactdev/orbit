//! Desktop Orbit integration: thin re-export of [`conn_orbit`] plus desktop-only Tasks panel
//! state, click-navigation guards, and local Application Support file storage.
//!
//! Pure Orbit Gateway transport, wire decoders, realtime follower, and domain logic live in
//! `crates/conn-orbit` so both `conn-gpui` (macOS) and the SwiftUI iOS client (via UniFFI) share
//! one client. This module keeps the existing `conn_desktop::orbit::*` paths working for
//! `conn-app` without requiring call-site rewrites.

pub mod linked_store;
pub mod navigation;
pub mod panel;
pub mod storage;

pub use conn_orbit::{
    APPEARANCE_SECTION, AgentLinkDisposition, AgentLinkError, AgentLinkErrorKind, AgentLinkHistory,
    AgentLinkHistoryReason, AgentLinkHistoryState, AgentLinkResolver, AgentLinkResult,
    AgentLinkRevocation, AgentLinkRevocationReason, AgentLinkTarget, AnnotationOwner,
    AnnotationReassign, AnnotationReassignError, AnnotationReassigned, CacheScope, CachedOrigin,
    CachedProjectIdentity, CachedProjectSync, CachedSyncError, CachedSyncOutcome,
    DESKTOP_DEVICE_SECTION, EnvironmentConnectPlan, GatewayError, GatewayRequest, GatewayResponse,
    GatewayTransport, HubPullRequestEntry, HubPullRequestListResponse,
    HubPullRequestLookupResponse, HubPullRequestRefreshResponse, HubPullRequestViewResponse,
    HubPullRequestsSyncStatus, InsightsPeriod, LiveAgentLink, MAX_PROFILE_PANELS,
    OrbitAnnotationsClient, OrbitDocument, OrbitDocumentBody, OrbitDocumentError,
    OrbitDocumentsClient, OrbitEnvironment, OrbitFleet, OrbitFleetClient, OrbitGateway,
    OrbitHeldSession, OrbitInstanceRoute, OrbitNode, OrbitPairingTicket, OrbitPanelDescriptor,
    OrbitPanelPlatform, OrbitPanelTool, OrbitProfile, OrbitProfileClient, OrbitProfileSettings,
    OrbitProject, OrbitProjectsClient, OrbitPullRequestsClient, OrbitRealtimeEvent,
    OrbitServerTarget, OrbitSyncPrefs, OrbitTargetKind, OrbitTargetStatus, OrbitTasksClient,
    OrbitWorkspace, PANELS_SECTION, PROFILE_SCHEMA_VERSION, ProfileAppearance,
    ProfileAppearanceMode, ProfileCustomTheme, ProfileDeviceSection, ProfileError,
    ProfilePanelsSection, ProfileResult, ProfileThemeAppearance, ProfileThemeSlot,
    ProfileThemeSlots, ProjectIconFace, ProjectIdentityCache, PullRequestState,
    PullRequestViewKind, PullRequestViewQuery, PullRequestsListQuery, SectionMeta, SectionPatch,
    TaskDetail, TaskDraftSubmission, TaskInsights, TaskInsightsQuery, TaskLane, TaskReadinessIssue,
    TaskRunner, TaskSubmitError, TaskSummary, TaskTodoReadiness, TasksError, TasksErrorReason,
    TasksFollower, TasksInvalidation, TasksListQuery, TasksLiveStatus, TasksPage, TasksResult,
    ThemeSlotSource, agent_links, annotations, board, client, decode_instance_routes,
    decode_panels, decode_projects, detail, documents, extract_section, find_project,
    find_project_by_name, find_project_by_slug, fixtures, fleet, follow_orbit_tasks, format,
    gateway, hub_identity, insights, linked, merge_appearance, merge_device_section,
    merge_workspaces, monogram, orbit_realtime_event, panel_to_wire, panels,
    parse_profile_appearance, parse_profile_device_section, parse_profile_panels, profile,
    profile_panels_to_wire, project_icon_face, projects, pull_requests, realtime, same_workspaces,
    select_primary_agent_node, tasks, to_gateway_form, workspace_editor, workspace_matches_project,
};
pub use linked_store::{LinkedEnvironmentSettings, LinkedStore, ShellStamp};
pub use storage::{CachedOrbitSession, OrbitSessionStore, OrbitSyncSnapshot};

/// Moves a Hub-backed annotation to another thread with `annotation:reassign`, over the live
/// Orbit Gateway (the caller's WireGuard address authenticates it). `client` stands in for the
/// live Gateway in tests.
///
/// # Errors
/// [`AnnotationReassignError::Unreachable`] when no Gateway client can be built; otherwise as
/// [`OrbitAnnotationsClient::reassign_annotation`].
pub async fn reassign_annotation(
    client: Option<OrbitAnnotationsClient>,
    request: AnnotationReassign,
) -> Result<AnnotationReassigned, AnnotationReassignError> {
    let client = match client {
        Some(client) => client,
        None => OrbitAnnotationsClient::live().map_err(|error| {
            AnnotationReassignError::Unreachable {
                message: error.to_string(),
            }
        })?,
    };
    client.reassign_annotation(&request).await
}

#[cfg(test)]
mod tests {
    use super::{
        TaskDraftSubmission, TaskReadinessIssue, TaskRunner, TaskSubmitError, TaskTodoReadiness,
    };

    /// The Mac brief card submits through these paths: they name `conn-orbit`'s own types.
    #[test]
    fn submission_types_are_re_exported() {
        let draft = TaskDraftSubmission {
            project_id: 78,
            title: "Title".to_owned(),
            brief: "Brief".to_owned(),
            runner: Some(TaskRunner {
                node: "nick".to_owned(),
                vm_template: "nick-vm".to_owned(),
            }),
            ..TaskDraftSubmission::default()
        };
        let same: conn_orbit::TaskDraftSubmission = draft.clone();
        assert_eq!(same, draft);
        assert!(
            TaskSubmitError::Unreachable {
                message: String::new()
            }
            .is_retryable()
        );
        let readiness = TaskTodoReadiness {
            ready: false,
            issues: vec![TaskReadinessIssue {
                code: "brief.proof".to_owned(),
                message: "Add a Proof step.".to_owned(),
            }],
        };
        assert_eq!(readiness.issues.len(), 1);
    }
}
