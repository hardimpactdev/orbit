//! A Backlog draft submitted with `task:create`: the provenance of its brief and its caller-scoped submission ID.
//!
//! A top-level `task:create` may carry, besides the task itself:
//!
//! - `submission_id`, a non-nil UUID the caller picks once per draft. The same caller sending the same ID with the same
//!   normalized request gets the task the first request created, however often and however concurrently it retries. The
//!   same ID with another request is refused `409 tasks.submission_conflict`. Another caller's ID never matches.
//! - provenance: `repo` (the Project's GitHub repository, `owner/name`), `base_ref` with the full lower-case
//!   `base_commit` it pointed to, `excluded_changes`, and `source_link`, a private opaque reference to where the brief
//!   came from. A source link carries no credentials and no transcript text: its characters leave no room for a user
//!   name, a query string or prose. It authorizes nothing, and only a caller with Hub access reads it back.
//!
//! - `start: true`, Save and start: the same transaction that saves the draft (or answers the earlier one) also records
//!   that a start was requested. It needs a `submission_id`, so a lost reply is retried without a second task.
//!
//! Save and start records `start_requested_at` ([`start`]) without a provisioning reservation.
//! After commit, on replay and on startup, the usual promotion checks apply. Readiness is recomputed like any other
//! backlog task's, so an incomplete draft is accepted and shows why it is not ready. Recording `base_ref` and
//! `base_commit` pins no checkout: the task's copy starts from its Project's default seed, and the start rechecks the
//! commit it actually started from against them before the first turn ([`crate::lifecycle`]).
//!
//! Without any of these fields, `task:create` behaves as it always has.

use std::collections::HashMap;
use std::fmt::Write as _;

use chrono::{DateTime, Utc};
use orbit_extension::{Caller, Host, Refusal};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::store::{self, sql, ts};
use crate::trim_text;
use crate::validation::Errors;

/// The `task:create` members this module reads.
pub(crate) const FIELDS: [&str; 7] = [
    "submission_id",
    "start",
    "repo",
    "base_ref",
    "base_commit",
    "excluded_changes",
    "source_link",
];

const REPO_MAX: usize = 200;
const REF_MAX: usize = 255;
const SOURCE_LINK_MAX: usize = 200;
const EXCLUDED_MAX: usize = 50;
const EXCLUDED_TEXT_MAX: usize = 500;

/// Where a draft's brief came from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Provenance {
    pub repo: Option<String>,
    pub base_ref: Option<String>,
    pub base_commit: Option<String>,
    pub excluded_changes: Vec<String>,
    pub source_link: Option<String>,
}

/// The draft members of one `task:create` body.
#[derive(Debug)]
pub(crate) struct Draft {
    pub submission: Option<Uuid>,
    pub provenance: Option<Provenance>,
    /// Save and start: record a requested start with the draft, which stays in `backlog`.
    pub start: bool,
    /// The SHA-256 of the normalized request without `submission_id` and `start`, so Save and Save and start of one
    /// submission are the same task.
    pub fingerprint: String,
}

/// Reads the draft members of a top-level `task:create` body into `e`. `None` when the body has none of them.
pub(crate) fn parse(e: &mut Errors, map: &Map<String, Value>) -> Option<Draft> {
    if !FIELDS.iter().any(|key| map.contains_key(*key)) {
        return None;
    }
    let submission = match map.get("submission_id") {
        None => None,
        Some(v) => match v.as_str().map(Uuid::parse_str) {
            Some(Ok(id)) if !id.is_nil() => Some(id),
            _ => {
                e.add("submission_id", "must be a non-nil UUID");
                None
            }
        },
    };
    let repo = optional(
        e,
        map,
        "repo",
        REPO_MAX,
        valid_repo,
        "must be a GitHub repository, owner/name",
    );
    let base_ref = optional(
        e,
        map,
        "base_ref",
        REF_MAX,
        valid_ref,
        "must be a branch or ref name",
    );
    let base_commit = optional(
        e,
        map,
        "base_commit",
        40,
        valid_commit,
        "must be a full 40-character lower-case commit SHA",
    );
    match (
        map.contains_key("base_ref"),
        map.contains_key("base_commit"),
    ) {
        (true, false) => e.add("base_commit", "is required with base_ref"),
        (false, true) => e.add("base_ref", "is required with base_commit"),
        _ => {}
    }
    let start = match map.get("start") {
        None | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(_) => {
            e.add("start", "must be true or false");
            false
        }
    };
    if start && !map.contains_key("submission_id") {
        e.add(
            "start",
            "needs a submission_id, so a retry of Save and start reuses the same task",
        );
    }
    let excluded_changes = excluded(e, map.get("excluded_changes"));
    let source_link = optional(
        e,
        map,
        "source_link",
        SOURCE_LINK_MAX,
        valid_source_link,
        "must be an opaque reference: letters, digits and . _ ~ : / - only, with no credentials or text",
    );
    // A draft is saved in backlog. A requested start promotes it after commit.
    match map.get("status") {
        None => {}
        Some(Value::String(s)) if s == "backlog" => {}
        Some(_) => e.add(
            "status",
            "a submitted draft is saved in backlog; move it to todo after it passes the readiness checks",
        ),
    }
    let provenance = Provenance {
        repo,
        base_ref,
        base_commit,
        excluded_changes,
        source_link,
    };
    Some(Draft {
        submission,
        provenance: (provenance != Provenance::default()).then_some(provenance),
        start,
        fingerprint: fingerprint(map),
    })
}

