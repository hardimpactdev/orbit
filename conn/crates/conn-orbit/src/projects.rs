//! First-party Orbit Projects client (`GET /api/v1/projects`).
//!
//! Orbit owns Projects as the single source of truth (`docs/scope.md` §5). This module provides a
//! GPUI-free, leniently parsed client over [`GatewayTransport`] so both `conn-gpui` and future
//! SwiftUI iOS targets can discover and resolve Orbit Projects without maintaining a separate
//! Conn-only project registry.

pub mod cache;

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::gateway::{GatewayError, GatewayRequest, GatewayTransport, OrbitGateway};
use super::profile::{ProfileError, ProfileResult};

/// One active Orbit Instance route belonging to an Orbit Project (`GET /api/v1/instances`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitInstanceRoute {
    pub id: i64,
    pub name: String,
    pub project_slug: String,
    pub status: String,
    #[serde(default)]
    pub domain: Option<String>,
    pub url: String,
}

impl OrbitInstanceRoute {
    /// True when this is the project's canonical `default` instance.
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.name.eq_ignore_ascii_case("default")
    }
}

/// A first-party Orbit Project returned by Orbit Gateway (`GET /api/v1/projects`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitProject {
    pub id: i64,
    pub slug: String,
    pub name: String,
    #[serde(default)]
    pub repository: Option<String>,
    #[serde(default)]
    pub node_name: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub instance_count: usize,
}

impl OrbitProject {
    /// True when `query` matches this project's `slug` or `name` (trimmed, ASCII case-insensitive).
    #[must_use]
    pub fn matches_slug_or_name(&self, query: &str) -> bool {
        let needle = query.trim();
        !needle.is_empty()
            && (self.slug.eq_ignore_ascii_case(needle) || self.name.eq_ignore_ascii_case(needle))
    }
}

/// Finds a project by case-insensitive `slug`.
#[must_use]
pub fn find_project_by_slug<'a>(
    projects: &'a [OrbitProject],
    slug: &str,
) -> Option<&'a OrbitProject> {
    let needle = slug.trim();
    if needle.is_empty() {
        return None;
    }
    projects
        .iter()
        .find(|project| project.slug.eq_ignore_ascii_case(needle))
}

/// Finds a project by case-insensitive `name`.
#[must_use]
pub fn find_project_by_name<'a>(
    projects: &'a [OrbitProject],
    name: &str,
) -> Option<&'a OrbitProject> {
    let needle = name.trim();
    if needle.is_empty() {
        return None;
    }
    projects
        .iter()
        .find(|project| project.name.eq_ignore_ascii_case(needle))
}

/// Finds a project by `slug` first, falling back to `name` (both ASCII case-insensitive).
#[must_use]
pub fn find_project<'a>(
    projects: &'a [OrbitProject],
    slug_or_name: &str,
) -> Option<&'a OrbitProject> {
    find_project_by_slug(projects, slug_or_name)
        .or_else(|| find_project_by_name(projects, slug_or_name))
}

/// Client for reading first-party Orbit Projects over [`GatewayTransport`].
#[derive(Clone)]
pub struct OrbitProjectsClient {
    transport: Arc<dyn GatewayTransport>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<OrbitProjectsClient>();
};

impl std::fmt::Debug for OrbitProjectsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrbitProjectsClient")
            .finish_non_exhaustive()
    }
}

impl OrbitProjectsClient {
    /// Builds a projects client backed by the live macOS [`OrbitGateway`].
    ///
    /// # Errors
    /// Returns [`GatewayError`] if the underlying HTTP client cannot be constructed.
    pub fn live() -> Result<Self, GatewayError> {
        Ok(Self::new(Arc::new(OrbitGateway::new()?)))
    }

    /// Builds a projects client backed by an arbitrary [`GatewayTransport`] (live or mock).
    #[must_use]
    pub fn new(transport: Arc<dyn GatewayTransport>) -> Self {
        Self { transport }
    }

    /// Lists all Orbit Projects visible to this Node (`GET /api/v1/projects`).
    ///
    /// # Errors
    /// Returns [`ProfileError::Unreachable`] on network failures, [`ProfileError::Gateway`] on
    /// non-2xx HTTP statuses, or [`ProfileError::InvalidResponse`] if the payload envelope is
    /// unrecognized.
    pub async fn list_projects(&self) -> ProfileResult<Vec<OrbitProject>> {
        let rows = list_rows(&*self.transport, GatewayRequest::get("/projects").at_root()).await?;
        Ok(rows.iter().filter_map(decode_project).collect())
    }

    /// Fetches all projects and looks up one by `slug` (preferred) or `name`.
    ///
    /// # Errors
    /// Propagates any error from [`Self::list_projects`].
    pub async fn find_project(&self, slug_or_name: &str) -> ProfileResult<Option<OrbitProject>> {
        let projects = self.list_projects().await?;
        Ok(find_project(&projects, slug_or_name).cloned())
    }

    /// Lists active routed Orbit Instances belonging to `project_slug` (`GET /api/v1/instances`),
    /// sorted with `default` first followed alphabetically by instance name.
    ///
    /// # Errors
    /// Returns [`ProfileError::Unreachable`], [`ProfileError::Gateway`], or
    /// [`ProfileError::InvalidResponse`] on transport, HTTP, or envelope errors.
    pub async fn list_project_instances(
        &self,
        project_slug: &str,
    ) -> ProfileResult<Vec<OrbitInstanceRoute>> {
        let request = GatewayRequest::get("/instances")
            .at_root()
            .with_query("project", project_slug);
        let rows = list_rows(&*self.transport, request).await?;
        decode_instance_routes(&serde_json::json!({"data": rows}), project_slug).ok_or_else(|| {
            ProfileError::InvalidResponse {
                path: "/instances".to_owned(),
            }
        })
    }
}

/// Follows Omega's opaque cursors through an entire core registry.
pub(crate) async fn list_rows(
    transport: &dyn GatewayTransport,
    mut request: GatewayRequest,
) -> ProfileResult<Vec<Value>> {
    let mut all = Vec::new();
    let mut cursors = std::collections::HashSet::new();
    let path = request.path.clone();
    request = request.with_query("limit", "200");
    loop {
        let response = transport
            .send(request.clone())
            .await
            .map_err(|error| ProfileError::Unreachable(error.to_string()))?;
        let envelope = super::thread_start::parse_response_envelope(&path, response)?;
        let invalid = || ProfileError::InvalidResponse { path: path.clone() };
        let mut envelope = envelope;
        let data = envelope
            .get_mut("data")
            .and_then(Value::as_array_mut)
            .ok_or_else(invalid)?;
        all.append(data);
        match &envelope["meta"]["next_cursor"] {
            Value::Null => return Ok(all),
            Value::String(cursor) if cursors.insert(cursor.clone()) => {
                request = request.with_query("cursor", cursor);
            }
            _ => return Err(invalid()),
        }
    }
}

/// Leniently decodes routed Orbit Instances for `project_slug` from a `GET /api/v1/instances`
/// response envelope.
///
/// Only active instances with a non-empty `url` (or `route.domain`) are included, sorted with
/// `default` first and then alphabetically by instance name.
#[must_use]
pub fn decode_instance_routes(json: &Value, project_slug: &str) -> Option<Vec<OrbitInstanceRoute>> {
    let needle = project_slug.trim();
    let rows = json
        .get("data")
        .and_then(|data| {
            data.as_array()
                .or_else(|| data.get("instances").and_then(Value::as_array))
        })
        .or_else(|| json.get("instances").and_then(Value::as_array))
        .or_else(|| json.as_array())?;

    if needle.is_empty() {
        return Some(Vec::new());
    }

    let mut routes: Vec<OrbitInstanceRoute> = rows
        .iter()
        .filter_map(|row| decode_instance_route(row, needle))
        .collect();
    routes.sort_by(|a, b| {
        b.is_default().cmp(&a.is_default()).then_with(|| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        })
    });
    Some(routes)
}

