//! GPUI-free Orbit Hub client, wire models, realtime follower, and pure Tasks/Profile/Fleet
//! logic shared by `conn-gpui` (macOS) and the SwiftUI iOS app (via UniFFI).
//!
//! Clients reach `https://hub.orbit` over WireGuard with plain HTTPS and no credentials (the
//! Hub identifies callers by their WireGuard address). HTTPS (`OrbitHub`) verifies TLS via
//! `rustls-platform-verifier`, which calls Apple's `Security.framework`
//! (`SecTrustEvaluateWithError`) on both macOS and iOS so the Orbit root CA installed in the macOS
//! Keychain or iOS device trust store is trusted without duplicating roots. Live notices come over
//! Orbit's message bus (`realtime`), whose root CA the Hub names in its answer.
//!
//! Typical use from a Tokio runtime:
//!
//! ```no_run
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! use conn_orbit::{InsightsPeriod, OrbitTasksClient, TaskInsightsQuery, TasksListQuery};
//! let client = OrbitTasksClient::live()?;
//! let page = client.list_tasks(&TasksListQuery { limit: Some(100), ..Default::default() }).await?;
//! let lanes = conn_orbit::board::tasks_board_lanes(&page.tasks, "", &[]);
//! let insights = client
//!     .get_task_insights(TaskInsightsQuery { period: InsightsPeriod::Month, project: None })
//!     .await?;
//! # let _ = (lanes, insights);
//! # Ok(()) }
//! ```
#![forbid(unsafe_code)]

pub mod agent_links;
pub mod annotations;
pub mod board;
pub mod client;
pub mod detail;
pub mod documents;
pub mod fixtures;
pub mod fleet;
pub mod format;
pub mod held_session;
pub mod hub;
pub mod hub_failure;
pub mod hub_identity;
pub mod insights;
pub mod linked;
pub mod monogram;
pub mod panels;
pub mod profile;
pub mod projects;
pub mod pull_requests;
pub mod realtime;
pub mod submission;
pub mod tasks;
pub mod thread_start;
pub mod workspace_editor;

