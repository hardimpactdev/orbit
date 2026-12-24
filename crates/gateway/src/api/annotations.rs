//! Canonical Hub annotations, held by the Gateway so every device and thread sees one numbered list per Project.
//!
//! - `POST /annotations` (`annotation:create`): accepts one capture for an owner thread. Its destination is never
//!   the client's choice: the request's `target` is resolved again with the `annotation:resolve-target` rules
//!   ([`resolver::resolve`]), in the same transaction that allocates the Project's next number. An optional
//!   `Idempotency-Key` replays the same request; the capture's own `(environment_id, capture_id)` replays it across
//!   keys, and a removed capture is never accepted again.
//! - `GET /annotations` (`annotation:list`): the annotations one owner thread holds, with an opaque `meta.cursor`.
//!   Sent back as `cursor`, it answers only what changed since: the changed rows as they are now and the IDs that left
//!   the thread's view (`meta.removed`: removed, reassigned away, out of the filter). A cursor that is malformed, from
//!   another owner, filter or Hub, older than the retained change log, or read before the caller's reach to the
//!   thread's Projects changed answers the whole list again with `meta.full_refresh_required`.
//! - `POST /annotations/{annotation}/claim` (`annotation:claim`): claims a `todo` annotation for a thread.
//! - `POST /annotations/{annotation}/reassign` (`annotation:reassign`): moves an annotation to another owner thread
//!   at an expected revision, ending any claim.
//! - `POST /annotations/{annotation}/complete` (`annotation:complete`): finishes a claimed annotation with an optional
//!   summary. A `done` annotation answers unchanged.
//! - `POST /annotations/{annotation}/release` (`annotation:release`): gives a claim back (`in_progress` to `todo`),
//!   with an optional summary, or a question whose text is the summary. A `todo` annotation answers unchanged.
//! - `PATCH /annotations/{annotation}` (`annotation:update`): replaces the comment, trimmed and non-blank, at an
//!   expected revision. A `done` annotation keeps its comment.
//! - `DELETE /annotations/{annotation}` (`annotation:delete`): removes an annotation and keeps its tombstone.
//! - `PUT /annotations/{annotation}/screenshot` (`annotation:screenshot:upload`): streams the annotation's one
//!   screenshot, at most 8 MiB of PNG, JPEG or WebP, into the Hub's screenshot store
//!   ([`orbit_gateway_core::objects::screenshots`]), outside the buffered JSON and idempotency path. The same bytes
//!   again (the same SHA-256) replay the stored screenshot; other bytes are a conflict, never a replacement.
//! - `GET /annotations/{annotation}/screenshot` (`annotation:screenshot:download`): the screenshot's bytes, so a
//!   consuming Station can keep a local copy. Every other answer carries its metadata only, never bytes.
//!
//! Every request names its owner thread, `(environment_id, thread_id)`, and needs the direct access edge to the
//! environment's serving node ([`access::thread_filing_access`]); the capture's environment and a reassignment's new
//! environment need it too. Claim, completion, release, comment edit and reassignment also need the stored destination Project
//! ([`access::allows_project`]), and a list leaves out the Projects the caller does not reach. A row another thread
//! owns answers exactly as a row that does not exist: no count, error, replay or conflict names it.
//!
//! An Instance caller ([`InstanceCaller`], vouched for by its node) is narrowed to its Instance on top of those checks:
//! every environment it names must be the Instance's own (any other answers `404` as a missing one does), what it files
//! goes to the Instance's Project and Instance, with `target` kept as capture context only, and it reaches only the
//! annotations filed for its Instance. It may leave out `capture.environment_id` (the Instance's environment) and the
//! owner thread: the Instance's root task thread then owns the annotation, bound to its task and attempt
//! (`409 annotations.owner_required` when the Instance runs no active task).

use std::collections::BTreeMap;
use std::time::Duration;

