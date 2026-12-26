//! Orbit-managed annotations (8D-1a Pt2c-i): the annotations of the Orbit Project this
//! Conn Server's Instance serves live in the Orbit Hub, not in `app.sqlite`.
//!
//! A project is managed when both hold:
//!
//! - the Orbit Instance file (`/etc/orbit/instance`, or the file `ORBIT_INSTANCE_FILE` names in
//!   a Mac VM guest) names the Instance's Orbit Project (the descriptor's
//!   `orbitInstance.projectId`, which [`Environment`] reads and reloads);
//! - the project's folder ([`ProjectRoots::root`], which also knows rowless checkout projects,
//!   7D-8c) is the folder this server serves, both with their links resolved.
//!
//! Every other project stays on the local SQLite store and never calls the Hub. A managed
//! call that fails at the Hub fails: nothing falls back to SQLite. The owner's
//! `environment_id` is this server's own id, never one a caller sends, and the owner's
//! `thread_id` comes from the thread the call is about.
//!
//! Calls reach the Hub at the Hub, or, with `ORBIT_SERVICES_URL` set (a Mac VM guest
//! without WireGuard), through the host's Orbit-services door with `ORBIT_MODEL_KEY` as the
//! bearer ([`HubAnnotationClient::for_server`]). A broken door fails the call: it never falls
//! back to the Hub.
//!
//! Hub ids are numbers; Conn Server shows them as plain decimal strings. A managed call naming an
//! id that is not a decimal number names no annotation.
//!
//! A pre-send draft capture stays staged in SQLite until its draft launches a thread. The
//! launch ([`crate::methods::orchestration`]) then replays each staged capture through
//! [`ManagedAnnotations::replay`]: the intake, owned by the launched thread, and the
//! screenshot's bytes (`annotation:screenshot:upload`), before the staged row goes. Conn Server
//! keeps no local copy of a managed annotation's screenshot.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use conn_contract::{AnnotationCapture, AnnotationRemoveInputScope};
use conn_engine::{BoxFuture, Engine};
use conn_mcp::{AnnotationViewer, ClaimCheck};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::{
    environment::Environment,
    orbit_link::{HubAnnotationClient, HubCallError, HubOwner, HubUpload},
    services::annotations::{
        AnnotationError, MAX_SCREENSHOT_BYTES, ManagedAnnotations, ManagedScope, ProjectRoots,
        StagedAnnotation, is_annotation_id,
    },
};

/// Hub's `capture.comment` limit, in bytes.
const COMMENT_MAX: usize = 10_000;
/// Hub's `target.app_bundle_id` limit, in bytes.
const APP_BUNDLE_ID_MAX: usize = 255;

/// The Orbit facts a managed call needs from the Orbit Instance file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OrbitFacts {
    pub(crate) project_id: i64,
    /// `ORBIT_URL`, the Instance's own address.
    pub(crate) url: Option<String>,
}

impl OrbitFacts {
    /// The facts in a descriptor's `orbitInstance`, if it names a Project.
    pub(crate) fn of_descriptor(descriptor: &Value) -> Option<Self> {
        let orbit = &descriptor["orbitInstance"];
        Some(Self {
            project_id: orbit["projectId"].as_i64().filter(|id| *id > 0)?,
            url: orbit["url"].as_str().map(str::to_owned),
        })
    }
}

/// Hub's `POST /api/v1/annotations` for one Conn Server capture: the body and the
/// `Idempotency-Key` it goes with.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HubIntake {
    pub(crate) body: Value,
    pub(crate) idempotency_key: String,
}

/// The Hub `capture_id` of Conn Server annotation `annotation_id` in `project_id`:
/// `sha256("{project_id}:{annotation_id}")` in hex, 64 characters. Conn Server ids run to 200
/// characters and Hub's to 128; the project in the hash keeps two projects' captures apart.
/// The same value is the intake's `Idempotency-Key`, so a repeated capture replays.
pub(crate) fn hub_capture_id(project_id: &str, annotation_id: &str) -> String {
    let digest = conn_support::hmac::sha256(format!("{project_id}:{annotation_id}").as_bytes());
    conn_support::hex::hex(&digest)
}

