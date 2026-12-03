//! Capture the container identity and cleanup obligations of an owned task copy.

use laravel::db::AnyTransaction;
use serde::Serialize;
use serde_json::{Value, json};

use super::instance_admission::CopyOwner;
use crate::families::instance::{alias_intents::withdrawal, native_destroy};

#[derive(Debug, Serialize)]
pub struct ContainerRemoval {
    #[serde(skip)]
    pub instance_id: i64,
    #[serde(skip)]
    pub node: i64,
    #[serde(flatten)]
    identity: Value,
}

pub struct RuntimeRemoval {
    pub runtime: Value,
    pub native_processes: Vec<Value>,
    pub teardown: Value,
}

#[derive(PartialEq, Serialize)]
pub struct DatabaseRemoval {
    pub connection_ids: Vec<i64>,
    pub servers: Vec<Value>,
    pub sqlite: Vec<Value>,
}

impl DatabaseRemoval {
    /// Run before teardown and outside the writer transaction. The admission
    /// transaction must recapture and compare this snapshot before recording it.
    pub async fn check_replication_slots(
        &self,
    ) -> laravel::Result<Option<crate::activity_http::Answer>> {
        super::super::database::removal_slots::preflight(&self.servers).await
    }
}

/// Run after workspace and removal policy checks while the caller owns the
/// Task execution lock. Database refusal precedes every Schedule effect.
pub async fn prepare_teardown(
    container: &ContainerRemoval,
) -> laravel::Result<Result<DatabaseRemoval, crate::activity_http::Answer>> {
    let mut tx = crate::activity_http::gateway_db()?.begin().await?;
    let databases = capture_databases(&mut tx, container).await?;
    tx.commit().await?;
    if let Some(refusal) = databases.check_replication_slots().await? {
        return Ok(Err(refusal));
    }
    if let Some(refusal) = super::task_copy_schedules::cleanup(container.instance_id).await? {
        return Ok(Err(refusal));
    }
    Ok(Ok(databases))
}

/// Store the credential-free snapshot in the protected intent format consumed
/// by the native workflow. Called by the credential worker after preflight.
pub async fn record_databases(
    tx: &mut AnyTransaction<'_>,
    container: &ContainerRemoval,
    snapshot: &DatabaseRemoval,
) -> laravel::Result<Value> {
    if capture_databases(tx, container).await? != *snapshot {
        return Err(laravel::abort_with(409, "database.removal_conflict"));
    }
    let payload = json!({
        "commands": [], "projection": [],
        "admission": {"kind":"instance.destroy","input":snapshot},
    });
    let sealed = laravel::crypt::encrypt_string(&payload.to_string())
        .map_err(|_| std::io::Error::other("database intent encryption failed"))?;
    let now = crate::engine::now();
    let intent = tx
        .query(
            "insert into database_execution_intents
                (target_type,target_id,node_id,payload,created_at,updated_at)
                values ('instance',?,?,?,?,?) returning id",
        )
        .bind(container.instance_id)
        .bind(container.node)
        .bind(sealed)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no database intent id"))?;
    Ok(json!({
        "owner_instance_id":container.instance_id, "intent_id":intent,
        "connection_ids":snapshot.connection_ids,"servers":snapshot.servers,"sqlite":snapshot.sqlite,
    }))
}

pub(super) struct RouteWithdrawal {
    pub capture: withdrawal::Capture,
    pub execution_secrets: Value,
    pub publication_nodes: Vec<i64>,
}

/// Retry with the admitted removal inventory and database intent. A retry of
/// the same copy must use the original database scope even after some effects
/// have already succeeded.
pub(super) async fn retained_intent(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    node: i64,
    project: i64,
) -> laravel::Result<Option<Value>> {
    let active = tx
        .query("select status from instances where id=? and node_id=? and project_id=?")
        .bind(instance)
        .bind(node)
        .bind(project)
        .scalar::<String>()
        .await?;
    let conflict = || laravel::abort_with(409, "instance.removal_conflict");
    match active.as_deref() {
        Some("removing") => {}
        Some(_) => return Ok(None),
        None => return Err(conflict()),
    }
    let (saved, withdrawn) = tx
        .query(
            "select r.native_intent, r.route_withdrawn_at from instance_removals r
            join instance_removal_members m on m.instance_removal_id=r.id
            where r.requested_instance_id=? and m.instance_id=? and m.node_id=? and m.project_id=?
              and m.row_deleted_at is null and r.kind='destroy' and r.force=1 and r.total=1
              and r.status in ('removing','failed') order by r.created_at desc limit 1",
        )
        .bind(instance)
        .bind(instance)
        .bind(node)
        .bind(project)
        .select_one_as::<(String, Option<String>)>()
        .await?
        .ok_or_else(conflict)?;
    let mut saved: serde_json::Map<String, Value> =
        serde_json::from_str(&saved).map_err(|_| conflict())?;
    // A Task removal never arms a Conn create/completion predecessor.
    saved.remove("after_operation_id");
    if withdrawn.is_some() {
        saved.insert("route_withdrawn".into(), json!(true));
    }
    let mut saved = Value::Object(saved);
    saved["run_budget_seconds"] = json!(native_destroy::container_budget(&saved)?);
    Ok(Some(saved))
}