use axum::{
    Extension, Json,
    body::Body,
    extract::{
        Path, Query,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::container::Inject;
use laravel::http::middleware::{LimitBody, Timeout};
use orbit_gateway_core::objects::screenshots::{Attach, Fetch, IngestError, Mime};
use orbit_gateway_instances::api::annotations::{self as resolver, Resolution, TargetLookup};
use orbit_hub_shared_operations::{NODE_ACCESS_REQUIRED, NOT_FOUND};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{ApiError, ApiResult, data, idempotency};
use crate::{
    AppState,
    access::{self, Caller, EnvironmentAccess, instance_caller::InstanceCaller},
    db::{
        self,
        annotation_assets::{self as asset_db, Asset, Standing},
        annotations::{
            self as adb, Annotation, Attempts, Binding, Capture, ClaimCheck, CursorScope, Edit,
            Filter, Intake, NewAnnotation, NoTasks, Owner, Reassign, Release, Removal, RequestKey,
            Status, Transition,
        },
    },
};

pub const CREATE: &str = "annotation:create";
pub const LIST: &str = "annotation:list";
pub const CLAIM: &str = "annotation:claim";
pub const COMPLETE: &str = "annotation:complete";
pub const RELEASE: &str = "annotation:release";
pub const UPDATE: &str = "annotation:update";
pub const REASSIGN: &str = "annotation:reassign";
pub const DELETE: &str = "annotation:delete";
pub const SCREENSHOT_UPLOAD: &str = "annotation:screenshot:upload";
pub const SCREENSHOT_DOWNLOAD: &str = "annotation:screenshot:download";

/// How long one screenshot upload may take: 8 MiB over a slow link, well past the framework's 30 seconds.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(600);

pub fn routes(route: &mut super::Api<'_>) {
    route.post(CREATE, "/annotations", create);
    route.http_only(CREATE);
    route.get(LIST, "/annotations", list);
    route.http_only(LIST);
    route.post(CLAIM, "/annotations/{annotation}/claim", claim);
    route.http_only(CLAIM);
    route.post(COMPLETE, "/annotations/{annotation}/complete", complete);
    route.http_only(COMPLETE);
    route.post(RELEASE, "/annotations/{annotation}/release", release);
    route.http_only(RELEASE);
    route.patch(UPDATE, "/annotations/{annotation}", update);
    route.http_only(UPDATE);
    route.post(REASSIGN, "/annotations/{annotation}/reassign", reassign);
    route.http_only(REASSIGN);
    route.delete(DELETE, "/annotations/{annotation}", delete);
    route.http_only(DELETE);
    // The upload streams: the store's 8 MiB ceiling bounds the body, not the framework's 2 MiB buffer.
    route
        .put(
            SCREENSHOT_UPLOAD,
            "/annotations/{annotation}/screenshot",
            upload_screenshot,
        )
        .middleware(LimitBody::none())
        .middleware(Timeout::after(UPLOAD_TIMEOUT));
    route.http_only(SCREENSHOT_UPLOAD);
    route.get(
        SCREENSHOT_DOWNLOAD,
        "/annotations/{annotation}/screenshot",
        download_screenshot,
    );
    route.http_only(SCREENSHOT_DOWNLOAD);
}

/// The longest environment or thread ID accepted, as for thread filings.
const ID_MAX: usize = 256;
/// The longest capture ID accepted.
const CAPTURE_ID_MAX: usize = 128;
/// The longest comment accepted, in bytes.
const COMMENT_MAX: usize = 10_000;
/// The longest `details` object accepted, in bytes of compact JSON.
const DETAILS_MAX: usize = 64 * 1024;

const ID_RULE: &str = "must be 1 to 256 characters without control characters";
const CAPTURE_ID_RULE: &str =
    "capture.capture_id must be 1 to 128 characters from A-Z a-z 0-9 . _ : -";
const COMMENT_RULE: &str = "capture.comment must be a string of at most 10000 bytes";
const DETAILS_RULE: &str = "capture.details must be a JSON object of at most 65536 bytes when sent";
const CAPTURE_RULE: &str =
    "capture must be an object with only environment_id, capture_id, comment and details";
const TARGET_RULE: &str = "target must be an object";
const ID_FIELD_RULE: &str = "must be a positive integer when sent";
const ATTEMPT_RULE: &str = "attempt_id needs task_id";
const BODY_RULE: &str = "only environment_id, thread_id, capture, target, task_id, attempt_id, notify_owner and screenshot may be sent";
const OBJECT_RULE: &str = "the body must be a JSON object";

/// A display binding's attempt exists only while the Tasks extension is enabled and holds its conversation row.
struct TaskAttempts {
    tasks: Option<&'static dyn orbit_extension::Extension>,
}

impl TaskAttempts {
    async fn current() -> ApiResult<Self> {
        let tasks = if db::extensions::is_enabled("tasks").await? {
            crate::extensions::registry().find("tasks")
        } else {
            None
        };
        Ok(Self { tasks })
    }
}

impl TaskAttempts {
    /// The default owner of an annotation `instance` files, while Tasks is enabled and the Instance runs an active task.
    async fn root_thread(
        &self,
        instance: i64,
    ) -> ApiResult<Option<orbit_extension::AnnotationRootThread>> {
        let Some(tasks) = self.tasks else {
            return Ok(None);
        };
        Ok(tasks.annotation_root_thread(instance).await?)
    }
}

impl Attempts for TaskAttempts {
    async fn exists(&self, task_id: Option<i64>, attempt_id: i64) -> db::Result<bool> {
        let Some(tasks) = self.tasks else {
            return Ok(false);
        };
        tasks
            .annotation_attempt_exists(task_id, attempt_id)
            .await
            .map_err(|_| laravel::Error::msg("could not read the annotation's attempt"))
    }
}

fn valid_id(value: &str) -> bool {
    !value.is_empty() && value.chars().count() <= ID_MAX && !value.chars().any(char::is_control)
}

fn valid_capture_id(value: &str) -> bool {
    (1..=CAPTURE_ID_MAX).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// An owner thread from two request fields, or the refusals.
fn owner(
    environment: Option<&str>,
    thread: Option<&str>,
    fields: (&'static str, &'static str),
    errors: &mut Vec<(&'static str, &'static str)>,
) -> Option<Owner> {
    let environment = environment.filter(|v| valid_id(v));
    let thread = thread.filter(|v| valid_id(v));
    if environment.is_none() {
        errors.push((fields.0, ID_RULE));
    }
    if thread.is_none() {
        errors.push((fields.1, ID_RULE));
    }
    Some(Owner {
        environment_id: environment?.to_owned(),
        thread_id: thread?.to_owned(),
    })
}

fn positive(
    body: &Map<String, Value>,
    field: &'static str,
    errors: &mut Vec<(&'static str, &'static str)>,
) -> Option<i64> {
    match body.get(field) {
        None | Some(Value::Null) => None,
        Some(value) => {
            let id = value.as_i64().filter(|id| *id > 0);
            if id.is_none() {
                errors.push((field, ID_FIELD_RULE));
            }
            id
        }
    }
}

fn binding(body: &Map<String, Value>, errors: &mut Vec<(&'static str, &'static str)>) -> Binding {
    let task_id = positive(body, "task_id", errors);
    let attempt_id = positive(body, "attempt_id", errors);
    if attempt_id.is_some() && task_id.is_none() && !errors.iter().any(|(f, _)| *f == "task_id") {
        errors.push(("attempt_id", ATTEMPT_RULE));
    }
    Binding {
        task_id,
        attempt_id,
    }
}

/// A validated intake request, before its target is resolved. Only an Instance caller may leave out the owner and the
/// capture's environment.
struct CreateRequest {
    notify_owner: bool,
    screenshot_expected: bool,
    owner: Option<Owner>,
    capture_environment: Option<String>,
    capture_id: String,
    comment: String,
    details: Map<String, Value>,
    target: TargetLookup,
    binding: Binding,
}

const CREATE_FIELDS: &[&str] = &[
    "notify_owner",
    "screenshot",
    "environment_id",
    "thread_id",
    "capture",
    "target",
    "task_id",
    "attempt_id",
];
const CAPTURE_FIELDS: &[&str] = &["environment_id", "capture_id", "comment", "details"];

/// Validates an intake body strictly. Every refusal names its field with a fixed rule and never repeats what was sent.
/// A `vouched` (Instance) caller may leave out the owner thread and the capture's environment.
fn create_request(
    body: &Map<String, Value>,
    vouched: bool,
) -> Result<CreateRequest, Vec<(&'static str, &'static str)>> {
    let mut errors = Vec::new();
    if body
        .keys()
        .any(|key| !CREATE_FIELDS.contains(&key.as_str()))
    {
        errors.push(("body", BODY_RULE));
    }
    let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_owned);
    let absent = |value: Option<&Value>| value.is_none_or(Value::is_null);
    let notify_owner = match body.get("notify_owner") {
        None => false,
        Some(Value::Bool(value)) => *value,
        _ => {
            errors.push(("notify_owner", "notify_owner must be a boolean"));
            false
        }
    };
    let screenshot_expected = match body.get("screenshot") {
        None => false,
        Some(Value::String(value)) if value == "none" => false,
        Some(Value::String(value)) if value == "expected" => true,
        _ => {
            errors.push(("screenshot", "screenshot must be expected or none"));
            false
        }
    };
    let default_owner =
        vouched && absent(body.get("environment_id")) && absent(body.get("thread_id"));
    let owner = if default_owner {
        None
    } else {
        owner(
            body.get("environment_id").and_then(Value::as_str),
            body.get("thread_id").and_then(Value::as_str),
            ("environment_id", "thread_id"),
            &mut errors,
        )
    };
    let capture = body.get("capture").and_then(Value::as_object);
    if capture.is_none_or(|c| c.keys().any(|key| !CAPTURE_FIELDS.contains(&key.as_str()))) {
        errors.push(("capture", CAPTURE_RULE));
    }
    let field = |name| capture.and_then(|c| c.get(name));
    let default_capture_environment = vouched && absent(field("environment_id"));
    let capture_environment = text(field("environment_id")).filter(|v| valid_id(v));
    if capture.is_some() && capture_environment.is_none() && !default_capture_environment {
        errors.push(("capture.environment_id", ID_RULE));
    }
    let capture_id = text(field("capture_id")).filter(|v| valid_capture_id(v));
    if capture.is_some() && capture_id.is_none() {
        errors.push(("capture.capture_id", CAPTURE_ID_RULE));
    }
    let comment = text(field("comment")).filter(|v| v.len() <= COMMENT_MAX);
    if capture.is_some() && comment.is_none() {
        errors.push(("capture.comment", COMMENT_RULE));
    }
    let details = match field("details") {
        None | Some(Value::Null) => Some(Map::new()),
        Some(Value::Object(details))
            if Value::Object(details.clone()).to_string().len() <= DETAILS_MAX =>
        {
            Some(details.clone())
        }
        Some(_) => None,
    };
    if details.is_none() {
        errors.push(("capture.details", DETAILS_RULE));
    }
    let target = match body.get("target").and_then(Value::as_object) {
        Some(target) => match TargetLookup::parse(target) {
            Ok(target) => Some(target),
            Err(refused) => {
                errors.extend(refused.into_iter().map(|(field, rule)| {
                    let field = match field {
                        "body" => "target",
                        "origin" => "target.origin",
                        "app_bundle_id" => "target.app_bundle_id",
                        "panel_id" => "target.panel_id",
                        "surface" => "target.surface",
                        _ => "target.expected_target",
                    };
                    (field, rule)
                }));
                None
            }
        },
        None => {
            errors.push(("target", TARGET_RULE));
            None
        }
    };
    let binding = binding(body, &mut errors);
    match (capture_id, comment, details, target) {
        (Some(capture_id), Some(comment), Some(details), Some(target))
            if errors.is_empty()
                && (owner.is_some() || default_owner)
                && (capture_environment.is_some() || default_capture_environment) =>
        {
            Ok(CreateRequest {
                notify_owner,
                screenshot_expected,
                owner,
                capture_environment,
                capture_id,
                comment,
                details,
                target,
                binding,
            })
        }
        _ => Err(errors),
    }
}

/// Parses a JSON object body. A JSON rejection's text can quote the body, so the refusal is a fixed rule.
fn object(body: Result<Json<Value>, JsonRejection>) -> ApiResult<Map<String, Value>> {
    match body {
        Ok(Json(Value::Object(body))) => Ok(body),
        _ => Err(ApiError::validation("body", OBJECT_RULE)),
    }
}

/// The answer for an environment that does not exist, and for one an Instance caller does not own.
fn missing_environment(environment: &str) -> ApiError {
    ApiError::refusal(
        &NOT_FOUND,
        format!("Conn environment {environment} not found"),
    )
}

/// Refuses unless `caller` reaches `environment`, and an Instance caller names its own Instance's environment. A missing
/// environment, and another one an Instance caller names, is `404` for every caller.
async fn require_environment(
    caller: &Caller,
    instance: Option<&InstanceCaller>,
    environment: &str,
) -> ApiResult<()> {
    if instance.is_some_and(|instance| !instance.owns_environment(environment)) {
        return Err(missing_environment(environment));
    }
    match access::thread_filing_access(&caller.node, environment).await? {
        EnvironmentAccess::Allowed { .. } => Ok(()),
        EnvironmentAccess::Missing => Err(missing_environment(environment)),
        EnvironmentAccess::Refused { serving } => Err(ApiError::refusal(
            &NODE_ACCESS_REQUIRED,
            "Node access is required.",
        )
        .with_details(json!({
            "consumer_node": {"name": caller.node},
            "serving_node": {"name": serving},
        }))),
    }
}

/// Refuses unless `caller` reaches the Project of an annotation it owns.
async fn require_project(state: &AppState, caller: &Caller, project_id: i64) -> ApiResult<()> {
    if access::allows_project(state, &caller.node, project_id).await? {
        return Ok(());
    }
    Err(ApiError::refusal(
        &NODE_ACCESS_REQUIRED,
        format!("Access to Project {project_id} is required."),
    )
    .with_details(json!({
        "consumer_node": {"name": caller.node},
        "project": {"id": project_id},
    })))
}

/// The same answer for an annotation that does not exist and one another thread owns.
fn not_found(id: &str) -> ApiError {
    ApiError::refusal(&NOT_FOUND, format!("Annotation {id} not found."))
}

/// Refuses an Instance caller an annotation, live or removed, that was not filed for its Instance: `404`, as one that
/// does not exist.
async fn require_in_instance(
    instance: Option<&InstanceCaller>,
    raw: &str,
    id: i64,
) -> ApiResult<()> {
    if let Some(instance) = instance
        && adb::instance_of(id).await?.flatten() != Some(instance.instance_id)
    {
        return Err(not_found(raw));
    }
    Ok(())
}

/// The Instance caller a request was vouched for, if any.
fn vouched(instance: Option<Extension<InstanceCaller>>) -> Option<InstanceCaller> {
    instance.map(|Extension(instance)| instance)
}

/// The refusal for an Instance's intake without an owner while the Instance runs no active task.
fn owner_required() -> ApiError {
    ApiError::conflict(
        "annotations.owner_required",
        "The Instance runs no active task whose thread could own the annotation; name its owner thread.",
    )
}

/// An annotation ID from the path. Anything but a positive integer names no annotation.
fn annotation_id(raw: &str) -> ApiResult<i64> {
    raw.parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| not_found(raw))
}

/// The lookup field names a capture's payload keeps besides `details`.
const CONTEXT_FIELDS: [&str; 3] = ["origin", "app_bundle_id", "panel_id"];

/// A screenshot's metadata as the API answers it: never its bytes or where the Hub keeps them.
fn screenshot_view(asset: &Asset) -> Value {
    json!(asset)
}

/// An annotation as the API answers it, with its screenshot's metadata when it has one.
async fn shown(a: &Annotation) -> ApiResult<Value> {
    let screenshot = asset_db::get(a.id, &a.owner).await?;
    Ok(view(a, screenshot.as_ref()))
}

/// An annotation as the API answers it.
fn view(a: &Annotation, screenshot: Option<&Asset>) -> Value {
    let mut capture = json!({
        "environment_id": a.capture_environment_id,
        "capture_id": a.capture_id,
        "surface": a.surface,
        "details": a.payload.get("details").cloned().unwrap_or_else(|| json!({})),
    });
    for field in CONTEXT_FIELDS {
        if let Some(value) = a.payload.get(field) {
            capture[field] = value.clone();
        }
    }
    json!({
        "id": a.id,
        "project_id": a.project_id,
        "instance_id": a.instance_id,
        "number": a.number,
        "revision": a.revision,
        "status": a.status,
        "comment": a.comment,
        "summary": a.summary,
        "question": a.question,
        "capture": capture,
        "created_by": a.created_by,
        "owner": a.owner,
        "binding": a.binding,
        "claim": a.claimant_thread_id.as_ref().map(|thread| json!({
            "thread_id": thread,
            "claimed_at": a.claimed_at,
        })),
        "screenshot_state": a.screenshot_state,
        "screenshot": screenshot.map(screenshot_view),
        "completed_at": a.completed_at,
        "created_at": a.created_at,
        "updated_at": a.updated_at,
    })
}

async fn create(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    instance: Option<Extension<InstanceCaller>>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult<Response> {
    let instance = vouched(instance);
    let key = idempotency::select_idempotency_key(
        headers
            .get_all(idempotency::HEADER)
            .iter()
            .map(|value| value.to_str().unwrap_or_default()),
    )?
    .map(|key| RequestKey {
        caller: caller.idempotency_scope.clone(),
        key: key.to_owned(),
    });
    let request =
        create_request(&object(body)?, instance.is_some()).map_err(ApiError::validation_errors)?;
    let instance = instance.as_ref();
    let intake = super::transaction(async || {
        let attempts = TaskAttempts::current().await?;
        let (owner, binding) = match (&request.owner, instance) {
            (Some(owner), _) => (owner.clone(), request.binding),
            (None, Some(instance)) => {
                let root = attempts
                    .root_thread(instance.instance_id)
                    .await?
                    .ok_or_else(owner_required)?;
                let owner = Owner {
                    environment_id: root.environment_id,
                    thread_id: root.thread_id,
                };
                let binding = Binding {
                    task_id: Some(root.task_id),
                    attempt_id: Some(root.attempt_id),
                };
                (owner, binding)
            }
            (None, None) => return Err(ApiError::validation("environment_id", ID_RULE)),
        };
        let capture_environment = match (&request.capture_environment, instance) {
            (Some(environment), _) => environment.clone(),
            (None, Some(instance)) => instance.environment_id.clone().ok_or_else(|| {
                ApiError::refusal(
                    &NOT_FOUND,
                    format!(
                        "Instance {}'s Conn environment is not known yet.",
                        instance.instance_id
                    ),
                )
            })?,
            (None, None) => {
                return Err(ApiError::validation("capture.environment_id", ID_RULE));
            }
        };
        require_environment(&caller, instance, &owner.environment_id).await?;
        if capture_environment != owner.environment_id {
            require_environment(&caller, instance, &capture_environment).await?;
        }
        // An Instance files for its own Project and Instance; its target is capture context only.
        let (project_id, instance_id) = if let Some(instance) = instance {
            require_project(&state, &caller, instance.project_id).await?;
            (instance.project_id, Some(instance.instance_id))
        } else {
            match resolver::resolve(&state, &caller, &request.target).await? {
                Resolution::Resolved {
                    project_id,
                    instance_id,
                } => (project_id, instance_id),
                refused => {
                    return Err(ApiError::conflict(
                        "annotation.target_unavailable",
                        "The capture's target does not resolve to a destination the caller may annotate.",
                    )
                    .with_details(json!({"outcome": refused.outcome()})));
                }
            }
        };
        let (context, value) = request.target.context();
        let mut payload = Map::new();
        payload.insert(context.to_owned(), Value::String(value));
        payload.insert("details".to_owned(), Value::Object(request.details.clone()));
        let new = NewAnnotation {
            notification: if request.notify_owner {
                adb::OwnerNotification::Requested
            } else if instance.is_some() {
                adb::OwnerNotification::Automatic
            } else {
                adb::OwnerNotification::None
            },
            screenshot_expected: request.screenshot_expected,
            capture: Capture {
                environment_id: capture_environment,
                capture_id: request.capture_id.clone(),
                surface: request.target.surface().to_owned(),
                comment: request.comment.clone(),
                payload,
            },
            created_by: caller.node.clone(),
            owner,
            project_id,
            instance_id,
            binding,
        };
        let intake = match adb::intake(&new, key.as_ref(), &attempts, Utc::now()).await? {
            // An Instance caller replays only what was filed for its Instance.
            Intake::Replayed(a)
                if instance.is_some_and(|instance| a.instance_id != Some(instance.instance_id)) =>
            {
                Intake::Moved
            }
            intake => intake,
        };
        // A new annotation has no screenshot yet; a replay shows the one it has now.
        let screenshot = match &intake {
            Intake::Replayed(a) => asset_db::get(a.id, &a.owner).await?,
            _ => None,
        };
        Ok((intake, screenshot))
    })
    .await?;
    let (intake, screenshot) = intake;
    Ok(match intake {
        Intake::Created(a) => (StatusCode::CREATED, data(view(&a, None))).into_response(),
        Intake::Replayed(a) => {
            Json(json!({"data": view(&a, screenshot.as_ref()), "meta": {"replayed": true}}))
                .into_response()
        }
        Intake::Moved => {
            return Err(ApiError::conflict(
                "annotation.capture_moved",
                "This capture was accepted before and another thread holds it now.",
            ));
        }
        Intake::Removed => {
            return Err(ApiError::conflict(
                "annotation.capture_removed",
                "This capture was accepted and removed since; it is not accepted again.",
            ));
        }
        Intake::KeyConflict => {
            return Err(ApiError::conflict(
                "annotation.idempotency_conflict",
                "This Idempotency-Key was used for another annotation request.",
            ));
        }
        Intake::CaptureConflict => {
            return Err(ApiError::conflict(
                "annotation.capture_conflict",
                "This capture ID was used before for other content.",
            ));
        }
        Intake::Archived => return Err(task_archived()),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    environment_id: Option<String>,
    thread_id: Option<String>,
    project_id: Option<String>,
    status: Option<String>,
    cursor: Option<String>,
}

const STATUS_RULE: &str = "status must be todo, in_progress or done";
const PROJECT_RULE: &str = "project_id must be a positive integer";

async fn list(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    instance: Option<Extension<InstanceCaller>>,
    query: Result<Query<ListQuery>, axum::extract::rejection::QueryRejection>,
) -> ApiResult {
    let instance = vouched(instance);
    let instance = instance.as_ref();
    let Ok(Query(query)) = query else {
        return Err(ApiError::validation(
            "query",
            "only environment_id, thread_id, project_id, status and cursor may be sent",
        ));
    };
    let mut errors = Vec::new();
    let owner = owner(
        query.environment_id.as_deref(),
        query.thread_id.as_deref(),
        ("environment_id", "thread_id"),
        &mut errors,
    );
    let project_id = match query.project_id.as_deref() {
        None => None,
        Some(raw) => {
            let id = raw.parse::<i64>().ok().filter(|id| *id > 0);
            if id.is_none() {
                errors.push(("project_id", PROJECT_RULE));
            }
            id
        }
    };
    let status = match query.status.as_deref() {
        None => None,
        Some("todo") => Some(Status::Todo),
        Some("in_progress") => Some(Status::InProgress),
        Some("done") => Some(Status::Done),
        Some(_) => {
            errors.push(("status", STATUS_RULE));
            None
        }
    };
    let owner = match owner {
        Some(owner) if errors.is_empty() => owner,
        _ => return Err(ApiError::validation_errors(errors)),
    };
    let filter = Filter {
        project_id,
        status,
        instance_id: instance.map(|instance| instance.instance_id),
    };
    let page = super::transaction(async || {
        require_environment(&caller, instance, &owner.environment_id).await?;
        if let Some(project_id) = project_id {
            require_project(&state, &caller, project_id).await?;
        }
        // Every Project the owner holds annotations in, reached or not: rows in one the caller no longer reaches are
        // left out, not counted, and a change in the unreached ones refuses an earlier cursor.
        let mut reached = BTreeMap::new();
        for project in adb::owner_projects(&owner).await? {
            reached.insert(
                project,
                access::allows_project(&state, &caller.node, project).await?,
            );
        }
        let unreached: Vec<i64> = reached
            .iter()
            .filter(|(_, allowed)| !**allowed)
            .map(|(project, _)| *project)
            .collect();
        let scope = CursorScope {
            owner: &owner,
            filter,
            unreached: &unreached,
        };
        let log = adb::change_log().await?;
        let next = adb::cursor(&log, &scope);
        let resume = query
            .cursor
            .as_deref()
            .map(|token| adb::resume_from(token, &log, &scope));
        let attempts = TaskAttempts::current().await?;
        let screenshots = asset_db::of_owner(&owner).await?;
        let changes = match resume {
            Some(Some(after)) => {
                changes_since(&state, &caller, &owner, filter, &reached, after, &attempts).await?
            }
            _ => None,
        };
        if let Some((changed, removed)) = changes {
            let data: Vec<Value> = changed
                .iter()
                .map(|row| view(row, screenshots.get(&row.id)))
                .collect();
            return Ok(json!({
                "data": data,
                "meta": {
                    "cursor": next,
                    "mode": "changes",
                    "full_refresh_required": false,
                    "removed": removed,
                },
            }));
        }
        let rows = adb::list(&owner, filter, &attempts).await?;
        let data: Vec<Value> = rows
            .iter()
            .filter(|row| reached.get(&row.project_id) == Some(&true))
            .map(|row| view(row, screenshots.get(&row.id)))
            .collect();
        Ok(json!({
            "data": data,
            "meta": {
                "cursor": next,
                "mode": "full",
                // A cursor was sent and cannot be resumed: the client replaces what it holds with this list.
                "full_refresh_required": resume.is_some(),
                "removed": [],
            },
        }))
    })
    .await?;
    Ok(Json(page))
}

/// What changed in `owner`'s view after sequence `after`: the rows still in it and the filter, as they are now, and the
/// IDs that left it, both in order. `reached` holds every Project the owner holds annotations in now, with whether the
/// caller reaches it. A change in a Project the caller does not reach is never named. `None` asks for the whole list:
/// a row left a Project the owner no longer holds and the caller no longer reaches, so the client may still hold a
/// row it can no longer be told about.
async fn changes_since(
    state: &AppState,
    caller: &Caller,
    owner: &Owner,
    filter: Filter,
    reached: &BTreeMap<i64, bool>,
    after: i64,
    attempts: &impl Attempts,
) -> ApiResult<Option<(Vec<Annotation>, Vec<i64>)>> {
    let mut changed = Vec::new();
    let mut removed = Vec::new();
    for (id, project) in adb::changed_since(owner, after).await? {
        // A filtered client never held a row of another Project.
        if filter.project_id.is_some_and(|wanted| wanted != project) {
            continue;
        }
        // An Instance caller never held, and is never told about, a row filed for another Instance.
        if let Some(instance) = filter.instance_id
            && adb::instance_of(id).await?.flatten() != Some(instance)
        {
            continue;
        }
        let allowed = match reached.get(&project) {
            Some(allowed) => *allowed,
            None => access::allows_project(state, &caller.node, project).await?,
        };
        if !allowed {
            if reached.contains_key(&project) {
                // The unreached set is in the cursor's fingerprint: the client never held this row.
                continue;
            }
            return Ok(None);
        }
        match adb::get(id, owner, attempts).await? {
            Some(row) if filter.status.is_none_or(|wanted| wanted == row.status) => {
                changed.push(row);
            }
            _ => removed.push(id),
        }
    }
    changed.sort_by_key(|row| (row.project_id, row.number));
    removed.sort_unstable();
    Ok(Some((changed, removed)))
}

/// The owner thread a claim, reassignment or removal acts for.
fn owner_fields(
    body: &Map<String, Value>,
    errors: &mut Vec<(&'static str, &'static str)>,
) -> Option<Owner> {
    owner(
        body.get("environment_id").and_then(Value::as_str),
        body.get("thread_id").and_then(Value::as_str),
        ("environment_id", "thread_id"),
        errors,
    )
}

/// The owned annotation `id` with its Project reached, or the refusal. Another thread's row, and for an Instance caller
/// a row filed for another Instance, is `404`.
async fn owned(
    state: &AppState,
    caller: &Caller,
    instance: Option<&InstanceCaller>,
    raw: &str,
    id: i64,
    owner: &Owner,
    attempts: &impl Attempts,
) -> ApiResult<Annotation> {
    let Some(annotation) = adb::get(id, owner, attempts).await? else {
        return Err(not_found(raw));
    };
    if instance.is_some_and(|instance| annotation.instance_id != Some(instance.instance_id)) {
        return Err(not_found(raw));
    }
    require_project(state, caller, annotation.project_id).await?;
    Ok(annotation)
}

const CLAIM_FIELDS: &[&str] = &["environment_id", "thread_id", "claimant_thread_id"];

async fn claim(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    instance: Option<Extension<InstanceCaller>>,
    Path(raw): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    let instance = vouched(instance);
    let instance = instance.as_ref();
    let body = object(body)?;
    let mut errors = Vec::new();
    if body.keys().any(|key| !CLAIM_FIELDS.contains(&key.as_str())) {
        errors.push((
            "body",
            "only environment_id, thread_id and claimant_thread_id may be sent",
        ));
    }
    let owner = owner_fields(&body, &mut errors);
    let claimant = match body.get("claimant_thread_id") {
        None | Some(Value::Null) => owner.as_ref().map(|o| o.thread_id.clone()),
        Some(value) => {
            let claimant = value.as_str().filter(|v| valid_id(v)).map(str::to_owned);
            if claimant.is_none() {
                errors.push(("claimant_thread_id", ID_RULE));
            }
            claimant
        }
    };
    let (owner, claimant) = match (owner, claimant) {
        (Some(owner), Some(claimant)) if errors.is_empty() => (owner, claimant),
        _ => return Err(ApiError::validation_errors(errors)),
    };
    let id = annotation_id(&raw)?;
    let claimed = super::transaction(async || {
        require_environment(&caller, instance, &owner.environment_id).await?;
        let attempts = TaskAttempts::current().await?;
        owned(&state, &caller, instance, &raw, id, &owner, &attempts).await?;
        match adb::claim(id, &owner, &claimant, &attempts, Utc::now()).await? {
            Transition::Done(a) => shown(&a).await,
            Transition::NotFound => Err(not_found(&raw)),
            Transition::Conflict(status) => Err(ApiError::conflict(
                "annotation.not_claimable",
                format!(
                    "Annotation {raw} is {}; only a todo annotation is claimed.",
                    status.as_str()
                ),
            )
            .with_details(json!({"status": status}))),
            Transition::NotHolder => Err(ApiError::conflict(
                "annotation.claimed",
                format!("Another thread holds the claim on annotation {raw}."),
            )),
            Transition::Archived => Err(task_archived()),
            Transition::Invalid => Err(ApiError::validation("body", OBJECT_RULE)),
        }
    })
    .await?;
    Ok(data(claimed))
}

/// The longest summary accepted, in bytes.
const SUMMARY_MAX: usize = 10_000;
const SUMMARY_RULE: &str = "summary must be a string of at most 10000 bytes when sent";
const QUESTION_RULE: &str = "question must be a boolean when sent";
const QUESTION_SUMMARY_RULE: &str = "a question needs the question as a non-blank summary";

/// The claim check a completion or release names: `claimant_thread_id` must hold the claim when sent; left out, the
/// owner thread ends whichever claim its annotation holds.
fn claim_check(
    body: &Map<String, Value>,
    errors: &mut Vec<(&'static str, &'static str)>,
) -> Option<String> {
    match body.get("claimant_thread_id") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let claimant = value.as_str().filter(|v| valid_id(v)).map(str::to_owned);
            if claimant.is_none() {
                errors.push(("claimant_thread_id", ID_RULE));
            }
            claimant
        }
    }
}

fn summary(
    body: &Map<String, Value>,
    errors: &mut Vec<(&'static str, &'static str)>,
) -> Option<String> {
    match body.get("summary") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.len() <= SUMMARY_MAX => Some(text.clone()),
        Some(_) => {
            errors.push(("summary", SUMMARY_RULE));
            None
        }
    }
}

/// A completion or release as the API answers it: the annotation, or the refusal.
async fn transitioned(raw: &str, transition: Transition, wanted: &str) -> ApiResult<Value> {
    match transition {
        Transition::Done(a) => shown(&a).await,
        Transition::Invalid => Err(ApiError::validation("summary", QUESTION_SUMMARY_RULE)),
        Transition::NotFound => Err(not_found(raw)),
        Transition::Conflict(status) => Err(ApiError::conflict(
            "annotation.not_claimed",
            format!(
                "Annotation {raw} is {}; only an in_progress annotation is {wanted}.",
                status.as_str()
            ),
        )
        .with_details(json!({"status": status}))),
        Transition::NotHolder => Err(ApiError::conflict(
            "annotation.claimed",
            format!("Another thread holds the claim on annotation {raw}."),
        )),
        Transition::Archived => Err(task_archived()),
    }
}

const COMPLETE_FIELDS: &[&str] = &[
    "environment_id",
    "thread_id",
    "claimant_thread_id",
    "summary",
];

async fn complete(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    instance: Option<Extension<InstanceCaller>>,
    Path(raw): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    let instance = vouched(instance);
    let instance = instance.as_ref();
    let body = object(body)?;
    let mut errors = Vec::new();
    if body
        .keys()
        .any(|key| !COMPLETE_FIELDS.contains(&key.as_str()))
    {
        errors.push((
            "body",
            "only environment_id, thread_id, claimant_thread_id and summary may be sent",
        ));
    }
    let owner = owner_fields(&body, &mut errors);
    let claimant = claim_check(&body, &mut errors);
    let summary = summary(&body, &mut errors);
    let owner = match owner {
        Some(owner) if errors.is_empty() => owner,
        _ => return Err(ApiError::validation_errors(errors)),
    };
    let id = annotation_id(&raw)?;
    let check = claimant
        .as_deref()
        .map_or(ClaimCheck::Any, ClaimCheck::HeldBy);
    let completed = super::transaction(async || {
        require_environment(&caller, instance, &owner.environment_id).await?;
        let attempts = TaskAttempts::current().await?;
        owned(&state, &caller, instance, &raw, id, &owner, &attempts).await?;
        let done =
            adb::complete(id, &owner, check, summary.as_deref(), &attempts, Utc::now()).await?;
        transitioned(&raw, done, "completed").await
    })
    .await?;
    Ok(data(completed))
}

const RELEASE_FIELDS: &[&str] = &[
    "environment_id",
    "thread_id",
    "claimant_thread_id",
    "summary",
    "question",
];

async fn release(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    instance: Option<Extension<InstanceCaller>>,
    Path(raw): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    let instance = vouched(instance);
    let instance = instance.as_ref();
    let body = object(body)?;
    let mut errors = Vec::new();
    if body
        .keys()
        .any(|key| !RELEASE_FIELDS.contains(&key.as_str()))
    {
        errors.push((
            "body",
            "only environment_id, thread_id, claimant_thread_id, summary and question may be sent",
        ));
    }
    let owner = owner_fields(&body, &mut errors);
    let claimant = claim_check(&body, &mut errors);
    let summary = summary(&body, &mut errors);
    let question = match body.get("question") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(question)) => *question,
        Some(_) => {
            errors.push(("question", QUESTION_RULE));
            false
        }
    };
    if question && summary.as_deref().is_none_or(|text| text.trim().is_empty()) {
        errors.push(("summary", QUESTION_SUMMARY_RULE));
    }
    let owner = match owner {
        Some(owner) if errors.is_empty() => owner,
        _ => return Err(ApiError::validation_errors(errors)),
    };
    let id = annotation_id(&raw)?;
    let check = claimant
        .as_deref()
        .map_or(ClaimCheck::Any, ClaimCheck::HeldBy);
    let released = super::transaction(async || {
        require_environment(&caller, instance, &owner.environment_id).await?;
        let attempts = TaskAttempts::current().await?;
        owned(&state, &caller, instance, &raw, id, &owner, &attempts).await?;
        let release = Release {
            summary: summary.as_deref(),
            question,
        };
        let released = adb::release(id, &owner, check, release, &attempts, Utc::now()).await?;
        transitioned(&raw, released, "released").await
    })
    .await?;
    Ok(data(released))
}

