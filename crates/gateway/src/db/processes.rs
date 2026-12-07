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
    /// The Project process this Process was installed from.
    pub project_process_id: Option<String>,
    pub name: String,
    pub runtime: String,
    pub spec: Map<String, Value>,
    /// `running` or `stopped`: what Orbit intends.
    pub desired_state: String,
    /// `creating`, `active` or `failed`: where the record is in its life.
    pub status: String,
    /// What the agent last reported for the unit, such as `active` or `failed`.
    pub runtime_status: Option<String>,
    /// Existing container or systemd unit name for an adopted Process; `None` for Omega-created Processes.
    pub runtime_unit: Option<String>,
    /// True when the Process was adopted in place without restarting it.
    pub adopted: bool,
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
        name: r.try_get(4)?,
        runtime: r.try_get(5)?,
        spec: secret_map(r, 6)?,
        desired_state: r.try_get(7)?,
        status: r.try_get(8)?,
        runtime_status: r.try_get(9)?,
        runtime_unit: r.try_get(10)?,
        adopted: r.try_get(11)?,
        created_at: time(r, 12)?,
        updated_at: time(r, 13)?,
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
    sql("SELECT id, node, instance_id, project_process_id, name, runtime, spec, desired_state, status, runtime_status, runtime_unit, adopted, created_at, updated_at FROM processes WHERE id = ?1")?.bind(id).select_one().await?.as_ref().map(row).transpose()
}

/// The owner's Process named `name`.
pub async fn find_by_name(owner: &Owner, name: &str) -> Result<Option<Process>> {
    let (node, instance) = owner_params(owner);
    sql("SELECT id, node, instance_id, project_process_id, name, runtime, spec, desired_state, status, runtime_status, runtime_unit, adopted, created_at, updated_at FROM processes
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

    sql("SELECT id, node, instance_id, project_process_id, name, runtime, spec, desired_state, status, runtime_status, runtime_unit, adopted, created_at, updated_at FROM processes
         WHERE ((?2 IS NULL AND instance_id IS NULL AND node = ?1)
                OR (?2 IS NOT NULL AND instance_id = ?2))
           AND (?3 IS NULL OR id > ?3)
         ORDER BY id LIMIT ?4")?.bind(node).bind(instance).bind(after).bind(limit as i64).select().await?.iter().map(row).collect()
}

/// Every Process in id order, on one node when given, whatever owns it.
pub async fn list_all(
    node: Option<&str>,
    after: Option<i64>,
    limit: usize,
) -> Result<Vec<Process>> {
    sql("SELECT id, node, instance_id, project_process_id, name, runtime, spec, desired_state, status, runtime_status, runtime_unit, adopted, created_at, updated_at FROM processes
         WHERE (?1 IS NULL OR node = ?1) AND (?2 IS NULL OR id > ?2)
         ORDER BY id LIMIT ?3")?.bind(node).bind(after).bind(limit as i64).select().await?.iter().map(row).collect()
}

/// Records a new Process as `creating`.
pub async fn insert_process(p: &NewProcess, now: DateTime<Utc>) -> Result<Process> {
    let id = sql(
        "INSERT INTO processes (node, instance_id, project_process_id, name, runtime, spec,
             desired_state, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'creating', ?8, ?8) RETURNING id",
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

/// Replaces the Process's spec, as a deploy does when its Project process changed. Encrypted like on insert.
pub async fn set_spec(id: i64, spec: &Map<String, Value>, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE processes SET spec = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(&encrypt(Value::Object(spec.clone())).await?)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

pub async fn delete_process(id: i64) -> Result<()> {
    sql("DELETE FROM processes WHERE id = ?1")?
        .bind(id)
        .update()
        .await?;
    Ok(())
}

/// After a Gateway restart: a Process whose create was cut off is `failed`.
pub async fn fail_unfinished(now: DateTime<Utc>) -> Result<()> {
    // A Process whose process.create resumed stays as it is: its job finishes it.
    sql("UPDATE processes SET status = 'failed', updated_at = ?1 WHERE status = 'creating'
         AND NOT EXISTS (SELECT 1 FROM operations WHERE status = 'running' AND kind = 'process.create'
                         AND json_extract(params, '$.process') = processes.id)")?
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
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

pub struct AdoptedProcess<'a> {
    pub node: &'a str,
    pub name: &'a str,
    pub runtime: &'a str,
    pub runtime_unit: &'a str,
    pub spec: &'a Map<String, Value>,
    pub desired_state: &'a str,
    pub runtime_status: Option<&'a str>,
}

/// Records or keeps an adopted node Process without restarting it. Returns `(process, changed)`.
pub async fn upsert_adopted_process(
    p: &AdoptedProcess<'_>,
    now: DateTime<Utc>,
) -> Result<(Process, bool)> {
    if let Some(existing) = find_by_name(&Owner::Node(p.node.to_owned()), p.name).await? {
        let same = existing.adopted
            && existing.runtime == p.runtime
            && existing.runtime_unit.as_deref() == Some(p.runtime_unit)
            && existing.spec == *p.spec
            && existing.desired_state == p.desired_state
            && existing.status == "active";
        if same {
            return Ok((existing, false));
        }
        sql("UPDATE processes
             SET runtime = ?2, runtime_unit = ?3, spec = ?4, desired_state = ?5,
                 status = 'active', runtime_status = COALESCE(?6, runtime_status),
                 adopted = 1, updated_at = ?7
             WHERE id = ?1")?
        .bind(existing.id)
        .bind(p.runtime)
        .bind(p.runtime_unit)
        .bind(&encrypt(Value::Object(p.spec.clone())).await?)
        .bind(p.desired_state)
        .bind(p.runtime_status)
        .bind(ts(now))
        .update()
        .await?;
        let updated = get_process(existing.id).await?.expect("updated process");
        return Ok((updated, true));
    }
    let id = sql("INSERT INTO processes
             (node, instance_id, project_process_id, name, runtime, spec, desired_state,
              status, runtime_status, runtime_unit, adopted, created_at, updated_at)
         VALUES (?1, NULL, NULL, ?2, ?3, ?4, ?5, 'active', ?6, ?7, 1, ?8, ?8)
         RETURNING id")?
    .bind(p.node)
    .bind(p.name)
    .bind(p.runtime)
    .bind(&encrypt(Value::Object(p.spec.clone())).await?)
    .bind(p.desired_state)
    .bind(p.runtime_status)
    .bind(p.runtime_unit)
    .bind(ts(now))
    .insert_returning_id()
    .await?
    .ok_or_else(|| laravel::Error::msg("insert returned no id"))?;
    Ok((get_process(id).await?.expect("inserted process"), true))
}

/// Every adopted Process on `node`, ordered by id.
pub async fn list_adopted_on_node(node: &str) -> Result<Vec<Process>> {
    sql("SELECT id, node, instance_id, project_process_id, name, runtime, spec, desired_state, status, runtime_status, runtime_unit, adopted, created_at, updated_at FROM processes WHERE node = ?1 AND instance_id IS NULL AND adopted = 1 ORDER BY id")?
        .bind(node)
        .select()
        .await?
        .iter()
        .map(row)
        .collect()
}

/// Forgets every adopted Process record on `node` without touching live runtimes.
pub async fn delete_adopted_on_node(node: &str) -> Result<u64> {
    sql("DELETE FROM processes WHERE node = ?1 AND instance_id IS NULL AND adopted = 1")?
        .bind(node)
        .delete()
        .await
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
        // Removing the node removes its Process records.
        crate::db::delete_node("n1").await.unwrap();
        assert!(get_process(p.id).await.unwrap().is_none());
    }
}
