//! Processes: running units on a node, each owned by an Instance or by the node itself.

use chrono::{DateTime, Utc};
use laravel::db::AnyRow;

use super::{Result, encrypt, secret_map, sql, time, ts};
use serde_json::{Map, Value};

/// A Process record. `spec` holds environment values, which are secrets: never log it. The column is
/// encrypted with `APP_KEY`.
#[derive(Debug, Clone, PartialEq)]
pub struct Process {
    pub id: i64,
    /// The node that runs the unit.
    pub node: String,
    /// The owning Instance; `None` for a Process the node itself owns.
    pub instance_id: Option<i64>,
    /// The Project process this Process was installed from; `None` once that Project process is deleted.
    pub project_process_id: Option<String>,
    /// Whether a Project process made this Process. It stays when the Project process is deleted, so the
    /// Instance's next deploy removes the copy; a Process made by `process:create` has it unset.
    pub project_copy: bool,
    pub name: String,
    pub runtime: String,
    pub spec: Map<String, Value>,
    /// `running` or `stopped`: what Orbit intends.
    pub desired_state: String,
    /// `creating`, `active` or `failed`: where the record is in its life.
    pub status: String,
    /// What the agent last reported for the unit, such as `active` or `failed`.
    pub runtime_status: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The fields a create writes. The id, status and timestamps belong to the database.
#[derive(Debug, Clone, PartialEq)]
pub struct NewProcess {
    pub node: String,
    pub instance_id: Option<i64>,
    pub project_process_id: Option<String>,
    pub name: String,
    pub runtime: String,
    pub spec: Map<String, Value>,
    pub desired_state: String,
}

fn row(r: &AnyRow) -> Result<Process> {
    Ok(Process {
        id: r.try_get(0)?,
        node: r.try_get(1)?,
        instance_id: r.try_get(2)?,
        project_process_id: r.try_get(3)?,
        project_copy: r.try_get::<i64>(12)? != 0,
        name: r.try_get(4)?,
        runtime: r.try_get(5)?,
        spec: secret_map(r, 6)?,
        desired_state: r.try_get(7)?,
        status: r.try_get(8)?,
        runtime_status: r.try_get(9)?,
        created_at: time(r, 10)?,
        updated_at: time(r, 11)?,
    })
}

/// Who owns a Process: an Instance, or the node itself.
#[derive(Debug, Clone, PartialEq)]
pub enum Owner {
    Node(String),
    Instance(i64),
}

/// The node an Instance runs on, when the Instance exists.
pub async fn instance_node(instance_id: i64) -> Result<Option<String>> {
    Ok(crate::db::instances::get(instance_id)
        .await?
        .map(|i| i.node))
}

pub async fn get_process(id: i64) -> Result<Option<Process>> {
    sql("SELECT id, node, instance_id, project_process_id, name, runtime, spec, desired_state, status, runtime_status, created_at, updated_at, project_copy FROM processes WHERE id = ?1")?.bind(id).select_one().await?.as_ref().map(row).transpose()
}

/// The owner's Process named `name`.
pub async fn find_by_name(owner: &Owner, name: &str) -> Result<Option<Process>> {
    let (node, instance) = owner_params(owner);
    sql("SELECT id, node, instance_id, project_process_id, name, runtime, spec, desired_state, status, runtime_status, created_at, updated_at, project_copy FROM processes
             WHERE name = ?3 AND ((?2 IS NULL AND instance_id IS NULL AND node = ?1)
                OR (?2 IS NOT NULL AND instance_id = ?2))")?.bind(node).bind(instance).bind(name).select_one().await?.as_ref().map(row).transpose()
}

fn owner_params(owner: &Owner) -> (Option<&str>, Option<i64>) {
    match owner {
        Owner::Node(n) => (Some(n.as_str()), None),
        Owner::Instance(i) => (None, Some(*i)),
    }
}

/// The owner's Processes ordered by id, starting after `after`.
pub async fn list_processes(
    owner: &Owner,
    after: Option<i64>,
    limit: usize,
) -> Result<Vec<Process>> {
    let (node, instance) = owner_params(owner);

    sql("SELECT id, node, instance_id, project_process_id, name, runtime, spec, desired_state, status, runtime_status, created_at, updated_at, project_copy FROM processes
         WHERE ((?2 IS NULL AND instance_id IS NULL AND node = ?1)
                OR (?2 IS NOT NULL AND instance_id = ?2))
           AND (?3 IS NULL OR id > ?3)
         ORDER BY id LIMIT ?4")?.bind(node).bind(instance).bind(after).bind(limit as i64).select().await?.iter().map(row).collect()
}

/// The dev-server port (`5173`) of Instance `instance_id` when it has an active, running `vp-dev`
/// or `vite` preset Process, or `None` when it has none.
pub async fn dev_server_port(instance_id: i64) -> Result<Option<u16>> {
    dev_server_port_excluding(instance_id, None).await
}

/// Same as [`dev_server_port`], ignoring Process `exclude` when given (such as a dev-server
/// Process whose removal is converging Caddy before deleting its row).
pub async fn dev_server_port_excluding(
    instance_id: i64,
    exclude: Option<i64>,
) -> Result<Option<u16>> {
    let all = list_processes(&Owner::Instance(instance_id), None, usize::MAX >> 1).await?;
    Ok(all
        .iter()
        .filter(|p| {
            Some(p.id) != exclude
                && p.status == "active"
                && p.desired_state == crate::operations::processes::RUNNING
        })
        .find_map(|p| crate::presets::dev_server_port(&p.spec)))
}

/// Every Process in id order, on one node when given, whatever owns it.
pub async fn list_all(
    node: Option<&str>,
    after: Option<i64>,
    limit: usize,
) -> Result<Vec<Process>> {
    sql("SELECT id, node, instance_id, project_process_id, name, runtime, spec, desired_state, status, runtime_status, created_at, updated_at, project_copy FROM processes
         WHERE (?1 IS NULL OR node = ?1) AND (?2 IS NULL OR id > ?2)
         ORDER BY id LIMIT ?3")?.bind(node).bind(after).bind(limit as i64).select().await?.iter().map(row).collect()
}

/// Records a new Process as `creating`.
pub async fn insert_process(p: &NewProcess, now: DateTime<Utc>) -> Result<Process> {
    let id = sql(
        "INSERT INTO processes (node, instance_id, project_process_id, project_copy, name, runtime, spec,
             desired_state, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?3 IS NOT NULL, ?4, ?5, ?6, ?7, 'creating', ?8, ?8) RETURNING id",
    )?
    .bind(&p.node)
    .bind(p.instance_id)
    .bind(&p.project_process_id)
    .bind(&p.name)
    .bind(&p.runtime)
    .bind(&encrypt(Value::Object(p.spec.clone())).await?)
    .bind(&p.desired_state)
    .bind(ts(now))
    .insert_returning_id()
    .await?
    .ok_or_else(|| laravel::Error::msg("insert returned no id"))?;
    Ok(get_process(id).await?.expect("inserted process"))
}

/// Records an outcome: the status, and the desired and observed state when known. A no-op
/// when the Process is gone.
pub async fn set_state(
    id: i64,
    status: &str,
    desired_state: Option<&str>,
    runtime_status: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql(
        "UPDATE processes SET status = ?2, desired_state = COALESCE(?3, desired_state),
             runtime_status = COALESCE(?4, runtime_status), updated_at = ?5
         WHERE id = ?1",
    )?
    .bind(id)
    .bind(status)
    .bind(desired_state)
    .bind(runtime_status)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Replaces the Process's spec. Encrypted like on insert.
pub async fn set_spec(id: i64, spec: &Map<String, Value>, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE processes SET spec = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(&encrypt(Value::Object(spec.clone())).await?)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

/// Moves an existing Process to a temporary unique name inside an apply transaction so renames,
/// swaps, and name reuse never trip `processes_instance_name` mid-statement.
pub async fn park_name(id: i64) -> Result<()> {
    sql("UPDATE processes SET name = '__orbit_rename_' || id WHERE id = ?1")?
        .bind(id)
        .update()
        .await?;
    Ok(())
}

/// Records what a passed deploy installed for a Project process copy: its name, Project process,
/// spec and desired state. The spec is encrypted like on insert.
pub async fn set_planned(p: &Process, now: DateTime<Utc>) -> Result<()> {
    sql(
        "UPDATE processes SET name = ?2, project_process_id = ?3, spec = ?4, desired_state = ?5, updated_at = ?6
         WHERE id = ?1",
    )?
    .bind(p.id)
    .bind(&p.name)
    .bind(&p.project_process_id)
    .bind(&encrypt(Value::Object(p.spec.clone())).await?)
    .bind(&p.desired_state)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Removes, in the caller's transaction, the development-server environment an earlier plan stored in each Instance
/// Process spec ([`crate::presets::remove_stored_projection`]), and forgets the projection each changed Process's unit
/// was rendered with, so its next wake, start or restart renders it with the Instance's current domain. Answers how
/// many Processes changed.
pub async fn remove_stored_projections_tx(
    tx: &mut laravel::db::AnyTransaction<'_>,
) -> Result<usize> {
    let rows = tx
        .query(
            "SELECT p.id, p.spec, d.spec FROM processes p
             LEFT JOIN project_processes d ON d.id = p.project_process_id
             WHERE p.instance_id IS NOT NULL",
        )
        .select()
        .await?;
    let object = |encrypted: &str| -> Result<Map<String, Value>> {
        match serde_json::from_str(&laravel::crypt::decrypt_string(encrypted)?) {
            Ok(Value::Object(map)) => Ok(map),
            _ => Err(laravel::Error::msg("a stored spec holds no JSON object")),
        }
    };
    let mut changed = 0;
    for row in rows {
        let id: i64 = row.try_get(0)?;
        let mut spec = object(&row.try_get::<String>(1)?)?;
        let definition = row
            .try_get::<Option<String>>(2)?
            .as_deref()
            .map(object)
            .transpose()?;
        if !crate::presets::remove_stored_projection(&mut spec, definition.as_ref()) {
            continue;
        }
        let encrypted = laravel::crypt::encrypt_string(&Value::Object(spec).to_string())?;
        tx.query("UPDATE processes SET spec = ?2, rendered_projection = NULL WHERE id = ?1")
            .bind(id)
            .bind(encrypted)
            .update()
            .await?;
        changed += 1;
    }
    Ok(changed)
}

/// Records the development-server projection Process `id`'s unit was rendered with (`None`: none).
pub async fn set_rendered_projection(id: i64, projection: Option<&str>) -> Result<()> {
    sql("UPDATE processes SET rendered_projection = ?2 WHERE id = ?1")?
        .bind(id)
        .bind(projection)
        .update()
        .await?;
    Ok(())
}

/// Forgets the projection each of Instance `instance_id`'s Process units was rendered with, so the next render renders
/// every unit again. Runs in the caller's transaction.
pub async fn forget_rendered_projections(instance_id: i64) -> Result<()> {
    sql("UPDATE processes SET rendered_projection = NULL WHERE instance_id = ?1")?
        .bind(instance_id)
        .update()
        .await?;
    Ok(())
}

/// The development-server projection Process `id`'s unit was last rendered with, if any.
pub async fn rendered_projection(id: i64) -> Result<Option<String>> {
    Ok(
        sql("SELECT rendered_projection FROM processes WHERE id = ?1")?
            .bind(id)
            .select_one()
            .await?
            .map(|r| r.try_get::<Option<String>>(0))
            .transpose()?
            .flatten(),
    )
}

pub async fn delete_process(id: i64) -> Result<()> {
    sql("DELETE FROM processes WHERE id = ?1")?
        .bind(id)
        .update()
        .await?;
    Ok(())
}

/// The Instance Operations that plan an Instance's Processes and resume after a Gateway restart: their job finishes
/// the Processes it recorded `creating`.
const PLANNING_KINDS: &str =
    r#"["instance.create", "instance.deploy", "instance.rollback", "instance.clone"]"#;

/// After a Gateway restart: an abandoned deploy's `creating` Project-process reservation on an
/// active Instance is deleted (as `abandon_instance_plan` does), any abandoned `creating`
/// Project-process row that would collide on `(instance_id, name)` with an existing Process or
/// with a newer `creating` reservation is deleted (repairing databases left in that state by an
/// interrupted rename-and-reuse create retry), and every remaining unfinished `creating` Process
/// is marked `failed`.
pub async fn fail_unfinished(now: DateTime<Utc>) -> Result<()> {
    laravel::db::transaction(async |_| {
        sql(
            "DELETE FROM processes
             WHERE status = 'creating' AND project_copy = 1 AND instance_id IS NOT NULL
               AND EXISTS (SELECT 1 FROM instances WHERE instances.id = processes.instance_id AND instances.status = 'active')
               AND NOT EXISTS (SELECT 1 FROM operations WHERE status = 'running'
                   AND kind IN (SELECT value FROM json_each(?1))
                   AND json_extract(params, '$.instance_id') = processes.instance_id)",
        )?
        .bind(PLANNING_KINDS)
        .update()
        .await?;
        // Startup repair and constraint guard: a stale `creating` project-copy row whose
        // `(instance_id, name)` is already held by another indexed row (for example a `failed`
        // Process from an earlier create whose Project process was renamed and its name reused)
        // cannot transition to `failed` without tripping `processes_instance_name`. Drop it.
        let repaired_existing = sql(
            "DELETE FROM processes
             WHERE status = 'creating' AND project_copy = 1 AND instance_id IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM operations WHERE status = 'running'
                   AND kind IN (SELECT value FROM json_each(?1))
                   AND json_extract(params, '$.instance_id') = processes.instance_id)
               AND EXISTS (SELECT 1 FROM processes other
                   WHERE other.id != processes.id
                     AND other.instance_id = processes.instance_id
                     AND other.name = processes.name
                     AND NOT (other.status = 'creating' AND other.project_copy = 1))",
        )?
        .bind(PLANNING_KINDS)
        .update()
        .await?;
        // If multiple abandoned `creating` project-copy reservations share `(instance_id, name)`,
        // keep only the newest so transitioning to `failed` never collides with itself.
        let repaired_duplicate = sql(
            "DELETE FROM processes
             WHERE status = 'creating' AND project_copy = 1 AND instance_id IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM operations WHERE status = 'running'
                   AND kind IN (SELECT value FROM json_each(?1))
                   AND json_extract(params, '$.instance_id') = processes.instance_id)
               AND EXISTS (SELECT 1 FROM processes other
                   WHERE other.id > processes.id
                     AND other.instance_id = processes.instance_id
                     AND other.name = processes.name
                     AND other.status = 'creating' AND other.project_copy = 1)",
        )?
        .bind(PLANNING_KINDS)
        .update()
        .await?;
        if repaired_existing + repaired_duplicate > 0 {
            tracing::warn!(
                repaired_existing,
                repaired_duplicate,
                "removed colliding abandoned creating project-copy processes on startup"
            );
        }
        // A Process whose process.create resumed stays as it is, and so does one of an Instance whose create or deploy
        // resumed: their jobs finish it.
        sql(
            "UPDATE processes SET status = 'failed', updated_at = ?1 WHERE status = 'creating'
             AND NOT EXISTS (SELECT 1 FROM operations WHERE status = 'running'
                 AND ((kind = 'process.create' AND json_extract(params, '$.process') = processes.id)
                   OR (kind IN (SELECT value FROM json_each(?2))
                       AND json_extract(params, '$.instance_id') = processes.instance_id)))",
        )?
        .bind(ts(now))
        .bind(PLANNING_KINDS)
        .update()
        .await?;
        Ok(())
    })
    .await
}

/// Whether a running Operation holds the Process (its input names it as `process`).
pub async fn process_busy(id: i64) -> Result<bool> {
    sql(
        "SELECT EXISTS (SELECT 1 FROM operations WHERE status = 'running'
             AND kind LIKE 'process.%' AND json_extract(params, '$.process') = ?1)",
    )?
    .bind(id)
    .scalar()
    .await?
    .ok_or_else(|| laravel::Error::msg("query returned no row"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::insert_node;

    fn new(node: &str, instance: Option<i64>, name: &str) -> NewProcess {
        NewProcess {
            node: node.into(),
            instance_id: instance,
            project_process_id: None,
            name: name.into(),
            runtime: "systemd".into(),
            spec: Map::new(),
            desired_state: "running".into(),
        }
    }

    /// Node n1 with Instance 4 of Project 1.
    async fn with_instance() {
        insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        sql("INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
             VALUES (1, 'A', 'a', 'AAA', 'generic', 'none', 't', 't');
             INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
             VALUES (4, 1, 'n1', 'default', 'active', '2026-12-07T00:00:00Z', '2026-12-07T00:00:00Z');")
        .unwrap()
        .unprepared()
        .await
        .unwrap();
    }

    #[laravel::test(app = crate::app::testing)]
    async fn names_are_unique_per_owner() {
        with_instance().await;
        assert_eq!(instance_node(4).await.unwrap().as_deref(), Some("n1"));
        assert_eq!(instance_node(5).await.unwrap(), None);
        let p = insert_process(&new("n1", None, "web"), Utc::now())
            .await
            .unwrap();
        assert_eq!(p.status, "creating");
        assert!(
            insert_process(&new("n1", None, "web"), Utc::now())
                .await
                .is_err()
        );
        // An Instance's Process may share a name with the node's own.
        let i = insert_process(&new("n1", Some(4), "web"), Utc::now())
            .await
            .unwrap();
        assert!(
            insert_process(&new("n1", Some(4), "web"), Utc::now())
                .await
                .is_err()
        );
        let owner = Owner::Node("n1".into());
        assert_eq!(find_by_name(&owner, "web").await.unwrap().unwrap().id, p.id);
        assert_eq!(
            find_by_name(&Owner::Instance(4), "web")
                .await
                .unwrap()
                .unwrap()
                .id,
            i.id
        );
        assert_eq!(
            list_processes(&owner, None, 10).await.unwrap(),
            vec![p.clone()]
        );
        assert!(
            list_processes(&owner, Some(p.id), 10)
                .await
                .unwrap()
                .is_empty()
        );
        // instance.destroy deletes the Instance record, which takes its Processes along.
        crate::db::instances::delete(4).await.unwrap();
        assert!(get_process(i.id).await.unwrap().is_none());
        assert!(get_process(p.id).await.unwrap().is_some());
    }

    /// A Gateway restart in the middle of an Instance's deploy: the deploy resumes and finishes the Processes it
    /// recorded `creating`, so they stay `creating`; another Instance's cut-off Process is `failed`.
    #[laravel::test(app = crate::app::testing)]
    async fn a_restart_keeps_the_creating_processes_of_a_resumed_deploy() {
        with_instance().await;
        sql("INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
             VALUES (5, 1, 'n1', 'feature', 'active', '2026-12-07T00:00:00Z', '2026-12-07T00:00:00Z');")
        .unwrap()
        .unprepared()
        .await
        .unwrap();
        let deploying = insert_process(&new("n1", Some(4), "queue"), Utc::now())
            .await
            .unwrap();
        let other = insert_process(&new("n1", Some(5), "queue"), Utc::now())
            .await
            .unwrap();
        crate::operations::record(
            "n1",
            "instance.deploy",
            serde_json::json!({"instance_id": 4}),
        )
        .await
        .unwrap();
        fail_unfinished(Utc::now()).await.unwrap();
        assert_eq!(
            get_process(deploying.id).await.unwrap().unwrap().status,
            "creating"
        );
        assert_eq!(
            get_process(other.id).await.unwrap().unwrap().status,
            "failed"
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn state_changes_and_restart_cleanup() {
        insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        let p = insert_process(&new("n1", None, "web"), Utc::now())
            .await
            .unwrap();
        set_state(
            p.id,
            "active",
            Some("stopped"),
            Some("inactive"),
            Utc::now(),
        )
        .await
        .unwrap();
        let got = get_process(p.id).await.unwrap().unwrap();
        assert_eq!(
            (
                got.status.as_str(),
                got.desired_state.as_str(),
                got.runtime_status.as_deref()
            ),
            ("active", "stopped", Some("inactive"))
        );
        set_state(p.id, "active", None, None, Utc::now())
            .await
            .unwrap();
        let got = get_process(p.id).await.unwrap().unwrap();
        assert_eq!(got.desired_state, "stopped");
        let q = insert_process(&new("n1", None, "queue"), Utc::now())
            .await
            .unwrap();
        fail_unfinished(Utc::now()).await.unwrap();
        assert_eq!(get_process(q.id).await.unwrap().unwrap().status, "failed");
        assert_eq!(get_process(p.id).await.unwrap().unwrap().status, "active");
        // The node's Processes refuse its online removal; an offline removal deletes them with the node.
        let refused = crate::db::node_removal::delete("n1", false).await;
        assert!(
            refused
                .unwrap_err()
                .to_string()
                .contains("node.has_processes")
        );
        assert!(get_process(p.id).await.unwrap().is_some());
        assert!(crate::db::node_removal::delete("n1", true).await.unwrap());
        assert!(get_process(p.id).await.unwrap().is_none());
    }

    /// Startup repair: a database already left with a `failed` Process and a colliding `creating`
    /// project-copy reservation on a failed Instance (or duplicate `creating` reservations) must
    /// not crash `fail_unfinished` on `processes_instance_name`.
    #[laravel::test(app = crate::app::testing)]
    async fn fail_unfinished_repairs_colliding_creating_project_copies() {
        insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        sql(
            "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
             VALUES (1, 'A', 'a', 'AAA', 'generic', 'none', 't', 't');
             INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
             VALUES (7, 1, 'n1', 'default', 'failed', '2026-12-07T00:00:00Z', '2026-12-07T00:00:00Z');
             INSERT INTO project_processes (id, project_id, name, environments, spec, created_at, updated_at) VALUES
               ('uuid-1', 1, 'worker-legacy', '[\"development\"]', '{}', 't', 't'),
               ('uuid-2', 1, 'worker', '[\"development\"]', '{}', 't', 't'),
               ('uuid-3', 1, 'dup-old', '[\"development\"]', '{}', 't', 't'),
               ('uuid-4', 1, 'dup', '[\"development\"]', '{}', 't', 't');",
        )
        .unwrap()
        .unprepared()
        .await
        .unwrap();
        let make_copy = |pp_id: &str, name: &str| NewProcess {
            node: "n1".into(),
            instance_id: Some(7),
            project_process_id: Some(pp_id.into()),
            name: name.into(),
            runtime: "systemd".into(),
            spec: Map::new(),
            desired_state: "running".into(),
        };
        // Existing failed copy named "worker", plus a colliding creating copy named "worker".
        let failed = insert_process(&make_copy("uuid-1", "worker"), Utc::now())
            .await
            .unwrap();
        set_state(failed.id, "failed", None, None, Utc::now())
            .await
            .unwrap();
        let colliding = insert_process(&make_copy("uuid-2", "worker"), Utc::now())
            .await
            .unwrap();
        // Two duplicate creating project copies named "dup" on the same failed Instance.
        let dup_old = insert_process(&make_copy("uuid-3", "dup"), Utc::now())
            .await
            .unwrap();
        let dup_new = insert_process(&make_copy("uuid-4", "dup"), Utc::now())
            .await
            .unwrap();

        fail_unfinished(Utc::now()).await.unwrap();

        assert_eq!(
            get_process(failed.id).await.unwrap().unwrap().status,
            "failed"
        );
        assert!(get_process(colliding.id).await.unwrap().is_none());
        assert!(get_process(dup_old.id).await.unwrap().is_none());
        assert_eq!(
            get_process(dup_new.id).await.unwrap().unwrap().status,
            "failed"
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn dev_server_port_counts_only_active_running_processes() {
        with_instance().await;
        let now = Utc::now();
        let spec = serde_json::json!({
            "command": ["vp", "dev", "--host=0.0.0.0", "--port=5173", "--strictPort", "--base=/__orbit/vite/"],
            "preset": "vp-dev",
            "preset_version": 1,
        })
        .as_object()
        .unwrap()
        .clone();
        let p = insert_process(
            &NewProcess {
                node: "n1".into(),
                instance_id: Some(4),
                project_process_id: None,
                name: "vp-dev".into(),
                runtime: "systemd".into(),
                spec,
                desired_state: "running".into(),
            },
            now,
        )
        .await
        .unwrap();
        // Creating reservation must not publish vite_upstream.
        assert_eq!(dev_server_port(4).await.unwrap(), None);

        // Failed Process must not publish vite_upstream.
        set_state(p.id, "failed", Some("running"), None, now)
            .await
            .unwrap();
        assert_eq!(dev_server_port(4).await.unwrap(), None);

        // Active but stopped Process must not publish vite_upstream.
        set_state(p.id, "active", Some("stopped"), Some("inactive"), now)
            .await
            .unwrap();
        assert_eq!(dev_server_port(4).await.unwrap(), None);

        // Active and running Process publishes port 5173.
        set_state(p.id, "active", Some("running"), Some("active"), now)
            .await
            .unwrap();
        assert_eq!(
            dev_server_port(4).await.unwrap(),
            Some(crate::presets::CONTAINER_PORT)
        );
        // Excluding it hides it.
        assert_eq!(
            dev_server_port_excluding(4, Some(p.id)).await.unwrap(),
            None
        );
    }
}