const UPDATE_FIELDS: &[&str] = &[
    "screenshot",
    "environment_id",
    "thread_id",
    "expected_revision",
    "comment",
];
const UPDATE_COMMENT_RULE: &str =
    "comment must be a non-blank string of at most 10000 bytes once trimmed";

async fn update(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    instance: Option<Extension<InstanceCaller>>,
    Path(raw): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    let instance = vouched(instance);
    let instance = instance.as_ref();
    let body = object(body)?;
    let mut errors = Vec::new();
    if body
        .keys()
        .any(|key| !UPDATE_FIELDS.contains(&key.as_str()))
    {
        errors.push((
            "body",
            "only environment_id, thread_id, expected_revision, screenshot and comment may be sent",
        ));
    }
    let missing = body.contains_key("screenshot");
    if missing && body["screenshot"].as_str() != Some("missing") {
        errors.push(("screenshot", "screenshot must be missing"));
    }
    let owner = owner_fields(&body, &mut errors);
    let expected = body
        .get("expected_revision")
        .and_then(Value::as_i64)
        .filter(|r| *r > 0);
    let editing = body.contains_key("comment") || !missing;
    if expected.is_none() && (editing || body.contains_key("expected_revision")) {
        errors.push((
            "expected_revision",
            "expected_revision must be a positive integer",
        ));
    }
    let comment = body
        .get("comment")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty() && text.len() <= COMMENT_MAX);
    if editing && comment.is_none() {
        errors.push(("comment", UPDATE_COMMENT_RULE));
    }
    let Some(owner) = owner.filter(|_| errors.is_empty()) else {
        return Err(ApiError::validation_errors(errors));
    };
    let id = annotation_id(&raw)?;
    let edited = super::transaction(async || {
        require_environment(&caller, instance, &owner.environment_id).await?;
        let attempts = TaskAttempts::current().await?;
        let current = owned(&state, &caller, instance, &raw, id, &owner, &attempts).await?;
        let expected = expected.unwrap_or(current.revision);
        let patch = adb::Patch {
            comment,
            screenshot_missing: missing,
        };
        match adb::edit(id, &owner, expected, patch, &attempts, Utc::now()).await? {
            Edit::Edited(a) => shown(&a).await,
            Edit::NotFound => Err(not_found(&raw)),
            Edit::Stale(a) => {
                let current = shown(&a).await?;
                Err(ApiError::conflict(
                    "annotation.revision_conflict",
                    format!("Annotation {raw} changed since revision {expected}."),
                )
                .with_details(json!({"current_revision": a.revision, "annotation": current})))
            }
            Edit::Finished(a) => {
                let current = shown(&a).await?;
                Err(ApiError::conflict(
                    "annotation.done",
                    format!("Annotation {raw} is done; its comment no longer changes."),
                )
                .with_details(json!({"current_revision": a.revision, "annotation": current})))
            }
            Edit::Blank => Err(ApiError::validation("comment", UPDATE_COMMENT_RULE)),
            Edit::Archived => Err(task_archived()),
        }
    })
    .await?;
    Ok(data(edited))
}

