//! UniFFI Swift/iOS bridge over [`conn_orbit`]: Orbit Hub identity, fleet discovery,
//! primary `agent`-role node selection, auto-pairing into [`ConnCore`], read-only profile &
//! workspace sync, Orbit project & General thread starts, Tasks board/detail/insights, and
//! the Hub's realtime notices.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::orbit_panels::{
    FfiOrbitPanel, FfiPanelBridgeError, FfiPanelBridgeRequest, FfiPanelBridgeResponse,
    FfiPanelHostActionRequest, PanelBridge, bind_panel, bind_registration, check_host_action,
    check_request_bounds, mobile_panels,
};
use conn_orbit::agent_links::HubAgent;
use conn_orbit::board::{BoardLane, task_card_detail, tasks_board_lanes};
use conn_orbit::client::TaskRecord;
use conn_orbit::detail::{
    StatusTone, observed_state_text, observed_state_tone, orbit_agent_driver_kind,
    task_status_text, task_usage,
};
use conn_orbit::insights::{
    ChangeTone, INSIGHTS, InsightId, TrendPoint, format_insight_value, insight_change_text,
    insight_change_tone, insight_change_trend, insight_result, insight_trend,
};
use conn_orbit::tasks::{
    AgentRole, AgentState, AttentionKind, ConversationRef, HubTaskState, ImplementerMode,
    InsightsPeriod, PowerState, PullRequestState, SubtaskCounts, TaskAction, TaskAttention,
    TaskConnServer, TaskEnvironment, TaskInsights, TaskInsightsQuery, TaskLabelTone, TaskLane,
    TaskMetrics, TaskObjective, TaskPower, TaskProject, TaskPullRequest, TaskReadinessIssue,
    TaskSetup, TaskStartWaiting, TaskStatus, TaskSummary, TaskTodoReadiness, TaskWorkspace,
    TasksListQuery,
};
use conn_orbit::{
    APPEARANCE_SECTION, CachedProjectSync, HeldSessionRequest, HubFailure, HubTransport,
    ORBIT_CLONE_WORKSPACE, OrbitBranch, OrbitBranchInstance, OrbitBranchPullRequest,
    OrbitBranchSelection, OrbitBranches, OrbitConnProject, OrbitConnProjectCheck,
    OrbitConnProjectCheckStatus, OrbitFleetClient, OrbitHub, OrbitInstanceNameCheck,
    OrbitInstanceNameReason, OrbitNode, OrbitProfile, OrbitProfileClient, OrbitProfileSettings,
    OrbitProjectIcon, OrbitPullRequestsClient, OrbitRealtimeEvent, OrbitReservation,
    OrbitReservationState, OrbitServerTarget, OrbitTargetKind, OrbitTargetStatus, OrbitTasksClient,
    OrbitThreadStartClient, OrbitWorkspace, ProfileAppearance, ProfileAppearanceMode,
    ProfileCustomTheme, ProfileThemeAppearance, ProfileThemeSlot, ProjectIconColor,
    ProjectIdentityCache, ProjectSyncChanges, ProjectSyncFiling, ProjectSyncProject,
    ProjectSyncSnapshot, PullRequestViewKind, PullRequestViewQuery, PullRequestsListQuery,
    SyncedThread, TasksFollower, TasksInvalidation, TasksLiveStatus, ThemeSlotSource,
    device_refusal, extract_section, follow_orbit_tasks_with_refusal, orbit_thread_instance_name,
    parse_profile_appearance, select_primary_agent_node, workspace_matches_project,
};
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinHandle};

use crate::core::{ConnCore, CoreListener};
use crate::theme::FfiAppearance;
use crate::types::{FfiCredential, FfiError, FfiOrbitErrorReason};

const CLONE_READY_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_TASKS_LIMIT: u32 = 100;

/// Foreign callback listener implemented in Swift to receive Orbit Hub realtime invalidations.
///
/// Every method is called with no internal locks held. Invalidations only notify the app to
/// re-read the authoritative state via [`OrbitCore`].
#[uniffi::export(with_foreign)]
pub trait OrbitListener: Send + Sync {
    /// Fired when Orbit Tasks changed (`task_id` is `None` for a full board refresh or `Some(id)`
    /// for a specific task).
    fn on_tasks_changed(&self, task_id: Option<i64>);
    /// Fired when the realtime follower transitions between `Connecting`, `Live`, and `Polling`.
    fn on_realtime_status(&self, status: FfiTasksLiveStatus);
    /// Fired each time the Hub refuses this device: `NotANode` (`peer.identity_unknown`) or
    /// `AccessRequired` (`node_access.required`). Nothing asks the Hub by timer from then on, until
    /// [`OrbitCore::retry_after_access_refresh`] or a new start.
    fn on_refused(&self, reason: FfiOrbitErrorReason);
    /// Fired when a Node or Instance changed.
    fn on_fleet_changed(&self);
    /// Fired when the bound Orbit profile changed on another device.
    fn on_profile_changed(&self);
    /// Fired when Orbit Hub updated its fleet-wide pull requests projection.
    fn on_pull_requests_changed(&self);
}

// ---------------------------------------------------------------------------
// Identity & Fleet FFI types
// ---------------------------------------------------------------------------

/// Orbit user profile metadata (`GET /api/v1/conn/profiles` or `me.profile`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitProfile {
    pub id: i64,
    pub name: String,
    pub settings_version: i64,
    pub updated_at: String,
}

impl From<OrbitProfile> for FfiOrbitProfile {
    fn from(value: OrbitProfile) -> Self {
        Self {
            id: value.id,
            name: value.name,
            settings_version: value.settings_version,
            updated_at: value.updated_at,
        }
    }
}

/// Caller Node identity seen by the Orbit Hub (`GET /api/v1/conn/me`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitMe {
    pub id: i64,
    pub name: String,
    pub wireguard_ip: String,
    pub profile: Option<FfiOrbitProfile>,
}

impl From<OrbitNode> for FfiOrbitMe {
    fn from(value: OrbitNode) -> Self {
        Self {
            id: value.id,
            name: value.name,
            wireguard_ip: value.wireguard_ip,
            profile: value.profile.map(Into::into),
        }
    }
}

/// The Orbit connection the app saved last time, handed back at launch.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitSession {
    pub server_id: String,
    pub server_url: String,
    pub bearer: String,
}

/// Why [`OrbitCore::connect_primary_agent`] could not connect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiOrbitConnectFailure {
    /// The Hub doesn't know this device's WireGuard address.
    NotANode,
    /// The Hub did not answer: no route, a refused connection or a timeout.
    HubUnreachable,
    /// No registered Node carries the `agent` role.
    NoAgentNode,
    /// The Hub would not mint a pairing for the agent Node.
    PairingRefused,
    /// The TLS handshake with the Hub failed, or its certificate is not trusted.
    HubCertificate,
    /// The Hub is still holding or preparing the session (a hold that ran out of time, a pending
    /// or unavailable session).
    SessionHeld,
    /// The Hub answered with a server error, or an answer Conn can't use.
    HubError,
    /// The Hub denied this device access to the server (`401`/`403`).
    AccessDenied,
    /// The Hub doesn't know the environment (`404`).
    EnvironmentNotFound,
}

impl FfiOrbitConnectFailure {
    /// The failure of a Hub connection error ([`HubFailure`]).
    fn of_hub(failure: HubFailure) -> Self {
        match failure {
            HubFailure::Unreachable => Self::HubUnreachable,
            HubFailure::Certificate => Self::HubCertificate,
            HubFailure::Held => Self::SessionHeld,
            HubFailure::Server { .. } | HubFailure::InvalidResponse => Self::HubError,
            HubFailure::NotANode => Self::NotANode,
            HubFailure::AccessDenied => Self::AccessDenied,
            HubFailure::NotFound => Self::EnvironmentNotFound,
            HubFailure::Refused { .. } => Self::PairingRefused,
        }
    }

    /// The cause may pass by itself: a session start is tried again after a pause.
    pub(crate) fn is_transient(self) -> bool {
        matches!(
            self,
            Self::HubUnreachable | Self::HubCertificate | Self::SessionHeld | Self::HubError
        )
    }
}

/// Result of [`OrbitCore::connect_primary_agent`].
#[derive(Debug, uniffi::Enum)]
pub enum FfiOrbitConnectOutcome {
    /// `core` is connecting; it reports the bearer to store through `on_bearer_issued`.
    Connected {
        core: Arc<ConnCore>,
        server_id: String,
        server_url: String,
        label: String,
    },
    /// `message` says what went wrong in plain words; `detail` is the raw error, if any.
    Failed {
        reason: FfiOrbitConnectFailure,
        message: String,
        detail: Option<String>,
    },
}

impl FfiOrbitConnectFailure {
    /// What went wrong, in plain words.
    fn message(self) -> &'static str {
        match self {
            Self::NotANode => {
                "This iPhone isn't an Orbit Node. Turn on its WireGuard tunnel, then try again."
            }
            Self::HubUnreachable => "Can't reach the Orbit Hub.",
            Self::NoAgentNode => "Orbit has no agent Node to connect to.",
            Self::PairingRefused => "Orbit couldn't pair this iPhone.",
            Self::HubCertificate => "Couldn't verify the Orbit Hub's certificate (TLS).",
            Self::SessionHeld => "Orbit is still preparing this iPhone's session.",
            Self::HubError => "The Orbit Hub answered with an error.",
            Self::AccessDenied => "Orbit denied this iPhone access to the server.",
            Self::EnvironmentNotFound => "Orbit doesn't know this server.",
        }
    }
}

impl FfiOrbitConnectOutcome {
    pub(crate) fn failed(reason: FfiOrbitConnectFailure, detail: Option<String>) -> Self {
        Self::Failed {
            reason,
            message: reason.message().to_owned(),
            detail,
        }
    }
}

/// Maps a Hub error to a launch failure; `fallback` covers reasons with no closer match.
pub(crate) fn orbit_connect_failure(
    err: &FfiError,
    fallback: FfiOrbitConnectFailure,
) -> FfiOrbitConnectOutcome {
    let reason = match err {
        FfiError::Orbit { reason, message } => match reason {
            FfiOrbitErrorReason::NotANode => FfiOrbitConnectFailure::NotANode,
            FfiOrbitErrorReason::AccessRequired => FfiOrbitConnectFailure::AccessDenied,
            FfiOrbitErrorReason::NotFound => FfiOrbitConnectFailure::EnvironmentNotFound,
            FfiOrbitErrorReason::InvalidResponse => FfiOrbitConnectFailure::HubError,
            // A TLS failure is no answer either, but says so.
            FfiOrbitErrorReason::Unreachable => FfiOrbitConnectFailure::of_hub(HubFailure::of(
                &conn_orbit::ProfileError::Unreachable(message.clone()),
            )),
            _ => fallback,
        },
        _ => fallback,
    };
    let detail = match err {
        FfiError::Orbit { message, .. } => message.clone(),
        other => other.to_string(),
    };
    FfiOrbitConnectOutcome::failed(reason, Some(detail))
}

/// A connection the Hub could not confirm: what to show, and whether to try again later.
#[derive(Debug)]
pub(crate) struct HubConnectError {
    /// The error, with the Hub's own words in its message.
    pub(crate) error: FfiError,
    /// The kind of failure, for the connection screen.
    pub(crate) failure: FfiOrbitConnectFailure,
}

impl HubConnectError {
    fn hub(error: &conn_orbit::ProfileError) -> Self {
        let failure = FfiOrbitConnectFailure::of_hub(HubFailure::of(error));
        Self {
            error: FfiError::from(error.clone()),
            failure,
        }
    }

    /// An error that did not come from the Hub (the connection could not start, the read was
    /// dropped). `fallback` is the failure it shows.
    fn other(error: FfiError, fallback: FfiOrbitConnectFailure) -> Self {
        let failure = match orbit_connect_failure(&error, fallback) {
            FfiOrbitConnectOutcome::Failed { reason, .. } => reason,
            FfiOrbitConnectOutcome::Connected { .. } => fallback,
        };
        Self { error, failure }
    }

    /// The cause may pass by itself.
    pub(crate) fn is_transient(&self) -> bool {
        self.failure.is_transient()
            || matches!(
                self.error,
                FfiError::Connection { .. }
                    | FfiError::Orbit {
                        reason: FfiOrbitErrorReason::Unreachable
                            | FfiOrbitErrorReason::InvalidResponse,
                        ..
                    }
            )
    }

    /// The launch failure this error shows, with the raw error as its detail.
    pub(crate) fn outcome(&self) -> FfiOrbitConnectOutcome {
        let (_, detail) = self.describe();
        FfiOrbitConnectOutcome::failed(self.failure, detail)
    }

    /// The plain-words message and the raw detail, for a failed session start.
    pub(crate) fn describe(&self) -> (String, Option<String>) {
        let detail = match &self.error {
            FfiError::Orbit { message, .. } => message.clone(),
            other => other.to_string(),
        };
        (self.failure.message().to_owned(), Some(detail))
    }
}

/// A saved Orbit session's server and bearer, offered as a stand-in when the Hub cannot confirm
/// a held session for a reason that may pass ([`HubFailure::saved_session_may_stand_in`]).
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SavedBearer {
    pub(crate) server_url: String,
    pub(crate) bearer: String,
}

impl fmt::Debug for SavedBearer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SavedBearer")
            .field("server_url", &self.server_url)
            .finish_non_exhaustive()
    }
}

/// Registration status of an Orbit Node or Instance on the Hub.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiOrbitTargetStatus {
    Registered,
    SessionExpired,
}

impl From<OrbitTargetStatus> for FfiOrbitTargetStatus {
    fn from(value: OrbitTargetStatus) -> Self {
        match value {
            OrbitTargetStatus::Registered => Self::Registered,
            OrbitTargetStatus::SessionExpired => Self::SessionExpired,
        }
    }
}

/// Container power state for an Orbit Instance.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum, serde::Serialize, serde::Deserialize,
)]
pub enum FfiOrbitPowerState {
    Running,
    Stopped,
}

impl From<PowerState> for FfiOrbitPowerState {
    fn from(value: PowerState) -> Self {
        match value {
            PowerState::Running => Self::Running,
            PowerState::Stopped => Self::Stopped,
        }
    }
}

/// One registered Orbit `conn-server` environment — either a host Node or a per-project Instance.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitEnvironment {
    /// Hub wire identifier (`environment_id` on the wire).
    pub server_id: String,
    pub label: String,
    pub display_title: String,
    pub display_subtitle: String,
    pub node_name: Option<String>,
    pub url: String,
    pub roles: Vec<String>,
    /// The Node carries the Orbit `agent` role, i.e. it is the Conn entry point.
    pub has_agent_role: bool,
    pub status: FfiOrbitTargetStatus,
    /// Always `false` on iOS (the phone does not host `conn-server`).
    pub is_local: bool,
    pub is_node: bool,
    pub is_awake: bool,
    pub instance_id: Option<i64>,
    pub instance_name: Option<String>,
    pub project_id: Option<i64>,
    pub project_name: Option<String>,
    pub project_slug: Option<String>,
    pub instance_url: Option<String>,
    pub power_state: Option<FfiOrbitPowerState>,
    pub server_version: Option<String>,
    pub registered_by: Option<String>,
}

pub(crate) fn map_orbit_environment(
    target: &OrbitServerTarget,
    is_local: bool,
) -> FfiOrbitEnvironment {
    let (instance_id, instance_name, project_id, project_name, project_slug, instance_url) =
        match &target.kind {
            OrbitTargetKind::Node { .. } => (None, None, None, None, None, None),
            OrbitTargetKind::Instance {
                instance_id,
                instance_name,
                project_id,
                project_name,
                project_slug,
                instance_url,
                ..
            } => (
                Some(*instance_id),
                Some(instance_name.clone()),
                *project_id,
                project_name.clone(),
                project_slug.clone(),
                instance_url.clone(),
            ),
        };

    FfiOrbitEnvironment {
        server_id: target.server_id.clone(),
        label: target.label.clone(),
        display_title: target.display_title(),
        display_subtitle: target.display_subtitle(),
        node_name: target.node_name().map(str::to_owned),
        url: target.url.clone(),
        roles: target.roles().to_vec(),
        has_agent_role: target.has_agent_role(),
        status: target.status.into(),
        is_local,
        is_node: target.is_node(),
        is_awake: target.is_awake(),
        instance_id,
        instance_name,
        project_id,
        project_name,
        project_slug,
        instance_url,
        power_state: target.power_state().map(Into::into),
        server_version: target.server_version.clone(),
        registered_by: target.registered_by.clone(),
    }
}

// ---------------------------------------------------------------------------
// Profile, Workspaces & Appearance FFI types
// ---------------------------------------------------------------------------

/// One workspace filter synced through the Orbit profile (`settings.workspaces`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitWorkspace {
    pub id: String,
    pub name: String,
    pub color: String,
    pub icon: Option<String>,
    pub image: Option<String>,
    pub project_refs: Vec<String>,
    pub project_keys: Vec<String>,
}

impl From<OrbitWorkspace> for FfiOrbitWorkspace {
    fn from(value: OrbitWorkspace) -> Self {
        Self {
            id: value.id,
            name: value.name,
            color: value.color,
            icon: value.icon,
            image: value.image,
            project_refs: value.project_refs,
            project_keys: value.project_keys,
        }
    }
}

impl From<FfiOrbitWorkspace> for OrbitWorkspace {
    fn from(value: FfiOrbitWorkspace) -> Self {
        Self {
            id: value.id,
            name: value.name,
            color: value.color,
            icon: value.icon,
            image: value.image,
            project_refs: value.project_refs,
            project_keys: value.project_keys,
        }
    }
}

/// Overall appearance mode preference synced in the Orbit profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiOrbitAppearanceMode {
    Light,
    Dark,
    System,
}

impl From<ProfileAppearanceMode> for FfiOrbitAppearanceMode {
    fn from(value: ProfileAppearanceMode) -> Self {
        match value {
            ProfileAppearanceMode::Light => Self::Light,
            ProfileAppearanceMode::Dark => Self::Dark,
            ProfileAppearanceMode::System => Self::System,
        }
    }
}

/// Source kind of a theme slot inside the Orbit profile `appearance` section.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiOrbitThemeSlotSource {
    Stock,
    Builtin,
    Custom,
    Published,
}

impl From<ThemeSlotSource> for FfiOrbitThemeSlotSource {
    fn from(value: ThemeSlotSource) -> Self {
        match value {
            ThemeSlotSource::Stock => Self::Stock,
            ThemeSlotSource::Builtin => Self::Builtin,
            ThemeSlotSource::Custom => Self::Custom,
            ThemeSlotSource::Published => Self::Published,
        }
    }
}

fn map_profile_appearance(app: ProfileThemeAppearance) -> FfiAppearance {
    match app {
        ProfileThemeAppearance::Light => FfiAppearance::Light,
        ProfileThemeAppearance::Dark => FfiAppearance::Dark,
    }
}

/// One theme slot (`themes.light` or `themes.dark`) from the Orbit profile `appearance` section.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitThemeSlot {
    pub id: String,
    pub normalized_theme_id: String,
    pub source: FfiOrbitThemeSlotSource,
    pub name: Option<String>,
    pub appearance: Option<FfiAppearance>,
    pub colors: HashMap<String, String>,
}

fn map_theme_slot(slot: &ProfileThemeSlot, target: ProfileThemeAppearance) -> FfiOrbitThemeSlot {
    let normalized_theme_id = slot.normalized_theme_id(target);
    match slot {
        ProfileThemeSlot::Reference { id, source } => FfiOrbitThemeSlot {
            id: id.clone(),
            normalized_theme_id,
            source: (*source).into(),
            name: None,
            appearance: None,
            colors: HashMap::new(),
        },
        ProfileThemeSlot::Resolved {
            id,
            name,
            source,
            appearance,
            colors,
        } => FfiOrbitThemeSlot {
            id: id.clone(),
            normalized_theme_id,
            source: (*source).into(),
            name: Some(name.clone()),
            appearance: Some(map_profile_appearance(*appearance)),
            colors: colors.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        },
    }
}

/// Custom theme carried in the Orbit profile's `appearance.customThemes` library.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitCustomTheme {
    pub id: String,
    pub name: String,
    pub appearance: FfiAppearance,
    pub colors: HashMap<String, String>,
}

impl From<ProfileCustomTheme> for FfiOrbitCustomTheme {
    fn from(value: ProfileCustomTheme) -> Self {
        Self {
            id: value.id,
            name: value.name,
            appearance: map_profile_appearance(value.appearance),
            colors: value.colors.into_iter().collect(),
        }
    }
}

/// Parsed `appearance` section of an Orbit profile (mirroring `orbitProfileSync.ts`).
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct FfiOrbitAppearance {
    pub mode: FfiOrbitAppearanceMode,
    pub contrast: f64,
    pub light_theme_id: String,
    pub dark_theme_id: String,
    pub light_slot: FfiOrbitThemeSlot,
    pub dark_slot: FfiOrbitThemeSlot,
    pub custom_themes: Vec<FfiOrbitCustomTheme>,
}

impl From<ProfileAppearance> for FfiOrbitAppearance {
    fn from(value: ProfileAppearance) -> Self {
        let light_slot = map_theme_slot(&value.themes.light, ProfileThemeAppearance::Light);
        let dark_slot = map_theme_slot(&value.themes.dark, ProfileThemeAppearance::Dark);
        Self {
            mode: value.mode.into(),
            contrast: value.contrast,
            light_theme_id: light_slot.normalized_theme_id.clone(),
            dark_theme_id: dark_slot.normalized_theme_id.clone(),
            light_slot,
            dark_slot,
            custom_themes: value.custom_themes.into_iter().map(Into::into).collect(),
        }
    }
}

/// Settings snapshot for one Orbit profile (workspaces, appearance and mobile panels).
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct FfiOrbitProfileSettings {
    pub profile_id: i64,
    pub version: i64,
    pub updated_at: String,
    pub workspaces: Vec<FfiOrbitWorkspace>,
    pub appearance: Option<FfiOrbitAppearance>,
    /// Enabled Orbit panels that opt in to mobile with a numeric source Project ID.
    #[uniffi(default)]
    pub mobile_panels: Vec<FfiOrbitPanel>,
}

impl From<OrbitProfileSettings> for FfiOrbitProfileSettings {
    fn from(settings: OrbitProfileSettings) -> Self {
        let appearance = extract_section(&settings, APPEARANCE_SECTION)
            .and_then(|map| parse_profile_appearance(&Value::Object(map)))
            .map(Into::into);
        let mobile_panels = mobile_panels(&settings);
        Self {
            profile_id: settings.profile_id,
            version: settings.version,
            updated_at: settings.updated_at,
            workspaces: settings.workspaces.into_iter().map(Into::into).collect(),
            appearance,
            mobile_panels,
        }
    }
}

/// The Hub and profile one `/me` read reached ([`OrbitCore::orbit_binding`]).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitBinding {
    /// The Hub origin and its Fleet Root CA's key id; `None` when the connection named none.
    pub hub_identity: Option<String>,
    /// The bound profile; `None` when the device is bound to none.
    pub profile_id: Option<i64>,
}

/// Bound Orbit profile plus its resolved workspaces and appearance settings.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct FfiOrbitBoundProfile {
    pub profile: FfiOrbitProfile,
    pub settings: FfiOrbitProfileSettings,
}

// ---------------------------------------------------------------------------
// Projects & Orbit Thread Start FFI types
// ---------------------------------------------------------------------------

/// Status of one start-readiness check on an [`FfiOrbitProject`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiOrbitProjectCheckStatus {
    Pass,
    Fail,
    NotChecked,
}

impl From<OrbitConnProjectCheckStatus> for FfiOrbitProjectCheckStatus {
    fn from(value: OrbitConnProjectCheckStatus) -> Self {
        match value {
            OrbitConnProjectCheckStatus::Pass => Self::Pass,
            OrbitConnProjectCheckStatus::Fail => Self::Fail,
            OrbitConnProjectCheckStatus::NotChecked => Self::NotChecked,
        }
    }
}

/// One start-readiness check reported on an [`FfiOrbitProject`].
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitProjectCheck {
    pub key: String,
    pub label: Option<String>,
    pub status: FfiOrbitProjectCheckStatus,
    pub code: Option<String>,
    pub message: Option<String>,
}

impl From<OrbitConnProjectCheck> for FfiOrbitProjectCheck {
    fn from(value: OrbitConnProjectCheck) -> Self {
        Self {
            key: value.key,
            label: value.label,
            status: value.status.into(),
            code: value.code,
            message: value.message,
        }
    }
}

/// First-party Orbit Project from `GET /api/v1/conn/projects` (mirrors `OrbitHubProjectListing`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitProject {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub node_id: Option<i64>,
    pub node_name: Option<String>,
    pub instance_domain_suffix: Option<String>,
    pub cloneable: bool,
    pub startable: bool,
    pub cloneable_reason: Option<String>,
    pub checks: Vec<FfiOrbitProjectCheck>,
}

impl From<OrbitConnProject> for FfiOrbitProject {
    fn from(value: OrbitConnProject) -> Self {
        let startable = value.is_startable();
        Self {
            id: value.id,
            slug: value.slug,
            name: value.name,
            node_id: value.node_id,
            node_name: value.node_name,
            instance_domain_suffix: value.instance_domain_suffix,
            cloneable: value.cloneable,
            startable,
            cloneable_reason: value.cloneable_reason,
            checks: value.checks.into_iter().map(Into::into).collect(),
        }
    }
}

/// Why an Orbit Instance name is unavailable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiOrbitInstanceNameReason {
    Taken,
    Invalid,
    Default,
    DomainInvalid,
}

impl From<OrbitInstanceNameReason> for FfiOrbitInstanceNameReason {
    fn from(value: OrbitInstanceNameReason) -> Self {
        match value {
            OrbitInstanceNameReason::Taken => Self::Taken,
            OrbitInstanceNameReason::Invalid => Self::Invalid,
            OrbitInstanceNameReason::Default => Self::Default,
            OrbitInstanceNameReason::DomainInvalid => Self::DomainInvalid,
        }
    }
}

/// Result of `GET /api/v1/conn/projects/{id}/instances/check`.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitInstanceNameCheck {
    pub name: String,
    pub available: bool,
    pub reason: Option<FfiOrbitInstanceNameReason>,
    pub domain: Option<String>,
}

impl From<OrbitInstanceNameCheck> for FfiOrbitInstanceNameCheck {
    fn from(value: OrbitInstanceNameCheck) -> Self {
        Self {
            name: value.name,
            available: value.available,
            reason: value.reason.map(Into::into),
            domain: value.domain,
        }
    }
}

/// Pull request summary attached to a project branch.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitBranchPullRequest {
    pub number: i64,
    pub title: Option<String>,
    pub url: Option<String>,
}

