//! Project routes: create, list, show, update and destroy Projects, found by slug.
//!
//! Fields, rules and refusal codes follow Orbit's Laravel Gateway (StoreProjectRequest,
//! UpdateProjectRequest, CreateProjectAction, UpdateProjectAction, DestroyProjectAction),
//! minus task, maintenance, review-and-merge, container and engine settings. Projects are
//! Gateway records only: no Node contact and no Operation.

mod destination;
#[cfg(test)]
mod destination_tests;
pub mod detect;
mod dev_deploy_steps;
mod egress;
pub mod processes;
pub mod rules;
mod schedules;
pub mod setup_steps;
pub mod source;
mod sync;
pub mod teardown_steps;

#[cfg(test)]
mod conversion_tests;
#[cfg(test)]
mod icon_tests;
#[cfg(test)]
mod project_schedule_specs;
#[cfg(test)]
mod sync_tests;
#[cfg(test)]
mod tests;

use axum::{
    Json,
    extract::{Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use orbit_extension::Extension;
use orbit_proto::DevelopmentMail;
use orbit_proto::nested_fleet::{self, NestedFleet};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};

use super::{ApiError, ApiResult, data, decode_cursor, encode_cursor, page, page_limit};
use crate::db::{
    self,
    instances::{self as idb, Instance},
    projects::{self as pdb, Project, ProjectFields, ProjectIcon, ProjectTarget, ProjectUnique},
    routes as rdb,
};
use crate::operations::instances as ops;
use crate::validation::process::StrictValue;
use rules::{Errors, ProjectType};

pub fn routes(route: &mut super::Api<'_>) {
    // Outside `/projects/{project}`, so no Project slug collides with it.
    route.defined(
        &orbit_hub_operations::project_destination_resolve::OPERATION,
        destination::resolve,
    );
    // Outside `/projects/{project}` too: `/projects/sync` would be a Project slug.
    route.get("project:sync", "/project-sync", sync::sync);
    route.get("egress:show", "/egress", egress::show);
    route.patch("egress:update", "/egress", egress::update);
    route.get("project:list", "/projects", list);
    route.post("project:create", "/projects", create);
    route.get("project:show", "/projects/{project}", show);
    route.patch("project:update", "/projects/{project}", update);
    route.delete("project:destroy", "/projects/{project}", destroy);
    processes::routes(route);
    schedules::routes(route);
    dev_deploy_steps::routes(route);
    source::routes(route);
}

fn view(p: &Project) -> Value {
    json!(p)
}

/// Project responses include public settings from enabled extensions.
async fn full_view(project: Project) -> ApiResult<Value> {
    let id = project.id;
    let mut value = view(&project);
    value["nested_fleet"] = nested_fleet_view(db::nested_fleets::get(id).await?);
    let enabled = db::extensions::enabled().await?;
    for extension in crate::extensions::registry().iter() {
        let names = extension.project_settings();
        if names.is_empty() || !enabled.iter().any(|slug| slug == extension.slug()) {
            continue;
        }
        for (name, setting) in extension.show_project_settings(id).await? {
            if !names.contains(&name.as_str()) || value.get(&name).is_some() {
                return Err(ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "extension.project_setting_invalid",
                    format!(
                        "The {} extension returned an invalid Project setting.",
                        extension.slug()
                    ),
                ));
            }
            value[name] = setting;
        }
    }
    Ok(value)
}

/// Pulls declared wire fields out of the update before core validation.
async fn extension_settings(
    body: &mut Map<String, Value>,
    project: &Project,
) -> ApiResult<Vec<(&'static dyn Extension, Map<String, Value>)>> {
    let registry = crate::extensions::registry();
    let mut settings = Vec::new();
    let project_fields = view(project);
    for extension in registry.iter() {
        let changes: Map<String, Value> = extension
            .project_settings()
            .iter()
            .filter(|&&name| project_fields.get(name).is_none())
            .filter_map(|&name| body.remove(name).map(|value| (name.to_owned(), value)))
            .collect();
        if changes.is_empty() {
            continue;
        }
        if !db::extensions::is_enabled(extension.slug()).await? {
            return Err(crate::extensions::disabled(extension.slug()));
        }
        settings.push((extension, changes));
    }
    Ok(settings)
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
    #[serde(default, deserialize_with = "present")]
    mail: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    php_version: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    bun_version: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    icon: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    external_domains: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    app_bundle_ids: Option<Value>,
}