/// The intake for `capture`, owned by `thread_id` on this server (`environment_id`), aimed at
/// the Instance's Orbit Project. Shared with the draft replay of 8D-1a Pt2c-ii.
///
/// Its `target` is, in order: an explicit `panelId`/`panel_id` (top level or `metadata`), a
/// `conn_panel`; an explicit `appBundleId`/`app_bundle_id`, a `native_app`; the capture's
/// `url`, or without one the Instance's `ORBIT_URL`, as a `commander_browser` origin
/// `https://<host>`. A capture none of these maps is refused, never stored elsewhere.
pub(crate) fn hub_intake(
    project_id: &str,
    orbit: &OrbitFacts,
    environment_id: &str,
    thread_id: &str,
    capture: &AnnotationCapture,
) -> Result<HubIntake, AnnotationError> {
    if !is_annotation_id(&capture.id) {
        return Err(invalid("Invalid annotation id."));
    }
    let comment = capture.comment.trim();
    if comment.is_empty() {
        return Err(invalid("An annotation needs a comment."));
    }
    if comment.len() > COMMENT_MAX {
        return Err(invalid(
            "An annotation's comment is longer than Orbit keeps (10000 bytes).",
        ));
    }
    let Value::Object(mut details) = conn_contract::to_json(capture) else {
        return Err(invalid("The capture is not an object."));
    };
    let mut target = hub_target(&details, orbit)?;
    target.insert(
        "expected_target".into(),
        json!({ "project_id": orbit.project_id }),
    );
    for key in ["id", "comment", "screenshot"] {
        details.remove(key);
    }
    let capture_id = hub_capture_id(project_id, &capture.id);
    let body = json!({
        "environment_id": environment_id,
        "thread_id": thread_id,
        "capture": {
            "environment_id": environment_id,
            "capture_id": capture_id,
            "comment": comment,
            "details": details,
        },
        "target": target,
    });
    Ok(HubIntake {
        body,
        idempotency_key: capture_id,
    })
}