impl From<OrbitBranchPullRequest> for FfiOrbitBranchPullRequest {
    fn from(value: OrbitBranchPullRequest) -> Self {
        Self {
            number: value.number,
            title: value.title,
            url: value.url,
        }
    }
}

/// Existing Orbit Instance working on a project branch.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitBranchInstance {
    pub id: i64,
    pub name: String,
}

impl From<OrbitBranchInstance> for FfiOrbitBranchInstance {
    fn from(value: OrbitBranchInstance) -> Self {
        Self {
            id: value.id,
            name: value.name,
        }
    }
}

/// One branch of an Orbit Project's repository.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitBranch {
    pub name: String,
    pub is_default: bool,
    pub pull_request: Option<FfiOrbitBranchPullRequest>,
    pub instance: Option<FfiOrbitBranchInstance>,
}

impl From<OrbitBranch> for FfiOrbitBranch {
    fn from(value: OrbitBranch) -> Self {
        Self {
            name: value.name,
            is_default: value.is_default,
            pull_request: value.pull_request.map(Into::into),
            instance: value.instance.map(Into::into),
        }
    }
}

/// Branch listing for an Orbit Project.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitBranches {
    pub branches: Vec<FfiOrbitBranch>,
    pub pull_requests_unavailable: bool,
}

impl From<OrbitBranches> for FfiOrbitBranches {
    fn from(value: OrbitBranches) -> Self {
        Self {
            branches: value.branches.into_iter().map(Into::into).collect(),
            pull_requests_unavailable: value.pull_requests_unavailable,
        }
    }
}

/// Branch selection when creating or finalizing an Orbit Project clone Instance.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FfiOrbitBranchSelection {
    /// Cut a new branch named after the Instance from `from`.
    New { from: String },
    /// Check out and push to existing branch `name`.
    Existing { name: String },
}

impl From<FfiOrbitBranchSelection> for OrbitBranchSelection {
    fn from(value: FfiOrbitBranchSelection) -> Self {
        match value {
            FfiOrbitBranchSelection::New { from } => Self::New { from },
            FfiOrbitBranchSelection::Existing { name } => Self::Existing { name },
        }
    }
}

/// Lifecycle state of a pre-warmed clone reservation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiOrbitReservationState {
    Preparing,
    Ready,
    Finalizing,
    Finalized,
    Failed,
    Expired,
    Released,
}

impl From<OrbitReservationState> for FfiOrbitReservationState {
    fn from(value: OrbitReservationState) -> Self {
        match value {
            OrbitReservationState::Preparing => Self::Preparing,
            OrbitReservationState::Ready => Self::Ready,
            OrbitReservationState::Finalizing => Self::Finalizing,
            OrbitReservationState::Finalized => Self::Finalized,
            OrbitReservationState::Failed => Self::Failed,
            OrbitReservationState::Expired => Self::Expired,
            OrbitReservationState::Released => Self::Released,
        }
    }
}

/// Pre-warmed clone reservation returned by [`OrbitCore::reserve_project`] / [`OrbitCore::get_reservation`].
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitReservation {
    pub id: String,
    pub project_id: i64,
    pub instance_id: Option<i64>,
    pub state: FfiOrbitReservationState,
    pub expires_at: Option<String>,
    pub environment_id: Option<String>,
    pub error_code: Option<String>,
    pub has_pairing: bool,
}

impl From<&OrbitReservation> for FfiOrbitReservation {
    fn from(value: &OrbitReservation) -> Self {
        Self {
            id: value.id.clone(),
            project_id: value.project_id,
            instance_id: value.instance_id,
            state: value.state.into(),
            expires_at: value.expires_at.clone(),
            environment_id: value.environment_id.clone(),
            error_code: value.error_code.clone(),
            has_pairing: value.pairing.is_some(),
        }
    }
}

/// Target for [`OrbitCore::start_project_thread`]: either a new clone Instance (optionally
/// finalizing a pre-warmed reservation) or an existing Orbit Instance environment.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FfiOrbitProjectTarget {
    /// Provision a new clone Instance (finalizing `reservation_id` when supplied and ready).
    NewInstance {
        project_id: i64,
        /// Custom instance name; if `None`, derived from the first message and checked for fit.
        instance_name: Option<String>,
        /// Pre-warmed reservation id from [`OrbitCore::reserve_project`].
        reservation_id: Option<String>,
        /// Branch selection; `None` clones the project's default branch.
        branch: Option<FfiOrbitBranchSelection>,
    },
    /// Start the thread inside an existing Orbit Instance environment (waking it if stopped).
    ExistingInstance {
        environment_id: String,
        /// Ignored, kept for binding compatibility: the connection opens only with the held
        /// session the Hub confirms.
        cached_bearer: Option<String>,
    },
}

/// Result of starting a General or Orbit Project thread, carrying the new thread id, which Orbit
/// environment it lives on, and the connected [`ConnCore`] handle ready to render it.
#[derive(Clone, Debug, uniffi::Record)]
pub struct FfiStartedOrbitThread {
    pub thread_id: String,
    pub environment_id: String,
    pub server_url: String,
    pub project_id: String,
    pub instance_id: Option<i64>,
    pub instance_name: Option<String>,
    pub core: Arc<ConnCore>,
}

// ---------------------------------------------------------------------------
// Tasks Board, Detail, Insights & Realtime FFI types
// ---------------------------------------------------------------------------

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum, serde::Serialize, serde::Deserialize,
)]
pub enum FfiTaskStatus {
    Backlog,
    Todo,
    Reserved,
    Running,
    Reviewing,
    Settling,
    WaitingForReview,
    Completed,
    Failed,
    Cancelled,
}

impl From<TaskStatus> for FfiTaskStatus {
    fn from(value: TaskStatus) -> Self {
        match value {
            TaskStatus::Backlog => Self::Backlog,
            TaskStatus::Todo => Self::Todo,
            TaskStatus::Reserved => Self::Reserved,
            TaskStatus::Running => Self::Running,
            TaskStatus::Reviewing => Self::Reviewing,
            TaskStatus::Settling => Self::Settling,
            TaskStatus::WaitingForReview => Self::WaitingForReview,
            TaskStatus::Completed => Self::Completed,
            TaskStatus::Failed => Self::Failed,
            TaskStatus::Cancelled => Self::Cancelled,
        }
    }
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum, serde::Serialize, serde::Deserialize,
)]
pub enum FfiTaskLane {
    Backlog,
    Todo,
    InProgress,
    Done,
}

impl From<TaskLane> for FfiTaskLane {
    fn from(value: TaskLane) -> Self {
        match value {
            TaskLane::Backlog => Self::Backlog,
            TaskLane::Todo => Self::Todo,
            TaskLane::InProgress => Self::InProgress,
            TaskLane::Done => Self::Done,
        }
    }
}

impl From<FfiTaskLane> for TaskLane {
    fn from(value: FfiTaskLane) -> Self {
        match value {
            FfiTaskLane::Backlog => Self::Backlog,
            FfiTaskLane::Todo => Self::Todo,
            FfiTaskLane::InProgress => Self::InProgress,
            FfiTaskLane::Done => Self::Done,
        }
    }
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum, serde::Serialize, serde::Deserialize,
)]
pub enum FfiTaskLabelTone {
    Info,
    Warning,
    Destructive,
    Muted,
}

impl From<TaskLabelTone> for FfiTaskLabelTone {
    fn from(value: TaskLabelTone) -> Self {
        match value {
            TaskLabelTone::Info => Self::Info,
            TaskLabelTone::Warning => Self::Warning,
            TaskLabelTone::Destructive => Self::Destructive,
            TaskLabelTone::Muted => Self::Muted,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiStatusTone {
    Success,
    Info,
    Warning,
    Destructive,
    Muted,
}

impl From<StatusTone> for FfiStatusTone {
    fn from(value: StatusTone) -> Self {
        match value {
            StatusTone::Success => Self::Success,
            StatusTone::Info => Self::Info,
            StatusTone::Warning => Self::Warning,
            StatusTone::Destructive => Self::Destructive,
            StatusTone::Muted => Self::Muted,
        }
    }
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum, serde::Serialize, serde::Deserialize,
)]
pub enum FfiAttentionKind {
    Question,
    Failure,
    Direction,
    Observation,
    RemovalFailure,
}

impl From<AttentionKind> for FfiAttentionKind {
    fn from(value: AttentionKind) -> Self {
        match value {
            AttentionKind::Question => Self::Question,
            AttentionKind::Failure => Self::Failure,
            AttentionKind::Direction => Self::Direction,
            AttentionKind::Observation => Self::Observation,
            AttentionKind::RemovalFailure => Self::RemovalFailure,
        }
    }
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum, serde::Serialize, serde::Deserialize,
)]
pub enum FfiPullRequestState {
    Open,
    Merged,
    Closed,
}

impl From<PullRequestState> for FfiPullRequestState {
    fn from(value: PullRequestState) -> Self {
        match value {
            PullRequestState::Open => Self::Open,
            PullRequestState::Merged => Self::Merged,
            PullRequestState::Closed => Self::Closed,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiAgentRole {
    Implementer,
    Reviewer,
    Unknown,
}

impl From<AgentRole> for FfiAgentRole {
    fn from(value: AgentRole) -> Self {
        match value {
            AgentRole::Implementer => Self::Implementer,
            AgentRole::Reviewer => Self::Reviewer,
            AgentRole::Unknown => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiAgentState {
    Idle,
    Working,
    AskingForInput,
    AwaitingApproval,
    Stopped,
    Done,
    Failed,
    Unknown,
}

impl From<AgentState> for FfiAgentState {
    fn from(value: AgentState) -> Self {
        match value {
            AgentState::Idle => Self::Idle,
            AgentState::Working => Self::Working,
            AgentState::AskingForInput => Self::AskingForInput,
            AgentState::AwaitingApproval => Self::AwaitingApproval,
            AgentState::Stopped => Self::Stopped,
            AgentState::Done => Self::Done,
            AgentState::Failed => Self::Failed,
            AgentState::Unknown => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiImplementerMode {
    PerSubtask,
    Shared,
    Task,
}

impl From<ImplementerMode> for FfiImplementerMode {
    fn from(value: ImplementerMode) -> Self {
        match value {
            ImplementerMode::PerSubtask => Self::PerSubtask,
            ImplementerMode::Shared => Self::Shared,
            ImplementerMode::Task => Self::Task,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum, serde::Serialize, serde::Deserialize)]
pub enum FfiTaskEnvironmentState {
    NotStarted,
    Disposed,
    Stopped,
    Unreachable,
    Ready { environment_id: String },
}

impl From<TaskEnvironment> for FfiTaskEnvironmentState {
    fn from(value: TaskEnvironment) -> Self {
        match value {
            TaskEnvironment::NotStarted => Self::NotStarted,
            TaskEnvironment::Disposed => Self::Disposed,
            TaskEnvironment::Stopped => Self::Stopped,
            TaskEnvironment::Unreachable => Self::Unreachable,
            TaskEnvironment::Ready { environment_id } => Self::Ready { environment_id },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiInsightsPeriod {
    Day,
    Week,
    Month,
}

impl From<InsightsPeriod> for FfiInsightsPeriod {
    fn from(value: InsightsPeriod) -> Self {
        match value {
            InsightsPeriod::Day => Self::Day,
            InsightsPeriod::Week => Self::Week,
            InsightsPeriod::Month => Self::Month,
        }
    }
}

impl From<FfiInsightsPeriod> for InsightsPeriod {
    fn from(value: FfiInsightsPeriod) -> Self {
        match value {
            FfiInsightsPeriod::Day => Self::Day,
            FfiInsightsPeriod::Week => Self::Week,
            FfiInsightsPeriod::Month => Self::Month,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiInsightId {
    Completed,
    Spent,
    Tokens,
    Wasted,
    Delivery,
    FirstPass,
    MergeWait,
    ReviewRounds,
}

impl From<InsightId> for FfiInsightId {
    fn from(value: InsightId) -> Self {
        match value {
            InsightId::Completed => Self::Completed,
            InsightId::Spent => Self::Spent,
            InsightId::Tokens => Self::Tokens,
            InsightId::Wasted => Self::Wasted,
            InsightId::Delivery => Self::Delivery,
            InsightId::FirstPass => Self::FirstPass,
            InsightId::MergeWait => Self::MergeWait,
            InsightId::ReviewRounds => Self::ReviewRounds,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiChangeTone {
    Good,
    Bad,
    Neutral,
}

impl From<ChangeTone> for FfiChangeTone {
    fn from(value: ChangeTone) -> Self {
        match value {
            ChangeTone::Good => Self::Good,
            ChangeTone::Bad => Self::Bad,
            ChangeTone::Neutral => Self::Neutral,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiTasksLiveStatus {
    Connecting,
    Live,
    Polling,
}

impl From<TasksLiveStatus> for FfiTasksLiveStatus {
    fn from(value: TasksLiveStatus) -> Self {
        match value {
            TasksLiveStatus::Connecting => Self::Connecting,
            TasksLiveStatus::Live => Self::Live,
            TasksLiveStatus::Polling => Self::Polling,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiTaskAttention {
    pub kind: FfiAttentionKind,
    pub question: Option<String>,
    pub reason: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub since: Option<String>,
}

impl From<&TaskAttention> for FfiTaskAttention {
    fn from(value: &TaskAttention) -> Self {
        Self {
            kind: value.kind.into(),
            question: value.question.clone(),
            reason: value.reason.clone(),
            message: value.message.clone(),
            since: value.since.clone(),
        }
    }
}

/// Power of the task's reserved Instance as reported by Hub.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum, serde::Serialize, serde::Deserialize,
)]
pub enum FfiTaskPower {
    Unknown,
    Awake,
    Asleep,
}

impl From<TaskPower> for FfiTaskPower {
    fn from(value: TaskPower) -> Self {
        match value {
            TaskPower::Unknown => Self::Unknown,
            TaskPower::Awake => Self::Awake,
            TaskPower::Asleep => Self::Asleep,
        }
    }
}

/// Setup of the task's reserved Instance as reported by Hub.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum, serde::Serialize, serde::Deserialize,
)]
pub enum FfiTaskSetup {
    Unknown,
    Ready,
    NotReady,
}

impl From<TaskSetup> for FfiTaskSetup {
    fn from(value: TaskSetup) -> Self {
        match value {
            TaskSetup::Unknown => Self::Unknown,
            TaskSetup::Ready => Self::Ready,
            TaskSetup::NotReady => Self::NotReady,
        }
    }
}

/// Conn Server availability according to Hub records.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum, serde::Serialize, serde::Deserialize,
)]
pub enum FfiTaskConnServer {
    Unknown,
    Unavailable,
    Usable,
}

impl From<TaskConnServer> for FfiTaskConnServer {
    fn from(value: TaskConnServer) -> Self {
        match value {
            TaskConnServer::Unknown => Self::Unknown,
            TaskConnServer::Unavailable => Self::Unavailable,
            TaskConnServer::Usable => Self::Usable,
        }
    }
}

/// Recognised lifecycle transitions offered by Hub on a task read.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum, serde::Serialize, serde::Deserialize,
)]
pub enum FfiTaskAction {
    MoveToTodo,
    Start,
    Complete,
    Cancel,
    RequestChanges,
}

impl From<TaskAction> for FfiTaskAction {
    fn from(value: TaskAction) -> Self {
        match value {
            TaskAction::MoveToTodo => Self::MoveToTodo,
            TaskAction::Start => Self::Start,
            TaskAction::Complete => Self::Complete,
            TaskAction::Cancel => Self::Cancel,
            TaskAction::RequestChanges => Self::RequestChanges,
        }
    }
}

/// Authoritative read-only Hub snapshot for a task.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiHubTaskState {
    pub power: FfiTaskPower,
    pub setup: FfiTaskSetup,
    pub conn_server: FfiTaskConnServer,
    /// Hub's admitted transitions in Hub order, unfiltered. An empty list grants nothing.
    pub available_actions: Vec<FfiTaskAction>,
    /// The current verified approval while Hub offers `RequestChanges`, exactly as Hub sent it.
    #[serde(default)]
    pub review_approval_id: Option<String>,
}

impl From<&HubTaskState> for FfiHubTaskState {
    fn from(value: &HubTaskState) -> Self {
        Self {
            power: value.power.into(),
            setup: value.setup.into(),
            conn_server: value.conn_server.into(),
            available_actions: value
                .available_actions
                .iter()
                .copied()
                .map(Into::into)
                .collect(),
            review_approval_id: value.review_approval_id.clone(),
        }
    }
}

/// One reason a backlog task cannot move to todo yet, as reported by Hub.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiTaskReadinessIssue {
    pub code: String,
    pub message: String,
}

impl From<&TaskReadinessIssue> for FfiTaskReadinessIssue {
    fn from(value: &TaskReadinessIssue) -> Self {
        Self {
            code: value.code.clone(),
            message: value.message.clone(),
        }
    }
}

/// Hub readiness check for moving a backlog task to todo.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiTaskTodoReadiness {
    pub ready: bool,
    pub issues: Vec<FfiTaskReadinessIssue>,
}

impl From<&TaskTodoReadiness> for FfiTaskTodoReadiness {
    fn from(value: &TaskTodoReadiness) -> Self {
        Self {
            ready: value.ready,
            issues: value.issues.iter().map(Into::into).collect(),
        }
    }
}

/// Why a requested task start is waiting in Hub.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiTaskStartWaiting {
    pub code: String,
    pub message: String,
    pub since: Option<String>,
    pub position: Option<i64>,
}

impl From<&TaskStartWaiting> for FfiTaskStartWaiting {
    fn from(value: &TaskStartWaiting) -> Self {
        Self {
            code: value.code.clone(),
            message: value.message.clone(),
            since: value.since.clone(),
            position: value.position,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiTaskProject {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub code: Option<String>,
}

impl From<&TaskProject> for FfiTaskProject {
    fn from(value: &TaskProject) -> Self {
        Self {
            id: value.id,
            slug: value.slug.clone(),
            name: value.name.clone(),
            code: value.code.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiTaskWorkspace {
    pub instance_id: i64,
    pub name: String,
    pub status: String,
    pub power_state: Option<FfiOrbitPowerState>,
    pub node_id: Option<i64>,
    pub node_name: Option<String>,
    pub branch: Option<String>,
    pub conn_environment_id: Option<String>,
}

impl From<&TaskWorkspace> for FfiTaskWorkspace {
    fn from(value: &TaskWorkspace) -> Self {
        Self {
            instance_id: value.instance_id,
            name: value.name.clone(),
            status: value.status.clone(),
            power_state: value.power_state.map(Into::into),
            node_id: value.node.as_ref().map(|n| n.id),
            node_name: value.node.as_ref().map(|n| n.name.clone()),
            branch: value.branch.clone(),
            conn_environment_id: value.conn_environment_id.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiTaskPullRequest {
    pub number: i64,
    pub url: String,
    pub state: Option<FfiPullRequestState>,
}

impl From<&TaskPullRequest> for FfiTaskPullRequest {
    fn from(value: &TaskPullRequest) -> Self {
        Self {
            number: value.number,
            url: value.url.clone(),
            state: value.state.map(Into::into),
        }
    }
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize,
)]
pub struct FfiSubtaskCounts {
    pub total: i64,
    pub todo: i64,
    pub running: i64,
    pub completed: i64,
    pub failed: i64,
    pub cancelled: i64,
}

impl From<SubtaskCounts> for FfiSubtaskCounts {
    fn from(value: SubtaskCounts) -> Self {
        Self {
            total: value.total,
            todo: value.todo,
            running: value.running,
            completed: value.completed,
            failed: value.failed,
            cancelled: value.cancelled,
        }
    }
}

/// One Orbit Task card summary for the board and detail header.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiTaskSummary {
    pub id: i64,
    pub title: String,
    pub status: FfiTaskStatus,
    pub status_text: String,
    pub lane: FfiTaskLane,
    pub label: Option<String>,
    pub label_tone: Option<FfiTaskLabelTone>,
    pub card_detail: String,
    #[serde(default)]
    pub instance_id: Option<i64>,
    #[serde(default)]
    pub needs_attention: bool,
    pub attention: Option<FfiTaskAttention>,
    #[serde(default)]
    pub todo_readiness: Option<FfiTaskTodoReadiness>,
    #[serde(default)]
    pub start_waiting: Option<FfiTaskStartWaiting>,
    /// When Save and start (or a later start) asked for this task to start, while it waits for
    /// its Instance. `None` when no start is pending, or the Hub predates it.
    #[serde(default)]
    pub start_requested_at: Option<String>,
    #[serde(default)]
    pub hub: Option<FfiHubTaskState>,
    pub project: FfiTaskProject,
    pub workspace: Option<FfiTaskWorkspace>,
    pub environment: FfiTaskEnvironmentState,
    pub pull_request: Option<FfiTaskPullRequest>,
    pub subtask_counts: FfiSubtaskCounts,
    pub created_at: String,
    pub updated_at: String,
    pub last_activity_at: Option<String>,
}

impl From<&TaskSummary> for FfiTaskSummary {
    fn from(task: &TaskSummary) -> Self {
        let finer = task.label();
        let hub = task.hub.as_ref().map(FfiHubTaskState::from);
        Self {
            id: task.id,
            title: task.title.clone(),
            status: task.status.into(),
            status_text: task_status_text(task.status).to_owned(),
            lane: task.lane().into(),
            label: finer.map(|l| l.label.to_owned()),
            label_tone: finer.map(|l| l.tone.into()),
            card_detail: task_card_detail(task),
            instance_id: task.instance_id,
            needs_attention: task.needs_attention,
            attention: task.attention.as_ref().map(Into::into),
            todo_readiness: task.todo_readiness.as_ref().map(Into::into),
            start_waiting: task.start_waiting.as_ref().map(Into::into),
            start_requested_at: task.start_requested_at.clone(),
            hub,
            project: (&task.project).into(),
            workspace: task.workspace.as_ref().map(Into::into),
            environment: task.environment().into(),
            pull_request: task.pull_request.as_ref().map(Into::into),
            subtask_counts: task.subtask_counts.into(),
            created_at: task.created_at.clone(),
            updated_at: task.updated_at.clone(),
            last_activity_at: task.last_activity_at.clone(),
        }
    }
}

/// One lane on [`FfiTasksBoard`].
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiTaskBoardLane {
    pub id: FfiTaskLane,
    pub label: String,
    pub total: u32,
    pub tasks: Vec<FfiTaskSummary>,
}

impl From<BoardLane<'_>> for FfiTaskBoardLane {
    fn from(lane: BoardLane<'_>) -> Self {
        Self {
            id: lane.id.into(),
            label: lane.label.to_owned(),
            total: u32::try_from(lane.total).unwrap_or(u32::MAX),
            tasks: lane.tasks.into_iter().map(Into::into).collect(),
        }
    }
}

/// One sparkline point on an [`FfiInsightCard`].
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct FfiInsightTrendPoint {
    pub date: String,
    pub value: f64,
}

impl From<TrendPoint> for FfiInsightTrendPoint {
    fn from(value: TrendPoint) -> Self {
        Self {
            date: value.date,
            value: value.value,
        }
    }
}

/// One KPI insight card in [`FfiTaskInsightsStrip`].
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct FfiInsightCard {
    pub id: FfiInsightId,
    pub label: String,
    pub value: Option<f64>,
    pub formatted_value: Option<String>,
    pub change: Option<f64>,
    pub change_text: Option<String>,
    pub change_tone: FfiChangeTone,
    /// `Some(true)` = down arrow, `Some(false)` = up arrow, `None` = no arrow.
    pub trend_down: Option<bool>,
    pub sparkline: Vec<FfiInsightTrendPoint>,
}

/// KPI strip rendered above the Tasks board.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct FfiTaskInsightsStrip {
    pub period: FfiInsightsPeriod,
    pub cards: Vec<FfiInsightCard>,
}

fn map_insights_strip(insights: &TaskInsights) -> FfiTaskInsightsStrip {
    let cards = INSIGHTS
        .iter()
        .map(|spec| {
            let result = insight_result(Some(insights), spec.id);
            let sparkline = insight_trend(Some(insights), spec.id)
                .unwrap_or_default()
                .into_iter()
                .map(Into::into)
                .collect();
            FfiInsightCard {
                id: spec.id.into(),
                label: spec.label.to_owned(),
                value: result.value,
                formatted_value: result.value.map(|v| format_insight_value(spec.id, v)),
                change: result.change,
                change_text: insight_change_text(*spec, result),
                change_tone: insight_change_tone(*spec, result.change).into(),
                trend_down: insight_change_trend(result.change),
                sparkline,
            }
        })
        .collect();
    FfiTaskInsightsStrip {
        period: insights.period.into(),
        cards,
    }
}

/// Query options for [`OrbitCore::tasks_board`].
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct FfiTasksBoardQuery {
    pub project_id: Option<i64>,
    pub search_query: Option<String>,
    pub hidden_lanes: Vec<FfiTaskLane>,
    pub insights_period: Option<FfiInsightsPeriod>,
    pub limit: Option<u32>,
}

/// Full Tasks board snapshot: lanes with filtered task cards plus the KPI insights strip.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct FfiTasksBoard {
    pub lanes: Vec<FfiTaskBoardLane>,
    pub skipped: u32,
    pub has_more: bool,
    pub insights: Option<FfiTaskInsightsStrip>,
}

#[derive(Clone, Copy, Debug, PartialEq, uniffi::Record)]
pub struct FfiTaskMetrics {
    pub duration_ms: Option<f64>,
    pub tokens: Option<f64>,
    pub lines_added: Option<f64>,
    pub lines_deleted: Option<f64>,
}

impl From<TaskMetrics> for FfiTaskMetrics {
    fn from(value: TaskMetrics) -> Self {
        Self {
            duration_ms: value.duration_ms,
            tokens: value.tokens,
            lines_added: value.lines_added,
            lines_deleted: value.lines_deleted,
        }
    }
}

/// Canonical reference to a Conn conversation linked to an Orbit Task agent.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiConversationRef {
    pub environment_id: String,
    pub thread_id: String,
}

impl From<&ConversationRef> for FfiConversationRef {
    fn from(value: &ConversationRef) -> Self {
        Self {
            environment_id: value.environment_id.clone(),
            thread_id: value.thread_id.clone(),
        }
    }
}

/// One acceptance criterion, in Hub position order.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiTaskObjective {
    pub id: String,
    pub position: u32,
    pub title: String,
    pub area: Option<String>,
    pub verify_note: Option<String>,
    pub requires_hosted_ci: bool,
    pub checked: bool,
}

impl From<TaskObjective> for FfiTaskObjective {
    fn from(objective: TaskObjective) -> Self {
        Self {
            id: objective.id,
            position: objective.position,
            title: objective.title,
            area: objective.area,
            verify_note: objective.verify_note,
            requires_hosted_ci: objective.requires_hosted_ci,
            checked: objective.checked,
        }
    }
}

/// One implementer or reviewer agent row on [`FfiTaskDetail`].
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiTaskAgent {
    pub id: i64,
    pub role: FfiAgentRole,
    pub scope: Option<String>,
    pub subtask_id: Option<i64>,
    pub provider: Option<String>,
    pub driver_kind: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub state: Option<FfiAgentState>,
    pub state_text: String,
    pub state_tone: FfiStatusTone,
    pub created_at: Option<String>,
    pub conversation: Option<FfiConversationRef>,
}

impl From<HubAgent> for FfiTaskAgent {
    fn from(agent: HubAgent) -> Self {
        Self {
            id: agent.id,
            role: agent.role.unwrap_or(AgentRole::Unknown).into(),
            scope: agent.scope,
            subtask_id: agent.subtask_id,
            driver_kind: orbit_agent_driver_kind(agent.provider.as_deref()),
            provider: agent.provider,
            model: agent.model,
            effort: agent.effort,
            state: agent.state.map(Into::into),
            state_text: observed_state_text(agent.state).to_owned(),
            state_tone: observed_state_tone(agent.state).into(),
            created_at: agent.created_at,
            conversation: agent.conn.as_ref().map(Into::into),
        }
    }
}

/// Task detail and the separately fetched Hub roster.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct FfiTaskDetail {
    pub summary: FfiTaskSummary,
    pub brief: String,
    pub implementer_mode: FfiImplementerMode,
    pub metrics: FfiTaskMetrics,
    pub usage_text: String,
    pub usage_description: String,
    pub objectives: Vec<FfiTaskObjective>,
    pub agents_error: Option<String>,
    pub agents: Vec<FfiTaskAgent>,
}

impl From<TaskRecord> for FfiTaskDetail {
    fn from(record: TaskRecord) -> Self {
        let detail = record.detail;
        let usage = task_usage(&detail.metrics);
        let (agents, agents_error) = match record.agents {
            Ok(rows) => (rows.into_iter().map(Into::into).collect(), None),
            Err(_) => (Vec::new(), Some("Could not load agents.".to_owned())),
        };
        Self {
            summary: (&detail.summary).into(),
            implementer_mode: detail.implementer_mode().into(),
            brief: detail.brief,
            metrics: detail.metrics.into(),
            usage_text: usage.text,
            usage_description: usage.description,
            objectives: detail.objectives.into_iter().map(Into::into).collect(),
            agents,
            agents_error,
        }
    }
}

// ---------------------------------------------------------------------------
// Bulk Project, icon and filing sync (`GET /api/v1/project-sync`)
// ---------------------------------------------------------------------------

/// The color of a `lucide` or `monogram` Project icon (mirrors [`ProjectIconColor`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiOrbitProjectIconColor {
    Gray,
    Red,
    Orange,
    Amber,
    Yellow,
    Lime,
    Green,
    Emerald,
    Teal,
    Cyan,
    Sky,
    Blue,
    Indigo,
    Violet,
    Purple,
    Fuchsia,
    Pink,
    Rose,
}

impl From<ProjectIconColor> for FfiOrbitProjectIconColor {
    fn from(color: ProjectIconColor) -> Self {
        match color {
            ProjectIconColor::Gray => Self::Gray,
            ProjectIconColor::Red => Self::Red,
            ProjectIconColor::Orange => Self::Orange,
            ProjectIconColor::Amber => Self::Amber,
            ProjectIconColor::Yellow => Self::Yellow,
            ProjectIconColor::Lime => Self::Lime,
            ProjectIconColor::Green => Self::Green,
            ProjectIconColor::Emerald => Self::Emerald,
            ProjectIconColor::Teal => Self::Teal,
            ProjectIconColor::Cyan => Self::Cyan,
            ProjectIconColor::Sky => Self::Sky,
            ProjectIconColor::Blue => Self::Blue,
            ProjectIconColor::Indigo => Self::Indigo,
            ProjectIconColor::Violet => Self::Violet,
            ProjectIconColor::Purple => Self::Purple,
            ProjectIconColor::Fuchsia => Self::Fuchsia,
            ProjectIconColor::Pink => Self::Pink,
            ProjectIconColor::Rose => Self::Rose,
        }
    }
}

/// A Project's shared icon, exactly as Orbit stores it (mirrors [`OrbitProjectIcon`]).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FfiOrbitProjectIcon {
    Lucide {
        name: String,
        color: FfiOrbitProjectIconColor,
    },
    Emoji {
        emoji: String,
    },
    Monogram {
        text: String,
        color: FfiOrbitProjectIconColor,
    },
}

impl From<OrbitProjectIcon> for FfiOrbitProjectIcon {
    fn from(icon: OrbitProjectIcon) -> Self {
        match icon {
            OrbitProjectIcon::Lucide { name, color } => Self::Lucide {
                name,
                color: color.into(),
            },
            OrbitProjectIcon::Emoji { emoji } => Self::Emoji { emoji },
            OrbitProjectIcon::Monogram { text, color } => Self::Monogram {
                text,
                color: color.into(),
            },
        }
    }
}

/// A Project in a bulk sync snapshot. `icon` is `None` when the Project has no icon or it was
/// cleared; `icon_revision` is what an icon write names as `expected_icon_revision`.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitSyncProject {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub icon: Option<FfiOrbitProjectIcon>,
    pub icon_revision: i64,
}

impl From<ProjectSyncProject> for FfiOrbitSyncProject {
    fn from(project: ProjectSyncProject) -> Self {
        Self {
            id: project.id,
            slug: project.slug,
            name: project.name,
            icon: project.icon.map(Into::into),
            icon_revision: project.icon_revision,
        }
    }
}

/// A General thread filed into a Project.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitThreadFiling {
    pub environment_id: String,
    pub thread_id: String,
    pub project_id: i64,
    pub updated_at: String,
}

impl From<ProjectSyncFiling> for FfiOrbitThreadFiling {
    fn from(filing: ProjectSyncFiling) -> Self {
        Self {
            environment_id: filing.environment_id,
            thread_id: filing.thread_id,
            project_id: filing.project_id,
            updated_at: filing.updated_at,
        }
    }
}

/// A General thread, by environment and thread id.
#[derive(Clone, Debug, PartialEq, Eq, Hash, uniffi::Record)]
pub struct FfiOrbitSyncedThread {
    pub environment_id: String,
    pub thread_id: String,
}

impl From<SyncedThread> for FfiOrbitSyncedThread {
    fn from(thread: SyncedThread) -> Self {
        Self {
            environment_id: thread.environment_id,
            thread_id: thread.thread_id,
        }
    }
}

/// A thread newly filed into `project_id`.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitThreadFiled {
    pub thread: FfiOrbitSyncedThread,
    pub project_id: i64,
}

/// A thread moved from one Project to another.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitThreadReassignment {
    pub thread: FfiOrbitSyncedThread,
    pub from_project_id: i64,
    pub to_project_id: i64,
}

/// A Project whose icon changed; `icon` is `None` when it was cleared.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitProjectIconChange {
    pub project_id: i64,
    pub icon: Option<FfiOrbitProjectIcon>,
    pub icon_revision: i64,
}

/// What a bulk sync changed against the last applied snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitProjectSyncChanges {
    pub filed: Vec<FfiOrbitThreadFiled>,
    pub reassigned: Vec<FfiOrbitThreadReassignment>,
    pub unfiled: Vec<FfiOrbitSyncedThread>,
    pub icons: Vec<FfiOrbitProjectIconChange>,
    pub added_projects: Vec<i64>,
    pub removed_projects: Vec<i64>,
}

impl From<ProjectSyncChanges> for FfiOrbitProjectSyncChanges {
    fn from(changes: ProjectSyncChanges) -> Self {
        Self {
            filed: changes
                .filed
                .into_iter()
                .map(|(thread, project_id)| FfiOrbitThreadFiled {
                    thread: thread.into(),
                    project_id,
                })
                .collect(),
            reassigned: changes
                .reassigned
                .into_iter()
                .map(|r| FfiOrbitThreadReassignment {
                    thread: r.thread.into(),
                    from_project_id: r.from_project_id,
                    to_project_id: r.to_project_id,
                })
                .collect(),
            unfiled: changes.unfiled.into_iter().map(Into::into).collect(),
            icons: changes
                .icons
                .into_iter()
                .map(|c| FfiOrbitProjectIconChange {
                    project_id: c.project_id,
                    icon: c.icon.map(Into::into),
                    icon_revision: c.icon_revision,
                })
                .collect(),
            added_projects: changes.added_projects,
            removed_projects: changes.removed_projects,
        }
    }
}

/// One validated, authoritative snapshot. A thread in a listed `environments` entry with no
/// filing is unfiled; an unlisted environment says nothing about its threads.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitProjectSyncSnapshot {
    pub environments: Vec<String>,
    pub projects: Vec<FfiOrbitSyncProject>,
    pub filings: Vec<FfiOrbitThreadFiling>,
    pub max_projects: u64,
    pub max_filings: u64,
}

impl From<&ProjectSyncSnapshot> for FfiOrbitProjectSyncSnapshot {
    fn from(snapshot: &ProjectSyncSnapshot) -> Self {
        let snapshot = snapshot.clone();
        Self {
            environments: snapshot.environments,
            projects: snapshot.projects.into_iter().map(Into::into).collect(),
            filings: snapshot.filings.into_iter().map(Into::into).collect(),
            max_projects: snapshot.limits.projects as u64,
            max_filings: snapshot.limits.filings as u64,
        }
    }
}

/// The result of [`OrbitCore::sync_projects`]: the applied snapshot and what it changed.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitProjectSync {
    pub snapshot: FfiOrbitProjectSyncSnapshot,
    pub changes: FfiOrbitProjectSyncChanges,
    /// The snapshot was written to the confirmed Project identity cache.
    pub persisted: bool,
}

/// The result of [`OrbitCore::write_project_icon`] that the Hub decided, or that the caller must
/// drop. Refusals before sending, authorization and transport failures are [`FfiError`]s.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FfiOrbitProjectIconWriteOutcome {
    /// The Hub accepted the write: the Project's icon now (`None` after a clear) and the
    /// `icon_revision` the next write names.
    Written {
        icon: Option<FfiOrbitProjectIcon>,
        icon_revision: i64,
    },
    /// `409 project.icon_revision_conflict`: the icon changed in Orbit since the revision the
    /// write named. Nothing was written and nothing is resent. Refresh the Project identity and
    /// let the user save again. `current_revision` is the revision Orbit named, if any; it is
    /// never defaulted.
    Conflict { current_revision: Option<i64> },
    /// The Hub or account changed (sign-out included) while the write ran. Its answer belongs to
    /// the scope before and must not be shown; refresh the Project identity.
    Superseded,
}

// ---------------------------------------------------------------------------
// Top-level pure FFI helpers
// ---------------------------------------------------------------------------

/// Matches a `conn-server` project against an [`FfiOrbitWorkspace`]'s `project_refs` and
/// `project_keys` (wrapping [`conn_orbit::workspace_matches_project`]).
#[must_use]
#[uniffi::export]
pub fn orbit_workspace_matches_project(
    workspace: FfiOrbitWorkspace,
    project_id: String,
    project_title: String,
    workspace_root: String,
) -> bool {
    let ws: OrbitWorkspace = workspace.into();
    workspace_matches_project(&ws, &project_id, &project_title, &workspace_root)
}

/// Derives an Orbit clone Instance name from the thread's first message plus a suffix
/// (wrapping [`conn_orbit::orbit_thread_instance_name`]).
#[must_use]
#[uniffi::export]
pub fn orbit_derive_instance_name(message: String, suffix: String) -> String {
    orbit_thread_instance_name(&message, &suffix, 40)
}

// ---------------------------------------------------------------------------
// OrbitCore UniFFI object
// ---------------------------------------------------------------------------

struct RealtimeHandle {
    /// Keeps the follower alive; the feed and the renewal task hold it weakly.
    follower: Arc<TasksFollower>,
    forward_task: JoinHandle<()>,
    /// Checks the current profile binding; holds the follower only weakly.
    profile_channel_task: JoinHandle<()>,
    renewal_read: Arc<RenewalRead>,
    access: watch::Sender<HubAccess>,
}

impl RealtimeHandle {
    /// One new attempt for the follower and the renewal task. Without a refusal it does nothing.
    fn retry(&self) {
        let retried = self.access.send_if_modified(|access| {
            let refused = std::mem::take(&mut access.refused);
            if refused {
                access.retries = access.retries.wrapping_add(1);
            }
            refused
        });
        if retried {
            self.follower.retry_after_access_refresh();
        }
    }
}

/// Ends the follower with all it started, also the `/me` read it still waits for.
impl Drop for RealtimeHandle {
    fn drop(&mut self) {
        self.forward_task.abort();
        self.profile_channel_task.abort();
        self.renewal_read.stop();
    }
}

/// Whether the Hub refuses this device. While it does, no timer of the follower asks it.
#[derive(Debug, Clone, Copy, Default)]
struct HubAccess {
    refused: bool,
    /// Counts the attempts allowed after a refusal.
    retries: u64,
}

/// The `/me` read the renewal task waits for.
#[derive(Debug, Default)]
struct RenewalRead(Mutex<RenewalReadState>);

#[derive(Debug, Default)]
struct RenewalReadState {
    stopped: bool,
    read: Option<AbortHandle>,
}

impl RenewalRead {
    fn state(&self) -> std::sync::MutexGuard<'_, RenewalReadState> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Keeps `read`, or ends it when the follower stopped meanwhile.
    fn set(&self, read: AbortHandle) {
        let mut state = self.state();
        if state.stopped {
            read.abort();
        } else {
            state.read = Some(read);
        }
    }

    fn stop(&self) {
        let mut state = self.state();
        state.stopped = true;
        if let Some(read) = state.read.take() {
            read.abort();
        }
    }
}

/// How often the app rereads the current profile binding.
const PROFILE_CHANNEL_RENEWAL: Duration = Duration::from_secs(5 * 60);
/// The wait before trying `/conn/me` again after it failed.
const PROFILE_CHANNEL_RETRY: Duration = Duration::from_secs(30);

/// Hands the private profile channel that each `GET /api/v1/conn/me` read returns to the
/// active realtime follower. Any read may rotate the key, so reads run one at a time, each
/// from sending the request to applying its channel: answers apply in the order the Hub
/// served them, and a slow read never moves the follower back to an older key. Only the `/me`
/// read is inside the gate; what a caller reads after it (settings, the fleet) is not.
#[derive(Debug, Default)]
struct ProfileChannelFeed {
    gate: Arc<tokio::sync::Mutex<()>>,
    follower: Mutex<std::sync::Weak<TasksFollower>>,
}

impl ProfileChannelFeed {
    /// `GET /api/v1/conn/me`, and its channel to the active follower before the next read
    /// may start.
    ///
    /// Cancel-safe once sent: waiting for the gate can be cancelled, but the read itself runs
    /// in its own task that owns the gate. A caller that is dropped or aborted mid-read leaves the
    /// request to finish and apply its channel to the follower attached by then, so no later read
    /// overtakes a request the Hub may still be serving. Only a follower's own read ends with it
    /// ([`Self::renew`]). The task holds only the client, the feed and the gate, never the
    /// `OrbitCore`.
    async fn read_me(
        self: &Arc<Self>,
        client: &OrbitProfileClient,
    ) -> conn_orbit::profile::ProfileResult<OrbitNode> {
        Self::answer(self.start_read(client).await).await
    }

    /// [`Self::read_me`] for the renewal task of a follower. The read ends with the follower.
    async fn renew(
        self: &Arc<Self>,
        client: &OrbitProfileClient,
        renewal: &RenewalRead,
    ) -> conn_orbit::profile::ProfileResult<OrbitNode> {
        let read = self.start_read(client).await;
        renewal.set(read.abort_handle());
        Self::answer(read).await
    }

    /// Sends the read once the one before it is done.
    async fn start_read(
        self: &Arc<Self>,
        client: &OrbitProfileClient,
    ) -> JoinHandle<conn_orbit::profile::ProfileResult<OrbitNode>> {
        let turn = Arc::clone(&self.gate).lock_owned().await;
        let (feed, client) = (Arc::clone(self), client.clone());
        let asking = self.attached().map(|follower| {
            let attempt = follower.attempt();
            (Arc::downgrade(&follower), attempt)
        });
        tokio::spawn(async move {
            let _turn = turn;
            let node = match client.me().await {
                Ok(node) => node,
                Err(error) => {
                    // Whoever asked: the follower that ran then reports it and asks no more.
                    if let conn_orbit::ProfileError::Hub { code, status, .. } = &error
                        && let Some(reason) = device_refusal(*status, code)
                        && let Some((follower, attempt)) = asking
                        && let Some(follower) = follower.upgrade()
                    {
                        follower.refused(attempt, reason);
                    }
                    return Err(error);
                }
            };
            if let Some(follower) = feed.attached() {
                follower.set_profile_channel(node.profile_channel.clone());
                follower.set_profile_id(node.profile.as_ref().map(|profile| profile.id));
            }
            Ok(node)
        })
    }

    async fn answer(
        read: JoinHandle<conn_orbit::profile::ProfileResult<OrbitNode>>,
    ) -> conn_orbit::profile::ProfileResult<OrbitNode> {
        read.await.unwrap_or_else(|error| {
            Err(conn_orbit::profile::ProfileError::Unreachable(
                error.to_string(),
            ))
        })
    }

    fn attached(&self) -> Option<Arc<TasksFollower>> {
        self.follower.lock().ok().and_then(|weak| weak.upgrade())
    }

    /// The follower that later answers go to. `start_realtime` calls it under the realtime
    /// lock, with the handle it installs.
    fn attach(&self, follower: &Arc<TasksFollower>) {
        if let Ok(mut current) = self.follower.lock() {
            *current = Arc::downgrade(follower);
        }
    }
}

/// UniFFI handle to the Orbit Hub client, realtime follower, and shared Tokio runtime handle.
#[derive(uniffi::Object)]
pub struct OrbitCore {
    runtime_handle: tokio::runtime::Handle,
    transport: Arc<dyn HubTransport>,
    realtime: Mutex<Option<RealtimeHandle>>,
    profile_channels: Arc<ProfileChannelFeed>,
    /// Holds the last valid bulk Project sync snapshot across [`OrbitCore::sync_projects`] calls,
    /// and the confirmed Project identity cache it feeds (`crate::project_sync`).
    pub(crate) project_sync: CachedProjectSync,
    /// The panel bridge [`OrbitCore::panel_bridge_send`] relays through.
    panel_bridge: Arc<PanelBridge>,
}

impl fmt::Debug for OrbitCore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OrbitCore").finish_non_exhaustive()
    }
}

impl Drop for OrbitCore {
    fn drop(&mut self) {
        self.stop_realtime();
    }
}

fn new_idempotency_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mixed = ((nanos as u64) ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)) & 0x00ff_ffff;
    format!("{mixed:06x}")
}