fn decode_instance_route(value: &Value, target_project_slug: &str) -> Option<OrbitInstanceRoute> {
    let obj = value.as_object()?;
    let id = obj.get("id").and_then(Value::as_i64)?;
    let name = optional_text(obj.get("name"))?;
    let slug = optional_text(
        obj.get("project")
            .and_then(|project| {
                if project.is_string() {
                    Some(project)
                } else {
                    project.get("slug")
                }
            })
            .or_else(|| obj.get("project_slug")),
    )?;
    if !slug.eq_ignore_ascii_case(target_project_slug) {
        return None;
    }
    let status = optional_text(obj.get("status")).unwrap_or_else(|| "active".to_owned());
    if !status.eq_ignore_ascii_case("active") {
        return None;
    }
    let domain = optional_text(obj.get("domain"))
        .or_else(|| optional_text(obj.get("route").and_then(|route| route.get("domain"))));
    let url = optional_text(obj.get("url"))
        .or_else(|| domain.as_deref().map(|host| format!("https://{host}")))?;
    Some(OrbitInstanceRoute {
        id,
        name,
        project_slug: slug,
        status,
        domain,
        url,
    })
}

/// Leniently decodes a Gateway projects response envelope.
///
/// Accepts:
/// - `{ "data": [ ... ] }`
/// - `{ "data": { "projects": [ ... ] } }`
/// - `{ "projects": [ ... ] }`
/// - `[ ... ]`
///
/// Individual malformed rows are skipped rather than failing the whole list, matching `tasks.rs`
/// and `fleet.rs` conventions.
#[must_use]
pub fn decode_projects(json: &Value) -> Option<Vec<OrbitProject>> {
    let rows = json
        .get("data")
        .and_then(|data| {
            data.as_array()
                .or_else(|| data.get("projects").and_then(Value::as_array))
        })
        .or_else(|| json.get("projects").and_then(Value::as_array))
        .or_else(|| json.as_array())?;

    Some(rows.iter().filter_map(decode_project).collect())
}

fn optional_text(value: Option<&Value>) -> Option<String> {
    let trimmed = value?.as_str()?.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn decode_project(value: &Value) -> Option<OrbitProject> {
    let obj = value.as_object()?;
    let id = obj.get("id").and_then(Value::as_i64)?;
    let slug = optional_text(obj.get("slug"))?;
    let name = optional_text(obj.get("name")).unwrap_or_else(|| slug.clone());
    let repository = optional_text(
        obj.get("repository")
            .or_else(|| obj.get("repository_url"))
            .or_else(|| obj.get("repo")),
    );
    let node_name = optional_text(
        obj.get("node_name")
            .or_else(|| obj.get("default_node_name")),
    )
    .or_else(|| {
        obj.get("node")
            .and_then(|node| optional_text(Some(node)).or_else(|| optional_text(node.get("name"))))
    });
    let icon = optional_text(obj.get("icon"));
    let color = optional_text(obj.get("color"));
    let instance_count = obj
        .get("instance_count")
        .or_else(|| obj.get("instances_count"))
        .and_then(Value::as_u64)
        .and_then(|count| usize::try_from(count).ok())
        .or_else(|| obj.get("instances").and_then(Value::as_array).map(Vec::len))
        .unwrap_or(0);

    Some(OrbitProject {
        id,
        slug,
        name,
        repository,
        node_name,
        icon,
        color,
        instance_count,
    })
}

/// The Gateway path of the bulk Project, icon and filing snapshot (`project:sync`).
pub const PROJECT_SYNC_PATH: &str = "/project-sync";

/// A Project's shared icon, exactly as `project:update` writes it and `project:sync` returns it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum OrbitProjectIcon {
    /// A Lucide icon name, such as `rocket`, in one of the Project icon colors.
    Lucide {
        name: String,
        color: ProjectIconColor,
    },
    /// A single emoji.
    Emoji { emoji: String },
    /// One or two characters in one of the Project icon colors.
    Monogram {
        text: String,
        color: ProjectIconColor,
    },
}

pub use conn_gateway_api::types::ProjectIconColor;

/// A Project in a [`ProjectSyncSnapshot`]: its identity, and its icon with the revision an icon
/// write names as `expected_icon_revision`. `icon` is `None` when the Project has no icon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSyncProject {
    pub id: i64,
    pub slug: String,
    pub name: String,
    #[serde(deserialize_with = "required_nullable")]
    pub icon: Option<OrbitProjectIcon>,
    pub icon_revision: i64,
}

/// A General thread filed into a Project. `updated_at` moves on with every file or move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSyncFiling {
    pub environment_id: String,
    pub thread_id: String,
    pub project_id: i64,
    pub updated_at: String,
}

/// The row caps the Gateway read the snapshot under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSyncLimits {
    pub projects: usize,
    pub filings: usize,
}

/// One authoritative `GET /api/v1/project-sync` snapshot, validated as a whole.
///
/// `environments` lists every Conn environment whose filings the snapshot holds in full: a thread
/// in a listed environment without a filing is unfiled. An unlisted environment says nothing about
/// its threads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSyncSnapshot {
    pub environments: Vec<String>,
    pub projects: Vec<ProjectSyncProject>,
    pub filings: Vec<ProjectSyncFiling>,
    pub limits: ProjectSyncLimits,
}

/// Where a General thread is filed according to a [`ProjectSyncSnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadFiling {
    /// Filed into the Project with this id.
    Filed(i64),
    /// The thread's environment is listed and holds no filing for it.
    Unfiled,
    /// The snapshot does not cover the thread's environment.
    Unknown,
}

impl ProjectSyncSnapshot {
    /// Where `thread_id` in `environment_id` is filed.
    #[must_use]
    pub fn filing_of(&self, environment_id: &str, thread_id: &str) -> ThreadFiling {
        if !self.environments.iter().any(|env| env == environment_id) {
            return ThreadFiling::Unknown;
        }
        self.filings
            .iter()
            .find(|f| f.environment_id == environment_id && f.thread_id == thread_id)
            .map_or(ThreadFiling::Unfiled, |f| ThreadFiling::Filed(f.project_id))
    }

    /// The Project with `id`.
    #[must_use]
    pub fn project(&self, id: i64) -> Option<&ProjectSyncProject> {
        self.projects.iter().find(|p| p.id == id)
    }
}

/// Why a `project:sync` response was refused whole.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProjectSyncInvalid {
    #[error("the response is not a project:sync snapshot: {0}")]
    Shape(String),
    #[error("{0} is empty")]
    Empty(&'static str),
    #[error("{0} {1} appears twice")]
    Duplicate(&'static str, String),
    #[error("{0} must be positive, got {1}")]
    NotPositive(&'static str, i64),
    #[error(
        "filing {environment_id}/{thread_id} names Project {project_id}, which is not in the snapshot"
    )]
    UnknownProject {
        environment_id: String,
        thread_id: String,
        project_id: i64,
    },
    #[error("filing {environment_id}/{thread_id} is in an environment the snapshot does not list")]
    UnlistedEnvironment {
        environment_id: String,
        thread_id: String,
    },
    #[error("the snapshot holds {count} {kind}, over its cap of {limit}")]
    OverLimit {
        kind: &'static str,
        count: usize,
        limit: usize,
    },
}

fn required_nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

