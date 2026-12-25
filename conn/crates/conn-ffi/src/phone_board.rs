//! The phone Tasks tab, ported from Conn mobile (`apps/mobile/src/features/tasks`:
//! `TasksScreen.tsx`, `TaskRows.tsx`, `taskPresentation.ts`, `orbitTasks.ts`, `taskList.ts`),
//! so the SwiftUI view only draws.
//!
//! The desktop board ([`OrbitCore::tasks_board`]) shows every lane side by side. The phone shows
//! one lane at a time, In progress first, and its rows say more: project, task number, subtasks,
//! time and machine.

use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use conn_orbit::insights::parse_date_ms;
use conn_orbit::tasks::{TaskLane, TaskLaneCounts, TasksListQuery};
use serde::{Deserialize, Serialize};

use crate::orbit::{
    FfiAttentionKind, FfiHubTaskState, FfiTaskAttention, FfiTaskEnvironmentState, FfiTaskLane,
    FfiTaskPullRequest, FfiTaskStartWaiting, FfiTaskStatus, FfiTaskSummary, FfiTaskTodoReadiness,
    OrbitCore,
};
use crate::types::{FfiError, FfiOrbitErrorReason};

/// The phone shows In progress first: it is what a phone checks (`MOBILE_TASK_LANES`).
const PHONE_LANES: [FfiTaskLane; 4] = [
    FfiTaskLane::InProgress,
    FfiTaskLane::Todo,
    FfiTaskLane::Backlog,
    FfiTaskLane::Done,
];

/// Orbit projects carry no favicon, so a row shows a lettered tile in one of this many colours.
const PROJECT_TILE_COLORS: u32 = 8;

/// The Done lane loads this many tasks at a time, newest first.
const DONE_PAGE_LIMIT: u32 = 50;

/// A refresh re-reads at most this many Done pages ([`OrbitCore::phone_tasks_through_done`]).
const MAX_DONE_PAGES: usize = 40;

/// The version of the cache envelope [`encode_phone_tasks_cache`] writes. A blob of any other
/// version is discarded.
const PHONE_TASKS_CACHE_VERSION: u32 = 1;

/// Hub's totals for every lane, before lane selection and pagination (`meta.lane_counts`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record, Serialize, Deserialize)]
pub struct FfiTaskLaneCounts {
    pub backlog: u64,
    pub todo: u64,
    pub in_progress: u64,
    pub done: u64,
}

impl From<TaskLaneCounts> for FfiTaskLaneCounts {
    fn from(counts: TaskLaneCounts) -> Self {
        Self {
            backlog: counts.backlog,
            todo: counts.todo,
            in_progress: counts.in_progress,
            done: counts.done,
        }
    }
}

impl FfiTaskLaneCounts {
    fn lane(self, lane: FfiTaskLane) -> u64 {
        match lane {
            FfiTaskLane::Backlog => self.backlog,
            FfiTaskLane::Todo => self.todo,
            FfiTaskLane::InProgress => self.in_progress,
            FfiTaskLane::Done => self.done,
        }
    }
}

/// Every task this device may read, as [`OrbitCore::phone_tasks`] read it.
#[derive(Clone, Debug, PartialEq, uniffi::Record, Serialize, Deserialize)]
pub struct FfiPhoneTasks {
    /// Every open task, then the Done tasks loaded so far, in Orbit's order.
    pub tasks: Vec<FfiTaskSummary>,
    /// How long each running task has worked, from its recorded start. A running task without
    /// one has no entry.
    pub running_durations_ms: HashMap<i64, f64>,
    /// Hub's totals for every lane. `None` when the Hub sent none.
    #[serde(default)]
    pub lane_counts: Option<FfiTaskLaneCounts>,
    /// Where the next page of older Done tasks starts; `None` when every Done task is loaded.
    #[serde(default)]
    pub done_next_cursor: Option<String>,
}

/// One page of older Done tasks, as [`OrbitCore::phone_tasks_more_done`] read it.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct FfiPhoneDonePage {
    pub tasks: Vec<FfiTaskSummary>,
    /// Where the page after this one starts; `None` when this was the last.
    pub next_cursor: Option<String>,
    /// Hub's totals as of this page. `None` when the Hub sent none.
    pub lane_counts: Option<FfiTaskLaneCounts>,
}

/// The status dot on a row's project tile (`taskDotState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiTaskDot {
    /// Grey: needs an answer, or has not started (backlog, to do, cancelled).
    Waiting,
    /// Red: failed, or blocked while it runs.
    Failed,
    /// Blue: runs.
    Working,
    /// Green: done.
    Done,
}

/// One lane in the lane menu, with how many tasks in it match the search.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiPhoneTaskLane {
    pub id: FfiTaskLane,
    pub label: String,
    pub count: u32,
    pub selected: bool,
}

/// One row of the Tasks tab (`TaskRow`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiPhoneTaskRow {
    pub id: i64,
    pub title: String,
    pub status: FfiTaskStatus,
    pub status_text: String,
    pub dot: FfiTaskDot,
    /// Work in progress drops the title to regular weight, like a working thread.
    pub recede: bool,
    /// The project tile's letter and colour (an index into mobile's eight `PROJECT_COLORS`).
    pub tile_letter: String,
    pub tile_color_index: u8,
    /// `conn · #482 · 1/4 · 12m · nick-mini`: project, number, subtasks, time and machine.
    pub detail: String,
    pub pull_request: Option<FfiTaskPullRequest>,
    pub accessibility_label: String,
    pub instance_id: Option<i64>,
    pub needs_attention: bool,
    pub attention: Option<FfiTaskAttention>,
    pub todo_readiness: Option<FfiTaskTodoReadiness>,
    pub start_waiting: Option<FfiTaskStartWaiting>,
    pub hub: Option<FfiHubTaskState>,
    pub environment: FfiTaskEnvironmentState,
}

/// What the Tasks tab shows for one lane and search.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiPhoneTasksView {
    /// The lane menu, in phone order.
    pub lanes: Vec<FfiPhoneTaskLane>,
    /// The rows of the selected lane that match the search.
    pub rows: Vec<FfiPhoneTaskRow>,
    /// The line under the title: `In progress · 3`.
    pub subtitle: String,
    /// What the list says when the lane has no rows; `None` when it has some.
    pub empty_text: Option<String>,
}

/// A title and a line that explain why the tasks cannot be read (`tasksErrorText`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiPhoneNotice {
    pub title: String,
    pub detail: String,
}

#[uniffi::export]
impl OrbitCore {
    /// Every task this device may read, plus each running task's timer (`useOrbitTaskList`).
    /// Done holds its newest page.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] when the list cannot be read. A running task whose detail
    /// cannot be read only loses its timer.
    pub async fn phone_tasks(&self) -> Result<FfiPhoneTasks, FfiError> {
        self.read_phone_tasks(None).await
    }

    /// [`Self::phone_tasks`], with Done read page by page down to `oldest_done_id`, the oldest
    /// Done task on screen. A refresh after Load more calls it, so a task that ended inside the
    /// loaded range shows and the Done cursor points past what was re-read, never at a page read
    /// before.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] when a page cannot be read.
    pub async fn phone_tasks_through_done(
        &self,
        oldest_done_id: i64,
    ) -> Result<FfiPhoneTasks, FfiError> {
        self.read_phone_tasks(Some(oldest_done_id)).await
    }

