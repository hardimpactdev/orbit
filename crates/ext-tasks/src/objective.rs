//! Task authors supply criteria. Only accepted delivery receipts supply progress.

use std::collections::HashSet;

use orbit_hub_operations::task::TaskObjective;
use serde_json::Value;

use crate::validation::{Errors, safe_path, valid_id};

pub(crate) fn parse(errors: &mut Errors, value: Option<&Value>) -> Option<Vec<TaskObjective>> {
    let Some(items) = value?.as_array().filter(|items| !items.is_empty()) else {
        errors.add("objectives", "must be a nonempty list");
        return None;
    };
    let mut objectives = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let at = format!("objectives.{index}");
        if !item.is_object() {
            errors.add(at, "must be an objective object");
            continue;
        }
        if ["area", "verify_command", "verify_note", "directory"]
            .iter()
            .any(|field| item.get(field).is_some_and(Value::is_null))
        {
            errors.add(&at, "omit optional fields instead of sending null");
            continue;
        }
        let Ok(objective) = serde_json::from_value::<TaskObjective>(item.clone()) else {
            errors.add(
                &at,
                "expected id, positive position, title and known objective fields",
            );
            continue;
        };
        if objective.checked {
            errors.add(
                format!("{at}.checked"),
                "only an accepted delivery can mark progress",
            );
        }
        objectives.push(objective);
    }
    validate(errors, &mut objectives);
    Some(objectives)
}

pub(crate) fn from_stored(text: &str) -> laravel::Result<Vec<TaskObjective>> {
    let mut items: Vec<TaskObjective> = serde_json::from_str(text)
        .map_err(|_| laravel::Error::msg("invalid stored task objectives"))?;
    let mut errors = Errors::default();
    validate(&mut errors, &mut items);
    if items.is_empty() || !errors.is_empty() {
        return Err(laravel::Error::msg("invalid stored task objectives"));
    }
    Ok(items)
}

fn validate(errors: &mut Errors, items: &mut [TaskObjective]) {
    let mut ids = HashSet::new();
    let mut positions = HashSet::new();
    for (index, item) in items.iter().enumerate() {
        let at = format!("objectives.{index}");
        if item.id.len() > 64 || !valid_id(&item.id) || !ids.insert(&item.id) {
            errors.add(
                format!("{at}.id"),
                "must be a unique lowercase slug of at most 64 characters",
            );
        }
        if item.position == 0 || !positions.insert(item.position) {
            errors.add(
                format!("{at}.position"),
                "must be a unique positive integer",
            );
        }
        for (field, text) in [
            ("title", Some(&item.title)),
            ("area", item.area.as_ref()),
            ("verify_command", item.verify_command.as_ref()),
            ("verify_note", item.verify_note.as_ref()),
        ] {
            if text.is_some_and(|s| s.trim().is_empty() || s.contains('\0')) {
                errors.add(format!("{at}.{field}"), "must be nonblank text without NUL");
            }
        }
        if item.verify_command.is_none() && item.verify_note.is_none() {
            errors.add(&at, "requires verify_command or verify_note");
        }
        if let Some(dir) = &item.directory
            && (item.verify_command.is_none()
                || dir.trim().is_empty()
                || dir.trim() != dir
                || !safe_path(dir)
                || dir.contains(['\\', ':'])
                || dir.contains(char::is_control))
        {
            errors.add(
                format!("{at}.directory"),
                "requires a command and a safe repository-relative directory",
            );
        }
    }
    items.sort_unstable_by_key(|item| item.position);
}

/// Stored objectives are validated and sorted by position on read. Progress never exempts a command.
pub(crate) fn commands(
    items: Option<&[TaskObjective]>,
) -> impl Iterator<Item = (&TaskObjective, &str)> {
    items
        .unwrap_or_default()
        .iter()
        .filter_map(|item| Some((item, item.verify_command.as_deref()?)))
}

pub(crate) fn require(
    items: Option<&[TaskObjective]>,
) -> Result<&[TaskObjective], orbit_extension::Refusal> {
    items
        .filter(|items| !items.is_empty())
        .ok_or_else(|| crate::validation("objectives: provide at least one verifiable objective"))
}

/// Whether the pull request needs verified GitHub Actions results on its head before it can become Ready.
pub(crate) fn needs_hosted_ci(items: &[TaskObjective]) -> bool {
    items.iter().any(|item| item.requires_hosted_ci)
}

