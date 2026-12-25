//! Orbit's Conn Tasks reads over any Gateway transport.
//!
//! Port of `packages/client-runtime/src/orbitGateway/tasksClient.ts` (plus the `environments`
//! read of `client.ts`). Results carry Conn's error reasons and messages, so the panel can show
//! the same notices.

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::broadcast;

use super::gateway::{GatewayRequest, GatewayTransport, OrbitGateway};
use super::submission::{self, TaskDraftSubmission, TaskSubmitError};
use super::tasks::{
    OrbitEnvironment, TaskDetail, TaskInsights, TaskInsightsQuery, TaskSummary, TasksListQuery,
    TasksPage, decode_error_envelope, decode_omega_insights, decode_task_insights,
    decode_tasks_page, try_decode_task_detail,
};

/// Unified classification for Orbit Gateway errors across Tasks, Profile, Fleet, and Thread Start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OrbitErrorReason {
    /// 403 `peer.identity_unknown`: this device is not an active Orbit Node.
    NotANode,
    /// 403 `node_access.required`: no access edge, or it was revoked.
    AccessRequired,
    /// 409 `extension.disabled`: the Conn or Tasks extension is off.
    ExtensionDisabled,
    /// 404: requested resource (task, environment, reservation, profile) was not found.
    NotFound,
    /// No transport, timeout, or the Gateway did not answer.
    Unreachable,
    /// The Gateway answered something this contract does not describe.
    InvalidResponse,
    /// 409 `conn.settings_version_conflict`: profile settings conflicted with a newer version.
    VersionConflict,
    /// 404/405: this Gateway build does not support the requested operation.
    Unsupported,
    /// Another Gateway error with a code/message (e.g. admission refusal, pairing error).
    Gateway,
}

/// Why a Tasks read failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TasksErrorReason {
    /// 403 `peer.identity_unknown`: this device is not an active Orbit Node.
    NotANode,
    /// 403 `node_access.required`: no access edge, or it was revoked.
    AccessRequired,
    /// 409 `extension.disabled`: the Conn or Tasks extension is off.
    ExtensionDisabled,
    /// 404 `http.404`: no such task, or a subtask id.
    NotFound,
    /// No transport, or the Gateway did not answer.
    Unreachable,
    /// The Gateway answered something this contract does not describe.
    InvalidResponse,
}

impl From<TasksErrorReason> for OrbitErrorReason {
    fn from(reason: TasksErrorReason) -> Self {
        match reason {
            TasksErrorReason::NotANode => Self::NotANode,
            TasksErrorReason::AccessRequired => Self::AccessRequired,
            TasksErrorReason::ExtensionDisabled => Self::ExtensionDisabled,
            TasksErrorReason::NotFound => Self::NotFound,
            TasksErrorReason::Unreachable => Self::Unreachable,
            TasksErrorReason::InvalidResponse => Self::InvalidResponse,
        }
    }
}

/// A failed read, with the message to show.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct TasksError {
    pub reason: TasksErrorReason,
    pub message: String,
}

pub type TasksResult<T> = Result<T, TasksError>;

/// Realtime notices only invalidate; the read that follows is authoritative.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TasksInvalidation {
    List,
    Task(i64),
}

impl TasksInvalidation {
    /// Whether a view of `task_id` must read again.
    pub fn touches(self, task_id: i64) -> bool {
        match self {
            Self::List => true,
            Self::Task(id) => id == task_id,
        }
    }
}

const ERROR_REASONS: [(u16, &str, TasksErrorReason); 5] = [
    (403, "peer.identity_unknown", TasksErrorReason::NotANode),
    (
        403,
        "node_access.required",
        TasksErrorReason::AccessRequired,
    ),
    (
        409,
        "extension.disabled",
        TasksErrorReason::ExtensionDisabled,
    ),
    (404, "http.404", TasksErrorReason::NotFound),
    (404, "not_found", TasksErrorReason::NotFound),
];

/// The Tasks client. Cheap to clone; clones share the transport and the invalidation channel.
#[derive(Clone)]
pub struct OrbitTasksClient {
    transport: Arc<dyn GatewayTransport>,
    invalidations: broadcast::Sender<TasksInvalidation>,
}

impl std::fmt::Debug for OrbitTasksClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrbitTasksClient").finish_non_exhaustive()
    }
}

impl OrbitTasksClient {
    pub fn new(transport: Arc<dyn GatewayTransport>) -> Self {
        let (invalidations, _) = broadcast::channel(64);
        Self {
            transport,
            invalidations,
        }
    }

    /// A client for the live Gateway at `https://hub.orbit`.
    pub fn live() -> Result<Self, super::gateway::GatewayError> {
        Ok(Self::new(Arc::new(OrbitGateway::new()?)))
    }

    /// The transport, for the realtime follower.
    pub fn transport(&self) -> Arc<dyn GatewayTransport> {
        Arc::clone(&self.transport)
    }

    async fn read<T>(
        &self,
        request: GatewayRequest,
        decode: impl FnOnce(&Value) -> Result<T, String>,
    ) -> TasksResult<T> {
        let path = request.path.clone();
        let response = self
            .transport
            .send(request)
            .await
            .map_err(|cause| TasksError {
                reason: TasksErrorReason::Unreachable,
                message: format!("The Orbit Gateway did not answer: {cause}"),
            })?;
        let json = serde_json::from_str::<Value>(&response.body).unwrap_or(Value::Null);
        if !(200..300).contains(&response.status) {
            let envelope = decode_error_envelope(&json);
            let reason = ERROR_REASONS
                .iter()
                .find(|(status, code, _)| {
                    *status == response.status
                        && envelope.as_ref().is_some_and(|(found, _)| found == code)
                })
                .map_or(TasksErrorReason::Unreachable, |(_, _, reason)| *reason);
            return Err(TasksError {
                reason,
                message: envelope.map_or_else(
                    || format!("The Orbit Gateway answered {}.", response.status),
                    |(_, message)| message,
                ),
            });
        }
        decode(&json).map_err(|detail| TasksError {
            reason: TasksErrorReason::InvalidResponse,
            message: if detail.is_empty() {
                format!("The Orbit Gateway sent an unexpected {path} response.")
            } else {
                // The field path and cause make the next contract change easy to find.
                format!("The Orbit Gateway sent an unexpected {path} response ({detail}).")
            },
        })
    }

    /// One page of the board from `GET /api/v1/tasks`, newest first.
    pub async fn list_tasks(&self, query: &TasksListQuery) -> TasksResult<TasksPage> {
        let mut page = self.list_page(query).await?;
        self.hydrate_workspaces(&mut page.tasks).await;
        Ok(page)
    }

    async fn list_page(&self, query: &TasksListQuery) -> TasksResult<TasksPage> {
        let mut request = GatewayRequest::get("/tasks").at_root();
        if let Some(view) = &query.view {
            request = request.with_query("view", view);
        }
        if let Some(lane) = &query.lane {
            request = request.with_query("lane", lane);
        }
        if let Some(project) = query.project {
            request = request.with_query("project_id", project.to_string());
        }
        if let Some(status) = query.status
            && !matches!(
                status,
                super::tasks::TaskStatus::Reserved | super::tasks::TaskStatus::Settling
            )
        {
            request = request.with_query("status", status.as_str());
        }
        if let Some(limit) = query.limit {
            request = request.with_query("limit", limit.to_string());
        }
        if let Some(cursor) = &query.cursor {
            request = request.with_query("cursor", cursor.clone());
        }
        self.read(request, |json| {
            let mut page = decode_tasks_page(json).ok_or_else(String::new)?;
            page.tasks.retain(|task| {
                query.status.is_none_or(|status| task.status == status)
                    && query.instance.is_none_or(|id| {
                        task.instance_id
                            .or_else(|| task.workspace.as_ref().map(|w| w.instance_id))
                            == Some(id)
                    })
            });
            Ok(page)
        })
        .await
    }

    /// Every page of the board, following `next_cursor` (at most `max_pages` pages).
    pub async fn list_all_tasks(
        &self,
        query: &TasksListQuery,
        max_pages: usize,
    ) -> TasksResult<TasksPage> {
        let mut all = self.list_pages(query, max_pages).await?;
        self.hydrate_workspaces(&mut all.tasks).await;
        Ok(all)
    }