/// A validated create: the Project's fields, whether it named its code, and its icon when the
/// body has one (`Some(None)` for `null`).
struct NewProject {
    fields: ProjectFields,
    code_given: bool,
    icon: Option<Option<ProjectIcon>>,
    targets: Targets,
}

/// The `external_domains` and `app_bundle_ids` of a create or update, canonical, sorted and without
/// duplicates; each is `None` when the body omits it, so an update keeps what is stored.
#[derive(Debug, Default)]
struct Targets {
    external_domains: Option<Vec<String>>,
    app_bundle_ids: Option<Vec<String>>,
}

impl Targets {
    fn check(e: &mut Errors, domains: &Option<Value>, bundle_ids: &Option<Value>) -> Self {
        Self {
            external_domains: domains.as_ref().and_then(|v| {
                rules::check_targets(e, "external_domains", v, rules::canonical_external_domain)
            }),
            app_bundle_ids: bundle_ids.as_ref().and_then(|v| {
                rules::check_targets(e, "app_bundle_ids", v, rules::canonical_app_bundle_id)
            }),
        }
    }

    /// Whether the lists given differ from the Project's; an omitted list matches.
    fn differ(&self, p: &Project) -> bool {
        self.external_domains
            .as_ref()
            .is_some_and(|d| *d != p.external_domains)
            || self
                .app_bundle_ids
                .as_ref()
                .is_some_and(|b| *b != p.app_bundle_ids)
    }

    /// Replaces each given list on the Project; an empty list clears it.
    async fn write(&self, id: i64) -> ApiResult<()> {
        for (target, values) in [
            (ProjectTarget::ExternalDomain, &self.external_domains),
            (ProjectTarget::AppBundleId, &self.app_bundle_ids),
        ] {
            if let Some(values) = values {
                pdb::set_project_targets(id, target, values).await?;
            }
        }
        Ok(())
    }

    fn is_empty(&self) -> bool {
        self.external_domains.is_none() && self.app_bundle_ids.is_none()
    }
}

/// The PHP and Bun minor members of a create or update: each is absent (`None`), cleared (`Some(None)`) or a pinned
/// minor.
fn check_runtime(
    e: &mut Errors,
    php: &Option<Value>,
    bun: &Option<Value>,
) -> (Option<Option<String>>, Option<Option<String>>) {
    (
        e.runtime_minor("php_version", orbit_proto::runtimes::php(), php),
        e.runtime_minor("bun_version", orbit_proto::runtimes::bun(), bun),
    )
}

fn check_mail(e: &mut Errors, value: &Option<Value>) -> Option<DevelopmentMail> {
    e.optional_str("mail", value)
        .and_then(|mail| e.parse("mail", mail))
}

/// Validates a create body into the Project's fields (code still optional).
fn validate_create(b: &CreateBody) -> Result<NewProject, ApiError> {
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
    let mail = check_mail(&mut e, &b.mail).unwrap_or_default();
    // A Project runs the default PHP minor and no Bun unless it names others.
    let (php_version, bun_version) = check_runtime(&mut e, &b.php_version, &b.bun_version);
    let php_version =
        php_version.unwrap_or_else(|| Some(orbit_proto::runtimes::php().default.to_owned()));
    let bun_version = bun_version.flatten();
    let icon = b.icon.as_ref().and_then(|v| rules::check_icon(&mut e, v));
    let targets = Targets::check(&mut e, &b.external_domains, &b.app_bundle_ids);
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
        repository_url = e
            .required_str("repository_url", &b.repository_url)
            .and_then(|r| rules::check_repository(&mut e, r));
        if let Some(a) = e.optional_str("source_access", &b.source_access) {
            source_access = rules::check_source_access(&mut e, a).unwrap_or(source_access);
        }
        if source_access == rules::GH_CLI
            && let Some(r) = &repository_url
            && !rules::is_github_origin(r)
        {
            e.add(
                "source_access",
                "GitHub CLI source access needs a github.com repository URL",
            );
        }
        default_branch = e.optional_str("default_branch", &b.default_branch);
        if let Some(br) = default_branch {
            rules::check_branch(&mut e, "default_branch", br);
        }
        root = e.required_str("root", &b.root);
        if let (Some(r), Some(k)) = (root, kind) {
            rules::check_root(&mut e, r, k);
        }
    }
    e.finish()?;
    let slug = slug.expect("validated").to_owned();
    let kind = kind.expect("validated");
    Ok(NewProject {
        fields: ProjectFields {
            name: name.map_or_else(|| slug.clone(), str::to_owned),
            code: code.unwrap_or_default().to_owned(),
            slug,
            kind: kind.as_str().to_owned(),
            repository_identity: repository_url.as_deref().map(rules::repository_identity),
            repository_url,
            source_access: source_access.to_owned(),
            default_branch: default_branch.map(str::to_owned),
            root: root.map(str::to_owned),
            node: node.map(str::to_owned),
            instructions: instructions.map(str::to_owned),
            mail,
            php_version,
            bun_version,
        },
        code_given: code.is_some(),
        icon,
        targets,
    })
}