const REASSIGN_FIELDS: &[&str] = &[
    "environment_id",
    "thread_id",
    "expected_revision",
    "to",
    "task_id",
    "attempt_id",
];

async fn reassign(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    instance: Option<Extension<InstanceCaller>>,
    Path(raw): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    let instance = vouched(instance);
    let instance = instance.as_ref();
    let body = object(body)?;
    let mut errors = Vec::new();
    if body
        .keys()
        .any(|key| !REASSIGN_FIELDS.contains(&key.as_str()))
    {
        errors.push((
            "body",
            "only environment_id, thread_id, expected_revision, to, task_id and attempt_id may be sent",
        ));
    }
    let from = owner_fields(&body, &mut errors);
    let expected = body
        .get("expected_revision")
        .and_then(Value::as_i64)
        .filter(|revision| *revision > 0);
    if expected.is_none() {
        errors.push((
            "expected_revision",
            "expected_revision must be a positive integer",
        ));
    }
    let to = match body.get("to").and_then(Value::as_object) {
        Some(to)
            if to
                .keys()
                .all(|key| key == "environment_id" || key == "thread_id") =>
        {
            owner(
                to.get("environment_id").and_then(Value::as_str),
                to.get("thread_id").and_then(Value::as_str),
                ("to.environment_id", "to.thread_id"),
                &mut errors,
            )
        }
        _ => {
            errors.push((
                "to",
                "to must be an object with only environment_id and thread_id",
            ));
            None
        }
    };
    let binding = binding(&body, &mut errors);
    let (from, expected, to) = match (from, expected, to) {
        (Some(from), Some(expected), Some(to)) if errors.is_empty() => (from, expected, to),
        _ => return Err(ApiError::validation_errors(errors)),
    };
    let id = annotation_id(&raw)?;
    let moved = super::transaction(async || {
        require_environment(&caller, instance, &from.environment_id).await?;
        if to.environment_id != from.environment_id {
            require_environment(&caller, instance, &to.environment_id).await?;
        }
        let attempts = TaskAttempts::current().await?;
        owned(&state, &caller, instance, &raw, id, &from, &attempts).await?;
        match adb::reassign(id, &from, expected, &to, binding, &attempts, Utc::now()).await? {
            Reassign::Reassigned(a) => shown(&a).await,
            Reassign::NotFound => Err(not_found(&raw)),
            Reassign::Stale(a) => Err(ApiError::conflict(
                "annotation.revision_conflict",
                format!("Annotation {raw} changed since revision {expected}."),
            )
            .with_details(json!({"current_revision": a.revision}))),
            Reassign::Archived => Err(task_archived()),
        }
    })
    .await?;
    Ok(data(moved))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerQuery {
    environment_id: Option<String>,
    thread_id: Option<String>,
}

/// The owner thread a removal or a screenshot request names in its query.
fn owner_query(query: Result<Query<OwnerQuery>, QueryRejection>) -> ApiResult<Owner> {
    let Ok(Query(query)) = query else {
        return Err(ApiError::validation(
            "query",
            "only environment_id and thread_id may be sent",
        ));
    };
    let mut errors = Vec::new();
    match owner(
        query.environment_id.as_deref(),
        query.thread_id.as_deref(),
        ("environment_id", "thread_id"),
        &mut errors,
    ) {
        Some(owner) if errors.is_empty() => Ok(owner),
        _ => Err(ApiError::validation_errors(errors)),
    }
}

async fn delete(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    instance: Option<Extension<InstanceCaller>>,
    Path(raw): Path<String>,
    query: Result<Query<OwnerQuery>, QueryRejection>,
) -> ApiResult {
    let instance = vouched(instance);
    let instance = instance.as_ref();
    let owner = owner_query(query)?;
    let id = annotation_id(&raw)?;
    let removed = super::transaction(async || {
        require_environment(&caller, instance, &owner.environment_id).await?;
        require_in_instance(instance, &raw, id).await?;
        match adb::remove(id, &owner, Utc::now()).await? {
            Removal::Removed => Ok(true),
            Removal::AlreadyRemoved => Ok(false),
            Removal::NotFound => Err(not_found(&raw)),
        }
    })
    .await?;
    if removed {
        // The removal queued its screenshot's file; it goes now that the row is gone, or at the next drain.
        if let Err(err) = state.screenshots.drain_purged().await {
            tracing::warn!(err = %err, "unlink removed annotation screenshots");
        }
    }
    Ok(data(json!({ "removed": removed })))
}

/// Refuses unless `owner` holds the live annotation `id` and `caller` reaches its environment and Project. A removed
/// annotation takes and serves no screenshot.
async fn screenshot_access(
    state: &AppState,
    caller: &Caller,
    instance: Option<&InstanceCaller>,
    raw: &str,
    id: i64,
    owner: &Owner,
) -> ApiResult<()> {
    require_environment(caller, instance, &owner.environment_id).await?;
    require_in_instance(instance, raw, id).await?;
    match asset_db::standing(id, owner).await? {
        Standing::Owned => {}
        Standing::Archived => return Err(task_archived()),
        Standing::Removed => return Err(removed(raw)),
        Standing::NotFound => return Err(not_found(raw)),
    }
    owned(state, caller, instance, raw, id, owner, &NoTasks).await?;
    Ok(())
}

/// The refusal for a write that names an archived Task, as the annotation's binding or as a new one.
fn task_archived() -> ApiError {
    ApiError::conflict(
        "annotations.task_archived",
        "The annotation's task was archived; its annotations take no further changes or screenshots.",
    )
}

fn removed(id: &str) -> ApiError {
    ApiError::conflict(
        "annotation.removed",
        format!("Annotation {id} was removed; its screenshot is neither taken nor served."),
    )
}

/// The refusal for an upload the store did not take. Only a storage failure is logged; none repeats the bytes.
fn ingest_refused(error: &IngestError) -> ApiError {
    let status = match error {
        IngestError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        IngestError::Unrecognized => StatusCode::UNSUPPORTED_MEDIA_TYPE,
        IngestError::Read(_) => StatusCode::BAD_REQUEST,
        IngestError::Store(e) => {
            tracing::error!(err = %e, "store annotation screenshot");
            return ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                error.code(),
                "The screenshot could not be stored.",
            );
        }
        IngestError::Empty
        | IngestError::Truncated
        | IngestError::Malformed(..)
        | IngestError::Mismatch { .. } => StatusCode::UNPROCESSABLE_ENTITY,
    };
    ApiError::new(status, error.code(), error.to_string())
}

