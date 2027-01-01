//! Projects and their project processes.

use chrono::{DateTime, Utc};
use laravel::db::Row;
use orbit_proto::DevelopmentMail;

use super::{Result, encrypt, json, secret_map, sql, time, ts};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Project {
    pub id: i64,
    pub name: String,
    pub slug: String,
    pub code: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub repository_url: Option<String>,
    #[serde(skip)]
    pub repository_identity: Option<String>,
    pub source_access: String,
    pub default_branch: Option<String>,
    pub root: Option<String>,
    /// The Node a generic Project is about.
    pub node: Option<String>,
    /// Markdown guidance for the agents that work on the Project.
    pub instructions: Option<String>,
    pub mail: DevelopmentMail,
    /// The PHP minor the Project's Instances run; `None` when the Project needs no PHP.
    pub php_version: Option<String>,
    /// The Bun minor the Project's Instances run; `None` when they run no Bun.
    pub bun_version: Option<String>,
    /// The Project's shared icon, or `None` when it has none.
    pub icon: Option<ProjectIcon>,
    /// How many icon changes the Project has accepted, clears included. An icon write names it.
    pub icon_revision: i64,
    /// The external website hostnames whose captures belong to the Project, canonical and sorted.
    pub external_domains: Vec<String>,
    /// Outbound hosts in first-declared order, independent of annotation targets.
    pub egress_allow_domains: Vec<String>,
    /// The native application bundle IDs whose captures belong to the Project, canonical and sorted.
    pub app_bundle_ids: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn project_row(r: &Row) -> Result<Project> {
    Ok(Project {
        id: r.try_get(0)?,
        name: r.try_get(1)?,
        slug: r.try_get(2)?,
        code: r.try_get(3)?,
        kind: r.try_get(4)?,
        repository_url: r.try_get(5)?,
        repository_identity: r.try_get(6)?,
        source_access: r.try_get(7)?,
        default_branch: r.try_get(8)?,
        root: r.try_get(9)?,
        node: r.try_get(10)?,
        created_at: time(r, 11)?,
        updated_at: time(r, 12)?,
        instructions: r.try_get(13)?,
        mail: r
            .try_get::<String>(14)?
            .parse()
            .map_err(laravel::Error::msg)?,
        php_version: r.try_get(15)?,
        bun_version: r.try_get(16)?,
        icon: r
            .try_get::<Option<String>>(17)?
            .map(|icon| {
                serde_json::from_str(&icon)
                    .map_err(|e| laravel::Error::msg(format!("stored project icon: {e}")))
            })
            .transpose()?,
        icon_revision: r.try_get(18)?,
        external_domains: json(r, 19)?,
        app_bundle_ids: json(r, 20)?,
        egress_allow_domains: json(r, 21)?,
    })
}

/// A `SELECT` of every column [`project_row`] reads, from `projects`, followed by the given clauses. The Project's
/// `external_domains` and `app_bundle_ids` come from their own tables as sorted JSON arrays.
macro_rules! select_projects {
    ($clauses:literal) => {
        concat!(
            "SELECT id, name, slug, code, type, repository_url, repository_identity, source_access,
                default_branch, root, (SELECT name FROM nodes WHERE id = node), created_at, updated_at, instructions, mail, php_version,
                bun_version, icon, icon_revision,
                (SELECT json_group_array(domain ORDER BY domain) FROM project_external_domains
                 WHERE project_id = projects.id),
                (SELECT json_group_array(bundle_id ORDER BY bundle_id) FROM project_app_bundle_ids
                 WHERE project_id = projects.id), egress_allow_domains
             FROM projects ",
            $clauses
        )
    };
}

/// A Project icon: Conn's three icon write variants. A favicon stays local to each client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum ProjectIcon {
    Lucide {
        name: String,
        color: ProjectIconColor,
    },
    Emoji {
        emoji: String,
    },
    Monogram {
        text: String,
        color: ProjectIconColor,
    },
}

/// The colors a `lucide` or `monogram` icon takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectIconColor {
    Gray,
    Red,
    Orange,
    Amber,
    Yellow,
    Lime,
    Green,
    Emerald,
    Teal,
    Cyan,
    Sky,
    Blue,
    Indigo,
    Violet,
    Purple,
    Fuchsia,
    Pink,
    Rose,
}