    /// Read pages without inventory so callers can hydrate several lanes together.
    pub async fn list_pages(
        &self,
        query: &TasksListQuery,
        max_pages: usize,
    ) -> TasksResult<TasksPage> {
        let mut next = query.clone();
        let mut seen = std::collections::HashSet::new();
        let mut all = self.list_page(&next).await?;
        for _ in 1..max_pages {
            let Some(cursor) = &all.next_cursor else {
                break;
            };
            if !seen.insert(cursor.clone()) {
                return Err(TasksError {
                    reason: TasksErrorReason::InvalidResponse,
                    message: "The Orbit Gateway repeated a task list cursor.".to_owned(),
                });
            }
            next.cursor = Some(cursor.clone());
            let page = self.list_page(&next).await?;
            all.tasks.extend(page.tasks);
            all.skipped += page.skipped;
            all.next_cursor = page.next_cursor;
        }
        Ok(all)
    }

    /// Reads one task from `GET /api/v1/tasks/{task}`.
    pub async fn get_task(&self, task_id: i64) -> TasksResult<TaskDetail> {
        let mut detail = self
            .read(
                GatewayRequest::get(format!("/tasks/{task_id}")).at_root(),
                try_decode_task_detail,
            )
            .await?;
        self.hydrate_workspaces(std::slice::from_mut(&mut detail.summary))
            .await;
        Ok(detail)
    }

    /// Reads the record without losing its overview and objectives if the roster fails.
    pub async fn get_task_record(&self, task_id: i64) -> TasksResult<TaskRecord> {
        use super::agent_links;

        let detail = self.get_task(task_id).await?;
        let agents = self
            .read(
                agent_links::agents_request(task_id),
                agent_links::decode_agents,
            )
            .await
            .map_err(|error| error.reason);
        Ok(TaskRecord { detail, agents })
    }

    /// The tasks view links an Instance by ID. Its machine and Conn endpoint live in the
    /// core inventory, and tasks remain readable when the caller cannot see an Instance.
    ///
    /// Inventory hydrates display metadata and, only when Hub confirmed awake + ready + usable,
    /// supplies the non-empty Conn environment ID. It never overwrites authoritative Hub facts
    /// or establishes readiness on its own.
    ///
    /// Best effort for task lists and details: a failed inventory read leaves the rows as Hub
    /// sent them. A caller that must not mistake a failed read for a missing workspace uses
    /// [`Self::try_hydrate_workspaces`].
    pub async fn hydrate_workspaces(&self, tasks: &mut [super::tasks::TaskSummary]) {
        let _ = self.try_hydrate_workspaces(tasks).await;
    }

    /// [`Self::hydrate_workspaces`], answering the inventory read's failure instead of leaving it
    /// out. Sends nothing, and succeeds, when no task needs its Instance's row.
    pub(crate) async fn try_hydrate_workspaces(
        &self,
        tasks: &mut [super::tasks::TaskSummary],
    ) -> super::profile::ProfileResult<()> {
        use super::tasks::{PowerState, TaskNode, TaskPower, TaskWorkspace};
        let needs_instance = |task: &super::tasks::TaskSummary| {
            task.workspace.is_none() && task.instance_id.is_some()
        };
        let Some(first) = tasks.iter().find(|task| needs_instance(task)) else {
            return Ok(());
        };
        let mut request = GatewayRequest::get("/instances").at_root();
        if tasks.len() == 1 && !first.project.slug.is_empty() {
            request = request.with_query("project", &first.project.slug);
        }
        let rows = super::projects::list_rows(&*self.transport, request).await?;
        let instances: std::collections::HashMap<_, _> = rows
            .iter()
            .filter_map(|row| row["id"].as_i64().map(|id| (id, row)))
            .collect();
        for task in tasks.iter_mut().filter(|task| needs_instance(task)) {
            if let Some(id) = task.instance_id
                && let Some(row) = instances.get(&id)
            {
                if row
                    .get("project_id")
                    .and_then(Value::as_i64)
                    .is_some_and(|project_id| project_id != task.project.id)
                {
                    continue;
                }
                let raw_status = row["status"].as_str().unwrap_or_default();
                let status = match raw_status {
                    "destroying" => "removing",
                    status => status,
                }
                .to_owned();
                let raw_power = match row["power"].as_str() {
                    Some("awake") => Some(PowerState::Running),
                    Some("asleep") => Some(PowerState::Stopped),
                    _ => None,
                };
                let raw_env_id = row["conn"]["environment_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|env_id| !env_id.is_empty())
                    .map(str::to_owned);
                let (power_state, conn_environment_id) = match &task.hub {
                    Some(hub) => {
                        let power_state = match hub.power {
                            TaskPower::Awake => Some(PowerState::Running),
                            TaskPower::Asleep => Some(PowerState::Stopped),
                            TaskPower::Unknown => None,
                        };
                        let conn_environment_id =
                            if hub.is_station_ready() && raw_status == "active" {
                                raw_env_id
                            } else {
                                None
                            };
                        (power_state, conn_environment_id)
                    }
                    // Without an authoritative Hub block, inventory cannot establish Ready.
                    None => (raw_power, None),
                };
                task.workspace = Some(TaskWorkspace {
                    instance_id: id,
                    name: row["name"].as_str().unwrap_or_default().to_owned(),
                    status,
                    power_state,
                    node: row["node"].as_str().map(|name| TaskNode {
                        id: 0,
                        name: name.to_owned(),
                    }),
                    branch: row["branch"].as_str().map(str::to_owned),
                    conn_environment_id,
                });
            }
        }
        Ok(())
    }

    /// `GET /api/v1/task-insights`: outside the Conn routes.
    pub async fn get_task_insights(&self, query: TaskInsightsQuery) -> TasksResult<TaskInsights> {
        let mut request = GatewayRequest::get("/task-insights")
            .at_root()
            .with_query("period", query.period.as_str());
        if let Some(project) = query.project {
            request = request.with_query("project_id", project.to_string());
        }
        self.read(request, |json| {
            decode_omega_insights(json, query.period)
                .or_else(|| decode_task_insights(json))
                .ok_or_else(String::new)
        })
        .await
    }

    /// Lists Instance Conn environments from Omega's core fleet.
    pub async fn environments(&self) -> TasksResult<Vec<OrbitEnvironment>> {
        let fleet = super::fleet::OrbitFleetClient::new(self.transport())
            .list_fleet(None)
            .await
            .map_err(|error| {
                use super::profile::ProfileError;
                let reason = match &error {
                    ProfileError::InvalidResponse { .. } => TasksErrorReason::InvalidResponse,
                    ProfileError::Gateway { code, status, .. } => ERROR_REASONS
                        .iter()
                        .find(|(expected, key, _)| status == expected && code == key)
                        .map_or(TasksErrorReason::Unreachable, |(_, _, reason)| *reason),
                    _ => TasksErrorReason::Unreachable,
                };
                TasksError {
                    reason,
                    message: error.to_string(),
                }
            })?;
        Ok(fleet
            .nodes
            .into_iter()
            .chain(fleet.instances)
            .map(OrbitEnvironment::from)
            .collect())
    }

    /// Saves a Backlog draft with one `POST /api/v1/tasks`. The answer is the saved task, `201`
    /// for a new one or `200`/`201` for a replay of the same `submission_id`.
    ///
    /// On [`TaskSubmitError::Unreachable`] the draft may be saved: retry with the same
    /// `submission_id`, which answers the task the first request saved.
    pub async fn save_task_draft(
        &self,
        draft: &TaskDraftSubmission,
    ) -> Result<TaskSummary, TaskSubmitError> {
        self.submit_draft(draft, false).await
    }

    /// Save and start: the same single `POST /api/v1/tasks` with `start: true`, so the Hub saves
    /// the draft and records the requested start in one transaction. Requires a non-nil
    /// `submission_id`. A Save of the same `submission_id` that already went through is answered
    /// with that task, so switching from Save to Save and start never makes a second task.
    pub async fn save_and_start_task(
        &self,
        draft: &TaskDraftSubmission,
    ) -> Result<TaskSummary, TaskSubmitError> {
        self.submit_draft(draft, true).await
    }

    async fn submit_draft(
        &self,
        draft: &TaskDraftSubmission,
        start: bool,
    ) -> Result<TaskSummary, TaskSubmitError> {
        let body = submission::create_body(draft, start)?;
        let request = GatewayRequest::post("/tasks").at_root().with_body(body);
        let response = self
            .transport
            .send(request)
            .await
            .map_err(submission::transport_error)?;
        let summary = submission::decode_answer(response.status, &response.body)?;
        self.invalidate(TasksInvalidation::List);
        Ok(summary)
    }

    /// Tells subscribers to read again: a NATS notice, a reconnect, or a poll tick.
    pub fn invalidate(&self, target: TasksInvalidation) {
        // No subscriber is fine: nothing is shown that could go stale.
        let _ = self.invalidations.send(target);
    }

    /// Invalidations from now on. A lagged receiver should treat the gap as `List`.
    pub fn subscribe(&self) -> broadcast::Receiver<TasksInvalidation> {
        self.invalidations.subscribe()
    }
}

/// The record screen needs a roster in addition to the task read used for board timers.
/// Keep only the failure category, since transport and Hub messages can contain credentials.
#[derive(Debug)]
pub struct TaskRecord {
    pub detail: TaskDetail,
    pub agents: Result<Vec<super::agent_links::HubAgent>, TasksErrorReason>,
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::super::gateway::{BoxFuture, GatewayError, GatewayMethod, GatewayResponse};
    use super::super::tasks::{AgentRole, AgentState, InsightsPeriod, SubtaskStatus};
    use super::*;

