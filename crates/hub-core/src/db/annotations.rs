//! Canonical Hub annotations (`annotations`, `annotation_project_sequences`, `annotation_tombstones`,
//! `annotation_requests`): the store behind the Hub annotation API. It works whether or not Tasks is enabled.
//!
//! A row keeps its capture source, current owner, display binding, destination and temporary claimant apart. Only the
//! owner thread sees a row: every read and write here is filtered by the `(environment, thread)` that asks, and a row
//! another thread owns answers exactly as a row that does not exist. No count, conflict or replay names it.
//!
//! Intake is idempotent on two levels, both in the one transaction that allocates the Project's next number, inserts
//! the row and stores the request receipt:
//!
//! - A caller's request key with the normalized request fingerprint. The same key with another fingerprint is a
//!   conflict; with the same one it replays.
//! - The capture itself, `(capture_environment_id, capture_id)`, with the fingerprint of its immutable content. It
//!   holds across request keys, reassignment and removal: the same capture replays, comes back as moved, or as removed
//!   (a tombstone keeps its identity), and the same capture ID with other content is a conflict.
//!
//! A key's receipt names the capture, never a stored response, so a replay reads the row as it is now, through the
//! caller's visibility.
//!
//! An explicit task archive ends the raw capture context of every annotation bound to the Task or one of its subtasks
//! ([`purge_archived`]): it records their IDs in `archived_annotation_tasks`, empties each payload to `{}` and queues
//! each screenshot file in `annotation_purge_files` for the store to unlink after the commit. The comment, summary,
//! status, identity and request receipts stay. From then on every write that names an archived Task, as the row's
//! binding or as a reassignment's new one, is refused as archived.
//!
//! The display binding's `attempt_id` names a Tasks conversation row (`task_agent_conversations`) that this crate does
//! not own. Each write and read asks [`Attempts`] whether it still exists; a missing row is no binding.

mod delivery;
pub(crate) use delivery::Resend;

use std::future::Future;

use chrono::{DateTime, Utc};
use laravel::db::Row;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{Result, opt_time, sql, time, ts};

/// A host registration makes the node's pending annotations and task events eligible immediately.
pub async fn node_registered(node: String) {
    Resend::Node(node).after_commit().await;
}

/// The thread that owns an annotation, in the Conn environment it lives in. A thread id is unique only within its
/// environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Owner {
    pub environment_id: String,
    pub thread_id: String,
}

/// Where an annotation is shown: a Task and one of its attempts (a `task_agent_conversations` row).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Binding {
    pub task_id: Option<i64>,
    pub attempt_id: Option<i64>,
}

/// An annotation's workflow state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Todo,
    InProgress,
    Done,
}

impl Status {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::InProgress => "in_progress",
            Self::Done => "done",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "todo" => Ok(Self::Todo),
            "in_progress" => Ok(Self::InProgress),
            "done" => Ok(Self::Done),
            other => Err(laravel::Error::msg(format!(
                "stored annotation status {other:?}"
            ))),
        }
    }
}

/// What a client captured, as the API validated and normalized it. Never changed after intake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capture {
    /// The Conn environment the capture came from.
    pub environment_id: String,
    /// The client's ID for this capture, unique within its environment.
    pub capture_id: String,
    pub surface: String,
    pub comment: String,
    /// Every other captured field (origin, element, geometry, metadata), as a JSON object.
    pub payload: Map<String, Value>,
}

/// Only an explicit request changes the idempotency fingerprint. An Instance caller
/// also gets delivery when it sends the same body it used before delivery existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerNotification {
    None,
    Automatic,
    Requested,
}

/// One annotation to accept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAnnotation {
    pub notification: OwnerNotification,
    pub screenshot_expected: bool,
    pub capture: Capture,
    /// The authenticated caller that sent it.
    pub created_by: String,
    pub owner: Owner,
    /// The destination the resolver answered at intake.
    pub project_id: i64,
    pub instance_id: Option<i64>,
    pub binding: Binding,
}

/// A caller-scoped request key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestKey {
    pub caller: String,
    pub key: String,
}

/// One annotation as its owner sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Annotation {
    pub screenshot_state: String,
    pub id: i64,
    pub project_id: i64,
    pub instance_id: Option<i64>,
    pub number: i64,
    pub revision: i64,
    pub status: Status,
    pub comment: String,
    pub payload: Map<String, Value>,
    pub summary: Option<String>,
    pub question: bool,
    pub surface: String,
    pub capture_environment_id: String,
    pub capture_id: String,
    pub created_by: String,
    pub owner: Owner,
    /// `attempt_id` only while its Tasks row exists.
    pub binding: Binding,
    pub claimant_thread_id: Option<String>,
    pub claimed_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Whether a display binding's attempt still exists. The Tasks extension answers when it is enabled; [`NoTasks`]
/// otherwise.
pub trait Attempts: Sync {
    /// Whether `attempt_id` names a Tasks conversation row, of `task_id` when one is given.
    fn exists(
        &self,
        task_id: Option<i64>,
        attempt_id: i64,
    ) -> impl Future<Output = Result<bool>> + Send;
}

/// Tasks is disabled: no attempt exists, so no annotation carries one.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoTasks;

impl Attempts for NoTasks {
    async fn exists(&self, _task_id: Option<i64>, _attempt_id: i64) -> Result<bool> {
        Ok(false)
    }
}

/// Whether an explicit task archive ended `task_id` (a parent or a subtask). No Task is never archived.
pub async fn task_archived(task_id: Option<i64>) -> Result<bool> {
    let Some(task_id) = task_id else {
        return Ok(false);
    };
    let archived: Option<i64> = sql("SELECT 1 FROM archived_annotation_tasks WHERE task_id = ?1")?
        .bind(task_id)
        .scalar()
        .await?;
    Ok(archived.is_some())
}

/// Whether `owner`'s annotation `id` is bound to an archived Task. A row `owner` does not own answers `false`, so the
/// caller's own visibility check answers for it.
async fn bound_to_archived(id: i64, owner: &Owner) -> Result<bool> {
    let task_id: Option<Option<i64>> = sql(
        "SELECT task_id FROM annotations WHERE id = ?1 AND owner_environment_id = ?2 AND owner_thread_id = ?3",
    )?
    .bind(id)
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .scalar()
    .await?;
    task_archived(task_id.flatten()).await
}

/// The binding with its attempt dropped when the attempt's row is gone.
async fn checked(binding: Binding, attempts: &impl Attempts) -> Result<Binding> {
    let attempt_id = match binding.attempt_id {
        Some(attempt) if attempts.exists(binding.task_id, attempt).await? => Some(attempt),
        _ => None,
    };
    Ok(Binding {
        task_id: binding.task_id,
        attempt_id,
    })
}

/// JSON text with every object's keys in order, whatever the map type, so equal values hash alike.
fn canonical(value: &Value) -> String {
    match value {
        Value::Object(fields) => {
            let mut keys: Vec<&String> = fields.keys().collect();
            keys.sort();
            let body: Vec<String> = keys
                .into_iter()
                .map(|key| format!("{}:{}", Value::from(key.as_str()), canonical(&fields[key])))
                .collect();
            format!("{{{}}}", body.join(","))
        }
        Value::Array(items) => {
            let body: Vec<String> = items.iter().map(canonical).collect();
            format!("[{}]", body.join(","))
        }
        other => other.to_string(),
    }
}

fn sha256(value: &Value) -> String {
    format!("{:x}", Sha256::digest(canonical(value).as_bytes()))
}

/// The fingerprint of a capture's immutable content.
///
/// Live rows, tombstones and request receipts keep only the digest, and a comment or payload may have changed since, so
/// none can be computed again: a change to these inputs turns every replay of an earlier capture into a conflict.
#[must_use]
pub fn capture_fingerprint(capture: &Capture) -> String {
    sha256(&json!({
        "surface": capture.surface,
        "comment": capture.comment,
        "payload": capture.payload,
    }))
}

/// The fingerprint of a whole request: the capture and everything the client chose for it. The destination is left
/// out: the resolver derives it from the capture.
#[must_use]
pub fn request_fingerprint(new: &NewAnnotation) -> String {
    let mut request = json!({
        "capture_environment_id": new.capture.environment_id,
        "capture_id": new.capture.capture_id,
        "capture": capture_fingerprint(&new.capture),
        "owner_environment_id": new.owner.environment_id,
        "owner_thread_id": new.owner.thread_id,
        "task_id": new.binding.task_id,
        "attempt_id": new.binding.attempt_id,
    });
    // Preserve existing request keys for intakes with the defaults.
    if new.notification == OwnerNotification::Requested {
        request["notify_owner"] = json!(true);
    }
    if new.screenshot_expected {
        request["screenshot"] = json!("expected");
    }
    sha256(&request)
}

macro_rules! columns {
    () => {
        "id, project_id, instance_id, number, revision, status, comment, payload, summary, question, surface,
         capture_environment_id, capture_id, created_by, owner_environment_id, owner_thread_id, task_id, attempt_id,
         claimant_thread_id, claimed_at, completed_at, created_at, updated_at, screenshot_state"
    };
}

/// A row as stored, before its binding is checked.
fn row(r: &Row) -> Result<Annotation> {
    let payload: String = r.try_get(7)?;
    let payload = match serde_json::from_str(&payload) {
        Ok(Value::Object(fields)) => fields,
        _ => {
            return Err(laravel::Error::msg(
                "stored annotation payload is no object",
            ));
        }
    };
    Ok(Annotation {
        id: r.try_get(0)?,
        project_id: r.try_get(1)?,
        instance_id: r.try_get(2)?,
        number: r.try_get(3)?,
        revision: r.try_get(4)?,
        status: Status::parse(&r.try_get::<String>(5)?)?,
        comment: r.try_get(6)?,
        payload,
        summary: r.try_get(8)?,
        question: r.try_get::<i64>(9)? != 0,
        surface: r.try_get(10)?,
        capture_environment_id: r.try_get(11)?,
        capture_id: r.try_get(12)?,
        created_by: r.try_get(13)?,
        owner: Owner {
            environment_id: r.try_get(14)?,
            thread_id: r.try_get(15)?,
        },
        binding: Binding {
            task_id: r.try_get(16)?,
            attempt_id: r.try_get(17)?,
        },
        claimant_thread_id: r.try_get(18)?,
        claimed_at: opt_time(r, 19)?,
        completed_at: opt_time(r, 20)?,
        created_at: time(r, 21)?,
        updated_at: time(r, 22)?,
        screenshot_state: r.try_get(23)?,
    })
}