fn new_idempotency_key(prefix: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    format!("conn-ios:{prefix}:{millis}:{seq}")
}

impl OrbitCore {
    /// Internal constructor injecting a custom [`HubTransport`] for unit tests.
    #[cfg(test)]
    pub(crate) fn with_transport(transport: Arc<dyn HubTransport>) -> Result<Arc<Self>, FfiError> {
        Self::with_transport_and_hub(
            transport,
            conn_orbit::panels::bridge_guard::HubIdentity::fixed(&["https://hub.orbit"], &[]),
        )
    }

    /// [`Self::with_transport`] with the Hub identity the panel bridge screens against.
    #[cfg(test)]
    pub(crate) fn with_transport_and_hub(
        transport: Arc<dyn HubTransport>,
        hub: conn_orbit::panels::bridge_guard::HubIdentity,
    ) -> Result<Arc<Self>, FfiError> {
        let runtime_handle = crate::shared_runtime()?.handle().clone();
        Ok(Self::on_runtime(runtime_handle, transport, hub))
    }

    /// [`Self::with_transport_and_hub`] on the given runtime, such as one whose clock stands still.
    #[cfg(test)]
    fn on_runtime(
        runtime_handle: tokio::runtime::Handle,
        transport: Arc<dyn HubTransport>,
        hub: conn_orbit::panels::bridge_guard::HubIdentity,
    ) -> Arc<Self> {
        Arc::new(Self {
            runtime_handle,
            project_sync: CachedProjectSync::new(
                Arc::clone(&transport),
                ProjectIdentityCache::memory_only(),
            ),
            transport,
            realtime: Mutex::new(None),
            profile_channels: Arc::default(),
            panel_bridge: Arc::new(PanelBridge::new(hub)),
        })
    }

