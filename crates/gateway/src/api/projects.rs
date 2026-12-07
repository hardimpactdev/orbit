//! Project routes: create, list, show, update and destroy Projects, found by slug.
//!
//! Fields, rules and refusal codes follow Orbit's Laravel Gateway (StoreProjectRequest,
//! UpdateProjectRequest, CreateProjectAction, UpdateProjectAction, DestroyProjectAction),
//! minus task, maintenance, review-and-merge, container and engine settings. Projects are
//! Gateway records only: no Node contact and no Operation.

pub(crate) mod detect;
mod dev_deploy_steps;
pub(crate) mod processes;
pub(crate) mod rules;
mod schedules;
pub(crate) mod source;

#[cfg(test)]
mod tests;

use axum::{
    Json,
    extract::{Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::routing::Router;
use orbit_extension::Extension;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};

use super::{ApiError, ApiResult, data, decode_cursor, encode_cursor, page, page_limit};
use crate::db::{
    self,
    projects::{self as pdb, Project, ProjectFields, ProjectUnique},
};
use crate::extensions::registry;
use rules::{Errors, ProjectType};

pub fn routes(route: &mut Router) {
    route.get("/projects", list);
    route.post("/projects", create);
    route.get("/projects/{project}", show);
    route.patch("/projects/{project}", update);
    route.delete("/projects/{project}", destroy);
    processes::routes(route);
    schedules::routes(route);
    dev_deploy_steps::routes(route);
    source::routes(route);
}

fn view(p: Project) -> Value {
    json!(p)
}

/// A Project with the Project settings of every extension that is on, as show, create and update answer. A list row
/// leaves the settings out.
async fn full_view(p: Project) -> ApiResult<Value> {
    let id = p.id;
    let mut value = view(p);
    let enabled = db::extensions::enabled().await?;
    for extension in registry().iter() {
        if extension.project_settings().is_empty()
            || !enabled.iter().any(|slug| slug == extension.slug())
        {
            continue;
        }
        for (name, setting) in extension.show_project_settings(id).await? {
            value[name] = setting;
        }
    }
    Ok(value)
}

/// Takes the members an extension owns out of an update body, grouped by extension. An owned member of an extension
/// that is off is refused with 409 `extension.disabled`.
async fn extension_settings(
    body: &mut Map<String, Value>,
) -> ApiResult<Vec<(&'static dyn Extension, Map<String, Value>)>> {
    let mut grouped: Vec<(&'static dyn Extension, Map<String, Value>)> = Vec::new();
    let names: Vec<String> = body.keys().cloned().collect();
    for name in names {
        let Some(owner) = registry().project_setting_owner(&name) else {
            continue;
        };
        if !db::extensions::is_enabled(owner.slug()).await? {
            return Err(super::extensions::disabled(owner.slug()));
        }
        let value = body.remove(&name).expect("the name was just listed");
        match grouped.iter_mut().find(|(e, _)| e.slug() == owner.slug()) {
            Some((_, changes)) => {
                changes.insert(name, value);
            }
            None => grouped.push((owner, Map::from_iter([(name, value)]))),
        }
    }
    Ok(grouped)
}

pub(super) async fn find_project(slug: &str) -> ApiResult<Project> {
    pdb::get_project(slug)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("project {slug} not found")))
}

/// Deserializes a member that is present, so `null` is `Some(Value::Null)` and only a
/// missing member is `None`.
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

// ---- create ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    #[serde(default, deserialize_with = "present")]
    name: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    code: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    slug: Option<Value>,
    #[serde(default, deserialize_with = "present", rename = "type")]
    kind: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    repository_url: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    source_access: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    default_branch: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    root: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    node: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    instructions: Option<Value>,
}

