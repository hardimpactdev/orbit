//! The task receipt row a thread shows after it creates an Orbit task, ported from Conn mobile
//! (`apps/mobile/src/features/tasks`: `TaskRows.tsx`, `taskPresentation.ts`), so the SwiftUI view
//! only draws. The rows say more than a board card: project, task number, subtasks, time and
//! machine.

use conn_orbit::insights::parse_date_ms;

use crate::orbit::{
    FfiAttentionKind, FfiHubTaskState, FfiTaskAttention, FfiTaskEnvironmentState, FfiTaskLane,
    FfiTaskPullRequest, FfiTaskStartWaiting, FfiTaskStatus, FfiTaskSummary, FfiTaskTodoReadiness,
};

/// Orbit projects carry no favicon, so a row shows a lettered tile in one of this many colours.
const PROJECT_TILE_COLORS: u32 = 8;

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

/// One task receipt row (`TaskRow`).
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

/// The receipt row for a task a thread created, at `now_ms` (Unix milliseconds, for the time).
#[uniffi::export]
pub fn task_receipt_row(task: FfiTaskSummary, now_ms: i64) -> FfiPhoneTaskRow {
    task_row(&task, now_ms)
}

fn task_row(task: &FfiTaskSummary, now_ms: i64) -> FfiPhoneTaskRow {
    let dot = task_dot(task);
    let counts = task.subtask_counts;
    let time = compact_elapsed(
        task.last_activity_at.as_deref().unwrap_or(&task.updated_at),
        now_ms,
    );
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use conn_orbit::gateway::{GatewayMethod, GatewayResponse};
    use conn_orbit::tasks::TasksListQuery;
    use serde_json::json;

    use super::*;
    use crate::orbit::{
        FfiSubtaskCounts, FfiTaskAction, FfiTaskPower, FfiTaskProject, FfiTaskReadinessIssue,
        FfiTaskSetup, FfiTaskStation, FfiTaskWorkspace, OrbitCore, tests::MockGateway,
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

        let row = task_receipt_row(running, NOW_MS);
        assert_eq!(
            row.detail, "conn · #482 · 1/4 · 1h · nick-mini",
            "running row shows when the task last changed"
        );
        assert!(row.recede, "a working row drops to regular weight");
        assert_eq!(
            row.accessibility_label,
            "Task 482, In progress, #482, conn · #482 · 1/4 · 1h · nick-mini, Pull request 1931",
            "accessibility label"
        );

        let mut idle = task(9, FfiTaskStatus::Todo, FfiTaskLane::Todo);
        idle.last_activity_at = Some("2026-11-23T11:59:30.000Z".to_owned());
        let row = task_receipt_row(idle, NOW_MS);
        assert_eq!(row.detail, "conn · #9 · <1m", "no subtasks, no machine");
        assert!(!row.recede, "an idle row keeps medium weight");
    }

    #[test]
    fn times_match_mobile_formatters() {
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
    fn receipt_rows_carry_authoritative_hub_facts_from_the_task_list() {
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
                    "power": "awake", "setup": "ready", "station": "unknown",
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
                    "power": "asleep", "setup": "ready", "station": "unavailable",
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
                    "power": "unknown", "setup": "unknown", "station": "unknown",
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
                    "power": "unknown", "setup": "unknown", "station": "unknown",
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
                    "power": "awake", "setup": "ready", "station": "usable",
                    "available_actions": ["start", "cancel"]
                },
                "created_at": stamp, "updated_at": stamp
            }
        ]);
        let instances = json!([
            { "id": 81, "name": "i-81", "node": "beast", "status": "active", "power": "awake", "conn": { "environment_id": "env-81" } },
            { "id": 82, "name": "i-82", "node": "beast", "status": "active", "power": "awake", "conn": { "environment_id": "env-82" } }
        ]);
        // Note: instance 85 intentionally missing from inventory!

        let seen = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::clone(&seen);
        let list_payload = json!({ "data": list_tasks, "meta": { "next_cursor": null } });
        let inv_payload = json!({ "data": instances, "meta": { "next_cursor": null } });

        let mock = MockGateway::new(move |req| {
            calls.lock().unwrap().push(req.clone());
            let body = match req.path.as_str() {
                "/tasks" => list_payload.to_string(),
                "/instances" => inv_payload.to_string(),
                path => panic!("unexpected path {path}"),
            };
            Ok(GatewayResponse { status: 200, body })
        });

        let client = OrbitCore::with_transport(mock)
            .expect("OrbitCore")
            .tasks_client();
        let page = futures::executor::block_on(client.list_tasks(&TasksListQuery::default()))
            .expect("list tasks");
        let rows: HashMap<i64, FfiPhoneTaskRow> = page
            .tasks
            .iter()
            .map(|task| {
                let row = task_receipt_row(FfiTaskSummary::from(task), NOW_MS);
                (row.id, row)
            })
            .collect();

        // All calls are read-only root GETs.
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .all(|req| req.root && req.method == GatewayMethod::Get)
        );

        // 101: Reviewing, unknown Station -> Unreachable (not Ready), keeps [Start, Cancel].
        let reviewing = &rows[&101];
        assert_eq!(reviewing.status, FfiTaskStatus::Reviewing);
        assert_eq!(reviewing.status_text, "In review");
        assert_eq!(reviewing.environment, FfiTaskEnvironmentState::Unreachable);
        assert_eq!(
            reviewing.hub,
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
        let waiting = &rows[&102];
        assert_eq!(waiting.status, FfiTaskStatus::WaitingForReview);
        assert_eq!(waiting.status_text, "Waiting for review");
        assert_ne!(waiting.status_text, reviewing.status_text);
        assert_eq!(waiting.environment, FfiTaskEnvironmentState::Stopped);
        assert_eq!(
            waiting.hub,
            Some(FfiHubTaskState {
                power: FfiTaskPower::Asleep,
                setup: FfiTaskSetup::Ready,
                station: FfiTaskStation::Unavailable,
                available_actions: vec![FfiTaskAction::Complete, FfiTaskAction::Cancel],
                review_approval_id: None,
            })
        );
        let att = waiting.attention.as_ref().expect("attention");
        assert_eq!(att.reason.as_deref(), Some("turn_failed"));
        assert_eq!(att.message.as_deref(), Some("The turn failed."));
        assert_eq!(att.since.as_deref(), Some(stamp));

        // 103: start_waiting exposed on a Todo row.
        assert_eq!(
            rows[&103].start_waiting,
            Some(FfiTaskStartWaiting {
                code: "instance.default_seed_in_flight".to_owned(),
                message: "Refreshing.".to_owned(),
                since: Some(stamp.to_owned()),
                position: Some(1),
            })
        );

        // 104: a blocked backlog task keeps Hub's move_to_todo.
        let backlog = &rows[&104];
        assert_eq!(
            backlog.todo_readiness,
            Some(FfiTaskTodoReadiness {
                ready: false,
                issues: vec![FfiTaskReadinessIssue {
                    code: "tasks.brief_invalid".to_owned(),
                    message: "Missing section.".to_owned(),
                }],
            })
        );
        assert_eq!(
            backlog.hub.as_ref().expect("hub").available_actions,
            vec![FfiTaskAction::MoveToTodo, FfiTaskAction::Cancel]
        );

        // 105: Missing inventory is Unreachable (not Disposed); flag-only attention preserved.
        let flagged = &rows[&105];
        assert_eq!(flagged.instance_id, Some(85));
        assert!(flagged.needs_attention);
        assert_eq!(flagged.attention, None);
        assert_eq!(flagged.dot, FfiTaskDot::Failed);
        assert_eq!(flagged.environment, FfiTaskEnvironmentState::Unreachable);
    }
}