/// Decodes and validates a whole `project:sync` envelope (`{ "data": { ... } }`).
///
/// Every field is required (an icon is an explicit `null` when cleared), ids are positive,
/// projects, environments and `(environment, thread)` filings are unique, every filing names a
/// listed environment and a Project in the same snapshot, and no list exceeds its cap. Any
/// violation refuses the whole snapshot, so a partial one is never applied.
///
/// # Errors
/// Returns the first [`ProjectSyncInvalid`] found.
pub fn decode_project_sync(json: &Value) -> Result<ProjectSyncSnapshot, ProjectSyncInvalid> {
    let data = json
        .get("data")
        .ok_or_else(|| ProjectSyncInvalid::Shape("missing data".to_owned()))?;
    let snapshot: ProjectSyncSnapshot = serde_path_to_error::deserialize(data)
        .map_err(|e| ProjectSyncInvalid::Shape(e.to_string()))?;
    validate_project_sync(&snapshot)?;
    Ok(snapshot)
}

fn validate_project_sync(snapshot: &ProjectSyncSnapshot) -> Result<(), ProjectSyncInvalid> {
    use std::collections::HashSet;
    let ProjectSyncLimits {
        projects: max_projects,
        filings: max_filings,
    } = snapshot.limits;
    if snapshot.projects.len() > max_projects {
        return Err(ProjectSyncInvalid::OverLimit {
            kind: "projects",
            count: snapshot.projects.len(),
            limit: max_projects,
        });
    }
    if snapshot.filings.len() > max_filings {
        return Err(ProjectSyncInvalid::OverLimit {
            kind: "filings",
            count: snapshot.filings.len(),
            limit: max_filings,
        });
    }
    let mut environments = HashSet::with_capacity(snapshot.environments.len());
    for env in &snapshot.environments {
        if env.trim().is_empty() {
            return Err(ProjectSyncInvalid::Empty("environment id"));
        }
        if !environments.insert(env.as_str()) {
            return Err(ProjectSyncInvalid::Duplicate("environment", env.clone()));
        }
    }
    let mut projects = HashSet::with_capacity(snapshot.projects.len());
    for project in &snapshot.projects {
        if project.id <= 0 {
            return Err(ProjectSyncInvalid::NotPositive("project id", project.id));
        }
        if project.icon_revision < 0 {
            return Err(ProjectSyncInvalid::Shape(format!(
                "project {} has a negative icon_revision",
                project.id
            )));
        }
        if project.slug.trim().is_empty() {
            return Err(ProjectSyncInvalid::Empty("project slug"));
        }
        if !projects.insert(project.id) {
            return Err(ProjectSyncInvalid::Duplicate(
                "project",
                project.id.to_string(),
            ));
        }
    }
    let mut threads = HashSet::with_capacity(snapshot.filings.len());
    for filing in &snapshot.filings {
        if filing.thread_id.trim().is_empty() {
            return Err(ProjectSyncInvalid::Empty("thread id"));
        }
        if filing.updated_at.trim().is_empty() {
            return Err(ProjectSyncInvalid::Empty("filing updated_at"));
        }
        if !environments.contains(filing.environment_id.as_str()) {
            return Err(ProjectSyncInvalid::UnlistedEnvironment {
                environment_id: filing.environment_id.clone(),
                thread_id: filing.thread_id.clone(),
            });
        }
        if !projects.contains(&filing.project_id) {
            return Err(ProjectSyncInvalid::UnknownProject {
                environment_id: filing.environment_id.clone(),
                thread_id: filing.thread_id.clone(),
                project_id: filing.project_id,
            });
        }
        if !threads.insert((filing.environment_id.as_str(), filing.thread_id.as_str())) {
            return Err(ProjectSyncInvalid::Duplicate(
                "filing",
                format!("{}/{}", filing.environment_id, filing.thread_id),
            ));
        }
    }
    Ok(())
}

/// A General thread, by environment and thread id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SyncedThread {
    pub environment_id: String,
    pub thread_id: String,
}

/// A thread whose filing moved from one Project to another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadReassignment {
    pub thread: SyncedThread,
    pub from_project_id: i64,
    pub to_project_id: i64,
}

/// A Project whose icon changed; `icon` is `None` when it was cleared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectIconChange {
    pub project_id: i64,
    pub icon: Option<OrbitProjectIcon>,
    pub icon_revision: i64,
}

/// What a new snapshot changed against the last applied one.
///
/// Unfilings are reported only for environments both snapshots list; a thread in an environment
/// the new snapshot no longer lists is neither filed nor unfiled by it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectSyncChanges {
    /// Threads filed into a Project that were not filed before, with the Project id.
    pub filed: Vec<(SyncedThread, i64)>,
    pub reassigned: Vec<ThreadReassignment>,
    pub unfiled: Vec<SyncedThread>,
    pub icons: Vec<ProjectIconChange>,
    /// Projects in the new snapshot that the last one did not hold.
    pub added_projects: Vec<i64>,
    /// Projects the last snapshot held and the new one does not.
    pub removed_projects: Vec<i64>,
}

impl ProjectSyncChanges {
    /// True when the new snapshot changed nothing a client shows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.filed.is_empty()
            && self.reassigned.is_empty()
            && self.unfiled.is_empty()
            && self.icons.is_empty()
            && self.added_projects.is_empty()
            && self.removed_projects.is_empty()
    }
}

/// Compares `next` with the last applied snapshot (`None` on the first sync, when every filing and
/// set icon counts as new).
#[must_use]
pub fn reconcile_project_sync(
    previous: Option<&ProjectSyncSnapshot>,
    next: &ProjectSyncSnapshot,
) -> ProjectSyncChanges {
    use std::collections::{BTreeMap, BTreeSet};
    let filings = |s: &ProjectSyncSnapshot| -> BTreeMap<SyncedThread, i64> {
        s.filings
            .iter()
            .map(|f| {
                (
                    SyncedThread {
                        environment_id: f.environment_id.clone(),
                        thread_id: f.thread_id.clone(),
                    },
                    f.project_id,
                )
            })
            .collect()
    };
    let projects = |s: &ProjectSyncSnapshot| -> BTreeMap<i64, ProjectSyncProject> {
        s.projects.iter().map(|p| (p.id, p.clone())).collect()
    };
    let empty = ProjectSyncSnapshot {
        environments: Vec::new(),
        projects: Vec::new(),
        filings: Vec::new(),
        limits: next.limits,
    };
    let previous = previous.unwrap_or(&empty);
    let (before, after) = (filings(previous), filings(next));
    let (old_projects, new_projects) = (projects(previous), projects(next));
    let listed: BTreeSet<&str> = next.environments.iter().map(String::as_str).collect();
    let was_listed: BTreeSet<&str> = previous.environments.iter().map(String::as_str).collect();

    let mut changes = ProjectSyncChanges::default();
    for (thread, &project_id) in &after {
        match before.get(thread) {
            None => changes.filed.push((thread.clone(), project_id)),
            Some(&from) if from != project_id => changes.reassigned.push(ThreadReassignment {
                thread: thread.clone(),
                from_project_id: from,
                to_project_id: project_id,
            }),
            Some(_) => {}
        }
    }
    for thread in before.keys() {
        let env = thread.environment_id.as_str();
        if !after.contains_key(thread) && listed.contains(env) && was_listed.contains(env) {
            changes.unfiled.push(thread.clone());
        }
    }
    for (id, project) in &new_projects {
        match old_projects.get(id) {
            None => {
                changes.added_projects.push(*id);
                if project.icon.is_some() {
                    changes.icons.push(icon_change(project));
                }
            }
            Some(old) if old.icon != project.icon || old.icon_revision != project.icon_revision => {
                changes.icons.push(icon_change(project));
            }
            Some(_) => {}
        }
    }
    changes.removed_projects = old_projects
        .keys()
        .filter(|id| !new_projects.contains_key(id))
        .copied()
        .collect();
    changes
}