fn optional(
    e: &mut Errors,
    map: &Map<String, Value>,
    key: &str,
    max: usize,
    valid: fn(&str) -> bool,
    message: &str,
) -> Option<String> {
    let text = e.text("", key, map.get(key)?, max)?;
    if valid(&text) {
        Some(text)
    } else {
        e.add(key, message);
        None
    }
}

pub(crate) fn excluded(e: &mut Errors, value: Option<&Value>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    let Some(items) = value.as_array() else {
        e.add("excluded_changes", "must be a list of strings");
        return Vec::new();
    };
    if items.len() > EXCLUDED_MAX {
        e.add(
            "excluded_changes",
            format!("must hold at most {EXCLUDED_MAX} items"),
        );
        return Vec::new();
    }
    let mut parsed = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let Some(text) = e.text("excluded_changes", &i.to_string(), item, EXCLUDED_TEXT_MAX) else {
            continue;
        };
        if trim_text(&text).is_empty() {
            e.add(format!("excluded_changes.{i}"), "is required");
        } else {
            parsed.push(text);
        }
    }
    parsed
}

fn valid_repo(repo: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && p != "."
            && p != ".."
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    matches!(repo.split_once('/'), Some((owner, name)) if part(owner) && part(name))
}

fn valid_ref(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(['-', '/'])
        && !name.ends_with(['/', '.'])
        && !name.contains("..")
        && !name.contains("//")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
}

fn valid_commit(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// No `@` (no user or password), no `?`, `#`, `&` or `=` (no query or fragment tokens), and no whitespace (no text).
fn valid_source_link(link: &str) -> bool {
    !link.is_empty()
        && link
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | ':' | '/' | '-'))
}

