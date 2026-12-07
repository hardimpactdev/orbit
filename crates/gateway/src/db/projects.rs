//! Projects and their process definitions.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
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
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const PROJECT_COLUMNS: &str = "id, name, slug, code, type, repository_url, repository_identity, \
     source_access, default_branch, root, node, created_at, updated_at";

fn project_row(r: &rusqlite::Row) -> rusqlite::Result<Project> {
    Ok(Project {
        id: r.get(0)?,
        name: r.get(1)?,
        slug: r.get(2)?,
        code: r.get(3)?,
        kind: r.get(4)?,
        repository_url: r.get(5)?,
        repository_identity: r.get(6)?,
        source_access: r.get(7)?,
        default_branch: r.get(8)?,
        root: r.get(9)?,
        node: r.get(10)?,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
    })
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
        }
    }
}

pub fn get_project(conn: &Connection, slug: &str) -> rusqlite::Result<Option<Project>> {
    conn.query_row(
        &format!("SELECT {PROJECT_COLUMNS} FROM projects WHERE slug = ?1"),
        [slug],
        project_row,
    )
    .optional()
}

/// The slug of the Project that holds `value` in `column`, other than Project `except`.
pub fn project_holding(
    conn: &Connection,
    column: ProjectUnique,
    value: &str,
    except: Option<i64>,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        &format!(
            "SELECT slug FROM projects WHERE {} = ?1 AND (?2 IS NULL OR id != ?2)",
            column.as_str()
        ),
        params![value, except],
        |r| r.get(0),
    )
    .optional()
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
    fn as_str(self) -> &'static str {
        match self {
            Self::Slug => "slug",
            Self::Code => "code",
            Self::RepositoryIdentity => "repository_identity",
            Self::Node => "node",
        }
    }
}

pub fn project_codes(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT code FROM projects")?;
    stmt.query_map([], |r| r.get(0))?.collect()
}

pub fn insert_project(
    conn: &Connection,
    f: &ProjectFields,
    now: DateTime<Utc>,
) -> rusqlite::Result<Project> {
    conn.execute(
        "INSERT INTO projects (name, slug, code, type, repository_url, repository_identity,
             source_access, default_branch, root, node, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
        params![
            f.name,
            f.slug,
            f.code,
            f.kind,
            f.repository_url,
            f.repository_identity,
            f.source_access,
            f.default_branch,
            f.root,
            f.node,
            now
        ],
    )?;
    Ok(get_project(conn, &f.slug)?.expect("inserted project"))
}

pub fn update_project(
    conn: &Connection,
    id: i64,
    f: &ProjectFields,
    now: DateTime<Utc>,
) -> rusqlite::Result<Project> {
    conn.execute(
        "UPDATE projects SET name = ?2, slug = ?3, code = ?4, type = ?5, repository_url = ?6,
             repository_identity = ?7, source_access = ?8, default_branch = ?9, root = ?10,
             node = ?11, updated_at = ?12
         WHERE id = ?1",
        params![
            id,
            f.name,
            f.slug,
            f.code,
            f.kind,
            f.repository_url,
            f.repository_identity,
            f.source_access,
            f.default_branch,
            f.root,
            f.node,
            now
        ],
    )?;
    Ok(get_project(conn, &f.slug)?.expect("updated project"))
}

/// Projects ordered by name, then id, starting after the `(name, id)` position.
pub fn list_projects(
    conn: &Connection,
    node: Option<&str>,
    after: Option<(&str, i64)>,
    limit: usize,
) -> rusqlite::Result<Vec<Project>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {PROJECT_COLUMNS} FROM projects
         WHERE (?1 IS NULL OR node = ?1)
           AND (?2 IS NULL OR name > ?2 OR (name = ?2 AND id > ?3))
         ORDER BY name, id LIMIT ?4"
    ))?;
    let (name, id) = after.unzip();
    stmt.query_map(params![node, name, id, limit as i64], project_row)?
        .collect()
}

/// How many Instances the Project has.
///
/// Check point: Instances are not built yet, so a Project has none. When the Instance family
/// lands, count its rows for `project_id` here; project:destroy refuses while this is above 0.
pub fn project_instance_count(_conn: &Connection, _project_id: i64) -> rusqlite::Result<i64> {
    Ok(0)
}

/// Deletes the Project and (by cascade) its process definitions.
pub fn delete_project(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM projects WHERE id = ?1", [id])?;
    Ok(())
}