fn icon_change(project: &ProjectSyncProject) -> ProjectIconChange {
    ProjectIconChange {
        project_id: project.id,
        icon: project.icon.clone(),
        icon_revision: project.icon_revision,
    }
}

/// The result of one applied [`OrbitProjectSync::sync`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectSyncOutcome {
    pub snapshot: Arc<ProjectSyncSnapshot>,
    pub changes: ProjectSyncChanges,
}

/// Bulk Project, icon and filing sync over `GET /api/v1/project-sync`.
///
/// Each [`Self::sync`] sends exactly one request, never one per thread or Project, and follows no
/// cursor. It applies a snapshot only once the whole response validated; on a transport, Gateway
/// or decode error it keeps the last valid snapshot.
#[derive(Clone)]
pub struct OrbitProjectSync {
    transport: Arc<dyn GatewayTransport>,
    /// One sync at a time, so an older response never replaces a newer snapshot.
    in_flight: Arc<tokio::sync::Mutex<()>>,
    last: Arc<std::sync::Mutex<Option<Arc<ProjectSyncSnapshot>>>>,
}

impl std::fmt::Debug for OrbitProjectSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrbitProjectSync").finish_non_exhaustive()
    }
}

impl OrbitProjectSync {
    /// Builds a sync reader over `transport`, with no snapshot yet.
    #[must_use]
    pub fn new(transport: Arc<dyn GatewayTransport>) -> Self {
        Self {
            transport,
            in_flight: Arc::default(),
            last: Arc::default(),
        }
    }

    /// The last snapshot applied, if any.
    #[must_use]
    pub fn last_snapshot(&self) -> Option<Arc<ProjectSyncSnapshot>> {
        self.last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Reads one snapshot, validates it whole, applies it and reports what changed.
    ///
    /// # Errors
    /// Returns [`ProfileError::Unreachable`] on transport failures, [`ProfileError::Gateway`] on a
    /// non-2xx status (such as `422 project_sync.too_large`), or [`ProfileError::InvalidResponse`]
    /// when the response is not a valid snapshot. The last snapshot stays applied in every case.
    pub async fn sync(&self) -> ProfileResult<ProjectSyncOutcome> {
        let _in_flight = self.in_flight.lock().await;
        let response = self
            .transport
            .send(GatewayRequest::get("/project-sync").at_root())
            .await
            .map_err(|error| ProfileError::Unreachable(error.to_string()))?;
        let envelope = super::thread_start::parse_response_envelope(PROJECT_SYNC_PATH, response)?;
        let snapshot = Arc::new(decode_project_sync(&envelope).map_err(|_| {
            ProfileError::InvalidResponse {
                path: PROJECT_SYNC_PATH.to_owned(),
            }
        })?);
        let mut last = self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changes = reconcile_project_sync(last.as_deref(), &snapshot);
        *last = Some(Arc::clone(&snapshot));
        Ok(ProjectSyncOutcome { snapshot, changes })
    }

    /// [`OrbitProjectsClient::write_project_icon`] in turn with this reader's syncs.
    ///
    /// The write holds the same one-at-a-time turn as [`Self::sync`] from sending the `PATCH`
    /// until its answer: a sync started before the write has applied its snapshot before the
    /// write is sent, and one started after it reads what the write left. So a delayed sync can
    /// never deliver an icon older than an accepted write, and writes answer in the order they
    /// were sent. Nothing is applied to the last snapshot; the next sync reports the change.
    ///
    /// # Errors
    /// As [`OrbitProjectsClient::write_project_icon`].
    pub async fn write_project_icon(
        &self,
        slug: &str,
        icon: Option<&OrbitProjectIcon>,
        expected_icon_revision: Option<i64>,
    ) -> Result<ProjectIconWritten, ProjectIconWriteError> {
        let _in_flight = self.in_flight.lock().await;
        OrbitProjectsClient::new(Arc::clone(&self.transport))
            .write_project_icon(slug, icon, expected_icon_revision)
            .await
    }
}

/// The Gateway error code of an icon write that named a stale `expected_icon_revision`.
pub const ICON_REVISION_CONFLICT: &str = "project.icon_revision_conflict";

/// A Project's icon after an accepted write, as `PATCH /api/v1/projects/{project}` returned it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectIconWritten {
    pub icon: Option<OrbitProjectIcon>,
    pub icon_revision: i64,
}

/// Why a Project icon write did not happen.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProjectIconWriteError {
    /// No confirmed `icon_revision` was known: read the Project from Orbit first.
    #[error("Refresh the Project from Orbit before changing its icon.")]
    MissingRevision,
    /// The revision is not one Orbit ever issues.
    #[error("A Project icon revision is a non-negative integer, not {0}.")]
    InvalidRevision(i64),
    /// The Project slug cannot be a single Gateway path segment.
    #[error("That Project cannot be addressed on the Orbit Gateway.")]
    InvalidProject,
    /// `409 project.icon_revision_conflict`: the icon changed since the revision the write named.
    /// Refresh from Orbit and let the user retry deliberately; never resend with
    /// `current_revision` automatically.
    #[error("The Project icon changed in Orbit. Refresh it and try again.")]
    Conflict {
        /// The revision Orbit holds now, when its answer named one.
        current_revision: Option<i64>,
    },
    /// Any other transport, Gateway or response error.
    #[error(transparent)]
    Gateway(#[from] ProfileError),
}

impl OrbitProjectsClient {
    /// Sets (`Some`) or clears (`None`) a Project's shared icon with a compare-and-set on the
    /// confirmed `icon_revision`, from `project:sync`, of the Project.
    ///
    /// # Errors
    /// See [`Self::write_project_icon`].
    pub async fn write_synced_project_icon(
        &self,
        project: &ProjectSyncProject,
        icon: Option<&OrbitProjectIcon>,
    ) -> Result<ProjectIconWritten, ProjectIconWriteError> {
        self.write_project_icon(&project.slug, icon, Some(project.icon_revision))
            .await
    }

    /// Sets (`Some`) or clears (`None`) the icon of the Project `slug` with
    /// `PATCH /api/v1/projects/{slug}`, sending only `icon` and `expected_icon_revision`. A clear
    /// sends an explicit `"icon": null`.
    ///
    /// `expected_icon_revision` is the `icon_revision` last confirmed by Orbit. It is required and
    /// is never defaulted: `None` is refused before anything is sent.
    ///
    /// # Errors
    /// [`ProjectIconWriteError::MissingRevision`], [`ProjectIconWriteError::InvalidRevision`] or
    /// [`ProjectIconWriteError::InvalidProject`] before any request;
    /// [`ProjectIconWriteError::Conflict`] on `409 project.icon_revision_conflict`; otherwise
    /// [`ProjectIconWriteError::Gateway`] with the transport, HTTP or response error.
    pub async fn write_project_icon(
        &self,
        slug: &str,
        icon: Option<&OrbitProjectIcon>,
        expected_icon_revision: Option<i64>,
    ) -> Result<ProjectIconWritten, ProjectIconWriteError> {
        let request = project_icon_request(slug, icon, expected_icon_revision)?;
        let path = request.path.clone();
        let response = self
            .transport
            .send(request)
            .await
            .map_err(|error| ProfileError::Unreachable(error.to_string()))?;
        if response.status == 409
            && let Some(current_revision) = icon_revision_conflict(&response.body)
        {
            return Err(ProjectIconWriteError::Conflict { current_revision });
        }
        let envelope = super::thread_start::parse_response_envelope(&path, response)?;
        decode_icon_written(&envelope).ok_or_else(|| ProfileError::InvalidResponse { path }.into())
    }
}