/// The SHA-256 of the request without `submission_id` and `start`, with object keys sorted, null members dropped and the defaults
/// `status: backlog` and `mode: automated` left out, so a retry that spells the same request differently still matches.
fn fingerprint(map: &Map<String, Value>) -> String {
    let mut normalized = Map::new();
    for (key, value) in map {
        let default = match key.as_str() {
            // Save and Save and start are one submission: switching between them answers the same task.
            "submission_id" | "start" => true,
            "status" => value == "backlog",
            "mode" => value == "automated",
            _ => value.is_null(),
        };
        if !default {
            normalized.insert(key.clone(), value.clone());
        }
    }
    let mut canonical = String::new();
    write_canonical(&mut canonical, &Value::Object(normalized));
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(canonical.as_bytes()) {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn write_canonical(out: &mut String, value: &Value) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                write_canonical(out, &map[key]);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(out, item);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// Who may submit `draft` for Project `project`, checked before the create transaction because it asks the Host.
///
/// - A submission ID is scoped to an identified caller.
/// - A draft with a source link is a private-thread draft: only a caller with Hub access, never a restricted task
///   instance, may record one, as only such a caller reads it back.
/// - A named `repo` must be the Project's own GitHub repository.
///
/// Answers who the caller is, which keys the submission: a node keeps its submissions when it is renamed, and one that
/// takes its name has none of them.
pub(crate) async fn authorize(
    host: &dyn Host,
    caller: &Caller,
    project: i64,
    draft: &Draft,
) -> Result<String, Refusal> {
    let scope = caller.node_id().map(str::to_owned);
    if draft.submission.is_some() && scope.is_none() {
        return Err(Refusal::new(
            403,
            "peer.identity_unknown",
            "A submission ID needs an identified caller.",
        ));
    }
    let provenance = draft.provenance.as_ref();
    if provenance.is_some_and(|p| p.source_link.is_some()) && !host.hub_access(caller).await? {
        return Err(Refusal::new(
            403,
            "node_access.required",
            "Saving a draft with a source link needs Hub access; a task instance cannot submit one.",
        ));
    }
    if let Some(repo) = provenance.and_then(|p| p.repo.as_deref()) {
        let project_repo = host
            .project_by_id(project)
            .await?
            .and_then(|p| p.github_repository);
        if !project_repo.is_some_and(|own| own.eq_ignore_ascii_case(repo)) {
            return Err(Refusal::new(
                422,
                "tasks.repository_mismatch",
                format!("repo: {repo} is not the repository of Project {project}."),
            ));
        }
    }
    Ok(scope.unwrap_or_default())
}

/// A converted draft keeps the original submission digest. Prove the new checklist
/// is the exact conversion, then check every other member against that digest.
/// The old parser stored the default directory even when the caller omitted it.
fn converted_replay(map: &Map<String, Value>, raw: &str, recorded: &str) -> bool {
    const MAX_DEFAULTS: usize = 8;
    let Ok(Value::Array(commands)) = serde_json::from_str(raw) else {
        return false;
    };
    let Some(converted) = crate::objective::convert(&commands) else {
        return false;
    };
    let mut original = map.clone();
    let Some(Value::Array(mut items)) = original.remove("objectives") else {
        return false;
    };
    // These are the only optional defaults of a converted command objective.
    for item in &mut items {
        if let Some(fields) = item.as_object_mut() {
            fields.entry("checked").or_insert(json!(false));
            fields.entry("directory").or_insert(json!("."));
        }
    }
    if json!(converted) != Value::Array(items) {
        return false;
    }
    // Storage erased the presence bit for each default directory separately.
    // Always support the caller's original spelling and both uniform spellings.
    // Bound the extra compatibility work inside the create transaction when a
    // client has expanded all defaults. Every variant must match the full digest.
    let defaults: Vec<_> = commands
        .iter()
        .enumerate()
        .filter_map(|(index, command)| (command["directory"] == ".").then_some(index))
        .collect();
    original.insert("deliverables".into(), Value::Array(commands));
    let mut matches = |include: &dyn Fn(usize, usize) -> bool| {
        for (bit, &index) in defaults.iter().enumerate() {
            let item = &mut original["deliverables"][index];
            if include(bit, index) {
                item["directory"] = json!(".");
            } else if let Some(fields) = item.as_object_mut() {
                fields.remove("directory");
            }
        }
        fingerprint(&original) == recorded
    };
    if matches(&|_, _| true)
        || matches(&|_, _| false)
        || matches(&|_, index| map["objectives"][index].get("directory").is_some())
    {
        return true;
    }
    defaults.len() <= MAX_DEFAULTS
        && (1..(1 << defaults.len()) - 1).any(|mask| matches(&|bit, _| mask & (1 << bit) != 0))
}

/// The task an earlier submission of `id` by the node `caller` (its identity) created, or a conflict when it was another request.
pub(crate) async fn replay(
    caller: &str,
    id: Uuid,
    fingerprint: &str,
    map: &Map<String, Value>,
) -> Result<Option<i64>, Refusal> {
    let Some(row) = sql(
        "SELECT s.task_id, s.fingerprint, CASE WHEN t.objectives IS NOT NULL THEN t.deliverables END
         FROM task_submissions s JOIN tasks t ON t.id=s.task_id WHERE s.caller=?1 AND s.submission_id=?2",
    )?
    .bind(caller)
    .bind(id.to_string())
    .select_one()
    .await
    .map_err(store::Error::from)?
    else {
        return Ok(None);
    };
    let task: i64 = row.try_get(0).map_err(store::Error::from)?;
    let recorded: String = row.try_get(1).map_err(store::Error::from)?;
    let legacy: Option<String> = row.try_get(2).map_err(store::Error::from)?;
    if recorded == fingerprint || legacy.is_some_and(|raw| converted_replay(map, &raw, &recorded)) {
        Ok(Some(task))
    } else {
        Err(Refusal::conflict(
            "tasks.submission_conflict",
            "This submission_id was already used for a different request. Use a new submission_id for a new draft.",
        )
        .with_details(json!({"task_id": task})))
    }
}

/// Records where the new task's brief came from, in the create transaction.
pub(crate) async fn record_provenance(
    task: i64,
    p: &Provenance,
    now: DateTime<Utc>,
) -> Result<(), Refusal> {
    sql(
        "INSERT INTO task_provenance (task_id, repo, base_ref, base_commit, excluded_changes, source_link, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?
    .bind(task)
    .bind(p.repo.as_deref())
    .bind(p.base_ref.as_deref())
    .bind(p.base_commit.as_deref())
    .bind(json!(p.excluded_changes).to_string())
    .bind(p.source_link.as_deref())
    .bind(ts(now))
    .statement()
    .await
    .map_err(store::Error::from)?;
    Ok(())
}

/// Records the new task's provenance and submission, in the create transaction.
pub(crate) async fn record(
    task: i64,
    caller: &str,
    draft: &Draft,
    now: DateTime<Utc>,
) -> Result<(), Refusal> {
    if let Some(provenance) = &draft.provenance {
        record_provenance(task, provenance, now).await?;
    }
    if let Some(id) = draft.submission {
        sql(
            "INSERT INTO task_submissions (caller, submission_id, fingerprint, task_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?
        .bind(caller)
        .bind(id.to_string())
        .bind(&draft.fingerprint)
        .bind(task)
        .bind(ts(now))
        .statement()
        .await
        .map_err(store::Error::from)?;
    }
    Ok(())
}

/// Save and start for draft task `task`, in the create transaction:
/// records `start_requested_at`, keeping the first request's time. The task stays in `backlog` with no `ready_at`.
///
/// Only a `backlog` task records it: a task that has since moved to `todo` already has its start queued, and an ended
/// task stays ended. Answers whether this call recorded the request.
pub(crate) async fn start(task: i64) -> Result<bool, Refusal> {
    let Some(row) = store::get(task).await? else {
        return Ok(false);
    };
    if crate::tasks::status_of(&row)? != crate::model::TaskStatus::Backlog {
        return Ok(false);
    }
    let requested = store::start_record(task)
        .await?
        .is_some_and(|binding| binding.requested);
    if !requested {
        crate::lifecycle::record_start_request(task).await?;
    }
    crate::tasks::promote_after_commit(task).await?;
    Ok(!requested)
}

/// The base a draft's brief was previewed against, as the start's base recheck reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PreviewedBase {
    pub repo: Option<String>,
    pub base_ref: Option<String>,
    pub base_commit: Option<String>,
}

/// The previewed base of task `task`'s draft, or `None` for a task saved without provenance.
pub(crate) async fn previewed_base(task: i64) -> Result<Option<PreviewedBase>, Refusal> {
    let Some(row) =
        sql("SELECT repo, base_ref, base_commit FROM task_provenance WHERE task_id = ?1")?
            .bind(task)
            .select_one()
            .await
            .map_err(store::Error::from)?
    else {
        return Ok(None);
    };
    Ok(Some(PreviewedBase {
        repo: row.try_get(0).map_err(store::Error::from)?,
        base_ref: row.try_get(1).map_err(store::Error::from)?,
        base_commit: row.try_get(2).map_err(store::Error::from)?,
    }))
}

/// Whether a view shows the private source link: only to a caller with Hub access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceLink {
    Shown,
    Hidden,
}

/// A task's provenance as `task:show` shows it, or null.
pub(crate) async fn view(task: i64, source: SourceLink) -> Result<Value, Refusal> {
    Ok(shown(
        of_tasks(&store::id_list(&[task])).await?.get(&task),
        source,
    ))
}

/// The provenance of each task in the JSON list `ids` that recorded one, in one query.
pub(crate) async fn of_tasks(ids: &str) -> store::Result<HashMap<i64, Provenance>> {
    sql(
        "SELECT task_id, repo, base_ref, base_commit, excluded_changes, source_link FROM task_provenance
         WHERE task_id IN (SELECT value FROM json_each(?1))",
    )?
    .bind(ids)
    .select()
    .await?
    .iter()
    .map(|row| {
        let excluded: Option<String> = row.try_get(4)?;
        Ok((
            row.try_get(0)?,
            Provenance {
                repo: row.try_get(1)?,
                base_ref: row.try_get(2)?,
                base_commit: row.try_get(3)?,
                excluded_changes: serde_json::from_str(&excluded.unwrap_or_default())
                    .unwrap_or_default(),
                source_link: row.try_get(5)?,
            },
        ))
    })
    .collect()
}

pub(crate) fn shown(provenance: Option<&Provenance>, source: SourceLink) -> Value {
    provenance.map_or(Value::Null, |p| {
        json!({
            "repo": p.repo,
            "base_ref": p.base_ref,
            "base_commit": p.base_commit,
            "excluded_changes": p.excluded_changes,
            "source_link": p.source_link.as_ref().filter(|_| source == SourceLink::Shown),
        })
    })
}

#[cfg(test)]
mod tests;