/// Validates a create body into the Project's fields (code still optional).
fn validate_create(b: &CreateBody) -> Result<(ProjectFields, bool), ApiError> {
    let mut e = Errors::default();
    let slug = e.required_str("slug", &b.slug);
    if let Some(s) = slug
        && !rules::valid_slug(s)
    {
        e.add("slug", "must be 1 to 63 letters, digits, - or _");
    }
    let kind = e
        .required_str("type", &b.kind)
        .and_then(|t| e.parse::<ProjectType>("type", t));
    let name = e.optional_str("name", &b.name);
    if let Some(n) = name
        && !(1..=255).contains(&n.len())
    {
        e.add("name", "must be 1 to 255 characters");
    }
    let code = e.optional_str("code", &b.code);
    if let Some(c) = code
        && !rules::valid_code(c)
    {
        e.add("code", "must be exactly three uppercase letters");
    }
    let instructions = e
        .nullable_str("instructions", &b.instructions)
        .flatten()
        .filter(|i| rules::check_instructions(&mut e, i));
    let generic = kind == Some(ProjectType::Generic);
    let mut repository_url = None;
    let mut source_access = rules::GITHUB_APP;
    let mut default_branch = None;
    let mut root = None;
    let mut node = None;
    if generic {
        // A generic Project holds no repository, so it takes none of the repository fields.
        for (field, v) in [
            ("repository_url", &b.repository_url),
            ("source_access", &b.source_access),
            ("default_branch", &b.default_branch),
            ("root", &b.root),
        ] {
            if v.is_some() {
                e.add(field, "a generic Project takes none");
            }
        }
        node = e.optional_str("node", &b.node);
    } else {
        if b.node.is_some() {
            e.add("node", "only a generic Project names a node");
        }
        repository_url = e.required_str("repository_url", &b.repository_url);
        if let Some(r) = repository_url {
            rules::check_repository(&mut e, r);
        }
        if let Some(a) = e.optional_str("source_access", &b.source_access) {
            source_access = rules::check_source_access(&mut e, a).unwrap_or(source_access);
        }
        if source_access == rules::GH_CLI
            && let Some(r) = repository_url
            && !rules::is_github_origin(r)
        {
            e.add(
                "source_access",
                "GitHub CLI source access needs a github.com repository URL",
            );
        }
        default_branch = e.optional_str("default_branch", &b.default_branch);
        if let Some(br) = default_branch {
            rules::check_branch(&mut e, br);
        }
        root = e.required_str("root", &b.root);
        if let (Some(r), Some(k)) = (root, kind) {
            rules::check_root(&mut e, r, k);
        }
    }
    e.finish()?;
    let slug = slug.expect("validated").to_owned();
    let kind = kind.expect("validated");
    Ok((
        ProjectFields {
            name: name.map_or_else(|| slug.clone(), str::to_owned),
            code: code.unwrap_or_default().to_owned(),
            slug,
            kind: kind.as_str().to_owned(),
            repository_identity: repository_url.map(rules::repository_identity),
            repository_url: repository_url.map(str::to_owned),
            source_access: source_access.to_owned(),
            default_branch: default_branch.map(str::to_owned),
            root: root.map(str::to_owned),
            node: node.map(str::to_owned),
            instructions: instructions.map(str::to_owned),
        },
        code.is_some(),
    ))
}

/// Answers 201 with a new Project, or 200 when an identical one exists (a retry).
async fn create(body: Result<Json<CreateBody>, JsonRejection>) -> ApiResult<Response> {
    crate::api::transaction(async move || {
        let Json(body) = body?;
        let (mut fields, code_given) = validate_create(&body)?;

        if let Some(existing) = pdb::get_project(&fields.slug).await? {
            let mut same = ProjectFields::from(&existing);
            if !code_given {
                fields.code.clone_from(&same.code);
            }
            // An omitted default branch or instructions match whatever is stored.
            if fields.default_branch.is_none() {
                same.default_branch = None;
            }
            if fields.instructions.is_none() {
                same.instructions = None;
            }
            if same != fields {
                return Err(ApiError::conflict(
                    "project.identity_conflict",
                    format!(
                        "project {} already exists with a different creation identity",
                        existing.slug
                    ),
                ));
            }
            return Ok(data(full_view(existing).await?).into_response());
        }

        if let Some(node) = &fields.node {
            if db::get_node(node).await?.is_none() {
                return Err(ApiError::validation(format!("node: node {node} not found")));
            }
            if pdb::project_holding(ProjectUnique::Node, node, None)
                .await?
                .is_some()
            {
                return Err(ApiError::conflict(
                    "project.node_conflict",
                    "another Project is already about this node",
                ));
            }
        }
        if let Some(identity) = &fields.repository_identity
            && pdb::project_holding(ProjectUnique::RepositoryIdentity, identity, None)
                .await?
                .is_some()
        {
            return Err(ApiError::conflict(
                "project.repository_identity_conflict",
                "the repository is already owned by another Project",
            ));
        }
        if code_given {
            if pdb::project_holding(ProjectUnique::Code, &fields.code, None)
                .await?
                .is_some()
            {
                return Err(code_conflict());
            }
        } else {
            fields.code = rules::suggest_code(&fields.slug, &pdb::project_codes().await?)
                .ok_or_else(|| {
                    ApiError::conflict(
                        "project.codes_exhausted",
                        "all three-letter Project codes are in use",
                    )
                })?;
        }
        let project = pdb::insert_project(&fields, Utc::now()).await?;
        Ok((StatusCode::CREATED, data(full_view(project).await?)).into_response())
    })
    .await
}

