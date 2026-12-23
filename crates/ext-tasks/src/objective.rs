//! Task authors supply criteria. Only accepted delivery receipts supply progress.

use std::collections::HashSet;

use orbit_hub_operations::task::TaskObjective;
use serde_json::Value;

use crate::deliverable::{Errors, safe_path, valid_id};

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