/// The row as its owner sees it: with its binding checked.
async fn seen(r: &Row, attempts: &impl Attempts) -> Result<Annotation> {
    let mut annotation = row(r)?;
    annotation.binding = checked(annotation.binding, attempts).await?;
    Ok(annotation)
}

/// `id` as `owner` sees it, if `owner` owns it.
async fn visible(id: i64, owner: &Owner, attempts: &impl Attempts) -> Result<Option<Annotation>> {
    match sql(concat!(
        "SELECT ",
        columns!(),
        " FROM annotations WHERE id = ?1 AND owner_environment_id = ?2 AND owner_thread_id = ?3"
    ))?
    .bind(id)
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .select_one()
    .await?
    {
        Some(r) => Ok(Some(seen(&r, attempts).await?)),
        None => Ok(None),
    }
}

/// The answer to an intake. Only `Created` and `Replayed` carry a row, and only one the asking owner owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intake {
    Created(Annotation),
    /// The capture was accepted before and the asking owner still owns it.
    Replayed(Annotation),
    /// The capture was accepted before and another thread owns it now.
    Moved,
    /// The capture was accepted and removed since: it is not created again.
    Removed,
    /// The request key was used before for another request.
    KeyConflict,
    /// The capture ID was used before for other content.
    CaptureConflict,
    /// The binding names an archived Task.
    Archived,
}

/// Where a known capture stands, as the asking owner may learn it.
async fn known_capture(
    capture: &Capture,
    fingerprint: &str,
    owner: &Owner,
    attempts: &impl Attempts,
) -> Result<Option<Intake>> {
    let live = sql(concat!(
        "SELECT ",
        columns!(),
        ", capture_fingerprint FROM annotations WHERE capture_environment_id = ?1 AND capture_id = ?2"
    ))?
    .bind(&capture.environment_id)
    .bind(&capture.capture_id)
    .select_one()
    .await?;
    if let Some(r) = live {
        if r.try_get::<String>(24)? != fingerprint {
            return Ok(Some(Intake::CaptureConflict));
        }
        let annotation = seen(&r, attempts).await?;
        return Ok(Some(if annotation.owner == *owner {
            Intake::Replayed(annotation)
        } else {
            Intake::Moved
        }));
    }
    let removed: Option<String> = sql("SELECT capture_fingerprint FROM annotation_tombstones
         WHERE capture_environment_id = ?1 AND capture_id = ?2")?
    .bind(&capture.environment_id)
    .bind(&capture.capture_id)
    .scalar()
    .await?;
    Ok(removed.map(|stored| {
        if stored == fingerprint {
            Intake::Removed
        } else {
            Intake::CaptureConflict
        }
    }))
}

async fn store_receipt(
    key: &RequestKey,
    fingerprint: &str,
    capture: &Capture,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("INSERT INTO annotation_requests (caller, key, fingerprint, capture_environment_id, capture_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?
    .bind(&key.caller)
    .bind(&key.key)
    .bind(fingerprint)
    .bind(&capture.environment_id)
    .bind(&capture.capture_id)
    .bind(ts(now))
    .statement()
    .await?;
    Ok(())
}

/// Accepts `new` once: allocates its Project's next number, inserts the row and stores `key`'s receipt in one
/// transaction, or answers what an earlier request with the same key or capture left. A refused or failed intake
/// writes nothing, and no number is used up.
pub async fn intake(
    new: &NewAnnotation,
    key: Option<&RequestKey>,
    attempts: &impl Attempts,
    now: DateTime<Utc>,
) -> Result<Intake> {
    let capture_print = capture_fingerprint(&new.capture);
    let request_print = request_fingerprint(new);
    super::transaction(async |_| {
        if task_archived(new.binding.task_id).await? {
            return Ok(Intake::Archived);
        }
        if let Some(key) = key {
            let stored: Option<String> =
                sql("SELECT fingerprint FROM annotation_requests WHERE caller = ?1 AND key = ?2")?
                    .bind(&key.caller)
                    .bind(&key.key)
                    .scalar()
                    .await?;
            if let Some(stored) = stored {
                if stored != request_print {
                    return Ok(Intake::KeyConflict);
                }
                // The receipt's capture is gone without a tombstone only when its Project was deleted.
                return Ok(
                    known_capture(&new.capture, &capture_print, &new.owner, attempts)
                        .await?
                        .unwrap_or(Intake::Removed),
                );
            }
        }
        if let Some(known) =
            known_capture(&new.capture, &capture_print, &new.owner, attempts).await?
        {
            if let (Some(key), Intake::Replayed(_) | Intake::Moved | Intake::Removed) = (key, &known)
            {
                store_receipt(key, &request_print, &new.capture, now).await?;
            }
            return Ok(known);
        }

        let number: i64 = sql(
            "INSERT INTO annotation_project_sequences (project_id, last_number) VALUES (?1, 1)
             ON CONFLICT (project_id) DO UPDATE SET last_number = last_number + 1
             RETURNING last_number",
        )?
        .bind(new.project_id)
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("annotation sequence gave no number"))?;
        let binding = checked(new.binding, attempts).await?;
        let payload = Value::Object(new.capture.payload.clone()).to_string();
        let id: i64 = sql(
            "INSERT INTO annotations (project_id, instance_id, number, revision, status, comment, payload, surface,
                 capture_environment_id, capture_id, capture_fingerprint, created_by, owner_environment_id,
                 owner_thread_id, task_id, attempt_id, created_at, updated_at, screenshot_state)
             VALUES (?1, ?2, ?3, 1, 'todo', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15, ?16)
             RETURNING id",
        )?
        .bind(new.project_id)
        .bind(new.instance_id)
        .bind(number)
        .bind(&new.capture.comment)
        .bind(payload)
        .bind(&new.capture.surface)
        .bind(&new.capture.environment_id)
        .bind(&new.capture.capture_id)
        .bind(&capture_print)
        .bind(&new.created_by)
        .bind(&new.owner.environment_id)
        .bind(&new.owner.thread_id)
        .bind(binding.task_id)
        .bind(binding.attempt_id)
        .bind(ts(now))
        .bind(if new.screenshot_expected { "expected" } else { "none" })
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("INSERT RETURNING gave no id"))?;
        if let Some(key) = key {
            store_receipt(key, &request_print, &new.capture, now).await?;
        }
        record_change(id, new.project_id, &new.owner, now).await?;
        let created = visible(id, &new.owner, attempts)
            .await?
            .ok_or_else(|| laravel::Error::msg("inserted annotation missing"))?;
        if new.notification != OwnerNotification::None {
            delivery::replace(&created, now).await?;
        }
        Ok(Intake::Created(created))
    })
    .await
}

/// Which of its annotations an owner lists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Filter {
    pub project_id: Option<i64>,
    pub status: Option<Status>,
    /// Only the annotations filed for this Instance: set for an Instance caller.
    pub instance_id: Option<i64>,
}

/// The Instance annotation `id` was filed for, live or removed, whoever owns it: `None` when no such annotation was
/// ever kept, `Some(None)` when it has no Instance. Only narrows an Instance caller's view; never shown.
pub async fn instance_of(id: i64) -> Result<Option<Option<i64>>> {
    sql("SELECT instance_id FROM annotations WHERE id = ?1
         UNION ALL SELECT instance_id FROM annotation_tombstones WHERE annotation_id = ?1
         LIMIT 1")?
    .bind(id)
    .scalar()
    .await
}

/// The annotations `owner` owns, by Project and number. Nothing another thread owns is read.
pub async fn list(
    owner: &Owner,
    filter: Filter,
    attempts: &impl Attempts,
) -> Result<Vec<Annotation>> {
    let rows = sql(concat!(
        "SELECT ",
        columns!(),
        " FROM annotations WHERE owner_environment_id = ?1 AND owner_thread_id = ?2
          AND (?3 IS NULL OR project_id = ?3) AND (?4 IS NULL OR status = ?4)
          AND (?5 IS NULL OR instance_id = ?5)
          ORDER BY project_id, number"
    ))?
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .bind(filter.project_id)
    .bind(filter.status.map(Status::as_str))
    .bind(filter.instance_id)
    .select()
    .await?;
    let mut annotations = Vec::with_capacity(rows.len());
    for r in &rows {
        annotations.push(seen(r, attempts).await?);
    }
    Ok(annotations)
}

/// `id` as `owner` sees it, if `owner` owns it.
pub async fn get(id: i64, owner: &Owner, attempts: &impl Attempts) -> Result<Option<Annotation>> {
    visible(id, owner, attempts).await
}

/// The answer to a claim, release or completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transition {
    Done(Box<Annotation>),
    /// No such annotation, or another thread owns it: the two are never told apart.
    NotFound,
    /// The annotation is in another status than the change needs.
    Conflict(Status),
    /// Another thread holds the claim. Its holder is not named.
    NotHolder,
    /// The annotation is bound to an archived Task.
    Archived,
    /// A question release without its text.
    Invalid,
}

/// Why a visible annotation refused a change: its status, or another claimant.
async fn refusal(id: i64, owner: &Owner, claimant: &str) -> Result<Transition> {
    let current = sql("SELECT status, claimant_thread_id FROM annotations
         WHERE id = ?1 AND owner_environment_id = ?2 AND owner_thread_id = ?3")?
    .bind(id)
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .select_one()
    .await?;
    let Some(r) = current else {
        return Ok(Transition::NotFound);
    };
    let status = Status::parse(&r.try_get::<String>(0)?)?;
    let holder: Option<String> = r.try_get(1)?;
    Ok(match holder {
        Some(holder) if holder != claimant => Transition::NotHolder,
        _ => Transition::Conflict(status),
    })
}

/// Claims `id` for `claimant`, in one statement: from `todo` only, and only in `owner`'s scope. A retry by the thread
/// that holds the claim answers the claimed annotation unchanged; any other claimant of an `in_progress` annotation
/// is `NotHolder`.
pub async fn claim(
    id: i64,
    owner: &Owner,
    claimant: &str,
    attempts: &impl Attempts,
    now: DateTime<Utc>,
) -> Result<Transition> {
    super::transaction(async |_| {
        if bound_to_archived(id, owner).await? {
            return Ok(Transition::Archived);
        }
        let claimed = sql(
            "UPDATE annotations SET status = 'in_progress', claimant_thread_id = ?4, claimed_at = ?5,
                 completed_at = NULL, summary = CASE WHEN question = 1 THEN NULL ELSE summary END, question = 0,
                 revision = revision + 1, updated_at = ?5
             WHERE id = ?1 AND owner_environment_id = ?2 AND owner_thread_id = ?3 AND status = 'todo'",
        )?
        .bind(id)
        .bind(&owner.environment_id)
        .bind(&owner.thread_id)
        .bind(claimant)
        .bind(ts(now))
        .update()
        .await?;
        let current = visible(id, owner, attempts).await?;
        if let (Some(a), true) = (&current, claimed > 0) {
            record_change(id, a.project_id, owner, now).await?;
        }
        Ok(match current {
            None => Transition::NotFound,
            Some(a) if claimed > 0 => Transition::Done(Box::new(a)),
            Some(a) if a.claimant_thread_id.as_deref() == Some(claimant) => {
                Transition::Done(Box::new(a))
            }
            Some(_) => refusal(id, owner, claimant).await?,
        })
    })
    .await
}

/// Whose claim a release or completion may end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimCheck<'a> {
    /// Only this thread's claim: another holder is `NotHolder`.
    HeldBy(&'a str),
    /// Whichever claim the annotation holds, as its owner frees a stuck claim.
    Any,
}

impl ClaimCheck<'_> {
    fn holder(self) -> Option<String> {
        match self {
            Self::HeldBy(thread) => Some(thread.to_owned()),
            Self::Any => None,
        }
    }
}