pub use agent_links::{
    AgentLinkCaptureIssue, AgentLinkDisposition, AgentLinkError, AgentLinkErrorKind,
    AgentLinkHistory, AgentLinkHistoryReason, AgentLinkHistoryState, AgentLinkMessage,
    AgentLinkMessageKind, AgentLinkResolver, AgentLinkResult, AgentLinkRevocation,
    AgentLinkRevocationReason, AgentLinkTarget, AgentLinkTranscript, LiveAgentLink,
};
pub use annotations::{
    AnnotationOwner, AnnotationReassign, AnnotationReassignError, AnnotationReassigned,
    OrbitAnnotationsClient,
};
pub use client::{
    OrbitErrorReason, OrbitTasksClient, TasksError, TasksErrorReason, TasksInvalidation,
    TasksResult,
};
pub use conn_contract::brief_proposal::ProposalObjective;
pub use documents::{
    OrbitDocument, OrbitDocumentBody, OrbitDocumentError, OrbitDocumentFormat,
    OrbitDocumentsClient, document_of_url, starts_document_url,
};
pub use fleet::{
    EnvironmentConnectPlan, OrbitFleet, OrbitFleetClient, OrbitFleetInstance, OrbitHeldSession,
    OrbitInstanceAvailability, OrbitPairingTicket, OrbitServerTarget, OrbitTargetKind,
    OrbitTargetStatus, select_primary_agent_node,
};
pub use held_session::{HeldSessionError, HeldSessionRequest};
pub use hub::{DEFAULT_ORBIT_HUB_URL, HubError, HubRequest, HubResponse, HubTransport, OrbitHub};
pub use hub_failure::HubFailure;
pub use monogram::{
    FALLBACK_MONOGRAM, PROJECT_COLOR_ORDER, ProjectIconFace, project_icon_face,
    project_identity_color, project_label, project_monogram,
};
pub use panels::{
    OrbitPanelDescriptor, OrbitPanelPlatform, OrbitPanelTool, decode_panels, panel_to_wire,
};
pub use profile::{
    APPEARANCE_SECTION, DESKTOP_DEVICE_SECTION, HostedPanelRoute, MAX_PROFILE_PANELS, OrbitNode,
    OrbitProfile, OrbitProfileClient, OrbitProfileSettings, OrbitSyncPrefs, OrbitWorkspace,
    PANELS_SECTION, PROFILE_SCHEMA_VERSION, PanelDriver, PanelItem, PanelRouteClaim,
    PanelRouteClaimRequest, PanelRouteOwner, PanelRouteRefusal, PanelRouteRestore,
    ProfileAppearance, ProfileAppearanceMode, ProfileCustomTheme, ProfileDeviceSection,
    ProfileError, ProfilePanelEdit, ProfilePanelRow, ProfilePanelsSection, ProfileResult,
    ProfileThemeAppearance, ProfileThemeSlot, ProfileThemeSlots, SectionMeta, SectionPatch,
    ThemeSlotSource, ThreadTabsMerge, ThreadTabsSync, extract_section, merge_appearance,
    merge_device_section, merge_workspaces, parse_profile_appearance, parse_profile_device_section,
    parse_profile_panels, profile_panels_to_wire, same_workspaces, to_hub_form,
    workspace_matches_project,
};
pub use projects::cache::{
    CacheScope, CacheTicket, CachedIconWriteError, CachedOrigin, CachedProjectIdentity,
    CachedProjectSync, CachedSyncError, CachedSyncOutcome, PROJECT_CACHE_SCHEMA_VERSION,
    ProjectCacheError, ProjectIdentityCache,
};
pub use projects::{
    ICON_REVISION_CONFLICT, OrbitInstanceRoute, OrbitProject, OrbitProjectIcon, OrbitProjectSync,
    OrbitProjectsClient, PROJECT_SYNC_PATH, ProjectIconChange, ProjectIconColor,
    ProjectIconWriteError, ProjectIconWritten, ProjectSyncChanges, ProjectSyncFiling,
    ProjectSyncInvalid, ProjectSyncLimits, ProjectSyncOutcome, ProjectSyncProject,
    ProjectSyncSnapshot, SyncedThread, ThreadFiling, ThreadReassignment, decode_instance_routes,
    decode_project_sync, decode_projects, find_project, find_project_by_name, find_project_by_slug,
    reconcile_project_sync,
};
pub use pull_requests::{
    HubGitHubAuthStatus, HubGitHubOAuthStart, HubPullRequestEntry, HubPullRequestListResponse,
    HubPullRequestLookupResponse, HubPullRequestRefreshResponse, HubPullRequestViewResponse,
    HubPullRequestsSyncStatus, OrbitPullRequestsClient, PullRequestActor, PullRequestLabel,
    PullRequestState, PullRequestViewKind, PullRequestViewQuery, PullRequestsListQuery,
};
pub use realtime::{
    OrbitRealtimeEvent, TasksFollower, TasksLiveStatus, device_refusal, follow_orbit_tasks,
    follow_orbit_tasks_with_refusal, orbit_realtime_event,
};
pub use submission::{TaskDraftSubmission, TaskRunner, TaskSubmitError};
pub use tasks::{
    HubTaskState, InsightsPeriod, OrbitEnvironment, TaskAction, TaskConnServer, TaskDetail,
    TaskInsights, TaskInsightsQuery, TaskInteractive, TaskInteractivePhase, TaskLane,
    TaskLaneCounts, TaskPower, TaskReadinessIssue, TaskSetup, TaskStartWaiting, TaskSummary,
    TaskTodoReadiness, TasksListQuery, TasksPage,
};
pub use thread_start::{
    ORBIT_CLONE_WORKSPACE, OrbitBranch, OrbitBranchInstance, OrbitBranchPullRequest,
    OrbitBranchSelection, OrbitBranches, OrbitConnProject, OrbitConnProjectCheck,
    OrbitConnProjectCheckStatus, OrbitInstanceNameCheck, OrbitInstanceNameReason, OrbitOperation,
    OrbitOperationStatus, OrbitReservation, OrbitReservationState, OrbitThreadStartClient,
    PreparedOrbitInstance, orbit_thread_instance_name,
};

/// Live checks against `https://hub.orbit`, read-only GETs only. Run on a Mac that is an
/// Orbit Node with the Orbit root CA in its keychain:
/// `cargo test -p conn-orbit live -- --ignored --nocapture`.
#[cfg(test)]
mod live {
    use super::insights::{InsightId, format_insight_value, insight_result, insight_trend};
    use super::*;

    fn client() -> OrbitTasksClient {
        match OrbitTasksClient::live() {
            Ok(client) => client,
            Err(error) => panic!("client: {error}"),
        }
    }