fn code_conflict() -> ApiError {
    ApiError::conflict(
        "project.code_conflict",
        "this Project code is already in use",
    )
}

// ---- list and show ----

#[derive(Deserialize)]
struct ListQuery {
    node: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
}

/// Projects ordered by name, then id. The cursor holds the last `id:name`.
async fn list(query: Result<Query<ListQuery>, QueryRejection>) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let after = q
        .cursor
        .as_deref()
        .map(|c| {
            let position = decode_cursor(c)?;
            let (id, name) = position
                .split_once(':')
                .ok_or_else(|| ApiError::validation("invalid cursor"))?;
            let id = id
                .parse::<i64>()
                .map_err(|_| ApiError::validation("invalid cursor"))?;
            Ok::<_, ApiError>((name.to_owned(), id))
        })
        .transpose()?;
    let mut projects = pdb::list_projects(
        q.node.as_deref(),
        after.as_ref().map(|(n, i)| (n.as_str(), *i)),
        limit + 1,
    )
    .await?;
    let next = if projects.len() > limit {
        projects.truncate(limit);
        projects
            .last()
            .map(|p| encode_cursor(&format!("{}:{}", p.id, p.name)))
    } else {
        None
    };
    Ok(page(
        projects.into_iter().map(view).collect::<Vec<_>>(),
        next,
    ))
}

async fn show(Path(project): Path<String>) -> ApiResult {
    Ok(data(full_view(find_project(&project).await?).await?))
}

// ---- update ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    #[serde(default, deserialize_with = "present")]
    code: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    name: Option<Value>,
    #[serde(default, deserialize_with = "present", rename = "type")]
    kind: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    slug: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    repository_url: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    source_access: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    default_branch: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    root: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    instructions: Option<Value>,
}

impl UpdateBody {
    /// Members that change where the source comes from; code changes in its own request.
    fn source_members(&self) -> bool {
        [
            &self.kind,
            &self.slug,
            &self.repository_url,
            &self.source_access,
            &self.default_branch,
            &self.root,
        ]
        .iter()
        .any(|v| v.is_some())
    }

    fn is_empty(&self) -> bool {
        !self.source_members()
            && self.code.is_none()
            && self.name.is_none()
            && self.instructions.is_none()
    }
}

/// Validates an update against the stored Project and returns the new fields. `settings` says whether the body also
/// changes an extension's Project settings.
fn validate_update(p: &Project, b: &UpdateBody, settings: bool) -> Result<ProjectFields, ApiError> {
    if b.is_empty() && !settings {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "project.update_required",
            "provide at least one Project update",
        ));
    }
    let mut e = Errors::default();
    let mut f = ProjectFields::from(p);
    let stored_kind: ProjectType = p.kind.parse().expect("stored type is valid");

    if let Some(c) = e.optional_str("code", &b.code) {
        if rules::valid_code(c) {
            c.clone_into(&mut f.code);
        } else {
            e.add("code", "must be exactly three uppercase letters");
        }
    }
    if let Some(n) = e.optional_str("name", &b.name) {
        if (1..=255).contains(&n.len()) {
            n.clone_into(&mut f.name);
        } else {
            e.add("name", "must be 1 to 255 characters");
        }
    }
    // `null` clears the instructions.
    match e.nullable_str("instructions", &b.instructions) {
        Some(None) => f.instructions = None,
        Some(Some(i)) if rules::check_instructions(&mut e, i) => {
            f.instructions = Some(i.to_owned())
        }
        _ => {}
    }
    let mut kind = stored_kind;
    if let Some(t) = e
        .optional_str("type", &b.kind)
        .and_then(|t| e.parse::<ProjectType>("type", t))
    {
        if t.has_repository() == stored_kind.has_repository() {
            kind = t;
        } else {
            e.add(
                "type",
                "a Project cannot change between generic and a repository type",
            );
        }
    }
    f.kind = kind.as_str().to_owned();

    if !stored_kind.has_repository() {
        for (field, v) in [
            ("slug", &b.slug),
            ("repository_url", &b.repository_url),
            ("source_access", &b.source_access),
            ("default_branch", &b.default_branch),
            ("root", &b.root),
        ] {
            if v.is_some() {
                e.add(field, "a generic Project takes none");
            }
        }
        e.finish()?;
        return Ok(f);
    }

    if let Some(s) = e.optional_str("slug", &b.slug) {
        if rules::valid_slug(s) {
            s.clone_into(&mut f.slug);
        } else {
            e.add("slug", "must be 1 to 63 letters, digits, - or _");
        }
    }
    if let Some(r) = e.optional_str("repository_url", &b.repository_url)
        && rules::check_repository(&mut e, r)
    {
        f.repository_url = Some(r.to_owned());
        f.repository_identity = Some(rules::repository_identity(r));
    }
    if let Some(a) = e.optional_str("source_access", &b.source_access)
        && let Some(a) = rules::check_source_access(&mut e, a)
    {
        a.clone_into(&mut f.source_access);
    }
    if f.source_access == rules::GH_CLI
        && let Some(r) = &f.repository_url
        && !rules::is_github_origin(r)
    {
        e.add(
            "source_access",
            "GitHub CLI source access needs a github.com repository URL",
        );
    }
    if let Some(br) = e.optional_str("default_branch", &b.default_branch)
        && rules::check_branch(&mut e, br)
    {
        f.default_branch = Some(br.to_owned());
    }
    match e.optional_str("root", &b.root) {
        Some(r) if rules::check_root(&mut e, r, kind) => f.root = Some(r.to_owned()),
        Some(_) => {}
        None if b.root.is_none() => {
            if let Some(r) = &f.root
                && !rules::valid_root(r, kind)
            {
                e.add(
                    "root",
                    format!(
                        "the stored root {r} is not valid for a {} Project; send a web root with the type change",
                        kind.as_str()
                    ),
                );
            }
        }
        None => {}
    }
    e.finish()?;
    if b.code.is_some() && b.source_members() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "project.code_update_separate",
            "update the Project code separately from source settings",
        ));
    }
    Ok(f)
}