pub(crate) fn review(id: &str, note: &str) -> TaskObjective {
    TaskObjective {
        id: id.into(),
        position: 1,
        title: note.into(),
        area: None,
        verify_command: None,
        directory: None,
        verify_note: Some(note.into()),
        requires_hosted_ci: false,
        checked: false,
    }
}

/// Only a complete command list has a lossless mapping. Never filter out individual checks.
pub(crate) fn convert(list: &[Value]) -> Option<Vec<TaskObjective>> {
    let mut items = list
        .iter()
        .zip(1_u32..)
        .map(|(item, position)| {
            if item["type"] != "command" {
                return None;
            }
            let directory = match item.get("directory") {
                Some(dir) => dir.as_str()?,
                None => ".",
            };
            let verify_note = if item["fails_on_base"] == true {
                let paths = item.get("paths")?;
                paths.as_array().filter(|paths| !paths.is_empty())?;
                Some(format!(
                    "Verify the command fails on the starting commit with only these paths applied: {paths}"
                ))
            } else {
                None
            };
            Some(TaskObjective {
                id: item["id"].as_str()?.into(),
                position,
                title: item["description"].as_str()?.into(),
                verify_command: Some(item["command"].as_str()?.into()),
                directory: Some(directory.into()),
                area: None,
                verify_note,
                requires_hosted_ci: false,
                checked: false,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let mut errors = Errors::default();
    validate(&mut errors, &mut items);
    (!items.is_empty() && errors.is_empty()).then_some(items)
}

/// Runs in the migration transaction. Keep closed groups and immutable evidence untouched.
/// A repair already running keeps its turn, request IDs, base and conversation. Its approval
/// must complete that exact source before the next pending request is taken.
pub(crate) async fn upgrade(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "UPDATE tasks SET objectives=NULL WHERE parent_id IS NULL
         AND status IN ('backlog','todo','running','reviewing','waiting_for_review')
         AND json(objectives)='[]'",
    )
    .statement()
    .await?;
    // A queued repair could be edited after creation. Its own checks cannot be
    // replaced by the parent checklist. Only ordinary review-only repairs drain.
    let rows = tx
        .query(
            "SELECT id, deliverables FROM tasks t
             WHERE parent_id IS NULL AND status IN ('backlog','todo','running','reviewing','waiting_for_review')
             AND objectives IS NULL AND deliverables IS NOT NULL
             AND NOT EXISTS (
                 SELECT 1 FROM tasks s LEFT JOIN task_feedback_fixups f
                   ON f.task_id=t.id AND f.subtask_id=s.id
                 WHERE s.parent_id=t.id AND (f.source IS NULL OR
                   (s.status NOT IN ('completed','done') AND f.completed_at IS NULL AND
                    (s.objectives IS NOT NULL OR EXISTS (SELECT 1 FROM json_each(s.deliverables)
                     WHERE json_extract(value,'$.type') IS NOT 'review')))))",
        )
        .select()
        .await?;
    for row in rows {
        if let Ok(Value::Array(commands)) = serde_json::from_str(&row.try_get::<String>(1)?)
            && let Some(items) = convert(&commands)
        {
            tx.query("UPDATE tasks SET objectives=?2 WHERE id=?1")
                .bind(row.try_get::<i64>(0)?)
                .bind(crate::store::objectives_text(Some(&items)))
                .statement()
                .await?;
        }
    }
    // Pin the original work and exact verdict before detaching its fixup. Missing
    // evidence stays missing, even if another child reviewed the same commit.
    tx.query(
        "UPDATE task_workflows AS w SET state=json_set(state,'$.review.migrated',json_array(s.id,(
             SELECT max(h.id) FROM task_handoffs h JOIN task_agents a ON a.id=h.agent_id
             WHERE h.task_id=w.task_id AND h.work_id=s.id AND h.kind='review'
             AND a.task_id=h.task_id AND a.role='reviewer'
             AND h.commit_sha=coalesce(json_extract(w.state,'$.step.Approved'),json_extract(w.state,'$.review.rejected'))
             AND json_extract(h.receipt,'$.verdict') <> 'blocked')))
         FROM task_feedback_fixups f JOIN tasks s ON s.id=f.subtask_id JOIN tasks t ON t.id=s.parent_id
         WHERE w.task_id=t.id AND f.task_id=t.id AND json_valid(w.state)
         AND json_extract(w.state,'$.work')=s.id AND (
           (t.status='waiting_for_review' AND s.status IN ('completed','done')
             AND json_extract(w.state,'$.step.Approved') IS NOT NULL) OR
           (t.status IN ('running','reviewing') AND s.status IN ('running','reviewing')
             AND f.completed_at IS NULL AND json_extract(w.state,'$.review.rejected') IS NOT NULL))",
    )
    .statement()
    .await?;
    // A pending check must settle against its original delivery. A reviewer
    // already queued at cutover may also need that same evidence after a retry.
    tx.query(
        "UPDATE task_workflows AS w SET state=json_set(state,'$.review.migrated_delivery',json_array(s.id,h.id))
         FROM task_feedback_fixups f JOIN tasks s ON s.id=f.subtask_id AND s.parent_id=f.task_id
         JOIN tasks t ON t.id=f.task_id AND t.status IN ('running','reviewing')
         JOIN task_handoffs h ON h.task_id=f.task_id AND h.work_id=s.id AND h.kind='delivery'
         WHERE w.task_id=f.task_id AND json_valid(w.state) AND json_extract(w.state,'$.work')=s.id
           AND f.completed_at IS NULL AND s.status IN ('running','reviewing')
           AND ((h.id=json_extract(w.state,'$.step.Checking.handoff') AND h.commit_sha=json_extract(w.state,'$.step.Checking.commit'))
             OR h.id=(SELECT c.handoff_id FROM task_checks c WHERE c.task_id=w.task_id
                 AND c.work_id=s.id AND c.commit_sha=h.commit_sha AND c.commit_sha=json_extract(w.state,'$.step.Agent.candidate')
                 AND c.status='passed' ORDER BY c.id DESC LIMIT 1))",
    )
    .statement()
    .await?;
    // An in-flight child review only saw the child's check. Remember that it
    // still needs a parent check even if the reviewer supplies new evidence.
    // A previous reminder could not have shown the parent checklist. Allow one
    // fresh reminder, without changing the saved prompt, dispatch or handoffs.
    // Detaching the source below prevents a second upgrade resetting the limit.
    tx.query(
        "UPDATE task_workflows AS w SET state=json_set(
             json_replace(state,'$.step.Agent.nudged',json('false')),'$.work',w.task_id,'$.feedback_source',f.source,
             '$.review.needs_parent_check',json(CASE WHEN json_extract(state,'$.step.Agent.candidate') IS NOT NULL
                 AND EXISTS (SELECT 1 FROM json_each(t.objectives) WHERE json_extract(value,'$.verify_command') IS NOT NULL)
                 THEN 'true' ELSE 'false' END))
         FROM task_feedback_fixups f JOIN tasks s ON s.id=f.subtask_id JOIN tasks t ON t.id=f.task_id
         WHERE w.task_id=f.task_id AND s.parent_id=t.id AND t.status IN ('running','reviewing')
         AND json_valid(w.state) AND json_extract(w.state,'$.work')=s.id AND s.status IN ('running','reviewing')
         AND f.completed_at IS NULL",
    )
    .statement()
    .await?;
    tx.query(
        "UPDATE task_feedback_fixups AS f SET
             brief=coalesce(f.brief,s.brief) || coalesce((
                 SELECT char(10,10) || 'Review criteria:' || char(10) ||
                        group_concat('- ' || json_extract(value,'$.description'), char(10) ORDER BY key)
                 FROM json_each(s.deliverables) WHERE json_extract(value,'$.type')='review'
                   AND s.status NOT IN ('completed','done') AND f.completed_at IS NULL
             ), ''), subtask_id=NULL,
             completed_at=CASE WHEN s.status IN ('completed','done')
                 THEN coalesce(f.completed_at,s.ended_at,s.updated_at) ELSE f.completed_at END
         FROM tasks s JOIN tasks t ON t.id=s.parent_id
         WHERE s.id=f.subtask_id AND t.id=f.task_id
         AND t.status IN ('backlog','todo','running','reviewing','waiting_for_review')",
    )
    .statement()
    .await?;
    tx.query(
        "UPDATE tasks SET attention_reason='check_failed',
             attention_message='The task has no safe objective checklist. Check and merge are blocked.',
             attention_since=?1 WHERE parent_id IS NULL AND status IN ('running','reviewing','waiting_for_review')
             AND objectives IS NULL AND attention_reason IS NULL",
    )
    .bind(crate::store::ts(chrono::Utc::now()))
    .statement()
    .await?;
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "migration tests need the SQLite transaction handle and run without a Hub lock map"
)]
pub(crate) async fn run_upgrade() {
    laravel::db::transaction(async |tx| upgrade(tx).await)
        .await
        .unwrap();
}