/// Assemble the native worker input from the qualified copy and the captured
/// Route withdrawal, with the protected database intent in the same transaction.
#[allow(
    dead_code,
    reason = "The lifecycle admission supplies the captured Route withdrawal"
)]
pub(super) async fn record_intent(
    tx: &mut AnyTransaction<'_>,
    container: &ContainerRemoval,
    mut envelope: Value,
    ssh_execution: Value,
    route: RouteWithdrawal,
    databases: &DatabaseRemoval,
) -> laravel::Result<Value> {
    if envelope["instance_id"] != container.instance_id || envelope["node_id"] != container.node {
        return Err(laravel::abort_with(409, "instance.removal_conflict"));
    }
    let project = envelope["project_id"]
        .as_i64()
        .ok_or_else(|| laravel::abort_with(409, "instance.removal_conflict"))?;
    if let Some(retained) =
        retained_intent(tx, container.instance_id, container.node, project).await?
    {
        return Ok(retained);
    }
    let runtime = capture_runtime(tx, container).await?;
    let mut capture = tx.begin().await?;
    let database = record_databases(&mut capture, container, databases).await?;
    envelope["container_destroy"] = serde_json::to_value(container)?;
    let intent = native_destroy::intent(
        envelope,
        native_destroy::Captured {
            ssh_execution,
            runtime: runtime.runtime,
            native_processes: runtime.native_processes,
            teardown: runtime.teardown,
            route_mutations: withdrawal::assemble(route.capture)?,
            execution_secrets: route.execution_secrets,
            publication_nodes: route.publication_nodes,
            database,
        },
    )?;
    capture.commit().await?;
    Ok(intent)
}

/// Read the owned database inventory and its credential-free removal inputs.
pub async fn capture_databases(
    tx: &mut AnyTransaction<'_>,
    container: &ContainerRemoval,
) -> laravel::Result<DatabaseRemoval> {
    #[derive(laravel::db::FromRow)]
    struct Connection {
        id: i64,
        node_id: Option<i64>,
        database_server_id: Option<i64>,
        driver: String,
        path: Option<String>,
        checkout_path: Option<String>,
        attached_elsewhere: bool,
    }

    let connections = tx
        .query(
            "select c.id, c.node_id, c.database_server_id, c.driver, c.path, i.checkout_path,
                    exists(select 1 from database_connection_targets t where t.database_connection_id=c.id
                        and t.instance_id<>i.id) as attached_elsewhere
             from database_connections c join instances i on i.id=c.owner_instance_id
             where i.id=? and i.node_id=? order by c.id limit 1001",
        )
        .bind(container.instance_id)
        .bind(container.node)
        .select_as::<Connection>()
        .await?;
    let conflict = || laravel::abort_with(409, "database.removal_conflict");
    if connections.len() > 1000 {
        return Err(conflict());
    }
    let mut result = DatabaseRemoval {
        connection_ids: Vec::with_capacity(connections.len()),
        servers: Vec::new(),
        sqlite: Vec::new(),
    };
    let mut managed = Vec::new();
    for connection in connections {
        if connection.attached_elsewhere {
            return Err(laravel::abort_with(409, "database.connection_attached"));
        }
        result.connection_ids.push(connection.id);
        if connection.database_server_id.is_some() {
            managed.push(connection.id);
        } else if connection.driver == "sqlite" {
            let checkout = connection.checkout_path.as_deref().ok_or_else(conflict)?;
            let path = connection.path.as_deref().ok_or_else(conflict)?;
            if connection.node_id != Some(container.node) || !sqlite_inside_checkout(path, checkout)
            {
                return Err(conflict());
            }
            result.sqlite.push(json!({
                "connection_id":connection.id, "node_id":container.node, "checkout":checkout, "path":path,
            }));
        }
    }
    result.servers =
        super::super::database::owned_drop::capture(tx, container.instance_id, &managed).await?;
    Ok(result)
}

