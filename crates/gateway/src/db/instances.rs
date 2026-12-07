//! Instances and their Projects' setup steps.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Map, Value};

/// The name of a Project's default Instance, its seed.
pub const DEFAULT: &str = "default";

/// The Instance lifecycle: `creating`, then `active`, or `failed` when a create or destroy failed; `destroying` while
/// its destroy runs.
pub mod status {
    pub const CREATING: &str = "creating";
    pub const ACTIVE: &str = "active";
    pub const FAILED: &str = "failed";
    pub const DESTROYING: &str = "destroying";
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Instance {
    pub id: i64,
    pub project_id: i64,
    pub node: String,
    pub name: String,
    /// The branch the Instance follows; the origin's default branch until the create resolves it.
    pub branch: Option<String>,
    /// A web-root override of the Project's root.
    pub root: Option<String>,
    /// The Route domain the create asked for; the route family publishes it.
    pub domain: Option<String>,
    pub status: String,
    /// The Incus container, once the create made it.
    pub container: Option<String>,
    /// The container's IPv4 address on the node's Instance bridge.
    pub address: Option<String>,
    /// The commit the create checked out.
    pub starting_commit: Option<String>,
    /// The default whose seed a copy was made from.
    pub source_instance_id: Option<i64>,
    /// A default's seed snapshot, `seed-<commit>`, and its commit.
    pub seed_snapshot: Option<String>,
    pub seed_commit: Option<String>,
    /// The `.env` values the Gateway rendered. Secrets: never shown or logged.
    #[serde(skip)]
    pub environment: Map<String, Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Instance {
    pub fn is_default(&self) -> bool {
        self.name == DEFAULT
    }
}

const COLUMNS: &str = "id, project_id, node, name, branch, root, domain, status, container, address, \
     starting_commit, source_instance_id, seed_snapshot, seed_commit, environment, created_at, updated_at";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Instance> {
    let env: String = r.get(14)?;
    Ok(Instance {
        id: r.get(0)?,
        project_id: r.get(1)?,
        node: r.get(2)?,
        name: r.get(3)?,
        branch: r.get(4)?,
        root: r.get(5)?,
        domain: r.get(6)?,
        status: r.get(7)?,
        container: r.get(8)?,
        address: r.get(9)?,
        starting_commit: r.get(10)?,
        source_instance_id: r.get(11)?,
        seed_snapshot: r.get(12)?,
        seed_commit: r.get(13)?,
        environment: serde_json::from_str(&env).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(14, rusqlite::types::Type::Text, e.into())
        })?,
        created_at: r.get(15)?,
        updated_at: r.get(16)?,
    })
}

/// What a create records before its Operation starts.
#[derive(Debug, Clone)]
pub struct NewInstance {
    pub project_id: i64,
    pub node: String,
    pub name: String,
    pub branch: Option<String>,
    pub root: Option<String>,
    pub domain: Option<String>,
    pub source_instance_id: Option<i64>,
    pub environment: Map<String, Value>,
}

pub fn insert(
    conn: &Connection,
    n: &NewInstance,
    now: DateTime<Utc>,
) -> rusqlite::Result<Instance> {
    conn.execute(
        "INSERT INTO instances (project_id, node, name, branch, root, domain, status, source_instance_id,
             environment, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
        params![
            n.project_id,
            n.node,
            n.name,
            n.branch,
            n.root,
            n.domain,
            status::CREATING,
            n.source_instance_id,
            Value::Object(n.environment.clone()).to_string(),
            now
        ],
    )?;
    Ok(get(conn, conn.last_insert_rowid())?.expect("inserted instance"))
}

pub fn get(conn: &Connection, id: i64) -> rusqlite::Result<Option<Instance>> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM instances WHERE id = ?1"),
        [id],
        row,
    )
    .optional()
}

pub fn by_name(
    conn: &Connection,
    project_id: i64,
    name: &str,
) -> rusqlite::Result<Option<Instance>> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM instances WHERE project_id = ?1 AND name = ?2"),
        params![project_id, name],
        row,
    )
    .optional()
}