/// The icon-only `PATCH` for `slug`, or why it cannot be sent.
fn project_icon_request(
    slug: &str,
    icon: Option<&OrbitProjectIcon>,
    expected_icon_revision: Option<i64>,
) -> Result<GatewayRequest, ProjectIconWriteError> {
    let revision = expected_icon_revision.ok_or(ProjectIconWriteError::MissingRevision)?;
    if revision < 0 {
        return Err(ProjectIconWriteError::InvalidRevision(revision));
    }
    let slug = slug.trim();
    let addressable = (1..=128).contains(&slug.len())
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if !addressable {
        return Err(ProjectIconWriteError::InvalidProject);
    }
    let body = serde_json::json!({ "icon": icon, "expected_icon_revision": revision });
    Ok(GatewayRequest::patch(format!("/projects/{slug}"))
        .at_root()
        .with_body(body.to_string()))
}

/// `Some(current revision, if named)` when `body` is a `project.icon_revision_conflict` error.
fn icon_revision_conflict(body: &str) -> Option<Option<i64>> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    let error = parsed.get("error")?;
    (error.get("code")?.as_str()? == ICON_REVISION_CONFLICT).then(|| {
        error
            .pointer("/details/icon_revision")
            .and_then(Value::as_i64)
            .filter(|revision| *revision >= 0)
    })
}