/// Answers 201 with a new Project, or 200 when an identical one exists (a retry).
async fn create(body: Result<Json<CreateBody>, JsonRejection>) -> ApiResult<Response> {
    crate::api::transaction(async move || {
        let Json(body) = body?;
        let NewProject {
            mut fields,
            code_given,
            icon,
            targets,
        } = validate_create(&body)?;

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
            if body.mail.is_none() {
                fields.mail = same.mail;
            }
            // Omitted runtime minors match whatever is stored.
            if body.php_version.is_none() {
                fields.php_version.clone_from(&same.php_version);
            }
            if body.bun_version.is_none() {
                fields.bun_version.clone_from(&same.bun_version);
            }
            // An omitted icon, external_domains or app_bundle_ids match whatever is stored.
            if same != fields
                || icon.as_ref().is_some_and(|icon| *icon != existing.icon)
                || targets.differ(&existing)
            {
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
                return Err(ApiError::validation(
                    "node",
                    format!("node {node} not found"),
                ));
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
        let now = Utc::now();
        let mut project = pdb::insert_project(&fields, now).await?;
        if let Some(Some(icon)) = &icon {
            // The first icon write: the new Project answers with icon_revision 1.
            pdb::set_project_icon(project.id, project.icon_revision, Some(icon), now).await?;
        }
        if icon.is_some() || !targets.is_empty() {
            targets.write(project.id).await?;
            project = pdb::get_project_by_id(project.id)
                .await?
                .expect("created project");
        }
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
                .ok_or_else(|| ApiError::validation("cursor", "invalid cursor"))?;
            let id = id
                .parse::<i64>()
                .map_err(|_| ApiError::validation("cursor", "invalid cursor"))?;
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
        projects.into_iter().map(|p| view(&p)).collect::<Vec<_>>(),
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
    #[serde(default, deserialize_with = "present")]
    mail: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    php_version: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    bun_version: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    icon: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    expected_icon_revision: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    egress_allow_domains: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    external_domains: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    app_bundle_ids: Option<Value>,
}

/// An icon change in an update: the new icon (`None` clears it) and the `icon_revision` the
/// client last read.
#[derive(Debug)]
struct IconWrite {
    icon: Option<ProjectIcon>,
    expected: i64,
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
            && self.mail.is_none()
            && self.php_version.is_none()
            && self.bun_version.is_none()
            && self.icon.is_none()
            && self.expected_icon_revision.is_none()
            && self.egress_allow_domains.is_none()
            && self.external_domains.is_none()
            && self.app_bundle_ids.is_none()
    }
}

/// The update's icon change, if it has one. Setting or clearing the icon names the
/// `expected_icon_revision` it replaces; an update without `icon` takes no revision.
fn check_icon_write(e: &mut Errors, b: &UpdateBody) -> Option<IconWrite> {
    let expected = match &b.expected_icon_revision {
        None => None,
        Some(v) => match v.as_i64().filter(|n| *n >= 0) {
            Some(n) => Some(n),
            None => {
                e.add("expected_icon_revision", "must be a non-negative integer");
                None
            }
        },
    };
    let Some(icon) = &b.icon else {
        if b.expected_icon_revision.is_some() {
            e.add("expected_icon_revision", "is sent only with icon");
        }
        return None;
    };
    let icon = rules::check_icon(e, icon);
    if b.expected_icon_revision.is_none() {
        e.add(
            "expected_icon_revision",
            "is required with icon; send the icon_revision you last read",
        );
    }
    Some(IconWrite {
        icon: icon?,
        expected: expected?,
    })
}

/// A validated update: the Project's new fields, its icon change and its target lists.
struct Changes {
    fields: ProjectFields,
    icon: Option<IconWrite>,
    targets: Targets,
}

/// Validates an update against the stored Project and returns its changes.
fn validate_update(p: &Project, b: &UpdateBody) -> Result<Changes, ApiError> {
    let mut e = Errors::default();
    let mut f = ProjectFields::from(p);
    let icon = check_icon_write(&mut e, b);
    let targets = Targets::check(&mut e, &b.external_domains, &b.app_bundle_ids);
    let stored_kind: ProjectType = p.kind.parse().expect("stored type is valid");
    if let Some(mail) = check_mail(&mut e, &b.mail) {
        f.mail = mail;
    }
    // `null` means the Project's Instances need no PHP, or no Bun; each Instance takes the change at its next deploy.
    let (php_version, bun_version) = check_runtime(&mut e, &b.php_version, &b.bun_version);
    if let Some(php) = php_version {
        f.php_version = php;
    }
    if let Some(bun) = bun_version {
        f.bun_version = bun;
    }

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
        if t.has_repository() || !stored_kind.has_repository() {
            kind = t;
        } else {
            e.add("type", "a repository Project cannot become generic");
        }
    }
    f.kind = kind.as_str().to_owned();

    if converts(stored_kind, kind) {
        check_conversion_members(&mut e, b);
    } else if !stored_kind.has_repository() {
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
        return Ok(Changes {
            fields: f,
            icon,
            targets,
        });
    }

    if let Some(s) = e.optional_str("slug", &b.slug) {
        if rules::valid_slug(s) {
            s.clone_into(&mut f.slug);
        } else {
            e.add("slug", "must be 1 to 63 letters, digits, - or _");
        }
    }
    if let Some(r) = e
        .optional_str("repository_url", &b.repository_url)
        .and_then(|r| rules::check_repository(&mut e, r))
    {
        f.repository_identity = Some(rules::repository_identity(&r));
        f.repository_url = Some(r);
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
        && rules::check_branch(&mut e, "default_branch", br)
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
    Ok(Changes {
        fields: f,
        icon,
        targets,
    })
}

/// Whether an update turns a `generic` Project into a repository Project. The reverse is never allowed.
fn converts(from: ProjectType, to: ProjectType) -> bool {
    !from.has_repository() && to.has_repository()
}

/// Whether the body asks to convert the stored `generic` Project, so extension settings and
/// `nested_fleet` can be refused before anything is written.
fn requests_conversion(p: &Project, b: &UpdateBody) -> bool {
    let stored: ProjectType = p.kind.parse().expect("stored type is valid");
    b.kind
        .as_ref()
        .and_then(Value::as_str)
        .and_then(|t| t.parse::<ProjectType>().ok())
        .is_some_and(|t| converts(stored, t))
}

/// A conversion sends the type with every source field, and nothing but `code`, which
/// [`validate_update`] refuses on its own with `project.code_update_separate`.
fn check_conversion_members(e: &mut Errors, b: &UpdateBody) {
    for (field, v) in [
        ("repository_url", &b.repository_url),
        ("source_access", &b.source_access),
        ("default_branch", &b.default_branch),
        ("root", &b.root),
    ] {
        if v.is_none() {
            e.add(field, "is required to convert a generic Project");
        }
    }
    for (field, v) in [
        ("name", &b.name),
        ("slug", &b.slug),
        ("instructions", &b.instructions),
        ("mail", &b.mail),
        ("php_version", &b.php_version),
        ("bun_version", &b.bun_version),
        ("icon", &b.icon),
        ("expected_icon_revision", &b.expected_icon_revision),
        ("egress_allow_domains", &b.egress_allow_domains),
        ("external_domains", &b.external_domains),
        ("app_bundle_ids", &b.app_bundle_ids),
    ] {
        if v.is_some() {
            e.add(field, "change it in a separate request from the conversion");
        }
    }
}

/// Refuses a conversion while anything runs on the Project: an assigned node, an Instance in any
/// state, or extension records such as tasks that have not ended. Extensions answer even while disabled.
async fn check_conversion_in_use(p: &Project) -> ApiResult<()> {
    let in_use = |reason: String| {
        Err(ApiError::conflict(
            "project.type_in_use",
            format!(
                "project {} {reason}; convert it once nothing runs on it",
                p.slug
            ),
        ))
    };
    if let Some(node) = &p.node {
        return in_use(format!("is assigned to node {node}"));
    }
    if idb::count_for_project(p.id).await? > 0 {
        return in_use("has Instances".to_owned());
    }
    for extension in crate::extensions::registry().iter() {
        extension.converting_project(p.id).await?;
    }
    Ok(())
}

async fn update(
    Path(project): Path<String>,
    body: Result<Json<StrictValue>, JsonRejection>,
) -> ApiResult {
    crate::api::transaction(async move || {
        let Json(StrictValue(body)) = body?;
        let Value::Object(mut body) = body else {
            return Err(ApiError::validation(
                "body",
                "the request body must be a JSON object",
            ));
        };
        let p = find_project(&project).await?;
        let nested = body.remove("nested_fleet").map(nested_fleet).transpose()?;
        let settings = extension_settings(&mut body, &p).await?;
        let body: UpdateBody = serde_json::from_value(Value::Object(body))
            .map_err(|err| ApiError::validation("body", err.to_string()))?;
        if body.is_empty() && settings.is_empty() && nested.is_none() {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "project.update_required",
                "provide at least one Project update",
            ));
        }
        if requests_conversion(&p, &body) {
            let other = nested.as_ref().map(|_| "nested_fleet").or_else(|| {
                settings
                    .first()
                    .and_then(|(_, c)| c.keys().next().map(String::as_str))
            });
            if let Some(field) = other {
                return Err(ApiError::validation(
                    field,
                    "change it in a separate request from the conversion",
                ));
            }
        }
        let updated = if body.is_empty() {
            p
        } else {
            update_core_fields(&p, &body).await?
        };
        if let Some(fleet) = nested {
            set_nested_fleet(&updated, fleet.as_ref()).await?;
        }
        for (extension, changes) in settings {
            extension
                .update_project_settings(updated.id, changes)
                .await?;
        }
        Ok(data(full_view(updated).await?))
    })
    .await
}

