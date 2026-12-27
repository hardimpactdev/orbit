//! Everything a page of task reads shows from Tasks' own records, in a number of queries that does not grow with the
//! page. Every statement runs whatever the page holds, an empty one included, so the count never depends on its rows.
//! `task:show` is a page of one task. The fleet's part comes from `Host::task_page`.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use orbit_hub_operations::task::SubtaskCounts;
use orbit_proto::instance::INSTANCE_VM_LIMIT_REACHED;
use serde_json::Value;

use super::{
    Project, Result, Row, TaskInstance, card, id_list, opt_time, parse_time, project_row, sql,
    start_row, subtasks_of,
};
use crate::{
    brief::draft, brief_review, correction, dependencies, retries, retries::RetryKind, runner,
    runner::Runner, turn_failures, workflow,
};

pub(crate) struct ProjectInfo {
    pub project: Project,
    pub check: Option<String>,
    pub placement: runner::Project,
}

/// The shared repairs of the base branch's checks a task waits for.
#[derive(Default)]
pub(crate) struct Repairs {
    pub active: bool,
    pub last_finished_at: Option<DateTime<Utc>>,
}

/// The repairs of repeated CI failures that hold a task's pull request, as linked now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureRepairs {
    /// Each is at work, or landed and on its way into the pull request.
    InHand,
    /// One ended without landing, or cannot reach the pull request.
    Stalled,
}

#[derive(Default)]
pub(crate) struct Summary {
    pub start: Option<TaskInstance>,
    pub position: Option<i64>,
    /// The blockers that have not completed.
    pub blockers: Vec<i64>,
    pub card: card::Card,
    pub approval: Option<crate::workflow::HeldApproval>,
    pub wake: crate::wake::WakeRecord,
    pub counts: SubtaskCounts,
    pub latest: Option<DateTime<Utc>>,
    /// The task's agents, oldest first.
    pub agents: Vec<AgentLink>,
    pub publication: workflow::FailedPublication,
    /// What works on the task now.
    pub work: workflow::Work,
    /// The shared repairs of the checks it waits for while its base branch is red.
    pub repairs: Repairs,
    /// The repairs of other tasks that its held pull request waits for.
    pub failure_repairs: Option<FailureRepairs>,
    /// The automatic retries it still waits for.
    pub retries: Vec<RetryKind>,
    /// The failed run behind a `turn_failed` flag; `None` when no Conn run is known to have raised it.
    pub failure: Option<turn_failures::Shown>,
    /// `interactive` of a full task; null in a summary.
    pub interactive: Value,
    /// Empty in a summary.
    pub details: Details,
}

/// The Conn conversation a task agent holds now.
pub(crate) struct AgentLink {
    pub id: i64,
    pub role: String,
    pub state: String,
    pub environment_id: Option<String>,
    pub conversation_id: Option<String>,
}

/// What only a full task shows.
#[derive(Default)]
pub(crate) struct Details {
    pub subtasks: Vec<Row>,
    pub corrections: Vec<correction::Record>,
    pub blocked_by: Vec<dependencies::Blocker>,
    pub provenance: Option<draft::Provenance>,
    pub review: brief_review::State,
    /// The macOS runner a bound task's copy was cloned on, whatever its Project selects now.
    pub runner: Option<Runner>,
}

/// How much of each task a page loads.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Depth {
    Summary,
    Full,
}

#[derive(Default)]
pub(crate) struct Page {
    pub projects: HashMap<i64, ProjectInfo>,
    pub tasks: HashMap<i64, Summary>,
}

