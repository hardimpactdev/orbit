//! Feature port traits that decouple `/mcp` from concrete feature stores (`conn-features`).
//!
//! Each port models only the surface `/mcp` tools call, returning plain error messages or
//! small port-local error types so `conn-mcp` has no production dependency on `conn-features`.

use std::{any::Any, path::PathBuf, time::Duration};

use conn_contract::{
    AgentPanelRequest, AgentPanelResponse, SaveTestLoginInput, ScheduledTask,
    ScheduledTaskListResult, TestLoginList, TestLoginSecrets, TestLoginSummary,
    TestLoginSummaryCreatedBy,
    source::{
        DesktopPanelResponse, FilesAction, OpenPanel, OpenPanelGroup, PanelGroupAction,
        PanelGroupAnswer,
    },
};
use conn_engine::BoxFuture;
use serde_json::Value;

/// Which claim [`AnnotationsPort::complete`] or [`AnnotationsPort::release`] may finish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaimCheck {
    /// Any claim: the user's own action from a client.
    Any,
    /// Only a claim still held by this thread, or with `None`, a claim with no holder (made
    /// before claims recorded one). A claim held by another thread, or released and claimed
    /// again in between, is refused.
    HeldBy(Option<String>),
}

/// Whose annotations a call sees and acts on.
///
/// An annotation with a `source_thread_id` or a `source_draft_id` belongs to that thread or
/// draft only. A legacy annotation with neither belongs to no one, and every thread of its
/// project sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnnotationViewer {
    /// The user, from a client: every annotation of the project.
    User,
    /// A thread: the annotations it owns, and the ownerless ones.
    Thread(String),
}

impl AnnotationViewer {
    /// The viewer of a claim by `caller_thread_id`: that thread, or the user without one.
    #[must_use]
    pub fn of_caller(caller_thread_id: Option<&str>) -> Self {
        caller_thread_id.map_or(Self::User, |thread| Self::Thread(thread.to_owned()))
    }

    /// Whether this viewer sees an annotation with these owners.
    #[must_use]
    pub fn sees(&self, source_thread_id: Option<&str>, source_draft_id: Option<&str>) -> bool {
        match self {
            Self::User => true,
            Self::Thread(thread) => match source_thread_id {
                Some(owner) => owner == thread,
                None => source_draft_id.is_none(),
            },
        }
    }

    /// The thread, for a SQL filter: `None` for the user, who sees every row.
    #[must_use]
    pub fn thread(&self) -> Option<&str> {
        match self {
            Self::User => None,
            Self::Thread(thread) => Some(thread),
        }
    }
}

/// Annotation store operations used by `/mcp` tools (`annotations_*`).
pub trait AnnotationsPort: Send + Sync {
    /// The project's annotations that `viewer` sees.
    fn list(
        &self,
        project_id: &str,
        viewer: &AnnotationViewer,
    ) -> BoxFuture<'_, Result<Value, String>>;
    /// Claims a `todo` annotation, by id or the oldest waiting one, for `caller_thread_id`.
    /// The caller sees and claims only the annotations it owns and the ownerless ones.
    fn claim(
        &self,
        project_id: &str,
        id: Option<String>,
        caller_thread_id: Option<String>,
    ) -> BoxFuture<'_, Result<Option<Value>, String>>;
    fn screenshot_path(
        &self,
        project_id: &str,
        id: String,
    ) -> BoxFuture<'_, Result<Option<PathBuf>, String>>;
    fn complete(
        &self,
        project_id: &str,
        id: String,
        summary: Option<String>,
        check: ClaimCheck,
        viewer: &AnnotationViewer,
    ) -> BoxFuture<'_, Result<Value, String>>;
    fn release(
        &self,
        project_id: &str,
        id: String,
        summary: Option<String>,
        question: bool,
        check: ClaimCheck,
        viewer: &AnnotationViewer,
    ) -> BoxFuture<'_, Result<Value, String>>;
}

/// How [`ScheduledTasksPort::upsert`] fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScheduledTaskUpsertError {
    /// A task-level failure reported as `orchestration_error`.
    Task(String),
    /// Schema or input validation failure reported as MCP `InvalidParams`.
    Invalid(String),
    /// Unexpected internal failure decoding the tool-built payload.
    Internal(String),
}

/// The result of [`ScheduledTasksPort::run_now`]: the updated task and the thread it started.
#[derive(Clone, Debug)]
pub struct ScheduledTaskRunOutcome {
    pub task: ScheduledTask,
    pub thread_id: Option<String>,
}