async fn update(
    Path(project): Path<String>,
    body: Result<Json<Map<String, Value>>, JsonRejection>,
) -> ApiResult {
    crate::api::transaction(async move || {
        let Json(mut body) = body?;
        let settings = extension_settings(&mut body).await?;
        let body: UpdateBody = serde_json::from_value(Value::Object(body))
            .map_err(|err| ApiError::validation(err.to_string()))?;
        let p = pdb::get_project(&project)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("project {project} not found")))?;
        let f = validate_update(&p, &body, !settings.is_empty())?;
        if f.slug != p.slug
            && pdb::project_holding(ProjectUnique::Slug, &f.slug, None)
                .await?
                .is_some()
        {
            return Err(ApiError::conflict(
                "project.slug_conflict",
                "another Project uses this slug",
            ));
        }
        if f.code != p.code
            && pdb::project_holding(ProjectUnique::Code, &f.code, Some(p.id))
                .await?
                .is_some()
        {
            return Err(code_conflict());
        }
        if let Some(identity) = &f.repository_identity
            && pdb::project_holding(ProjectUnique::RepositoryIdentity, identity, Some(p.id))
                .await?
                .is_some()
        {
            return Err(ApiError::conflict(
                "project.repository_identity_conflict",
                "the repository is already owned by another Project",
            ));
        }
        for (extension, changes) in settings {
            extension.update_project_settings(p.id, changes).await?;
        }
        // Check point: once Instances exist, a slug, repository, branch or root change must
        // reconcile the Project's Instances (Orbit's identity update) before it is recorded.
        let updated = if body.is_empty() {
            p
        } else {
            pdb::update_project(p.id, &f, Utc::now()).await?
        };
        Ok(data(full_view(updated).await?))
    })
    .await
}

// ---- destroy ----

/// Refuses to destroy a Project that still has Instances.
fn refuse_with_instances(slug: &str, instances: i64) -> ApiResult<()> {
    if instances > 0 {
        return Err(ApiError::conflict(
            "project.has_instances",
            format!("project {slug} still has Instances"),
        ));
    }
    Ok(())
}

/// Deletes the Project and its project processes, and answers with the deleted record.
async fn destroy(Path(project): Path<String>) -> ApiResult {
    crate::api::transaction(async move || {
        let p = pdb::get_project(&project)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("project {project} not found")))?;
        refuse_with_instances(&p.slug, pdb::project_instance_count(p.id).await?)?;
        // Every extension, on or off, refuses or removes its own rows of the Project first.
        for extension in registry().iter() {
            extension.destroying_project(p.id).await?;
        }
        pdb::delete_project(p.id).await?;
        Ok(data(view(p)))
    })
    .await
}