/// Why a visible annotation refused a release or completion that `check` names.
async fn refused(id: i64, owner: &Owner, check: ClaimCheck<'_>) -> Result<Transition> {
    match check {
        ClaimCheck::HeldBy(claimant) => refusal(id, owner, claimant).await,
        ClaimCheck::Any => {
            let status: Option<String> = sql(
                "SELECT status FROM annotations WHERE id = ?1 AND owner_environment_id = ?2 AND owner_thread_id = ?3",
            )?
            .bind(id)
            .bind(&owner.environment_id)
            .bind(&owner.thread_id)
            .scalar()
            .await?;
            match status {
                Some(status) => Ok(Transition::Conflict(Status::parse(&status)?)),
                None => Ok(Transition::NotFound),
            }
        }
    }
}

/// A trimmed text, or `None` when it is blank.
fn text(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}

/// What a release leaves on the annotation: a summary, and whether it is a question to answer before the work goes on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Release<'a> {
    /// Trimmed; blank is none. Without one the annotation keeps its summary.
    pub summary: Option<&'a str>,
    /// Needs a non-blank `summary`: the question itself.
    pub question: bool,
}

/// Gives a claim on `id` back: `in_progress` to `todo`, with `release`'s summary (or the one it had) and question flag.
/// A `todo` annotation answers unchanged; a `done` one is a conflict. A question without its text is refused before
/// the store is read, as [`Transition::Invalid`].
pub async fn release(
    id: i64,
    owner: &Owner,
    check: ClaimCheck<'_>,
    release: Release<'_>,
    attempts: &impl Attempts,
    now: DateTime<Utc>,
) -> Result<Transition> {
    let summary = text(release.summary);
    if release.question && summary.is_none() {
        return Ok(Transition::Invalid);
    }
    super::transaction(async |_| {
        if bound_to_archived(id, owner).await? {
            return Ok(Transition::Archived);
        }
        let released = sql(
            "UPDATE annotations SET status = 'todo', claimant_thread_id = NULL, claimed_at = NULL,
                 completed_at = NULL, summary = COALESCE(?6, summary), question = ?7,
                 revision = revision + 1, updated_at = ?5
             WHERE id = ?1 AND owner_environment_id = ?2 AND owner_thread_id = ?3
               AND status = 'in_progress' AND (?4 IS NULL OR claimant_thread_id = ?4)",
        )?
        .bind(id)
        .bind(&owner.environment_id)
        .bind(&owner.thread_id)
        .bind(check.holder())
        .bind(ts(now))
        .bind(summary)
        .bind(i64::from(release.question))
        .update()
        .await?;
        let current = visible(id, owner, attempts).await?;
        if let (Some(a), true) = (&current, released > 0) {
            record_change(id, a.project_id, owner, now).await?;
        }
        Ok(match current {
            None => Transition::NotFound,
            Some(a) if released > 0 || a.status == Status::Todo => Transition::Done(Box::new(a)),
            Some(_) => refused(id, owner, check).await?,
        })
    })
    .await
}

/// Finishes a claim on `id`: `in_progress` to `done`, with `summary` trimmed (or the one it had). A `done` annotation
/// answers unchanged; a `todo` one is a conflict.
pub async fn complete(
    id: i64,
    owner: &Owner,
    check: ClaimCheck<'_>,
    summary: Option<&str>,
    attempts: &impl Attempts,
    now: DateTime<Utc>,
) -> Result<Transition> {
    let summary = text(summary);
    super::transaction(async |_| {
        if bound_to_archived(id, owner).await? {
            return Ok(Transition::Archived);
        }
        let completed = sql(
            "UPDATE annotations SET status = 'done', claimant_thread_id = NULL, completed_at = ?5,
                 summary = COALESCE(?6, summary), question = 0, revision = revision + 1, updated_at = ?5
             WHERE id = ?1 AND owner_environment_id = ?2 AND owner_thread_id = ?3
               AND status = 'in_progress' AND (?4 IS NULL OR claimant_thread_id = ?4)",
        )?
        .bind(id)
        .bind(&owner.environment_id)
        .bind(&owner.thread_id)
        .bind(check.holder())
        .bind(ts(now))
        .bind(summary)
        .update()
        .await?;
        let current = visible(id, owner, attempts).await?;
        if let (Some(a), true) = (&current, completed > 0) {
            record_change(id, a.project_id, owner, now).await?;
        }
        Ok(match current {
            None => Transition::NotFound,
            Some(a) if completed > 0 || a.status == Status::Done => Transition::Done(Box::new(a)),
            Some(_) => refused(id, owner, check).await?,
        })
    })
    .await
}

/// A comment edit, a missing screenshot report, or both.
#[derive(Debug, Clone, Copy)]
pub struct Patch<'a> {
    pub comment: Option<&'a str>,
    pub screenshot_missing: bool,
}

/// The answer to an annotation edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    /// The annotation after the patch.
    Edited(Box<Annotation>),
    /// No such annotation, or another thread owns it.
    NotFound,
    /// The annotation changed since `expected_revision`; it is answered as the owner sees it now.
    Stale(Box<Annotation>),
    /// The annotation is `done`: its comment no longer changes. Answered as the owner sees it now.
    Finished(Box<Annotation>),
    /// The comment is blank once trimmed.
    Blank,
    /// The annotation is bound to an archived Task.
    Archived,
}

/// A screenshot report, like an upload, releases the original revision without editing the comment.
pub async fn edit(
    id: i64,
    owner: &Owner,
    expected_revision: i64,
    patch: Patch<'_>,
    attempts: &impl Attempts,
    now: DateTime<Utc>,
) -> Result<Edit> {
    let comment = patch.comment.map(str::trim);
    if comment == Some("") {
        return Ok(Edit::Blank);
    }
    super::transaction(async |_| {
        if bound_to_archived(id, owner).await? {
            return Ok(Edit::Archived);
        }
        let edited = sql("UPDATE annotations SET comment = coalesce(?5, comment),
                revision = revision + (?5 IS NOT NULL), updated_at = ?6,
                screenshot_state = CASE WHEN ?7 AND screenshot_state = 'expected'
                                        THEN 'missing' ELSE screenshot_state END
             WHERE id = ?1 AND owner_environment_id = ?2 AND owner_thread_id = ?3 AND revision = ?4
               AND (?5 IS NULL OR status <> 'done')
               AND (?5 IS NOT NULL OR (?7 AND screenshot_state = 'expected'))")?
        .bind(id)
        .bind(&owner.environment_id)
        .bind(&owner.thread_id)
        .bind(expected_revision)
        .bind(comment)
        .bind(ts(now))
        .bind(patch.screenshot_missing)
        .update()
        .await?;
        let Some(a) = visible(id, owner, attempts).await? else {
            return Ok(Edit::NotFound);
        };
        if edited > 0 {
            if patch.screenshot_missing {
                delivery::release(id, now).await?;
            }
            record_change(id, a.project_id, owner, now).await?;
            return Ok(Edit::Edited(Box::new(a)));
        }
        Ok(if comment.is_some() && a.status == Status::Done {
            Edit::Finished(Box::new(a))
        } else if a.revision != expected_revision {
            Edit::Stale(Box::new(a))
        } else {
            // A repeated or late report cannot undo an upload.
            Edit::Edited(Box::new(a))
        })
    })
    .await
}

/// The answer to a reassignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reassign {
    /// The annotation as its new owner sees it.
    Reassigned(Annotation),
    /// No such annotation, or the old owner named does not own it.
    NotFound,
    /// The annotation changed since `expected_revision`; it is answered as the old owner sees it now.
    Stale(Annotation),
    /// The annotation is bound to an archived Task, or the new binding names one.
    Archived,
}

/// Moves `id` from `from` to `to` with a new display binding, if it is still at `expected_revision`. Its capture
/// source, destination and number are kept; a claim on it ends (`in_progress` goes back to `todo`) in the same
/// statement. The API checks access to both owners first.
pub async fn reassign(
    id: i64,
    from: &Owner,
    expected_revision: i64,
    to: &Owner,
    binding: Binding,
    attempts: &impl Attempts,
    now: DateTime<Utc>,
) -> Result<Reassign> {
    super::transaction(async |_| {
        if task_archived(binding.task_id).await? || bound_to_archived(id, from).await? {
            return Ok(Reassign::Archived);
        }
        let binding = checked(binding, attempts).await?;
        let moved = sql(
            "UPDATE annotations SET owner_environment_id = ?5, owner_thread_id = ?6, task_id = ?7, attempt_id = ?8,
                 status = CASE WHEN status = 'in_progress' THEN 'todo' ELSE status END,
                 claimant_thread_id = NULL, claimed_at = NULL, revision = revision + 1, updated_at = ?9
             WHERE id = ?1 AND owner_environment_id = ?2 AND owner_thread_id = ?3 AND revision = ?4",
        )?
        .bind(id)
        .bind(&from.environment_id)
        .bind(&from.thread_id)
        .bind(expected_revision)
        .bind(&to.environment_id)
        .bind(&to.thread_id)
        .bind(binding.task_id)
        .bind(binding.attempt_id)
        .bind(ts(now))
        .update()
        .await?;
        if moved > 0 {
            let Some(a) = visible(id, to, attempts).await? else {
                return Ok(Reassign::NotFound);
            };
            // The old owner sees it leave and the new one sees it arrive; one invalidation covers both.
            log_change(id, a.project_id, from, now).await?;
            if to != from {
                log_change(id, a.project_id, to, now).await?;
            }
            crate::realtime::annotation_invalidated().await?;
            delivery::replace(&a, now).await?;
            return Ok(Reassign::Reassigned(a));
        }
        Ok(visible(id, from, attempts)
            .await?
            .map_or(Reassign::NotFound, Reassign::Stale))
    })
    .await
}