/// `nested_fleet` as the API shows it: the inner Hub's guest is `hub`, which storage and agent orders call `gateway`.
fn nested_fleet_view(fleet: Option<NestedFleet>) -> Value {
    let mut value = json!(fleet);
    if let Some(guest) = value
        .as_object_mut()
        .and_then(|members| members.remove("gateway"))
    {
        value["hub"] = guest;
    }
    value
}

/// `nested_fleet` in an update: `null` for a plain Project, or the fleet's members only.
fn nested_fleet(mut value: Value) -> ApiResult<Option<NestedFleet>> {
    if value.is_null() {
        return Ok(None);
    }
    let Value::Object(members) = &value else {
        return Err(ApiError::validation(
            "nested_fleet",
            "The nested_fleet field must be an object or null.",
        ));
    };
    if let Some(key) = members
        .keys()
        .find(|k| !nested_fleet::MEMBERS.contains(&k.as_str()))
    {
        return Err(ApiError::validation(
            "nested_fleet",
            format!(
                "unknown member {key}; members are {}",
                nested_fleet::MEMBERS.join(", ")
            ),
        ));
    }
    if let Some(guest) = value
        .as_object_mut()
        .and_then(|members| members.remove("hub"))
    {
        value["gateway"] = guest;
    }
    let fleet: NestedFleet = serde_json::from_value(value)
        .map_err(|e| ApiError::validation("nested_fleet", e.to_string()))?;
    fleet
        .validate()
        .map_err(|e| ApiError::validation(&format!("nested_fleet.{}", e.field), e.message))?;
    Ok(Some(fleet))
}