    struct Canned {
        status: u16,
        body: String,
        seen: Mutex<Vec<GatewayRequest>>,
    }

    impl Canned {
        fn new(status: u16, body: Value) -> Arc<Self> {
            Arc::new(Self {
                status,
                body: body.to_string(),
                seen: Mutex::new(Vec::new()),
            })
        }

        fn seen(&self) -> Vec<GatewayRequest> {
            self.seen
                .lock()
                .map(|seen| seen.clone())
                .unwrap_or_default()
        }
    }

    impl GatewayTransport for Canned {
        fn send(
            &self,
            request: GatewayRequest,
        ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            if let Ok(mut seen) = self.seen.lock() {
                seen.push(request);
            }
            let response = GatewayResponse {
                status: self.status,
                body: self.body.clone(),
            };
            Box::pin(async move { Ok(response) })
        }
    }

    struct Down;

    impl GatewayTransport for Down {
        fn send(&self, _: GatewayRequest) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            Box::pin(async { Err(GatewayError::Network("ECONNREFUSED".to_owned())) })
        }
    }

    fn row() -> Value {
        json!({
            "id": 5753,
            "title": "Executor slice 4",
            "status": "running",
            "attention": null,
            "project": { "id": 78, "slug": "orbit", "name": "Orbit", "code": "ORB" },
            "workspace": {
                "instance_id": 3599, "name": "task-5753", "status": "active",
                "power_state": "running", "node": { "id": 9, "name": "beast" },
                "branch": "task-5753",
                "conn_environment_id": "a5bf17aa-d514-4c78-a644-edf55dba343f"
            },
            "pull_request": {
                "number": 3982, "url": "https://github.com/hardimpactdev/orbit/pull/3982",
                "state": "open"
            },
            "subtask_counts": {
                "total": 3, "todo": 1, "running": 1, "completed": 1, "failed": 0, "cancelled": 0
            },
            "created_at": "2026-11-17T11:30:00+00:00",
            "updated_at": "2026-11-17T16:11:09+00:00",
            "last_activity_at": "2026-11-17T16:11:09+00:00"
        })
    }

    fn with(mut base: Value, extra: Value) -> Value {
        if let (Some(base), Value::Object(extra)) = (base.as_object_mut(), extra) {
            base.extend(extra);
        }
        base
    }

    fn detail() -> Value {
        with(
            row(),
            json!({
                "brief": "markdown",
                "execution": { "implementer_mode": "per_subtask" },
                "metrics": {
                    "duration_ms": 16544479, "tokens": null, "lines_added": 120, "lines_deleted": 4
                },
                "subtasks": [
                    {
                        "id": 5755, "position": 2, "title": "Second", "brief": "b",
                        "deliverables": [], "status": "running", "attention": null,
                        "current_implementer_agent_id": 2570,
                        "metrics": {
                            "duration_ms": 60000, "tokens": null, "lines_added": 9, "lines_deleted": 1
                        }
                    },
                    {
                        "id": 5754, "position": 1, "title": "First", "brief": "a",
                        "deliverables": [{ "id": "proof", "type": "command", "description": "d" }],
                        "status": "completed", "attention": null,
                        "current_implementer_agent_id": 2568,
                        "metrics": {
                            "duration_ms": null, "tokens": null, "lines_added": null,
                            "lines_deleted": null
                        }
                    }
                ],
                "agents": [
                    {
                        "id": 2570, "role": "implementer", "subtask_ids": [5755], "current": true,
                        "attempt": 1, "provider": "claude", "model": "claude-opus-5-5",
                        "effort": "medium", "state": "working", "needs_input": false,
                        "created_at": "2026-11-17T15:00:00+00:00",
                        "observed_at": "2026-11-17T15:48:59+00:00",
                        "conn": {
                            "environment_id": "a5bf17aa-d514-4c78-a644-edf55dba343f",
                            "thread_id": "orbit:2c2312ee-9b57-4e54-90f5-71e2e95dda17"
                        }
                    },
                    {
                        "id": 2568, "role": "implementer", "subtask_ids": [5754], "current": true,
                        "attempt": 1, "provider": "codex", "model": null, "effort": null,
                        "state": null, "needs_input": false,
                        "created_at": "2026-11-17T14:00:00+00:00", "observed_at": null, "conn": null
                    }
                ]
            }),
        )
    }

    fn live_page() -> Value {
        json!({
            "data": [{
                "id": 5776,
                "title": "Conn Tasks panel read contract (item 11)",
                "status": "completed",
                "attention": null,
                "project": { "id": 78, "slug": "orbit", "name": "Orbit", "code": "ORB" },
                "workspace": null,
                "pull_request": {
                    "number": 3989, "url": "https://github.com/hardimpactdev/orbit/pull/3989",
                    "state": "merged"
                },
                "subtask_counts": {
                    "total": 1, "todo": 0, "running": 0, "completed": 1, "failed": 0, "cancelled": 0
                },
                "created_at": "2026-11-17T16:15:39+00:00",
                "updated_at": "2026-11-17T18:25:27+00:00",
                "last_activity_at": "2026-11-17T18:13:09+00:00",
                "deployed_at": null,
                "pr_opened_at": "2026-11-17T17:00:00+00:00"
            }],
            "meta": { "next_cursor": "5458" }
        })
    }

    fn client(transport: Arc<dyn GatewayTransport>) -> OrbitTasksClient {
        OrbitTasksClient::new(transport)
    }

    #[tokio::test]
    async fn decodes_a_live_page_and_passes_its_cursor_back_unchanged() {
        let transport = Canned::new(200, live_page());
        let client = client(transport.clone());
        let query = TasksListQuery {
            project: Some(78),
            limit: Some(50),
            ..TasksListQuery::default()
        };
        let page = client.list_tasks(&query).await.expect("page");
        let seen = transport.seen();
        assert_eq!(seen[0].path, "/tasks");
        assert_eq!(
            seen[0]
                .query
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect::<Vec<_>>(),
            vec![("limit", "50"), ("project_id", "78")]
        );
        assert_eq!(page.next_cursor.as_deref(), Some("5458"));
        assert_eq!(page.skipped, 0);
        let task = &page.tasks[0];
        assert_eq!(task.id, 5776);
        assert_eq!(task.pull_request.as_ref().map(|pr| pr.number), Some(3989));
        assert_eq!(task.workspace, None);
        assert_eq!(
            (task.subtask_counts.total, task.subtask_counts.completed),
            (1, 1)
        );
        let next = TasksListQuery {
            cursor: page.next_cursor.clone(),
            ..query
        };
        client.list_tasks(&next).await.expect("second page");
        assert_eq!(
            transport.seen()[1].query.get("cursor").map(String::as_str),
            Some("5458")
        );
    }