const CONTENT_TYPE_RULE: &str = "Content-Type must be image/png, image/jpeg or image/webp.";

async fn upload_screenshot(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    instance: Option<Extension<InstanceCaller>>,
    Path(raw): Path<String>,
    query: Result<Query<OwnerQuery>, QueryRejection>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    let instance = vouched(instance);
    let instance = instance.as_ref();
    let owner = owner_query(query)?;
    let id = annotation_id(&raw)?;
    let declared = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(Mime::parse)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "annotation_asset.unsupported_type",
                CONTENT_TYPE_RULE,
            )
        })?;
    // Refused before a byte is stored; checked again where the screenshot is published.
    super::transaction(async || {
        screenshot_access(&state, &caller, instance, &raw, id, &owner).await
    })
    .await?;
    let staged = state
        .screenshots
        .ingest(declared, body.into_data_stream())
        .await
        .map_err(|e| ingest_refused(&e))?;
    // The annotation may have moved, or the caller lost its access, while the bytes streamed: checked again in the
    // transaction that publishes. A removed or missing annotation is the store's own answer.
    let still_allowed = async || -> ApiResult<()> {
        require_environment(&caller, instance, &owner.environment_id).await?;
        require_in_instance(instance, &raw, id).await?;
        if let Some(annotation) = adb::get(id, &owner, &NoTasks).await? {
            require_project(&state, &caller, annotation.project_id).await?;
        }
        Ok(())
    };
    let mut refused = None;
    let attached = state
        .screenshots
        .attach_admitted(id, &owner, staged, Utc::now(), async || {
            still_allowed().await.map_err(|e| {
                refused = Some(e);
                laravel::Error::msg("refused")
            })
        })
        .await;
    if let Some(error) = refused {
        return Err(error);
    }
    Ok(match attached? {
        Attach::Created(asset) => {
            (StatusCode::CREATED, data(screenshot_view(&asset))).into_response()
        }
        Attach::Replayed(asset) => {
            Json(json!({"data": screenshot_view(&asset), "meta": {"replayed": true}}))
                .into_response()
        }
        Attach::Conflict => {
            return Err(ApiError::conflict(
                "annotation_asset.conflict",
                format!(
                    "Annotation {raw} already has another screenshot; a screenshot is never replaced."
                ),
            ));
        }
        Attach::Removed => return Err(removed(&raw)),
        Attach::Archived => return Err(task_archived()),
        Attach::NotFound => return Err(not_found(&raw)),
    })
}