    fn install_follower(&self, listener: Arc<dyn OrbitListener>) {
        // One lifecycle lock across making the follower, attaching it to the profile feed and
        // installing its handle, so two concurrent starts can never leave the feed pointing
        // at a follower whose handle the other start replaced. Nothing here awaits.
        let mut slot = self
            .realtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tasks_client = self.tasks_client();
        let mut invalidations = tasks_client.subscribe();
        let (access, mut access_rx) = watch::channel(HubAccess::default());
        // The listener hears of a refusal where it hears of all else, never on the follower's task.
        let (refused, mut refusals) = mpsc::unbounded_channel();
        let refused_access = access.clone();
        let follower = Arc::new(follow_orbit_tasks_with_refusal(
            &self.runtime_handle,
            tasks_client,
            move |reason| {
                refused_access.send_modify(|access| access.refused = true);
                let _ = refused.send(conn_orbit::OrbitErrorReason::from(reason));
            },
        ));
        let mut status_rx = follower.status();
        let mut events_rx = follower.subscribe_events();

        // A binding changed elsewhere needs a fresh grant. All /me reads reach the follower
        // through the same ordered feed.
        let profile_client = self.profile_client();
        let feed = Arc::clone(&self.profile_channels);
        // Attached before the renewal task starts, so its first read reaches this follower.
        feed.attach(&follower);
        let weak_follower = Arc::downgrade(&follower);
        let renewal_read = Arc::new(RenewalRead::default());
        let renewal = Arc::clone(&renewal_read);
        let profile_channel_task = self.runtime_handle.spawn(async move {
            loop {
                let asked = access_rx.borrow_and_update().retries;
                let answer = feed.renew(&profile_client, &renewal).await;
                if weak_follower.strong_count() == 0 {
                    return;
                }
                let wait = match answer {
                    Ok(_) => PROFILE_CHANNEL_RENEWAL,
                    Err(_) => PROFILE_CHANNEL_RETRY,
                };
                // A refusal, which the follower reports also when `/me` met it, ends the timer until one
                // more attempt is allowed.
                let refused_or_retried = tokio::time::timeout(wait, async {
                    let _ = access_rx
                        .wait_for(|access| access.refused || access.retries != asked)
                        .await;
                })
                .await
                .is_ok();
                if refused_or_retried {
                    let _ = access_rx.wait_for(|access| !access.refused).await;
                }
            }
        });

        let forward_task = self.runtime_handle.spawn(async move {
            let initial = *status_rx.borrow_and_update();
            listener.on_realtime_status(initial.into());
            loop {
                tokio::select! {
                    inv = invalidations.recv() => match inv {
                        Ok(TasksInvalidation::List) => listener.on_tasks_changed(None),
                        Ok(TasksInvalidation::Task(id)) => listener.on_tasks_changed(Some(id)),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            listener.on_tasks_changed(None);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                    changed = status_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let next = *status_rx.borrow_and_update();
                        listener.on_realtime_status(next.into());
                    },
                    Some(reason) = refusals.recv() => listener.on_refused(reason.into()),
                    ev = events_rx.recv() => match ev {
                        Ok(OrbitRealtimeEvent::FleetChanged) => listener.on_fleet_changed(),
                        Ok(OrbitRealtimeEvent::ProfileChanged) => listener.on_profile_changed(),
                        Ok(OrbitRealtimeEvent::PullRequestsInvalidated) => {
                            listener.on_pull_requests_changed();
                        }
                        // iPhone annotation consumers subscribe in a later slice.
                        Ok(OrbitRealtimeEvent::AnnotationsInvalidated) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            listener.on_fleet_changed();
                            listener.on_profile_changed();
                            listener.on_pull_requests_changed();
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                }
            }
        });

        let handle = RealtimeHandle {
            follower,
            forward_task,
            profile_channel_task,
            renewal_read,
            access,
        };
        let previous = slot.replace(handle);
        drop(slot);
        // The replaced follower and its tasks stop outside the lock.
        drop(previous);
    }

    /// Reads `GET /conn/me` and the Hub identity of the connection that answered it, read right
    /// after the answer: the scope a live, verified Hub answer confirms. `None` scope when the
    /// connection named no Hub (no verified TLS chain with a Fleet CA key id) or the answer named
    /// no Node.
    pub(crate) async fn confirmed_scope(
        &self,
    ) -> Result<Option<crate::project_sync::ConfirmedScope>, conn_orbit::profile::ProfileError>
    {
        let client = self.profile_client();
        let feed = Arc::clone(&self.profile_channels);
        self.runtime_handle
            .spawn(async move {
                let node = feed.read_me(&client).await?;
                Ok(client.hub_identity().and_then(|hub| {
                    crate::project_sync::ConfirmedScope::of(&hub, node.id, &node.name)
                }))
            })
            .await
            .unwrap_or_else(|error| {
                Err(conn_orbit::profile::ProfileError::Unreachable(
                    error.to_string(),
                ))
            })
    }

    /// The runtime Orbit work runs on.
    pub(crate) fn handle(&self) -> tokio::runtime::Handle {
        self.runtime_handle.clone()
    }

    fn profile_client(&self) -> OrbitProfileClient {
        OrbitProfileClient::new(Arc::clone(&self.transport))
    }

    pub(crate) fn fleet_client(&self) -> OrbitFleetClient {
        OrbitFleetClient::new(Arc::clone(&self.transport))
    }

    pub(crate) fn tasks_client(&self) -> OrbitTasksClient {
        OrbitTasksClient::new(Arc::clone(&self.transport))
    }

    fn pull_requests_client(&self) -> OrbitPullRequestsClient {
        OrbitPullRequestsClient::new(Arc::clone(&self.transport))
    }

    fn thread_start_client(&self) -> OrbitThreadStartClient {
        OrbitThreadStartClient::new(Arc::clone(&self.transport))
    }

    pub(crate) async fn spawn_on_rt<F, T>(&self, fut: F) -> Result<T, FfiError>
    where
        F: std::future::Future<Output = Result<T, FfiError>> + Send + 'static,
        T: Send + 'static,
    {
        self.runtime_handle
            .spawn(fut)
            .await
            .map_err(|_| FfiError::Closed)?
    }

    /// [`Self::spawn_on_rt`] for a read the caller may abandon: dropping the returned future
    /// aborts the task, so a cancelled held-session read sends nothing more.
    pub(crate) async fn spawn_cancellable_on_rt<F, T>(&self, fut: F) -> Result<T, FfiError>
    where
        F: std::future::Future<Output = Result<T, FfiError>> + Send + 'static,
        T: Send + 'static,
    {
        struct AbortOnDrop<T>(JoinHandle<T>);
        impl<T> Drop for AbortOnDrop<T> {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let mut task = AbortOnDrop(self.runtime_handle.spawn(fut));
        (&mut task.0).await.map_err(|_| FfiError::Closed)?
    }

    /// [`OrbitCore::connect_environment`] for an environment whose Instance the caller knows:
    /// a hold Operation must then name that Instance.
    ///
    /// The connection opens only with the held session the Hub confirms now
    /// ([`OrbitFleetClient::resolve_environment_connect_for`]).
    pub(crate) async fn connect_environment_for(
        &self,
        server_id: String,
        instance_id: Option<i64>,
        listener: Arc<dyn CoreListener>,
    ) -> Result<Arc<ConnCore>, FfiError> {
        self.connect_environment_or_saved(server_id, instance_id, None, listener)
            .await
            .map_err(|err| err.error)
    }

    /// Connects with the held session the Hub confirms for `server_id`, or with `saved` when the
    /// Hub cannot confirm for a reason that may pass (the Hub is unreachable, a TLS failure,
    /// a hold that ran out of time, a server error; [`HubFailure::saved_session_may_stand_in`]).
    ///
    /// `saved` is used only when its server still answers as `server_id`; the Conn Server checks
    /// its bearer as for any connection. A Hub that answers and refuses (no Node, no access, an
    /// unknown environment) is never bypassed.
    pub(crate) async fn connect_environment_or_saved(
        &self,
        server_id: String,
        instance_id: Option<i64>,
        saved: Option<SavedBearer>,
        listener: Arc<dyn CoreListener>,
    ) -> Result<Arc<ConnCore>, HubConnectError> {
        let fleet = self.fleet_client();
        let request = HeldSessionRequest::new(server_id.clone()).with_instance_id(instance_id);
        let resolved = self
            .spawn_cancellable_on_rt(async move {
                Ok(fleet.resolve_environment_connect_for(request).await)
            })
            .await
            .map_err(|err| HubConnectError::other(err, FfiOrbitConnectFailure::PairingRefused))?;
        let hub_error = match resolved {
            Ok(plan) => {
                let (server_url, token) = plan.into_parts();
                return ConnCore::start(
                    server_url.to_string(),
                    FfiCredential::Bearer { token },
                    listener,
                    Some(server_id),
                )
                .map_err(|err| {
                    HubConnectError::other(err, FfiOrbitConnectFailure::PairingRefused)
                });
            }
            Err(err) => err,
        };
        let failure = HubFailure::of(&hub_error);
        if let Some(saved) = saved.filter(|_| failure.saved_session_may_stand_in())
            && let Some(core) = self
                .start_saved(saved, server_id.clone(), Arc::clone(&listener))
                .await
        {
            return Ok(core);
        }
        Err(HubConnectError::hub(&hub_error))
    }

    /// Starts a connection on a saved session when its server still answers as `server_id`.
    async fn start_saved(
        &self,
        saved: SavedBearer,
        server_id: String,
        listener: Arc<dyn CoreListener>,
    ) -> Option<Arc<ConnCore>> {
        let url = saved.server_url.clone();
        let answered = self
            .spawn_on_rt(async move { Ok(crate::session::fetch_environment_id(&url).await) })
            .await
            .ok()
            .flatten();
        if answered.as_deref() != Some(server_id.as_str()) {
            return None;
        }
        ConnCore::start(
            saved.server_url,
            FfiCredential::Bearer {
                token: saved.bearer,
            },
            listener,
            Some(server_id),
        )
        .ok()
    }

    /// Selects the primary Node and connects once the Hub confirms its held session. When the
    /// Hub cannot confirm for a reason that may pass, `saved` reconnects on its own bearer
    /// ([`Self::connect_environment_or_saved`]); a Hub that refuses, or grants no Node, opens
    /// nothing.
    async fn connect_primary_agent_confirmed(
        &self,
        saved: Option<FfiOrbitSession>,
        listener: Arc<dyn CoreListener>,
    ) -> FfiOrbitConnectOutcome {
        let profile = self.profile_client();
        let client = self.fleet_client();
        let feed = Arc::clone(&self.profile_channels);
        let fleet = self
            .spawn_on_rt(async move {
                // Its channel reaches the follower at once: the Node read below may fail. Only
                // the Node registry decides which host Node is this device's, so an Instance or
                // Project registry outage can neither hide its denial nor let a saved bearer in.
                Ok(async {
                    feed.read_me(&profile).await?;
                    client.list_nodes(None).await
                }
                .await)
            })
            .await;
        let saved_server_id = saved.as_ref().map(|s| s.server_id.clone());
        let fleet = match fleet {
            Ok(Ok(fleet)) => fleet,
            Ok(Err(hub_error)) => {
                // The Hub could not answer for a reason that may pass: the saved Node reconnects
                // on its own bearer when its server still answers.
                let failure = HubFailure::of(&hub_error);
                if failure.saved_session_may_stand_in()
                    && let Some(saved) = saved
                {
                    let bearer = SavedBearer {
                        server_url: saved.server_url.clone(),
                        bearer: saved.bearer,
                    };
                    if let Some(core) = self
                        .start_saved(bearer, saved.server_id.clone(), listener)
                        .await
                    {
                        return FfiOrbitConnectOutcome::Connected {
                            core,
                            label: saved.server_url.clone(),
                            server_id: saved.server_id,
                            server_url: saved.server_url,
                        };
                    }
                }
                return HubConnectError::hub(&hub_error).outcome();
            }
            Err(err) => {
                return orbit_connect_failure(&err, FfiOrbitConnectFailure::HubUnreachable);
            }
        };
        let target = select_primary_agent_node(&fleet.nodes, None)
            .cloned()
            .or_else(|| {
                // When Orbit grants host Nodes without marking one `is_primary_agent`, prefer
                // the previously connected host Node if still granted, else pick deterministically.
                let eligible = |node: &&OrbitServerTarget| {
                    node.is_node()
                        && !node.cleanup_pending
                        && node.status == OrbitTargetStatus::Registered
                };
                if let Some(saved_id) = saved_server_id.as_deref()
                    && let Some(matched) = fleet
                        .nodes
                        .iter()
                        .filter(eligible)
                        .find(|node| node.server_id == saved_id)
                {
                    return Some(matched.clone());
                }
                fleet
                    .nodes
                    .iter()
                    .filter(eligible)
                    .min_by_key(|node| (node.label.to_ascii_lowercase(), node.server_id.as_str()))
                    .cloned()
            });
        let Some(target) = target else {
            // The Hub grants no Node: a saved one is no longer this device's to open.
            return FfiOrbitConnectOutcome::failed(FfiOrbitConnectFailure::NoAgentNode, None);
        };
        let label = target.display_title();
        let server_id = target.server_id.clone();
        let saved = saved
            .filter(|s| s.server_id == server_id)
            .map(|s| SavedBearer {
                server_url: s.server_url,
                bearer: s.bearer,
            });
        match self
            .connect_environment_or_saved(server_id.clone(), target.instance_id(), saved, listener)
            .await
        {
            Ok(core) => FfiOrbitConnectOutcome::Connected {
                server_url: core.server_url(),
                core,
                server_id,
                label,
            },
            Err(err) => err.outcome(),
        }
    }
}

#[uniffi::export]
impl OrbitCore {
    /// Creates a new [`OrbitCore`] targeting `hub_url` (or `https://hub.orbit` when
    /// `None`), backed by `rustls-platform-verifier` for macOS Keychain and iOS trust store roots.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::InvalidUrl`] if `hub_url` is not a valid `http://` or `https://`
    /// URL, [`FfiError::Orbit`] if the TLS/HTTP client fails to initialize, or
    /// [`FfiError::Connection`] if the background Tokio runtime cannot be built.
    #[uniffi::constructor]
    pub fn new(hub_url: Option<String>) -> Result<Arc<Self>, FfiError> {
        let hub_client = match hub_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(url) => OrbitHub::with_base_url(url)?,
            None => OrbitHub::new()?,
        };
        let runtime_handle = crate::shared_runtime()?.handle().clone();
        // The panel bridge knows the Hub by the Hub this core targets and the default one.
        let hub = conn_orbit::panels::bridge_guard::HubIdentity::resolving(&[
            hub_client.base_url().as_str(),
            conn_orbit::DEFAULT_ORBIT_HUB_URL,
        ]);
        let transport: Arc<dyn HubTransport> = Arc::new(hub_client);
        Ok(Arc::new(Self {
            runtime_handle,
            project_sync: CachedProjectSync::new(
                Arc::clone(&transport),
                ProjectIdentityCache::memory_only(),
            ),
            transport,
            realtime: Mutex::new(None),
            profile_channels: Arc::default(),
            panel_bridge: Arc::new(PanelBridge::new(hub)),
        }))
    }

    /// Which Hub and profile this device is bound to now: one `GET /api/v1/conn/me` read, and the
    /// Hub identity of the connection that answered it, read right after the answer
    /// ([`conn_orbit::hub::HubTransport::hub_identity`]). The Hub identity tells Hubs that
    /// share a Hub origin apart; it is `None` when the connection named no Hub (no verified
    /// TLS chain with a Fleet CA key id).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn orbit_binding(&self) -> Result<FfiOrbitBinding, FfiError> {
        let client = self.profile_client();
        let feed = Arc::clone(&self.profile_channels);
        self.spawn_on_rt(async move {
            let node = feed.read_me(&client).await.map_err(FfiError::from)?;
            Ok(FfiOrbitBinding {
                hub_identity: client.hub_identity(),
                profile_id: node.profile.as_ref().map(|profile| profile.id),
            })
        })
        .await
    }