/// The fields a create or update writes. The id and timestamps belong to the database.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectFields {
    pub name: String,
    pub slug: String,
    pub code: String,
    pub kind: String,
    pub repository_url: Option<String>,
    pub repository_identity: Option<String>,
    pub source_access: String,
    pub default_branch: Option<String>,
    pub root: Option<String>,
    pub node: Option<String>,
    pub instructions: Option<String>,
    pub mail: DevelopmentMail,
    pub php_version: Option<String>,
    pub bun_version: Option<String>,
}

impl From<&Project> for ProjectFields {
    fn from(p: &Project) -> Self {
        Self {
            name: p.name.clone(),
            slug: p.slug.clone(),
            code: p.code.clone(),
            kind: p.kind.clone(),
            repository_url: p.repository_url.clone(),
            repository_identity: p.repository_identity.clone(),
            source_access: p.source_access.clone(),
            default_branch: p.default_branch.clone(),
            root: p.root.clone(),
            node: p.node.clone(),
            instructions: p.instructions.clone(),
            mail: p.mail,
            php_version: p.php_version.clone(),
            bun_version: p.bun_version.clone(),
        }
    }
}

/// The Project with this id.
pub async fn get_project_by_id(id: i64) -> Result<Option<Project>> {
    sql(select_projects!("WHERE id = ?1"))?
        .bind(id)
        .select_one()
        .await?
        .as_ref()
        .map(project_row)
        .transpose()
}

/// The Projects of `ids` that exist, in one query.
pub async fn get_projects_by_id(ids: &[i64]) -> Result<Vec<Project>> {
    sql(select_projects!(
        "WHERE id IN (SELECT value FROM json_each(?1))"
    ))?
    .bind(super::json_list(ids)?)
    .select()
    .await?
    .iter()
    .map(project_row)
    .collect()
}

pub async fn get_project(slug: &str) -> Result<Option<Project>> {
    sql(select_projects!("WHERE slug = ?1"))?
        .bind(slug)
        .select_one()
        .await?
        .as_ref()
        .map(project_row)
        .transpose()
}

/// The one of the Projects `among` that `name` is the slug of, or else the ID. One that is not among them takes no part in it.
pub async fn named(name: &str, among: &[i64]) -> Result<Option<i64>> {
    let among = serde_json::to_string(among)
        .map_err(|error| laravel::Error::msg(format!("encode the Projects: {error}")))?;
    sql(
        "SELECT id FROM projects
         WHERE id IN (SELECT value FROM json_each(?2)) AND (slug = ?1 COLLATE NOCASE OR CAST(id AS TEXT) = ?1)
         ORDER BY slug = ?1 COLLATE NOCASE DESC LIMIT 1",
    )?
    .bind(name)
    .bind(among)
    .scalar()
    .await
}