pub(crate) async fn load(ids: &[i64], depth: Depth) -> Result<Page> {
    let mut page = Page::default();
    let ids = id_list(ids);
    for (id, card) in card::load(&ids).await? {
        page.tasks.entry(id).or_default().card = card;
    }
    let rows = sql(
        "SELECT task_id, id, role, state, environment_id, conversation_id FROM task_agents
         WHERE task_id IN (SELECT value FROM json_each(?1)) ORDER BY id",
    )?
    .bind(&ids)
    .select()
    .await?;
    for row in rows {
        let agents = &mut page.tasks.entry(row.try_get(0)?).or_default().agents;
        agents.push(AgentLink {
            id: row.try_get(1)?,
            role: row.try_get(2)?,
            state: row.try_get(3)?,
            environment_id: row.try_get(4)?,
            conversation_id: row.try_get(5)?,
        });
    }
    for (id, kind) in retries::pending(&ids).await? {
        page.tasks.entry(id).or_default().retries.push(kind);
    }
    for (id, failure) in turn_failures::shown(&ids).await? {
        page.tasks.entry(id).or_default().failure = Some(failure);
    }
    let rows = sql(
        "SELECT t.id, max(m.finished_at IS NULL), strftime('%Y-%m-%dT%H:%M:%SZ', max(m.finished_at))
         FROM tasks t JOIN task_main_repairs m ON m.project_id = t.project_id
              AND m.base_branch = json_extract(t.base_checks, '$.branch')
              AND m.check_name IN (SELECT value FROM json_each(t.base_checks, '$.checks'))
         WHERE t.id IN (SELECT value FROM json_each(?1)) GROUP BY t.id",
    )?
    .bind(&ids)
    .select()
    .await?;
    for row in rows {
        page.tasks.entry(row.try_get(0)?).or_default().repairs = Repairs {
            active: row.try_get(1)?,
            last_finished_at: opt_time(&row, 2)?,
        };
    }
    let rows = sql(
        "SELECT w.task_id, max(CASE r.state
             WHEN 'open' THEN t.id IS NULL OR t.ended_at IS NOT NULL
             WHEN 'landed' THEN w.refreshed_head IS NOT NULL AND w.refreshed_at IS NULL
             ELSE 0 END)
         FROM task_failure_waiters w JOIN task_failure_repairs r ON r.id = w.repair_id
         LEFT JOIN tasks t ON t.id = r.task_id
         WHERE w.released_at IS NULL AND w.task_id IN (SELECT value FROM json_each(?1)) GROUP BY w.task_id",
    )?
    .bind(&ids)
    .select()
    .await?;
    for row in rows {
        let stalled: bool = row.try_get(1)?;
        page.tasks
            .entry(row.try_get(0)?)
            .or_default()
            .failure_repairs = Some(if stalled {
            FailureRepairs::Stalled
        } else {
            FailureRepairs::InHand
        });
    }
    if depth == Depth::Full {
        load_details(&ids, &mut page).await?;
    }
    let rows = sql(
        "SELECT p.id, p.slug, p.name, p.code, p.source_access, c.command, e.execution, r.node, r.vm_template
         FROM projects p
         LEFT JOIN task_project_checks c ON c.project_id = p.id
         LEFT JOIN task_project_execution e ON e.project_id = p.id
         LEFT JOIN task_project_runners r ON r.project_id = p.id
         WHERE p.id IN (SELECT project_id FROM tasks WHERE id IN (SELECT value FROM json_each(?1)))",
    )?
    .bind(&ids)
    .select()
    .await?;
    for row in rows {
        let project = project_row(&row)?;
        page.projects.insert(
            project.id,
            ProjectInfo {
                project,
                check: row.try_get(5)?,
                placement: runner::Project {
                    execution: row
                        .try_get::<Option<String>>(6)?
                        .as_deref()
                        .map(str::parse)
                        .transpose()
                        .map_err(laravel::Error::msg)?,
                    runner: runner::Runner::from_columns(row.try_get(7)?, row.try_get(8)?),
                },
            },
        );
    }

    // Stored timestamps can differ in offset, separator and precision. Compare instants,
    // preserving sub-millisecond precision, without fetching child briefs or deliverables.
    let rows = sql(
        "SELECT parent_id, status, updated_at FROM tasks WHERE parent_id IN (SELECT value FROM json_each(?1))",
    )?
    .bind(&ids)
    .select()
    .await?;
    for row in rows {
        let summary = page.tasks.entry(row.try_get(0)?).or_default();
        let counts = &mut summary.counts;
        counts.total += 1;
        match row.try_get::<String>(1)?.as_str() {
            "todo" => counts.todo += 1,
            "running" | "reviewing" => counts.running += 1,
            "completed" => counts.completed += 1,
            "failed" => counts.failed += 1,
            "cancelled" => counts.cancelled += 1,
            _ => {}
        }
        let updated = parse_time(&row.try_get::<String>(2)?)?;
        summary.latest = summary.latest.max(Some(updated));
    }

    // Rank the whole capacity queue before restricting the result to this page. Only
    // unplaced todo tasks count as predecessors (the same FIFO as queued_ahead).
    let rows = sql(
        "WITH positions AS (
             SELECT s.task_id, 1 + COUNT(*) FILTER (WHERE s.host IS NULL AND t.status = 'todo')
               OVER (PARTITION BY s.waiting_code ORDER BY s.queued_at, s.task_id
                     ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING) AS position
             FROM task_starts s JOIN tasks t ON t.id = s.task_id
             WHERE s.slot_taken_at IS NULL AND s.queued_at IS NOT NULL AND s.start_requested_at IS NOT NULL
               AND s.instance_id IS NULL AND s.waiting_code IN (?2, ?3)
         )
         SELECT s.name, s.instance_id, s.waiting_code, s.waiting_message, s.waiting_since, s.start_policy,
                s.start_requested_at IS NOT NULL, s.host, s.slot_taken_at IS NOT NULL, s.start_requested_at,
                s.reserved, s.task_id, p.position, i.wake_requested_at IS NOT NULL, i.wake_operation_id
         FROM task_starts s LEFT JOIN positions p ON p.task_id = s.task_id
         LEFT JOIN task_instances i ON i.task_id = s.task_id
         WHERE s.task_id IN (SELECT value FROM json_each(?1)) ORDER BY s.reserved",
    )?
    .bind(&ids)
    .bind(INSTANCE_VM_LIMIT_REACHED)
    .bind(orbit_extension::INSTANCE_TASK_CAPACITY_REACHED)
    .select()
    .await?;
    for row in rows {
        let summary = page.tasks.entry(row.try_get(11)?).or_default();
        summary.start = Some(start_row(&row)?);
        summary.position = row.try_get(12)?;
        summary.wake = crate::wake::WakeRecord {
            requested: row.try_get(13)?,
            operation: row.try_get(14)?,
        };
    }

    let rows = sql("SELECT d.task_id, d.blocker_id FROM task_dependencies d
         LEFT JOIN tasks t ON t.id = d.blocker_id AND d.blocker_deleted_at IS NULL
         WHERE d.task_id IN (SELECT value FROM json_each(?1)) AND t.status IS NOT 'completed'
         ORDER BY d.task_id, d.position, d.blocker_id")?
    .bind(ids)
    .select()
    .await?;
    for row in rows {
        page.tasks
            .entry(row.try_get(0)?)
            .or_default()
            .blockers
            .push(row.try_get(1)?);
    }
    Ok(page)
}

