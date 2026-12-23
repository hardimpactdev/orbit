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

pub(crate) fn review(id: &str, note: &str) -> TaskObjective {
    TaskObjective {
        id: id.into(),
        position: 1,
        title: note.into(),
        area: None,
        verify_command: None,
        directory: None,
        verify_note: Some(note.into()),
        checked: false,
    }
}

/// Only a complete command list has a lossless mapping. Never filter out individual checks.
fn convert(raw: &str) -> Option<String> {
    let list: Vec<Value> = serde_json::from_str(raw).ok()?;
    let items = list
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
                checked: false,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let text = crate::store::objectives_text(Some(&items))?;
    from_stored(&text).ok()?;
    Some(text)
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
    let rows = tx
        .query(
            "SELECT id, deliverables FROM tasks t
             WHERE parent_id IS NULL AND status IN ('backlog','todo','running','reviewing','waiting_for_review')
             AND objectives IS NULL AND deliverables IS NOT NULL
             AND NOT EXISTS (SELECT 1 FROM tasks s WHERE s.parent_id=t.id AND NOT EXISTS
                 (SELECT 1 FROM task_feedback_fixups f WHERE f.task_id=t.id AND f.subtask_id=s.id))",
        )
        .select()
        .await?;
    for row in rows {
        if let Some(text) = convert(&row.try_get::<String>(1)?) {
            tx.query("UPDATE tasks SET objectives=?2 WHERE id=?1")
                .bind(row.try_get::<i64>(0)?)
                .bind(text)
                .statement()
                .await?;
        }
    }
    tx.query(
        "UPDATE task_workflows AS w SET state=json_set(state,'$.work',w.task_id,'$.feedback_source',f.source)
         FROM task_feedback_fixups f JOIN tasks s ON s.id=f.subtask_id JOIN tasks t ON t.id=f.task_id
         WHERE w.task_id=f.task_id AND t.status IN ('running','reviewing')
         AND json_valid(w.state) AND json_extract(w.state,'$.work')=s.id AND s.status IN ('running','reviewing')
         AND f.completed_at IS NULL",
    )
    .statement()
    .await?;
    tx.query(
        "UPDATE task_feedback_fixups AS f SET
             brief=coalesce(f.brief,s.brief), subtask_id=NULL,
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
    reason = "migration tests need the SQLite transaction handle and run without a Gateway lock map"
)]
pub(crate) async fn run_upgrade() {
    laravel::db::transaction(async |tx| upgrade(tx).await)
        .await
        .unwrap();
}