/// A string field of the capture, at the top level or in `metadata`, by either spelling.
fn explicit<'a>(capture: &'a Map<String, Value>, names: [&str; 2]) -> Option<&'a str> {
    let metadata = capture.get("metadata").and_then(Value::as_object);
    names
        .iter()
        .find_map(|name| {
            capture
                .get(*name)
                .or_else(|| metadata.and_then(|m| m.get(*name)))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn hub_target(
    capture: &Map<String, Value>,
    orbit: &OrbitFacts,
) -> Result<Map<String, Value>, AnnotationError> {
    let target = |value: Value| match value {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    if let Some(panel) = explicit(capture, ["panelId", "panel_id"]) {
        let valid = (1..=64).contains(&panel.len())
            && panel
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !valid {
            return Err(invalid(
                "The capture's panel id is not one Orbit takes (a-z, 0-9 and -, at most 64).",
            ));
        }
        return Ok(target(
            json!({ "surface": "conn_panel", "panel_id": panel }),
        ));
    }
    if let Some(bundle) = explicit(capture, ["appBundleId", "app_bundle_id"]) {
        if bundle.len() > APP_BUNDLE_ID_MAX {
            return Err(invalid(
                "The capture's app bundle id is longer than Orbit takes.",
            ));
        }
        return Ok(target(
            json!({ "surface": "native_app", "app_bundle_id": bundle.to_ascii_lowercase() }),
        ));
    }
    let (url, whose) = match capture.get("url").and_then(Value::as_str) {
        Some(url) if !url.trim().is_empty() => (url.trim(), "capture's address"),
        _ => match orbit.url.as_deref() {
            Some(url) => (url, "Instance's Orbit address"),
            None => {
                return Err(invalid(
                    "This capture names no panel, app or address, so Orbit cannot place it.",
                ));
            }
        },
    };
    let origin = https_origin(url).ok_or_else(|| AnnotationError::Invalid {
        reason: format!(
            "The {whose} is not an https address on a host name, so Orbit cannot place this capture."
        ),
    })?;
    Ok(target(
        json!({ "surface": "commander_browser", "origin": origin }),
    ))
}

/// `https://<host>` for an https URL on a host name with the default port.
fn https_origin(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    if url.scheme() != "https" || url.port().is_some() {
        return None;
    }
    match url.host()? {
        url::Host::Domain(host) if !host.is_empty() => {
            Some(format!("https://{}", host.to_ascii_lowercase()))
        }
        _ => None,
    }
}

fn invalid(reason: &str) -> AnnotationError {
    AnnotationError::Invalid {
        reason: reason.to_owned(),
    }
}

/// A Conn Server id as a Hub id: a positive decimal number, else no annotation.
fn hub_id(scope: &ManagedScope, id: &str) -> Result<i64, AnnotationError> {
    let not_found = || AnnotationError::NotFound {
        project_id: scope.project_id.clone(),
        id: id.to_owned(),
    };
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(not_found());
    }
    id.parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(not_found)
}

/// A Hub annotation as Conn Server records it: the decimal id, the Conn Server project, the owner
/// thread as `sourceThreadId`, the claimant as `claimedByThreadId`, and the capture's
/// details. `None` for a row this version cannot read, or one of another Project.
fn conn_server_record(scope: &ManagedScope, hub: &Value) -> Option<Value> {
    let id = hub["id"].as_i64().filter(|id| *id > 0)?;
    if hub["project_id"].as_i64() != Some(scope.orbit_project_id) {
        return None;
    }
    let mut record = hub["capture"]["details"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    for key in [
        "id",
        "comment",
        "projectId",
        "number",
        "revision",
        "status",
        "hasScreenshot",
        "createdAt",
        "summary",
        "question",
        "claimedAt",
        "completedAt",
        "queuedThreadId",
        "claimedByThreadId",
        "sourceThreadId",
        "sourceDraftId",
        "screenshot",
    ] {
        record.remove(key);
    }
    let mut put = |key: &str, value: Value| {
        record.insert(key.to_owned(), value);
    };
    put("id", json!(id.to_string()));
    put("comment", json!(hub["comment"].as_str()?));
    put("projectId", json!(scope.project_id));
    put("number", json!(hub["number"].as_i64()?));
    put("revision", json!(hub["revision"].as_i64()?));
    put("status", json!(hub["status"].as_str()?));
    put("hasScreenshot", json!(!hub["screenshot"].is_null()));
    put("createdAt", json!(hub["created_at"].as_str()?));
    if let Some(summary) = hub["summary"].as_str() {
        put("summary", json!(summary));
    }
    if hub["question"] == true {
        put("question", json!(true));
    }
    if let Some(claimed_at) = hub["claim"]["claimed_at"].as_str() {
        put("claimedAt", json!(claimed_at));
    }
    if let Some(thread) = hub["claim"]["thread_id"].as_str() {
        put("claimedByThreadId", json!(thread));
    }
    if let Some(completed_at) = hub["completed_at"].as_str() {
        put("completedAt", json!(completed_at));
    }
    if let Some(owner) = hub["owner"]["thread_id"].as_str() {
        put("sourceThreadId", json!(owner));
    }
    Some(Value::Object(record))
}

/// A failed Hub call as Conn Server's annotation errors. `404` is a missing annotation, `409` a
/// conflict; anything else is a loud store error that names the Hub's code only.
fn hub_error(error: HubCallError, scope: &ManagedScope, id: Option<&str>) -> AnnotationError {
    let id = id.unwrap_or_default().to_owned();
    match error {
        HubCallError::Unreachable => AnnotationError::Store {
            reason: "The Orbit Hub, which keeps this project's annotations, did not answer. \
                     Check this machine's link to Orbit, then try again."
                .to_owned(),
        },
        HubCallError::Invalid => AnnotationError::Store {
            reason: "The Orbit Hub answered with annotations this version cannot read.".to_owned(),
        },
        HubCallError::Refused { status: 404, .. } => AnnotationError::NotFound {
            project_id: scope.project_id.clone(),
            id,
        },
        HubCallError::Refused {
            status: 409,
            code,
            details,
        } => conflict(&code, &details, id),
        HubCallError::Refused { status, code, .. } if status == 400 || status == 422 => {
            AnnotationError::Invalid {
                reason: format!("The Orbit Hub refused this annotation change ({code})."),
            }
        }
        HubCallError::Refused { status, code, .. } => AnnotationError::Store {
            reason: format!(
                "The Orbit Hub could not change this project's annotations (HTTP {status}, {code})."
            ),
        },
    }
}

fn conflict(code: &str, details: &Value, id: String) -> AnnotationError {
    let status = details["status"].as_str().unwrap_or("changed").to_owned();
    match code {
        "annotation.not_claimable" => AnnotationError::Conflict {
            id,
            status,
            expected: "todo".to_owned(),
        },
        "annotation.not_claimed" => AnnotationError::Conflict {
            id,
            status,
            expected: "in_progress".to_owned(),
        },
        "annotation.claimed" => AnnotationError::NotHolder { id, holder: None },
        "annotation.revision_conflict" => AnnotationError::Conflict {
            id,
            status: "changed since it was read".to_owned(),
            expected: "unchanged".to_owned(),
        },
        "annotation.done" => AnnotationError::Conflict {
            id,
            status: "done".to_owned(),
            expected: "todo or in_progress".to_owned(),
        },
        "annotation.removed" | "annotation.capture_removed" => AnnotationError::Removed { id },
        "annotations.task_archived" => AnnotationError::Invalid {
            reason: format!("Annotation {id}'s task was archived; it takes no further changes."),
        },
        "annotation_asset.conflict" => AnnotationError::Invalid {
            reason: format!(
                "Annotation {id} already has another screenshot in Orbit; a screenshot is never replaced."
            ),
        },
        "annotation.target_unavailable" => AnnotationError::Invalid {
            reason: "Orbit cannot place this capture in this Instance's Project.".to_owned(),
        },
        other => AnnotationError::Invalid {
            reason: format!("The Orbit Hub refused this annotation change ({other})."),
        },
    }
}

/// The image type of a staged screenshot file, by its extension.
fn screenshot_type(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// A staged screenshot as the Hub takes it: its image type and bytes. A file of another type,
/// a larger one or one that cannot be read is refused, and its capture stays staged.
async fn staged_screenshot(id: &str, path: &Path) -> Result<HubUpload, AnnotationError> {
    let content_type = screenshot_type(path).ok_or_else(|| AnnotationError::Invalid {
        reason: format!(
            "The screenshot of staged capture {id} is not a PNG, JPEG or WebP file, so it stays on this server."
        ),
    })?;
    let unreadable = |error: std::io::Error| {
        eprintln!("annotations: Could not read a staged screenshot. {error}");
        AnnotationError::Store {
            reason: format!("Could not read the screenshot of staged capture {id}."),
        }
    };
    let size = tokio::fs::metadata(path).await.map_err(unreadable)?.len();
    if usize::try_from(size)
        .ok()
        .is_none_or(|size| size > MAX_SCREENSHOT_BYTES)
    {
        return Err(AnnotationError::Invalid {
            reason: format!(
                "The screenshot of staged capture {id} is larger than Orbit takes (8 MiB)."
            ),
        });
    }
    let bytes = tokio::fs::read(path).await.map_err(unreadable)?;
    Ok(HubUpload {
        content_type,
        bytes,
    })
}

/// One owned Hub annotation: its owner thread and the Conn Server record.
struct Owned {
    owner: String,
    record: Value,
}

/// The Hub as the managing store of this server's [`Annotations`](crate::services::annotations::Annotations).
pub(crate) struct HubAnnotations {
    /// The Hub client, or why there is none: then every managed call fails.
    client: Result<HubAnnotationClient, String>,
    environment_id: String,
    descriptor: watch::Receiver<Value>,
    served_folder: PathBuf,
    roots: Arc<dyn ProjectRoots>,
    engine: Arc<dyn Engine>,
}

impl std::fmt::Debug for HubAnnotations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubAnnotations")
            .field("environment_id", &self.environment_id)
            .field("served_folder", &self.served_folder)
            .finish_non_exhaustive()
    }
}

impl HubAnnotations {
    /// The Hub store of `environment`: its id, its Orbit facts (reloaded with the file) and the
    /// folder it serves. Without a `client`, managed projects stay managed and every call on
    /// them fails.
    pub(crate) fn new(
        client: Result<HubAnnotationClient, String>,
        environment: &Environment,
        roots: Arc<dyn ProjectRoots>,
        engine: Arc<dyn Engine>,
    ) -> Self {
        Self {
            client,
            environment_id: environment.environment_id().to_owned(),
            descriptor: environment.subscribe_descriptor(),
            served_folder: environment.cwd.clone(),
            roots,
            engine,
        }
    }

    fn client(&self) -> Result<&HubAnnotationClient, AnnotationError> {
        self.client.as_ref().map_err(|error| AnnotationError::Store {
            reason: format!(
                "This project's annotations live in the Orbit Hub, which this server cannot reach: {error}"
            ),
        })
    }

    fn owner<'a>(&'a self, thread_id: &'a str) -> HubOwner<'a> {
        HubOwner {
            environment_id: &self.environment_id,
            thread_id,
        }
    }

    fn orbit(&self) -> Option<OrbitFacts> {
        OrbitFacts::of_descriptor(&self.descriptor.borrow())
    }

    /// Whether `project_id` is the checkout this server serves for its Orbit Project.
    async fn resolve(&self, project_id: String) -> Result<Option<ManagedScope>, AnnotationError> {
        let Some(orbit) = self.orbit() else {
            return Ok(None);
        };
        let root = self.roots.root(project_id.clone()).await.map_err(|error| {
            eprintln!("annotations: Could not read the project. {error}");
            AnnotationError::Store {
                reason: "Could not read the project.".to_owned(),
            }
        })?;
        let Some(root) = root else {
            return Ok(None);
        };
        let (Ok(root), Ok(served)) = (
            tokio::fs::canonicalize(&root).await,
            tokio::fs::canonicalize(&self.served_folder).await,
        ) else {
            return Ok(None);
        };
        Ok((root == served).then_some(ManagedScope {
            project_id,
            orbit_project_id: orbit.project_id,
        }))
    }

    /// The live threads of `project_id` on this server: the owners whose annotations the
    /// user's view gathers.
    async fn threads(&self, project_id: &str) -> Result<Vec<String>, AnnotationError> {
        let shell = self
            .engine
            .shell_snapshot()
            .await
            .map_err(|_| AnnotationError::Store {
                reason: "Could not read the project's threads.".to_owned(),
            })?;
        Ok(shell["threads"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|t| t["projectId"] == project_id && t["deletedAt"].is_null())
            .filter_map(|t| t["id"].as_str().map(str::to_owned))
            .collect())
    }

    /// The annotations `thread_id` owns in the scope's Project, with their owner.
    async fn owned_by(
        &self,
        scope: &ManagedScope,
        thread_id: &str,
    ) -> Result<Vec<Owned>, AnnotationError> {
        let rows = self
            .client()?
            .list(self.owner(thread_id), scope.orbit_project_id)
            .await
            .map_err(|e| hub_error(e, scope, None))?;
        Ok(rows
            .iter()
            .filter_map(|row| conn_server_record(scope, row))
            .map(|record| Owned {
                owner: thread_id.to_owned(),
                record,
            })
            .collect())
    }

    /// Every annotation `viewer` sees, with its owner, by number.
    async fn visible(
        &self,
        scope: &ManagedScope,
        viewer: &AnnotationViewer,
    ) -> Result<Vec<Owned>, AnnotationError> {
        let owners = match viewer {
            AnnotationViewer::Thread(thread) => vec![thread.clone()],
            AnnotationViewer::User => self.threads(&scope.project_id).await?,
        };
        let mut all = Vec::new();
        for owner in owners {
            all.extend(self.owned_by(scope, &owner).await?);
        }
        all.sort_by_key(|owned| owned.record["number"].as_i64().unwrap_or(i64::MAX));
        Ok(all)
    }

    /// The annotation `id` that `viewer` sees, or not found.
    async fn find(
        &self,
        scope: &ManagedScope,
        id: &str,
        viewer: &AnnotationViewer,
    ) -> Result<Owned, AnnotationError> {
        hub_id(scope, id)?;
        self.visible(scope, viewer)
            .await?
            .into_iter()
            .find(|owned| owned.record["id"] == id)
            .ok_or_else(|| AnnotationError::NotFound {
                project_id: scope.project_id.clone(),
                id: id.to_owned(),
            })
    }

    /// The owner thread of a call by `viewer`: the thread itself, or for the user the
    /// annotation's owner.
    async fn owner_for(
        &self,
        scope: &ManagedScope,
        id: &str,
        viewer: &AnnotationViewer,
    ) -> Result<String, AnnotationError> {
        match viewer {
            AnnotationViewer::Thread(thread) => {
                hub_id(scope, id)?;
                Ok(thread.clone())
            }
            AnnotationViewer::User => Ok(self.find(scope, id, viewer).await?.owner),
        }
    }

    fn record(&self, scope: &ManagedScope, hub: &Value) -> Result<Value, AnnotationError> {
        conn_server_record(scope, hub).ok_or_else(|| hub_error(HubCallError::Invalid, scope, None))
    }

    async fn claim_one(
        &self,
        scope: &ManagedScope,
        id: &str,
        owner: &str,
    ) -> Result<Value, AnnotationError> {
        let n = hub_id(scope, id)?;
        let hub = self
            .client()?
            .claim(n, self.owner(owner), None)
            .await
            .map_err(|e| hub_error(e, scope, Some(id)))?;
        self.record(scope, &hub)
    }

    /// A completion or release the Hub refused because the annotation already is where the
    /// call would put it (`settled`): Conn Server answers it unchanged, as the local store does.
    async fn unchanged(
        &self,
        scope: &ManagedScope,
        id: &str,
        owner: &str,
        error: HubCallError,
        settled: &str,
    ) -> Result<Value, AnnotationError> {
        let already = matches!(
            &error,
            HubCallError::Refused { status: 409, code, details }
                if code == "annotation.not_claimed" && details["status"] == settled
        );
        if !already {
            return Err(hub_error(error, scope, Some(id)));
        }
        self.owned_by(scope, owner)
            .await?
            .into_iter()
            .find(|owned| owned.record["id"] == id)
            .map(|owned| owned.record)
            .ok_or_else(|| AnnotationError::NotFound {
                project_id: scope.project_id.clone(),
                id: id.to_owned(),
            })
    }

    /// Hands annotation `id` to thread `to` on this server (`annotation:reassign`), fenced on
    /// the revision just read. The draft replay creates each capture owned by its launched
    /// thread, so it needs no handover.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "no Conn Server path hands a managed annotation to another thread yet"
        )
    )]
    pub(crate) async fn reassign(
        &self,
        scope: &ManagedScope,
        id: &str,
        to: &str,
    ) -> Result<Value, AnnotationError> {
        let n = hub_id(scope, id)?;
        let found = self.find(scope, id, &AnnotationViewer::User).await?;
        let revision = found.record["revision"].as_i64().unwrap_or_default();
        let hub = self
            .client()?
            .reassign(n, self.owner(&found.owner), revision, self.owner(to))
            .await
            .map_err(|e| hub_error(e, scope, Some(id)))?;
        self.record(scope, &hub)
    }
}

