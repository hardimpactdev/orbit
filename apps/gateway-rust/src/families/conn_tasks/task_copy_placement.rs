//! Task copy qualification before host reads, repeated under the admission writer.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::json;

use super::instance_admission::{CopyOwner, Reservation};
use crate::activity_http::{Answer, error};

#[derive(laravel::db::FromRow)]
struct Group {
    project: i64,
    status: String,
    instance: Option<i64>,
    nested: bool,
    default_node: Option<i64>,
    default_container: bool,
    owns_copy: bool,
}

pub struct QualifiedCopy<'a> {
    pub owner: CopyOwner,
    pub reservation: Reservation<'a>,
    pub default_node: Option<i64>,
}

/// PHP TaskProvisionIntent checks placement first, then eligibility, before
/// the caller checks Node capacity or reads the host.
pub async fn qualify<'a>(
    tx: &mut AnyTransaction<'_>,
    group_id: i64,
    key: Option<&'a str>,
) -> laravel::Result<Result<QualifiedCopy<'a>, Answer>> {
    let Some(group) = tx
        .query(
            "select t.project_id as project,t.status,t.taskable_id as instance,p.nested_fleet as nested,
                d.node_id as default_node,
                exists(select 1 from instance_runtimes r where r.instance_id=d.id) as default_container,
                (t.taskable_type is 'instance' and exists(select 1 from instances i
                    where i.id=t.taskable_id and i.task_workspace_owner_id=t.id)) as owns_copy
             from tasks t join projects p on p.id=t.project_id
             left join instances d on d.project_id=p.id and d.name='default'
             where t.id=? and t.parent_id is null",
        )
        .bind(group_id)
        .select_one_as::<Group>()
        .await?
    else {
        return Ok(Err(error(StatusCode::NOT_FOUND, "http.404", "Resource not found.", json!([]))));
    };

    if !group.nested && !group.default_container {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "tasks.vm_runtime_removed",
            "Task VMs are removed. A task runs only in a copy of its Project's default Instance, and that default must be a container. Move a checkout default into a container with instance:migrate, or create a container default with instance:create; then start the task and work in its copy with task:turn, task:check and task:publish.",
            json!([]),
        )));
    }
    let conflict = |code, message, details| error(StatusCode::CONFLICT, code, message, details);
    if matches!(group.status.as_str(), "completed" | "failed" | "cancelled") {
        return Ok(Err(conflict(
            "tasks.group_closed",
            "This task group has ended.",
            json!([]),
        )));
    }
    if group.status == "backlog" {
        return Ok(Err(conflict(
            "tasks.not_todo",
            "Provision requires a todo task group.",
            json!([]),
        )));
    }
    if group.status == "todo" && group.owns_copy {
        return Ok(Err(conflict(
            "tasks.copy_removing",
            "The copy of a failed create is still bound to this task. Orbit removes it, unless it holds work: then the task asks for assistance. Start the task again once the copy is gone.",
            json!({"instance_id":group.instance}),
        )));
    }

    let claim = tx
        .query("select task_id,status from task_drive_claims where idempotency_key=? order by id desc limit 1")
        .bind(key)
        .select_one_as::<(i64, String)>()
        .await?;
    let reservation = match (claim, key, group.status.as_str(), group.instance) {
        (Some((task, status)), Some(key), "running", None)
            if task == group_id && status == "claimed" =>
        {
            Reservation::Claimed { key }
        }
        (None, _, "todo", None) => Reservation::Todo,
        _ => {
            return Ok(Err(conflict(
                "tasks.already_claimed",
                "This task group already has a workspace reservation.",
                json!([]),
            )));
        }
    };
    Ok(Ok(QualifiedCopy {
        owner: CopyOwner {
            task: group_id,
            project: group.project,
        },
        reservation,
        default_node: group.default_node,
    }))
}

/// Count a group once, including a terminal turn whose native run still has
/// the bound workspace. A terminal turn on an unbound group holds no Node.
pub async fn in_motion(
    tx: &mut AnyTransaction<'_>,
    node: i64,
    exclude: Option<i64>,
) -> laravel::Result<i64> {
    tx.query(
        "with on_node as (
             select t.id,t.status,exists(select 1 from instances i
               where i.id=t.taskable_id and t.taskable_type='instance' and i.node_id=?) as bound
             from tasks t where t.parent_id is null and t.id is not ?
               and ((t.taskable_type='instance' and exists(select 1 from instances i
                     where i.id=t.taskable_id and i.node_id=?))
                 or (t.taskable_id is null and exists(select 1 from instances d
                     where d.project_id=t.project_id and d.node_id=? and d.name='default')))
         ), turns as (
             select o.id,o.target_id,o.status,o.state,o.result from operations o join on_node t on t.id=o.target_id
             where o.kind='tasks.copy_turn' and o.target_type='task_group'
         )
         select count(*) from on_node t where t.status in ('reserved','running','reviewing')
             or exists(select 1 from turns o where o.target_id=t.id and o.status not in ('succeeded','failed','cancelled','interrupted'))
             or (t.bound and exists(select 1 from turns o where o.target_id=t.id
                 and o.status in ('succeeded','failed','cancelled','interrupted')
                 and json_extract(o.state,'$.swamp_run_id') is not null
                 and json_type(o.result,'$.ended') is not 'true'
                 and not exists(select 1 from turns settled join json_each(settled.result,'$.settled') s
                    where settled.target_id=t.id and settled.status in ('succeeded','failed','cancelled','interrupted')
                      and s.type='integer' and s.value=o.id)))",
    )
    .bind(node).bind(exclude).bind(node).bind(node)
    .scalar::<i64>().await
    .map(Option::unwrap_or_default)
}

pub async fn check_room(
    tx: &mut AnyTransaction<'_>,
    node: i64,
    default_limit: i64,
) -> laravel::Result<Option<Answer>> {
    let Some((name, configured)) = tx
        .query("select name,tasks_max from nodes where id=?")
        .bind(node)
        .select_one_as::<(String, Option<i64>)>()
        .await?
    else {
        return Ok(None);
    };
    let limit = configured
        .unwrap_or(if name == "beast" { 12 } else { default_limit })
        .max(0);
    let used = in_motion(tx, node, None).await?;
    Ok((used >= limit).then(|| {
        error(
            StatusCode::CONFLICT,
            "tasks.node_full",
            &format!("Node [{name}] is at capacity ({used}/{limit} tasks in motion)."),
            json!({"node_id":node,"node":name,"in_motion":used,"limit":limit,"retryable":true}),
        )
    }))
}

pub async fn live_nested_copies(tx: &mut AnyTransaction<'_>, node: i64) -> laravel::Result<i64> {
    tx.query(
        "select count(*) from instances i where i.node_id=? and i.task_workspace_owner_id is not null
            and exists(select 1 from instance_runtimes r where r.instance_id=i.id and r.incus_project='orbit-instances-nested')",
    ).bind(node).scalar::<i64>().await.map(Option::unwrap_or_default)
}