/// Sets or clears the Project's fleet. Its plain Instances stay plain whatever it says: only a staged default and the
/// copies of a nested default are nested. Clearing it is refused while a nested Instance needs it.
async fn set_nested_fleet(p: &Project, fleet: Option<&NestedFleet>) -> ApiResult<()> {
    if db::nested_fleets::get(p.id).await?.as_ref() == fleet {
        return Ok(());
    }
    if fleet.is_none() && db::nested_fleets::nested_count(p.id).await? > 0 {
        return Err(ApiError::conflict(
            "project.nested_fleet_in_use",
            format!(
                "project {} has nested Instances; destroy them before clearing nested_fleet",
                p.slug
            ),
        ));
    }
    Ok(db::nested_fleets::set(p.id, fleet).await?)
}

async fn update_core_fields(p: &Project, body: &UpdateBody) -> ApiResult<Project> {
    let Changes {
        fields: f,
        icon,
        targets,
    } = validate_update(p, body)?;
    let egress = body
        .egress_allow_domains
        .as_ref()
        .map(rules::egress_allow_domains)
        .transpose()?;
    if let Some(icon) = &icon {
        write_icon(p, icon).await?;
    }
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
    let stored: ProjectType = p.kind.parse().expect("stored type is valid");
    let next: ProjectType = f.kind.parse().expect("validated type");
    if converts(stored, next) {
        check_conversion_in_use(p).await?;
    }
    check_instances(p, &f, body).await?;
    targets.write(p.id).await?;
    if let Some(domains) = egress {
        db::egress::replace(db::egress::Scope::Project(p.id), &domains).await?;
    }
    Ok(pdb::update_project(p.id, &f, Utc::now()).await?)
}