pub async fn github_app_projects(repository: &str) -> Result<Vec<i64>> {
    sql("SELECT id FROM projects
         WHERE source_access = 'github_app' AND repository_identity = ?1 COLLATE NOCASE
         ORDER BY id")?
    .bind(repository)
    .select()
    .await?
    .iter()
    .map(|row| row.try_get(0))
    .collect()
}

/// Reads the PR actor mode (`"github_app"` or `"personal"`) for one project.
pub async fn project_pr_actor(project_id: i64) -> Result<String> {
    let actor: Option<String> = sql("SELECT pr_actor FROM projects WHERE id = ?1")?
        .bind(project_id)
        .scalar()
        .await?;
    Ok(actor.unwrap_or_else(|| "github_app".to_owned()))
}

/// Updates `projects.pr_actor` (`"github_app"` or `"personal"`).
pub async fn set_project_pr_actor(
    project_id: i64,
    pr_actor: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let changed = sql("UPDATE projects SET pr_actor = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(project_id)
        .bind(pr_actor)
        .bind(ts(now))
        .update()
        .await?;
    Ok(changed > 0)
}

/// Lists GitHub projects configured to use the Hub owner's personal GitHub auth (`pr_actor = 'personal'`).
pub async fn personal_pr_projects() -> Result<Vec<Project>> {
    sql(select_projects!(
        "WHERE pr_actor = 'personal' AND repository_identity LIKE 'github.com/%'
         ORDER BY id"
    ))?
    .select()
    .await?
    .iter()
    .map(project_row)
    .collect()
}

/// Finds project IDs matching a `github.com/owner/repo` identity tracked via either `github_app`
/// or `pr_actor = 'personal'`.
pub async fn tracked_pr_projects(repository: &str) -> Result<Vec<i64>> {
    sql("SELECT id FROM projects
         WHERE (source_access = 'github_app' OR pr_actor = 'personal')
           AND repository_identity = ?1 COLLATE NOCASE
         ORDER BY id")?
    .bind(repository)
    .select()
    .await?
    .iter()
    .map(|row| row.try_get(0))
    .collect()
}

/// The slug of the Project that holds `value` in `column`, other than Project `except`.
pub async fn project_holding(
    column: ProjectUnique,
    value: &str,
    except: Option<i64>,
) -> Result<Option<String>> {
    sql(column.holder_query())?
        .bind(value)
        .bind(except)
        .scalar()
        .await
}

/// The columns no two Projects share.
#[derive(Debug, Clone, Copy)]
pub enum ProjectUnique {
    Slug,
    Code,
    RepositoryIdentity,
    Node,
}

impl ProjectUnique {
    /// The query for the slug of the Project holding a value in this column.
    fn holder_query(self) -> &'static str {
        match self {
            Self::Slug => "SELECT slug FROM projects WHERE slug = ?1 AND (?2 IS NULL OR id != ?2)",
            Self::Code => "SELECT slug FROM projects WHERE code = ?1 AND (?2 IS NULL OR id != ?2)",
            Self::RepositoryIdentity => {
                "SELECT slug FROM projects WHERE repository_identity = ?1 AND (?2 IS NULL OR id != ?2)"
            }
            Self::Node => {
                "SELECT slug FROM projects WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND (?2 IS NULL OR id != ?2)"
            }
        }
    }
}

pub async fn project_codes() -> Result<Vec<String>> {
    sql("SELECT code FROM projects")?
        .select()
        .await?
        .iter()
        .map(|r| r.try_get(0))
        .collect()
}

/// Records a Project under an ID that none had before: the event counters keep the series of a destroyed one, and SQLite
/// alone would give the ID of the newest again.
pub async fn insert_project(f: &ProjectFields, now: DateTime<Utc>) -> Result<Project> {
    let counted = super::counters::newest_project().await?;
    sql(
        "INSERT INTO projects (id, name, slug, code, type, repository_url, repository_identity,
             source_access, default_branch, root, node, created_at, updated_at, instructions, mail,
             php_version, bun_version)
         VALUES (1 + max(?16, (SELECT COALESCE(max(id), 0) FROM projects)),
             ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, COALESCE((SELECT id FROM nodes WHERE name = ?10), ?10), ?11, ?11, ?12, ?13, ?14, ?15)",
    )?
    .bind(&f.name)
    .bind(&f.slug)
    .bind(&f.code)
    .bind(&f.kind)
    .bind(&f.repository_url)
    .bind(&f.repository_identity)
    .bind(&f.source_access)
    .bind(&f.default_branch)
    .bind(&f.root)
    .bind(&f.node)
    .bind(ts(now))
    .bind(&f.instructions)
    .bind(f.mail.as_str())
    .bind(&f.php_version)
    .bind(&f.bun_version)
    .bind(counted)
    .update()
    .await?;
    let project = get_project(&f.slug).await?.expect("inserted project");
    super::counters::expect_project(project.id).await?;
    Ok(project)
}

/// Writes the fields of a Project. What was read of a repository that it has no longer goes at once
/// ([`super::pull_requests::project_changes`]).
pub async fn update_project(id: i64, f: &ProjectFields, now: DateTime<Utc>) -> Result<Project> {
    super::transaction(async |_| {
        let identity = f.repository_identity.as_deref();
        super::pull_requests::project_changes(id, identity, &f.source_access).await?;
        write_project(id, f, now).await
    })
    .await
}

async fn write_project(id: i64, f: &ProjectFields, now: DateTime<Utc>) -> Result<Project> {
    sql(
        "UPDATE projects SET name = ?2, slug = ?3, code = ?4, type = ?5, repository_url = ?6,
             repository_identity = ?7, source_access = ?8, default_branch = ?9, root = ?10,
             node = COALESCE((SELECT id FROM nodes WHERE name = ?11), ?11), updated_at = ?12, instructions = ?13, mail = ?14, php_version = ?15,
             bun_version = ?16
         WHERE id = ?1",
    )?
    .bind(id)
    .bind(&f.name)
    .bind(&f.slug)
    .bind(&f.code)
    .bind(&f.kind)
    .bind(&f.repository_url)
    .bind(&f.repository_identity)
    .bind(&f.source_access)
    .bind(&f.default_branch)
    .bind(&f.root)
    .bind(&f.node)
    .bind(ts(now))
    .bind(&f.instructions)
    .bind(f.mail.as_str())
    .bind(&f.php_version)
    .bind(&f.bun_version)
    .update()
    .await?;
    Ok(get_project(&f.slug).await?.expect("updated project"))
}

/// Writes the Project's icon when its revision is still `expected`, and moves the revision on.
/// Returns `false`, writing nothing, when another icon change came first.
pub async fn set_project_icon(
    id: i64,
    expected: i64,
    icon: Option<&ProjectIcon>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let icon = icon
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| laravel::Error::msg(format!("serialize project icon: {e}")))?;
    let changed = sql(
        "UPDATE projects SET icon = ?3, icon_revision = icon_revision + 1, updated_at = ?4
         WHERE id = ?1 AND icon_revision = ?2",
    )?
    .bind(id)
    .bind(expected)
    .bind(icon)
    .bind(ts(now))
    .update()
    .await?;
    Ok(changed > 0)
}