// ---- process definitions ----

#[derive(Debug, Clone, PartialEq)]
pub struct ProcessDefinition {
    pub id: String,
    pub project_id: i64,
    pub name: String,
    pub environments: Vec<String>,
    /// Holds environment values, which are secrets: never log it.
    pub spec: Map<String, Value>,
}

const DEFINITION_COLUMNS: &str = "id, project_id, name, environments, spec";

fn json_column<T: serde::de::DeserializeOwned>(r: &rusqlite::Row, i: usize) -> rusqlite::Result<T> {
    serde_json::from_str(&r.get::<_, String>(i)?).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, e.into())
    })
}

fn definition_row(r: &rusqlite::Row) -> rusqlite::Result<ProcessDefinition> {
    Ok(ProcessDefinition {
        id: r.get(0)?,
        project_id: r.get(1)?,
        name: r.get(2)?,
        environments: json_column(r, 3)?,
        spec: json_column(r, 4)?,
    })
}

pub fn get_process_definition(
    conn: &Connection,
    project_id: i64,
    name: &str,
) -> rusqlite::Result<Option<ProcessDefinition>> {
    conn.query_row(
        &format!(
            "SELECT {DEFINITION_COLUMNS} FROM process_definitions WHERE project_id = ?1 AND name = ?2"
        ),
        params![project_id, name],
        definition_row,
    )
    .optional()
}

/// The Project's definitions ordered by name, starting after `after`.
pub fn list_process_definitions(
    conn: &Connection,
    project_id: i64,
    after: Option<&str>,
    limit: usize,
) -> rusqlite::Result<Vec<ProcessDefinition>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {DEFINITION_COLUMNS} FROM process_definitions
         WHERE project_id = ?1 AND (?2 IS NULL OR name > ?2) ORDER BY name LIMIT ?3"
    ))?;
    stmt.query_map(params![project_id, after, limit as i64], definition_row)?
        .collect()
}

/// Inserts the definition, or replaces the one with the same id.
pub fn save_process_definition(
    conn: &Connection,
    d: &ProcessDefinition,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO process_definitions (id, project_id, name, environments, spec, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
         ON CONFLICT (id) DO UPDATE SET name = excluded.name, environments = excluded.environments,
             spec = excluded.spec, updated_at = excluded.updated_at",
        params![
            d.id,
            d.project_id,
            d.name,
            serde_json::to_string(&d.environments).expect("list of strings"),
            Value::Object(d.spec.clone()).to_string(),
            now
        ],
    )?;
    Ok(())
}

pub fn delete_process_definition(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM process_definitions WHERE id = ?1", [id])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open;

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
        }
    }

    #[test]
    fn destroying_a_project_drops_its_definitions() {
        let conn = open(":memory:").unwrap();
        let p = insert_project(&conn, &fields("a", "AAA"), Utc::now()).unwrap();
        let d = ProcessDefinition {
            id: "d1".into(),
            project_id: p.id,
            name: "web".into(),
            environments: vec!["production".into()],
            spec: Map::new(),
        };
        save_process_definition(&conn, &d, Utc::now()).unwrap();
        assert_eq!(get_process_definition(&conn, p.id, "web").unwrap(), Some(d));
        delete_project(&conn, p.id).unwrap();
        assert!(
            list_process_definitions(&conn, p.id, None, 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn removing_a_node_clears_the_project_node() {
        let conn = open(":memory:").unwrap();
        assert!(crate::db::insert_node(&conn, "n1", "h", &[], Utc::now()).unwrap());
        let mut f = fields("a", "AAA");
        f.node = Some("n1".into());
        insert_project(&conn, &f, Utc::now()).unwrap();
        assert!(crate::db::delete_node(&conn, "n1").unwrap());
        assert_eq!(get_project(&conn, "a").unwrap().unwrap().node, None);
    }

    #[test]
    fn lists_by_name_then_id() {
        let conn = open(":memory:").unwrap();
        let mut b = fields("b", "BBB");
        b.name = "same".into();
        let mut a = fields("a", "AAA");
        a.name = "same".into();
        let first = insert_project(&conn, &b, Utc::now()).unwrap();
        insert_project(&conn, &a, Utc::now()).unwrap();
        let page = list_projects(&conn, None, Some(("same", first.id)), 10).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].slug, "a");
    }
}