/// Writes the update's icon in the update's transaction when the client read the current
/// revision. The revision is checked before an unchanged icon counts as done, so a stale client
/// always learns it is stale, and the conditional write keeps a concurrent update from slipping in.
async fn write_icon(p: &Project, w: &IconWrite) -> ApiResult<()> {
    if w.expected != p.icon_revision {
        return Err(icon_revision_conflict(w.expected, p.icon_revision));
    }
    if w.icon == p.icon {
        return Ok(());
    }
    if pdb::set_project_icon(p.id, w.expected, w.icon.as_ref(), Utc::now()).await? {
        return Ok(());
    }
    let current = pdb::get_project_by_id(p.id)
        .await?
        .map_or(p.icon_revision, |c| c.icon_revision);
    Err(icon_revision_conflict(w.expected, current))
}

fn icon_revision_conflict(expected: i64, current: i64) -> ApiError {
    ApiError::conflict(
        "project.icon_revision_conflict",
        format!(
            "the Project icon changed since revision {expected}; read the Project and send expected_icon_revision {current}"
        ),
    )
    .with_details(json!({"icon_revision": current}))
}

/// An Instance of the Project, with whether a Route serves it.
struct Held {
    instance: Instance,
    routed: bool,
}

/// Orbit's rules for a source change on a Project with Instances (UpdateProjectAction), in its order:
///
/// 1. A root or type change keeps a web root for every routed Instance that inherits the root
///    (`route.target_web_root_unsupported`).
/// 2. A type that serves web needs a Route on every active Instance (`project.type_requires_route`).
/// 3. A change running Instances would have to follow is refused while they exist, because no
///    action carries it to them yet. Orbit's update moves them; these are the codes its steps fail
///    with: the default Instance's branch switch (`project.source_switch_failed`), a production
///    Instance serving another repository (`project.production_repository_mismatch`), another
///    repository for development checkouts (`project.repository_preflight_failed`) and the slug's
///    Route projection (`project.slug_projection_failed`). A root an Instance inherits
///    (`project.root_in_use`) and a type that changes what Instances serve (`project.type_in_use`)
///    follow Orbit's `project.nested_fleet_in_use`. A monorepo's root may change to `.` while no
///    Instance that inherits it is routed or production.
///
/// Another URL for the same repository passes: every action carries the Project's URL, and a
/// checkout is matched by repository identity.
async fn check_instances(p: &Project, f: &ProjectFields, b: &UpdateBody) -> ApiResult<()> {
    let count = usize::try_from(idb::count_for_project(p.id).await?).unwrap_or_default();
    if count == 0 {
        return Ok(());
    }
    let filter = idb::Filter {
        project_id: Some(p.id),
        ..Default::default()
    };
    let mut held = Vec::with_capacity(count);
    for instance in idb::list(&filter, count).await? {
        let routed = !rdb::for_instance(instance.id).await?.is_empty();
        held.push(Held { instance, routed });
    }
    check_held(p, f, b, &held)
}