    /// Reads the caller's Orbit Node identity (`GET /api/v1/conn/me`), proving WireGuard
    /// reachability without credentials.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn me(&self) -> Result<FfiOrbitMe, FfiError> {
        let client = self.profile_client();
        let feed = Arc::clone(&self.profile_channels);
        let node = self
            .spawn_on_rt(async move {
                // A read may rotate the key: the live follower moves to it at once.
                feed.read_me(&client).await.map_err(FfiError::from)
            })
            .await?;
        Ok(node.into())
    }

    /// Lists Conn Servers reported by the Orbit fleet.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn fleet(&self) -> Result<Vec<FfiOrbitEnvironment>, FfiError> {
        let client = self.fleet_client();
        self.spawn_on_rt(async move {
            let fleet = client.list_fleet(None).await.map_err(FfiError::from)?;
            let envs = fleet
                .nodes
                .iter()
                .chain(fleet.instances.iter())
                .map(|target| map_orbit_environment(target, false))
                .collect();
            Ok(envs)
        })
        .await
    }

    /// Selects the primary Orbit `agent`-role Node (`select_primary_agent_node` with `None`
    /// because the iPhone does not host `conn-server`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn primary_agent(&self) -> Result<Option<FfiOrbitEnvironment>, FfiError> {
        let client = self.fleet_client();
        self.spawn_on_rt(async move {
            let fleet = client.list_fleet(None).await.map_err(FfiError::from)?;
            Ok(select_primary_agent_node(&fleet.nodes, None)
                .map(|target| map_orbit_environment(target, false)))
        })
        .await
    }

    /// Connects with the held session the Hub confirms for `server_id`. `cached_bearer` is
    /// ignored and kept only for binding compatibility: a saved bearer never opens a connection.
    pub async fn connect_environment(
        &self,
        server_id: String,
        cached_bearer: Option<String>,
        listener: Arc<dyn CoreListener>,
    ) -> Result<Arc<ConnCore>, FfiError> {
        drop(cached_bearer);
        self.connect_environment_for(server_id, None, listener)
            .await
    }

    /// The app's launch path (`docs/scope.md` §5.4): selects the primary `agent`-role Node and
    /// connects once the Hub confirms its held session. `saved` breaks a tie between granted
    /// Nodes. When the Hub cannot confirm for a reason that may pass (unreachable, TLS, a hold
    /// that ran out of time, a server error), `saved` reconnects on its own bearer if its server
    /// still answers as that Node; a Hub that refuses or grants no Node opens nothing.
    pub async fn connect_primary_agent(
        &self,
        saved: Option<FfiOrbitSession>,
        listener: Arc<dyn CoreListener>,
    ) -> FfiOrbitConnectOutcome {
        self.connect_primary_agent_confirmed(saved, listener).await
    }

    /// Wakes a stopped Orbit Instance (`POST /api/v1/instances/{instance_id}/wake`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn wake_instance(&self, instance_id: i64) -> Result<Option<i64>, FfiError> {
        let client = self.fleet_client();
        self.spawn_on_rt(async move {
            // The installed Swift ABI has a nullable numeric Operation ID. Omega uses UUIDs.
            client
                .wake_and_wait_instance(instance_id)
                .await
                .map_err(FfiError::from)?;
            Ok(None)
        })
        .await
    }

    /// Lists Orbit profiles (`GET /api/v1/conn/profiles`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn profiles(&self) -> Result<Vec<FfiOrbitProfile>, FfiError> {
        let client = self.profile_client();
        self.spawn_on_rt(async move {
            let list = client.profiles().await.map_err(FfiError::from)?;
            Ok(list.into_iter().map(Into::into).collect())
        })
        .await
    }

    /// Reads workspaces and appearance settings for `profile_id` (`GET /api/v1/conn/profiles/{id}/settings`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn profile_settings(
        &self,
        profile_id: i64,
    ) -> Result<FfiOrbitProfileSettings, FfiError> {
        let client = self.profile_client();
        self.spawn_on_rt(async move {
            client
                .settings(profile_id)
                .await
                .map(Into::into)
                .map_err(FfiError::from)
        })
        .await
    }

    /// Sends one request for an Orbit panel page through the panel bridge.
    ///
    /// The request is bound to the panel's registration ID, the profile bound to this device now,
    /// the route that registration selects and the page's committed origin, then screened by the
    /// shared `2P-2` guard (`conn_orbit::panels::bridge_guard`) before it is sent with no
    /// redirects, cookies or proxy. Only the status, allowlisted response headers and the body
    /// come back; credentials and transport errors stay in Rust.
    ///
    /// # Errors
    ///
    /// Returns the [`FfiPanelBridgeError`] for a request outside the bridge's bounds, a page the
    /// guard refuses, or a request that got no answer.
    pub async fn panel_bridge_send(
        &self,
        request: FfiPanelBridgeRequest,
    ) -> Result<FfiPanelBridgeResponse, FfiPanelBridgeError> {
        check_request_bounds(&request)?;
        let client = self.profile_client();
        let feed = Arc::clone(&self.profile_channels);
        let bridge = Arc::clone(&self.panel_bridge);
        self.runtime_handle
            .spawn(async move {
                let me = feed
                    .read_me(&client)
                    .await
                    .map_err(|_| FfiPanelBridgeError::Unavailable)?;
                let profile = me.profile.ok_or(FfiPanelBridgeError::ProfileChanged)?;
                if profile.id != request.profile_id {
                    return Err(FfiPanelBridgeError::ProfileChanged);
                }
                let settings = client
                    .settings(profile.id)
                    .await
                    .map_err(|_| FfiPanelBridgeError::Unavailable)?;
                bind_panel(&settings, &request)?;
                bridge.relay(request).await
            })
            .await
            .map_err(|_| FfiPanelBridgeError::Closed)?
    }

    /// Authorizes one host action (such as `openTaskAgent`) for an Orbit panel page.
    ///
    /// The action's IDs are checked first, then the page is bound exactly as
    /// [`Self::panel_bridge_send`] binds a request: the profile bound to this device now must be
    /// `profile_id`, and that profile must register `registration_id` for mobile with the bridge
    /// grant, the selected `route` and the committed origin. Nothing is sent and nothing wakes
    /// or connects an environment; the iPhone host acts on the action only after `Ok`.
    ///
    /// # Errors
    ///
    /// Returns the [`FfiPanelBridgeError`] for an invalid action, a changed profile, a panel that
    /// is not registered for mobile, or a binding the guard refuses.
    pub async fn panel_bridge_authorize_host_action(
        &self,
        request: FfiPanelHostActionRequest,
    ) -> Result<(), FfiPanelBridgeError> {
        check_host_action(&request)?;
        let client = self.profile_client();
        let feed = Arc::clone(&self.profile_channels);
        self.runtime_handle
            .spawn(async move {
                let me = feed
                    .read_me(&client)
                    .await
                    .map_err(|_| FfiPanelBridgeError::Unavailable)?;
                let profile = me.profile.ok_or(FfiPanelBridgeError::ProfileChanged)?;
                if profile.id != request.profile_id {
                    return Err(FfiPanelBridgeError::ProfileChanged);
                }
                let settings = client
                    .settings(profile.id)
                    .await
                    .map_err(|_| FfiPanelBridgeError::Unavailable)?;
                bind_registration(
                    &settings,
                    &request.registration_id,
                    &request.route,
                    &request.committed_origin,
                )
            })
            .await
            .map_err(|_| FfiPanelBridgeError::Closed)?
    }

    /// Reads the currently bound Orbit profile (`GET /me`) and its workspaces + appearance
    /// settings (`GET /profiles/{id}/settings`), or `None` when this device has no bound profile.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn bound_profile(&self) -> Result<Option<FfiOrbitBoundProfile>, FfiError> {
        let client = self.profile_client();
        let feed = Arc::clone(&self.profile_channels);
        self.spawn_on_rt(async move {
            // Its channel applies inside `read_me`, before the settings read: a slow settings
            // answer can neither hold back nor later undo a key another read rotated meanwhile.
            let me = feed.read_me(&client).await.map_err(FfiError::from)?;
            let Some(profile) = me.profile else {
                return Ok(None);
            };
            let settings = client.settings(profile.id).await.map_err(FfiError::from)?;
            Ok(Some(FfiOrbitBoundProfile {
                profile: profile.into(),
                settings: settings.into(),
            }))
        })
        .await
    }

    /// Reads one bulk snapshot of the Projects, icons and General-thread filings this device
    /// reaches (`GET /api/v1/project-sync`) in a single request, validates it whole, applies it
    /// and reports what changed against the last applied snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`]. The last valid
    /// snapshot stays applied, readable with [`Self::last_project_sync`].
    ///
    /// Once [`Self::confirm_project_cache_identity`] confirmed the Hub and account, the applied
    /// snapshot is also written to the confirmed Project identity cache (`persisted`). An answer
    /// read before an identity switch or sign-out is dropped with
    /// [`FfiOrbitErrorReason::Unreachable`], and a `401` or `403` removes the cached entry.
    pub async fn sync_projects(&self) -> Result<FfiOrbitProjectSync, FfiError> {
        let sync = self.project_sync.clone();
        self.spawn_on_rt(async move {
            let outcome = sync.sync().await.map_err(crate::project_sync::sync_error)?;
            Ok(FfiOrbitProjectSync {
                snapshot: outcome.snapshot.as_ref().into(),
                changes: outcome.changes.into(),
                persisted: outcome.persisted,
            })
        })
        .await
    }

    /// The last snapshot [`Self::sync_projects`] applied, or `None` before the first success.
    #[must_use]
    pub fn last_project_sync(&self) -> Option<FfiOrbitProjectSyncSnapshot> {
        self.project_sync
            .last_snapshot()
            .map(|snapshot| snapshot.as_ref().into())
    }

    /// Sets (`Some`) or clears (`None`, sent as an explicit `"icon": null`) the shared icon of
    /// Hub Project `slug` with `PATCH /api/v1/projects/{slug}`, compare-and-set on
    /// `expected_icon_revision`: the `icon_revision` of the Project in the last
    /// [`Self::sync_projects`] snapshot. It is required and never defaulted.
    ///
    /// The write runs in turn with this core's Project syncs, so a sync read before the write
    /// can never land after it. Nothing is applied locally: refresh the Project identity to show
    /// the Hub's answer.
    ///
    /// # Errors
    ///
    /// [`FfiError::InvalidInput`] before sending when `expected_icon_revision` is missing or
    /// negative, or `slug` is not a Hub path segment. [`FfiError::Orbit`] with the mapped
    /// [`FfiOrbitErrorReason`] when the Hub refused the write (`401`/`403`, reason by its code:
    /// `AccessRequired` for `node_access.required`, `NotANode`, else `Hub`), was unreachable
    /// or answered invalidly. A revision conflict is
    /// [`FfiOrbitProjectIconWriteOutcome::Conflict`], never an error.
    pub async fn write_project_icon(
        &self,
        slug: String,
        icon: Option<FfiOrbitProjectIcon>,
        expected_icon_revision: Option<i64>,
    ) -> Result<FfiOrbitProjectIconWriteOutcome, FfiError> {
        let sync = self.project_sync.clone();
        self.spawn_on_rt(async move {
            let icon = icon.map(conn_orbit::OrbitProjectIcon::from);
            let written = sync
                .write_project_icon(&slug, icon.as_ref(), expected_icon_revision)
                .await;
            crate::project_sync::icon_write_outcome(written)
        })
        .await
    }

    /// Lists startable Orbit Projects (`GET /api/v1/conn/projects`), matching `OrbitThreadStartScreen`.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn projects(&self) -> Result<Vec<FfiOrbitProject>, FfiError> {
        let client = self.thread_start_client();
        self.spawn_on_rt(async move {
            let rows = client.conn_projects().await.map_err(FfiError::from)?;
            Ok(rows.into_iter().map(Into::into).collect())
        })
        .await
    }

    /// Lists all Orbit Projects including unavailable ones and their readiness checks
    /// (`GET /api/v1/conn/projects?include_unavailable=1`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn projects_including_unavailable(&self) -> Result<Vec<FfiOrbitProject>, FfiError> {
        let client = self.thread_start_client();
        self.spawn_on_rt(async move {
            let rows = client
                .conn_projects_including_unavailable()
                .await
                .map_err(FfiError::from)?;
            Ok(rows.into_iter().map(Into::into).collect())
        })
        .await
    }

    /// Lists branches of Orbit Project `project_id` (`GET /api/v1/conn/projects/{id}/branches`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn project_branches(
        &self,
        project_id: i64,
        query: Option<String>,
    ) -> Result<FfiOrbitBranches, FfiError> {
        let client = self.thread_start_client();
        self.spawn_on_rt(async move {
            client
                .branches(project_id, query.as_deref())
                .await
                .map(Into::into)
                .map_err(FfiError::from)
        })
        .await
    }

    /// Checks whether `name` is available for a new Instance of `project_id`
    /// (`GET /api/v1/conn/projects/{id}/instances/check?name=...`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn check_instance_name(
        &self,
        project_id: i64,
        name: String,
    ) -> Result<FfiOrbitInstanceNameCheck, FfiError> {
        let client = self.thread_start_client();
        self.spawn_on_rt(async move {
            client
                .check_instance_name(project_id, &name)
                .await
                .map(Into::into)
                .map_err(FfiError::from)
        })
        .await
    }

    /// Compatibility entry point for older clients that asked Orbit to pre-warm an Instance.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn reserve_project(&self, project_id: i64) -> Result<FfiOrbitReservation, FfiError> {
        let client = self.thread_start_client();
        let key = new_idempotency_key("reservation");
        self.spawn_on_rt(async move {
            let res = client
                .reserve(project_id, Some(&key))
                .await
                .map_err(FfiError::from)?;
            Ok(FfiOrbitReservation::from(&res))
        })
        .await
    }

    /// Compatibility entry point for older clients that hold an Instance reservation ID.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn get_reservation(
        &self,
        reservation_id: String,
    ) -> Result<FfiOrbitReservation, FfiError> {
        let client = self.thread_start_client();
        self.spawn_on_rt(async move {
            let res = client
                .reservation(&reservation_id)
                .await
                .map_err(FfiError::from)?;
            Ok(FfiOrbitReservation::from(&res))
        })
        .await
    }

    /// Clears a pre-cutover reservation reference.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn release_reservation(
        &self,
        reservation_id: String,
    ) -> Result<Option<i64>, FfiError> {
        let client = self.thread_start_client();
        self.spawn_on_rt(async move {
            client
                .release_reservation(&reservation_id)
                .await
                .map_err(FfiError::from)
        })
        .await
    }

    /// Starts a General (unbound) thread on the primary Orbit `agent`-role Node:
    /// resolves `primary_agent()`, connects `ConnCore` once the Hub confirms its held session
    /// (`cached_bearer` is ignored, kept for binding compatibility), ensures the agent node's
    /// scratch project (`projects.ensureScratch`), and
    /// launches the thread via `orchestration.launchThread`.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::InvalidInput`] if `text` is blank, [`FfiError::Orbit`] if no primary
    /// agent node exists or pairing fails, or any connection/RPC [`FfiError`].
    pub async fn start_general_thread(
        &self,
        text: String,
        cached_bearer: Option<String>,
        listener: Arc<dyn CoreListener>,
    ) -> Result<FfiStartedOrbitThread, FfiError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(FfiError::InvalidInput {
                message: "initial message must not be empty".to_owned(),
            });
        }
        let Some(agent) = self.primary_agent().await? else {
            return Err(FfiError::Orbit {
                message: "No primary Orbit agent node is available.".to_owned(),
                reason: FfiOrbitErrorReason::NotFound,
            });
        };
        let core = self
            .connect_environment(agent.server_id.clone(), cached_bearer, listener)
            .await?;
        let project_id = core.ensure_scratch_project().await?;
        let thread_id = core
            .launch_thread(project_id.clone(), trimmed.to_owned())
            .await?;
        Ok(FfiStartedOrbitThread {
            thread_id,
            environment_id: agent.server_id,
            server_url: core.server_url(),
            project_id,
            instance_id: None,
            instance_name: None,
            core,
        })
    }

    /// Starts a thread in an existing or newly created Orbit Instance through a held session.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::InvalidInput`] if `text` is blank, [`FfiError::Orbit`] on Hub
    /// errors, or any connection/RPC [`FfiError`].
    pub async fn start_project_thread(
        &self,
        target: FfiOrbitProjectTarget,
        text: String,
        listener: Arc<dyn CoreListener>,
    ) -> Result<FfiStartedOrbitThread, FfiError> {
        let trimmed = text.trim().to_owned();
        if trimmed.is_empty() {
            return Err(FfiError::InvalidInput {
                message: "initial message must not be empty".to_owned(),
            });
        }

        match target {
            FfiOrbitProjectTarget::NewInstance {
                project_id,
                instance_name,
                reservation_id,
                branch,
            } => {
                let ts_client = self.thread_start_client();
                let fleet_client = self.fleet_client();
                let msg_for_name = trimmed.clone();
                let suffix = new_idempotency_suffix();
                let key_prefix = new_idempotency_key("thread-start");
                let wire_branch: Option<OrbitBranchSelection> = branch.map(Into::into);

                let prepared = self
                    .spawn_on_rt(async move {
                        ts_client
                            .prepare_new_instance(
                                &fleet_client,
                                project_id,
                                instance_name.as_deref(),
                                &msg_for_name,
                                reservation_id.as_deref(),
                                None,
                                wire_branch.as_ref(),
                                &suffix,
                                &key_prefix,
                            )
                            .await
                            .map_err(FfiError::from)
                    })
                    .await?;

                let core = self
                    .connect_environment_for(
                        prepared.environment_id.clone(),
                        prepared.instance_id,
                        listener,
                    )
                    .await?;

                let clone_project_id = core
                    .wait_for_project(ORBIT_CLONE_WORKSPACE, CLONE_READY_TIMEOUT)
                    .await?;
                let thread_id = core
                    .launch_thread(clone_project_id.clone(), trimmed)
                    .await?;
                Ok(FfiStartedOrbitThread {
                    thread_id,
                    environment_id: prepared.environment_id,
                    server_url: core.server_url(),
                    project_id: clone_project_id,
                    instance_id: prepared.instance_id,
                    instance_name: Some(prepared.instance_name),
                    core,
                })
            }
            FfiOrbitProjectTarget::ExistingInstance {
                environment_id,
                // A saved bearer never opens a connection: only the Hub's held session does.
                cached_bearer: _,
            } => {
                let fleet_client = self.fleet_client();
                let env_id_lookup = environment_id.clone();
                let (instance_id, instance_name, needs_wake) = self
                    .spawn_on_rt(async move {
                        let fleet = fleet_client
                            .list_fleet(None)
                            .await
                            .map_err(FfiError::from)?;
                        let env = fleet.find_by_server_id(&env_id_lookup).ok_or_else(|| {
                            FfiError::Orbit {
                                message: format!("Orbit environment `{env_id_lookup}` not found."),
                                reason: FfiOrbitErrorReason::NotFound,
                            }
                        })?;
                        let iid = env.instance_id();
                        let name = match &env.kind {
                            OrbitTargetKind::Instance { instance_name, .. } => {
                                Some(instance_name.clone())
                            }
                            OrbitTargetKind::Node { .. } => None,
                        };
                        let stopped = env.power_state() == Some(PowerState::Stopped);
                        Ok((iid, name, stopped))
                    })
                    .await?;

                if needs_wake && let Some(iid) = instance_id {
                    let wake_fleet = self.fleet_client();
                    self.spawn_on_rt(async move {
                        wake_fleet
                            .wake_and_wait_instance(iid)
                            .await
                            .map_err(FfiError::from)
                    })
                    .await?;
                }

                let core = self
                    .connect_environment_for(environment_id.clone(), instance_id, listener)
                    .await?;
                let clone_project_id = core
                    .wait_for_project(ORBIT_CLONE_WORKSPACE, CLONE_READY_TIMEOUT)
                    .await?;
                let thread_id = core
                    .launch_thread(clone_project_id.clone(), trimmed)
                    .await?;
                Ok(FfiStartedOrbitThread {
                    thread_id,
                    environment_id,
                    server_url: core.server_url(),
                    project_id: clone_project_id,
                    instance_id,
                    instance_name,
                    core,
                })
            }
        }
    }

    /// Reads the Orbit Tasks board (lanes + task summaries + KPI insights strip), mirroring
    /// `conn_orbit::board` and `conn_orbit::insights`.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] if reading the task list fails. If reading `/task-insights`
    /// fails independently (e.g. an older Hub), `insights` degrades gracefully to `None`.
    pub async fn tasks_board(&self, query: FfiTasksBoardQuery) -> Result<FfiTasksBoard, FfiError> {
        let client = self.tasks_client();
        self.spawn_on_rt(async move {
            let list_query = TasksListQuery {
                project: query.project_id,
                limit: Some(query.limit.unwrap_or(DEFAULT_TASKS_LIMIT).clamp(1, 100)),
                ..TasksListQuery::default()
            };
            let insights_query = TaskInsightsQuery {
                period: query
                    .insights_period
                    .map_or(InsightsPeriod::Month, Into::into),
                project: query.project_id,
            };
            let (page_res, insights_res) = tokio::join!(
                client.list_tasks(&list_query),
                client.get_task_insights(insights_query),
            );
            let page = page_res.map_err(FfiError::from)?;
            let hidden: Vec<TaskLane> = query.hidden_lanes.into_iter().map(Into::into).collect();
            let search = query.search_query.as_deref().unwrap_or("");
            let lanes = tasks_board_lanes(&page.tasks, search, &hidden)
                .into_iter()
                .map(Into::into)
                .collect();
            let insights = insights_res.ok().as_ref().map(map_insights_strip);
            Ok(FfiTasksBoard {
                lanes,
                skipped: u32::try_from(page.skipped).unwrap_or(u32::MAX),
                has_more: page.next_cursor.is_some(),
                insights,
            })
        })
        .await
    }

    /// Reads a task and its agents from Hub, including
    /// objectives, linked agent conversations, usage metrics, and pull request metadata.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn task_detail(&self, task_id: i64) -> Result<FfiTaskDetail, FfiError> {
        let client = self.tasks_client();
        self.spawn_on_rt(async move {
            let detail = client
                .get_task_record(task_id)
                .await
                .map_err(FfiError::from)?;
            Ok(FfiTaskDetail::from(detail))
        })
        .await
    }

    /// Lists projected pull requests from Orbit Hub (`GET /api/v1/pull-requests`), returning
    /// the serialized `HubPullRequestListResponse` JSON object.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn list_pull_requests_json(
        &self,
        state: Option<String>,
        project: Option<String>,
        query: Option<String>,
        limit: Option<u32>,
        cursor: Option<String>,
    ) -> Result<String, FfiError> {
        let client = self.pull_requests_client();
        self.spawn_on_rt(async move {
            let response = client
                .list_pull_requests(&PullRequestsListQuery {
                    state,
                    project,
                    q: query,
                    limit,
                    cursor,
                })
                .await
                .map_err(FfiError::from)?;
            serde_json::to_string(&response).map_err(|err| FfiError::Orbit {
                reason: FfiOrbitErrorReason::InvalidResponse,
                message: format!("Failed to encode Hub pull requests list: {err}"),
            })
        })
        .await
    }

    /// Resolves one pull request by repository + number via Orbit Hub
    /// (`GET /api/v1/pull-requests/lookup`), returning the serialized
    /// `HubPullRequestLookupResponse` JSON object.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn lookup_pull_request_json(
        &self,
        repository: String,
        number: i64,
        host: Option<String>,
    ) -> Result<String, FfiError> {
        let client = self.pull_requests_client();
        self.spawn_on_rt(async move {
            let response = client
                .lookup_pull_request(&repository, number, host.as_deref())
                .await
                .map_err(FfiError::from)?;
            serde_json::to_string(&response).map_err(|err| FfiError::Orbit {
                reason: FfiOrbitErrorReason::InvalidResponse,
                message: format!("Failed to encode Hub pull request lookup: {err}"),
            })
        })
        .await
    }

    /// Fetches one pull request view (`detail`, `activity`, `diff`, `file_contents`) from Orbit
    /// Hub (`GET /api/v1/pull-requests/{project}/{number}`), returning the serialized
    /// `HubPullRequestViewResponse` JSON object.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    #[expect(
        clippy::too_many_arguments,
        reason = "UniFFI exports flat optional query parameters for Swift callers"
    )]
    pub async fn show_pull_request_view_json(
        &self,
        project: String,
        number: i64,
        view: String,
        commit: Option<String>,
        cursor: Option<String>,
        old_path: Option<String>,
        new_path: Option<String>,
        change_type: Option<String>,
    ) -> Result<String, FfiError> {
        let view_kind = match view.as_str() {
            "detail" => PullRequestViewKind::Detail,
            "activity" => PullRequestViewKind::Activity,
            "diff" => PullRequestViewKind::Diff,
            "file_contents" => PullRequestViewKind::FileContents,
            other => {
                return Err(FfiError::Orbit {
                    reason: FfiOrbitErrorReason::Hub,
                    message: format!("Unsupported pull request view: {other}"),
                });
            }
        };
        let client = self.pull_requests_client();
        self.spawn_on_rt(async move {
            let response = client
                .show_pull_request_view(
                    &project,
                    number,
                    &PullRequestViewQuery {
                        view: view_kind,
                        commit,
                        cursor,
                        old_path,
                        new_path,
                        change_type,
                    },
                )
                .await
                .map_err(FfiError::from)?;
            serde_json::to_string(&response).map_err(|err| FfiError::Orbit {
                reason: FfiOrbitErrorReason::InvalidResponse,
                message: format!("Failed to encode Hub pull request view: {err}"),
            })
        })
        .await
    }

    /// Requests a background refresh of the Orbit Hub pull requests projection
    /// (`POST /api/v1/pull-requests/refresh`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn refresh_pull_requests_json(
        &self,
        project: Option<String>,
    ) -> Result<String, FfiError> {
        let client = self.pull_requests_client();
        self.spawn_on_rt(async move {
            let response = client
                .refresh_pull_requests(project.as_deref())
                .await
                .map_err(FfiError::from)?;
            serde_json::to_string(&response).map_err(|err| FfiError::Orbit {
                reason: FfiOrbitErrorReason::InvalidResponse,
                message: format!("Failed to encode Hub pull request refresh: {err}"),
            })
        })
        .await
    }

    /// Reads the caller's GitHub auth & write readiness status (`GET /api/v1/github/oauth/status`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn github_auth_status_json(&self) -> Result<String, FfiError> {
        let client = self.pull_requests_client();
        self.spawn_on_rt(async move {
            let status = client.github_auth_status().await.map_err(FfiError::from)?;
            serde_json::to_string(&status).map_err(|err| FfiError::Orbit {
                reason: FfiOrbitErrorReason::InvalidResponse,
                message: format!("Failed to encode GitHub auth status: {err}"),
            })
        })
        .await
    }

    /// Starts user-to-server GitHub OAuth on Hub (`POST /api/v1/github/oauth/start`), returning
    /// the GitHub `authorize_url` to open in the system browser.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn start_github_oauth_url(&self) -> Result<String, FfiError> {
        let client = self.pull_requests_client();
        self.spawn_on_rt(async move {
            let started = client.start_github_oauth().await.map_err(FfiError::from)?;
            Ok(started.authorize_url)
        })
        .await
    }

    /// Executes a pull request write mutation (`actions`, `comment`, `review`, `reply`,
    /// `resolution`, `reaction`, `edit`) via Orbit Hub (`POST /api/v1/pull-requests/{project}/{number}/{endpoint}`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`].
    pub async fn post_pull_request_write_json(
        &self,
        project: String,
        number: i64,
        endpoint: String,
        payload_json: String,
    ) -> Result<String, FfiError> {
        let payload: Value =
            serde_json::from_str(&payload_json).map_err(|err| FfiError::Orbit {
                reason: FfiOrbitErrorReason::Hub,
                message: format!("Invalid pull request write payload JSON: {err}"),
            })?;
        let client = self.pull_requests_client();
        self.spawn_on_rt(async move {
            let result = client
                .post_pull_request_write(&project, number, &endpoint, &payload)
                .await
                .map_err(FfiError::from)?;
            serde_json::to_string(&result).map_err(|err| FfiError::Orbit {
                reason: FfiOrbitErrorReason::InvalidResponse,
                message: format!("Failed to encode Hub pull request write result: {err}"),
            })
        })
        .await
    }

    /// Starts Orbit's realtime follower (`conn_orbit::realtime`) and forwards what it hears to
    /// `listener`. The follower decides the transport, asks for a full read on each new connection,
    /// and polls only while it has none. Reads `GET /api/v1/conn/me` now and every 5 minutes.
    /// Replaces any active follower.
    pub fn start_realtime(&self, listener: Arc<dyn OrbitListener>) {
        self.install_follower(listener);
    }

    /// Allows one new attempt after the Hub refused this device ([`OrbitListener::on_refused`]).
    /// Without a refusal, or without a follower, it does nothing.
    pub fn retry_after_access_refresh(&self) {
        let slot = self
            .realtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(handle) = slot.as_ref() {
            handle.retry();
        }
    }

    /// Stops the active realtime follower, if any, with its connection and every task it started.
    /// Safe to call more than once.
    pub fn stop_realtime(&self) {
        let previous = self
            .realtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        // The follower and its tasks stop outside the lock.
        drop(previous);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex};

    use conn_orbit::fixtures::{FixtureScenario, FixtureTransport};
    use conn_orbit::hub::{BoxFuture, HubError, HubMethod, HubRequest, HubResponse};
    use conn_ws::{Exit, FromClient, FromServer, encode_server_frame};
    use futures::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;
    use crate::types::{FfiConnectionStatus, FfiSavedSession, FfiShellSnapshot, FfiThreadSnapshot};

    pub(crate) struct MockHub {
        handler: Mutex<Box<dyn FnMut(HubRequest) -> Result<HubResponse, HubError> + Send>>,
    }

    impl MockHub {
        pub(crate) fn new(
            f: impl FnMut(HubRequest) -> Result<HubResponse, HubError> + Send + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                handler: Mutex::new(Box::new(f)),
            })
        }
    }

    impl HubTransport for MockHub {
        fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            let res = (self.handler.lock().unwrap_or_else(|e| e.into_inner()))(request);
            Box::pin(async move { res })
        }
    }

    // -----------------------------------------------------------------------
    // Hub Project icon write and clear
    // -----------------------------------------------------------------------

    /// Answers `/me` with a fixed Node and every other request with the next scripted reply;
    /// [`IconHub::hold`] keeps the next non-`/me` reply until released.
    struct IconHub {
        replies: Mutex<std::collections::VecDeque<(u16, String)>>,
        gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        sent: Mutex<Vec<HubRequest>>,
    }

    impl IconHub {
        fn new(replies: Vec<(u16, Value)>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(
                    replies
                        .into_iter()
                        .map(|(status, body)| (status, body.to_string()))
                        .collect(),
                ),
                gate: Mutex::new(None),
                sent: Mutex::default(),
            })
        }

        fn hold(&self) -> tokio::sync::oneshot::Sender<()> {
            let (tx, rx) = tokio::sync::oneshot::channel();
            *self.gate.lock().expect("gate") = Some(rx);
            tx
        }

        /// The non-`/me` requests sent so far.
        fn sent(&self) -> Vec<HubRequest> {
            self.sent.lock().expect("sent").clone()
        }

        /// Waits until `count` non-`/me` requests were sent.
        fn wait_sent(&self, count: usize) {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while self.sent().len() < count {
                assert!(
                    std::time::Instant::now() < deadline,
                    "request {count} never sent"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    impl HubTransport for IconHub {
        fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            if request.path == "/me" {
                let body =
                    json!({"data": {"id": 3, "name": "iphone", "wireguard_ip": "10.44.0.9"}});
                return Box::pin(async move {
                    Ok(HubResponse {
                        status: 200,
                        body: body.to_string(),
                    })
                });
            }
            self.sent.lock().expect("sent").push(request);
            let (status, body) = self
                .replies
                .lock()
                .expect("replies")
                .pop_front()
                .expect("a scripted reply");
            let gate = self.gate.lock().expect("gate").take();
            Box::pin(async move {
                if let Some(gate) = gate {
                    let _ = gate.await;
                }
                Ok(HubResponse { status, body })
            })
        }

        fn hub_identity(&self) -> Option<String> {
            Some("https://hub.orbit#fleet-ca=ab".to_owned())
        }
    }

    fn icon_written(icon: Value, revision: i64) -> (u16, Value) {
        (
            200,
            json!({"data": {"id": 1, "slug": "acme", "name": "Acme", "icon": icon,
                            "icon_revision": revision}}),
        )
    }

    fn icon_sync(icon: Value, revision: i64) -> (u16, Value) {
        (
            200,
            json!({"data": {
                "environments": ["env-a"],
                "projects": [{"id": 1, "slug": "acme", "name": "Acme", "icon": icon,
                              "icon_revision": revision}],
                "filings": [],
                "limits": {"projects": 100, "filings": 100}
            }}),
        )
    }

    fn icon_error(status: u16, code: &str, details: Option<Value>) -> (u16, Value) {
        let mut error = json!({"code": code, "message": "no"});
        if let Some(details) = details {
            error["details"] = details;
        }
        (status, json!({ "error": error }))
    }

    fn sent_body(request: &HubRequest) -> Value {
        serde_json::from_str(request.body.as_deref().expect("a body")).expect("json body")
    }

    fn write_icon(
        orbit: &OrbitCore,
        icon: Option<FfiOrbitProjectIcon>,
        revision: Option<i64>,
    ) -> Result<FfiOrbitProjectIconWriteOutcome, FfiError> {
        futures::executor::block_on(orbit.write_project_icon("acme".to_owned(), icon, revision))
    }

    #[test]
    fn orbit_project_icon_write_sets_each_kind_and_clears_with_an_explicit_null() {
        let hub = IconHub::new(vec![
            icon_written(
                json!({"kind": "lucide", "name": "rocket", "color": "sky"}),
                4,
            ),
            icon_written(json!({"kind": "emoji", "emoji": "🚀"}), 5),
            icon_written(
                json!({"kind": "monogram", "text": "AC", "color": "rose"}),
                6,
            ),
            icon_written(Value::Null, 7),
        ]);
        let orbit = OrbitCore::with_transport(Arc::clone(&hub) as _).expect("OrbitCore");
        let lucide = FfiOrbitProjectIcon::Lucide {
            name: "rocket".to_owned(),
            color: FfiOrbitProjectIconColor::Sky,
        };
        let emoji = FfiOrbitProjectIcon::Emoji {
            emoji: "🚀".to_owned(),
        };
        let monogram = FfiOrbitProjectIcon::Monogram {
            text: "AC".to_owned(),
            color: FfiOrbitProjectIconColor::Rose,
        };
        for (icon, revision) in [
            (Some(lucide), 3),
            (Some(emoji), 4),
            (Some(monogram), 5),
            (None, 6),
        ] {
            assert_eq!(
                write_icon(&orbit, icon.clone(), Some(revision)),
                Ok(FfiOrbitProjectIconWriteOutcome::Written {
                    icon,
                    icon_revision: revision + 1
                })
            );
        }

        let sent = hub.sent();
        assert!(
            sent.iter().all(|r| (r.method, r.path.as_str(), r.root)
                == (HubMethod::Patch, "/projects/acme", true))
        );
        let bodies: Vec<Value> = sent.iter().map(sent_body).collect();
        assert_eq!(
            bodies,
            [
                json!({"icon": {"kind": "lucide", "name": "rocket", "color": "sky"},
                       "expected_icon_revision": 3}),
                json!({"icon": {"kind": "emoji", "emoji": "🚀"}, "expected_icon_revision": 4}),
                json!({"icon": {"kind": "monogram", "text": "AC", "color": "rose"},
                       "expected_icon_revision": 5}),
                json!({"icon": null, "expected_icon_revision": 6}),
            ]
        );
        assert!(
            bodies[3].as_object().expect("object").contains_key("icon"),
            "a clear names the icon as null, not absent"
        );
    }

    #[test]
    fn orbit_project_icon_write_maps_a_409_revision_conflict_to_conflict_without_retry() {
        let hub = IconHub::new(vec![
            icon_error(
                409,
                "project.icon_revision_conflict",
                Some(json!({"icon_revision": 9})),
            ),
            icon_error(409, "project.icon_revision_conflict", None),
            icon_error(409, "extension.disabled", None),
        ]);
        let orbit = OrbitCore::with_transport(Arc::clone(&hub) as _).expect("OrbitCore");

        let conflict = write_icon(&orbit, None, Some(3));
        assert_eq!(
            conflict,
            Ok(FfiOrbitProjectIconWriteOutcome::Conflict {
                current_revision: Some(9)
            })
        );
        assert!(!matches!(
            conflict,
            Err(FfiError::Rpc { .. } | FfiError::Orbit { .. })
        ));
        assert_eq!(hub.sent().len(), 1, "a conflict is never resent");

        // A conflict that names no revision stays unnamed: never 0.
        assert_eq!(
            write_icon(&orbit, None, Some(3)),
            Ok(FfiOrbitProjectIconWriteOutcome::Conflict {
                current_revision: None
            })
        );
        // Another 409 is not a revision conflict.
        assert!(matches!(
            write_icon(&orbit, None, Some(3)),
            Err(FfiError::Orbit {
                reason: FfiOrbitErrorReason::ExtensionDisabled,
                ..
            })
        ));
        assert_eq!(hub.sent().len(), 3);
    }

    #[test]
    fn orbit_project_icon_write_refuses_bad_revisions_and_reports_denied_writes() {
        let hub = IconHub::new(vec![
            icon_error(403, "node_access.required", None),
            icon_error(403, "project.forbidden", None),
            icon_error(401, "auth.unauthenticated", None),
            (200, json!({"data": {"icon": null}})),
        ]);
        let orbit = OrbitCore::with_transport(Arc::clone(&hub) as _).expect("OrbitCore");

        for revision in [None, Some(-1)] {
            assert!(matches!(
                write_icon(&orbit, None, revision),
                Err(FfiError::InvalidInput { .. })
            ));
        }
        assert!(matches!(
            futures::executor::block_on(orbit.write_project_icon(
                "../acme".to_owned(),
                None,
                Some(1)
            )),
            Err(FfiError::InvalidInput { .. })
        ));
        assert!(hub.sent().is_empty(), "nothing is sent unrevisioned");

        assert!(matches!(
            write_icon(&orbit, None, Some(1)),
            Err(FfiError::Orbit {
                reason: FfiOrbitErrorReason::AccessRequired,
                ..
            })
        ));
        for _ in 0..2 {
            assert!(matches!(
                write_icon(&orbit, None, Some(1)),
                Err(FfiError::Orbit {
                    reason: FfiOrbitErrorReason::Hub,
                    ..
                })
            ));
        }
        // An accepted answer without a revision is invalid, never revision 0.
        assert!(matches!(
            write_icon(&orbit, None, Some(1)),
            Err(FfiError::Orbit {
                reason: FfiOrbitErrorReason::InvalidResponse,
                ..
            })
        ));
        assert_eq!(hub.sent().len(), 4);
    }

    #[test]
    fn orbit_project_icon_write_runs_after_a_sync_in_flight_so_a_clear_is_never_undone() {
        let hub = IconHub::new(vec![
            icon_sync(json!({"kind": "emoji", "emoji": "🚀"}), 3),
            icon_written(Value::Null, 4),
            icon_sync(Value::Null, 4),
        ]);
        let orbit = OrbitCore::with_transport(Arc::clone(&hub) as _).expect("OrbitCore");
        let release = hub.hold();
        let delayed = std::thread::spawn({
            let orbit = Arc::clone(&orbit);
            move || futures::executor::block_on(orbit.sync_projects())
        });
        hub.wait_sent(1);
        let clear = std::thread::spawn({
            let orbit = Arc::clone(&orbit);
            move || write_icon(&orbit, None, Some(3))
        });
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            hub.sent().len(),
            1,
            "the clear waits for the sync before it"
        );

        release.send(()).expect("release");
        let before = delayed.join().expect("join").expect("sync");
        assert_eq!(before.snapshot.projects[0].icon_revision, 3);
        assert_eq!(
            clear.join().expect("join"),
            Ok(FfiOrbitProjectIconWriteOutcome::Written {
                icon: None,
                icon_revision: 4
            })
        );
        let after = futures::executor::block_on(orbit.sync_projects()).expect("sync");
        assert_eq!(
            (
                after.snapshot.projects[0].icon.clone(),
                after.snapshot.projects[0].icon_revision
            ),
            (None, 4)
        );
        assert_eq!(orbit.last_project_sync(), Some(after.snapshot));
    }

    #[test]
    fn orbit_project_icon_write_answer_after_sign_out_or_account_switch_is_superseded() {
        let hub = IconHub::new(vec![
            icon_written(Value::Null, 4),
            icon_written(json!({"kind": "emoji", "emoji": "🚀"}), 5),
        ]);
        let orbit = OrbitCore::with_transport(Arc::clone(&hub) as _).expect("OrbitCore");
        orbit
            .confirm_project_cache_identity("hub".to_owned(), "user-1".to_owned())
            .expect("confirm");

        let release = hub.hold();
        let write = std::thread::spawn({
            let orbit = Arc::clone(&orbit);
            move || write_icon(&orbit, None, Some(3))
        });
        hub.wait_sent(1);
        orbit.sign_out_project_cache();
        release.send(()).expect("release");
        assert_eq!(
            write.join().expect("join"),
            Ok(FfiOrbitProjectIconWriteOutcome::Superseded)
        );

        orbit
            .confirm_project_cache_identity("hub".to_owned(), "user-1".to_owned())
            .expect("confirm");
        let release = hub.hold();
        let write = std::thread::spawn({
            let orbit = Arc::clone(&orbit);
            move || {
                write_icon(
                    &orbit,
                    Some(FfiOrbitProjectIcon::Emoji {
                        emoji: "🚀".to_owned(),
                    }),
                    Some(4),
                )
            }
        });
        hub.wait_sent(2);
        orbit
            .confirm_project_cache_identity("hub".to_owned(), "user-2".to_owned())
            .expect("switch");
        release.send(()).expect("release");
        assert_eq!(
            write.join().expect("join"),
            Ok(FfiOrbitProjectIconWriteOutcome::Superseded)
        );
        assert_eq!(orbit.cached_project_identity(), None);
    }

    struct QuietSession;

    impl crate::session::SessionListener for QuietSession {
        fn on_state(&self, _: crate::session::FfiSessionState) {}
        fn on_save(&self, _: Option<crate::types::FfiSavedSession>) {}
        fn on_shell_changed(&self, _: u64) {}
        fn on_thread(&self, _: u64, _: crate::types::FfiThreadSnapshot) {}
        fn on_thread_append(&self, _: u64, _: crate::types::FfiThreadAppend) {}
        fn on_error(&self, _: String) {}
        fn on_providers_changed(&self) {}
        fn on_thread_deleted(&self, _: u64, _: String) {}
    }

    #[test]
    fn orbit_project_icon_write_through_the_session_is_dropped_after_its_sign_out() {
        let hub = IconHub::new(vec![
            icon_sync(json!({"kind": "emoji", "emoji": "🚀"}), 3),
            icon_written(Value::Null, 4),
        ]);
        let session = crate::session::ConnSession::with_orbit(
            OrbitCore::with_transport(Arc::clone(&hub) as _).expect("OrbitCore"),
            None,
            Arc::new(QuietSession),
        );
        futures::executor::block_on(session.refresh_project_identity()).expect("refresh");
        assert_eq!(session.confirmed_account().as_deref(), Some("iphone"));

        let release = hub.hold();
        let write = std::thread::spawn({
            let session = Arc::clone(&session);
            move || {
                futures::executor::block_on(session.write_project_icon(
                    "acme".to_owned(),
                    None,
                    Some(3),
                ))
            }
        });
        hub.wait_sent(2);
        session.sign_out();
        release.send(()).expect("release");
        assert_eq!(
            write.join().expect("join"),
            Ok(FfiOrbitProjectIconWriteOutcome::Superseded)
        );
        assert_eq!(session.project_identity_status().shown, None);
    }

    #[test]
    fn project_sync_maps_the_snapshot_and_keeps_it_on_errors() {
        let snapshot = |thread_project: i64, icon: Value| {
            json!({"data": {
                "environments": ["env-a"],
                "projects": [
                    {"id": 1, "slug": "acme", "name": "Acme", "icon": icon, "icon_revision": 3},
                    {"id": 2, "slug": "orbit", "name": "Orbit", "icon": null, "icon_revision": 0}
                ],
                "filings": [{"environment_id": "env-a", "thread_id": "t1",
                             "project_id": thread_project, "updated_at": "2026-01-01T00:00:00Z"}],
                "limits": {"projects": 5000, "filings": 50000}
            }})
            .to_string()
        };
        let mut replies = vec![
            Ok(snapshot(
                1,
                json!({"kind": "monogram", "text": "AC", "color": "rose"}),
            )),
            Err(HubError::Timeout),
            Ok(snapshot(7, Value::Null)),
            Ok(snapshot(2, Value::Null)),
        ]
        .into_iter();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let transport = MockHub::new(move |req| {
            counter.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                (req.method, req.path.as_str(), req.root),
                (HubMethod::Get, "/project-sync", true)
            );
            replies
                .next()
                .expect("one request per sync")
                .map(|body| HubResponse { status: 200, body })
        });
        let orbit = OrbitCore::with_transport(transport).expect("OrbitCore");
        assert_eq!(orbit.last_project_sync(), None);

        let first = futures::executor::block_on(orbit.sync_projects()).expect("first sync");
        assert_eq!(
            first.snapshot.projects[0].icon,
            Some(FfiOrbitProjectIcon::Monogram {
                text: "AC".to_owned(),
                color: FfiOrbitProjectIconColor::Rose,
            })
        );
        assert_eq!(first.snapshot.projects[0].icon_revision, 3);
        assert_eq!(first.snapshot.max_filings, 50_000);
        assert_eq!(first.changes.filed.len(), 1);
        assert_eq!(first.changes.added_projects, [1, 2]);

        let unreachable = futures::executor::block_on(orbit.sync_projects());
        assert!(matches!(
            unreachable,
            Err(FfiError::Orbit {
                reason: FfiOrbitErrorReason::Unreachable,
                ..
            })
        ));
        let invalid = futures::executor::block_on(orbit.sync_projects());
        assert!(matches!(
            invalid,
            Err(FfiError::Orbit {
                reason: FfiOrbitErrorReason::InvalidResponse,
                ..
            })
        ));
        assert_eq!(orbit.last_project_sync(), Some(first.snapshot));

        let moved = futures::executor::block_on(orbit.sync_projects()).expect("moved");
        assert_eq!(
            moved.changes.reassigned,
            [FfiOrbitThreadReassignment {
                thread: FfiOrbitSyncedThread {
                    environment_id: "env-a".to_owned(),
                    thread_id: "t1".to_owned(),
                },
                from_project_id: 1,
                to_project_id: 2,
            }]
        );
        assert_eq!(
            moved.changes.icons,
            [FfiOrbitProjectIconChange {
                project_id: 1,
                icon: None,
                icon_revision: 3
            }]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[derive(Default)]
    struct TestCoreState {
        connected: bool,
        bearer: Option<String>,
        session: Option<FfiSavedSession>,
        shell: Option<FfiShellSnapshot>,
        failed: Option<String>,
        reconnecting: bool,
    }

    #[derive(Default)]
    struct TestCoreListener {
        inner: Mutex<TestCoreState>,
        notify: Condvar,
    }

    impl TestCoreListener {
        fn wait_for<F>(&self, timeout: Duration, mut pred: F) -> bool
        where
            F: FnMut(&TestCoreState) -> bool,
        {
            let deadline = std::time::Instant::now() + timeout;
            let Ok(mut guard) = self.inner.lock() else {
                return false;
            };
            while !pred(&guard) {
                let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                    return false;
                };
                let Ok((next, res)) = self.notify.wait_timeout(guard, rem) else {
                    return false;
                };
                guard = next;
                if res.timed_out() {
                    return pred(&guard);
                }
            }
            true
        }
    }

    impl CoreListener for TestCoreListener {
        fn on_status(&self, status: FfiConnectionStatus) {
            if let Ok(mut guard) = self.inner.lock() {
                match status {
                    FfiConnectionStatus::Connected => guard.connected = true,
                    FfiConnectionStatus::Failed { message } => guard.failed = Some(message),
                    FfiConnectionStatus::Reconnecting { .. } => guard.reconnecting = true,
                    FfiConnectionStatus::Connecting => {}
                }
                self.notify.notify_all();
            }
        }

        fn on_bearer_issued(&self, session: FfiSavedSession) {
            if let Ok(mut guard) = self.inner.lock() {
                guard.bearer = Some(session.bearer.clone());
                guard.session = Some(session);
                self.notify.notify_all();
            }
        }

        fn on_shell(&self, snapshot: FfiShellSnapshot) {
            if let Ok(mut guard) = self.inner.lock() {
                guard.shell = Some(snapshot);
                self.notify.notify_all();
            }
        }

        fn on_thread(&self, _snapshot: FfiThreadSnapshot) {}
        fn on_thread_append(&self, _append: crate::types::FfiThreadAppend) {}

        fn on_error(&self, _message: String) {}

        fn on_providers_changed(&self) {}

        fn on_thread_deleted(&self, _thread_id: String) {}
    }

    /// Minimal in-process HTTP + WebSocket mock `conn-server` supporting:
    /// - `GET /api/auth/session` (validates `valid_bearer`)
    /// - `POST /oauth/token` (exchanges `expected_code` for `issued_bearer`)
    /// - `GET /ws` (Effect RPC: `orchestration.subscribeShell`, `projects.ensureScratch`,
    ///   `orchestration.launchThread`)
    pub(crate) async fn spawn_mock_conn_server(
        environment: &'static str,
        valid_bearer: &'static str,
        expected_code: &'static str,
        issued_bearer: &'static str,
        workspace_root: &'static str,
    ) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock conn-server");
        let addr = listener.local_addr().expect("mock conn-server addr");
        let base_url = format!("http://{addr}");

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut tcp, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = tcp.peek(&mut buf).await else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&buf[..n]);
                    if head.starts_with("GET /ws") {
                        let Ok(mut ws) = accept_async(tcp).await else {
                            return;
                        };
                        while let Some(Ok(Message::Text(text))) = ws.next().await {
                            let Ok(frames) = conn_ws::decode_client_message(&text) else {
                                continue;
                            };
                            for frame in frames {
                                if let FromClient::Request(req) = frame {
                                    match req.tag.as_str() {
                                        "orchestration.subscribeShell" => {
                                            let chunk = FromServer::Chunk {
                                                request_id: req.id,
                                                values: vec![
                                                    json!({
                                                        "kind": "snapshot",
                                                        "snapshot": {
                                                            "schemaVersion": 1,
                                                            "snapshotSequence": 1,
                                                            "projects": [{
                                                                "id": "proj-1",
                                                                "title": "Workspace",
                                                                "workspaceRoot": workspace_root,
                                                                "defaultModelSelection": {
                                                                    "instanceId": "claudeAgent",
                                                                    "model": "claude-sonnet-4-5"
                                                                },
                                                                "scripts": [],
                                                                "createdAt": "2026-11-22T00:00:00Z",
                                                                "updatedAt": "2026-11-22T00:00:00Z",
                                                                "archivedAt": null
                                                            }],
                                                            "threads": [],
                                                            "archivedThreads": []
                                                        }
                                                    }),
                                                    json!({ "kind": "synchronized" }),
                                                ],
                                            };
                                            let _ = ws
                                                .send(Message::Text(
                                                    encode_server_frame(&chunk).into(),
                                                ))
                                                .await;
                                        }
                                        "orchestration.subscribeThread" => {
                                            let raw =
                                                conn_state_testkit::synthetic_thread_snapshot_json(
                                                    conn_state_testkit::SyntheticThread::sized(
                                                        1024,
                                                    ),
                                                );
                                            let mut snapshot: serde_json::Value =
                                                serde_json::from_str(&raw).expect("fixture");
                                            snapshot["projection"]["thread"]["id"] =
                                                req.payload["threadId"].clone();
                                            let chunk = FromServer::Chunk {
                                                request_id: req.id,
                                                values: vec![
                                                    snapshot,
                                                    json!({"kind": "synchronized"}),
                                                ],
                                            };
                                            let _ = ws
                                                .send(Message::Text(
                                                    encode_server_frame(&chunk).into(),
                                                ))
                                                .await;
                                        }
                                        "projects.ensureScratch" => {
                                            let reply = FromServer::Exit {
                                                request_id: req.id,
                                                exit: Exit::success(json!({
                                                    "projectId": "proj-scratch"
                                                })),
                                            };
                                            let _ = ws
                                                .send(Message::Text(
                                                    encode_server_frame(&reply).into(),
                                                ))
                                                .await;
                                        }
                                        "orchestration.launchThread" => {
                                            let tid = req.payload["threadId"]
                                                .as_str()
                                                .unwrap_or("launched-1");
                                            let reply = FromServer::Exit {
                                                request_id: req.id,
                                                exit: Exit::success(json!({
                                                    "threadId": tid,
                                                    "sequence": 2
                                                })),
                                            };
                                            let _ = ws
                                                .send(Message::Text(
                                                    encode_server_frame(&reply).into(),
                                                ))
                                                .await;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        return;
                    }

                    let mut raw = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        let Ok(read_n) = tcp.read(&mut tmp).await else {
                            return;
                        };
                        if read_n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&tmp[..read_n]);
                        if let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&raw[..hdr_end]);
                            let content_len = headers
                                .lines()
                                .find_map(|line| {
                                    let (name, val) = line.split_once(':')?;
                                    name.trim()
                                        .eq_ignore_ascii_case("content-length")
                                        .then(|| val.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            if raw.len() >= hdr_end + 4 + content_len {
                                break;
                            }
                        }
                    }
                    let req_str = String::from_utf8_lossy(&raw);
                    let (status_line, body) =
                        if req_str.starts_with("GET /.well-known/conn/environment") {
                            (
                                "HTTP/1.1 200 OK",
                                json!({"environmentId":environment}).to_string(),
                            )
                        } else if req_str.starts_with("GET /api/auth/session") {
                            let expected_header = format!("authorization: bearer {valid_bearer}");
                            let authed = req_str
                                .lines()
                                .any(|line| line.eq_ignore_ascii_case(&expected_header));
                            (
                                "HTTP/1.1 200 OK",
                                json!({ "authenticated": authed }).to_string(),
                            )
                        } else if req_str.starts_with("POST /oauth/token") {
                            if req_str.contains(&format!("subject_token={expected_code}")) {
                                (
                                    "HTTP/1.1 200 OK",
                                    json!({ "access_token": issued_bearer }).to_string(),
                                )
                            } else {
                                (
                                    "HTTP/1.1 401 Unauthorized",
                                    json!({ "error": "invalid_credential" }).to_string(),
                                )
                            }
                        } else {
                            ("HTTP/1.1 404 Not Found", "{}".to_owned())
                        };
                    let resp = format!(
                        "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tcp.write_all(resp.as_bytes()).await;
                });
            }
        });

        (base_url, task)
    }

    #[test]
    fn maps_me_fleet_primary_agent_profiles_and_bound_profile() {
        let transport = MockHub::new(|req| {
            match (req.method, req.path.as_str()) {
            (HubMethod::Get, "/me") => Ok(HubResponse {
                status: 200,
                body: json!({
                    "data": {
                        "name": "nick-iphone",
                        "profile": {
                            "id": 7,
                            "name": "Nick",
                            "settings_version": 5,
                            "updated_at": "2026-11-22T10:00:00Z"
                        }
                    }
                })
                .to_string(),
            }),
            (HubMethod::Get, "/profiles") => Ok(HubResponse {
                status: 200,
                body: json!({
                    "data": [{
                        "id": 7,
                        "name": "Nick",
                        "settings_version": 5,
                        "updated_at": "2026-11-22T10:00:00Z"
                    }]
                })
                .to_string(),
            }),
            (HubMethod::Get, "/profiles/7/settings") => Ok(HubResponse {
                status: 200,
                body: json!({
                    "data": {
                        "profile_id": 7,
                        "version": 5,
                        "updated_at": "2026-11-22T10:00:00Z",
                        "settings": {
                            "workspaces": [{
                                "id": "ws-orbit",
                                "name": "Orbit",
                                "color": "blue",
                                "icon": "globe",
                                "image": null,
                                "projectRefs": ["env-1:/srv/workspace"],
                                "projectKeys": ["orbit"]
                            }],
                            "appearance": {
                                "schema": 1,
                                "mode": "dark",
                                "contrast": 50,
                                "themes": {
                                    "light": { "id": "conn", "source": "stock" },
                                    "dark": { "id": "dark-ocean", "source": "builtin" }
                                },
                                "customThemes": [{
                                    "id": "midnight",
                                    "name": "Midnight",
                                    "appearance": "dark",
                                    "colors": { "canvas": "#0b1220" }
                                }]
                            }
                        }
                    }
                })
                .to_string(),
            }),
            (HubMethod::Get, "/nodes") => Ok(HubResponse {
                status: 200, body: json!({"data":[{"name":"beast","roles":["app-dev"]}]}).to_string(),
            }),
            (HubMethod::Get, "/projects") => Ok(HubResponse {
                status: 200, body: json!({"data":[{"id":78,"slug":"orbit","name":"Orbit"}]}).to_string(),
            }),
            (HubMethod::Get, "/instances") => Ok(HubResponse {
                status: 200, body: json!({"data":[{
                    "id":42,"name":"task-42","project":"orbit","project_id":78,"node":"beast",
                    "status":"active","power":"awake","conn":{"environment_id":"inst-42","url":"http://10.44.0.7:3900"},
                }]}).to_string(),
            }),
            other => panic!("unexpected Hub call: {other:?}"),
        }
        });

        let orbit = OrbitCore::with_transport(transport).expect("OrbitCore");

        let me = futures::executor::block_on(orbit.me()).expect("me");
        assert_eq!(me.name, "nick-iphone", "node name mapped");
        assert!(me.wireguard_ip.is_empty());
        assert_eq!(
            me.profile.as_ref().map(|p| p.id),
            Some(7),
            "bound profile id mapped"
        );

        let fleet = futures::executor::block_on(orbit.fleet()).expect("fleet");
        assert_eq!(fleet.len(), 1);
        assert_eq!(fleet[0].instance_id, Some(42));
        assert_eq!(fleet[0].power_state, Some(FfiOrbitPowerState::Running));
        assert!(
            futures::executor::block_on(orbit.primary_agent())
                .expect("primary_agent")
                .is_none()
        );

        let profiles = futures::executor::block_on(orbit.profiles()).expect("profiles");
        assert_eq!(profiles.len(), 1, "profiles list mapped");

        let bound = futures::executor::block_on(orbit.bound_profile())
            .expect("bound_profile")
            .expect("profile is bound");
        assert_eq!(bound.profile.id, 7, "bound profile metadata mapped");
        assert_eq!(bound.settings.workspaces.len(), 1, "workspaces mapped");
        assert!(
            orbit_workspace_matches_project(
                bound.settings.workspaces[0].clone(),
                "p1".to_owned(),
                "Orbit".to_owned(),
                "/srv/workspace".to_owned(),
            ),
            "workspace_matches_project delegates to conn_orbit"
        );
        let appearance = bound
            .settings
            .appearance
            .expect("appearance section parsed");
        assert_eq!(
            appearance.mode,
            FfiOrbitAppearanceMode::Dark,
            "appearance mode mapped"
        );
        assert_eq!(
            appearance.light_theme_id, "conn-light",
            "stock light slot normalized"
        );
        assert_eq!(
            appearance.dark_theme_id, "dark-ocean",
            "builtin dark slot preserved"
        );
        assert_eq!(
            appearance.custom_themes.len(),
            1,
            "custom themes mapped with palette colors"
        );
        assert_eq!(
            appearance.custom_themes[0]
                .colors
                .get("canvas")
                .map(String::as_str),
            Some("#0b1220"),
            "custom theme color entry preserved"
        );
    }

    fn task_show_fixture() -> Value {
        serde_json::from_str(include_str!(
            "../../conn-orbit/testdata/task_show_6296.json"
        ))
        .expect("task:show fixture")
    }

    fn task_record_fixture(task: Value, roster: Result<HubResponse, HubError>) -> Arc<OrbitCore> {
        let fixtures = FixtureTransport::new(FixtureScenario::Default);
        let hub = MockHub::new(move |request| {
            assert!(request.root);
            assert_eq!(request.method, HubMethod::Get);
            match request.path.as_str() {
                "/tasks/6296" => Ok(HubResponse {
                    status: 200,
                    body: task.to_string(),
                }),
                "/tasks/6296/agents" => roster.clone(),
                _ => fixtures.answer(&request),
            }
        });
        OrbitCore::with_transport(hub).expect("fixture core")
    }

    fn read_task_with_empty_roster(task: Value) -> FfiTaskDetail {
        let orbit = task_record_fixture(
            task,
            Ok(HubResponse {
                status: 200,
                body: json!({"data": []}).to_string(),
            }),
        );
        futures::executor::block_on(orbit.task_detail(6296)).expect("task detail")
    }

    mod task_objectives {
        use super::*;

        #[test]
        fn task_detail_objectives_decode_in_position_order_with_optional_fields() {
            let mut task = task_show_fixture();
            let objectives = &mut task["data"]["objectives"];
            assert_eq!(objectives[0]["position"], 2);
            assert_eq!(objectives[1]["position"], 1);
            assert!(objectives[1].get("requires_hosted_ci").is_none());
            objectives[0]["future_field"] = json!({"extra": true});

            assert_eq!(
                read_task_with_empty_roster(task).objectives,
                [
                    FfiTaskObjective {
                        id: "fix".into(),
                        position: 1,
                        title: "Remove the race".into(),
                        area: Some("Browser".into()),
                        verify_note: Some("Check both fixtures.".into()),
                        requires_hosted_ci: false,
                        checked: true,
                    },
                    FfiTaskObjective {
                        id: "browser-check".into(),
                        position: 2,
                        title: "Run the browser checks".into(),
                        area: None,
                        verify_note: None,
                        requires_hosted_ci: true,
                        checked: false,
                    },
                ]
            );
        }

        #[test]
        fn task_detail_objectives_are_empty_for_legacy_subtasks_and_deliverables() {
            let mut task = task_show_fixture();
            let data = task["data"].as_object_mut().expect("task");
            data.remove("objectives");
            data.insert(
                "subtasks".into(),
                json!([{
                    "id": 6297, "position": 1, "title": "Legacy step", "status": "completed"
                }]),
            );
            data.insert(
                "deliverables".into(),
                json!([{
                    "id": "proof", "type": "review", "description": "Review the step"
                }]),
            );

            let detail = read_task_with_empty_roster(task);
            assert_eq!(detail.summary.id, 6296);
            assert_eq!(detail.summary.subtask_counts.completed, 1);
            assert!(detail.objectives.is_empty());
        }
    }

    #[test]
    fn task_detail_agents_failure_keeps_objectives_and_redacts_diagnostics() {
        const SECRET: &str = "synthetic-roster-token";
        for roster in [
            Err(HubError::Network(format!("Authorization: Bearer {SECRET}"))),
            Ok(HubResponse {
                status: 503,
                body: json!({"error": {"code": "unavailable", "message": SECRET}}).to_string(),
            }),
            Ok(HubResponse {
                status: 200,
                body: json!({"data": [{"id": SECRET}]}).to_string(),
            }),
        ] {
            let orbit = task_record_fixture(task_show_fixture(), roster);
            let detail = futures::executor::block_on(orbit.task_detail(6296)).expect("detail");
            assert_eq!(detail.summary.id, 6296);
            assert_eq!(detail.objectives.len(), 2);
            assert_eq!(detail.objectives[0].id, "fix");
            assert!(detail.agents.is_empty());
            let message = detail.agents_error.expect("visible roster error");
            assert!(!message.contains(SECRET));
            assert_eq!(message, "Could not load agents.");
        }
    }

    #[test]
    fn task_detail_agents_empty_roster_is_not_an_error() {
        let detail = read_task_with_empty_roster(task_show_fixture());
        assert!(detail.agents.is_empty());
        assert_eq!(detail.agents_error, None);
        assert_eq!(detail.objectives.len(), 2);
    }

    #[test]
    fn maps_tasks_board_insights_detail_and_error_scenarios_via_fixture_transport() {
        let transport = Arc::new(FixtureTransport::new(FixtureScenario::Default));
        let orbit = OrbitCore::with_transport(transport).expect("OrbitCore");

        let board = futures::executor::block_on(orbit.tasks_board(FfiTasksBoardQuery {
            project_id: None,
            search_query: Some("#482".to_owned()),
            hidden_lanes: vec![FfiTaskLane::Backlog],
            insights_period: Some(FfiInsightsPeriod::Month),
            limit: Some(50),
        }))
        .expect("tasks_board");

        assert_eq!(board.lanes.len(), 3, "hidden Backlog lane excluded");
        let in_progress = board
            .lanes
            .iter()
            .find(|l| l.id == FfiTaskLane::InProgress)
            .expect("InProgress lane");
        assert_eq!(in_progress.tasks.len(), 1, "search matched task #482");
        assert_eq!(in_progress.tasks[0].id, 482, "task 482 present");
        assert_eq!(
            in_progress.tasks[0].label.as_deref(),
            Some("Working"),
            "finer task label mapped"
        );
        assert_eq!(
            in_progress.tasks[0]
                .pull_request
                .as_ref()
                .map(|pr| pr.number),
            Some(1931),
            "PR link mapped"
        );
        let strip = board.insights.expect("insights strip populated");
        assert_eq!(strip.cards.len(), 8, "all 8 KPI insight cards mapped");

        let orbit = task_record_fixture(
            task_show_fixture(),
            Ok(HubResponse {
                status: 200,
                body: include_str!("../../conn-orbit/testdata/task_agents_6296.json").to_owned(),
            }),
        );
        let detail = futures::executor::block_on(orbit.task_detail(6296)).expect("task_detail");
        assert_eq!(detail.summary.id, 6296);
        let [first, second] = detail.objectives.as_slice() else {
            panic!("expected both objectives");
        };
        assert_eq!(
            (first.position, first.title.as_str()),
            (1, "Remove the race")
        );
        assert_eq!(first.area.as_deref(), Some("Browser"));
        assert_eq!(first.verify_note.as_deref(), Some("Check both fixtures."));
        assert!(first.checked && !first.requires_hosted_ci);
        assert_eq!((second.position, second.id.as_str()), (2, "browser-check"));
        assert!(!second.checked && second.requires_hosted_ci);
        assert_eq!(detail.agents_error, None);
        let [implementer, reviewer] = detail.agents.as_slice() else {
            panic!("expected both agents");
        };
        assert_eq!(implementer.role, FfiAgentRole::Implementer);
        assert_eq!(implementer.scope.as_deref(), Some("per_task_group"));
        assert_eq!(implementer.state, Some(FfiAgentState::Working));
        assert!(implementer.conversation.is_some());
        assert_eq!(reviewer.role, FfiAgentRole::Reviewer);
        assert_eq!(reviewer.state, Some(FfiAgentState::Stopped));
        assert_eq!(reviewer.state_text, "Stopped");
        assert_eq!(reviewer.state_tone, FfiStatusTone::Muted);
        assert!(reviewer.conversation.is_none());

        // Error scenario mapping.
        for (scenario, expected_reason) in [
            (FixtureScenario::NotANode, FfiOrbitErrorReason::NotANode),
            (
                FixtureScenario::AccessRequired,
                FfiOrbitErrorReason::AccessRequired,
            ),
            (
                FixtureScenario::ExtensionDisabled,
                FfiOrbitErrorReason::ExtensionDisabled,
            ),
            (
                FixtureScenario::Unreachable,
                FfiOrbitErrorReason::Unreachable,
            ),
        ] {
            let err_orbit = OrbitCore::with_transport(Arc::new(FixtureTransport::new(scenario)))
                .expect("error OrbitCore");
            let err =
                futures::executor::block_on(err_orbit.tasks_board(FfiTasksBoardQuery::default()))
                    .expect_err("expected scenario error");
            assert!(
                matches!(err, FfiError::Orbit { reason, .. } if reason == expected_reason),
                "scenario {scenario:?} expected {expected_reason:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn connects_to_an_omega_instance_with_its_held_bearer() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test runtime");
        let (url, task) = rt.block_on(spawn_mock_conn_server(
            "env-feature",
            "held-bearer",
            "unused",
            "unused",
            ORBIT_CLONE_WORKSPACE,
        ));
        let transport = MockHub::new(move |req| {
            assert_eq!(req.path, "/environments/env-feature/session");
            assert_eq!(req.method, HubMethod::Get);
            assert!(!req.root);
            Ok(HubResponse {
                status: 200,
                body: json!({"data": {
                    "environment_id": "env-feature", "url": url, "token_type": "Bearer",
                    "access_token": "held-bearer", "expires_at": null,
                }})
                .to_string(),
            })
        });
        let orbit = OrbitCore::with_transport(transport).expect("OrbitCore");
        let listener = Arc::new(TestCoreListener::default());
        let core = futures::executor::block_on(orbit.connect_environment(
            "env-feature".to_owned(),
            None,
            listener.clone(),
        ))
        .expect("connect with held session");
        assert!(listener.wait_for(Duration::from_secs(5), |state| {
            state.connected && state.bearer.as_deref() == Some("held-bearer")
        }));
        core.disconnect();
        task.abort();
    }

    const HOLD_OP: &str = "00000000-0000-4000-8000-000000000001";
    /// A synthetic secret: it must never reach an FFI error.
    const HOLD_CANARY: &str = "canary-SECRET-7f3a91";

    /// A `conn.session_hold` Operation in the Hub's shape (`contracts/conn-session.json`).
    fn hold_operation(status: &str, error_code: Value) -> Value {
        json!({"data": {
            "id": HOLD_OP, "node": "dev", "kind": "conn.session_hold",
            "input": {"held_id": 1, "instance_id": 1, "consumer": "phone"},
            "status": status,
            "result": if status == "succeeded" {
                json!({"instance_id": 1, "consumer": "phone"})
            } else {
                Value::Null
            },
            "error": if status == "failed" { json!(format!("agent said {HOLD_CANARY}")) } else { Value::Null },
            "error_code": error_code,
            "created_at": "2026-01-01T00:00:00+00:00", "finished_at": null,
            "poll_after_seconds": if status == "running" { json!(1) } else { Value::Null }
        }})
    }

    fn hold_answer(status: u16, body: &Value) -> Result<HubResponse, HubError> {
        Ok(HubResponse {
            status,
            body: body.to_string(),
        })
    }

    #[test]
    fn connects_after_a_hold_operation_for_the_known_instance() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test runtime");
        let (url, task) = rt.block_on(spawn_mock_conn_server(
            "env-feature",
            "held-bearer",
            "unused",
            "unused",
            ORBIT_CLONE_WORKSPACE,
        ));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        let transport = MockHub::new(move |req| {
            assert!(conn_orbit::hub::checked_url(&req).is_ok());
            let mut seen = seen.lock().expect("calls");
            seen.push((req.path.clone(), req.root, req.timeout));
            match (seen.len(), req.path.as_str()) {
                (1, "/environments/env-feature/session") => {
                    hold_answer(202, &hold_operation("running", Value::Null))
                }
                (2, path) if path == format!("/operations/{HOLD_OP}") => {
                    hold_answer(200, &hold_operation("succeeded", Value::Null))
                }
                (3, "/environments/env-feature/session") => hold_answer(
                    200,
                    &json!({"data": {
                        "environment_id": "env-feature", "url": url, "token_type": "Bearer",
                        "access_token": "held-bearer", "expires_at": null,
                    }}),
                ),
                other => panic!("unexpected call: {other:?}"),
            }
        });
        let orbit = OrbitCore::with_transport(transport).expect("OrbitCore");
        let listener = Arc::new(TestCoreListener::default());
        let core = futures::executor::block_on(orbit.connect_environment_for(
            "env-feature".to_owned(),
            Some(1),
            listener.clone(),
        ))
        .expect("connect after the hold");
        assert!(listener.wait_for(Duration::from_secs(5), |state| {
            state.connected && state.bearer.as_deref() == Some("held-bearer")
        }));
        core.disconnect();
        let calls = calls.lock().expect("calls").clone();
        assert_eq!(calls.len(), 3, "session, Operation, session: {calls:?}");
        assert!(calls[1].1, "the Operation is read below /api/v1");
        let timeouts: Vec<_> = calls.iter().map(|(_, _, t)| t.expect("bounded")).collect();
        assert!(
            timeouts.windows(2).all(|pair| pair[1] < pair[0]),
            "one shrinking deadline: {timeouts:?}"
        );
        task.abort();
    }

    #[test]
    fn held_session_ends_map_to_distinct_ffi_errors_without_secrets() {
        let hold_error = |instance_id: Option<i64>, replies: Vec<Result<HubResponse, HubError>>| {
            let mut replies = replies.into_iter();
            let transport = MockHub::new(move |_| replies.next().expect("scripted reply"));
            let orbit = OrbitCore::with_transport(transport).expect("OrbitCore");
            futures::executor::block_on(orbit.connect_environment_for(
                "env-feature".to_owned(),
                instance_id,
                Arc::new(TestCoreListener::default()),
            ))
            .expect_err("no session")
        };
        let orbit_error = |error: FfiError| match error {
            FfiError::Orbit { message, reason } => {
                assert!(!message.contains(HOLD_CANARY), "leaked: {message}");
                (message, reason)
            }
            other => panic!("expected an Orbit error: {other:?}"),
        };
        // Revoked access.
        let (_, reason) = orbit_error(hold_error(
            None,
            vec![hold_answer(
                403,
                &json!({"error": {"code": "node_access.required", "message": HOLD_CANARY}}),
            )],
        ));
        assert_eq!(reason, FfiOrbitErrorReason::AccessRequired);
        // Another 409: not retried (one reply scripted), and named by its code.
        let (message, reason) = orbit_error(hold_error(
            None,
            vec![hold_answer(
                409,
                &json!({"error": {"code": "conn.environment_unavailable", "message": HOLD_CANARY}}),
            )],
        ));
        assert_eq!(reason, FfiOrbitErrorReason::Hub);
        assert!(
            message.contains("conn.environment_unavailable"),
            "{message}"
        );
        // A failed hold: its code, never its error text, and no wake.
        let (message, _) = orbit_error(hold_error(
            None,
            vec![hold_answer(
                202,
                &hold_operation("failed", json!("conn.environment_asleep")),
            )],
        ));
        assert!(message.contains("conn.environment_asleep"), "{message}");
        assert!(message.contains(HOLD_OP), "{message}");
        // The hold names another Instance than the caller knows.
        let (message, _) = orbit_error(hold_error(
            Some(7),
            vec![hold_answer(202, &hold_operation("running", Value::Null))],
        ));
        assert!(message.contains("InstanceId"), "{message}");
        // A held session whose bearer would leak through a decode error.
        let (message, reason) = orbit_error(hold_error(
            None,
            vec![hold_answer(
                200,
                &json!({"data": {
                    "environment_id": "env-feature", "url": "http://10.44.0.5:3800",
                    "token_type": HOLD_CANARY, "access_token": HOLD_CANARY, "expires_at": null,
                }}),
            )],
        ));
        assert_eq!(reason, FfiOrbitErrorReason::Hub, "{message}");
        assert!(
            !message.contains("10.44.0.5"),
            "the descriptor stays out: {message}"
        );
    }

    #[test]
    fn dropping_a_connect_stops_its_held_session_read() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Hanging {
            dropped: Arc<AtomicBool>,
        }
        struct Flag(Arc<AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        impl conn_orbit::hub::HubTransport for Hanging {
            fn send(&self, _request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
                let flag = Flag(Arc::clone(&self.dropped));
                Box::pin(async move {
                    let _flag = flag;
                    std::future::pending().await
                })
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let orbit = OrbitCore::with_transport(Arc::new(Hanging {
            dropped: Arc::clone(&dropped),
        }))
        .expect("OrbitCore");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("caller runtime");
        rt.block_on(async {
            let connect = orbit.connect_environment(
                "env-feature".to_owned(),
                None,
                Arc::new(TestCoreListener::default()),
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(200), connect)
                    .await
                    .is_err(),
                "still reading when the caller gives up"
            );
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !dropped.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            dropped.load(Ordering::SeqCst),
            "the in-flight Hub request was dropped with the connect"
        );
    }

    pub(crate) fn hub_error(status: u16, code: &str) -> Result<HubResponse, HubError> {
        Ok(HubResponse {
            status,
            body: json!({ "error": { "code": code, "message": code } }).to_string(),
        })
    }

    fn failure_reason(outcome: FfiOrbitConnectOutcome) -> FfiOrbitConnectFailure {
        match outcome {
            FfiOrbitConnectOutcome::Failed { reason, .. } => reason,
            FfiOrbitConnectOutcome::Connected { core, .. } => {
                core.disconnect();
                panic!("expected a failed outcome")
            }
        }
    }

    #[test]
    fn connect_primary_agent_names_why_it_failed() {
        let cases: Vec<(
            &str,
            Box<dyn FnMut(HubRequest) -> Result<HubResponse, HubError> + Send>,
            FfiOrbitConnectFailure,
        )> = vec![
            (
                "unknown WireGuard address",
                Box::new(|_| hub_error(403, "peer.identity_unknown")),
                FfiOrbitConnectFailure::NotANode,
            ),
            (
                "Hub down",
                Box::new(|_| Err(HubError::Network("connection refused".to_owned()))),
                FfiOrbitConnectFailure::HubUnreachable,
            ),
            (
                "no Conn Server on the node registry",
                Box::new(|req| match req.path.as_str() {
                    "/me" => Ok(HubResponse {
                        status: 200,
                        body: json!({"data":{"name":"phone","profile":null}}).to_string(),
                    }),
                    "/nodes" => Ok(HubResponse {
                        status: 200,
                        body: json!({"data":[{"name":"agent","roles":["agent"]}]}).to_string(),
                    }),
                    "/instances" | "/projects" => Ok(HubResponse {
                        status: 200,
                        body: json!({"data":[]}).to_string(),
                    }),
                    other => panic!("unexpected path: {other}"),
                }),
                FfiOrbitConnectFailure::NoAgentNode,
            ),
        ];
        for (name, handler, expected) in cases {
            let orbit = OrbitCore::with_transport(MockHub::new(handler)).expect("core");
            let outcome = futures::executor::block_on(
                orbit.connect_primary_agent(None, Arc::new(TestCoreListener::default())),
            );
            assert_eq!(failure_reason(outcome), expected, "{name}");
        }

        // A Hub that answers and refuses this device is not bypassed by a saved session.
        let orbit =
            OrbitCore::with_transport(MockHub::new(|_| hub_error(403, "peer.identity_unknown")))
                .expect("core");
        let outcome = futures::executor::block_on(orbit.connect_primary_agent(
            Some(FfiOrbitSession {
                server_id: "node-agent".to_owned(),
                server_url: "http://127.0.0.1:9".to_owned(),
                bearer: "good-bearer".to_owned(),
            }),
            Arc::new(TestCoreListener::default()),
        ));
        assert_eq!(
            failure_reason(outcome),
            FfiOrbitConnectFailure::NotANode,
            "a 403 with a saved session still says not an Orbit Node"
        );

        // A saved session whose server no longer answers opens nothing when the Hub is
        // down, and a Node the Hub no longer grants is never opened with its saved bearer.
        let saved = || {
            Some(FfiOrbitSession {
                server_id: "node-agent".to_owned(),
                server_url: "http://127.0.0.1:9".to_owned(),
                bearer: "good-bearer".to_owned(),
            })
        };
        let down = OrbitCore::with_transport(MockHub::new(|_| {
            Err(HubError::Network("connection refused".to_owned()))
        }))
        .expect("core");
        let outcome = futures::executor::block_on(
            down.connect_primary_agent(saved(), Arc::new(TestCoreListener::default())),
        );
        assert_eq!(
            failure_reason(outcome),
            FfiOrbitConnectFailure::HubUnreachable,
            "a saved server that doesn't answer is not used when the Hub is down"
        );
        let no_node = OrbitCore::with_transport(MockHub::new(|req| match req.path.as_str() {
            "/me" => Ok(HubResponse {
                status: 200,
                body: json!({"data":{"name":"phone","profile":null}}).to_string(),
            }),
            "/nodes" | "/instances" | "/projects" => Ok(HubResponse {
                status: 200,
                body: json!({"data":[]}).to_string(),
            }),
            other => panic!("unexpected path: {other}"),
        }))
        .expect("core");
        let outcome = futures::executor::block_on(
            no_node.connect_primary_agent(saved(), Arc::new(TestCoreListener::default())),
        );
        assert_eq!(
            failure_reason(outcome),
            FfiOrbitConnectFailure::NoAgentNode,
            "a Node the Hub no longer grants is not opened with its saved bearer"
        );
    }

    #[test]
    fn connect_primary_agent_reconnects_a_saved_node_when_the_hub_cannot_confirm() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test runtime");
        let (url, task) = rt.block_on(spawn_mock_conn_server(
            "node-agent",
            "saved-bearer",
            "unused",
            "unused",
            ORBIT_CLONE_WORKSPACE,
        ));
        let saved = || {
            Some(FfiOrbitSession {
                server_id: "node-agent".to_owned(),
                server_url: url.clone(),
                bearer: "saved-bearer".to_owned(),
            })
        };

        // The Hub can't be read at all.
        let down = OrbitCore::with_transport(MockHub::new(|_| {
            Err(HubError::Network("connection refused".to_owned()))
        }))
        .expect("core");
        let listener = Arc::new(TestCoreListener::default());
        let outcome =
            futures::executor::block_on(down.connect_primary_agent(saved(), listener.clone()));
        assert!(
            matches!(&outcome, FfiOrbitConnectOutcome::Connected { server_id, .. } if server_id == "node-agent"),
            "an unreachable Hub falls back to the saved Node: {outcome:?}"
        );
        assert!(
            listener.wait_for(Duration::from_secs(10), |state| state.connected),
            "the saved bearer connected"
        );
        if let FfiOrbitConnectOutcome::Connected { core, .. } = outcome {
            core.disconnect();
        }

        // The Hub grants the Node but its held session read runs out of time.
        let held = OrbitCore::with_transport(MockHub::new(|req| {
            let data = match req.path.as_str() {
                "/me" => json!({"name":"phone","profile":null}),
                "/nodes" => json!([{
                    "name":"agent","host":"10.44.0.17","wireguard_ip":"10.44.0.17",
                    "online":true,"roles":["agent"],
                    "conn":{"environment_id":"node-agent","label":"agent",
                            "url":"http://10.44.0.17:3773","is_primary_agent":true}
                }]),
                "/instances" | "/projects" => json!([]),
                path if path.starts_with("/environments/") => {
                    return hub_error(504, "conn.session_timeout");
                }
                other => panic!("unexpected path: {other}"),
            };
            Ok(HubResponse {
                status: 200,
                body: json!({"data": data}).to_string(),
            })
        }))
        .expect("core");
        let listener = Arc::new(TestCoreListener::default());
        let outcome =
            futures::executor::block_on(held.connect_primary_agent(saved(), listener.clone()));
        let FfiOrbitConnectOutcome::Connected {
            core, server_id, ..
        } = outcome
        else {
            panic!("a hold that ran out of time falls back to the saved Node: {outcome:?}");
        };
        assert_eq!(server_id, "node-agent");
        assert!(
            listener.wait_for(Duration::from_secs(10), |state| state.connected),
            "the saved bearer connected"
        );
        core.disconnect();
        task.abort();
    }

    /// The Hub gives every Node a UUID string `id`. The phone reaches the Node marked primary
    /// whatever it is called and without an `agent` role, ahead of a saved granted Node. The same
    /// Nodes without a grant open nothing, the saved session included.
    #[test]
    fn connect_primary_agent_reaches_the_granted_primary_among_nodes_with_uuids() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test runtime");
        let (url, task) = rt.block_on(spawn_mock_conn_server(
            "env-studio",
            "held-bearer",
            "unused",
            "unused",
            ORBIT_CLONE_WORKSPACE,
        ));
        let orbit = |granted: bool| {
            let url = url.clone();
            let transport = MockHub::new(move |req| {
                let conn = |environment: &str, url: &str, primary: bool| {
                    granted.then(|| {
                        json!({"environment_id": environment, "label": null, "url": url,
                               "is_primary_agent": primary})
                    })
                };
                let data = match req.path.as_str() {
                    "/me" => json!({"name": "phone", "profile": null}),
                    "/nodes" => json!([
                        {"id": "00000000-0000-4000-8000-000000000001", "name": "atlas",
                         "host": "10.44.0.16", "online": true, "roles": [],
                         "conn": conn("env-atlas", "http://10.44.0.16:3773", false)},
                        {"id": "00000000-0000-4000-8000-000000000002", "name": "studio",
                         "host": "10.44.0.17", "online": true,
                         "roles": [{"role": "app-dev", "status": "active"}],
                         "conn": conn("env-studio", &url, true)}
                    ]),
                    "/environments/env-studio/session" if granted => json!({
                        "environment_id": "env-studio", "url": url, "token_type": "Bearer",
                        "access_token": "held-bearer", "expires_at": null,
                    }),
                    other => panic!("unexpected path: {other}"),
                };
                Ok(HubResponse {
                    status: 200,
                    body: json!({"data": data}).to_string(),
                })
            });
            OrbitCore::with_transport(transport).expect("core")
        };
        let saved = |server_id: &str, bearer: &str| {
            Some(FfiOrbitSession {
                server_id: server_id.to_owned(),
                server_url: url.clone(),
                bearer: bearer.to_owned(),
            })
        };

        let listener = Arc::new(TestCoreListener::default());
        let outcome = futures::executor::block_on(
            orbit(true).connect_primary_agent(saved("env-atlas", "unused"), listener.clone()),
        );
        let FfiOrbitConnectOutcome::Connected {
            core,
            server_id,
            label,
            ..
        } = outcome
        else {
            panic!("the granted primary Node connects: {outcome:?}");
        };
        assert_eq!(server_id, "env-studio");
        assert_eq!(label, "studio");
        assert!(
            listener.wait_for(Duration::from_secs(10), |state| state.connected),
            "the held session connected"
        );
        core.disconnect();

        // The saved bearer would open this server, so only the missing grant keeps it closed.
        let listener = Arc::new(TestCoreListener::default());
        let outcome = futures::executor::block_on(
            orbit(false)
                .connect_primary_agent(saved("env-studio", "held-bearer"), listener.clone()),
        );
        assert_eq!(
            failure_reason(outcome),
            FfiOrbitConnectFailure::NoAgentNode,
            "Nodes without a grant are not opened"
        );
        assert!(
            !listener.wait_for(Duration::from_millis(300), |state| state.connected),
            "the saved session opened nothing"
        );
        task.abort();
    }

    /// A server that answers every request, the WebSocket handshake included, with 401.
    pub(crate) async fn spawn_rejecting_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = tcp.read(&mut buf).await.unwrap_or(0);
                if buf[..n].starts_with(b"GET /.well-known/conn/environment") {
                    let body = r#"{"environmentId":"node-agent"}"#;
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tcp.write_all(reply.as_bytes()).await;
                    continue;
                }
                let _ = tcp
                    .write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn a_rejected_bearer_ends_an_orbit_session_but_not_a_manual_one() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test tokio rt");
        let url = rt.block_on(spawn_rejecting_server());
        let bearer = || FfiCredential::Bearer {
            token: "revoked".to_owned(),
        };

        // A reused Orbit bearer the server rejects ends the connection, and says why.
        let listener = Arc::new(TestCoreListener::default());
        let core = ConnCore::start(
            url.clone(),
            bearer(),
            listener.clone(),
            Some("node-agent".to_owned()),
        )
        .expect("start");
        assert!(
            listener.wait_for(Duration::from_secs(10), |s| s.failed.is_some()),
            "a rejected Orbit bearer ends the connection"
        );
        assert!(
            core.auth_rejected() && core.reused_bearer(),
            "the session sees a rejected, reused bearer"
        );
        core.disconnect();

        // A pairing the server refuses ends the connection; no bearer was reused.
        let listener = Arc::new(TestCoreListener::default());
        let core = ConnCore::start(
            url.clone(),
            FfiCredential::PairingCode {
                code: "refused".to_owned(),
            },
            listener.clone(),
            Some("node-agent".to_owned()),
        )
        .expect("start");
        assert!(
            listener.wait_for(Duration::from_secs(10), |s| s.failed.is_some()),
            "a refused pairing ends the connection"
        );
        assert!(
            !core.reused_bearer(),
            "a pairing code is not a reused bearer"
        );
        core.disconnect();

        // A manual session keeps retrying, as before.
        let listener = Arc::new(TestCoreListener::default());
        let core = ConnCore::connect(url, bearer(), listener.clone()).expect("connect");
        assert!(
            listener.wait_for(Duration::from_secs(10), |s| s.reconnecting),
            "a manual session retries"
        );
        assert!(core.auth_rejected(), "the rejection is still recorded");
        core.disconnect();
    }

    /// The Node registry decides whether a saved host Node is still this device's. A `503` from
    /// the Instance or Project registry neither hides a denial nor an empty grant, so the saved
    /// bearer stays home even though its server answers.
    #[test]
    fn a_registry_outage_never_lets_a_revoked_saved_node_in() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test runtime");
        let (url, task) = rt.block_on(spawn_mock_conn_server(
            "node-agent",
            "saved-bearer",
            "unused",
            "unused",
            ORBIT_CLONE_WORKSPACE,
        ));
        let me = || {
            Ok(HubResponse {
                status: 200,
                body: json!({"data":{"name":"phone","profile":null}}).to_string(),
            })
        };
        let cases: Vec<(
            &str,
            Box<dyn FnMut(HubRequest) -> Result<HubResponse, HubError> + Send>,
            FfiOrbitConnectFailure,
        )> = vec![
            (
                "no Node granted, siblings down",
                Box::new(move |req| match req.path.as_str() {
                    "/me" => me(),
                    "/nodes" => Ok(HubResponse {
                        status: 200,
                        body: json!({"data":[]}).to_string(),
                    }),
                    _ => hub_error(503, "http.503"),
                }),
                FfiOrbitConnectFailure::NoAgentNode,
            ),
            (
                "Node access revoked, siblings down",
                Box::new(move |req| match req.path.as_str() {
                    "/me" => me(),
                    "/nodes" => hub_error(403, "node_access.required"),
                    _ => hub_error(503, "http.503"),
                }),
                FfiOrbitConnectFailure::AccessDenied,
            ),
        ];
        for (name, handler, expected) in cases {
            let orbit = OrbitCore::with_transport(MockHub::new(handler)).expect("core");
            let listener = Arc::new(TestCoreListener::default());
            let outcome = futures::executor::block_on(orbit.connect_primary_agent(
                Some(FfiOrbitSession {
                    server_id: "node-agent".to_owned(),
                    server_url: url.clone(),
                    bearer: "saved-bearer".to_owned(),
                }),
                listener.clone(),
            ));
            assert_eq!(failure_reason(outcome), expected, "{name}");
            assert!(
                !listener.wait_for(Duration::from_millis(300), |state| state.connected),
                "{name}: the saved bearer opened nothing"
            );
        }
        task.abort();
    }

    #[test]
    fn a_saved_primary_node_omega_no_longer_grants_stays_closed() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test runtime");
        let (url, task) = rt.block_on(spawn_mock_conn_server(
            "node-agent",
            "saved-bearer",
            "unused",
            "unused",
            ORBIT_CLONE_WORKSPACE,
        ));
        let transport = MockHub::new(move |req| {
            let data = match req.path.as_str() {
                "/me" => json!({"name":"phone","profile":null}),
                "/nodes" => json!([{"name":"agent","roles":["agent"]}]),
                "/instances" | "/projects" => json!([]),
                other => panic!("unexpected path: {other}"),
            };
            Ok(HubResponse {
                status: 200,
                body: json!({"data": data}).to_string(),
            })
        });
        let orbit = OrbitCore::with_transport(transport).expect("OrbitCore");
        let listener = Arc::new(TestCoreListener::default());
        let outcome = futures::executor::block_on(orbit.connect_primary_agent(
            Some(FfiOrbitSession {
                server_id: "node-agent".to_owned(),
                server_url: url,
                bearer: "saved-bearer".to_owned(),
            }),
            listener.clone(),
        ));
        assert_eq!(
            failure_reason(outcome),
            FfiOrbitConnectFailure::NoAgentNode,
            "without the Hub's held session the saved bearer opens nothing"
        );
        assert!(
            !listener.wait_for(Duration::from_millis(300), |state| state.connected),
            "the saved Node never connected"
        );
        task.abort();
    }

    #[test]
    fn creates_an_omega_instance_and_starts_a_thread_with_its_held_session() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test runtime");
        let (url, task) = runtime.block_on(spawn_mock_conn_server(
            "env-feature",
            "held-bearer",
            "unused",
            "unused",
            ORBIT_CLONE_WORKSPACE,
        ));
        let hub = MockHub::new(move |request| {
            assert!(conn_orbit::hub::checked_url(&request).is_ok());
            let (status, data) = match (request.method, request.path.as_str()) {
                (HubMethod::Get, "/projects") => (
                    200,
                    json!([{
                        "id":78,"slug":"example","name":"Example","type":"package","default_branch":"main",
                    }]),
                ),
                (HubMethod::Get, "/nodes") => (200, json!([{"name":"beast","roles":["app-dev"]}])),
                (HubMethod::Get, "/instances") => (
                    200,
                    json!([
                        {"id":41,"project_id":78,"project":"example","name":"default","node":"beast",
                         "kind":"development","status":"active","branch":"main"},
                        {"id":42,"project_id":78,"project":"example","name":"checkout","node":"beast",
                         "kind":"development","status":"active","branch":"feature/checkout","power":"awake",
                         "conn":{"environment_id":"env-feature","url":url}}
                    ]),
                ),
                (HubMethod::Post, "/instances") => {
                    let body: Value =
                        serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                    assert_eq!(
                        body,
                        json!({"project":"example","node":"beast","name":"checkout","branch":"feature/checkout"})
                    );
                    assert!(
                        request
                            .idempotency_key
                            .as_deref()
                            .unwrap()
                            .ends_with(":create")
                    );
                    (
                        202,
                        json!({"id":"9e0ca5d8-da15-4f2c-a30a-5e11629c94ec","kind":"instance.create",
                                 "status":"running","input":{"instance_id":42},"poll_after_seconds":1}),
                    )
                }
                (HubMethod::Get, "/operations/9e0ca5d8-da15-4f2c-a30a-5e11629c94ec") => (
                    200,
                    json!({"id":"9e0ca5d8-da15-4f2c-a30a-5e11629c94ec","kind":"instance.create",
                                 "status":"succeeded","result":{"instance_id":42,"branch":"feature/checkout"}}),
                ),
                (HubMethod::Get, "/environments/env-feature/session") => (
                    200,
                    json!({
                        "environment_id":"env-feature","url":url,"token_type":"Bearer",
                        "access_token":"held-bearer","expires_at":null,
                    }),
                ),
                other => panic!("unexpected route: {other:?}"),
            };
            Ok(HubResponse {
                status,
                body: json!({"data":data}).to_string(),
            })
        });
        let orbit = OrbitCore::with_transport(hub).expect("OrbitCore");
        let listener = Arc::new(TestCoreListener::default());
        let started = futures::executor::block_on(orbit.start_project_thread(
            FfiOrbitProjectTarget::NewInstance {
                project_id: 78,
                instance_name: Some("checkout".to_owned()),
                reservation_id: Some("stale-reservation".to_owned()),
                branch: Some(FfiOrbitBranchSelection::Existing {
                    name: "feature/checkout".to_owned(),
                }),
            },
            "Continue the branch".to_owned(),
            listener,
        ))
        .expect("start thread");
        assert_eq!(started.environment_id, "env-feature");
        assert_eq!(started.instance_id, Some(42));
        assert_eq!(started.project_id, "proj-1");
        assert!(!started.thread_id.is_empty());
        started.core.disconnect();
        task.abort();
    }

    #[test]
    fn realtime_subscription_polls_without_nats_url_and_reads_me() {
        const PROFILE_CHANNEL: &str = "private-conn-profile.0123456789abcdef0123456789abcdef";
        let me_calls = Arc::new(AtomicUsize::new(0));
        let me_counter = Arc::clone(&me_calls);
        let transport = MockHub::new(move |req| {
            let body = match req.path.as_str() {
                "/realtime" => json!({ "data": {} }),
                "/me" => {
                    me_counter.fetch_add(1, Ordering::SeqCst);
                    json!({ "data": {
                        "id": 1, "name": "iphone", "wireguard_ip": "10.44.0.9",
                        "profile": null, "profile_channel": PROFILE_CHANNEL,
                    } })
                }
                _ => json!({}),
            };
            Ok(HubResponse {
                status: 200,
                body: body.to_string(),
            })
        });
        let orbit = OrbitCore::with_transport(transport).expect("orbit core");

        let (status_tx, status_rx) = std::sync::mpsc::channel();
        struct Observer {
            status_tx: std::sync::mpsc::Sender<FfiTasksLiveStatus>,
        }
        impl OrbitListener for Observer {
            fn on_tasks_changed(&self, _task_id: Option<i64>) {}
            fn on_realtime_status(&self, status: FfiTasksLiveStatus) {
                let _ = self.status_tx.send(status);
            }
            fn on_refused(&self, _reason: FfiOrbitErrorReason) {}
            fn on_fleet_changed(&self) {}
            fn on_profile_changed(&self) {}
            fn on_pull_requests_changed(&self) {}
        }

        orbit.start_realtime(Arc::new(Observer { status_tx }));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut saw_polling = false;
        while std::time::Instant::now() < deadline {
            if let Ok(status) = status_rx.recv_timeout(Duration::from_millis(200))
                && status == FfiTasksLiveStatus::Polling
            {
                saw_polling = true;
                break;
            }
        }
        assert!(
            saw_polling,
            "follower should transition to Polling without nats_url"
        );

        let me_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while me_calls.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < me_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            me_calls.load(Ordering::SeqCst) >= 1,
            "start_realtime should read /me"
        );

        orbit.stop_realtime();
        orbit.stop_realtime();
    }

    /// A case of the monorepo's `contracts/realtime-auth.json`.
    fn realtime_contract(case: &str) -> (u16, Value) {
        let contract: Value =
            serde_json::from_str(include_str!("../../../../contracts/realtime-auth.json"))
                .expect("the contract");
        let status = contract[case]["status"].as_u64().expect("a status");
        (
            u16::try_from(status).expect("a status"),
            contract[case]["answer"].clone(),
        )
    }

    fn admitted_me() -> (u16, Value) {
        let me = json!({ "data": {
            "id": 1, "name": "iphone", "wireguard_ip": "10.44.0.9", "profile": null,
        } });
        (200, me)
    }

    type HubAnswer = Arc<dyn Fn(&str) -> Option<(u16, Value)> + Send + Sync>;

    /// A Hub that answers by path, never when the test says `None`, and counts each request.
    struct RealtimeHub {
        answer: Mutex<HubAnswer>,
        asked: Mutex<HashMap<String, usize>>,
    }

    impl RealtimeHub {
        fn new(answer: impl Fn(&str) -> Option<(u16, Value)> + Send + Sync + 'static) -> Arc<Self> {
            Arc::new(Self {
                answer: Mutex::new(Arc::new(answer)),
                asked: Mutex::default(),
            })
        }

        fn answers(&self, answer: impl Fn(&str) -> Option<(u16, Value)> + Send + Sync + 'static) {
            *self.answer.lock().expect("answer") = Arc::new(answer);
        }

        /// How often `/realtime`, `/realtime/auth` and `/me` were asked for.
        fn asked(&self) -> [usize; 3] {
            let asked = self.asked.lock().expect("asked");
            ["/realtime", "/realtime/auth", "/me"]
                .map(|path| asked.get(path).copied().unwrap_or_default())
        }

        /// An `OrbitCore` on the test's own runtime, so its timers follow the test's clock.
        fn core(self: &Arc<Self>) -> Arc<OrbitCore> {
            OrbitCore::on_runtime(
                tokio::runtime::Handle::current(),
                Arc::<Self>::clone(self),
                conn_orbit::panels::bridge_guard::HubIdentity::fixed(&["https://hub.orbit"], &[]),
            )
        }
    }

    impl HubTransport for RealtimeHub {
        fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            *self
                .asked
                .lock()
                .expect("asked")
                .entry(request.path.clone())
                .or_default() += 1;
            let answer = Arc::clone(&*self.answer.lock().expect("answer"));
            Box::pin(async move {
                let Some((status, body)) = answer(&request.path) else {
                    return std::future::pending().await;
                };
                Ok(HubResponse {
                    status,
                    body: body.to_string(),
                })
            })
        }
    }

    /// Keeps what it is told, in words.
    #[derive(Default)]
    struct Notices(Mutex<Vec<String>>);

    impl Notices {
        fn push(&self, notice: String) {
            self.0.lock().expect("notices").push(notice);
        }

        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.0.lock().expect("notices"))
        }

        fn refusals(&self) -> Vec<String> {
            let mut all = self.take();
            all.retain(|notice| notice.starts_with("refused"));
            all
        }
    }

    impl OrbitListener for Notices {
        fn on_tasks_changed(&self, task_id: Option<i64>) {
            self.push(format!("tasks {task_id:?}"));
        }
        fn on_realtime_status(&self, status: FfiTasksLiveStatus) {
            self.push(format!("status {status:?}"));
        }
        fn on_refused(&self, reason: FfiOrbitErrorReason) {
            self.push(format!("refused {reason:?}"));
        }
        fn on_fleet_changed(&self) {
            self.push("fleet".to_owned());
        }
        fn on_profile_changed(&self) {
            self.push("profile".to_owned());
        }
        fn on_pull_requests_changed(&self) {
            self.push("pull requests".to_owned());
        }
    }

    /// The clock stands still but for the follower's own waits, so these take no time.
    const MOMENT: Duration = Duration::from_secs(1);
    const HOUR: Duration = Duration::from_secs(60 * 60);

    #[tokio::test(start_paused = true)]
    async fn a_refusal_reaches_the_listener_and_ends_every_timer_until_one_retry() {
        for (case, told) in [
            ("identity_unknown", "refused NotANode"),
            ("access_required", "refused AccessRequired"),
        ] {
            // The Hub refuses the config or the ticket, and `/me` with it or not.
            for (refused_path, me_refused) in [
                ("/realtime", false),
                ("/realtime", true),
                ("/realtime/auth", false),
                ("/realtime/auth", true),
            ] {
                let hub = RealtimeHub::new(move |path| {
                    Some(match path {
                        path if path == refused_path => realtime_contract(case),
                        "/me" if me_refused => realtime_contract(case),
                        "/me" => admitted_me(),
                        "/realtime" => realtime_contract("bus_show"),
                        other => panic!("unexpected {other}"),
                    })
                });
                let once = [1, usize::from(refused_path == "/realtime/auth"), 1];
                let times = |n: usize| once.map(|count| count * n);
                let orbit = hub.core();
                let notices = Arc::new(Notices::default());
                orbit.start_realtime(Arc::<Notices>::clone(&notices));

                tokio::time::sleep(HOUR).await;
                let heard = notices.take();
                assert!(heard.contains(&told.to_owned()), "{heard:?}");
                assert!(heard.contains(&"status Polling".to_owned()), "{heard:?}");
                assert!(
                    heard
                        .iter()
                        .all(|notice| notice == told || notice.starts_with("status")),
                    "a poll has the app ask the Hub: {heard:?}"
                );
                assert_eq!(hub.asked(), times(1), "{case} {refused_path} {me_refused}");

                // Still refused: one more attempt each time, however often the app asks at once.
                for attempts in [2, 3] {
                    orbit.retry_after_access_refresh();
                    orbit.retry_after_access_refresh();
                    tokio::time::sleep(HOUR).await;
                    assert_eq!(notices.refusals(), [told]);
                    assert_eq!(hub.asked(), times(attempts));
                }

                // Admitted again: the timers go on.
                hub.answers(|path| {
                    Some(match path {
                        "/me" => admitted_me(),
                        _ => (503, json!({})),
                    })
                });
                orbit.retry_after_access_refresh();
                tokio::time::sleep(HOUR).await;
                let asked = hub.asked();
                assert!(asked[0] > once[0] * 4 && asked[2] > 4, "{asked:?}");
                assert_eq!(notices.refusals(), [""; 0]);
                orbit.stop_realtime();
            }
        }
    }

    /// `/me` can be the first that the Hub refuses: at once, or at a later renewal. The refusal counts for the
    /// follower as well, whatever `/realtime` says: nothing yet, an outage, or a bus to follow.
    #[tokio::test(start_paused = true)]
    async fn a_refused_me_is_asked_again_only_after_a_retry() {
        for (case, told) in [
            ("identity_unknown", "refused NotANode"),
            ("access_required", "refused AccessRequired"),
        ] {
            for realtime in ["silent", "away", "bus"] {
                for at_once in [true, false] {
                    let what = format!("{case}, realtime {realtime}, at once: {at_once}");
                    let answers = move |me: fn(&str) -> (u16, Value)| {
                        move |path: &str| match (path, realtime) {
                            ("/me", _) => Some(me(case)),
                            (_, "silent") => None,
                            (_, "away") => Some((503, json!({}))),
                            ("/realtime", _) => Some(realtime_contract("bus_show")),
                            _ => Some(realtime_contract("ticket_grant")),
                        }
                    };
                    let hub = RealtimeHub::new(answers(realtime_contract));
                    let orbit = hub.core();
                    let notices = Arc::new(Notices::default());
                    if !at_once {
                        hub.answers(answers(|_| admitted_me()));
                    }
                    orbit.start_realtime(Arc::<Notices>::clone(&notices));
                    tokio::time::sleep(MOMENT).await;
                    if !at_once {
                        assert_eq!(notices.refusals(), [""; 0], "{what}");
                        hub.answers(answers(realtime_contract));
                        tokio::time::sleep(PROFILE_CHANNEL_RENEWAL).await;
                    }
                    assert_eq!(notices.refusals(), [told], "{what}");
                    let before = hub.asked();

                    tokio::time::sleep(HOUR).await;
                    assert_eq!(hub.asked(), before, "a timer asks the Hub: {what}");
                    assert_eq!(notices.take(), [""; 0], "the app is told to ask: {what}");

                    // One attempt, however often the app asks at once. `/me` is refused again.
                    orbit.retry_after_access_refresh();
                    orbit.retry_after_access_refresh();
                    tokio::time::sleep(HOUR).await;
                    assert_eq!(notices.refusals(), [told], "{what}");
                    let after = hub.asked();
                    assert_eq!(after[0], before[0] + 1, "{what}");
                    assert!(after[1] <= before[1] + 1, "{what}");
                    assert_eq!(after[2], before[2] + 1, "{what}");

                    // Admitted: both go on.
                    hub.answers(|path| {
                        Some(match path {
                            "/me" => admitted_me(),
                            _ => (503, json!({})),
                        })
                    });
                    orbit.retry_after_access_refresh();
                    tokio::time::sleep(HOUR).await;
                    assert_eq!(notices.refusals(), [""; 0], "{what}");
                    assert!(hub.asked()[0] > after[0] + 2, "{what}");
                    assert!(hub.asked()[2] > after[2] + 2, "{what}");
                    orbit.stop_realtime();
                }
            }
        }
    }

    /// A screen's own `/me` read that the Hub refuses silences the follower too.
    #[tokio::test(start_paused = true)]
    async fn a_me_read_of_a_screen_that_is_refused_ends_every_timer_too() {
        let hub = RealtimeHub::new(|path| {
            Some(match path {
                "/me" => admitted_me(),
                _ => (503, json!({})),
            })
        });
        let orbit = hub.core();
        let notices = Arc::new(Notices::default());
        orbit.start_realtime(Arc::<Notices>::clone(&notices));
        tokio::time::sleep(MOMENT).await;
        hub.answers(|path| {
            Some(match path {
                "/me" => realtime_contract("access_required"),
                _ => (503, json!({})),
            })
        });
        assert!(orbit.me().await.is_err());
        tokio::time::sleep(MOMENT).await;
        assert_eq!(notices.refusals(), ["refused AccessRequired"]);
        let asked = hub.asked();
        tokio::time::sleep(HOUR).await;
        assert_eq!(hub.asked(), asked);
        orbit.stop_realtime();
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_without_a_refusal_asks_nothing() {
        let hub = RealtimeHub::new(|path| {
            Some(match path {
                "/me" => admitted_me(),
                _ => (503, json!({})),
            })
        });
        let orbit = hub.core();
        orbit.retry_after_access_refresh();
        orbit.start_realtime(Arc::new(Notices::default()));
        tokio::time::sleep(MOMENT).await;
        let before = hub.asked();
        orbit.retry_after_access_refresh();
        tokio::time::sleep(MOMENT).await;
        assert_eq!(hub.asked(), before);
    }

    /// Each task of a follower holds the Hub's transport or the listener, so once nothing does, none is left.
    #[tokio::test(start_paused = true)]
    async fn a_stop_ends_every_task_and_a_second_start_replaces_the_first() {
        // An answer that never comes, also to `/me`, or one that leads to a bus that never answers.
        for hangs in [true, false] {
            let hub = RealtimeHub::new(move |path| {
                if hangs {
                    return None;
                }
                Some(match path {
                    "/me" => admitted_me(),
                    "/realtime" => realtime_contract("bus_show"),
                    _ => realtime_contract("ticket_grant"),
                })
            });
            let orbit = hub.core();
            let idle = Arc::strong_count(&hub);
            let start = || {
                let notices = Arc::new(Notices::default());
                let listening = Arc::downgrade(&notices);
                orbit.start_realtime(notices);
                listening
            };
            let first = start();
            tokio::time::sleep(MOMENT).await;
            assert!(first.upgrade().is_some());
            assert!(Arc::strong_count(&hub) > idle);

            let second = start();
            tokio::time::sleep(MOMENT).await;
            assert!(first.upgrade().is_none(), "the first still runs");
            assert!(second.upgrade().is_some());

            orbit.stop_realtime();
            tokio::time::sleep(MOMENT).await;
            assert!(second.upgrade().is_none(), "the second still runs");
            assert_eq!(Arc::strong_count(&hub), idle, "a task still holds the Hub");
            let asked = hub.asked();
            tokio::time::sleep(HOUR).await;
            assert_eq!(hub.asked(), asked, "a stopped follower asks the Hub");
            orbit.stop_realtime();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_ticket_and_a_token_stay_out_of_logs_and_diagnostics() {
        struct Log(Mutex<String>);
        impl log::Log for Log {
            fn enabled(&self, _: &log::Metadata<'_>) -> bool {
                true
            }
            fn log(&self, record: &log::Record<'_>) {
                self.0.lock().expect("log").push_str(&format!(
                    "{} {}\n",
                    record.target(),
                    record.args()
                ));
            }
            fn flush(&self) {}
        }
        static LOG: Log = Log(Mutex::new(String::new()));
        log::set_logger(&LOG).expect("the only logger of these tests");
        log::set_max_level(log::LevelFilter::Trace);

        let (_, grant) = realtime_contract("ticket_grant");
        let hub = RealtimeHub::new(|path| {
            Some(match path {
                "/me" => admitted_me(),
                "/realtime" => realtime_contract("bus_show"),
                _ => realtime_contract("ticket_grant"),
            })
        });
        let orbit = hub.core();
        let notices = Arc::new(Notices::default());
        orbit.start_realtime(Arc::<Notices>::clone(&notices));
        tokio::time::sleep(MOMENT).await;
        assert_eq!(hub.asked()[1], 1, "the ticket was granted");
        // The offer without its ticket is logged: the log is heard.
        hub.answers(|path| {
            Some(match path {
                "/me" => admitted_me(),
                "/realtime" => realtime_contract("bus_show"),
                _ => realtime_contract("grant"),
            })
        });
        orbit.start_realtime(Arc::<Notices>::clone(&notices));
        tokio::time::sleep(MOMENT).await;
        // Then the Hub refuses, with a secret in what it says.
        hub.answers(|_| {
            Some((
                403,
                json!({"error": {
                    "code": "node_access.required", "message": "fixture-token Zml4dHVyZS10aWNrZXQ",
                }}),
            ))
        });
        orbit.start_realtime(Arc::<Notices>::clone(&notices));
        tokio::time::sleep(MOMENT).await;

        let logged = LOG.0.lock().expect("log").clone();
        assert!(logged.contains("gave no ticket"), "{logged}");
        let shown = format!("{orbit:?} {:?}", notices.take());
        assert!(shown.contains("refused AccessRequired"), "{shown}");
        for secret in ["ticket", "token"] {
            let secret = grant["data"][secret].as_str().expect("a secret");
            assert!(!logged.contains(secret) && !shown.contains(secret));
        }
        orbit.stop_realtime();
    }

    #[test]
    fn overlapping_me_reads_serialize_and_apply_latest_channel() {
        const KEY_A: &str = "private-conn-profile.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const KEY_B: &str = "private-conn-profile.bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test rt");
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let (first_started_tx, first_started_rx) = std::sync::mpsc::channel();
        let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel::<()>();
        let release_first = Arc::new(Mutex::new(Some(release_first_rx)));

        struct GateTransport {
            calls: Arc<AtomicUsize>,
            first_started_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_first: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
        }

        impl conn_orbit::hub::HubTransport for GateTransport {
            fn send(&self, req: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
                if req.path == "/me" {
                    let n = self.calls.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        if let Ok(mut tx) = self.first_started_tx.lock()
                            && let Some(tx) = tx.take()
                        {
                            let _ = tx.send(());
                        }
                        let rx = self.release_first.lock().ok().and_then(|mut g| g.take());
                        return Box::pin(async move {
                            if let Some(rx) = rx {
                                let _ = rx.await;
                            }
                            Ok(HubResponse {
                                status: 200,
                                body: json!({ "data": {
                                    "id": 1, "name": "iphone", "wireguard_ip": "10.44.0.9",
                                    "profile": null, "profile_channel": KEY_A,
                                } })
                                .to_string(),
                            })
                        });
                    }
                    return Box::pin(async move {
                        Ok(HubResponse {
                            status: 200,
                            body: json!({ "data": {
                                "id": 1, "name": "iphone", "wireguard_ip": "10.44.0.9",
                                "profile": null, "profile_channel": KEY_B,
                            } })
                            .to_string(),
                        })
                    });
                }
                Box::pin(async move {
                    Ok(HubResponse {
                        status: 200,
                        body: json!({ "data": {} }).to_string(),
                    })
                })
            }
        }

        let transport: Arc<dyn conn_orbit::hub::HubTransport> = Arc::new(GateTransport {
            calls: calls_ref,
            first_started_tx: Mutex::new(Some(first_started_tx)),
            release_first,
        });
        let tasks_client = conn_orbit::OrbitTasksClient::new(Arc::clone(&transport));
        let profile_client = conn_orbit::OrbitProfileClient::new(transport);
        let follower = Arc::new(conn_orbit::realtime::follow_orbit_tasks(
            rt.handle(),
            tasks_client,
        ));
        let feed = Arc::new(ProfileChannelFeed::default());
        feed.attach(&follower);

        let f1 = Arc::clone(&feed);
        let c1 = profile_client.clone();
        let t1 = rt.spawn(async move { f1.read_me(&c1).await });

        first_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first /me started");

        let f2 = Arc::clone(&feed);
        let c2 = profile_client;
        let t2 = rt.spawn(async move { f2.read_me(&c2).await });

        // Second read must wait for the first read's gate before hitting the transport.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let _ = release_first_tx.send(());
        rt.block_on(async {
            let n1 = t1.await.expect("t1").expect("me1");
            let n2 = t2.await.expect("t2").expect("me2");
            assert_eq!(n1.profile_channel.as_deref(), Some(KEY_A));
            assert_eq!(n2.profile_channel.as_deref(), Some(KEY_B));
        });
        assert_eq!(follower.current_profile_channel().as_deref(), Some(KEY_B));
        drop(follower);
    }

    /// Concurrent `start_realtime()` calls: whichever handle ends up installed, the profile
    /// feed points at its follower, never at one a later start replaced.
    #[test]
    fn concurrent_starts_attach_the_installed_follower() {
        let transport = MockHub::new(|_| {
            Ok(HubResponse {
                status: 503,
                body: "{}".to_owned(),
            })
        });
        let orbit = OrbitCore::with_transport(transport).expect("OrbitCore");
        struct Quiet;
        impl OrbitListener for Quiet {
            fn on_tasks_changed(&self, _task_id: Option<i64>) {}
            fn on_realtime_status(&self, _status: FfiTasksLiveStatus) {}
            fn on_refused(&self, _reason: FfiOrbitErrorReason) {}
            fn on_fleet_changed(&self) {}
            fn on_profile_changed(&self) {}
            fn on_pull_requests_changed(&self) {}
        }
        for _ in 0..50 {
            let starters: Vec<_> = (0..4)
                .map(|_| {
                    let orbit = Arc::clone(&orbit);
                    std::thread::spawn(move || orbit.start_realtime(Arc::new(Quiet)))
                })
                .collect();
            for starter in starters {
                starter.join().expect("start_realtime");
            }
            let installed = orbit
                .realtime
                .lock()
                .expect("realtime")
                .as_ref()
                .map(|handle| Arc::clone(&handle.follower))
                .expect("a handle");
            let attached = orbit
                .profile_channels
                .follower
                .lock()
                .expect("feed")
                .upgrade()
                .expect("the feed's follower is alive");
            assert!(
                Arc::ptr_eq(&installed, &attached),
                "the feed points elsewhere"
            );
        }
        orbit.stop_realtime();
    }

    /// A caller that is aborted leaves its in-flight /me to finish and apply its key to the
    /// installed follower before the next read.
    #[test]
    fn an_aborted_feed_read_finishes_before_the_next_read() {
        const KEY_OLD: &str = "private-conn-profile.22222222222222222222222222222222";
        const KEY_NEW: &str = "private-conn-profile.33333333333333333333333333333333";

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test rt");
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

        struct SlowFirst {
            calls: Arc<AtomicUsize>,
            started_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_rx: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        }

        impl conn_orbit::hub::HubTransport for SlowFirst {
            fn send(&self, req: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
                if req.path == "/me" {
                    let n = self.calls.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        if let Ok(mut tx) = self.started_tx.lock()
                            && let Some(tx) = tx.take()
                        {
                            let _ = tx.send(());
                        }
                        let rx = self.release_rx.lock().ok().and_then(|mut g| g.take());
                        return Box::pin(async move {
                            if let Some(rx) = rx {
                                let _ = rx.await;
                            }
                            Ok(HubResponse {
                                status: 200,
                                body: json!({ "data": {
                                    "id": 1, "name": "iphone", "wireguard_ip": "10.44.0.9",
                                    "profile": null, "profile_channel": KEY_OLD,
                                } })
                                .to_string(),
                            })
                        });
                    }
                    return Box::pin(async move {
                        Ok(HubResponse {
                            status: 200,
                            body: json!({ "data": {
                                "id": 1, "name": "iphone", "wireguard_ip": "10.44.0.9",
                                "profile": null, "profile_channel": KEY_NEW,
                            } })
                            .to_string(),
                        })
                    });
                }
                Box::pin(async move {
                    Ok(HubResponse {
                        status: 200,
                        body: json!({ "data": {} }).to_string(),
                    })
                })
            }
        }

        let transport: Arc<dyn conn_orbit::hub::HubTransport> = Arc::new(SlowFirst {
            calls: calls_ref,
            started_tx: Mutex::new(Some(started_tx)),
            release_rx: Mutex::new(Some(release_rx)),
        });
        let tasks_client = conn_orbit::OrbitTasksClient::new(Arc::clone(&transport));
        let profile_client = conn_orbit::OrbitProfileClient::new(transport);
        let follower = Arc::new(conn_orbit::realtime::follow_orbit_tasks(
            rt.handle(),
            tasks_client,
        ));
        let feed = Arc::new(ProfileChannelFeed::default());
        feed.attach(&follower);

        let f1 = Arc::clone(&feed);
        let c1 = profile_client.clone();
        let aborted = rt.spawn(async move { f1.read_me(&c1).await });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first read started");

        // Abort the caller while its /me request is in flight: the spawned inner task keeps the
        // gate until the request completes, so the next read cannot overtake it.
        aborted.abort();
        let f2 = Arc::clone(&feed);
        let c2 = profile_client;
        let next = rt.spawn(async move { f2.read_me(&c2).await });

        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let _ = release_tx.send(());
        let node = rt.block_on(async { next.await.expect("next join").expect("next me") });
        assert_eq!(node.profile_channel.as_deref(), Some(KEY_NEW));
        assert_eq!(follower.current_profile_channel().as_deref(), Some(KEY_NEW));
        drop(follower);
    }

    #[test]
    fn maps_hub_state_and_independent_attention_fields_on_ffi_summary() {
        let summary = conn_orbit::tasks::decode_task_created(&json!({
            "data": {
                "id": 77,
                "project": { "id": 7, "slug": "shop", "name": "shop", "code": "SHO" },
                "instance_id": 81,
                "title": "Start failed",
                "status": "running",
                "needs_attention": true,
                "attention": {
                    "reason": "start_failed",
                    "message": null,
                    "since": "2026-12-07T10:00:00Z"
                },
                "hub": {
                    "power": "awake",
                    "setup": "ready",
                    "conn_server": "unknown",
                    "available_actions": ["start", "cancel"]
                },
                "created_at": "2026-12-07T10:00:00Z",
                "updated_at": "2026-12-07T10:00:00Z"
            }
        }))
        .expect("decoded");

        // The projection carries Hub's list as decoded, adding and removing nothing.
        let ffi = FfiTaskSummary::from(&summary);
        assert_eq!(ffi.instance_id, Some(81));
        assert!(ffi.needs_attention);
        assert_eq!(
            ffi.attention,
            Some(FfiTaskAttention {
                kind: FfiAttentionKind::Failure,
                question: None,
                reason: Some("start_failed".to_owned()),
                message: None,
                since: Some("2026-12-07T10:00:00Z".to_owned()),
            })
        );
        assert_eq!(
            ffi.hub,
            Some(FfiHubTaskState {
                power: FfiTaskPower::Awake,
                setup: FfiTaskSetup::Ready,
                conn_server: FfiTaskConnServer::Unknown,
                available_actions: vec![FfiTaskAction::Start, FfiTaskAction::Cancel],
                review_approval_id: None,
            })
        );
        assert_eq!(ffi.environment, FfiTaskEnvironmentState::Unreachable);
    }
}