    /// The page of older Done tasks that starts at `cursor` (a [`FfiPhoneTasks::done_next_cursor`]
    /// or [`FfiPhoneDonePage::next_cursor`]). Add it with [`phone_tasks_append_done`].
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] when the page cannot be read.
    pub async fn phone_tasks_more_done(
        &self,
        cursor: String,
    ) -> Result<FfiPhoneDonePage, FfiError> {
        let client = self.tasks_client();
        self.spawn_on_rt(async move {
            let query = TasksListQuery {
                view: Some("summary".to_owned()),
                lane: Some("done".to_owned()),
                limit: Some(DONE_PAGE_LIMIT),
                cursor: Some(cursor),
                ..TasksListQuery::default()
            };
            let mut page = client.list_pages(&query, 1).await.map_err(FfiError::from)?;
            client.hydrate_workspaces(&mut page.tasks).await;
            Ok(FfiPhoneDonePage {
                tasks: page.tasks.iter().map(FfiTaskSummary::from).collect(),
                next_cursor: page.next_cursor,
                lane_counts: page.lane_counts.map(FfiTaskLaneCounts::from),
            })
        })
        .await
    }
}

impl OrbitCore {
    async fn read_phone_tasks(
        &self,
        oldest_done_id: Option<i64>,
    ) -> Result<FfiPhoneTasks, FfiError> {
        let client = self.tasks_client();
        self.spawn_on_rt(async move {
            let query = |lane: &str, limit, cursor| TasksListQuery {
                view: Some("summary".to_owned()),
                lane: Some(lane.to_owned()),
                limit: Some(limit),
                cursor,
                ..TasksListQuery::default()
            };
            let open = query("open", 200, None);
            let done = async {
                let mut done = client
                    .list_pages(&query("done", DONE_PAGE_LIMIT, None), 1)
                    .await?;
                let Some(oldest) = oldest_done_id else {
                    return Ok(done);
                };
                // Hub pages Done newest (highest id) first, so the range is covered once a page
                // reaches `oldest`.
                let mut seen = HashSet::new();
                for _ in 1..MAX_DONE_PAGES {
                    if done.tasks.iter().any(|task| task.id <= oldest) {
                        break;
                    }
                    let Some(cursor) = done.next_cursor.clone() else {
                        break;
                    };
                    if !seen.insert(cursor.clone()) {
                        break;
                    }
                    let page = client
                        .list_pages(&query("done", DONE_PAGE_LIMIT, Some(cursor)), 1)
                        .await?;
                    done.tasks.extend(page.tasks);
                    done.skipped += page.skipped;
                    done.next_cursor = page.next_cursor;
                }
                Ok(done)
            };
            let (mut open, done) = tokio::try_join!(client.list_pages(&open, usize::MAX), done)
                .map_err(FfiError::from)?;
            // A task can finish between these two reads. Prefer its ended state.
            let ended: HashSet<_> = done.tasks.iter().map(|task| task.id).collect();
            open.tasks.retain(|task| !ended.contains(&task.id));
            open.tasks.extend(done.tasks);
            client.hydrate_workspaces(&mut open.tasks).await;

            // Keep the existing UniFFI duration map. Only a recorded start establishes elapsed time.
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |time| {
                    i64::try_from(time.as_millis()).unwrap_or(i64::MAX)
                });
            let running_durations_ms = open
                .tasks
                .iter()
                .filter(|task| task.lane() == TaskLane::InProgress)
                .filter_map(|task| {
                    Some((
                        task.id,
                        running_elapsed_ms(task.started_at.as_deref(), now_ms)?,
                    ))
                })
                .collect();
            Ok(FfiPhoneTasks {
                tasks: open.tasks.iter().map(FfiTaskSummary::from).collect(),
                running_durations_ms,
                lane_counts: open
                    .lane_counts
                    .or(done.lane_counts)
                    .map(FfiTaskLaneCounts::from),
                done_next_cursor: done.next_cursor,
            })
        })
        .await
    }
}

/// `list` with the Done tasks of `page` added after the ones it has, and its Done cursor moved to
/// the page's. A task already Done in `list` is not added twice. An open task the page shows as
/// Done finished since `list` was read, so its ended state replaces it.
#[uniffi::export]
pub fn phone_tasks_append_done(list: FfiPhoneTasks, page: FfiPhoneDonePage) -> FfiPhoneTasks {
    let FfiPhoneTasks {
        mut tasks,
        mut running_durations_ms,
        lane_counts,
        ..
    } = list;
    let paged: HashSet<i64> = page.tasks.iter().map(|task| task.id).collect();
    tasks.retain(|task| task.lane == FfiTaskLane::Done || !paged.contains(&task.id));
    running_durations_ms.retain(|id, _| !paged.contains(id));
    let mut known: HashSet<i64> = tasks.iter().map(|task| task.id).collect();
    tasks.extend(
        page.tasks
            .into_iter()
            .filter(|task| task.lane == FfiTaskLane::Done && known.insert(task.id)),
    );
    FfiPhoneTasks {
        tasks,
        running_durations_ms,
        lane_counts: page.lane_counts.or(lane_counts),
        done_next_cursor: page.next_cursor,
    }
}

/// The versioned envelope of a cached [`FfiPhoneTasks`].
#[derive(Serialize)]
struct CacheEnvelopeOut<'a> {
    version: u32,
    scope: &'a str,
    list: &'a FfiPhoneTasks,
}

#[derive(Deserialize)]
struct CacheEnvelopeIn {
    version: u32,
    scope: String,
    list: FfiPhoneTasks,
}

/// `list` as a cache blob for `scope`, an opaque key for the Gateway and bound profile the list
/// was read for. The blob holds only the list: no credentials.
#[uniffi::export]
pub fn encode_phone_tasks_cache(list: FfiPhoneTasks, scope: String) -> Vec<u8> {
    serde_json::to_vec(&CacheEnvelopeOut {
        version: PHONE_TASKS_CACHE_VERSION,
        scope: &scope,
        list: &list,
    })
    .unwrap_or_default()
}

/// The list in a blob [`encode_phone_tasks_cache`] wrote for `scope`. `None` when the blob is
/// corrupt, of another cache version, or for another scope.
#[uniffi::export]
pub fn decode_phone_tasks_cache(data: Vec<u8>, scope: String) -> Option<FfiPhoneTasks> {
    let envelope: CacheEnvelopeIn = serde_json::from_slice(&data).ok()?;
    (envelope.version == PHONE_TASKS_CACHE_VERSION && envelope.scope == scope)
        .then_some(envelope.list)
}

/// The scope a blob [`encode_phone_tasks_cache`] wrote names, so the one saved list can be drawn
/// before Orbit answers and compared with the binding it then names. `None` when the blob is
/// corrupt or of another cache version.
#[uniffi::export]
pub fn phone_tasks_cache_scope(data: Vec<u8>) -> Option<String> {
    let envelope: CacheEnvelopeIn = serde_json::from_slice(&data).ok()?;
    (envelope.version == PHONE_TASKS_CACHE_VERSION).then_some(envelope.scope)
}

fn running_elapsed_ms(started_at: Option<&str>, now_ms: i64) -> Option<f64> {
    let start = parse_date_ms(started_at?)?;
    Some(now_ms.saturating_sub(start).max(0) as f64)
}

/// The Tasks tab for `lane` and `query` at `now_ms` (Unix milliseconds, for the row times).
#[uniffi::export]
pub fn phone_tasks_view(
    list: FfiPhoneTasks,
    lane: FfiTaskLane,
    query: String,
    now_ms: i64,
) -> FfiPhoneTasksView {
    let matching: Vec<&FfiTaskSummary> = list
        .tasks
        .iter()
        .filter(|task| matches_query(task, &query))
        .collect();
    // Hub's totals count every task, also the Done tasks not loaded yet. Any typed search, even
    // `#` or a space that still matches every loaded row, can only count the rows it matched.
    let totals = list.lane_counts.filter(|_| query.is_empty());
    let lanes: Vec<FfiPhoneTaskLane> = PHONE_LANES
        .iter()
        .map(|&id| FfiPhoneTaskLane {
            id,
            label: lane_label(id).to_owned(),
            count: totals.map_or_else(
                || count(matching.iter().filter(|task| task.lane == id).count()),
                |totals| u32::try_from(totals.lane(id)).unwrap_or(u32::MAX),
            ),
            selected: id == lane,
        })
        .collect();
    let rows: Vec<FfiPhoneTaskRow> = matching
        .iter()
        .filter(|task| task.lane == lane)
        .map(|task| {
            let duration_ms = list.running_durations_ms.get(&task.id).copied();
            task_row(task, duration_ms, now_ms)
        })
        .collect();
    let lane_count = lanes
        .iter()
        .find(|item| item.id == lane)
        .map_or(0, |item| item.count);
    let subtitle = format!("{} · {}", lane_label(lane), lane_count);
    let empty_text = rows.is_empty().then(|| {
        if query.is_empty() {
            "Nothing here"
        } else {
            "No matching tasks"
        }
        .to_owned()
    });
    FfiPhoneTasksView {
        lanes,
        rows,
        subtitle,
        empty_text,
    }
}