/// The claim a completion or release names: a holder must still hold it; otherwise any.
fn claimant(check: &ClaimCheck) -> Option<&str> {
    match check {
        ClaimCheck::HeldBy(Some(holder)) => Some(holder),
        ClaimCheck::HeldBy(None) | ClaimCheck::Any => None,
    }
}

/// Whether removal `filter` keeps a record: `done` only done ones, `idle` all but in progress.
fn removable(filter: Option<&AnnotationRemoveInputScope>, record: &Value) -> bool {
    match filter {
        None => true,
        Some(AnnotationRemoveInputScope::Done) => record["status"] == "done",
        Some(AnnotationRemoveInputScope::Idle) => record["status"] != "in_progress",
    }
}

impl ManagedAnnotations for HubAnnotations {
    fn scope(
        &self,
        project_id: String,
    ) -> BoxFuture<'_, Result<Option<ManagedScope>, AnnotationError>> {
        Box::pin(self.resolve(project_id))
    }

    fn list(
        &self,
        scope: ManagedScope,
        viewer: AnnotationViewer,
    ) -> BoxFuture<'_, Result<Vec<Value>, AnnotationError>> {
        Box::pin(async move {
            Ok(self
                .visible(&scope, &viewer)
                .await?
                .into_iter()
                .map(|owned| owned.record)
                .collect())
        })
    }

    fn create(
        &self,
        scope: ManagedScope,
        capture: AnnotationCapture,
        thread_id: String,
    ) -> BoxFuture<'_, Result<Value, AnnotationError>> {
        Box::pin(async move {
            let orbit = self.orbit().ok_or_else(|| AnnotationError::Store {
                reason: "This Instance's Orbit Project is no longer known.".to_owned(),
            })?;
            let intake = hub_intake(
                &scope.project_id,
                &orbit,
                &self.environment_id,
                &thread_id,
                &capture,
            )?;
            let hub = self
                .client()?
                .intake(intake.body, &intake.idempotency_key)
                .await
                .map_err(|e| hub_error(e, &scope, Some(&capture.id)))?;
            self.record(&scope, &hub)
        })
    }

    fn replay(
        &self,
        scope: ManagedScope,
        staged: StagedAnnotation,
        thread_id: String,
    ) -> BoxFuture<'_, Result<Value, AnnotationError>> {
        Box::pin(async move {
            let id = staged.annotation_id.as_str();
            let capture = staged.capture()?;
            let orbit = self.orbit().ok_or_else(|| AnnotationError::Store {
                reason: "This Instance's Orbit Project is no longer known.".to_owned(),
            })?;
            let intake = hub_intake(
                &scope.project_id,
                &orbit,
                &self.environment_id,
                &thread_id,
                &capture,
            )?;
            // Read before any Hub write: a screenshot that cannot go fails the replay first.
            let upload = match &staged.screenshot {
                Some(path) => Some(staged_screenshot(id, path).await?),
                None => None,
            };
            let client = self.client()?;
            let hub = client
                .intake(intake.body, &intake.idempotency_key)
                .await
                .map_err(|e| hub_error(e, &scope, Some(id)))?;
            let mut record = self.record(&scope, &hub)?;
            if let Some(upload) = upload {
                let n = hub["id"]
                    .as_i64()
                    .ok_or_else(|| hub_error(HubCallError::Invalid, &scope, Some(id)))?;
                client
                    .upload_screenshot(n, self.owner(&thread_id), upload)
                    .await
                    .map_err(|e| hub_error(e, &scope, Some(id)))?;
                record["hasScreenshot"] = json!(true);
            }
            Ok(record)
        })
    }

    fn update(
        &self,
        scope: ManagedScope,
        id: String,
        comment: String,
        viewer: AnnotationViewer,
    ) -> BoxFuture<'_, Result<Value, AnnotationError>> {
        Box::pin(async move {
            let n = hub_id(&scope, &id)?;
            let found = self.find(&scope, &id, &viewer).await?;
            let revision = found.record["revision"].as_i64().unwrap_or_default();
            let hub = self
                .client()?
                .update(n, self.owner(&found.owner), revision, &comment)
                .await
                .map_err(|e| hub_error(e, &scope, Some(&id)))?;
            self.record(&scope, &hub)
        })
    }

    fn claim(
        &self,
        scope: ManagedScope,
        id: Option<String>,
        caller: Option<String>,
    ) -> BoxFuture<'_, Result<Option<Value>, AnnotationError>> {
        Box::pin(async move {
            let viewer = AnnotationViewer::of_caller(caller.as_deref());
            match (id, caller) {
                (Some(id), Some(caller)) => self.claim_one(&scope, &id, &caller).await.map(Some),
                (Some(id), None) => {
                    let owner = self.owner_for(&scope, &id, &viewer).await?;
                    self.claim_one(&scope, &id, &owner).await.map(Some)
                }
                (None, _) => {
                    // The oldest waiting one that is not a question.
                    let next = self
                        .visible(&scope, &viewer)
                        .await?
                        .into_iter()
                        .find(|o| o.record["status"] == "todo" && o.record["question"] != true);
                    let Some(next) = next else {
                        return Ok(None);
                    };
                    let id = next.record["id"].as_str().unwrap_or_default().to_owned();
                    self.claim_one(&scope, &id, &next.owner).await.map(Some)
                }
            }
        })
    }

    fn complete(
        &self,
        scope: ManagedScope,
        id: String,
        summary: Option<String>,
        check: ClaimCheck,
        viewer: AnnotationViewer,
    ) -> BoxFuture<'_, Result<Value, AnnotationError>> {
        Box::pin(async move {
            let n = hub_id(&scope, &id)?;
            let owner = self.owner_for(&scope, &id, &viewer).await?;
            let sent = self
                .client()?
                .complete(n, self.owner(&owner), claimant(&check), summary.as_deref())
                .await;
            match sent {
                Ok(hub) => self.record(&scope, &hub),
                Err(error) => self.unchanged(&scope, &id, &owner, error, "done").await,
            }
        })
    }

    fn release(
        &self,
        scope: ManagedScope,
        id: String,
        summary: Option<String>,
        question: bool,
        check: ClaimCheck,
        viewer: AnnotationViewer,
    ) -> BoxFuture<'_, Result<Value, AnnotationError>> {
        Box::pin(async move {
            let n = hub_id(&scope, &id)?;
            let owner = self.owner_for(&scope, &id, &viewer).await?;
            let sent = self
                .client()?
                .release(
                    n,
                    self.owner(&owner),
                    claimant(&check),
                    summary.as_deref(),
                    question,
                )
                .await;
            match sent {
                Ok(hub) => self.record(&scope, &hub),
                Err(error) if question => Err(hub_error(error, &scope, Some(&id))),
                Err(error) => self.unchanged(&scope, &id, &owner, error, "todo").await,
            }
        })
    }

    fn remove(
        &self,
        scope: ManagedScope,
        ids: Option<Vec<String>>,
        filter: Option<AnnotationRemoveInputScope>,
    ) -> BoxFuture<'_, Result<Vec<String>, AnnotationError>> {
        Box::pin(async move {
            if let Some(ids) = &ids {
                for id in ids {
                    hub_id(&scope, id)?;
                }
            }
            let all = self.visible(&scope, &AnnotationViewer::User).await?;
            let chosen: Vec<Owned> = match &ids {
                Some(ids) => all
                    .into_iter()
                    .filter(|o| ids.iter().any(|id| o.record["id"] == id.as_str()))
                    .collect(),
                None => all
                    .into_iter()
                    .filter(|o| removable(filter.as_ref(), &o.record))
                    .collect(),
            };
            let mut removed = Vec::new();
            for owned in chosen {
                let id = owned.record["id"].as_str().unwrap_or_default().to_owned();
                let n = hub_id(&scope, &id)?;
                let gone = self
                    .client()?
                    .delete(n, self.owner(&owned.owner))
                    .await
                    .map_err(|e| hub_error(e, &scope, Some(&id)))?;
                if gone {
                    removed.push(id);
                }
            }
            Ok(removed)
        })
    }
}

#[cfg(test)]
#[path = "hub_annotations_tests.rs"]
mod tests;