#[derive(Debug, Default)]
pub struct Filter<'a> {
    pub project_id: Option<i64>,
    pub node: Option<&'a str>,
    /// Only Instances with a larger id (the list cursor).
    pub after: Option<i64>,
}

/// Instances in id order.
pub fn list(conn: &Connection, f: &Filter, limit: usize) -> rusqlite::Result<Vec<Instance>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM instances
         WHERE (?1 IS NULL OR project_id = ?1) AND (?2 IS NULL OR node = ?2) AND (?3 IS NULL OR id > ?3)
         ORDER BY id LIMIT ?4"
    ))?;
    stmt.query_map(params![f.project_id, f.node, f.after, limit as i64], row)?
        .collect()
}

pub fn set_status(
    conn: &Connection,
    id: i64,
    status: &str,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE instances SET status = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, status, now],
    )?;
    Ok(())
}

/// Records what the create made: the container, its address, the branch and the commit.
pub fn set_container(
    conn: &Connection,
    id: i64,
    container: &str,
    address: &str,
    branch: &str,
    commit: &str,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE instances SET container = ?2, address = ?3, branch = ?4, starting_commit = ?5, updated_at = ?6
         WHERE id = ?1",
        params![id, container, address, branch, commit, now],
    )?;
    Ok(())
}

pub fn set_seed(
    conn: &Connection,
    id: i64,
    snapshot: &str,
    commit: &str,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE instances SET seed_snapshot = ?2, seed_commit = ?3, updated_at = ?4 WHERE id = ?1",
        params![id, snapshot, commit, now],
    )?;
    Ok(())
}

/// Replaces the Instance's stored `.env` values.
pub fn set_environment(
    conn: &Connection,
    id: i64,
    environment: &Map<String, Value>,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE instances SET environment = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, Value::Object(environment.clone()).to_string(), now],
    )?;
    Ok(())
}

pub fn delete(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM instances WHERE id = ?1", [id])?;
    Ok(())
}

/// How many Instances were copied from the default `id`.
pub fn copies(conn: &Connection, id: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM instances WHERE source_instance_id = ?1",
        [id],
        |r| r.get(0),
    )
}

/// How many Instances the Project has.
pub fn count_for_project(conn: &Connection, project_id: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM instances WHERE project_id = ?1",
        [project_id],
        |r| r.get(0),
    )
}

/// Whether an Operation of `kinds` still runs for the Instance.
pub fn busy(conn: &Connection, id: i64, kinds: &[&str]) -> rusqlite::Result<bool> {
    let kinds = Value::from(kinds.to_vec()).to_string();
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM operations WHERE status = 'running'
             AND kind IN (SELECT value FROM json_each(?2)) AND json_extract(params, '$.instance_id') = ?1)",
        params![id, kinds],
        |r| r.get(0),
    )
}

// ---- setup steps ----

/// One named setup step of a Project. Its command may hold secrets: never log it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SetupStep {
    pub name: String,
    pub command: String,
    pub timeout_seconds: i64,
}

/// The Project's setup steps in run order.
pub fn setup_steps(conn: &Connection, project_id: i64) -> rusqlite::Result<Vec<SetupStep>> {
    let mut stmt = conn.prepare(
        "SELECT name, command, timeout_seconds FROM project_setup_steps WHERE project_id = ?1 ORDER BY position",
    )?;
    stmt.query_map([project_id], |r| {
        Ok(SetupStep {
            name: r.get(0)?,
            command: r.get(1)?,
            timeout_seconds: r.get(2)?,
        })
    })?
    .collect()
}

