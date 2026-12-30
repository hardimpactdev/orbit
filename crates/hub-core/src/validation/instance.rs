use crate::db::{
    instances::{self as idb, Instance},
    projects::{self as pdb, Project},
};
use crate::{db::routes as rdb, operations::db_err};
use serde_json::{Map, Value, json};
use std::str::FromStr;

/// The workspace inside every Instance container.
pub const WORKSPACE: &str = "/srv/workspace";

/// The development environment a Project process must name to run in an Instance.
pub const DEVELOPMENT: &str = "development";

/// The web root inside the container: the Instance's root, else the Project's.
pub fn web_root(i: &Instance, p: &Project) -> Option<String> {
    i.root
        .as_deref()
        .or(p.root.as_deref())
        .filter(|r| *r != ".")
        .map(|r| format!("{WORKSPACE}/{r}"))
}

/// The application folder: the web root without its last `public` segment (or a static panel's build output
/// [`crate::presets::STATIC_BUILD_DIR`]), else the workspace (Orbit's `ApplicationDirectory`). It holds `.env` and is
/// where setup steps and FrankenPHP run, so it is never inside a static panel's web root.
pub fn application(i: &Instance, p: &Project) -> String {
    let root = i.root.as_deref().or(p.root.as_deref()).unwrap_or(".");
    let served = |segment: &str| segment == "public" || segment == crate::presets::STATIC_BUILD_DIR;
    match root.rsplit_once('/') {
        Some((parent, last)) if served(last) => format!("{WORKSPACE}/{parent}"),
        None if served(root) => WORKSPACE.to_owned(),
        _ if root == "." => WORKSPACE.to_owned(),
        _ => format!("{WORKSPACE}/{root}"),
    }
}

/// Whether the Project serves web pages: every repository type but a package.
pub fn serves_web(p: &Project) -> bool {
    serves_web_kind(&p.kind)
}

/// [`serves_web`] by the Project's type.
pub fn serves_web_kind(kind: &str) -> bool {
    !matches!(kind, "laravel-package" | "node-package")
}

/// Whether an Instance of a Project of `kind` with effective root `root` (its own, else the Project's) runs FrankenPHP:
/// a web type with a web root, so not the checkout root `.` ([`web_root`]).
pub fn serves_web_at(kind: &str, root: Option<&str>) -> bool {
    serves_web_kind(kind) && root.is_some_and(|r| r != ".")
}

/// [`serves_web_at`] for Instance `i` of Project `p`: whether it runs FrankenPHP, so it can take a Route and its wake
/// waits for HTTP.
pub fn instance_serves_web(i: &Instance, p: &Project) -> bool {
    serves_web_at(&p.kind, i.root.as_deref().or(p.root.as_deref()))
}

/// Uses the Project types from `project.detect`. A monorepo's Composer manifest is checked in its checkout.
pub fn php_index_policy(i: &Instance, p: &Project) -> &'static str {
    if !i.has_own_seed() {
        return "skip";
    }
    match p.kind.parse::<ProjectType>() {
        Ok(ProjectType::LaravelApp | ProjectType::LaravelPackage | ProjectType::SymfonyApp) => {
            "php"
        }
        Ok(ProjectType::Monorepo) => "composer",
        _ => "skip",
    }
}

pub async fn load(id: i64) -> Result<(Instance, Project), String> {
    let i = idb::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {id} was removed"))?;
    let p = project_by_id(i.project_id).await?;
    Ok((i, p))
}

pub async fn project_by_id(id: i64) -> Result<Project, String> {
    pdb::get_project_by_id(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("project {id} was removed"))
}

/// The application folder of Instance `id` in its container, where its Processes run by default.
pub async fn application_of(id: i64) -> crate::db::Result<Option<String>> {
    let Some(i) = idb::get(id).await? else {
        return Ok(None);
    };
    Ok(pdb::get_project_by_id(i.project_id)
        .await?
        .map(|p| application(&i, &p)))
}

/// The `.env` lines of the rendered values, quoted as phpdotenv reads them. The values are secrets.
pub fn render_env(values: &Map<String, Value>) -> String {
    // Keys are sorted so the file is the same however the map was built.
    let mut entries: Vec<_> = values.iter().collect();
    entries.sort_by_key(|(k, _)| *k);
    let mut out = String::new();
    for (k, v) in entries {
        out.push_str(&format!("{k}={}\n", render_value(v)));
    }
    out
}

/// One literal value as its `.env` line holds it after `=`, with quoting and escapes for phpdotenv. A secret.
pub fn render_value(v: &Value) -> String {
    let v = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
    if v.contains(|c| matches!(c, '\t'..='\r' | ' ' | '#' | '"' | '\'' | '$' | '\\')) {
        let escaped = v
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('$', "\\$");
        format!("\"{escaped}\"")
    } else {
        v
    }
}

/// The supported Project types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectType {
    Monorepo,
    LaravelApp,
    SymfonyApp,
    LaravelPackage,
    NodePackage,
    Generic,
}

impl ProjectType {
    const ALL: [Self; 6] = [
        Self::Monorepo,
        Self::LaravelApp,
        Self::SymfonyApp,
        Self::LaravelPackage,
        Self::NodePackage,
        Self::Generic,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Monorepo => "monorepo",
            Self::LaravelApp => "laravel-app",
            Self::SymfonyApp => "symfony-app",
            Self::LaravelPackage => "laravel-package",
            Self::NodePackage => "node-package",
            Self::Generic => "generic",
        }
    }

    /// A generic Project holds no repository, so it has no branch, checkout or Instance.
    pub fn has_repository(self) -> bool {
        self != Self::Generic
    }

    pub fn is_package(self) -> bool {
        matches!(self, Self::LaravelPackage | Self::NodePackage)
    }
}

impl FromStr for ProjectType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|t| t.as_str() == s)
            .ok_or_else(|| {
                let names: Vec<_> = Self::ALL.iter().map(|t| t.as_str()).collect();
                format!("must be one of {}", names.join(", "))
            })
    }
}

/// The domain of Instance `i`: its own, else its first active Route's, else (during its create) its first pending
/// Route's. The container's `instance.env` names it.
pub async fn instance_domain(i: &Instance) -> Result<Option<String>, String> {
    if let Some(domain) = &i.domain {
        return Ok(Some(domain.clone()));
    }
    let all = rdb::for_instance(i.id).await.map_err(db_err)?;
    Ok(["active", "pending"]
        .iter()
        .find_map(|status| all.iter().find(|r| r.status == *status))
        .map(|r| r.domain.clone()))
}
/// The container's `instance.env` for development Instance `i`, as `instance.dev_env`, `instance.create` and
/// `instance.wake` take it: the Instance's primary Route domain and its dev-server Processes (`vite`, `vp-dev`), which
/// restart when the domain changes.
pub async fn dev_env(i: &idb::Instance) -> Result<Value, String> {
    let domain = instance_domain(i).await?;
    let records = crate::db::processes::list_processes(
        &crate::db::processes::Owner::Instance(i.id),
        None,
        usize::MAX >> 1,
    )
    .await
    .map_err(db_err)?;
    let dev_servers: Vec<Value> = records
        .iter()
        .filter(|p| crate::presets::preset_of(&p.spec).is_some())
        .map(|p| json!({"process_id": p.id, "name": p.name}))
        .collect();
    Ok(json!({"domain": domain, "dev_servers": dev_servers}))
}