/// Why the tasks cannot be read, in mobile's words.
#[uniffi::export]
pub fn phone_tasks_error_text(reason: FfiOrbitErrorReason) -> FfiPhoneNotice {
    let (title, detail) = match reason {
        FfiOrbitErrorReason::NotANode => (
            "This device is not an Orbit Node",
            "Orbit reads tasks only for devices on its network.",
        ),
        FfiOrbitErrorReason::AccessRequired => (
            "No access to Orbit",
            "This device has no access to the Node that serves tasks.",
        ),
        FfiOrbitErrorReason::ExtensionDisabled => (
            "Tasks are turned off in Orbit",
            "Turn on the Tasks extension in Orbit to see tasks here.",
        ),
        FfiOrbitErrorReason::NotFound => ("Task not found", "Orbit has no task with this number."),
        FfiOrbitErrorReason::Unreachable
        | FfiOrbitErrorReason::InvalidResponse
        | FfiOrbitErrorReason::VersionConflict
        | FfiOrbitErrorReason::Unsupported
        | FfiOrbitErrorReason::Gateway => (
            "Tasks are unavailable",
            "The Orbit Gateway did not answer. Pull to try again.",
        ),
    };
    FfiPhoneNotice {
        title: title.to_owned(),
        detail: detail.to_owned(),
    }
}

fn lane_label(lane: FfiTaskLane) -> &'static str {
    TaskLane::from(lane).label()
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// What a search looks for: trimmed, lower-cased, without a leading `#`. Empty when not searching.
fn search_needle(query: &str) -> String {
    let lowered = query.trim().to_lowercase();
    lowered.strip_prefix('#').unwrap_or(&lowered).to_owned()
}

/// Title, `#482` or `482`, project (name or slug), machine or workspace (`taskMatchesQuery`).
fn matches_query(task: &FfiTaskSummary, query: &str) -> bool {
    let needle = search_needle(query);
    if needle.is_empty() {
        return true;
    }
    let needle = needle.as_str();
    let workspace = task.workspace.as_ref();
    [
        task.title.as_str(),
        &task.id.to_string(),
        task.project.name.as_str(),
        task.project.slug.as_str(),
        workspace.and_then(|w| w.node_name.as_deref()).unwrap_or(""),
        workspace.map_or("", |w| w.name.as_str()),
    ]
    .iter()
    .any(|value| value.to_lowercase().contains(needle))
}

fn attention_kind(task: &FfiTaskSummary) -> Option<FfiAttentionKind> {
    task.attention.as_ref().map(|attention| attention.kind)
}

/// Attention that needs the user, unlike an observation.
fn has_blocking_attention(task: &FfiTaskSummary) -> bool {
    match attention_kind(task) {
        Some(kind) => kind != FfiAttentionKind::Observation,
        None => task.needs_attention,
    }
}

/// Grey while it needs an answer, red when blocked or failed, blue while it runs, green when
/// done; anything else (backlog, to do, cancelled) is grey (`taskDotState`).
fn task_dot(task: &FfiTaskSummary) -> FfiTaskDot {
    if attention_kind(task) == Some(FfiAttentionKind::Question) {
        return FfiTaskDot::Waiting;
    }
    if task.status == FfiTaskStatus::Failed {
        return FfiTaskDot::Failed;
    }
    let in_progress = task.lane == FfiTaskLane::InProgress;
    if in_progress && has_blocking_attention(task) {
        return FfiTaskDot::Failed;
    }
    if in_progress {
        return FfiTaskDot::Working;
    }
    if task.status == FfiTaskStatus::Completed {
        FfiTaskDot::Done
    } else {
        FfiTaskDot::Waiting
    }
}

/// The status the row's accessibility label names (`taskStatusRow(task).label`).
fn status_label(task: &FfiTaskSummary) -> &str {
    if attention_kind(task) == Some(FfiAttentionKind::Question) {
        return "Needs answer";
    }
    if has_blocking_attention(task) && task.status != FfiTaskStatus::Completed {
        return "Blocked";
    }
    &task.status_text
}

#[uniffi::export]
pub fn task_receipt_row(task: FfiTaskSummary, now_ms: i64) -> FfiPhoneTaskRow {
    task_row(&task, None, now_ms)
}

fn task_row(task: &FfiTaskSummary, duration_ms: Option<f64>, now_ms: i64) -> FfiPhoneTaskRow {
    let dot = task_dot(task);
    let counts = task.subtask_counts;
    let time = match duration_ms {
        Some(ms) if task.lane == FfiTaskLane::InProgress => working_duration_label(ms),
        None if task.lane == FfiTaskLane::InProgress => String::new(),
        _ => compact_elapsed(
            task.last_activity_at.as_deref().unwrap_or(&task.updated_at),
            now_ms,
        ),
    };
    let node = task
        .workspace
        .as_ref()
        .and_then(|w| w.node_name.clone())
        .unwrap_or_default();
    let detail = join_present(
        [
            task.project.name.to_lowercase(),
            format!("#{}", task.id),
            if counts.total > 0 {
                format!("{}/{}", counts.completed, counts.total)
            } else {
                String::new()
            },
            time,
            node,
        ],
        " · ",
    );
    let accessibility_label = join_present(
        [
            task.title.clone(),
            status_label(task).to_owned(),
            format!("#{}", task.id),
            detail.clone(),
            task.pull_request
                .as_ref()
                .map(|pr| format!("Pull request {}", pr.number))
                .unwrap_or_default(),
        ],
        ", ",
    );
    let (tile_letter, tile_color_index) = project_tile(&task.project.name);
    FfiPhoneTaskRow {
        id: task.id,
        title: task.title.clone(),
        status: task.status,
        status_text: task.status_text.clone(),
        dot,
        recede: dot == FfiTaskDot::Working,
        tile_letter,
        tile_color_index,
        detail,
        pull_request: task.pull_request.clone(),
        accessibility_label,
        instance_id: task.instance_id,
        needs_attention: task.needs_attention,
        attention: task.attention.clone(),
        todo_readiness: task.todo_readiness.clone(),
        start_waiting: task.start_waiting.clone(),
        hub: task.hub.clone(),
        environment: task.environment.clone(),
    }
}

/// JavaScript's `[...].filter(Boolean).join(separator)`.
fn join_present<const N: usize>(parts: [String; N], separator: &str) -> String {
    parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(separator)
}

/// The tile's letter and colour: the first letter upper-cased, and the sum of the name's
/// characters (their first UTF-16 unit, as `charCodeAt(0)`) picks the colour (`ProjectTile`).
fn project_tile(name: &str) -> (String, u8) {
    let hash: u32 = name
        .chars()
        .map(|c| {
            let mut units = [0u16; 2];
            u32::from(c.encode_utf16(&mut units)[0])
        })
        .fold(0, u32::wrapping_add);
    let index = u8::try_from(hash % PROJECT_TILE_COLORS).unwrap_or(0);
    let letter = name
        .chars()
        .next()
        .map_or_else(|| "?".to_owned(), |c| c.to_uppercase().collect());
    (letter, index)
}