/// The two lists of values that tie a capture to a Project. Each holds canonical values only
/// (`validation::project_target`), at most once per Project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectTarget {
    ExternalDomain,
    AppBundleId,
}

impl ProjectTarget {
    fn replace_queries(self) -> (&'static str, &'static str) {
        match self {
            Self::ExternalDomain => (
                "DELETE FROM project_external_domains WHERE project_id = ?1",
                "INSERT INTO project_external_domains (project_id, domain) VALUES (?1, ?2)",
            ),
            Self::AppBundleId => (
                "DELETE FROM project_app_bundle_ids WHERE project_id = ?1",
                "INSERT INTO project_app_bundle_ids (project_id, bundle_id) VALUES (?1, ?2)",
            ),
        }
    }

    fn holders_query(self) -> &'static str {
        match self {
            Self::ExternalDomain => {
                "SELECT project_id FROM project_external_domains WHERE domain = ?1 ORDER BY project_id"
            }
            Self::AppBundleId => {
                "SELECT project_id FROM project_app_bundle_ids WHERE bundle_id = ?1 ORDER BY project_id"
            }
        }
    }
}

/// Replaces the Project's values in one target list; an empty list clears it. Run it in the
/// transaction that writes the rest of the change: it deletes before it inserts.
pub async fn set_project_targets(id: i64, target: ProjectTarget, values: &[String]) -> Result<()> {
    let (delete, insert) = target.replace_queries();
    sql(delete)?.bind(id).update().await?;
    for value in values {
        sql(insert)?.bind(id).bind(value).update().await?;
    }
    Ok(())
}

/// Every Project that declares the canonical `value` in the target list, by id. Several Projects
/// may declare one value; the caller decides what that ambiguity means.
pub async fn projects_with_target(target: ProjectTarget, value: &str) -> Result<Vec<i64>> {
    sql(target.holders_query())?
        .bind(value)
        .select()
        .await?
        .iter()
        .map(|row| row.try_get(0))
        .collect()
}

/// Projects ordered by name, then id, starting after the `(name, id)` position.
pub async fn list_projects(
    node: Option<&str>,
    after: Option<(&str, i64)>,
    limit: usize,
) -> Result<Vec<Project>> {
    let (name, id) = after.unzip();
    sql(select_projects!(
        "WHERE (?1 IS NULL OR node = (SELECT id FROM nodes WHERE name = ?1))
           AND (?2 IS NULL OR name > ?2 OR (name = ?2 AND id > ?3))
         ORDER BY name, id LIMIT ?4"
    ))?
    .bind(node)
    .bind(name)
    .bind(id)
    .bind(limit as i64)
    .select()
    .await?
    .iter()
    .map(project_row)
    .collect()
}

/// How many Instances the Project has; project:destroy refuses while this is above 0.
pub async fn project_instance_count(project_id: i64) -> Result<i64> {
    super::instances::count_for_project(project_id).await
}

/// Deletes the Project and (by cascade) its project processes, setup steps and annotations; each annotation's owner
/// sees it leave at the next refresh.
pub async fn delete_project(id: i64) -> Result<()> {
    super::transaction(async |_| {
        super::annotations::record_destination_change(
            super::annotations::Destination::Project(id),
            Utc::now(),
        )
        .await?;
        sql("DELETE FROM projects WHERE id = ?1")?
            .bind(id)
            .update()
            .await?;
        Ok(())
    })
    .await
}