/// [`check_instances`]' rules over the Project's Instances.
fn check_held(p: &Project, f: &ProjectFields, b: &UpdateBody, held: &[Held]) -> ApiResult<()> {
    let conflict = |code, message: String| Err(ApiError::conflict(code, message));
    let inherits_root = |h: &&Held| h.instance.root.is_none();

    if b.root.is_some() || b.kind.is_some() {
        let web_root = f.root.as_deref().is_some_and(rules::valid_web_root);
        if !web_root && held.iter().filter(inherits_root).any(|h| h.routed) {
            let message = match (&b.root, &f.root) {
                (None, Some(root)) => format!(
                    "A Route targets an Instance that inherits root [{root}], which is not a web root. Send a web root with the change."
                ),
                _ => "A Route target requires a supported relative web root.".to_owned(),
            };
            return conflict("route.target_web_root_unsupported", message);
        }
    }

    let kind_changes = f.kind != p.kind;
    if kind_changes && ops::serves_web_kind(&f.kind) {
        let unrouted: Vec<String> = held
            .iter()
            .filter(|h| h.instance.status == idb::status::ACTIVE && !h.routed)
            .map(|h| h.instance.id.to_string())
            .collect();
        if !unrouted.is_empty() {
            return Err(ApiError::conflict(
                "project.type_requires_route",
                format!(
                    "A {} Project cannot be assigned while an active Instance has no Route.",
                    f.kind
                ),
            )
            .with_details(json!({"instance_ids": unrouted.join(",")})));
        }
    }

    // What an Instance runs follows from the type: FrankenPHP for a web type, and a Laravel
    // application's environment and shared storage.
    let runs = |kind: &str| {
        (
            ops::serves_web_kind(kind),
            kind == ProjectType::LaravelApp.as_str(),
        )
    };
    if kind_changes && runs(&f.kind) != runs(&p.kind) {
        return conflict(
            "project.type_in_use",
            format!(
                "The Project has Instances; its type cannot change from {} to {} while they run.",
                p.kind, f.kind
            ),
        );
    }

    if f.default_branch != p.default_branch
        && let Some(h) = held.iter().find(|h| h.instance.is_default())
    {
        return conflict(
            "project.source_switch_failed",
            format!(
                "The default Instance [{}] follows the default branch and cannot switch to another; destroy it before changing the default branch.",
                h.instance.id
            ),
        );
    }

    if f.repository_identity != p.repository_identity {
        if let Some(h) = held.iter().find(|h| h.instance.is_production()) {
            return Err(ApiError::conflict(
                "project.production_repository_mismatch",
                format!(
                    "Production Instance [{}] serves another repository. Only another URL for the same repository can replace it.",
                    h.instance.id
                ),
            )
            .with_details(json!({"instance_id": h.instance.id.to_string()})));
        }
        return conflict(
            "project.repository_preflight_failed",
            "The Project's Instances hold checkouts of another repository. Only another URL for the same repository can replace it.".to_owned(),
        );
    }

    if f.slug != p.slug {
        return conflict(
            "project.slug_projection_failed",
            "The Project has Instances whose Routes carry its slug; destroy them before changing the slug.".to_owned(),
        );
    }

    // A monorepo may drop a stale web root for its checkout root `.` while no Instance that inherits it has a Route or
    // a release: at `.` they serve nothing, so FrankenPHP has no new root to follow. A new web root, from `.` or
    // another one, still waits for Instances that would have to serve it.
    let monorepo = ProjectType::Monorepo.as_str();
    let to_checkout_root =
        p.kind == monorepo && f.kind == monorepo && f.root.as_deref() == Some(".");
    let held_root = |h: &&Held| {
        inherits_root(h) && (!to_checkout_root || h.routed || h.instance.is_production())
    };
    if f.root != p.root
        && let Some(h) = held.iter().find(held_root)
    {
        return conflict(
            "project.root_in_use",
            format!(
                "Instance [{}] runs with the Project's root; destroy it before changing the root.",
                h.instance.id
            ),
        );
    }
    Ok(())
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
        for extension in crate::extensions::registry().iter() {
            extension.destroying_project(p.id).await?;
        }
        pdb::delete_project(p.id).await?;
        Ok(data(view(&p)))
    })
    .await
}
