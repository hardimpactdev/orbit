//! Capture the container identity and cleanup obligations of an owned task copy.

use laravel::db::AnyTransaction;
use serde::Serialize;

use super::instance_admission::CopyOwner;

#[derive(laravel::db::FromRow)]
struct Runtime {
    instance_id: i64,
    node: i64,
    project: String,
    name: String,
    source: i64,
    inner_volume: Option<String>,
    ci_hold: bool,
}

#[derive(Debug, Serialize)]
pub struct ContainerRemoval {
    pub instance_id: i64,
    #[serde(skip)]
    pub node: i64,
    pub project: String,
    pub name: String,
    pub acl: String,
    pub pool: &'static str,
    pub clone_source_instance_id: i64,
    pub mirror: String,
    pub firewall_prefix: String,
    pub asleep_marker: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inner_volume: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ci_hold: Option<bool>,
}

/// Capture the persisted container fields in the admission transaction.
/// The caller still owns the workspace, publication and teardown checks.
pub async fn capture(
    tx: &mut AnyTransaction<'_>,
    owner: CopyOwner,
    instance: i64,
) -> laravel::Result<Option<ContainerRemoval>> {
    let runtime = tx
        .query(
            "select i.id as instance_id,i.node_id as node,r.incus_project as project,r.container_name as name,
                    r.clone_source_instance_id as source,r.inner_volume,
                    (r.incus_project='orbit-instances-nested' and
                        (exists(select 1 from proof_warm_copies w where w.task_id=t.id) or
                         exists(select 1 from operations o where o.kind='proof.command' and o.target_type='task_group'
                            and o.target_id=t.id))) as ci_hold
             from instances i join instance_runtimes r on r.instance_id=i.id and r.node_id=i.node_id
             join tasks t on i.task_workspace_owner_id=t.id and t.taskable_id=i.id and t.project_id=i.project_id
             where i.id=? and i.project_id=? and t.id=? and t.parent_id is null
                and t.taskable_type='instance' and i.name!='default' and r.clone_source_instance_id is not null",
        )
        .bind(instance)
        .bind(owner.project)
        .bind(owner.task)
        .select_one_as::<Runtime>()
        .await?;
    Ok(runtime.map(|runtime| ContainerRemoval {
        instance_id: runtime.instance_id,
        node: runtime.node,
        project: runtime.project,
        acl: runtime.name.clone(),
        name: runtime.name,
        pool: "orbit-instances",
        clone_source_instance_id: runtime.source,
        mirror: format!("/var/lib/orbit/instance-repositories/{instance}.git"),
        firewall_prefix: format!("orbit:instance-{instance}-"),
        asleep_marker: format!("/data/caddy/orbit/hibernation/app-instance-{instance}.asleep"),
        inner_volume: runtime.inner_volume,
        ci_hold: runtime.ci_hold.then_some(true),
    }))
}