fn sqlite_inside_checkout(path: &str, checkout: &str) -> bool {
    !checkout.is_empty()
        && path
            .strip_prefix(checkout)
            .is_some_and(|suffix| suffix.starts_with('/'))
        && !path.bytes().any(|byte| byte.is_ascii_control())
        && !path.contains("//")
        && !path.split('/').any(|part| matches!(part, "." | ".."))
}

/// Capture the runtime entries consumed by native container removal. The
/// container owns process teardown and never runs checkout teardown commands.
pub async fn capture_runtime(
    tx: &mut AnyTransaction<'_>,
    container: &ContainerRemoval,
) -> laravel::Result<RuntimeRemoval> {
    let node = tx
        .query(
            "select n.user, n.platform, n.wireguard_ip, i.checkout_path
             from instances i join nodes n on i.node_id=n.id
             where i.id=? and n.id=? and n.status='active'",
        )
        .bind(container.instance_id)
        .bind(container.node)
        .select_one_as::<(String, String, Option<String>, Option<String>)>()
        .await?
        .ok_or_else(|| laravel::abort_with(409, "route.withdrawal_node_unavailable"))?;
    let (user, platform, address, checkout) = node;
    let mut name = user.bytes();
    if user == "root"
        || user.len() > 32
        || !name
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == b'_')
        || !name.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
    {
        return Err(laravel::abort_with(409, "instance.destroy_unsupported"));
    }

    let processes = tx
        .query(
            r"select id, name from processes where owner_type in ('instance','App\Models\Instance') and owner_id=? order by id",
        )
        .bind(container.instance_id)
        .select_as::<(i64, String)>()
        .await?;
    let mut schedules = Vec::new();
    for (id, host, trigger) in tx
        .query(r"select id, host_node_id, trigger from schedules where target_type in ('instance','App\Models\Instance') and target_id=? order by id")
        .bind(container.instance_id)
        .select_as::<(String, i64, String)>()
        .await?
    {
        if platform != "linux" {
            return Err(laravel::abort_with(422, "schedule.platform_unsupported"));
        }
        let group = if trigger == "container" { "www-data" } else { &user };
        if host != container.node
            || address.as_deref().is_none_or(str::is_empty)
            || !matches!(group, "orbit" | "agent" | "www-data")
        {
            return Err(laravel::abort_with(409, "schedule.target_unavailable"));
        }
        schedules.push(json!({"id":id, "group":group, "cascade":true}));
    }
    Ok(RuntimeRemoval {
        runtime: json!({
            "processes": processes.iter().map(|(id, name)| json!({"process_id":id,"runtime":"container","name":name})).collect::<Vec<_>>(),
            "schedules": schedules,
        }),
        native_processes: processes
            .into_iter()
            .map(|(id, name)| json!({"process_id":id,"runtime":"container","name":name}))
            .collect(),
        teardown: json!([{"instance_id":container.instance_id, "checkout":checkout, "user":user, "steps":[]}]),
    })
}

/// Capture the persisted container fields in the admission transaction.
/// The caller still owns the workspace, publication and teardown checks.
pub async fn capture(
    tx: &mut AnyTransaction<'_>,
    owner: CopyOwner,
    instance: i64,
) -> laravel::Result<Option<ContainerRemoval>> {
    let node = tx
        .query(
            "select i.node_id from instances i
             join instance_runtimes r on r.instance_id=i.id and r.node_id=i.node_id
             join tasks t on i.task_workspace_owner_id=t.id and t.taskable_id=i.id and t.project_id=i.project_id
             where i.id=? and i.project_id=? and t.id=? and t.parent_id is null
                and t.taskable_type='instance' and i.name!='default' and r.clone_source_instance_id is not null",
        )
        .bind(instance)
        .bind(owner.project)
        .bind(owner.task)
        .scalar::<i64>()
        .await?;
    let Some(node) = node else {
        return Ok(None);
    };
    let identity =
        super::super::instance::alias_intents::destruction::container(tx, instance).await?;
    Ok(identity.map(|identity| ContainerRemoval {
        instance_id: instance,
        node,
        identity,
    }))
}