    #[tokio::test]
    async fn orders_subtasks_and_never_passes_subtask_lines() {
        let mut task_scoped = detail();
        task_scoped["execution"]["implementer_mode"] = json!("task");
        let task_scoped = client(Canned::new(200, json!({ "data": task_scoped })))
            .get_task(5753)
            .await
            .expect("task-scoped implementation");
        assert_eq!(
            task_scoped.implementer_mode(),
            super::super::tasks::ImplementerMode::Task
        );

        let task = client(Canned::new(200, json!({ "data": detail() })))
            .get_task(5753)
            .await
            .expect("task");
        assert_eq!(
            task.implementer_mode(),
            super::super::tasks::ImplementerMode::PerSubtask
        );
        assert_eq!(task.metrics.duration_ms, Some(16_544_479.0));
        assert_eq!(task.metrics.lines_added, Some(120.0));
        let subtasks: Vec<_> = task
            .subtasks
            .iter()
            .map(|sub| (sub.id, sub.metrics.duration_ms, sub.metrics.lines_added))
            .collect();
        assert_eq!(
            subtasks,
            vec![(5754, None, None), (5755, Some(60_000.0), None)]
        );
        assert_eq!(
            task.agents[0].conn.as_ref().map(|c| c.thread_id.as_str()),
            Some("orbit:2c2312ee-9b57-4e54-90f5-71e2e95dda17")
        );
        assert_eq!(task.agents[1].conn, None);
    }

    #[tokio::test]
    async fn maps_gateway_errors_to_reasons() {
        for (status, code, reason) in [
            (403, "peer.identity_unknown", TasksErrorReason::NotANode),
            (
                403,
                "node_access.required",
                TasksErrorReason::AccessRequired,
            ),
            (
                409,
                "extension.disabled",
                TasksErrorReason::ExtensionDisabled,
            ),
            (404, "http.404", TasksErrorReason::NotFound),
            (404, "not_found", TasksErrorReason::NotFound),
            (500, "server.error", TasksErrorReason::Unreachable),
        ] {
            let body = json!({ "status": status, "error": { "code": code, "message": "Refused.", "details": {} } });
            let client = client(Canned::new(status, body));
            let expected = TasksError {
                reason,
                message: "Refused.".to_owned(),
            };
            assert_eq!(
                client.list_tasks(&TasksListQuery::default()).await,
                Err(expected.clone())
            );
            assert_eq!(client.get_task(1).await.map(|_| ()), Err(expected));
        }
    }

    #[tokio::test]
    async fn reports_a_failed_transport_and_an_off_contract_body() {
        let down = client(Arc::new(Down));
        let error = down.list_tasks(&TasksListQuery::default()).await.err();
        assert_eq!(
            error.as_ref().map(|e| e.reason),
            Some(TasksErrorReason::Unreachable)
        );
        assert_eq!(
            error.map(|e| e.message).as_deref(),
            Some("The Orbit Gateway did not answer: ECONNREFUSED")
        );
        let odd = client(Canned::new(200, json!({ "data": { "id": 1 } })));
        let error = odd.list_tasks(&TasksListQuery::default()).await.err();
        assert_eq!(
            error.as_ref().map(|e| e.reason),
            Some(TasksErrorReason::InvalidResponse)
        );
        assert_eq!(
            error.map(|e| e.message).as_deref(),
            Some("The Orbit Gateway sent an unexpected /tasks response.")
        );
        let plain = client(Canned::new(503, json!("unavailable")));
        assert_eq!(
            plain.get_task(1).await.err().map(|e| e.message).as_deref(),
            Some("The Orbit Gateway answered 503.")
        );
    }

    #[tokio::test]
    async fn reads_insights_below_api_v1_and_leaves_out_what_orbit_does_not_report() {
        let summary =
            json!({ "tasks": 31, "merged": 22, "tokens": 941_600_000, "lead_time_ms": 15_120_000 });
        let body = json!({
            "data": {
                "period": "7d",
                "current": with(summary.clone(), json!({ "pr_first_pass": "0.5", "pr_merge_wait_ms": 3_600_000 })),
                "previous": {},
                "weekly": [{ "week_start": "2026-11-09", "tokens_per_merged_pr": null }, { "week": 1 }],
                "daily": [{
                    "date": "2026-11-18", "merged": 3, "not_merged": 1, "lead_time_ms": 600,
                    "review_rounds": "2"
                }],
                "breakdowns": { "model": [{ "key": "gpt-5.5", "label": "gpt-5.5", "merged": 4 }] }
            }
        });
        let transport = Canned::new(200, body);
        let insights = client(transport.clone())
            .get_task_insights(TaskInsightsQuery {
                period: InsightsPeriod::Week,
                project: Some(78),
            })
            .await
            .expect("insights");
        let seen = &transport.seen()[0];
        assert_eq!(seen.path, "/task-insights");
        assert!(seen.root);
        assert_eq!(seen.query.get("period").map(String::as_str), Some("7d"));
        assert_eq!(seen.query.get("project_id").map(String::as_str), Some("78"));
        assert_eq!(insights.period, InsightsPeriod::Week);
        assert_eq!(insights.current.merged, Some(22.0));
        assert_eq!(insights.current.lead_time_ms, Some(15_120_000.0));
        assert_eq!(insights.current.pr_first_pass, None);
        assert_eq!(insights.current.pr_merge_wait_ms, Some(3_600_000.0));
        assert_eq!(insights.previous.merged, None);
        assert_eq!(insights.weekly.len(), 1);
        assert_eq!(insights.weekly[0].tokens_per_merged_pr, None);
        assert_eq!(insights.daily.len(), 1);
        assert_eq!(insights.daily[0].merged, 3.0);
        assert_eq!(insights.daily[0].values.merged, Some(3.0));
        assert_eq!(insights.daily[0].values.lead_time_ms, Some(600.0));
        assert_eq!(insights.daily[0].values.review_rounds, None);
        assert!(insights.hourly.is_empty());
        assert_eq!(insights.by_model[0].merged, Some(4.0));
        assert_eq!(insights.by_model[0].lead_time_ms, None);

        let day = client(Canned::new(
            200,
            json!({ "data": {
                "period": "24h", "current": summary, "previous": {}, "daily": [],
                "hourly": [{ "hour": "2026-11-19T10:00:00+00:00", "merged": 2, "not_merged": 0 }, { "hour": 1 }]
            }}),
        ))
        .get_task_insights(TaskInsightsQuery {
            period: InsightsPeriod::Day,
            project: None,
        })
        .await
        .expect("day");
        assert_eq!(day.hourly.len(), 1);
        assert_eq!(day.hourly[0].values.merged, Some(2.0));

        let failing = client(Canned::new(
            500,
            json!({ "error": { "code": "gateway.unhandled", "message": "Not completed." } }),
        ));
        assert_eq!(
            failing
                .get_task_insights(TaskInsightsQuery {
                    period: InsightsPeriod::Month,
                    project: None
                })
                .await
                .err(),
            Some(TasksError {
                reason: TasksErrorReason::Unreachable,
                message: "Not completed.".to_owned()
            })
        );
    }

    #[tokio::test]
    async fn skips_list_rows_off_the_contract() {
        let pr = with(row()["pull_request"].clone(), json!({ "state": "draft" }));
        let body = json!({ "data": [
            with(row(), json!({ "id": 1, "status": "blocked" })),
            row(),
            with(row(), json!({ "id": 2, "attention": { "kind": "escalation", "question": null, "reason": null } })),
            with(row(), json!({ "id": 3, "pull_request": pr })),
        ]});
        let page = client(Canned::new(200, body))
            .list_tasks(&TasksListQuery::default())
            .await
            .expect("page");
        assert_eq!(
            page.tasks.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![5753]
        );
        assert_eq!(page.skipped, 3);
    }

    #[tokio::test]
    async fn names_the_failing_field_in_a_detail_decode_error() {
        let mut data = detail();
        data["project"] = json!({ "slug": "x", "name": "x" });
        let error = client(Canned::new(200, json!({ "data": data })))
            .get_task(5753)
            .await
            .expect_err("project id is required");
        assert_eq!(error.reason, TasksErrorReason::InvalidResponse);
        assert_eq!(
            error.message,
            "The Orbit Gateway sent an unexpected /tasks/5753 response (data.project: missing field `id`)."
        );
        let error = client(Canned::new(200, json!({ "nope": 1 })))
            .get_task(5753)
            .await
            .expect_err("no data");
        assert!(
            error.message.contains("(data: missing field)"),
            "{}",
            error.message
        );
    }