/// The answer to a removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removal {
    Removed,
    /// `owner` removed it before.
    AlreadyRemoved,
    /// No such annotation, or another thread owns it (or removed it).
    NotFound,
}

/// Removes `id` from `owner`'s annotations and keeps a tombstone of its capture, in one transaction. Its number is
/// never used again, and the same capture is never accepted again. Its screenshot row goes with it, and the file is
/// queued in `annotation_purge_files`: drain the store after the commit.
pub async fn remove(id: i64, owner: &Owner, now: DateTime<Utc>) -> Result<Removal> {
    super::transaction(async |_| {
        let tombstoned = sql(
            "INSERT INTO annotation_tombstones (annotation_id, project_id, instance_id, number,
                 capture_environment_id, capture_id, capture_fingerprint, owner_environment_id, owner_thread_id,
                 removed_at)
             SELECT id, project_id, instance_id, number, capture_environment_id, capture_id, capture_fingerprint,
                 owner_environment_id, owner_thread_id, ?4
             FROM annotations WHERE id = ?1 AND owner_environment_id = ?2 AND owner_thread_id = ?3",
        )?
        .bind(id)
        .bind(&owner.environment_id)
        .bind(&owner.thread_id)
        .bind(ts(now))
        .update()
        .await?;
        if tombstoned > 0 {
            let project_id: i64 =
                sql("SELECT project_id FROM annotation_tombstones WHERE annotation_id = ?1")?
                    .bind(id)
                    .scalar()
                    .await?
                    .ok_or_else(|| laravel::Error::msg("inserted tombstone missing"))?;
            sql("INSERT OR IGNORE INTO annotation_purge_files (storage_key, created_at)
                 SELECT storage_key, ?2 FROM annotation_assets WHERE annotation_id = ?1")?
            .bind(id)
            .bind(ts(now))
            .statement()
            .await?;
            sql("DELETE FROM annotations WHERE id = ?1")?
                .bind(id)
                .delete()
                .await?;
            record_change(id, project_id, owner, now).await?;
            return Ok(Removal::Removed);
        }
        let before: Option<i64> = sql("SELECT 1 FROM annotation_tombstones
             WHERE annotation_id = ?1 AND owner_environment_id = ?2 AND owner_thread_id = ?3")?
        .bind(id)
        .bind(&owner.environment_id)
        .bind(&owner.thread_id)
        .scalar()
        .await?;
        Ok(if before.is_some() {
            Removal::AlreadyRemoved
        } else {
            Removal::NotFound
        })
    })
    .await
}

/// What a task archive purge changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Purge {
    /// Annotations whose payload was emptied or whose screenshot was dropped.
    pub annotations: usize,
    /// Screenshot files queued for the store to unlink.
    pub files: usize,
}