async fn download_screenshot(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    instance: Option<Extension<InstanceCaller>>,
    Path(raw): Path<String>,
    query: Result<Query<OwnerQuery>, QueryRejection>,
) -> ApiResult<Response> {
    let instance = vouched(instance);
    let instance = instance.as_ref();
    let owner = owner_query(query)?;
    let id = annotation_id(&raw)?;
    let fetched = super::transaction(async || {
        screenshot_access(&state, &caller, instance, &raw, id, &owner).await?;
        Ok(state.screenshots.open(id, &owner).await?)
    })
    .await?;
    let (asset, file) = match fetched {
        Fetch::Found { asset, file } => (asset, file),
        Fetch::Unavailable(_) => {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "annotation_asset.unavailable",
                format!(
                    "Annotation {raw}'s screenshot is recorded, but its file is not on this Hub, such as after a database-only restore."
                ),
            ));
        }
        Fetch::NotFound => {
            return Err(ApiError::refusal(
                &NOT_FOUND,
                format!("Annotation {raw} has no screenshot."),
            ));
        }
    };
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(file));
    let mut response = body.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(asset.mime.as_str()),
    );
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(asset.bytes));
    headers.insert(
        header::ETAG,
        HeaderValue::from_str(&format!("\"{}\"", asset.sha256))
            .expect("a hex digest is a header value"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::create_request;

    #[test]
    fn the_intake_body_is_strictly_typed() {
        let parse = |body: serde_json::Value| create_request(body.as_object().unwrap(), false);
        let base = json!({
            "environment_id": "env-a", "thread_id": "t-1",
            "capture": {"environment_id": "env-a", "capture_id": "cap-1", "comment": "Fix", "details": {"x": 1}},
            "target": {"surface": "chrome", "origin": "https://ludix.test"},
            "task_id": 3, "attempt_id": 4,
        });
        let ok = parse(base.clone()).unwrap();
        assert_eq!(
            (
                ok.owner.as_ref().unwrap().thread_id.as_str(),
                ok.capture_id.as_str()
            ),
            ("t-1", "cap-1")
        );
        assert_eq!(
            ok.target.context(),
            ("origin", "https://ludix.test".to_owned())
        );
        assert_eq!(
            (ok.binding.task_id, ok.binding.attempt_id),
            (Some(3), Some(4))
        );
        let field = |patch: &dyn Fn(&mut serde_json::Value), name: &str| {
            let mut body = base.clone();
            patch(&mut body);
            let errors = parse(body.clone()).err().unwrap_or_default();
            assert!(errors.iter().any(|(f, _)| *f == name), "{body}: {errors:?}");
        };
        field(&|b| b["target_project_id"] = json!(3), "body");
        field(&|b| b["thread_id"] = json!(""), "thread_id");
        field(&|b| b["environment_id"] = json!("a\nb"), "environment_id");
        field(
            &|b| b["capture"]["capture_id"] = json!("a b"),
            "capture.capture_id",
        );
        field(
            &|b| b["capture"]["comment"] = json!("x".repeat(10_001)),
            "capture.comment",
        );
        field(&|b| b["capture"]["details"] = json!([1]), "capture.details");
        field(&|b| b["capture"]["project_id"] = json!(1), "capture");
        field(
            &|b| b["target"]["origin"] = json!("https://ludix.test/x"),
            "target.origin",
        );
        field(
            &|b| b["target"]["surface"] = json!("safari"),
            "target.surface",
        );
        field(&|b| b["target"] = json!("x"), "target");
        field(&|b| b["task_id"] = json!(0), "task_id");
        field(
            &|b| {
                b.as_object_mut().unwrap().remove("task_id");
            },
            "attempt_id",
        );
    }
}