// ---- project processes ----

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectProcess {
    pub id: String,
    pub project_id: i64,
    pub name: String,
    pub environments: Vec<String>,
    /// Holds environment values, which are secrets: never log it.
    pub spec: Map<String, Value>,
}

fn process_row(r: &Row) -> Result<ProjectProcess> {
    Ok(ProjectProcess {
        id: r.try_get(0)?,
        project_id: r.try_get(1)?,
        name: r.try_get(2)?,
        environments: json(r, 3)?,
        spec: secret_map(r, 4)?,
    })
}

pub async fn get_project_process(project_id: i64, name: &str) -> Result<Option<ProjectProcess>> {
    sql("SELECT id, project_id, name, environments, spec FROM project_processes WHERE project_id = ?1 AND name = ?2")?.bind(project_id).bind(name).select_one().await?.as_ref().map(process_row).transpose()
}

/// The Project process `id` of the Project: the `id` its list and show answer.
pub async fn find_project_process(project_id: i64, id: &str) -> Result<Option<ProjectProcess>> {
    sql("SELECT id, project_id, name, environments, spec FROM project_processes WHERE project_id = ?1 AND id = ?2")?.bind(project_id).bind(id).select_one().await?.as_ref().map(process_row).transpose()
}

/// The Project processes ordered by name, starting after `after`.
pub async fn list_project_processes(
    project_id: i64,
    after: Option<&str>,
    limit: usize,
) -> Result<Vec<ProjectProcess>> {
    sql(
        "SELECT id, project_id, name, environments, spec FROM project_processes
         WHERE project_id = ?1 AND (?2 IS NULL OR name > ?2) ORDER BY name LIMIT ?3",
    )?
    .bind(project_id)
    .bind(after)
    .bind(limit as i64)
    .select()
    .await?
    .iter()
    .map(process_row)
    .collect()
}