/// Ends the raw capture context of every annotation bound to one of `task_ids`, the archived parent and each of its
/// subtasks, in one transaction (a savepoint inside the caller's): records each ID as archived, empties each payload
/// to `{}`, queues each screenshot's file in `annotation_purge_files` and deletes its row. The comment, summary,
/// status, identity, binding and request receipts stay. Repeating it changes nothing more. Never touches a file: drain
/// the store once the caller's transaction commits.
pub async fn purge_archived(task_ids: &[i64], now: DateTime<Utc>) -> Result<Purge> {
    super::transaction(async |_| {
        let mut purge = Purge::default();
        let mut touched = Vec::new();
        for &task_id in task_ids {
            sql("INSERT OR IGNORE INTO archived_annotation_tasks (task_id, archived_at) VALUES (?1, ?2)")?
                .bind(task_id)
                .bind(ts(now))
                .statement()
                .await?;
            touched.extend(
                sql("SELECT id, project_id, owner_environment_id, owner_thread_id FROM annotations
                     WHERE task_id = ?1
                       AND (payload <> '{}' OR screenshot_state <> 'none' OR id IN (SELECT annotation_id FROM annotation_assets))")?
                .bind(task_id)
                .select()
                .await?,
            );
            let queued = sql("INSERT OR IGNORE INTO annotation_purge_files (storage_key, created_at)
                 SELECT a.storage_key, ?2 FROM annotation_assets a JOIN annotations n ON n.id = a.annotation_id
                 WHERE n.task_id = ?1")?
            .bind(task_id)
            .bind(ts(now))
            .update()
            .await?;
            purge.files += usize::try_from(queued).unwrap_or(0);
            sql("DELETE FROM annotation_assets WHERE annotation_id IN (SELECT id FROM annotations WHERE task_id = ?1)")?
                .bind(task_id)
                .delete()
                .await?;
            sql("UPDATE annotations SET payload = '{}', screenshot_state = 'none', revision = revision + 1, updated_at = ?2
                 WHERE task_id = ?1 AND (payload <> '{}' OR screenshot_state <> 'none')")?
            .bind(task_id)
            .bind(ts(now))
            .update()
            .await?;
        }
        for r in &touched {
            let owner = Owner {
                environment_id: r.try_get(2)?,
                thread_id: r.try_get(3)?,
            };
            log_change(r.try_get(0)?, r.try_get(1)?, &owner, now).await?;
        }
        purge.annotations = touched.len();
        if !touched.is_empty() {
            crate::realtime::annotation_invalidated().await?;
        }
        Ok(purge)
    })
    .await
}

/// How long the change log keeps a change. A cursor older than this is answered with the whole list again.
pub const CHANGE_RETENTION: chrono::Duration = chrono::Duration::days(7);

/// Logs the change (see [`log_change`]) and queues one opaque `annotation.invalidated` for after the commit. Called
/// in the transaction that makes the change, so a rolled-back change neither advances the sequence nor sends the event.
/// The event's JetStream sequence is the transport's replay position, never this change sequence.
pub async fn record_change(
    id: i64,
    project_id: i64,
    owner: &Owner,
    now: DateTime<Utc>,
) -> Result<()> {
    log_change(id, project_id, owner, now).await?;
    crate::realtime::annotation_invalidated().await
}

/// Takes the next change sequence and logs that `owner`'s view of annotation `id`, in `project_id`, changed, without
/// queueing an event: for a transaction that logs several changes and queues one invalidation itself. Called in the
/// transaction that makes the change, so the sequence advances exactly when it commits; the Hub's one writer
/// connection commits changes in sequence order. Prunes changes older than [`CHANGE_RETENTION`] and raises the floor
/// past them.
async fn log_change(id: i64, project_id: i64, owner: &Owner, now: DateTime<Utc>) -> Result<()> {
    let seq: i64 =
        sql("UPDATE annotation_change_cursor SET head = head + 1 WHERE id = 1 RETURNING head")?
            .scalar()
            .await?
            .ok_or_else(|| laravel::Error::msg("annotation change cursor missing"))?;
    sql("INSERT INTO annotation_changes (seq, annotation_id, project_id, owner_environment_id, owner_thread_id,
             changed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?
    .bind(seq)
    .bind(id)
    .bind(project_id)
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .bind(ts(now))
    .statement()
    .await?;
    let expired = sql("SELECT max(seq) FROM annotation_changes WHERE changed_at < ?1")?
        .bind(ts(now - CHANGE_RETENTION))
        .scalar::<Option<i64>>()
        .await?
        .flatten();
    if let Some(expired) = expired {
        sql("DELETE FROM annotation_changes WHERE seq <= ?1")?
            .bind(expired)
            .delete()
            .await?;
        sql("UPDATE annotation_change_cursor SET floor = max(floor, ?1) WHERE id = 1")?
            .bind(expired)
            .statement()
            .await?;
    }
    Ok(())
}

/// Record an upload in the transaction that attached the asset.
pub(crate) async fn screenshot_stored(id: i64, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE annotations SET screenshot_state = 'stored' WHERE id = ?1")?
        .bind(id)
        .update()
        .await?;
    delivery::release(id, now).await?;
    record_owner_change(id, now).await
}

/// Logs a change for the current owner of `id`, if it exists.
pub async fn record_owner_change(id: i64, now: DateTime<Utc>) -> Result<()> {
    let current = sql(
        "SELECT project_id, owner_environment_id, owner_thread_id FROM annotations WHERE id = ?1",
    )?
    .bind(id)
    .select_one()
    .await?;
    if let Some(r) = current {
        let owner = Owner {
            environment_id: r.try_get(1)?,
            thread_id: r.try_get(2)?,
        };
        record_change(id, r.try_get(0)?, &owner, now).await?;
    }
    Ok(())
}

/// What a removed or cleared destination takes from its annotations' owners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination {
    /// The Project and, by cascade, its annotations are about to be deleted.
    Project(i64),
    /// The Instance is about to be deleted, which clears its annotations' `instance_id`.
    Instance(i64),
}

/// Logs a change for every annotation `destination` holds, before the delete that changes them by cascade. Called in
/// the deleting transaction.
pub async fn record_destination_change(destination: Destination, now: DateTime<Utc>) -> Result<()> {
    let rows = match destination {
        Destination::Project(project_id) => sql(
            "SELECT id, project_id, owner_environment_id, owner_thread_id FROM annotations WHERE project_id = ?1",
        )?
        .bind(project_id),
        Destination::Instance(instance_id) => sql(
            "SELECT id, project_id, owner_environment_id, owner_thread_id FROM annotations WHERE instance_id = ?1",
        )?
        .bind(instance_id),
    }
    .select()
    .await?;
    for r in &rows {
        let owner = Owner {
            environment_id: r.try_get(2)?,
            thread_id: r.try_get(3)?,
        };
        log_change(r.try_get(0)?, r.try_get(1)?, &owner, now).await?;
    }
    if !rows.is_empty() {
        crate::realtime::annotation_invalidated().await?;
    }
    Ok(())
}

/// The change log's bounds and the Hub's cursor key, read in the refresh's transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeLog {
    /// The last change sequence handed out.
    pub head: i64,
    /// The highest sequence pruned: a cursor below it is answered with the whole list again.
    pub floor: i64,
    /// A random key this Hub made once, so a cursor's scope fingerprint names nothing the caller cannot already see
    /// and a cursor from another Hub's database never matches.
    key: String,
}

/// The change log's bounds now.
pub async fn change_log() -> Result<ChangeLog> {
    let r = sql("SELECT head, floor, key FROM annotation_change_cursor WHERE id = 1")?
        .select_one()
        .await?
        .ok_or_else(|| laravel::Error::msg("annotation change cursor missing"))?;
    Ok(ChangeLog {
        head: r.try_get(0)?,
        floor: r.try_get(1)?,
        key: r.try_get(2)?,
    })
}

/// Each annotation `owner`'s view changed after sequence `after`, once, with its Project: oldest change first.
pub async fn changed_since(owner: &Owner, after: i64) -> Result<Vec<(i64, i64)>> {
    sql(
        "SELECT annotation_id, project_id, min(seq) AS first FROM annotation_changes
         WHERE owner_environment_id = ?1 AND owner_thread_id = ?2 AND seq > ?3
         GROUP BY annotation_id, project_id ORDER BY first",
    )?
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .bind(after)
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

/// The Projects `owner` holds annotations in, in order.
pub async fn owner_projects(owner: &Owner) -> Result<Vec<i64>> {
    sql("SELECT DISTINCT project_id FROM annotations
         WHERE owner_environment_id = ?1 AND owner_thread_id = ?2 ORDER BY project_id")?
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

/// What a refresh cursor is valid for: one owner, one filter, and the caller's reach. A cursor read with another scope
/// is refused, so a client whose access changed reads the whole list again instead of keeping rows it no longer
/// reaches or missing rows it reaches again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorScope<'a> {
    pub owner: &'a Owner,
    pub filter: Filter,
    /// The Projects among `owner`'s annotations the caller does not reach, in order.
    pub unreached: &'a [i64],
}

/// The longest cursor accepted; anything longer is not one this Hub wrote.
const CURSOR_MAX: usize = 64;

fn scope_fingerprint(log: &ChangeLog, scope: &CursorScope<'_>) -> String {
    let mut fields = json!({
        "key": log.key,
        "owner_environment_id": scope.owner.environment_id,
        "owner_thread_id": scope.owner.thread_id,
        "project_id": scope.filter.project_id,
        "status": scope.filter.status.map(Status::as_str),
        "unreached": scope.unreached,
    });
    // Only an Instance caller's scope names its Instance, so every other caller's cursor stays as it was.
    if let Some(instance_id) = scope.filter.instance_id {
        fields["instance_id"] = json!(instance_id);
    }
    let digest = sha256(&fields);
    digest[..16].to_owned()
}

/// The opaque cursor for a read of `scope` that saw every change up to `log.head`.
#[must_use]
pub fn cursor(log: &ChangeLog, scope: &CursorScope<'_>) -> String {
    format!("{}-{}", log.head, scope_fingerprint(log, scope))
}

/// The sequence `token` was read at, if it is a cursor this Hub wrote for `scope` and the change log still holds
/// every change after it. `None` asks for the whole list: a malformed or foreign cursor, one for another scope, one
/// ahead of the log (such as after a restore) or one older than its retained floor.
#[must_use]
pub fn resume_from(token: &str, log: &ChangeLog, scope: &CursorScope<'_>) -> Option<i64> {
    if token.len() > CURSOR_MAX {
        return None;
    }
    let (seq, fingerprint) = token.split_once('-')?;
    if seq.is_empty() || !seq.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seq: i64 = seq.parse().ok()?;
    (seq >= log.floor && seq <= log.head && fingerprint == scope_fingerprint(log, scope))
        .then_some(seq)
}

#[cfg(test)]
mod tests {
    mod resend;
    use super::*;
    use crate::db::projects::{ProjectFields, insert_project};

    async fn project(slug: &str, code: &str) -> i64 {
        insert_project(
            &ProjectFields {
                name: slug.into(),
                slug: slug.into(),
                code: code.into(),
                kind: "generic".into(),
                repository_url: None,
                repository_identity: None,
                source_access: "github_app".into(),
                default_branch: None,
                root: None,
                node: None,
                instructions: None,
                mail: orbit_proto::DevelopmentMail::default(),
                php_version: None,
                bun_version: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .id
    }

    fn owner(thread: &str) -> Owner {
        Owner {
            environment_id: "env-1".into(),
            thread_id: thread.into(),
        }
    }

    fn new(project_id: i64, capture_id: &str, comment: &str) -> NewAnnotation {
        let mut payload = Map::new();
        payload.insert("origin".into(), "https://shop.example.com".into());
        NewAnnotation {
            notification: OwnerNotification::None,
            screenshot_expected: false,
            capture: Capture {
                environment_id: "env-1".into(),
                capture_id: capture_id.into(),
                surface: "chrome".into(),
                comment: comment.into(),
                payload,
            },
            created_by: "node:conn-server".into(),
            owner: owner("t1"),
            project_id,
            instance_id: None,
            binding: Binding::default(),
        }
    }

    fn key(key: &str) -> RequestKey {
        RequestKey {
            caller: "node:conn-server".into(),
            key: key.into(),
        }
    }

    fn created(intake: Intake) -> Annotation {
        match intake {
            Intake::Created(a) => a,
            other => panic!("expected a created annotation, got {other:?}"),
        }
    }

    async fn count(table: &'static str) -> i64 {
        let query = match table {
            "annotations" => "SELECT count(*) FROM annotations",
            "annotation_requests" => "SELECT count(*) FROM annotation_requests",
            _ => "SELECT count(*) FROM annotation_tombstones",
        };
        sql(query).unwrap().scalar().await.unwrap().unwrap()
    }

    async fn pending() -> Annotation {
        let mut request = new(project("shop", "SHP").await, "cap", "Private");
        request.notification = OwnerNotification::Requested;
        request.screenshot_expected = true;
        created(intake(&request, None, &NoTasks, Utc::now()).await.unwrap())
    }

    async fn delivery_state() -> Option<String> {
        sql("SELECT state FROM annotation_deliveries")
            .unwrap()
            .scalar()
            .await
            .unwrap()
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn annotation_delivery_row_written_in_the_change_transaction() {
        crate::db::transaction(async |_| {
            let a = pending().await;
            assert_eq!(
                delivery_state().await.as_deref(),
                Some("waiting_screenshot")
            );
            edit(
                a.id,
                &a.owner,
                a.revision,
                Patch {
                    comment: None,
                    screenshot_missing: true,
                },
                &NoTasks,
                Utc::now(),
            )
            .await?;
            assert_eq!(delivery_state().await.as_deref(), Some("ready"));
            Ok(())
        })
        .await
        .unwrap();
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn annotation_delivery_rolled_back_change_writes_no_row() {
        let result: Result<()> = crate::db::transaction(async |_| {
            pending().await;
            assert!(delivery_state().await.is_some());
            Err(laravel::Error::msg("rollback"))
        })
        .await;
        assert!(result.is_err());
        assert_eq!(delivery_state().await, None);
        assert_eq!(count("annotations").await, 0);
    }

    async fn moved(a: &Annotation) {
        assert!(matches!(
            reassign(
                a.id,
                &a.owner,
                a.revision,
                &owner("t2"),
                Binding::default(),
                &NoTasks,
                Utc::now()
            )
            .await
            .unwrap(),
            Reassign::Reassigned(_)
        ));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn annotation_delivery_reassignment_replaces_pending() {
        let a = pending().await;
        moved(&a).await;
        let rows = sql("SELECT revision, thread_id, state FROM annotation_deliveries")
            .unwrap()
            .select()
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].try_get::<i64>(0).unwrap(), a.revision + 1);
        assert_eq!(rows[0].try_get::<String>(1).unwrap(), "t2");
        assert_eq!(rows[0].try_get::<String>(2).unwrap(), "waiting_screenshot");
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn annotation_delivery_removal_cancels_pending() {
        let a = pending().await;
        remove(a.id, &a.owner, Utc::now()).await.unwrap();
        assert_eq!(delivery_state().await, None);
    }

    fn call(a: Annotation) -> orbit_proto::rpc::AnnotationDeliver {
        orbit_proto::rpc::AnnotationDeliver {
            instance_id: None,
            environment_id: a.owner.environment_id,
            thread_id: a.owner.thread_id,
            annotation_id: a.id,
            revision: a.revision,
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn annotation_delivery_stale_ack_is_ignored() {
        use orbit_proto::rpc::AnnotationDeliverReply;
        crate::db::transaction(async |_| {
            let a = pending().await;
            moved(&a).await;
            delivery::release(a.id, Utc::now()).await?;
            let mut request = call(a);
            let ack = Ok(AnnotationDeliverReply { posted: false });
            delivery::acknowledge(&request, ack.clone()).await?;
            request.revision += 1;
            delivery::acknowledge(&request, ack.clone()).await?;
            assert_eq!(delivery_state().await.as_deref(), Some("ready"));
            request.thread_id = "t2".into();
            delivery::acknowledge(&request, ack).await?;
            assert_eq!(delivery_state().await.as_deref(), Some("delivered"));
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn refusal(message: &str, state: &str) {
        crate::db::transaction(async |_| {
            let a = pending().await;
            delivery::release(a.id, Utc::now()).await?;
            delivery::acknowledge(&call(a), Err(message.to_owned())).await?;
            assert_eq!(delivery_state().await.as_deref(), Some(state));
            Ok(())
        })
        .await
        .unwrap();
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn annotation_delivery_thread_missing_is_permanent() {
        refusal("conn.thread_missing: removed", "failed").await;
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn annotation_delivery_annotation_missing_is_permanent() {
        refusal("conn.annotation_missing", "failed").await;
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn annotation_delivery_unknown_kind_stays_pending() {
        refusal("rpc.unknown: annotation.deliver", "ready").await;
    }

    #[test]
    fn annotation_delivery_pending_survives_restart() {
        use laravel::crypt::{Cipher, Encrypter};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        for first in [true, false] {
            let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
            let app = crate::testing::file_builder(&path, &key, agent).create();
            laravel::testing::__run(app.scope(async || {
                crate::app::migrate().await.unwrap();
                if first {
                    pending().await;
                }
                assert_eq!(
                    delivery_state().await.as_deref(),
                    Some("waiting_screenshot")
                );
            }));
        }
    }

    /// Attempt 7 exists; nothing else does.
    struct OnlySeven;

    impl Attempts for OnlySeven {
        async fn exists(&self, _task_id: Option<i64>, attempt_id: i64) -> Result<bool> {
            Ok(attempt_id == 7)
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn concurrent_identical_intake_creates_one_annotation_and_replays_the_other() {
        let p = project("shop", "SHP").await;
        let request = new(p, "cap-1", "Fix the button");
        let k1 = key("k1");
        let (a, b) = tokio::join!(
            intake(&request, Some(&k1), &NoTasks, Utc::now()),
            intake(&request, Some(&k1), &NoTasks, Utc::now()),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        let (first, second) = match (a, b) {
            (Intake::Created(c), Intake::Replayed(r))
            | (Intake::Replayed(r), Intake::Created(c)) => (c, r),
            other => panic!("expected one created and one replayed, got {other:?}"),
        };
        assert_eq!(first, second);
        assert_eq!(first.number, 1);
        assert_eq!(count("annotations").await, 1);

        // Another request key for the same capture replays too, and is remembered.
        let replay = intake(&request, Some(&key("k2")), &NoTasks, Utc::now())
            .await
            .unwrap();
        assert_eq!(replay, Intake::Replayed(first.clone()));
        assert_eq!(count("annotation_requests").await, 2);

        // Numbers continue per Project.
        let next = created(
            intake(&new(p, "cap-2", "Another"), None, &NoTasks, Utc::now())
                .await
                .unwrap(),
        );
        assert_eq!(next.number, 2);
        let other = project("blog", "BLG").await;
        let elsewhere = created(
            intake(
                &new(other, "cap-3", "Elsewhere"),
                None,
                &NoTasks,
                Utc::now(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(elsewhere.number, 1);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn reused_keys_and_capture_ids_with_other_content_conflict() {
        let p = project("shop", "SHP").await;
        created(
            intake(
                &new(p, "cap-1", "Fix the button"),
                Some(&key("k1")),
                &NoTasks,
                Utc::now(),
            )
            .await
            .unwrap(),
        );
        // The same key for another request.
        let reused_key = intake(
            &new(p, "cap-9", "Other"),
            Some(&key("k1")),
            &NoTasks,
            Utc::now(),
        )
        .await
        .unwrap();
        assert_eq!(reused_key, Intake::KeyConflict);
        // The same capture ID with other content, under a fresh key and with none.
        let changed = new(p, "cap-1", "Changed comment");
        for k in [Some(key("k2")), None] {
            let reused = intake(&changed, k.as_ref(), &NoTasks, Utc::now())
                .await
                .unwrap();
            assert_eq!(reused, Intake::CaptureConflict);
        }
        // The payload counts as content whatever its key order.
        let mut reordered = new(p, "cap-1", "Fix the button");
        reordered.capture.payload =
            serde_json::from_str(r#"{"origin":"https://shop.example.com"}"#).unwrap();
        assert!(matches!(
            intake(&reordered, None, &NoTasks, Utc::now())
                .await
                .unwrap(),
            Intake::Replayed(_)
        ));
        assert_eq!(count("annotations").await, 1);
        assert_eq!(count("annotation_requests").await, 1);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn one_of_two_simultaneous_claimants_wins_and_siblings_see_nothing() {
        let p = project("shop", "SHP").await;
        let a = created(
            intake(&new(p, "cap-1", "Fix"), None, &NoTasks, Utc::now())
                .await
                .unwrap(),
        );
        let t1 = owner("t1");
        let (x, y) = tokio::join!(
            claim(a.id, &t1, "worker-a", &NoTasks, Utc::now()),
            claim(a.id, &t1, "worker-b", &NoTasks, Utc::now()),
        );
        let outcomes = [x.unwrap(), y.unwrap()];
        let won: Vec<_> = outcomes
            .iter()
            .filter_map(|o| match o {
                Transition::Done(a) => Some(a.claimant_thread_id.clone().unwrap()),
                _ => None,
            })
            .collect();
        assert_eq!(won.len(), 1);
        assert!(outcomes.contains(&Transition::NotHolder));
        let winner = won[0].clone();
        let loser = if winner == "worker-a" {
            "worker-b"
        } else {
            "worker-a"
        };

        // The winner's retry is answered; the loser cannot release or complete.
        assert!(matches!(
            claim(a.id, &t1, &winner, &NoTasks, Utc::now())
                .await
                .unwrap(),
            Transition::Done(_)
        ));
        assert_eq!(
            release(
                a.id,
                &t1,
                ClaimCheck::HeldBy(loser),
                Release::default(),
                &NoTasks,
                Utc::now()
            )
            .await
            .unwrap(),
            Transition::NotHolder
        );
        assert_eq!(
            complete(
                a.id,
                &t1,
                ClaimCheck::HeldBy(loser),
                None,
                &NoTasks,
                Utc::now()
            )
            .await
            .unwrap(),
            Transition::NotHolder
        );

        // A sibling thread learns nothing: not by list, claim, release, completion, reassignment or removal.
        let sibling = owner("t2");
        assert!(
            list(&sibling, Filter::default(), &NoTasks)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            claim(a.id, &sibling, "worker-c", &NoTasks, Utc::now())
                .await
                .unwrap(),
            Transition::NotFound
        );
        assert_eq!(
            release(
                a.id,
                &sibling,
                ClaimCheck::HeldBy(&winner),
                Release::default(),
                &NoTasks,
                Utc::now()
            )
            .await
            .unwrap(),
            Transition::NotFound
        );
        assert_eq!(
            complete(
                a.id,
                &sibling,
                ClaimCheck::HeldBy(&winner),
                None,
                &NoTasks,
                Utc::now()
            )
            .await
            .unwrap(),
            Transition::NotFound
        );
        assert_eq!(
            reassign(
                a.id,
                &sibling,
                1,
                &sibling,
                Binding::default(),
                &NoTasks,
                Utc::now()
            )
            .await
            .unwrap(),
            Reassign::NotFound
        );
        assert_eq!(
            remove(a.id, &sibling, Utc::now()).await.unwrap(),
            Removal::NotFound
        );

        let Transition::Done(done) = complete(
            a.id,
            &t1,
            ClaimCheck::HeldBy(&winner),
            Some("Fixed"),
            &NoTasks,
            Utc::now(),
        )
        .await
        .unwrap() else {
            panic!("the holder completes");
        };
        assert_eq!(done.status, Status::Done);
        assert_eq!(done.claimant_thread_id, None);
        assert_eq!(done.summary.as_deref(), Some("Fixed"));
        assert_eq!(
            claim(a.id, &t1, "worker-c", &NoTasks, Utc::now())
                .await
                .unwrap(),
            Transition::Conflict(Status::Done)
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_stale_reassignment_is_refused_and_a_claim_ends_with_its_owner() {
        let p = project("shop", "SHP").await;
        let a = created(
            intake(
                &new(p, "cap-1", "Fix"),
                Some(&key("k1")),
                &NoTasks,
                Utc::now(),
            )
            .await
            .unwrap(),
        );
        let (t1, t2, third) = (owner("t1"), owner("t2"), owner("third"));
        let Transition::Done(claimed) = claim(a.id, &t1, "worker", &NoTasks, Utc::now())
            .await
            .unwrap()
        else {
            panic!("claimed");
        };

        let (x, y) = tokio::join!(
            reassign(
                a.id,
                &t1,
                claimed.revision,
                &t2,
                Binding::default(),
                &NoTasks,
                Utc::now()
            ),
            reassign(
                a.id,
                &t1,
                claimed.revision,
                &third,
                Binding::default(),
                &NoTasks,
                Utc::now()
            ),
        );
        let (x, y) = (x.unwrap(), y.unwrap());
        let moved = match (&x, &y) {
            (Reassign::Reassigned(m), Reassign::NotFound)
            | (Reassign::NotFound, Reassign::Reassigned(m)) => m.clone(),
            other => panic!("expected one reassignment, got {other:?}"),
        };
        // The claim ended, the provenance stayed.
        assert_eq!(moved.status, Status::Todo);
        assert_eq!(moved.claimant_thread_id, None);
        assert_eq!(moved.number, a.number);
        assert_eq!(moved.capture_id, a.capture_id);
        assert_eq!(moved.created_by, a.created_by);
        assert_eq!(moved.revision, claimed.revision + 1);
        // Releasing a todo annotation answers it unchanged, as Conn Server does.
        assert_eq!(
            release(
                a.id,
                &moved.owner,
                ClaimCheck::HeldBy("worker"),
                Release::default(),
                &NoTasks,
                Utc::now()
            )
            .await
            .unwrap(),
            Transition::Done(Box::new(moved.clone()))
        );

        // The new owner's stale revision is answered with the row it can see.
        assert_eq!(
            reassign(
                a.id,
                &moved.owner,
                claimed.revision,
                &t1,
                Binding::default(),
                &NoTasks,
                Utc::now()
            )
            .await
            .unwrap(),
            Reassign::Stale(moved.clone())
        );
        // The capture's earlier owner replays it as moved, without the row.
        let replay = intake(
            &new(p, "cap-1", "Fix"),
            Some(&key("k1")),
            &NoTasks,
            Utc::now(),
        )
        .await
        .unwrap();
        assert_eq!(replay, Intake::Moved);
        assert!(
            list(&t1, Filter::default(), &NoTasks)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            list(
                &moved.owner,
                Filter {
                    project_id: Some(p),
                    status: Some(Status::Todo),
                    instance_id: None,
                },
                &NoTasks
            )
            .await
            .unwrap(),
            [moved]
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn an_attempt_binding_holds_only_while_its_tasks_row_exists() {
        let p = project("shop", "SHP").await;
        let mut bound = new(p, "cap-1", "Fix");
        bound.binding = Binding {
            task_id: Some(3),
            attempt_id: Some(7),
        };
        let a = created(intake(&bound, None, &OnlySeven, Utc::now()).await.unwrap());
        assert_eq!(a.binding.attempt_id, Some(7));
        // Read without Tasks, the binding has no attempt.
        let seen = get(a.id, &owner("t1"), &NoTasks).await.unwrap().unwrap();
        assert_eq!(
            seen.binding,
            Binding {
                task_id: Some(3),
                attempt_id: None
            }
        );

        // An attempt that does not exist is stored as no binding.
        let mut invalid = new(p, "cap-2", "Fix");
        invalid.binding.attempt_id = Some(8);
        let b = created(
            intake(&invalid, None, &OnlySeven, Utc::now())
                .await
                .unwrap(),
        );
        assert_eq!(b.binding.attempt_id, None);
        let stored: Option<bool> = sql("SELECT attempt_id IS NULL FROM annotations WHERE id = ?1")
            .unwrap()
            .bind(b.id)
            .scalar()
            .await
            .unwrap();
        assert_eq!(stored, Some(true));
        let Reassign::Reassigned(rebound) = reassign(
            b.id,
            &owner("t1"),
            b.revision,
            &owner("t1"),
            Binding {
                task_id: None,
                attempt_id: Some(9),
            },
            &OnlySeven,
            Utc::now(),
        )
        .await
        .unwrap() else {
            panic!("reassigned");
        };
        assert_eq!(rebound.binding, Binding::default());
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_removed_capture_stays_removed_and_its_number_is_never_reused() {
        let p = project("shop", "SHP").await;
        let request = new(p, "cap-1", "Fix");
        let a = created(
            intake(&request, Some(&key("k1")), &NoTasks, Utc::now())
                .await
                .unwrap(),
        );
        assert_eq!(
            remove(a.id, &owner("t1"), Utc::now()).await.unwrap(),
            Removal::Removed
        );
        assert_eq!(
            remove(a.id, &owner("t1"), Utc::now()).await.unwrap(),
            Removal::AlreadyRemoved
        );
        assert_eq!(
            remove(a.id, &owner("t2"), Utc::now()).await.unwrap(),
            Removal::NotFound
        );

        for k in [Some(key("k1")), Some(key("k2")), None] {
            assert_eq!(
                intake(&request, k.as_ref(), &NoTasks, Utc::now())
                    .await
                    .unwrap(),
                Intake::Removed
            );
        }
        assert_eq!(
            intake(
                &new(p, "cap-1", "Other content"),
                None,
                &NoTasks,
                Utc::now()
            )
            .await
            .unwrap(),
            Intake::CaptureConflict
        );
        assert_eq!(count("annotations").await, 0);
        assert_eq!(count("annotation_tombstones").await, 1);
        let next = created(
            intake(&new(p, "cap-2", "Fix"), None, &NoTasks, Utc::now())
                .await
                .unwrap(),
        );
        assert_eq!(next.number, 2);
        assert!(next.id > a.id);
    }

    /// A browser capture of `capture_id` as Conn Server sends it.
    fn browser(project_id: i64, capture_id: &str) -> NewAnnotation {
        let mut request = new(project_id, capture_id, "Fix");
        request.capture.surface = "conn_browser".into();
        request.screenshot_expected = true;
        request
    }

    /// The capture and request digests stored for [`browser`]'s `cap-1`.
    async fn digests() -> (String, String) {
        let row = sql(
            "SELECT a.capture_fingerprint, r.fingerprint FROM annotations a
             JOIN annotation_requests r ON r.capture_id = a.capture_id WHERE r.key = 'k1'",
        )
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .unwrap();
        (row.try_get(0).unwrap(), row.try_get(1).unwrap())
    }

    #[test]
    fn a_browser_capture_replays_and_stays_removed_across_restarts() {
        use laravel::crypt::{Cipher, Encrypter};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let app_key = Encrypter::generate_key(Cipher::Aes256Cbc);
        // Each call is the Hub after another restart.
        let hub = || {
            let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
            crate::testing::file_builder(&path, &app_key, agent).create()
        };
        // Other content under the used key, another key and none.
        let refuses_other_content = async |request: &NewAnnotation| {
            let (mut comment, mut payload, mut surface) =
                (request.clone(), request.clone(), request.clone());
            comment.capture.comment = "Other".into();
            payload.capture.payload.insert("x".into(), 1.into());
            surface.capture.surface = "chrome".into();
            for other in [comment, payload, surface] {
                for (k, answer) in [
                    (Some(key("k1")), Intake::KeyConflict),
                    (Some(key("k3")), Intake::CaptureConflict),
                    (None, Intake::CaptureConflict),
                ] {
                    let refused = intake(&other, k.as_ref(), &NoTasks, Utc::now()).await;
                    assert_eq!(refused.unwrap(), answer);
                }
            }
        };

        let app = hub();
        let (request, first) = laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let request = browser(project("shop", "SHP").await, "cap-1");
            let first = intake(&request, Some(&key("k1")), &NoTasks, Utc::now()).await;
            // Fixed, so a changed algorithm or input shows here before it breaks stored records.
            assert_eq!(
                digests().await,
                (
                    "e9899d732e8b1a798266f5fa69943b9c9958e997774f01492ad6f78bea4fe5f6".into(),
                    "c820cad86ca891330b7b815a41be11479b9b19fd31b77d9b1c4b7d6fe617f6a3".into()
                )
            );
            (request, created(first.unwrap()))
        }));
        drop(app);

        let app = hub();
        laravel::testing::__run(app.scope(async || {
            // The interrupted request again, then the same capture under another key.
            for k in ["k1", "k2"] {
                let again = intake(&request, Some(&key(k)), &NoTasks, Utc::now()).await;
                let Intake::Replayed(a) = again.unwrap() else {
                    panic!("{k} replays");
                };
                assert_eq!((a.id, a.surface.as_str()), (first.id, "conn_browser"));
                assert_eq!(a.screenshot_state, "expected", "its upload is still due");
            }
            refuses_other_content(&request).await;
            assert_eq!(count("annotations").await, 1);
            remove(first.id, &owner("t1"), Utc::now()).await.unwrap();
        }));
        drop(app);

        let app = hub();
        laravel::testing::__run(app.scope(async || {
            for k in [Some(key("k1")), Some(key("k2")), Some(key("k4")), None] {
                let again = intake(&request, k.as_ref(), &NoTasks, Utc::now()).await;
                assert_eq!(again.unwrap(), Intake::Removed);
            }
            refuses_other_content(&request).await;
            assert_eq!(count("annotations").await, 0);
            assert_eq!(count("annotation_tombstones").await, 1);
        }));
    }

    /// Records whose digests hash the surface's former name are refused, never replayed, duplicated or revived.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_browser_capture_with_a_pre_transition_digest_conflicts_without_a_duplicate() {
        let request = browser(project("shop", "SHP").await, "cap-1");
        let first = created(
            intake(&request, Some(&key("k1")), &NoTasks, Utc::now())
                .await
                .unwrap(),
        );
        for statement in [
            "UPDATE annotations
             SET capture_fingerprint = '3635a06016bcc6de2c9e663bd0e860a4d8e88960ca601645b39031f65cc83693'",
            "UPDATE annotation_requests
             SET fingerprint = '1b502094fbb9c71e6caab4039f563cb7da1b806153d8098131f8901fdcc8c7b0'",
        ] {
            assert_eq!(sql(statement).unwrap().update().await.unwrap(), 1);
        }
        let stored = digests().await;

        let refused = async || {
            for (k, answer) in [
                (Some(key("k1")), Intake::KeyConflict),
                (Some(key("k2")), Intake::CaptureConflict),
                (None, Intake::CaptureConflict),
            ] {
                let again = intake(&request, k.as_ref(), &NoTasks, Utc::now()).await;
                assert_eq!(again.unwrap(), answer);
            }
            assert_eq!(count("annotation_requests").await, 1);
        };
        refused().await;
        assert_eq!(count("annotations").await, 1);
        assert_eq!(digests().await, stored, "a refusal rewrites no record");

        // The tombstone takes the stored digest over.
        remove(first.id, &owner("t1"), Utc::now()).await.unwrap();
        refused().await;
        assert_eq!(count("annotations").await, 0);
        assert_eq!(count("annotation_tombstones").await, 1);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn an_edited_moved_or_removed_browser_capture_keeps_its_answer() {
        let p = project("shop", "SHP").await;
        let mut rows = Vec::new();
        for capture_id in ["edited", "moved", "removed"] {
            let request = browser(p, capture_id);
            rows.push(created(
                intake(&request, None, &NoTasks, Utc::now()).await.unwrap(),
            ));
        }
        let patch = Patch {
            comment: Some("Reworded"),
            screenshot_missing: false,
        };
        let now = Utc::now();
        edit(rows[0].id, &owner("t1"), 1, patch, &NoTasks, now)
            .await
            .unwrap();
        let (from, to, unbound) = (owner("t1"), owner("t2"), Binding::default());
        reassign(rows[1].id, &from, 1, &to, unbound, &NoTasks, now)
            .await
            .unwrap();
        remove(rows[2].id, &from, now).await.unwrap();

        let replay = async |id: &str| {
            intake(&browser(p, id), None, &NoTasks, Utc::now())
                .await
                .unwrap()
        };
        let Intake::Replayed(edited) = replay("edited").await else {
            panic!("the edited capture replays");
        };
        assert_eq!(
            (edited.id, edited.comment.as_str()),
            (rows[0].id, "Reworded")
        );
        assert_eq!(replay("moved").await, Intake::Moved);
        assert_eq!(replay("removed").await, Intake::Removed);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_failed_intake_gives_its_number_back_and_keeps_no_receipt() {
        let p = project("shop", "SHP").await;
        created(
            intake(&new(p, "cap-1", "Fix"), None, &NoTasks, Utc::now())
                .await
                .unwrap(),
        );
        // A row holds number 2 without the sequence knowing, so the next insert fails after the number is taken.
        sql("INSERT INTO annotations (project_id, number, revision, status, comment, payload, surface,
                 capture_environment_id, capture_id, capture_fingerprint, created_by, owner_environment_id,
                 owner_thread_id, created_at, updated_at)
             VALUES (?1, 2, 1, 'todo', 'x', '{}', 'chrome', 'env-1', 'planted', 'x', 'x', 'env-1', 'tx', 't', 't')")
        .unwrap()
        .bind(p)
        .statement()
        .await
        .unwrap();
        let _ = intake(
            &new(p, "cap-2", "Fix"),
            Some(&key("k2")),
            &NoTasks,
            Utc::now(),
        )
        .await
        .unwrap_err();
        let last: Option<i64> =
            sql("SELECT last_number FROM annotation_project_sequences WHERE project_id = ?1")
                .unwrap()
                .bind(p)
                .scalar()
                .await
                .unwrap();
        assert_eq!(last, Some(1));
        assert_eq!(count("annotation_requests").await, 0);
        assert_eq!(count("annotations").await, 2);
    }

    fn bound(project_id: i64, capture_id: &str, task_id: i64) -> NewAnnotation {
        let mut request = new(project_id, capture_id, "Fix");
        request.capture.payload = serde_json::from_str(
            r#"{"origin":"https://shop.example.com","app_bundle_id":"com.example","panel_id":"p1","details":{"x":1}}"#,
        )
        .unwrap();
        request.binding.task_id = Some(task_id);
        request
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn an_archive_scrubs_parent_and_subtask_payloads_and_keeps_the_rest() {
        let p = project("shop", "SHP").await;
        let t1 = owner("t1");
        // Task 10 is the parent, 11 its subtask, 12 another Task.
        let parent = created(
            intake(
                &bound(p, "cap-1", 10),
                Some(&key("k1")),
                &NoTasks,
                Utc::now(),
            )
            .await
            .unwrap(),
        );
        let subtask = created(
            intake(&bound(p, "cap-2", 11), None, &NoTasks, Utc::now())
                .await
                .unwrap(),
        );
        let other = created(
            intake(&bound(p, "cap-3", 12), None, &NoTasks, Utc::now())
                .await
                .unwrap(),
        );
        claim(parent.id, &t1, "w", &NoTasks, Utc::now())
            .await
            .unwrap();
        complete(
            parent.id,
            &t1,
            ClaimCheck::HeldBy("w"),
            Some("Fixed it"),
            &NoTasks,
            Utc::now(),
        )
        .await
        .unwrap();
        let before = change_log().await.unwrap().head;

        let purge = purge_archived(&[10, 11], Utc::now()).await.unwrap();
        assert_eq!(
            purge,
            Purge {
                annotations: 2,
                files: 0
            }
        );
        // Both owners' views changed; the other Task's did not.
        let mut touched = changed(&t1, before).await;
        touched.sort_unstable();
        assert_eq!(touched, [parent.id, subtask.id]);

        let scrubbed = get(parent.id, &t1, &NoTasks).await.unwrap().unwrap();
        assert!(scrubbed.payload.is_empty());
        assert_eq!(scrubbed.comment, "Fix");
        assert_eq!(scrubbed.summary.as_deref(), Some("Fixed it"));
        assert_eq!(scrubbed.status, Status::Done);
        assert_eq!(
            (
                scrubbed.number,
                scrubbed.binding.task_id,
                &scrubbed.capture_id
            ),
            (parent.number, Some(10), &parent.capture_id)
        );
        let stored: Option<String> = sql("SELECT payload FROM annotations WHERE id = ?1")
            .unwrap()
            .bind(subtask.id)
            .scalar()
            .await
            .unwrap();
        assert_eq!(stored.as_deref(), Some("{}"));
        assert_eq!(
            get(other.id, &t1, &NoTasks).await.unwrap().unwrap().payload,
            other.payload
        );
        assert_eq!(count("annotation_requests").await, 1);
        assert!(task_archived(Some(11)).await.unwrap());
        assert!(!task_archived(Some(12)).await.unwrap());
        assert!(!task_archived(None).await.unwrap());

        // Repeating the archive changes nothing more.
        let head = change_log().await.unwrap().head;
        assert_eq!(
            purge_archived(&[10, 11, 11], Utc::now()).await.unwrap(),
            Purge::default()
        );
        assert_eq!(change_log().await.unwrap().head, head);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn late_writes_naming_an_archived_parent_or_subtask_are_refused() {
        let p = project("shop", "SHP").await;
        let t1 = owner("t1");
        let parent = created(
            intake(&bound(p, "cap-1", 10), None, &NoTasks, Utc::now())
                .await
                .unwrap(),
        );
        let subtask = created(
            intake(&bound(p, "cap-2", 11), None, &NoTasks, Utc::now())
                .await
                .unwrap(),
        );
        let free = created(
            intake(&new(p, "cap-3", "Free"), None, &NoTasks, Utc::now())
                .await
                .unwrap(),
        );
        claim(subtask.id, &t1, "w", &NoTasks, Utc::now())
            .await
            .unwrap();
        purge_archived(&[10, 11], Utc::now()).await.unwrap();
        let head = change_log().await.unwrap().head;

        // Intake, even an identical retry of an earlier capture, is refused.
        for request in [bound(p, "cap-4", 11), bound(p, "cap-1", 10)] {
            assert_eq!(
                intake(&request, Some(&key("late")), &NoTasks, Utc::now())
                    .await
                    .unwrap(),
                Intake::Archived
            );
        }
        for id in [parent.id, subtask.id] {
            assert_eq!(
                claim(id, &t1, "w", &NoTasks, Utc::now()).await.unwrap(),
                Transition::Archived
            );
            assert_eq!(
                release(
                    id,
                    &t1,
                    ClaimCheck::HeldBy("w"),
                    Release::default(),
                    &NoTasks,
                    Utc::now()
                )
                .await
                .unwrap(),
                Transition::Archived
            );
            assert_eq!(
                complete(id, &t1, ClaimCheck::HeldBy("w"), None, &NoTasks, Utc::now())
                    .await
                    .unwrap(),
                Transition::Archived
            );
            // Out of an archived Task, to no Task.
            assert_eq!(
                reassign(
                    id,
                    &t1,
                    1,
                    &owner("t2"),
                    Binding::default(),
                    &NoTasks,
                    Utc::now()
                )
                .await
                .unwrap(),
                Reassign::Archived
            );
            // Another thread still learns nothing.
            assert_eq!(
                claim(id, &owner("t2"), "w", &NoTasks, Utc::now())
                    .await
                    .unwrap(),
                Transition::NotFound
            );
        }
        // Into an archived subtask.
        let into = Binding {
            task_id: Some(11),
            attempt_id: None,
        };
        assert_eq!(
            reassign(free.id, &t1, free.revision, &t1, into, &NoTasks, Utc::now())
                .await
                .unwrap(),
            Reassign::Archived
        );
        assert_eq!(change_log().await.unwrap().head, head);
        assert_eq!(count("annotation_requests").await, 0);
        let held = get(subtask.id, &t1, &NoTasks).await.unwrap().unwrap();
        assert_eq!(held.status, Status::InProgress);

        // A pin with no archived Task carries on.
        assert!(matches!(
            claim(free.id, &t1, "w", &NoTasks, Utc::now())
                .await
                .unwrap(),
            Transition::Done(_)
        ));
    }

    fn scope<'a>(owner: &'a Owner, unreached: &'a [i64]) -> CursorScope<'a> {
        CursorScope {
            owner,
            filter: Filter::default(),
            unreached,
        }
    }

    async fn changed(owner: &Owner, after: i64) -> Vec<i64> {
        changed_since(owner, after)
            .await
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn every_change_advances_the_cursor_for_each_owner_it_touches() {
        let p = project("shop", "SHP").await;
        let (t1, t2) = (owner("t1"), owner("t2"));
        let start = change_log().await.unwrap();
        let a = created(
            intake(&new(p, "cap-1", "Fix"), None, &NoTasks, Utc::now())
                .await
                .unwrap(),
        );
        let b = created(
            intake(&new(p, "cap-2", "Other"), None, &NoTasks, Utc::now())
                .await
                .unwrap(),
        );
        let after_intake = change_log().await.unwrap().head;
        assert_eq!(after_intake, start.head + 2);
        assert_eq!(changed(&t1, start.head).await, [a.id, b.id]);
        // A replay and a refused claim change nothing.
        intake(&new(p, "cap-1", "Fix"), None, &NoTasks, Utc::now())
            .await
            .unwrap();
        claim(a.id, &t2, "w", &NoTasks, Utc::now()).await.unwrap();
        assert_eq!(change_log().await.unwrap().head, after_intake);

        claim(a.id, &t1, "w", &NoTasks, Utc::now()).await.unwrap();
        assert_eq!(changed(&t1, after_intake).await, [a.id]);
        let claimed = change_log().await.unwrap().head;

        // A reassignment touches the old owner and the new one; the sibling it never reached sees nothing.
        let Reassign::Reassigned(moved) =
            reassign(a.id, &t1, 2, &t2, Binding::default(), &NoTasks, Utc::now())
                .await
                .unwrap()
        else {
            panic!("reassigned");
        };
        assert_eq!(moved.owner, t2);
        assert_eq!(changed(&t1, claimed).await, [a.id]);
        assert_eq!(changed(&t2, claimed).await, [a.id]);
        assert!(changed(&owner("third"), start.head).await.is_empty());

        // A removal is logged for its owner after the row is gone.
        let moved_at = change_log().await.unwrap().head;
        assert_eq!(
            remove(b.id, &t1, Utc::now()).await.unwrap(),
            Removal::Removed
        );
        assert_eq!(changed(&t1, moved_at).await, [b.id]);
        assert!(get(b.id, &t1, &NoTasks).await.unwrap().is_none());

        // Deleting the Project logs its remaining annotations for their owners.
        let removed_at = change_log().await.unwrap().head;
        crate::db::projects::delete_project(p).await.unwrap();
        assert_eq!(changed(&t2, removed_at).await, [a.id]);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_cursor_resumes_only_within_its_scope_and_the_retained_window() {
        let p = project("shop", "SHP").await;
        let t1 = owner("t1");
        let long_ago = Utc::now() - CHANGE_RETENTION - chrono::Duration::hours(1);
        let old = created(
            intake(&new(p, "cap-1", "Old"), None, &NoTasks, long_ago)
                .await
                .unwrap(),
        );
        let log = change_log().await.unwrap();
        let token = cursor(&log, &scope(&t1, &[]));
        assert_eq!(resume_from(&token, &log, &scope(&t1, &[])), Some(log.head));

        // Another owner, filter or reach, a foreign or malformed cursor, and one ahead of the log, resume nothing.
        assert_eq!(resume_from(&token, &log, &scope(&owner("t2"), &[])), None);
        assert_eq!(resume_from(&token, &log, &scope(&t1, &[p])), None);
        let filtered = CursorScope {
            filter: Filter {
                project_id: Some(p),
                status: None,
                instance_id: None,
            },
            ..scope(&t1, &[])
        };
        assert_eq!(resume_from(&token, &log, &filtered), None);
        // An Instance caller's scope is its own.
        let narrowed = CursorScope {
            filter: Filter {
                instance_id: Some(7),
                ..Filter::default()
            },
            ..scope(&t1, &[])
        };
        assert_eq!(resume_from(&token, &log, &narrowed), None);
        let ahead = format!("{}{}", log.head + 1, &token[token.find('-').unwrap()..]);
        for bad in [
            "",
            "x",
            "1",
            "-1-abc",
            "1-zz",
            ahead.as_str(),
            &"9".repeat(80),
        ] {
            assert_eq!(resume_from(bad, &log, &scope(&t1, &[])), None, "{bad}");
        }
        let foreign = ChangeLog {
            key: "another-hub".into(),
            ..log.clone()
        };
        assert_eq!(resume_from(&token, &foreign, &scope(&t1, &[])), None);

        // A change now prunes the one older than the retention window and raises the floor past the cursor.
        let initial = cursor(
            &ChangeLog {
                head: log.head - 1,
                ..log.clone()
            },
            &scope(&t1, &[]),
        );
        created(
            intake(&new(p, "cap-2", "New"), None, &NoTasks, Utc::now())
                .await
                .unwrap(),
        );
        let pruned = change_log().await.unwrap();
        assert_eq!(pruned.floor, log.head);
        assert_eq!(resume_from(&initial, &pruned, &scope(&t1, &[])), None);
        assert_eq!(
            resume_from(&token, &pruned, &scope(&t1, &[])),
            Some(log.head)
        );
        assert!(!changed(&t1, 0).await.contains(&old.id));
    }
}