    #[tokio::test]
    async fn degrades_an_unknown_subtask_or_agent_literal_to_that_item() {
        let mut data = detail();
        let escalation = json!({ "kind": "escalation", "question": null, "reason": null });
        data["subtasks"][0]["status"] = json!("paused");
        data["subtasks"][0]["attention"] = escalation.clone();
        data["subtasks"][1]["attention"] = escalation;
        data["agents"][0]["role"] = json!("planner");
        data["agents"][0]["state"] = json!("sleeping");
        let task = client(Canned::new(200, json!({ "data": data })))
            .get_task(5753)
            .await
            .expect("task");
        let subtasks: Vec<_> = task
            .subtasks
            .iter()
            .map(|s| (s.id, s.status, s.attention.clone()))
            .collect();
        assert_eq!(
            subtasks,
            vec![
                (5754, SubtaskStatus::Unknown, None),
                (5755, SubtaskStatus::Unknown, None)
            ]
        );
        let agents: Vec<_> = task
            .agents
            .iter()
            .map(|a| (a.id, a.role, a.state))
            .collect();
        assert_eq!(
            agents,
            vec![
                (2570, AgentRole::Unknown, Some(AgentState::Unknown)),
                (2568, AgentRole::Implementer, None)
            ]
        );
    }

    #[tokio::test]
    async fn tells_subscribers_to_read_again_until_they_leave() {
        let client = client(Canned::new(200, json!({})));
        let mut receiver = client.subscribe();
        client.invalidate(TasksInvalidation::Task(5753));
        assert_eq!(
            receiver.recv().await.ok(),
            Some(TasksInvalidation::Task(5753))
        );
        drop(receiver);
        client.invalidate(TasksInvalidation::List);
        let mut late = client.subscribe();
        assert!(late.try_recv().is_err());
    }