async fn load_details(ids: &str, page: &mut Page) -> Result<()> {
    let mut details = HashMap::<i64, Details>::new();
    for subtask in subtasks_of(ids).await? {
        if let Some(parent) = subtask.parent_id {
            details.entry(parent).or_default().subtasks.push(subtask);
        }
    }
    for (id, corrections) in correction::of_tasks(ids).await? {
        details.entry(id).or_default().corrections = corrections;
    }
    for (id, blocked_by) in dependencies::of_tasks(ids).await? {
        details.entry(id).or_default().blocked_by = blocked_by;
    }
    for (id, provenance) in draft::of_tasks(ids).await? {
        details.entry(id).or_default().provenance = Some(provenance);
    }
    for (id, review) in brief_review::states(ids).await? {
        details.entry(id).or_default().review = review;
    }
    let rows = sql("SELECT t.task_id, i.node, v.template
         FROM task_instances t JOIN instances i ON i.id = t.instance_id
         LEFT JOIN instance_vm_templates v ON v.instance_id = i.id
         WHERE t.task_id IN (SELECT value FROM json_each(?1))")?
    .bind(ids)
    .select()
    .await?;
    for row in rows {
        details.entry(row.try_get(0)?).or_default().runner =
            Runner::from_columns(row.try_get(1)?, row.try_get(2)?);
    }
    for (id, details) in details {
        page.tasks.entry(id).or_default().details = details;
    }
    Ok(())
}

impl Summary {
    /// The reservation of the task's copy, once its start was admitted.
    pub(crate) fn binding(&self) -> Option<&TaskInstance> {
        self.start.as_ref().filter(|start| start.reserved)
    }

    /// Whether every agent holds a conversation in `environment`, and the task has one.
    pub(crate) fn agents_match(&self, environment: &str) -> bool {
        !self.agents.is_empty()
            && self.agents.iter().all(|agent| {
                agent.environment_id.as_deref() == Some(environment)
                    && agent
                        .conversation_id
                        .as_deref()
                        .is_some_and(|conversation| !conversation.trim_matches(' ').is_empty())
            })
    }

    pub(crate) fn blocked(&self) -> bool {
        self.start
            .as_ref()
            .and_then(|s| s.waiting.as_ref())
            .is_some_and(|w| w.code == dependencies::BLOCKED)
    }
}