fn decode_icon_written(envelope: &Value) -> Option<ProjectIconWritten> {
    let data = envelope.get("data")?;
    let icon_revision = data.get("icon_revision")?.as_i64().filter(|r| *r >= 0)?;
    let icon = match data.get("icon")? {
        Value::Null => None,
        icon => Some(serde_json::from_value(icon.clone()).ok()?),
    };
    Some(ProjectIconWritten {
        icon,
        icon_revision,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;
    use crate::gateway::{BoxFuture, GatewayMethod, GatewayResponse};

    struct MockGateway {
        handler:
            Mutex<Box<dyn FnMut(GatewayRequest) -> Result<GatewayResponse, GatewayError> + Send>>,
    }

    impl MockGateway {
        fn new(
            f: impl FnMut(GatewayRequest) -> Result<GatewayResponse, GatewayError> + Send + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                handler: Mutex::new(Box::new(f)),
            })
        }
    }

    impl GatewayTransport for MockGateway {
        fn send(
            &self,
            request: GatewayRequest,
        ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            let res = (self.handler.lock().expect("mock gateway lock poisoned"))(request);
            Box::pin(async move { res })
        }
    }

    #[tokio::test]
    async fn lists_projects_from_data_envelope_at_root_api_route() {
        let body = json!({
            "data": [
                {
                    "id": 78,
                    "slug": "orbit",
                    "name": "Orbit",
                    "repository_url": "https://github.com/hardimpactdev/orbit.git",
                    "node": { "id": 9, "name": "beast" },
                    "icon": "globe",
                    "color": "#3b82f6",
                    "instances_count": 4
                },
                {
                    "id": 33,
                    "slug": "conn-gpui",
                    "name": "Conn GPUI",
                    "repository": "git@github.com:nckrtl/conn-gpui.git",
                    "node_name": "mini",
                    "instances": [{ "id": 1 }, { "id": 2 }]
                }
            ]
        })
        .to_string();

        let transport = MockGateway::new(move |req| {
            assert_eq!(req.method, GatewayMethod::Get);
            assert!(req.root);
            assert_eq!(req.path, "/projects");
            Ok(GatewayResponse {
                status: 200,
                body: body.clone(),
            })
        });

        let client = OrbitProjectsClient::new(transport);
        let projects = client.list_projects().await.expect("list_projects");
        assert_eq!(projects.len(), 2);

        assert_eq!(projects[0].id, 78);
        assert_eq!(projects[0].slug, "orbit");
        assert_eq!(projects[0].name, "Orbit");
        assert_eq!(
            projects[0].repository.as_deref(),
            Some("https://github.com/hardimpactdev/orbit.git")
        );
        assert_eq!(projects[0].node_name.as_deref(), Some("beast"));
        assert_eq!(projects[0].icon.as_deref(), Some("globe"));
        assert_eq!(projects[0].color.as_deref(), Some("#3b82f6"));
        assert_eq!(projects[0].instance_count, 4);

        assert_eq!(projects[1].id, 33);
        assert_eq!(projects[1].slug, "conn-gpui");
        assert_eq!(projects[1].name, "Conn GPUI");
        assert_eq!(
            projects[1].repository.as_deref(),
            Some("git@github.com:nckrtl/conn-gpui.git")
        );
        assert_eq!(projects[1].node_name.as_deref(), Some("mini"));
        assert_eq!(projects[1].icon, None);
        assert_eq!(projects[1].color, None);
        assert_eq!(projects[1].instance_count, 2);
    }

    #[tokio::test]
    async fn parses_projects_envelope_and_handles_missing_optional_fields() {
        let body = json!({
            "data": [
                {
                    "id": 46,
                    "slug": "orbit-website"
                },
                {
                    "id": 99,
                    "slug": "   ",
                    "name": "Invalid blank slug"
                },
                {
                    "slug": "missing-id"
                },
                {
                    "id": 50,
                    "slug": "dlf",
                    "name": "   ",
                    "repository": "  ",
                    "node_name": null,
                    "icon": "",
                    "color": "   ",
                    "instance_count": 0
                }
            ]
        })
        .to_string();

        let transport = MockGateway::new(move |_| {
            Ok(GatewayResponse {
                status: 200,
                body: body.clone(),
            })
        });

        let client = OrbitProjectsClient::new(transport);
        let projects = client.list_projects().await.expect("list_projects");
        assert_eq!(projects.len(), 2);

        assert_eq!(
            projects[0],
            OrbitProject {
                id: 46,
                slug: "orbit-website".to_owned(),
                name: "orbit-website".to_owned(),
                repository: None,
                node_name: None,
                icon: None,
                color: None,
                instance_count: 0,
            }
        );
        assert_eq!(
            projects[1],
            OrbitProject {
                id: 50,
                slug: "dlf".to_owned(),
                name: "dlf".to_owned(),
                repository: None,
                node_name: None,
                icon: None,
                color: None,
                instance_count: 0,
            }
        );
    }

    #[test]
    fn decodes_nested_data_projects_envelope_and_rejects_non_list() {
        let nested = json!({
            "data": {
                "projects": [
                    { "id": 1, "slug": "alpha", "name": "Alpha", "instance_count": 3 }
                ]
            }
        });
        let decoded = decode_projects(&nested).expect("nested envelope");
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].slug, "alpha");
        assert_eq!(decoded[0].instance_count, 3);

        assert_eq!(decode_projects(&json!({ "data": "not-a-list" })), None);
        assert_eq!(decode_projects(&json!({ "other": [] })), None);
    }

    #[tokio::test]
    async fn looks_up_projects_by_slug_and_name_case_insensitively() {
        let body = json!({
            "data": [
                { "id": 1, "slug": "orbit", "name": "Orbit Control Plane" },
                { "id": 2, "slug": "conn", "name": "Orbit" }
            ]
        })
        .to_string();

        let transport = MockGateway::new(move |_| {
            Ok(GatewayResponse {
                status: 200,
                body: body.clone(),
            })
        });
        let client = OrbitProjectsClient::new(transport);
        let projects = client.list_projects().await.expect("list");

        // Exact slug match wins over another project's name match.
        assert_eq!(
            find_project(&projects, "ORBIT").map(|p| p.id),
            Some(1),
            "slug match should take priority over name match"
        );
        assert_eq!(
            find_project(&projects, "  orbit control plane  ").map(|p| p.id),
            Some(1)
        );
        assert_eq!(
            find_project_by_slug(&projects, "CONN").map(|p| p.id),
            Some(2)
        );
        assert_eq!(
            find_project_by_name(&projects, "orbit").map(|p| p.id),
            Some(2)
        );
        assert_eq!(find_project(&projects, "   "), None);
        assert_eq!(find_project(&projects, "unknown"), None);
        assert!(projects[0].matches_slug_or_name("Orbit"));
        assert!(projects[0].matches_slug_or_name("orbit control plane"));
        assert!(!projects[0].matches_slug_or_name(""));

        let found = client
            .find_project("conn")
            .await
            .expect("client find_project");
        assert_eq!(found.map(|p| p.id), Some(2));
    }

    #[tokio::test]
    async fn reports_gateway_and_transport_errors() {
        let err_transport = MockGateway::new(|_| {
            Ok(GatewayResponse {
                status: 403,
                body: json!({
                    "error": { "code": "peer.identity_unknown", "message": "Not an Orbit Node." }
                })
                .to_string(),
            })
        });
        let err = OrbitProjectsClient::new(err_transport)
            .list_projects()
            .await
            .expect_err("expected gateway error");
        assert_eq!(
            err,
            ProfileError::Gateway {
                code: "peer.identity_unknown".to_owned(),
                message: "Not an Orbit Node.".to_owned(),
                status: 403,
            }
        );

        let down_transport = MockGateway::new(|_| Err(GatewayError::Timeout));
        let err = OrbitProjectsClient::new(down_transport)
            .list_projects()
            .await
            .expect_err("expected unreachable");
        assert!(matches!(err, ProfileError::Unreachable(_)));
    }

    #[tokio::test]
    async fn lists_active_routed_instances_for_project_with_default_first() {
        let body = json!({
            "data": [
                {
                    "id": 102,
                    "name": "zeta-feature",
                    "status": "active",
                    "domain": "zeta-feature.orbit-panel.test",
                    "url": "https://zeta-feature.orbit-panel.test",
                    "project": { "id": 90, "slug": "orbit-panel" }
                },
                {
                    "id": 100,
                    "name": "default",
                    "status": "active",
                    "domain": "orbit-panel.orbit",
                    "url": "https://orbit-panel.orbit",
                    "project": { "id": 90, "slug": "orbit-panel" }
                },
                {
                    "id": 101,
                    "name": "alpha-fix",
                    "status": "active",
                    "route": { "domain": "alpha-fix.orbit-panel.test" },
                    "project": { "id": 90, "slug": "orbit-panel" }
                },
                {
                    "id": 103,
                    "name": "removing-one",
                    "status": "removing",
                    "url": "https://removing.orbit-panel.test",
                    "project": { "id": 90, "slug": "orbit-panel" }
                },
                {
                    "id": 104,
                    "name": "no-route",
                    "status": "active",
                    "project": { "id": 90, "slug": "orbit-panel" }
                },
                {
                    "id": 200,
                    "name": "default",
                    "status": "active",
                    "url": "https://other.test",
                    "project": { "id": 91, "slug": "other" }
                }
            ]
        })
        .to_string();

        let transport = MockGateway::new(move |req| {
            assert_eq!(req.method, GatewayMethod::Get);
            assert!(req.root);
            assert_eq!(req.path, "/instances");
            Ok(GatewayResponse {
                status: 200,
                body: body.clone(),
            })
        });

        let client = OrbitProjectsClient::new(transport);
        let instances = client
            .list_project_instances("orbit-panel")
            .await
            .expect("list_project_instances");
        assert_eq!(instances.len(), 3);
        assert_eq!(instances[0].name, "default");
        assert_eq!(instances[0].url, "https://orbit-panel.orbit");
        assert!(instances[0].is_default());
        assert_eq!(instances[1].name, "alpha-fix");
        assert_eq!(instances[1].url, "https://alpha-fix.orbit-panel.test");
        assert_eq!(instances[2].name, "zeta-feature");
        assert_eq!(instances[2].url, "https://zeta-feature.orbit-panel.test");
    }

    fn sync_body(projects: Value, filings: Value) -> Value {
        json!({
            "data": {
                "environments": ["env-a", "env-b"],
                "projects": projects,
                "filings": filings,
                "limits": { "projects": 5000, "filings": 50000 }
            }
        })
    }

    fn base_sync() -> Value {
        sync_body(
            json!([
                { "id": 1, "slug": "acme", "name": "Acme",
                  "icon": { "kind": "lucide", "name": "rocket", "color": "sky" }, "icon_revision": 1 },
                { "id": 2, "slug": "orbit", "name": "Orbit", "icon": null, "icon_revision": 0 }
            ]),
            json!([
                { "environment_id": "env-a", "thread_id": "t1", "project_id": 1,
                  "updated_at": "2026-01-01T00:00:00Z" },
                { "environment_id": "env-a", "thread_id": "t2", "project_id": 1,
                  "updated_at": "2026-01-01T00:00:00Z" },
                { "environment_id": "env-b", "thread_id": "t3", "project_id": 2,
                  "updated_at": "2026-01-01T00:00:00Z" }
            ]),
        )
    }

    /// A mock that answers each request with the next queued reply and counts the requests.
    fn queued(
        replies: Vec<Result<GatewayResponse, GatewayError>>,
    ) -> (Arc<MockGateway>, Arc<Mutex<Vec<GatewayRequest>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let mut replies = replies.into_iter();
        let transport = MockGateway::new(move |req| {
            log.lock().expect("log").push(req);
            replies.next().expect("an unexpected extra request")
        });
        (transport, seen)
    }

    fn ok(body: &Value) -> Result<GatewayResponse, GatewayError> {
        Ok(GatewayResponse {
            status: 200,
            body: body.to_string(),
        })
    }

    #[test]
    fn decodes_a_project_sync_snapshot_with_exact_icons() {
        let snapshot = decode_project_sync(&base_sync()).expect("valid snapshot");
        assert_eq!(snapshot.environments, ["env-a", "env-b"]);
        assert_eq!(
            snapshot.project(1).and_then(|p| p.icon.clone()),
            Some(OrbitProjectIcon::Lucide {
                name: "rocket".to_owned(),
                color: ProjectIconColor::Sky,
            })
        );
        assert_eq!(snapshot.project(2).map(|p| p.icon.clone()), Some(None));
        assert_eq!(snapshot.filing_of("env-a", "t1"), ThreadFiling::Filed(1));
        assert_eq!(snapshot.filing_of("env-a", "t9"), ThreadFiling::Unfiled);
        assert_eq!(snapshot.filing_of("env-z", "t1"), ThreadFiling::Unknown);
        assert_eq!(
            snapshot.limits,
            ProjectSyncLimits {
                projects: 5000,
                filings: 50000
            }
        );

        let emoji: OrbitProjectIcon =
            serde_json::from_value(json!({ "kind": "emoji", "emoji": "🚀" })).expect("emoji");
        assert_eq!(
            emoji,
            OrbitProjectIcon::Emoji {
                emoji: "🚀".to_owned()
            }
        );
        let monogram = OrbitProjectIcon::Monogram {
            text: "AC".to_owned(),
            color: ProjectIconColor::Rose,
        };
        assert_eq!(
            serde_json::to_value(&monogram).expect("serialize"),
            json!({ "kind": "monogram", "text": "AC", "color": "rose" })
        );
    }

    #[test]
    fn refuses_a_project_sync_snapshot_that_is_not_whole() {
        let mut cases: Vec<(&str, Value)> = Vec::new();
        let mut missing_icon = base_sync();
        missing_icon["data"]["projects"][1]
            .as_object_mut()
            .expect("project")
            .remove("icon");
        cases.push(("missing icon key", missing_icon));
        let mut favicon = base_sync();
        favicon["data"]["projects"][0]["icon"] = json!({ "kind": "favicon", "path": "/x.ico" });
        cases.push(("unknown icon kind", favicon));
        let mut bad_color = base_sync();
        bad_color["data"]["projects"][0]["icon"]["color"] = json!("chartreuse");
        cases.push(("unknown icon color", bad_color));
        let mut extra = base_sync();
        extra["data"]["projects"][0]["icon"]["extra"] = json!(1);
        cases.push(("extra icon field", extra));
        let mut orphan = base_sync();
        orphan["data"]["filings"][0]["project_id"] = json!(99);
        cases.push(("filing names a missing project", orphan));
        let mut unlisted = base_sync();
        unlisted["data"]["filings"][0]["environment_id"] = json!("env-z");
        cases.push(("filing in an unlisted environment", unlisted));
        let mut dup_filing = base_sync();
        dup_filing["data"]["filings"][1]["thread_id"] = json!("t1");
        cases.push(("duplicate filing", dup_filing));
        let mut dup_project = base_sync();
        dup_project["data"]["projects"][1]["id"] = json!(1);
        cases.push(("duplicate project", dup_project));
        let mut over = base_sync();
        over["data"]["limits"]["filings"] = json!(2);
        cases.push(("over the filing cap", over));
        let mut no_limits = base_sync();
        no_limits["data"]
            .as_object_mut()
            .expect("data")
            .remove("limits");
        cases.push(("missing limits", no_limits));
        let mut no_filings = base_sync();
        no_filings["data"]
            .as_object_mut()
            .expect("data")
            .remove("filings");
        cases.push(("missing filings", no_filings));
        cases.push(("missing data", json!({ "projects": [] })));
        let mut zero = base_sync();
        zero["data"]["projects"][1]["id"] = json!(0);
        zero["data"]["filings"][2]["project_id"] = json!(0);
        cases.push(("non-positive project id", zero));
        for (name, body) in cases {
            assert!(decode_project_sync(&body).is_err(), "{name} was accepted");
        }
    }

    #[test]
    fn reconciles_filings_reassignments_unfilings_and_icons() {
        let before = decode_project_sync(&base_sync()).expect("before");
        let first = reconcile_project_sync(None, &before);
        assert_eq!(first.filed.len(), 3);
        assert_eq!(first.added_projects, [1, 2]);
        assert_eq!(first.icons.len(), 1, "only the set icon is new");

        let after = decode_project_sync(&json!({
            "data": {
                "environments": ["env-a"],
                "projects": [
                    { "id": 1, "slug": "acme", "name": "Acme", "icon": null, "icon_revision": 2 },
                    { "id": 2, "slug": "orbit", "name": "Orbit", "icon": null, "icon_revision": 0 },
                    { "id": 3, "slug": "new", "name": "New",
                      "icon": { "kind": "emoji", "emoji": "✨" }, "icon_revision": 1 }
                ],
                "filings": [
                    { "environment_id": "env-a", "thread_id": "t1", "project_id": 2,
                      "updated_at": "2026-01-02T00:00:00Z" },
                    { "environment_id": "env-a", "thread_id": "t4", "project_id": 3,
                      "updated_at": "2026-01-02T00:00:00Z" }
                ],
                "limits": { "projects": 5000, "filings": 50000 }
            }
        }))
        .expect("after");
        let changes = reconcile_project_sync(Some(&before), &after);
        let thread = |env: &str, id: &str| SyncedThread {
            environment_id: env.to_owned(),
            thread_id: id.to_owned(),
        };
        assert_eq!(changes.filed, [(thread("env-a", "t4"), 3)]);
        assert_eq!(
            changes.reassigned,
            [ThreadReassignment {
                thread: thread("env-a", "t1"),
                from_project_id: 1,
                to_project_id: 2,
            }]
        );
        // t2 is unfiled; t3's environment env-b is no longer listed, so it says nothing.
        assert_eq!(changes.unfiled, [thread("env-a", "t2")]);
        assert_eq!(
            changes.icons,
            [
                ProjectIconChange {
                    project_id: 1,
                    icon: None,
                    icon_revision: 2,
                },
                ProjectIconChange {
                    project_id: 3,
                    icon: Some(OrbitProjectIcon::Emoji {
                        emoji: "✨".to_owned()
                    }),
                    icon_revision: 1,
                },
            ]
        );
        assert_eq!(changes.added_projects, [3]);
        assert!(changes.removed_projects.is_empty());
        assert!(reconcile_project_sync(Some(&after), &after).is_empty());
    }

    #[tokio::test]
    async fn project_sync_sends_one_request_and_keeps_the_last_valid_snapshot() {
        let mut invalid = base_sync();
        invalid["data"]["filings"][0]["project_id"] = json!(99);
        let mut moved = base_sync();
        moved["data"]["filings"][0]["project_id"] = json!(2);
        let (transport, seen) = queued(vec![
            ok(&base_sync()),
            Err(GatewayError::Timeout),
            ok(&invalid),
            Ok(GatewayResponse {
                status: 422,
                body:
                    json!({ "error": { "code": "project_sync.too_large", "message": "too large" } })
                        .to_string(),
            }),
            Ok(GatewayResponse {
                status: 200,
                body: "{not json".to_owned(),
            }),
            ok(&moved),
        ]);
        let sync = OrbitProjectSync::new(transport);
        assert!(sync.last_snapshot().is_none());

        let first = sync.sync().await.expect("first sync");
        assert_eq!(first.changes.filed.len(), 3);
        let applied = sync.last_snapshot().expect("applied");

        assert!(matches!(
            sync.sync().await,
            Err(ProfileError::Unreachable(_))
        ));
        assert_eq!(
            sync.sync().await,
            Err(ProfileError::InvalidResponse {
                path: PROJECT_SYNC_PATH.to_owned()
            })
        );
        assert!(matches!(
            sync.sync().await,
            Err(ProfileError::Gateway { status: 422, ref code, .. }) if code == "project_sync.too_large"
        ));
        assert!(matches!(
            sync.sync().await,
            Err(ProfileError::InvalidResponse { .. })
        ));
        assert_eq!(sync.last_snapshot(), Some(Arc::clone(&applied)));

        let last = sync.sync().await.expect("last sync");
        assert_eq!(last.changes.reassigned.len(), 1);
        assert_eq!(
            last.snapshot.filing_of("env-a", "t1"),
            ThreadFiling::Filed(2)
        );

        let seen = seen.lock().expect("log");
        assert_eq!(seen.len(), 6, "one request per sync, none per thread");
        for request in seen.iter() {
            assert_eq!(request.method, GatewayMethod::Get);
            assert!(request.root);
            assert_eq!(request.path, PROJECT_SYNC_PATH);
            assert!(request.query.is_empty());
            assert!(
                crate::gateway::resolve_root_url_with_base(
                    &url::Url::parse("https://gateway.orbit").expect("url"),
                    request
                )
                .is_some()
            );
        }
    }

    fn conflict(revision: Value) -> Result<GatewayResponse, GatewayError> {
        Ok(GatewayResponse {
            status: 409,
            body: json!({ "error": {
                "code": ICON_REVISION_CONFLICT,
                "message": "the Project icon changed since revision 3; read the Project and send expected_icon_revision 4",
                "details": { "icon_revision": revision }
            } })
            .to_string(),
        })
    }

    fn written(icon: Value, revision: i64) -> Result<GatewayResponse, GatewayError> {
        ok(&json!({ "data": { "id": 1, "slug": "acme", "name": "Acme",
                              "icon": icon, "icon_revision": revision } }))
    }

    fn body_of(request: &GatewayRequest) -> Value {
        serde_json::from_str(request.body.as_deref().expect("a body")).expect("json body")
    }

    #[tokio::test]
    async fn projects_icon_write_sends_exactly_the_icon_and_revision() {
        let (transport, seen) = queued(vec![written(
            json!({ "kind": "lucide", "name": "rocket", "color": "sky" }),
            4,
        )]);
        let client = OrbitProjectsClient::new(transport);
        let icon = OrbitProjectIcon::Lucide {
            name: "rocket".to_owned(),
            color: ProjectIconColor::Sky,
        };
        let done = client
            .write_project_icon("acme", Some(&icon), Some(3))
            .await
            .expect("written");
        assert_eq!(
            done,
            ProjectIconWritten {
                icon: Some(icon),
                icon_revision: 4
            }
        );
        let seen = seen.lock().expect("log");
        assert_eq!(seen.len(), 1);
        let request = &seen[0];
        assert_eq!(request.method, GatewayMethod::Patch);
        assert!(request.root);
        assert_eq!(request.path, "/projects/acme");
        assert!(request.query.is_empty());
        assert_eq!(
            body_of(request),
            json!({
                "icon": { "kind": "lucide", "name": "rocket", "color": "sky" },
                "expected_icon_revision": 3
            })
        );
        let url = crate::gateway::resolve_root_url_with_base(
            &url::Url::parse("https://gateway.orbit").expect("url"),
            request,
        )
        .expect("allowed");
        assert_eq!(url.as_str(), "https://gateway.orbit/api/v1/projects/acme");
    }

    #[tokio::test]
    async fn projects_icon_write_sends_emoji_and_monogram_exactly() {
        let (transport, seen) = queued(vec![
            written(json!({ "kind": "emoji", "emoji": "🚀" }), 1),
            written(
                json!({ "kind": "monogram", "text": "AC", "color": "rose" }),
                2,
            ),
        ]);
        let client = OrbitProjectsClient::new(transport);
        let emoji = OrbitProjectIcon::Emoji {
            emoji: "🚀".to_owned(),
        };
        let monogram = OrbitProjectIcon::Monogram {
            text: "AC".to_owned(),
            color: ProjectIconColor::Rose,
        };
        client
            .write_project_icon("acme", Some(&emoji), Some(0))
            .await
            .expect("emoji");
        client
            .write_project_icon("acme", Some(&monogram), Some(1))
            .await
            .expect("monogram");
        let seen = seen.lock().expect("log");
        assert_eq!(
            body_of(&seen[0]),
            json!({ "icon": { "kind": "emoji", "emoji": "🚀" }, "expected_icon_revision": 0 })
        );
        assert_eq!(
            body_of(&seen[1]),
            json!({
                "icon": { "kind": "monogram", "text": "AC", "color": "rose" },
                "expected_icon_revision": 1
            })
        );
    }

    #[tokio::test]
    async fn projects_icon_clear_sends_an_explicit_null_with_the_synced_revision() {
        let (transport, seen) = queued(vec![written(Value::Null, 2)]);
        let client = OrbitProjectsClient::new(transport);
        let snapshot = decode_project_sync(&base_sync()).expect("snapshot");
        let acme = snapshot.project(1).expect("acme");
        assert_eq!(acme.icon_revision, 1);
        let done = client
            .write_synced_project_icon(acme, None)
            .await
            .expect("cleared");
        assert_eq!(
            done,
            ProjectIconWritten {
                icon: None,
                icon_revision: 2
            }
        );
        let seen = seen.lock().expect("log");
        let raw = seen[0].body.as_deref().expect("a body");
        assert!(raw.contains(r#""icon":null"#), "{raw}");
        assert_eq!(
            body_of(&seen[0]),
            json!({ "icon": null, "expected_icon_revision": 1 })
        );
        assert_eq!(seen[0].path, "/projects/acme");
    }

    #[tokio::test]
    async fn projects_icon_write_refuses_a_missing_or_invalid_revision_before_sending() {
        let (transport, seen) = queued(vec![]);
        let client = OrbitProjectsClient::new(transport);
        let emoji = OrbitProjectIcon::Emoji {
            emoji: "🚀".to_owned(),
        };
        assert_eq!(
            client.write_project_icon("acme", Some(&emoji), None).await,
            Err(ProjectIconWriteError::MissingRevision)
        );
        assert_eq!(
            client.write_project_icon("acme", None, None).await,
            Err(ProjectIconWriteError::MissingRevision)
        );
        assert_eq!(
            client.write_project_icon("acme", None, Some(-1)).await,
            Err(ProjectIconWriteError::InvalidRevision(-1))
        );
        for slug in ["", "  ", "a/b", "..", "%2e%2e", "or.bit", &"x".repeat(129)] {
            assert_eq!(
                client.write_project_icon(slug, None, Some(0)).await,
                Err(ProjectIconWriteError::InvalidProject),
                "{slug:?}"
            );
        }
        assert!(seen.lock().expect("log").is_empty(), "nothing was sent");
    }

    #[tokio::test]
    async fn projects_icon_revision_conflict_is_distinct_from_other_errors() {
        let (transport, seen) = queued(vec![
            conflict(json!(4)),
            conflict(Value::Null),
            Ok(GatewayResponse {
                status: 409,
                body: json!({ "error": { "code": "project.slug_conflict", "message": "taken" } })
                    .to_string(),
            }),
            Ok(GatewayResponse {
                status: 422,
                body: json!({ "error": { "code": "validation_failed", "message": "bad icon" } })
                    .to_string(),
            }),
            Ok(GatewayResponse {
                status: 404,
                body:
                    json!({ "error": { "code": "not_found", "message": "project acme not found" } })
                        .to_string(),
            }),
            Err(GatewayError::Timeout),
            ok(&json!({ "data": { "id": 1, "slug": "acme" } })),
        ]);
        let client = OrbitProjectsClient::new(transport);
        let write = || client.write_project_icon("acme", None, Some(3));
        assert_eq!(
            write().await,
            Err(ProjectIconWriteError::Conflict {
                current_revision: Some(4)
            })
        );
        assert_eq!(
            write().await,
            Err(ProjectIconWriteError::Conflict {
                current_revision: None
            })
        );
        assert!(matches!(
            write().await,
            Err(ProjectIconWriteError::Gateway(ProfileError::Gateway { status: 409, ref code, .. }))
                if code == "project.slug_conflict"
        ));
        assert!(matches!(
            write().await,
            Err(ProjectIconWriteError::Gateway(ProfileError::Gateway {
                status: 422,
                ..
            }))
        ));
        assert!(matches!(
            write().await,
            Err(ProjectIconWriteError::Gateway(ref e)) if e.reason() == crate::OrbitErrorReason::NotFound
        ));
        assert!(matches!(
            write().await,
            Err(ProjectIconWriteError::Gateway(ProfileError::Unreachable(_)))
        ));
        assert_eq!(
            write().await,
            Err(ProjectIconWriteError::Gateway(
                ProfileError::InvalidResponse {
                    path: "/projects/acme".to_owned()
                }
            ))
        );
        assert_eq!(
            seen.lock().expect("log").len(),
            7,
            "a conflict is never retried"
        );
    }

    #[test]
    fn projects_icon_write_is_the_only_project_patch_the_allowlist_admits() {
        let base = url::Url::parse("https://gateway.orbit").expect("url");
        let request = project_icon_request("acme", None, Some(0)).expect("request");
        assert!(crate::gateway::checked_url_with_base(&base, &request).is_ok());
        for denied in [
            GatewayRequest::patch("/projects/acme/processes").at_root(),
            GatewayRequest::patch("/projects").at_root(),
            GatewayRequest::put("/projects/acme").at_root(),
            GatewayRequest::delete("/projects/acme").at_root(),
            GatewayRequest::patch("/projects/acme"),
        ] {
            assert_eq!(
                crate::gateway::checked_url_with_base(&base, &denied),
                Err(GatewayError::PathNotAllowed),
                "{denied:?}"
            );
        }
    }
}