/// `<1m`, `23m`, `2h`, `3d` since `timestamp` (`relativeTime` in `lib/time.ts`).
fn compact_elapsed(timestamp: &str, now_ms: i64) -> String {
    let Some(at_ms) = parse_date_ms(timestamp) else {
        return "<1m".to_owned();
    };
    let seconds = (now_ms - at_ms).max(0) / 1000;
    if seconds < 60 {
        return "<1m".to_owned();
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours}h");
    }
    format!("{}d", hours / 24)
}

/// `42s`, `12m`, `1h 5m` (`formatWorkingDurationLabel` in `client-runtime`).
fn working_duration_label(elapsed_ms: f64) -> String {
    // `as` saturates, so a negative value or NaN becomes 0 like the JavaScript guard.
    let seconds = if elapsed_ms.is_finite() {
        (elapsed_ms / 1000.0).floor() as u64
    } else {
        0
    };
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    format!("{}h {}m", minutes / 60, minutes % 60)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use conn_orbit::fixtures::{FixtureScenario, FixtureTransport};

    use super::*;
    use crate::orbit::{
        FfiSubtaskCounts, FfiTaskAttention, FfiTaskEnvironmentState, FfiTaskProject,
        FfiTaskWorkspace,
    };

    /// 2026-11-23T12:00:00Z.
    const NOW_MS: i64 = 1_795_435_200_000;

    fn task(id: i64, status: FfiTaskStatus, lane: FfiTaskLane) -> FfiTaskSummary {
        FfiTaskSummary {
            id,
            title: format!("Task {id}"),
            status,
            status_text: "In progress".to_owned(),
            lane,
            label: None,
            label_tone: None,
            card_detail: String::new(),
            instance_id: None,
            needs_attention: false,
            attention: None,
            todo_readiness: None,
            start_waiting: None,
            start_requested_at: None,
            hub: None,
            project: FfiTaskProject {
                id: 1,
                slug: "conn-app".to_owned(),
                name: "Conn".to_owned(),
                code: None,
            },
            workspace: None,
            environment: FfiTaskEnvironmentState::NotStarted,
            pull_request: None,
            subtask_counts: FfiSubtaskCounts {
                total: 0,
                todo: 0,
                running: 0,
                completed: 0,
                failed: 0,
                cancelled: 0,
            },
            created_at: "2026-11-23T10:00:00Z".to_owned(),
            updated_at: "2026-11-23T11:00:00Z".to_owned(),
            last_activity_at: None,
        }
    }

    fn with_attention(mut task: FfiTaskSummary, kind: FfiAttentionKind) -> FfiTaskSummary {
        task.needs_attention = true;
        task.attention = Some(FfiTaskAttention {
            kind,
            question: None,
            reason: None,
            message: None,
            since: None,
        });
        task
    }

    #[test]
    fn dot_and_status_follow_mobile_task_dot_state() {
        use FfiTaskLane::{Backlog, Done, InProgress, Todo};
        use FfiTaskStatus::{Backlog as BacklogStatus, Cancelled, Completed, Failed, Running};

        let cases = [
            (task(1, Running, InProgress), FfiTaskDot::Working),
            (task(2, Completed, Done), FfiTaskDot::Done),
            (task(3, Failed, Done), FfiTaskDot::Failed),
            (task(4, Cancelled, Done), FfiTaskDot::Waiting),
            (task(5, BacklogStatus, Backlog), FfiTaskDot::Waiting),
            (
                with_attention(task(6, Running, InProgress), FfiAttentionKind::Question),
                FfiTaskDot::Waiting,
            ),
            (
                with_attention(task(7, Running, InProgress), FfiAttentionKind::Failure),
                FfiTaskDot::Failed,
            ),
            (
                with_attention(task(8, Running, InProgress), FfiAttentionKind::Observation),
                FfiTaskDot::Working,
            ),
            (
                with_attention(
                    task(9, FfiTaskStatus::Todo, Todo),
                    FfiAttentionKind::Failure,
                ),
                FfiTaskDot::Waiting,
            ),
        ];
        for (task, dot) in &cases {
            assert_eq!(task_dot(task), *dot, "dot for task {}", task.id);
        }

        let question = with_attention(task(10, Running, InProgress), FfiAttentionKind::Question);
        assert_eq!(
            status_label(&question),
            "Needs answer",
            "a question needs an answer"
        );
        let blocked = with_attention(task(11, Running, InProgress), FfiAttentionKind::Direction);
        assert_eq!(
            status_label(&blocked),
            "Blocked",
            "direction attention blocks"
        );
        let mut done = with_attention(task(12, Completed, Done), FfiAttentionKind::Failure);
        done.status_text = "Done".to_owned();
        assert_eq!(
            status_label(&done),
            "Done",
            "a completed task is done, whatever its attention"
        );
    }

    #[test]
    fn row_detail_names_project_number_subtasks_time_and_machine() {
        let mut running = task(482, FfiTaskStatus::Running, FfiTaskLane::InProgress);
        running.subtask_counts.total = 4;
        running.subtask_counts.completed = 1;
        running.workspace = Some(FfiTaskWorkspace {
            instance_id: 7,
            name: "conn-482".to_owned(),
            status: "running".to_owned(),
            power_state: None,
            node_id: Some(3),
            node_name: Some("nick-mini".to_owned()),
            branch: None,
            conn_environment_id: None,
        });
        running.pull_request = Some(FfiTaskPullRequest {
            number: 1931,
            url: "https://github.com/example/conn/pull/1931".to_owned(),
            state: None,
        });

        let row = task_row(&running, Some(3_900_000.0), NOW_MS);
        assert_eq!(
            row.detail, "conn · #482 · 1/4 · 1h 5m · nick-mini",
            "running row"
        );
        assert!(row.recede, "a working row drops to regular weight");
        assert_eq!(
            row.accessibility_label,
            "Task 482, In progress, #482, conn · #482 · 1/4 · 1h 5m · nick-mini, Pull request 1931",
            "accessibility label"
        );

        let no_timer = task_row(&running, None, NOW_MS);
        assert_eq!(
            no_timer.detail, "conn · #482 · 1/4 · nick-mini",
            "without a start the running row has no time"
        );

        let mut idle = task(9, FfiTaskStatus::Todo, FfiTaskLane::Todo);
        idle.last_activity_at = Some("2026-11-23T11:59:30.000Z".to_owned());
        let row = task_row(&idle, Some(60_000.0), NOW_MS);
        assert_eq!(
            row.detail, "conn · #9 · <1m",
            "no subtasks, no machine, no timer"
        );
        assert!(!row.recede, "an idle row keeps medium weight");
    }

    #[test]
    fn times_match_mobile_formatters() {
        let start = "2026-11-23T11:22:00Z";
        let now = parse_date_ms("2026-11-23T12:00:00Z").expect("timestamp");
        assert_eq!(running_elapsed_ms(Some(start), now), Some(2_280_000.0));
        assert_eq!(running_elapsed_ms(None, now), None);
        assert_eq!(running_elapsed_ms(Some("invalid"), now), None);
        assert_eq!(compact_elapsed("not a date", NOW_MS), "<1m", "unparseable");
        assert_eq!(
            compact_elapsed("2026-11-23T12:30:00Z", NOW_MS),
            "<1m",
            "future"
        );
        assert_eq!(
            compact_elapsed("2026-11-23T11:37:00Z", NOW_MS),
            "23m",
            "minutes"
        );
        assert_eq!(
            compact_elapsed("2026-11-23T09:59:00Z", NOW_MS),
            "2h",
            "hours"
        );
        assert_eq!(
            compact_elapsed("2026-11-20T12:00:00Z", NOW_MS),
            "3d",
            "days"
        );
        assert_eq!(working_duration_label(42_999.0), "42s", "seconds");
        assert_eq!(working_duration_label(720_000.0), "12m", "minutes");
        assert_eq!(working_duration_label(3_900_000.0), "1h 5m", "hours");
        assert_eq!(working_duration_label(f64::NAN), "0s", "not a number");
        assert_eq!(working_duration_label(-5.0), "0s", "negative");
    }

    #[test]
    fn project_tile_matches_mobile_hash() {
        // "Conn" = 67 + 111 + 110 + 110 = 398, 398 % 8 = 6.
        assert_eq!(project_tile("Conn"), ("C".to_owned(), 6), "Conn tile");
        // "orbit" = 111 + 114 + 98 + 105 + 116 = 544, 544 % 8 = 0.
        assert_eq!(project_tile("orbit"), ("O".to_owned(), 0), "orbit tile");
        assert_eq!(project_tile(""), ("?".to_owned(), 0), "empty name");
    }

    #[test]
    fn view_shows_one_lane_in_phone_order_with_search_counts() {
        let mut list = FfiPhoneTasks {
            tasks: vec![
                task(1, FfiTaskStatus::Running, FfiTaskLane::InProgress),
                task(2, FfiTaskStatus::Todo, FfiTaskLane::Todo),
                task(3, FfiTaskStatus::Completed, FfiTaskLane::Done),
                task(4, FfiTaskStatus::Running, FfiTaskLane::InProgress),
            ],
            running_durations_ms: HashMap::from([(1, 30_000.0)]),
            lane_counts: None,
            done_next_cursor: None,
        };
        list.tasks[3].project.slug = "orbit-core".to_owned();

        let view = phone_tasks_view(list.clone(), FfiTaskLane::InProgress, String::new(), NOW_MS);
        let lanes: Vec<_> = view
            .lanes
            .iter()
            .map(|l| (l.id, l.label.as_str(), l.count, l.selected))
            .collect();
        assert_eq!(
            lanes,
            vec![
                (FfiTaskLane::InProgress, "In progress", 2, true),
                (FfiTaskLane::Todo, "To do", 1, false),
                (FfiTaskLane::Backlog, "Backlog", 0, false),
                (FfiTaskLane::Done, "Done", 1, false),
            ],
            "In progress first, then to do, backlog and done"
        );
        assert_eq!(view.subtitle, "In progress · 2", "subtitle");
        assert_eq!(view.rows[0].detail, "conn · #1 · 30s", "the running timer");
        assert_eq!(view.empty_text, None, "rows to show");

        let searched = phone_tasks_view(
            list.clone(),
            FfiTaskLane::InProgress,
            " #4 ".to_owned(),
            NOW_MS,
        );
        assert_eq!(searched.rows.len(), 1, "number search");
        let by_slug = phone_tasks_view(
            list.clone(),
            FfiTaskLane::InProgress,
            "ORBIT-".to_owned(),
            NOW_MS,
        );
        assert_eq!(by_slug.rows.first().map(|r| r.id), Some(4), "slug search");

        let empty = phone_tasks_view(list.clone(), FfiTaskLane::Backlog, String::new(), NOW_MS);
        assert_eq!(
            empty.empty_text.as_deref(),
            Some("Nothing here"),
            "empty lane"
        );
        let no_match = phone_tasks_view(list, FfiTaskLane::Done, "zzz".to_owned(), NOW_MS);
        assert_eq!(
            no_match.empty_text.as_deref(),
            Some("No matching tasks"),
            "no match"
        );
        assert_eq!(
            no_match.subtitle, "Done · 0",
            "subtitle counts the rows shown"
        );
    }

    fn lane_counts(view: &FfiPhoneTasksView) -> Vec<(FfiTaskLane, u32)> {
        view.lanes
            .iter()
            .map(|lane| (lane.id, lane.count))
            .collect()
    }

    #[test]
    fn hub_lane_totals_count_unless_searching() {
        let list = FfiPhoneTasks {
            tasks: vec![
                task(1, FfiTaskStatus::Running, FfiTaskLane::InProgress),
                task(2, FfiTaskStatus::Todo, FfiTaskLane::Todo),
                task(3, FfiTaskStatus::Completed, FfiTaskLane::Done),
            ],
            running_durations_ms: HashMap::new(),
            lane_counts: Some(FfiTaskLaneCounts {
                backlog: 4,
                todo: 1,
                in_progress: 1,
                done: 120,
            }),
            done_next_cursor: Some("older".to_owned()),
        };

        let unfiltered = phone_tasks_view(list.clone(), FfiTaskLane::Done, String::new(), NOW_MS);
        assert_eq!(
            lane_counts(&unfiltered),
            vec![
                (FfiTaskLane::InProgress, 1),
                (FfiTaskLane::Todo, 1),
                (FfiTaskLane::Backlog, 4),
                (FfiTaskLane::Done, 120),
            ],
            "Hub's totals, also for Done tasks not loaded yet"
        );
        assert_eq!(
            unfiltered.subtitle, "Done · 120",
            "subtitle names the total"
        );
        assert_eq!(unfiltered.rows.len(), 1, "only loaded rows draw");

        let searched =
            phone_tasks_view(list.clone(), FfiTaskLane::Done, "task 3".to_owned(), NOW_MS);
        assert_eq!(
            lane_counts(&searched),
            vec![
                (FfiTaskLane::InProgress, 0),
                (FfiTaskLane::Todo, 0),
                (FfiTaskLane::Backlog, 0),
                (FfiTaskLane::Done, 1),
            ],
            "a search counts the rows it matched"
        );
        assert_eq!(searched.subtitle, "Done · 1", "searched subtitle");

        // A number search starts with `#`, and a space is typed too: both still match every
        // loaded row, yet only the loaded rows can be counted.
        for typed in ["#", "  "] {
            let started =
                phone_tasks_view(list.clone(), FfiTaskLane::Done, typed.to_owned(), NOW_MS);
            assert_eq!(
                started.rows.len(),
                1,
                "{typed:?} matches every loaded Done row"
            );
            assert_eq!(
                lane_counts(&started),
                vec![
                    (FfiTaskLane::InProgress, 1),
                    (FfiTaskLane::Todo, 1),
                    (FfiTaskLane::Backlog, 0),
                    (FfiTaskLane::Done, 1),
                ],
                "{typed:?} counts loaded rows, not Hub's totals"
            );
            assert_eq!(started.subtitle, "Done · 1", "{typed:?} subtitle");
        }

        let without = FfiPhoneTasks {
            lane_counts: None,
            ..list
        };
        let fallback = phone_tasks_view(without, FfiTaskLane::Done, String::new(), NOW_MS);
        assert_eq!(
            lane_counts(&fallback),
            vec![
                (FfiTaskLane::InProgress, 1),
                (FfiTaskLane::Todo, 1),
                (FfiTaskLane::Backlog, 0),
                (FfiTaskLane::Done, 1),
            ],
            "without Hub totals the loaded rows count"
        );
    }

    #[test]
    fn more_done_pages_append_once_and_advance_the_cursor() {
        let list = FfiPhoneTasks {
            tasks: vec![
                task(5, FfiTaskStatus::Running, FfiTaskLane::InProgress),
                task(4, FfiTaskStatus::Completed, FfiTaskLane::Done),
            ],
            running_durations_ms: HashMap::from([(5, 1_000.0)]),
            lane_counts: Some(FfiTaskLaneCounts {
                backlog: 0,
                todo: 0,
                in_progress: 1,
                done: 3,
            }),
            done_next_cursor: Some("page-2".to_owned()),
        };
        let page = FfiPhoneDonePage {
            tasks: vec![
                task(4, FfiTaskStatus::Completed, FfiTaskLane::Done),
                task(5, FfiTaskStatus::Completed, FfiTaskLane::Done),
                task(2, FfiTaskStatus::Failed, FfiTaskLane::Done),
            ],
            next_cursor: None,
            lane_counts: None,
        };
        let merged = phone_tasks_append_done(list, page);
        assert_eq!(
            merged
                .tasks
                .iter()
                .map(|task| (task.id, task.lane))
                .collect::<Vec<_>>(),
            vec![
                (4, FfiTaskLane::Done),
                (5, FfiTaskLane::Done),
                (2, FfiTaskLane::Done),
            ],
            "a loaded Done task is not repeated; a finished open task takes its ended state"
        );
        assert!(
            merged.running_durations_ms.is_empty(),
            "a finished task loses its timer"
        );
        assert_eq!(merged.done_next_cursor, None, "the last page ends paging");
        assert_eq!(
            merged.lane_counts.map(|counts| counts.done),
            Some(3),
            "a page without totals keeps the list's"
        );
    }

    #[test]
    fn refresh_after_load_more_rereads_done_down_to_the_oldest_row() {
        use crate::orbit::tests::MockGateway;
        use conn_orbit::gateway::GatewayResponse;
        use serde_json::json;
        use std::sync::Mutex;

        // Hub pages Done by descending id. Task 1 ended after the user loaded every Done page
        // (2 to 5), so a stale nil cursor would leave it unreachable.
        let cursors = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&cursors);
        let mock = MockGateway::new(move |req| {
            assert_eq!(req.path, "/tasks");
            let row = |id: i64| json!({"id":id,"title":"t","status":"completed","project":{"id":1,"slug":"demo","name":"Demo"},"created_at":"2020-01-01T00:00:00Z"});
            let (rows, next) = match req.query["lane"].as_str() {
                "open" => (vec![], None),
                "done" => {
                    let cursor = req.query.get("cursor").cloned();
                    seen.lock().unwrap().push(cursor.clone());
                    match cursor.as_deref() {
                        None => (vec![row(5), row(4), row(3)], Some("below-3")),
                        Some("below-3") => (vec![row(2), row(1)], Some("below-1")),
                        other => panic!("unexpected cursor {other:?}"),
                    }
                }
                other => panic!("unexpected lane {other}"),
            };
            Ok(GatewayResponse {
                status: 200,
                body: json!({"data":rows,"meta":{"next_cursor":next}}).to_string(),
            })
        });
        let orbit = OrbitCore::with_transport(mock).expect("OrbitCore");

        let list = futures::executor::block_on(orbit.phone_tasks_through_done(2)).expect("tasks");
        assert_eq!(
            list.tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
            [5, 4, 3, 2, 1],
            "the task that ended inside the loaded range shows"
        );
        assert_eq!(
            list.done_next_cursor.as_deref(),
            Some("below-1"),
            "the cursor is the fresh one past the re-read range"
        );
        assert_eq!(*cursors.lock().unwrap(), [None, Some("below-3".to_owned())]);

        cursors.lock().unwrap().clear();
        let shallow =
            futures::executor::block_on(orbit.phone_tasks_through_done(4)).expect("tasks");
        assert_eq!(shallow.done_next_cursor.as_deref(), Some("below-3"));
        assert_eq!(
            *cursors.lock().unwrap(),
            [None],
            "one page already reaches task 4"
        );
    }

    #[test]
    fn orbit_binding_names_the_hub_and_profile_of_one_me_read() {
        use conn_orbit::gateway::{
            BoxFuture, GatewayError, GatewayRequest, GatewayResponse, GatewayTransport,
        };
        use serde_json::json;

        /// Two Hubs behind one Gateway origin tell apart by their Fleet CA.
        struct Hub {
            fleet_ca: &'static str,
            profile: Option<i64>,
        }
        impl GatewayTransport for Hub {
            fn send(
                &self,
                req: GatewayRequest,
            ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
                assert_eq!(req.path, "/me");
                let profile = self.profile.map(|id| {
                    json!({"id": id, "name": "p", "settings_version": 1, "updated_at": "2026-12-01T00:00:00Z"})
                });
                let body = json!({"data": {"id": 3, "name": "iphone", "wireguard_ip": "10.44.0.9", "profile": profile}});
                Box::pin(async move {
                    Ok(GatewayResponse {
                        status: 200,
                        body: body.to_string(),
                    })
                })
            }

            fn hub_identity(&self) -> Option<String> {
                Some(format!("https://gateway.orbit#fleet-ca={}", self.fleet_ca))
            }
        }

        let read = |fleet_ca, profile| {
            let orbit =
                OrbitCore::with_transport(Arc::new(Hub { fleet_ca, profile })).expect("OrbitCore");
            futures::executor::block_on(orbit.orbit_binding()).expect("binding")
        };
        let first = read("aa", Some(42));
        let second = read("bb", Some(42));
        assert_eq!(first.profile_id, Some(42));
        assert_eq!(
            second.profile_id,
            Some(42),
            "the same profile id on both Hubs"
        );
        assert_ne!(
            first.hub_identity, second.hub_identity,
            "the Hubs still differ"
        );
        assert_eq!(
            first.hub_identity.as_deref(),
            Some("https://gateway.orbit#fleet-ca=aa")
        );
        assert_eq!(read("aa", None).profile_id, None, "unbound");
    }

    #[test]
    fn more_done_reads_the_next_summary_page() {
        use crate::orbit::tests::MockGateway;
        use conn_orbit::gateway::GatewayResponse;
        use serde_json::json;

        let mock = MockGateway::new(|req| {
            assert_eq!(req.path, "/tasks");
            assert_eq!(req.query["view"], "summary");
            assert_eq!(req.query["lane"], "done");
            assert_eq!(req.query["limit"], "50");
            assert_eq!(req.query["cursor"], "page-2");
            let row = json!({"id":7,"title":"old","status":"completed","project":{"id":1,"slug":"demo","name":"Demo"},"created_at":"2020-01-01T00:00:00Z"});
            Ok(GatewayResponse {
                status: 200,
                body: json!({"data":[row],"meta":{"next_cursor":"page-3","lane_counts":{"backlog":0,"todo":0,"in_progress":0,"done":51}}}).to_string(),
            })
        });
        let orbit = OrbitCore::with_transport(mock).expect("OrbitCore");
        let page = futures::executor::block_on(orbit.phone_tasks_more_done("page-2".to_owned()))
            .expect("done page");
        assert_eq!(
            page.tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
            [7]
        );
        assert_eq!(page.next_cursor.as_deref(), Some("page-3"));
        assert_eq!(page.lane_counts.map(|counts| counts.done), Some(51));
    }

    #[test]
    fn cache_round_trips_and_rejects_corrupt_other_version_or_scope() {
        let mut running = task(1, FfiTaskStatus::Running, FfiTaskLane::InProgress);
        running.attention = Some(FfiTaskAttention {
            kind: FfiAttentionKind::Question,
            question: Some("Which?".to_owned()),
            reason: None,
            message: None,
            since: None,
        });
        let list = FfiPhoneTasks {
            tasks: vec![
                running,
                task(2, FfiTaskStatus::Completed, FfiTaskLane::Done),
            ],
            running_durations_ms: HashMap::from([(1, 61_000.0)]),
            lane_counts: Some(FfiTaskLaneCounts {
                backlog: 0,
                todo: 0,
                in_progress: 1,
                done: 70,
            }),
            done_next_cursor: Some("page-2".to_owned()),
        };
        let blob = encode_phone_tasks_cache(list.clone(), "gateway|42".to_owned());
        assert_eq!(
            decode_phone_tasks_cache(blob.clone(), "gateway|42".to_owned()),
            Some(list),
            "round trip"
        );
        assert_eq!(
            decode_phone_tasks_cache(blob.clone(), "gateway|43".to_owned()),
            None,
            "another profile's cache"
        );
        assert_eq!(
            decode_phone_tasks_cache(blob[..blob.len() / 2].to_vec(), "gateway|42".to_owned()),
            None,
            "truncated"
        );
        assert_eq!(
            decode_phone_tasks_cache(b"not json".to_vec(), "gateway|42".to_owned()),
            None,
            "corrupt"
        );
        let mut envelope: serde_json::Value = serde_json::from_slice(&blob).expect("json");
        envelope["version"] = serde_json::json!(PHONE_TASKS_CACHE_VERSION + 1);
        assert_eq!(
            decode_phone_tasks_cache(
                serde_json::to_vec(&envelope).expect("json"),
                "gateway|42".to_owned()
            ),
            None,
            "another cache version"
        );
        assert_eq!(
            phone_tasks_cache_scope(blob).as_deref(),
            Some("gateway|42"),
            "the scope a blob was written for"
        );
        assert_eq!(
            phone_tasks_cache_scope(b"not json".to_vec()),
            None,
            "corrupt"
        );
        assert_eq!(
            phone_tasks_cache_scope(serde_json::to_vec(&envelope).expect("json")),
            None,
            "another cache version names no scope"
        );
    }

    #[test]
    fn ignores_legacy_detail_metrics_and_propagates_gateway_errors() {
        let orbit =
            OrbitCore::with_transport(Arc::new(FixtureTransport::new(FixtureScenario::Default)))
                .expect("OrbitCore");
        let list = futures::executor::block_on(orbit.phone_tasks()).expect("phone_tasks");
        assert!(!list.tasks.is_empty(), "fixture tasks read");
        assert!(
            list.running_durations_ms.is_empty(),
            "legacy metrics and creation times do not establish a start"
        );

        let error =
            OrbitCore::with_transport(Arc::new(FixtureTransport::new(FixtureScenario::NotANode)))
                .expect("OrbitCore");
        let Err(FfiError::Orbit { reason, .. }) = futures::executor::block_on(error.phone_tasks())
        else {
            panic!("a device that is not a Node cannot read tasks");
        };
        assert_eq!(reason, FfiOrbitErrorReason::NotANode, "error reason");
        assert_eq!(
            phone_tasks_error_text(reason).title,
            "This device is not an Orbit Node",
            "error text"
        );
    }

    #[test]
    fn phone_follows_open_cursors_and_reads_done_once_without_details() {
        use crate::orbit::tests::MockGateway;
        use conn_orbit::gateway::{
            BoxFuture, GatewayError, GatewayRequest, GatewayResponse, GatewayTransport,
        };
        use serde_json::json;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Make both first pages yield before answering. A sequential reader would resume
        // with only one request started, without needing a wall-clock timeout.
        struct BoardGateway {
            mock: Arc<MockGateway>,
            first_pages: AtomicUsize,
        }
        impl GatewayTransport for BoardGateway {
            fn send(
                &self,
                req: GatewayRequest,
            ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
                Box::pin(async move {
                    if !req.query.contains_key("cursor") {
                        self.first_pages.fetch_add(1, Ordering::Relaxed);
                        tokio::task::yield_now().await;
                        assert_eq!(self.first_pages.load(Ordering::Relaxed), 2);
                    }
                    self.mock.send(req).await
                })
            }
        }

        let mock = MockGateway::new(move |req| {
            assert_eq!(req.path, "/tasks");
            assert_eq!(req.query["view"], "summary");
            let (id, status, next) = match (
                req.query["lane"].as_str(),
                req.query["limit"].as_str(),
                req.query.get("cursor").map(String::as_str),
            ) {
                ("open", "200", None) => (3, "running", Some("next")),
                ("open", "200", Some("next")) => (2, "running", None),
                ("done", "50", None) => (1, "completed", Some("not-requested")),
                other => panic!("unexpected board request {other:?}"),
            };
            let mut row = json!({"id":id,"title":"task","status":status,"project":{"id":1,"slug":"demo","name":"Demo"},"created_at":"2020-01-01T00:00:00Z"});
            if id != 2 {
                row["started_at"] = json!("9999-01-01T00:00:00Z");
            }
            Ok(GatewayResponse {
                status: 200,
                body: json!({"data":[row],"meta":{"next_cursor":next}}).to_string(),
            })
        });
        let gateway = BoardGateway {
            mock,
            first_pages: AtomicUsize::new(0),
        };
        let orbit = OrbitCore::with_transport(Arc::new(gateway)).expect("OrbitCore");
        let list = futures::executor::block_on(orbit.phone_tasks()).expect("phone tasks");
        assert_eq!(
            list.tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
            [3, 2, 1]
        );
        assert_eq!(list.running_durations_ms, HashMap::from([(3, 0.0)]));
        assert_eq!(
            list.done_next_cursor.as_deref(),
            Some("not-requested"),
            "the Done cursor waits for Load more"
        );
    }

    #[test]
    fn exposes_authoritative_hub_2e_facts_across_phone_list_rows_and_detail() {
        use crate::orbit::{
            FfiHubTaskState, FfiTaskAction, FfiTaskPower, FfiTaskReadinessIssue, FfiTaskSetup,
            FfiTaskStartWaiting, FfiTaskStation, FfiTaskTodoReadiness, tests::MockGateway,
        };
        use conn_orbit::gateway::{GatewayMethod, GatewayResponse};
        use serde_json::{Value, json};
        use std::sync::Mutex;

        let stamp = "2026-12-07T10:00:00Z";
        let list_tasks = json!([
            {
                "id": 101,
                "project": { "id": 7, "slug": "shop", "name": "shop", "code": "SHO" },
                "instance_id": 81,
                "title": "Reviewing work",
                "status": "reviewing",
                "needs_attention": false,
                "attention": null,
                "hub": {
                    "power": "awake", "setup": "ready", "conn_server": "unknown",
                    "available_actions": ["start", "future_action", "cancel"]
                },
                "created_at": stamp, "updated_at": stamp
            },
            {
                "id": 102,
                "project": { "id": 7, "slug": "shop", "name": "shop", "code": "SHO" },
                "instance_id": 82,
                "title": "Waiting human review",
                "status": "waiting_for_review",
                "needs_attention": true,
                "attention": {
                    "reason": "turn_failed",
                    "message": "The turn failed.",
                    "since": stamp
                },
                "hub": {
                    "power": "asleep", "setup": "ready", "conn_server": "unavailable",
                    "available_actions": ["complete", "cancel"]
                },
                "created_at": stamp, "updated_at": stamp
            },
            {
                "id": 103,
                "project": { "id": 7, "slug": "shop", "name": "shop", "code": "SHO" },
                "instance_id": null,
                "title": "Queued start",
                "status": "todo",
                "needs_attention": false,
                "attention": null,
                "start_waiting": {
                    "code": "instance.default_seed_in_flight",
                    "message": "Refreshing.",
                    "since": stamp,
                    "position": 1
                },
                "hub": {
                    "power": "unknown", "setup": "unknown", "conn_server": "unknown",
                    "available_actions": ["start", "cancel"]
                },
                "created_at": stamp, "updated_at": stamp
            },
            {
                "id": 104,
                "project": { "id": 7, "slug": "shop", "name": "shop", "code": "SHO" },
                "instance_id": null,
                "title": "Backlog draft",
                "status": "backlog",
                "needs_attention": false,
                "attention": null,
                "todo_readiness": {
                    "ready": false,
                    "issues": [{ "code": "tasks.brief_invalid", "message": "Missing section." }]
                },
                "hub": {
                    "power": "unknown", "setup": "unknown", "conn_server": "unknown",
                    "available_actions": ["move_to_todo", "cancel"]
                },
                "created_at": stamp, "updated_at": stamp
            },
            {
                "id": 105,
                "project": { "id": 7, "slug": "shop", "name": "shop", "code": "SHO" },
                "instance_id": 85,
                "title": "Flag only attention",
                "status": "running",
                "needs_attention": true,
                "attention": null,
                "hub": {
                    "power": "awake", "setup": "ready", "conn_server": "usable",
                    "available_actions": ["start", "cancel"]
                },
                "created_at": stamp, "updated_at": stamp
            }
        ]);
        // Detail for #104 shows readiness restored (time-skew between list and detail).
        let mut detail_104 = list_tasks[3].clone();
        detail_104["todo_readiness"] = json!({ "ready": true, "issues": [] });
        detail_104["hub"]["available_actions"] = json!(["move_to_todo", "cancel"]);

        let instances = json!([
            { "id": 81, "name": "i-81", "node": "beast", "status": "active", "power": "awake", "conn": { "environment_id": "env-81" } },
            { "id": 82, "name": "i-82", "node": "beast", "status": "active", "power": "awake", "conn": { "environment_id": "env-82" } }
        ]);
        // Note: instance 85 intentionally missing from inventory!

        let seen = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::clone(&seen);
        let list_payload = json!({ "data": list_tasks, "meta": { "next_cursor": null } });
        let detail_map: HashMap<String, Value> = [
            ("/tasks/101".to_owned(), json!({ "data": list_tasks[0] })),
            ("/tasks/102".to_owned(), json!({ "data": list_tasks[1] })),
            ("/tasks/103".to_owned(), json!({ "data": list_tasks[2] })),
            ("/tasks/104".to_owned(), json!({ "data": detail_104 })),
            ("/tasks/105".to_owned(), json!({ "data": list_tasks[4] })),
        ]
        .into_iter()
        .collect();
        let inv_payload = json!({ "data": instances, "meta": { "next_cursor": null } });

        let mock = MockGateway::new(move |req| {
            calls.lock().unwrap().push(req.clone());
            let body = match req.path.as_str() {
                "/tasks" if req.query["lane"] == "done" => json!({"data":[]}).to_string(),
                "/tasks" => list_payload.to_string(),
                "/instances" => inv_payload.to_string(),
                path if path.ends_with("/agents") => json!({"data": []}).to_string(),
                path => detail_map
                    .get(path)
                    .unwrap_or_else(|| panic!("unexpected path {path}"))
                    .to_string(),
            };
            Ok(GatewayResponse { status: 200, body })
        });

        let orbit = OrbitCore::with_transport(mock).expect("OrbitCore");
        let phone = futures::executor::block_on(orbit.phone_tasks()).expect("phone_tasks");
        let detail_101 = futures::executor::block_on(orbit.task_detail(101)).expect("detail 101");
        let detail_102 = futures::executor::block_on(orbit.task_detail(102)).expect("detail 102");
        let detail_104 = futures::executor::block_on(orbit.task_detail(104)).expect("detail 104");
        let detail_105 = futures::executor::block_on(orbit.task_detail(105)).expect("detail 105");

        // All calls are read-only root GETs.
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .all(|req| req.root && req.method == GatewayMethod::Get)
        );

        // Same-input list/detail parity for 101, 102, 105.
        assert_eq!(phone.tasks[0], detail_101.summary);
        assert_eq!(phone.tasks[1], detail_102.summary);
        assert_eq!(phone.tasks[4], detail_105.summary);

        // 101: Reviewing, unknown Station -> Unreachable (not Ready), keeps [Start, Cancel].
        assert_eq!(detail_101.summary.status, FfiTaskStatus::Reviewing);
        assert_eq!(detail_101.summary.status_text, "In review");
        assert_eq!(
            detail_101.summary.environment,
            FfiTaskEnvironmentState::Unreachable
        );
        assert_eq!(
            detail_101.summary.hub,
            Some(FfiHubTaskState {
                power: FfiTaskPower::Awake,
                setup: FfiTaskSetup::Ready,
                station: FfiTaskStation::Unknown,
                available_actions: vec![FfiTaskAction::Start, FfiTaskAction::Cancel],
                review_approval_id: None,
            })
        );

        // 102: WaitingForReview stays distinct from Reviewing; stale awake inventory overridden by
        // asleep Hub; attention preserves reason code, message, and since independently.
        assert_eq!(detail_102.summary.status, FfiTaskStatus::WaitingForReview);
        assert_eq!(detail_102.summary.status_text, "Waiting for review");
        assert_eq!(
            detail_102.summary.environment,
            FfiTaskEnvironmentState::Stopped
        );
        assert_eq!(
            detail_102.summary.hub,
            Some(FfiHubTaskState {
                power: FfiTaskPower::Asleep,
                setup: FfiTaskSetup::Ready,
                station: FfiTaskStation::Unavailable,
                available_actions: vec![FfiTaskAction::Complete, FfiTaskAction::Cancel],
                review_approval_id: None,
            })
        );
        let att = detail_102.summary.attention.as_ref().expect("attention");
        assert_eq!(att.reason.as_deref(), Some("turn_failed"));
        assert_eq!(att.message.as_deref(), Some("The turn failed."));
        assert_eq!(att.since.as_deref(), Some(stamp));

        // 105: Missing inventory is Unreachable (not Disposed); flag-only attention preserved.
        assert_eq!(detail_105.summary.instance_id, Some(85));
        assert!(detail_105.summary.needs_attention);
        assert_eq!(detail_105.summary.attention, None);
        assert_eq!(
            detail_105.summary.environment,
            FfiTaskEnvironmentState::Unreachable
        );

        // Phone list views carry all authoritative fields directly on FfiPhoneTaskRow.
        let in_progress = phone_tasks_view(
            phone.clone(),
            FfiTaskLane::InProgress,
            String::new(),
            NOW_MS,
        );
        assert_eq!(in_progress.rows.len(), 3);
        assert_eq!(in_progress.rows[0].status, FfiTaskStatus::Reviewing);
        assert_eq!(in_progress.rows[1].status, FfiTaskStatus::WaitingForReview);
        assert_ne!(
            in_progress.rows[0].status_text,
            in_progress.rows[1].status_text
        );
        assert_eq!(in_progress.rows[2].id, 105);
        assert!(in_progress.rows[2].needs_attention);
        assert_eq!(in_progress.rows[2].dot, FfiTaskDot::Failed);
        assert_eq!(in_progress.rows[2].instance_id, Some(85));
        assert_eq!(
            in_progress.rows[2].environment,
            FfiTaskEnvironmentState::Unreachable
        );

        // 103: start_waiting exposed on Todo row.
        let todo_view = phone_tasks_view(phone.clone(), FfiTaskLane::Todo, String::new(), NOW_MS);
        assert_eq!(
            todo_view.rows[0].start_waiting,
            Some(FfiTaskStartWaiting {
                code: "instance.default_seed_in_flight".to_owned(),
                message: "Refreshing.".to_owned(),
                since: Some(stamp.to_owned()),
                position: Some(1),
            })
        );

        // 104: List saw blocked backlog, yet Hub's move_to_todo stays; detail saw readiness restored.
        let backlog_view = phone_tasks_view(phone, FfiTaskLane::Backlog, String::new(), NOW_MS);
        assert_eq!(
            backlog_view.rows[0].todo_readiness,
            Some(FfiTaskTodoReadiness {
                ready: false,
                issues: vec![FfiTaskReadinessIssue {
                    code: "tasks.brief_invalid".to_owned(),
                    message: "Missing section.".to_owned(),
                }],
            })
        );
        assert_eq!(
            backlog_view.rows[0]
                .hub
                .as_ref()
                .expect("hub")
                .available_actions,
            vec![FfiTaskAction::MoveToTodo, FfiTaskAction::Cancel]
        );
        assert_eq!(
            detail_104.summary.todo_readiness,
            Some(FfiTaskTodoReadiness {
                ready: true,
                issues: Vec::new(),
            })
        );
        assert_eq!(
            detail_104
                .summary
                .hub
                .as_ref()
                .expect("hub")
                .available_actions,
            vec![FfiTaskAction::MoveToTodo, FfiTaskAction::Cancel]
        );
    }
}