    #[tokio::test]
    #[ignore = "needs the live Orbit Hub"]
    async fn reads_orbit_profile_and_settings() {
        let client = match OrbitProfileClient::live() {
            Ok(client) => client,
            Err(error) => panic!("profile client: {error}"),
        };
        let node = match client.me().await {
            Ok(node) => node,
            Err(error) => panic!("me: {error}"),
        };
        let profiles = client.profiles().await.unwrap_or_default();
        println!(
            "orbit node: {} ({}), profiles: {}, bound: {:?}",
            node.name,
            node.wireguard_ip,
            profiles.len(),
            node.profile.as_ref().map(|p| (&p.name, p.id))
        );
        let fleet_client = match OrbitFleetClient::live() {
            Ok(client) => client,
            Err(error) => panic!("fleet client: {error}"),
        };
        let fleet = match fleet_client.list_fleet(Some(&node.name)).await {
            Ok(fleet) => fleet,
            Err(error) => panic!("list_fleet: {error}"),
        };
        println!(
            "orbit fleet: {} nodes ({:?}), {} instances ({} running)",
            fleet.nodes.len(),
            fleet
                .nodes
                .iter()
                .map(|n| n.label.as_str())
                .collect::<Vec<_>>(),
            fleet.instances.len(),
            fleet.running_instance_count()
        );
        if let Some(profile) = node.profile {
            let settings = match client.settings(profile.id).await {
                Ok(settings) => settings,
                Err(error) => panic!("settings: {error}"),
            };
            let custom_count = extract_section(&settings, APPEARANCE_SECTION)
                .and_then(|m| parse_profile_appearance(&serde_json::Value::Object(m)))
                .map_or(0, |a| a.custom_themes.len());
            println!(
                "profile settings v{}: {} workspaces, {} custom themes, sections: {:?}",
                settings.version,
                settings.workspaces.len(),
                custom_count,
                settings
                    .sections
                    .as_ref()
                    .map(|s| s.keys().collect::<Vec<_>>())
            );
        }
    }

    #[tokio::test]
    #[ignore = "needs the live Orbit Hub"]
    async fn trusts_the_keychain_root_and_reads_me() {
        let hub = match OrbitHub::new() {
            Ok(hub) => hub,
            Err(error) => panic!("Hub: {error}"),
        };
        let response = hub.send(&HubRequest::get("/me")).await;
        assert_eq!(response.map(|r| r.status), Ok(200));
    }

    #[tokio::test]
    #[ignore = "needs the live Orbit Hub"]
    async fn reads_the_board_detail_insights_and_environments() {
        let client = client();
        let page = client
            .list_tasks(&TasksListQuery {
                limit: Some(100),
                ..TasksListQuery::default()
            })
            .await;
        let page = match page {
            Ok(page) => page,
            Err(error) => panic!("list: {error:?}"),
        };
        let lanes = board::tasks_board_lanes(&page.tasks, "", &[]);
        println!(
            "board: {} tasks, {} skipped, next cursor {}, lanes {:?}",
            page.tasks.len(),
            page.skipped,
            page.next_cursor.is_some(),
            lanes.iter().map(|l| (l.label, l.total)).collect::<Vec<_>>()
        );
        assert!(!page.tasks.is_empty());

        let detail = match client.get_task(page.tasks[0].id).await {
            Ok(detail) => detail,
            Err(error) => panic!("detail: {error:?}"),
        };
        println!(
            "detail: {} subtasks, {} agents",
            detail.subtasks.len(),
            detail.agents.len()
        );

        for period in InsightsPeriod::ALL {
            let insights = client
                .get_task_insights(TaskInsightsQuery {
                    period,
                    project: None,
                })
                .await;
            let insights = match insights {
                Ok(insights) => insights,
                Err(error) => panic!("insights {}: {error:?}", period.as_str()),
            };
            let reported = insights::INSIGHTS
                .iter()
                .filter(|spec| insight_result(Some(&insights), spec.id).value.is_some())
                .count();
            let trend = insight_trend(Some(&insights), InsightId::Completed).map_or(0, |t| t.len());
            let tokens = insight_result(Some(&insights), InsightId::Spent)
                .value
                .map(|v| format_insight_value(InsightId::Spent, v));
            println!(
                "insights {}: {} of 8 numbers reported, {} daily, {} hourly, {} weekly, {} models, completed trend {} points, tokens shown as {:?}",
                period.as_str(),
                reported,
                insights.daily.len(),
                insights.hourly.len(),
                insights.weekly.len(),
                insights.by_model.len(),
                trend,
                tokens.map(|t| t.chars().any(|c| c.is_ascii_digit()))
            );
        }

        match client.environments().await {
            Ok(environments) => println!("environments: {}", environments.len()),
            Err(error) => println!("environments: {:?}", error.reason),
        }
    }
}