/// Replaces the Project's setup steps with `steps`, in order.
pub fn save_setup_steps(
    conn: &Connection,
    project_id: i64,
    steps: &[SetupStep],
) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM project_setup_steps WHERE project_id = ?1",
        [project_id],
    )?;
    for (position, s) in steps.iter().enumerate() {
        tx.execute(
            "INSERT INTO project_setup_steps (project_id, position, name, command, timeout_seconds)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                project_id,
                position as i64,
                s.name,
                s.command,
                s.timeout_seconds
            ],
        )?;
    }
    tx.commit()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::db::{
        self, open,
        projects::{ProjectFields, insert_project},
    };

    pub(crate) fn project(conn: &Connection, slug: &str) -> i64 {
        let f = ProjectFields {
            name: slug.into(),
            slug: slug.into(),
            code: slug.to_uppercase()[..3].into(),
            kind: "laravel-app".into(),
            repository_url: Some(format!("https://github.com/a/{slug}")),
            repository_identity: Some(format!("github.com/a/{slug}")),
            source_access: "github_app".into(),
            default_branch: Some("main".into()),
            root: Some("public".into()),
            node: None,
        };
        insert_project(conn, &f, Utc::now()).unwrap().id
    }

    fn new(project_id: i64, name: &str, source: Option<i64>) -> NewInstance {
        NewInstance {
            project_id,
            node: "n1".into(),
            name: name.into(),
            branch: None,
            root: None,
            domain: None,
            source_instance_id: source,
            environment: Map::from_iter([("APP_KEY".into(), Value::from("k"))]),
        }
    }

    #[test]
    fn instances_count_for_their_project_and_default() {
        let conn = open(":memory:").unwrap();
        db::insert_node(&conn, "n1", "h", &[], Utc::now()).unwrap();
        let p = project(&conn, "shop");
        let d = insert(&conn, &new(p, DEFAULT, None), Utc::now()).unwrap();
        assert_eq!(d.status, status::CREATING);
        assert_eq!(d.environment["APP_KEY"], "k");
        let c = insert(&conn, &new(p, "feature", Some(d.id)), Utc::now()).unwrap();
        assert_eq!(count_for_project(&conn, p).unwrap(), 2);
        assert_eq!(
            crate::db::projects::project_instance_count(&conn, p).unwrap(),
            2
        );
        assert_eq!(copies(&conn, d.id).unwrap(), 1);
        assert!(insert(&conn, &new(p, "feature", None), Utc::now()).is_err());
        assert_eq!(by_name(&conn, p, "feature").unwrap().unwrap().id, c.id);
        let page = list(
            &conn,
            &Filter {
                after: Some(d.id),
                ..Default::default()
            },
            10,
        )
        .unwrap();
        assert_eq!(page.len(), 1);
        // A Project with Instances cannot be deleted.
        assert!(crate::db::projects::delete_project(&conn, p).is_err());
        delete(&conn, c.id).unwrap();
        // A destroyed Instance's id never comes back.
        let again = insert(&conn, &new(p, "feature", Some(d.id)), Utc::now()).unwrap();
        assert!(again.id > c.id);
        delete(&conn, again.id).unwrap();
        delete(&conn, d.id).unwrap();
        assert_eq!(count_for_project(&conn, p).unwrap(), 0);
    }

    #[test]
    fn busy_reads_running_operations_of_the_instance() {
        let conn = open(":memory:").unwrap();
        let op = db::Operation {
            id: uuid::Uuid::new_v4(),
            node: "n1".into(),
            kind: "instance.create".into(),
            input: serde_json::json!({"instance_id": 4}),
            status: db::Status::Running,
            result: None,
            error: None,
            created_at: Utc::now(),
            finished_at: None,
        };
        db::insert_operation(&conn, &op).unwrap();
        assert!(busy(&conn, 4, &["instance.create", "instance.destroy"]).unwrap());
        assert!(!busy(&conn, 5, &["instance.create"]).unwrap());
        assert!(!busy(&conn, 4, &["instance.destroy"]).unwrap());
    }

    #[test]
    fn setup_steps_keep_their_order() {
        let conn = open(":memory:").unwrap();
        let p = project(&conn, "shop");
        let steps = vec![
            SetupStep {
                name: "b".into(),
                command: "x".into(),
                timeout_seconds: 10,
            },
            SetupStep {
                name: "a".into(),
                command: "y".into(),
                timeout_seconds: 20,
            },
        ];
        save_setup_steps(&conn, p, &steps).unwrap();
        assert_eq!(setup_steps(&conn, p).unwrap(), steps);
        crate::db::projects::delete_project(&conn, p).unwrap();
        assert!(setup_steps(&conn, p).unwrap().is_empty());
    }
}
