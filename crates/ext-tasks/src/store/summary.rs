//! Page-scoped task list reads. Only admission, wake and Station checks need live host facts.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use orbit_extension::TaskPullRequest;
use orbit_hub_operations::task::SubtaskCounts;
use orbit_proto::instance::INSTANCE_VM_LIMIT_REACHED;

use super::{Project, Result, TaskInstance, parse_time, project_row, sql, start_row};
use crate::{dependencies, runner};

pub(crate) struct ProjectInfo {
    pub project: Project,
    pub check: Option<String>,
    pub placement: runner::Project,
}

#[derive(Default)]
pub(crate) struct Summary {
    pub start: Option<TaskInstance>,
    pub position: Option<i64>,
    pub blockers: Vec<i64>,
    pub pull: Option<TaskPullRequest>,
    pub approval: Option<crate::workflow::HeldApproval>,
    pub wake: crate::wake::WakeRecord,
    pub counts: SubtaskCounts,
    pub latest: Option<DateTime<Utc>>,
}

#[derive(Default)]
pub(crate) struct Page {
    pub projects: HashMap<i64, ProjectInfo>,
    pub tasks: HashMap<i64, Summary>,
}

pub(crate) async fn load(ids: &[i64]) -> Result<Page> {
    let mut page = Page::default();
    if ids.is_empty() {
        return Ok(page);
    }
    let ids = serde_json::to_string(ids).expect("integer ids serialize");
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

    let rows = sql("SELECT task_id, pull_request FROM task_publications WHERE task_id IN (SELECT value FROM json_each(?1))")?
        .bind(&ids).select().await?;
    for row in rows {
        let pull = serde_json::from_str(&row.try_get::<String>(1)?)
            .map_err(|_| laravel::Error::msg("Invalid task publication"))?;
        page.tasks.entry(row.try_get(0)?).or_default().pull = Some(pull);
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

    if page.tasks.values().any(Summary::blocked) {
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
    }
    Ok(page)
}

impl Summary {
    pub(crate) fn blocked(&self) -> bool {
        self.start
            .as_ref()
            .and_then(|s| s.waiting.as_ref())
            .is_some_and(|w| w.code == dependencies::BLOCKED)
    }
}