    #[tokio::test]
    async fn reads_omega_board_and_detail_with_attention_deliverables_and_pr() {
        let task = json!({
            "id":42, "instance_id":null, "parent_id":null,
            "project":{"id":7,"slug":"demo","name":"Demo","code":"DMO"},
            "title":"Fix the demo", "brief":"Deliver it", "status":"waiting_for_review",
            "pull_request":{"number":19,"url":"https://example.test/pull/19","commit":"0123456789"},
            "needs_attention":true, "attention":{"reason":"agent_question","message":"Which report?","since":"2026-12-09T12:00:00Z"},
            "deliverables":[{"id":"check","type":"command","description":"Run checks","command":"cargo test","directory":"."}],
            "subtasks":[{"id":43,"parent_id":42,"position":1,"title":"Read the report","brief":"Read it",
                         "status":"reviewing","deliverables":[{"id":"report","type":"review","description":"Check the report"}]}]
        });
        let page_transport = Canned::new(200, json!({"data":[task],"meta":{"next_cursor":"3432"}}));
        let page = client(page_transport.clone())
            .list_tasks(&TasksListQuery {
                project: Some(7),
                cursor: Some("3432".to_owned()),
                ..TasksListQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(page.tasks.len(), 1);
        assert_eq!(page.next_cursor.as_deref(), Some("3432"));
        assert_eq!(page.tasks[0].subtask_counts.running, 1);
        assert_eq!(
            page.tasks[0]
                .attention
                .as_ref()
                .and_then(|a| a.question.as_deref()),
            Some("Which report?")
        );
        assert!(page_transport.seen()[0].root);
        let detail_transport = Canned::new(200, json!({"data":task}));
        let detail = client(detail_transport.clone()).get_task(42).await.unwrap();
        assert_eq!(
            detail.summary.pull_request.as_ref().map(|pr| pr.number),
            Some(19)
        );
        assert_eq!(detail.subtasks[0].deliverables[0].id, "report");
        assert_eq!(detail.deliverables[0].details["command"], "cargo test");
        assert!(detail_transport.seen()[0].root);
    }

    #[tokio::test]
    async fn reads_omega_project_insights() {
        let transport = Canned::new(
            200,
            json!({"data":[{
                "project_id":7,"throughput":{"completed":3,"failed":1,"merged":2},
                "cycle_time_seconds":{"samples":3,"p50":60,"p90":100,"p95":100},
                "review_rounds":4,"failure_causes":{"check_failed":1}
            }]}),
        );
        let result = client(transport)
            .get_task_insights(TaskInsightsQuery {
                period: InsightsPeriod::Week,
                project: Some(7),
            })
            .await
            .unwrap();
        assert_eq!(result.period, InsightsPeriod::Week);
        assert_eq!(result.current.merged, Some(2.0));
        assert!(result.current.tokens.is_none());
        assert_eq!(result.projects[0].cycle_time_seconds.p50, Some(60.0));
        assert_eq!(result.projects[0].failure_causes["check_failed"], 1);
    }

    #[tokio::test]
    async fn reads_environments_from_core_registries() {
        let mock = Canned::new(
            200,
            json!({"data":[{
                "id":3, "name":"demo", "status":"active","power":"asleep","node":"beast",
                "conn":{"environment_id":"env-1","url":"https://demo.orbit"},
            }]}),
        );
        let environments = client(mock.clone()).environments().await.expect("list");
        assert_eq!(
            environments[0].power_state,
            Some(super::super::tasks::PowerState::Stopped)
        );
        assert_eq!(environments[0].instance_id, Some(3));
        let calls = mock.seen();
        assert!(calls.iter().all(|request| request.root));
        for path in ["/nodes", "/instances", "/projects"] {
            assert!(calls.iter().any(|request| request.path == path));
        }
    }

    #[tokio::test]
    async fn hydration_never_overwrites_hub_or_invents_readiness_or_disposal() {
        use super::super::tasks::{TaskAction, TaskEnvironment, TaskPower, TaskSetup, TaskStation};

        struct Router {
            task: Value,
            instances: Value,
            seen: Mutex<Vec<GatewayRequest>>,
        }

        impl GatewayTransport for Router {
            fn send(
                &self,
                request: GatewayRequest,
            ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
                if let Ok(mut seen) = self.seen.lock() {
                    seen.push(request.clone());
                }
                let body = match request.path.as_str() {
                    "/tasks" => json!({ "data": [self.task], "meta": { "next_cursor": null } }),
                    "/tasks/42" => json!({ "data": self.task }),
                    "/instances" => {
                        json!({ "data": self.instances, "meta": { "next_cursor": null } })
                    }
                    other => panic!("unexpected route {other}"),
                };
                Box::pin(async move {
                    Ok(GatewayResponse {
                        status: 200,
                        body: body.to_string(),
                    })
                })
            }
        }

        let base_task = || {
            json!({
                "id": 42,
                "parent_id": null,
                "project": { "id": 7, "slug": "shop", "name": "shop", "code": "SHO" },
                "instance_id": 81,
                "title": "Example",
                "status": "running",
                "needs_attention": false,
                "attention": null,
                "hub": {
                    "power": "awake",
                    "setup": "ready",
                    "conn_server": "usable",
                    "available_actions": ["start", "cancel"]
                }
            })
        };
        let awake_inv = || {
            json!([{
                "id": 81, "name": "work", "node": "sample", "status": "active",
                "power": "awake", "conn": { "environment_id": "env-81" }
            }])
        };

        // 1. Positive usable case: Hub awake + ready + usable with matching active inventory -> Ready.
        let transport = Arc::new(Router {
            task: base_task(),
            instances: awake_inv(),
            seen: Mutex::new(Vec::new()),
        });
        let tasks_client = client(transport.clone());
        let list = tasks_client
            .list_tasks(&TasksListQuery::default())
            .await
            .expect("list");
        let detail = tasks_client.get_task(42).await.expect("detail");
        assert_eq!(list.tasks[0], detail.summary);
        assert_eq!(
            detail.summary.environment(),
            TaskEnvironment::Ready {
                environment_id: "env-81".to_owned()
            }
        );
        assert!(
            transport
                .seen
                .lock()
                .unwrap()
                .iter()
                .all(|req| req.root && req.method == super::super::gateway::GatewayMethod::Get)
        );

        // 2. Stale awake inventory cannot override authoritative asleep Hub.
        let mut asleep = base_task();
        asleep["hub"]["power"] = json!("asleep");
        asleep["hub"]["conn_server"] = json!("unavailable");
        let detail = client(Arc::new(Router {
            task: asleep,
            instances: awake_inv(),
            seen: Mutex::new(Vec::new()),
        }))
        .get_task(42)
        .await
        .expect("asleep");
        assert_eq!(detail.summary.environment(), TaskEnvironment::Stopped);
        assert_eq!(
            detail.summary.hub.as_ref().map(|h| h.power),
            Some(TaskPower::Asleep)
        );
        assert_eq!(
            detail
                .summary
                .workspace
                .as_ref()
                .and_then(|w| w.conn_environment_id.as_deref()),
            None
        );

        // 3. Missing inventory does NOT turn an active task into confirmed Disposed.
        let detail = client(Arc::new(Router {
            task: base_task(),
            instances: json!([]),
            seen: Mutex::new(Vec::new()),
        }))
        .get_task(42)
        .await
        .expect("missing inventory");
        assert_eq!(detail.summary.environment(), TaskEnvironment::Unreachable);
        assert_eq!(detail.summary.instance_id, Some(81));
        assert_eq!(
            detail.summary.hub.as_ref().map(|h| h.conn_server),
            Some(TaskStation::Usable)
        );

        // 4. Unknown Station with awake inventory ID cannot establish Ready, but keeps recovery actions.
        let mut unknown_station = base_task();
        unknown_station["hub"]["conn_server"] = json!("unknown");
        let detail = client(Arc::new(Router {
            task: unknown_station,
            instances: awake_inv(),
            seen: Mutex::new(Vec::new()),
        }))
        .get_task(42)
        .await
        .expect("unknown station");
        assert_eq!(detail.summary.environment(), TaskEnvironment::Unreachable);
        assert_eq!(
            detail.summary.hub.as_ref().expect("hub").available_actions,
            vec![TaskAction::Start, TaskAction::Cancel]
        );

        // 5. Creating / failed setup -> Unreachable; destroying -> Disposed.
        for (state, expected) in [
            ("creating", TaskEnvironment::Unreachable),
            ("failed", TaskEnvironment::Unreachable),
            ("destroying", TaskEnvironment::Disposed),
        ] {
            let mut task = base_task();
            task["hub"]["setup"] = json!("not_ready");
            task["hub"]["conn_server"] = json!("unavailable");
            let mut inv = awake_inv();
            inv[0]["status"] = json!(state);
            let detail = client(Arc::new(Router {
                task,
                instances: inv,
                seen: Mutex::new(Vec::new()),
            }))
            .get_task(42)
            .await
            .expect(state);
            assert_eq!(detail.summary.environment(), expected, "{state}");
            assert_eq!(
                detail.summary.hub.as_ref().map(|h| h.setup),
                Some(TaskSetup::NotReady)
            );
        }

        // 6. Pre-2E Omega task with no `hub` and awake inventory cannot invent Ready or actions.
        let mut no_hub = base_task();
        no_hub.as_object_mut().unwrap().remove("hub");
        let detail = client(Arc::new(Router {
            task: no_hub,
            instances: awake_inv(),
            seen: Mutex::new(Vec::new()),
        }))
        .get_task(42)
        .await
        .expect("no hub");
        assert_eq!(detail.summary.hub, None);
        assert_eq!(detail.summary.environment(), TaskEnvironment::Unreachable);
        assert_eq!(
            detail
                .summary
                .workspace
                .as_ref()
                .and_then(|w| w.conn_environment_id.as_deref()),
            None
        );

        // 7. Mismatched project_id on inventory is rejected.
        let mut wrong_project_inv = awake_inv();
        wrong_project_inv[0]["project_id"] = json!(999);
        let detail = client(Arc::new(Router {
            task: base_task(),
            instances: wrong_project_inv,
            seen: Mutex::new(Vec::new()),
        }))
        .get_task(42)
        .await
        .expect("wrong project");
        assert_eq!(detail.summary.workspace, None);
        assert_eq!(detail.summary.environment(), TaskEnvironment::Unreachable);
    }

    /// Answers each request with the next scripted outcome and keeps every request it saw.
    struct Script {
        answers: Mutex<std::collections::VecDeque<Result<GatewayResponse, GatewayError>>>,
        seen: Mutex<Vec<GatewayRequest>>,
    }

    impl Script {
        fn new(answers: Vec<Result<(u16, Value), GatewayError>>) -> Arc<Self> {
            Arc::new(Self {
                answers: Mutex::new(
                    answers
                        .into_iter()
                        .map(|answer| {
                            answer.map(|(status, body)| GatewayResponse {
                                status,
                                body: body.to_string(),
                            })
                        })
                        .collect(),
                ),
                seen: Mutex::new(Vec::new()),
            })
        }

        fn seen(&self) -> Vec<GatewayRequest> {
            self.seen.lock().expect("seen").clone()
        }

        fn bodies(&self) -> Vec<Value> {
            self.seen()
                .iter()
                .map(|request| {
                    serde_json::from_str(request.body.as_deref().expect("a body")).expect("json")
                })
                .collect()
        }
    }

    impl GatewayTransport for Script {
        fn send(
            &self,
            request: GatewayRequest,
        ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            // Every submission must pass the real allowlist and body rule.
            super::super::gateway::checked_url(&request).expect("allowed request");
            self.seen.lock().expect("seen").push(request);
            let answer = self
                .answers
                .lock()
                .expect("answers")
                .pop_front()
                .expect("a scripted answer");
            Box::pin(async move { answer })
        }
    }

    #[tokio::test]
    async fn task_agents_roster_reads_hub_agents_separately_from_task_show() {
        let task: Value =
            serde_json::from_str(include_str!("../testdata/task_show_6296.json")).unwrap();
        assert!(task["data"].get("agents").is_none());
        let agents =
            serde_json::from_str(include_str!("../testdata/task_agents_6296.json")).unwrap();
        let transport = Script::new(vec![
            Ok((200, task)),
            Ok((200, json!({"data": []}))),
            Ok((200, agents)),
        ]);
        let record = client(transport.clone())
            .get_task_record(6296)
            .await
            .expect("record");
        let seen = transport.seen();
        assert!(
            seen.iter()
                .all(|request| request.root && request.method == GatewayMethod::Get)
        );
        assert_eq!(
            seen.iter()
                .map(|request| request.path.as_str())
                .collect::<Vec<_>>(),
            ["/tasks/6296", "/instances", "/tasks/6296/agents"]
        );
        assert_eq!(record.detail.objectives.len(), 2);
        let agents = record.agents.expect("roster");
        let [implementer, reviewer] = agents.as_slice() else {
            panic!("expected both agents");
        };
        assert_eq!(implementer.role, Some(AgentRole::Implementer));
        assert_eq!(implementer.scope.as_deref(), Some("per_task_group"));
        assert_eq!(implementer.state, Some(AgentState::Working));
        assert_eq!(reviewer.role, Some(AgentRole::Reviewer));
        assert_eq!(reviewer.scope.as_deref(), Some("per_task_group"));
        assert_eq!(reviewer.state, Some(AgentState::Stopped));
        assert!(
            reviewer.conn.is_none(),
            "historical conversations are not current"
        );
    }

    #[tokio::test]
    async fn task_agents_roster_keeps_single_subtask_scope() {
        let transport = Script::new(vec![
            Ok((200, saved(None))),
            Ok((
                200,
                json!({"data": [{
                    "id": 20, "role": "implementer", "scope": "per_subtask",
                    "subtask_id": 45, "state": "done", "conversations": []
                }]}),
            )),
        ]);
        let record = client(transport).get_task_record(42).await.expect("record");
        let agents = record.agents.expect("roster");
        assert_eq!(agents[0].scope.as_deref(), Some("per_subtask"));
        assert_eq!(agents[0].subtask_id, Some(45));
        assert!(record.detail.objectives.is_empty());
    }

    const SUBMISSION: &str = "0b6f6c4e-3f1a-4a5e-9d63-2f4b1c0d9e7a";

    fn draft() -> TaskDraftSubmission {
        let proposal = conn_contract::brief_proposal::OrbitTaskBriefProposal::parse(&json!({
            "contract_version":1,
            "project":{"id":7,"slug":"demo"},
            "repo":"acme/demo","base_ref":"main","base_commit":"a03df2450f0170f2b9b9814dd66bbd9192949e86",
            "title":"Fix the demo",
            "objectives":[
                {"id":"review","position":2,"title":"Review","verify_note":"Inspect the result"},
                {"id":"tests","position":1,"title":"Tests","verify_command":"cargo test","directory":"app"}
            ]
        })).unwrap();
        TaskDraftSubmission {
            project_id: 7,
            title: "Fix the demo".to_owned(),
            brief: "Deliver it".to_owned(),
            objectives: proposal.submission_objectives(),
            submission_id: Some(SUBMISSION.to_owned()),
            ..TaskDraftSubmission::default()
        }
    }

    fn saved(start_requested_at: Option<&str>) -> Value {
        json!({ "data": {
            "id": 42, "parent_id": null, "instance_id": null,
            "project": { "id": 7, "slug": "demo", "name": "Demo", "code": "DMO" },
            "title": "Fix the demo", "brief": "Deliver it", "status": "backlog",
            "start_waiting": null, "start_requested_at": start_requested_at,
            "needs_attention": false, "attention": null, "pull_request": null,
            "deliverables": [], "subtasks": [],
            "created_at": "2026-12-19T10:00:00Z", "updated_at": "2026-12-19T10:00:00Z"
        }})
    }

    fn refusal(status: u16, code: &str, message: &str, details: Value) -> Value {
        json!({ "status": status, "error": { "code": code, "message": message, "details": details } })
    }

    #[tokio::test]
    async fn saves_a_backlog_draft_with_one_root_post() {
        let transport = Script::new(vec![Ok((201, saved(None)))]);
        let client = client(transport.clone());
        let mut invalidations = client.subscribe();
        let task = client.save_task_draft(&draft()).await.expect("saved");
        assert_eq!(task.id, 42);
        assert_eq!(task.status, super::super::tasks::TaskStatus::Backlog);
        assert_eq!(task.start_requested_at, None);
        let seen = transport.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].method, super::super::gateway::GatewayMethod::Post);
        assert_eq!(seen[0].path, "/tasks");
        assert!(seen[0].root);
        assert!(seen[0].query.is_empty());
        assert_eq!(seen[0].idempotency_key, None);
        // Optional members are left out, and Save sends no `start`.
        assert_eq!(
            transport.bodies()[0],
            json!({
                "project_id": 7, "title": "Fix the demo", "brief": "Deliver it",
                "objectives":[
                    {"id":"tests","position":1,"title":"Tests","verify_command":"cargo test","directory":"app"},
                    {"id":"review","position":2,"title":"Review","verify_note":"Inspect the result"}
                ],
                "submission_id": SUBMISSION
            })
        );
        assert_eq!(invalidations.try_recv().ok(), Some(TasksInvalidation::List));
    }