/// Inserts the project process, or replaces the one with the same id.
pub async fn save_project_process(d: &ProjectProcess, now: DateTime<Utc>) -> Result<()> {
    sql("INSERT INTO project_processes (id, project_id, name, environments, spec, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
         ON CONFLICT (id) DO UPDATE SET name = excluded.name, environments = excluded.environments,
             spec = excluded.spec, updated_at = excluded.updated_at")?.bind(&d.id).bind(d.project_id).bind(&d.name).bind(serde_json::to_string(&d.environments).expect("list of strings")).bind(&encrypt(Value::Object(d.spec.clone())).await?).bind(ts(now)).update().await?;
    Ok(())
}

pub async fn delete_project_process(id: &str) -> Result<()> {
    sql("DELETE FROM project_processes WHERE id = ?1")?
        .bind(id)
        .update()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(slug: &str, code: &str) -> ProjectFields {
        ProjectFields {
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
            php_version: Some("8.5".into()),
            bun_version: None,
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn destroying_a_project_drops_its_processes() {
        let p = insert_project(&fields("a", "AAA"), Utc::now())
            .await
            .unwrap();
        let d = ProjectProcess {
            id: "d1".into(),
            project_id: p.id,
            name: "web".into(),
            environments: vec!["production".into()],
            spec: Map::new(),
        };
        save_project_process(&d, Utc::now()).await.unwrap();
        assert_eq!(get_project_process(p.id, "web").await.unwrap(), Some(d));
        delete_project(p.id).await.unwrap();
        assert!(
            list_project_processes(p.id, None, 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn removing_a_node_clears_the_project_node() {
        assert!(
            crate::db::insert_node("n1", "h", &[], Utc::now())
                .await
                .unwrap()
        );
        let mut f = fields("a", "AAA");
        f.node = Some("n1".into());
        insert_project(&f, Utc::now()).await.unwrap();
        assert!(crate::db::node_removal::delete("n1", false).await.unwrap());
        assert_eq!(get_project("a").await.unwrap().unwrap().node, None);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn lists_by_name_then_id() {
        let mut b = fields("b", "BBB");
        b.name = "same".into();
        let mut a = fields("a", "AAA");
        a.name = "same".into();
        let first = insert_project(&b, Utc::now()).await.unwrap();
        insert_project(&a, Utc::now()).await.unwrap();
        let page = list_projects(None, Some(("same", first.id)), 10)
            .await
            .unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].slug, "a");
        assert_eq!((page[0].icon.clone(), page[0].icon_revision), (None, 0));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn icon_writes_follow_the_revision_and_every_read_carries_them() {
        let mut f = fields("a", "AAA");
        f.repository_identity = Some("github.com/acme/a".into());
        let p = insert_project(&f, Utc::now()).await.unwrap();
        assert_eq!((p.icon.clone(), p.icon_revision), (None, 0));
        let icon = ProjectIcon::Monogram {
            text: "AB".into(),
            color: ProjectIconColor::Rose,
        };
        assert!(
            set_project_icon(p.id, 0, Some(&icon), Utc::now())
                .await
                .unwrap()
        );
        // A stale revision writes nothing, and clearing moves the revision on too.
        assert!(!set_project_icon(p.id, 0, None, Utc::now()).await.unwrap());
        assert!(set_project_icon(p.id, 1, None, Utc::now()).await.unwrap());
        assert!(
            !set_project_icon(p.id, 1, Some(&icon), Utc::now())
                .await
                .unwrap()
        );
        assert!(
            set_project_icon(p.id, 2, Some(&icon), Utc::now())
                .await
                .unwrap()
        );

        let stored = get_project("a").await.unwrap().unwrap();
        assert_eq!((stored.icon.clone(), stored.icon_revision), (Some(icon), 3));
        assert_eq!(get_project_by_id(p.id).await.unwrap().unwrap(), stored);
        assert_eq!(
            list_projects(None, None, 10).await.unwrap(),
            std::slice::from_ref(&stored)
        );
        assert!(
            set_project_pr_actor(p.id, "personal", stored.updated_at)
                .await
                .unwrap()
        );
        assert_eq!(
            personal_pr_projects().await.unwrap(),
            std::slice::from_ref(&stored)
        );
        // A legacy update leaves the icon and its revision alone.
        let mut renamed = ProjectFields::from(&stored);
        renamed.name = "Renamed".into();
        let updated = update_project(p.id, &renamed, Utc::now()).await.unwrap();
        assert_eq!((updated.icon, updated.icon_revision), (stored.icon, 3));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn target_values_are_per_project_shared_across_projects_and_dropped_with_it() {
        let a = insert_project(&fields("a", "AAA"), Utc::now())
            .await
            .unwrap();
        let b = insert_project(&fields("b", "BBB"), Utc::now())
            .await
            .unwrap();
        assert_eq!(
            (a.external_domains.clone(), a.app_bundle_ids.clone()),
            (vec![], vec![])
        );
        let domains = vec!["b.example.com".to_owned(), "a.example.com".to_owned()];
        set_project_targets(a.id, ProjectTarget::ExternalDomain, &domains)
            .await
            .unwrap();
        set_project_targets(b.id, ProjectTarget::ExternalDomain, &domains[..1])
            .await
            .unwrap();
        set_project_targets(a.id, ProjectTarget::AppBundleId, &["com.acme.app".into()])
            .await
            .unwrap();
        // Every read carries the values, sorted.
        let stored = get_project_by_id(a.id).await.unwrap().unwrap();
        assert_eq!(stored.external_domains, ["a.example.com", "b.example.com"]);
        assert_eq!(stored.app_bundle_ids, ["com.acme.app"]);
        assert_eq!(get_project("a").await.unwrap().unwrap(), stored);
        // Two Projects may declare one value; a lookup answers both.
        assert_eq!(
            projects_with_target(ProjectTarget::ExternalDomain, "b.example.com")
                .await
                .unwrap(),
            [a.id, b.id]
        );
        // A Project holds each value once, and only in its canonical form.
        let c = insert_project(&fields("c", "CCC"), Utc::now())
            .await
            .unwrap();
        let duplicate = vec!["x.example.com".to_owned(), "x.example.com".to_owned()];
        assert!(
            set_project_targets(c.id, ProjectTarget::ExternalDomain, &duplicate)
                .await
                .is_err()
        );
        assert!(
            set_project_targets(c.id, ProjectTarget::AppBundleId, &["Com.Acme.App".into()])
                .await
                .is_err()
        );
        // An empty list clears; deleting the Project deletes its values.
        set_project_targets(a.id, ProjectTarget::AppBundleId, &[])
            .await
            .unwrap();
        assert!(
            get_project("a")
                .await
                .unwrap()
                .unwrap()
                .app_bundle_ids
                .is_empty()
        );
        delete_project(a.id).await.unwrap();
        assert_eq!(
            projects_with_target(ProjectTarget::ExternalDomain, "b.example.com")
                .await
                .unwrap(),
            [b.id]
        );
        assert!(
            projects_with_target(ProjectTarget::ExternalDomain, "a.example.com")
                .await
                .unwrap()
                .is_empty()
        );
    }
}