/// Scheduled task store operations used by `/mcp` tools (`schedule_task`,
/// `list_scheduled_tasks`, `delete_scheduled_task`, `run_scheduled_task_now`).
pub trait ScheduledTasksPort: Send + Sync {
    fn list(&self) -> BoxFuture<'_, ScheduledTaskListResult>;
    fn find(&self, id: &str) -> BoxFuture<'_, Option<ScheduledTask>>;
    fn upsert(
        &self,
        input: Value,
    ) -> BoxFuture<'_, Result<ScheduledTask, ScheduledTaskUpsertError>>;
    fn delete(&self, id: &str) -> BoxFuture<'_, Result<String, String>>;
    fn run_now(&self, id: &str) -> BoxFuture<'_, Result<ScheduledTaskRunOutcome, String>>;
}

/// RAII guard holding one reserved secret-request wait slot until dropped.
pub struct SecretPermit {
    _guard: Box<dyn Any + Send + Sync>,
}

impl SecretPermit {
    pub fn new<T: Send + Sync + 'static>(guard: T) -> Self {
        Self {
            _guard: Box::new(guard),
        }
    }
}

impl std::fmt::Debug for SecretPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretPermit").finish_non_exhaustive()
    }
}

/// Secret request store operations used by `/mcp` tools (`request_secret`).
pub trait SecretsPort: Send + Sync {
    fn reserve(&self) -> Result<SecretPermit, String>;
    fn save_pasted(
        &self,
        thread: &str,
        namespace: &str,
        key: &str,
        value: String,
    ) -> BoxFuture<'_, Result<String, String>>;
    fn saved_ref(&self, thread: &str, item: &str) -> BoxFuture<'_, Result<Option<String>, String>>;
    fn save_to_file(&self, thread: &str, item: &str) -> BoxFuture<'_, Result<String, String>>;
}

/// Test login store operations used by `/mcp` tools (`save_test_login`,
/// `request_credentials`, `fill_credential`).
pub trait TestLoginsPort: Send + Sync {
    fn list(&self) -> BoxFuture<'_, Result<TestLoginList, String>>;
    fn save(
        &self,
        input: SaveTestLoginInput,
        created_by: TestLoginSummaryCreatedBy,
    ) -> BoxFuture<'_, Result<TestLoginSummary, String>>;
    fn reveal(&self, id: &str) -> BoxFuture<'_, Result<TestLoginSecrets, String>>;
    /// Generates an RFC 6238 one-time code for `otp_secret` at `now_ms`, or `None` if invalid.
    fn totp_code(&self, otp_secret: &str, now_ms: u64) -> Option<String>;
}

/// Error returned by [`PanelsPort`] display operations.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct PanelPortError {
    pub reason: &'static str,
    pub message: String,
}

/// The answer of the one Mac that carried a group action out.
#[derive(Clone, Debug, PartialEq)]
pub struct PanelGroupReply {
    pub mac: String,
    pub answer: PanelGroupAnswer,
}

/// What the connected Macs have open: the calling thread's tabs, and every group.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenPanels {
    pub macs: Vec<MacPanels>,
    /// The Macs whose panels are missing here.
    pub unanswered: Vec<SilentMac>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacPanels {
    pub mac: String,
    pub tabs: Vec<OpenPanel>,
    pub groups: Vec<OpenPanelGroup>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SilentMac {
    pub mac: String,
    pub reason: String,
}

/// Desktop panel broker operations used by `/mcp` tools (`panel_*`, `database_query`,
/// `mcp_connect`, `mcp_call`, `files_*`, `preview_*`).
pub trait PanelsPort: Send + Sync {
    fn has_desktop(&self) -> bool;
    fn has_tab_host(&self) -> bool;
    fn show(
        &self,
        request: AgentPanelRequest,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<AgentPanelResponse, PanelPortError>>;
    fn show_to_tab_hosts(
        &self,
        request: AgentPanelRequest,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<AgentPanelResponse, PanelPortError>>;
    fn show_action(
        &self,
        request: AgentPanelRequest,
        files_action: Option<FilesAction>,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<DesktopPanelResponse, PanelPortError>>;

    // The operations below reach only the desktops that answer group actions, and fail with
    // `no_desktop` without one.

    /// Opens a new window on exactly one Mac: the one named `mac`, or the only one there is.
    fn open_window(
        &self,
        request: AgentPanelRequest,
        action: PanelGroupAction,
        mac: Option<String>,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<PanelGroupReply, PanelPortError>>;
    /// Asks every Mac to act on the id in `action`. The one that has it acts and answers.
    fn ask_owner(
        &self,
        request: AgentPanelRequest,
        action: PanelGroupAction,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<PanelGroupReply, PanelPortError>>;
    /// What every Mac has open. A Mac that does not answer is named in the result.
    fn open_panels(
        &self,
        request: AgentPanelRequest,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<OpenPanels, PanelPortError>>;
}