    #[tokio::test]
    async fn sends_every_draft_member_and_saves_without_a_submission_id() {
        let full = TaskDraftSubmission {
            status: Some("backlog".to_owned()),
            issue: Some(12),
            mode: Some("interactive".to_owned()),
            runner: Some(super::super::submission::TaskRunner {
                node: "nick".to_owned(),
                vm_template: "nick-vm".to_owned(),
            }),
            repo: Some("hardimpactdev/orbit".to_owned()),
            base_ref: Some("main".to_owned()),
            base_commit: Some("a03df2450f0170f2b9b9814dd66bbd9192949e86".to_owned()),
            excluded_changes: Some(vec!["conn/notes.md".to_owned()]),
            source_link: Some("conn:thread/abc123".to_owned()),
            ..draft()
        };
        let transport = Script::new(vec![Ok((201, saved(None))), Ok((201, saved(None)))]);
        let client = client(transport.clone());
        client.save_task_draft(&full).await.expect("saved");
        client
            .save_task_draft(&TaskDraftSubmission {
                submission_id: None,
                ..draft()
            })
            .await
            .expect("a plain Save needs no submission_id");
        let bodies = transport.bodies();
        assert_eq!(
            bodies[0],
            json!({
                "project_id": 7, "title": "Fix the demo", "brief": "Deliver it",
                "objectives":[
                    {"id":"tests","position":1,"title":"Tests","verify_command":"cargo test","directory":"app"},
                    {"id":"review","position":2,"title":"Review","verify_note":"Inspect the result"}
                ],
                "status": "backlog", "issue": 12, "mode": "interactive",
                "runner": { "node": "nick", "vm_template": "nick-vm" },
                "submission_id": SUBMISSION, "repo": "hardimpactdev/orbit",
                "base_ref": "main", "base_commit": "a03df2450f0170f2b9b9814dd66bbd9192949e86",
                "excluded_changes": ["conn/notes.md"], "source_link": "conn:thread/abc123"
            })
        );
        for body in &bodies {
            for key in ["parent_id", "deliverables", "subtasks", "start"] {
                assert!(body.get(key).is_none(), "{key} in {body}");
            }
        }
        assert!(bodies[1].get("submission_id").is_none());
    }

    #[tokio::test]
    async fn save_and_start_is_one_atomic_post_with_start_true() {
        let at = "2026-12-19T10:00:01Z";
        let transport = Script::new(vec![Ok((201, saved(Some(at))))]);
        let task = client(transport.clone())
            .save_and_start_task(&draft())
            .await
            .expect("saved and start requested");
        assert_eq!(task.start_requested_at.as_deref(), Some(at));
        assert_eq!(task.status, super::super::tasks::TaskStatus::Backlog);
        let seen = transport.seen();
        assert_eq!(seen.len(), 1, "never a create followed by a start");
        assert_eq!(seen[0].path, "/tasks");
        assert_eq!(transport.bodies()[0]["start"], json!(true));
        assert_eq!(
            transport.bodies()[0]["objectives"],
            json!(draft().objectives)
        );
        assert_eq!(transport.bodies()[0]["submission_id"], json!(SUBMISSION));
    }

    #[tokio::test]
    async fn retries_and_a_switch_to_save_and_start_replay_one_submission() {
        let at = "2026-12-19T10:00:01Z";
        let transport = Script::new(vec![
            Ok((201, saved(None))),
            Ok((200, saved(None))),
            Ok((201, saved(None))),
            Ok((200, saved(Some(at)))),
            Ok((201, saved(Some(at)))),
        ]);
        let client = client(transport.clone());
        let first = client.save_task_draft(&draft()).await.expect("first Save");
        let replay = client.save_task_draft(&draft()).await.expect("200 replay");
        let replay_201 = client.save_task_draft(&draft()).await.expect("201 replay");
        assert_eq!((first.id, replay.id, replay_201.id), (42, 42, 42));
        let started = client
            .save_and_start_task(&draft())
            .await
            .expect("Save then Save and start");
        let started_again = client
            .save_and_start_task(&draft())
            .await
            .expect("Save and start retried");
        assert_eq!((started.id, started_again.id), (42, 42));
        assert_eq!(started.start_requested_at.as_deref(), Some(at));
        let bodies = transport.bodies();
        assert_eq!(bodies.len(), 5);
        assert!(
            bodies
                .iter()
                .all(|b| b["submission_id"] == json!(SUBMISSION))
        );
        assert!(bodies[..3].iter().all(|b| b.get("start").is_none()));
        assert!(bodies[3..].iter().all(|b| b["start"] == json!(true)));
    }

    #[tokio::test]
    async fn an_ambiguous_delivery_is_unreachable_and_retries_with_the_same_submission() {
        let transport = Script::new(vec![
            Err(GatewayError::Timeout),
            Err(GatewayError::Network("connection reset".to_owned())),
            Ok((504, json!("upstream timed out"))),
            Ok((200, saved(Some("2026-12-19T10:00:01Z")))),
        ]);
        let client = client(transport.clone());
        for _ in 0..3 {
            let error = client
                .save_and_start_task(&draft())
                .await
                .expect_err("no answer");
            assert!(
                matches!(error, TaskSubmitError::Unreachable { .. }),
                "{error:?}"
            );
            assert!(error.is_retryable());
        }
        let task = client
            .save_and_start_task(&draft())
            .await
            .expect("the retry answers the saved task");
        assert_eq!(task.id, 42);
        let bodies = transport.bodies();
        assert_eq!(bodies.len(), 4);
        assert!(bodies.iter().all(|b| *b == bodies[0]));
    }

    #[tokio::test]
    async fn maps_structured_refusals_to_submit_errors() {
        use std::collections::BTreeMap;
        let conflict = refusal(
            409,
            "tasks.submission_conflict",
            "This submission_id was already used for a different request.",
            json!({ "task_id": 41 }),
        );
        let validation = refusal(
            422,
            "validation_failed",
            "submission_id: must be a non-nil UUID; title: is required",
            json!({ "fields": {
                "submission_id": ["must be a non-nil UUID"],
                "title": ["is required", "must be a string"],
                "brief": "is required"
            }}),
        );
        let dotted = refusal(422, "validation.failed", "Bad.", json!({}));
        let mismatch = refusal(
            422,
            "tasks.repository_mismatch",
            "repo: acme/other is not the repository of Project 7.",
            json!(null),
        );
        let forbidden = refusal(
            403,
            "node_access.required",
            "Saving a draft with a source link needs Gateway access.",
            json!(null),
        );
        let unknown_peer = refusal(403, "peer.identity_unknown", "Who?", json!(null));
        let other_conflict = refusal(409, "extension.disabled", "Off.", json!(null));
        let server = refusal(500, "gateway.unhandled", "Not completed.", json!(null));
        let transport = Script::new(vec![
            Ok((409, conflict)),
            Ok((
                409,
                refusal(409, "tasks.submission_conflict", "Used.", json!({})),
            )),
            Ok((422, validation)),
            Ok((422, dotted)),
            Ok((422, mismatch)),
            Ok((403, forbidden)),
            Ok((403, unknown_peer)),
            Ok((409, other_conflict)),
            Ok((500, server)),
            Ok((500, json!("boom"))),
            Ok((201, json!({ "data": { "id": 1 } }))),
            Ok((202, saved(None))),
        ]);
        let client = client(transport.clone());
        let mut errors = Vec::new();
        for _ in 0..12 {
            errors.push(client.save_task_draft(&draft()).await.expect_err("refused"));
        }
        let fields = BTreeMap::from([
            ("brief".to_owned(), "is required".to_owned()),
            (
                "submission_id".to_owned(),
                "must be a non-nil UUID".to_owned(),
            ),
            (
                "title".to_owned(),
                "is required; must be a string".to_owned(),
            ),
        ]);
        assert_eq!(
            errors,
            vec![
                TaskSubmitError::SubmissionConflict {
                    task_id: Some(41),
                    message: "This submission_id was already used for a different request."
                        .to_owned(),
                },
                TaskSubmitError::SubmissionConflict {
                    task_id: None,
                    message: "Used.".to_owned(),
                },
                TaskSubmitError::Validation {
                    fields,
                    message: "submission_id: must be a non-nil UUID; title: is required".to_owned(),
                },
                TaskSubmitError::Validation {
                    fields: BTreeMap::new(),
                    message: "Bad.".to_owned(),
                },
                TaskSubmitError::RepositoryMismatch {
                    message: "repo: acme/other is not the repository of Project 7.".to_owned(),
                },
                TaskSubmitError::Forbidden {
                    code: "node_access.required".to_owned(),
                    message: "Saving a draft with a source link needs Gateway access.".to_owned(),
                },
                TaskSubmitError::Forbidden {
                    code: "peer.identity_unknown".to_owned(),
                    message: "Who?".to_owned(),
                },
                TaskSubmitError::Rejected {
                    status: 409,
                    code: Some("extension.disabled".to_owned()),
                    message: "Off.".to_owned(),
                },
                TaskSubmitError::Rejected {
                    status: 500,
                    code: Some("gateway.unhandled".to_owned()),
                    message: "Not completed.".to_owned(),
                },
                TaskSubmitError::Rejected {
                    status: 500,
                    code: None,
                    message: "The Orbit Gateway answered 500.".to_owned(),
                },
                TaskSubmitError::Rejected {
                    status: 201,
                    code: None,
                    message: "The Orbit Gateway sent an unexpected task-create response."
                        .to_owned(),
                },
                TaskSubmitError::Rejected {
                    status: 202,
                    code: None,
                    message: "The Orbit Gateway answered 202.".to_owned(),
                },
            ]
        );
        assert!(errors.iter().all(|error| !error.is_retryable()));
    }

    #[tokio::test]
    async fn refuses_a_draft_the_hub_would_refuse_before_sending_it() {
        let transport = Script::new(Vec::new());
        let client = client(transport.clone());
        let field_errors = |error: TaskSubmitError| match error {
            TaskSubmitError::Validation { fields, .. } => fields,
            other => panic!("expected validation, got {other:?}"),
        };
        let incomplete = conn_contract::brief_proposal::OrbitTaskBriefProposal::parse(&json!({
            "contract_version":1, "project":{"id":7,"slug":"demo"},
            "repo":"acme/demo","base_ref":"main","base_commit":"a03df2450f0170f2b9b9814dd66bbd9192949e86",
            "title":"Fix the demo", "proof":["Open the card"],
            "subtasks":[
                {"title":"First","deliverables":[{"type":"command","id":"tests","description":"Tests","command":"cargo test"}]},
                {"title":"Second","deliverables":[]}
            ]
        })).expect("previewable proposal");
        for objectives in [vec![], incomplete.submission_objectives()] {
            let invalid = TaskDraftSubmission {
                objectives,
                ..draft()
            };
            for result in [
                client.save_task_draft(&invalid).await,
                client.save_and_start_task(&invalid).await,
            ] {
                assert!(field_errors(result.unwrap_err()).contains_key("objectives"));
            }
        }
        assert!(transport.seen().is_empty());
        let cases: Vec<(TaskDraftSubmission, bool, &str, &str)> = vec![
            (
                TaskDraftSubmission {
                    submission_id: None,
                    ..draft()
                },
                true,
                "start",
                "needs a submission_id, so a retry of Save and start reuses the same task",
            ),
            (
                TaskDraftSubmission {
                    submission_id: Some("00000000-0000-0000-0000-000000000000".to_owned()),
                    ..draft()
                },
                true,
                "submission_id",
                "must be a non-nil UUID",
            ),
            (
                TaskDraftSubmission {
                    submission_id: Some("not-a-uuid".to_owned()),
                    ..draft()
                },
                false,
                "submission_id",
                "must be a non-nil UUID",
            ),
            (
                TaskDraftSubmission {
                    submission_id: Some(format!("{{{SUBMISSION}}}")),
                    ..draft()
                },
                false,
                "submission_id",
                "must be a non-nil UUID",
            ),
            (
                TaskDraftSubmission {
                    status: Some("todo".to_owned()),
                    ..draft()
                },
                false,
                "status",
                "must be backlog for a draft",
            ),
            (
                TaskDraftSubmission {
                    project_id: 0,
                    ..draft()
                },
                false,
                "project_id",
                "must be a Project id, a whole number from 1",
            ),
            (
                TaskDraftSubmission {
                    title: "   ".to_owned(),
                    ..draft()
                },
                false,
                "title",
                "is required",
            ),
            (
                TaskDraftSubmission {
                    title: "é".repeat(161),
                    ..draft()
                },
                false,
                "title",
                "must be at most 160 characters",
            ),
            (
                TaskDraftSubmission {
                    brief: "b".repeat(8001),
                    ..draft()
                },
                false,
                "brief",
                "must be at most 8000 characters",
            ),
            (
                TaskDraftSubmission {
                    mode: Some("manual".to_owned()),
                    ..draft()
                },
                false,
                "mode",
                "must be automated or interactive",
            ),
            (
                TaskDraftSubmission {
                    issue: Some(0),
                    ..draft()
                },
                false,
                "issue",
                "must be a GitHub issue number from 1",
            ),
            (
                TaskDraftSubmission {
                    base_ref: Some("main".to_owned()),
                    ..draft()
                },
                false,
                "base_commit",
                "is required with base_ref",
            ),
        ];
        for (draft, start, field, message) in cases {
            let result = if start {
                client.save_and_start_task(&draft).await
            } else {
                client.save_task_draft(&draft).await
            };
            let fields = field_errors(result.expect_err("refused locally"));
            assert_eq!(
                fields.get(field).map(String::as_str),
                Some(message),
                "{draft:?}"
            );
        }
        assert!(transport.seen().is_empty(), "nothing was sent");
        // Upper-case hex and the limits themselves are accepted.
        let edge = TaskDraftSubmission {
            title: "é".repeat(160),
            brief: "b".repeat(8000),
            submission_id: Some(SUBMISSION.to_ascii_uppercase()),
            ..draft()
        };
        let transport = Script::new(vec![Ok((201, saved(None)))]);
        OrbitTasksClient::new(transport.clone())
            .save_and_start_task(&edge)
            .await
            .expect("edge draft");
        assert_eq!(transport.seen().len(), 1);
    }
}
