//! InstanceData for record-only registration of a host checkout with no Route.

use laravel::db::AnyTransaction;
use serde::Serialize;
use serde_json::{Value, value::RawValue};
use sha2::{Digest, Sha256};

#[derive(laravel::db::FromRow)]
struct AutoDeploySettings {
    enabled: bool,
    state: Option<String>,
    resumed: i64,
    gate: Option<String>,
}

#[derive(Serialize)]
struct AutoDeploy<'a> {
    enabled: bool,
    policy_owner: &'static str,
    gate: Option<&'a str>,
    warning: Option<&'static str>,
    result: Option<&'a str>,
    commit: Option<&'a str>,
    head: Option<&'a str>,
    since: Option<&'a str>,
    error_code: Option<&'a str>,
    message: Option<&'a str>,
    pause: Option<Pause<'a>>,
    resumed_after: i64,
    blocked: Vec<&'a str>,
    history_version: Option<String>,
    eligible: bool,
}

#[derive(Serialize)]
struct Pause<'a> {
    reason: &'a str,
    deployment_id: i64,
    commit: Option<&'a str>,
    paused_at: &'a str,
}

/// Atomically activate a checkout and capture its public 201 response and record event.
#[allow(
    dead_code,
    reason = "The public registration handler runs the record-only transaction"
)]
pub(super) async fn activate_record_only(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    node: i64,
    checkout: &str,
    registration: &str,
    facts: &super::registration_checkout::Facts<'_>,
) -> laravel::Result<Box<RawValue>> {
    super::registration_checkout::activate(tx, instance, node, checkout, registration, facts)
        .await?;
    let data = snapshot(tx, instance).await?;
    if crate::broadcast_stage::enabled() {
        stage_instance_updated(tx, &data).await?;
    }
    Ok(data)
}

async fn stage_instance_updated(
    tx: &mut AnyTransaction<'_>,
    data: &RawValue,
) -> laravel::Result<()> {
    tx.query("insert into rust_broadcast_outbox(event,channel,snapshot) values ('instance.updated','orbit',?)")
        .bind(crate::php_json::encode_ordered(&data)?)
        .statement()
        .await?;
    Ok(())
}

/// Read the response and broadcast snapshot from the same transaction that activates the Instance.
/// The synchronous path has no Route publication, so the Route fields are empty.
#[allow(
    dead_code,
    reason = "The public registration handler projects the activated checkout"
)]
pub(super) async fn snapshot(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
) -> laravel::Result<Box<RawValue>> {
    let auto_deploy = auto_deploy(tx, instance).await?;
    let data = tx.query(
        "select json_object(
            'id',i.id,'project_id',i.project_id,'node_id',i.node_id,
            'project',json_object('id',p.id,'name',p.name,'slug',p.slug,'type',p.type),
            'node',json_object('id',n.id,'name',n.name),
            'name',i.name,'source_layout',i.source_layout,'checkout_path',i.checkout_path,
            'production_user',i.production_user,'production_home',i.production_home,
            'root',i.root,'effective_root',coalesce(i.root,p.root),
            'selected_branch',i.branch,'deployment_branch',i.deployment_branch,
            'branch_override',i.branch_override,'starting_commit',i.starting_commit,
            'detached',json(iif(i.registration_detached,'true','false')),
            'status',i.status,'route',null,'domain',null,'url',null,
            'removal',json((
                select json_object('operation_id',r.id,'id',r.requested_instance_id,
                    'name',r.requested_name,'force',json(iif(r.force,'true','false')),
                    'status',r.status,'current_step',r.current_step,'total',r.total,
                    'completed',r.completed,'remaining',r.total-r.completed,
                    'failed_step',r.failed_step,'error_code',r.error_code)
                from (
                    select rm.*,(select count(*) from instance_removal_members
                        where instance_removal_id=rm.id and row_deleted_at is not null) as completed
                    from instance_removals rm
                    where exists(select 1 from instance_removal_members m where m.instance_removal_id=rm.id
                        and m.instance_id=i.id and m.row_deleted_at is null and m.abandoned_at is null)
                    order by rm.created_at desc limit 1
                ) r
            )),
            'transfer',json((
                select json_object('operation_id',t.id,'id',t.instance_id,
                    'source_node_id',t.source_node_id,'destination_node_id',t.destination_node_id,
                    'destination_name',t.destination_name,'destination_path',t.destination_path,
                    'destination_domain',t.destination_domain,
                    'sqlite_selected',json(iif(t.sqlite_source_path is not null,'true','false')),
                    'status',t.status,'current_step',t.current_step,
                    'cutover_completed',json(iif(t.cutover_at is not null,'true','false')),
                    'cleanup_completed',json(iif(t.completed_at is not null,'true','false')),
                    'failed_step',t.failed_step,'error_code',t.error_code,'recovery_evidence',json(t.recovery_evidence))
                from instance_transfers t where t.instance_id=i.id order by t.created_at desc limit 1
            )),
            'deploy_steps',json((
                select json_group_array(json_object('name',s.name,'phase',s.phase,'command',s.command,
                    'timeout_seconds',s.timeout_seconds,'required',json(iif(s.required,'true','false'))))
                from (select * from instance_deploy_steps where instance_id=i.id
                    order by (phase <> 'before_activation') * 1000 + position) s
            )),
            'vite_port',i.vite_port,'ssr_port',i.ssr_port,'seed_path',i.seed_path,
            'seed_commit',i.seed_commit,'routes',json('[]'),'shared_paths',json('[]'),
            'auto_deploy',json(?),'development_projection_route_id',null,
            'retained_git_path',i.retained_git_path,
            'retained_git_at',strftime('%Y-%m-%dT%H:%M:%S+00:00',i.retained_git_at),
            'attached_targets',json((
                select json_group_array(json_object(
                    'kind',iif(c.driver='redis','redis','database'),'id',c.id,'name',c.slug,
                    'driver',c.driver,'node',json(iif(dn.id is null,null,json_object('id',dn.id,'name',dn.name))),
                    'host',c.host,'port',c.port,'database',c.[database],'username',c.username,
                    'prefix',t.prefix,'shared',json(iif(t.shared,'true','false')),
                    'server',json(iif(ds.id is null,null,json_object('id',ds.id,'name',ds.slug)))))
                from (select * from database_connection_targets where instance_id=i.id
                    order by prefix <> 'DB',id) t
                join database_connections c on c.id=t.database_connection_id
                left join database_servers ds on ds.id=c.database_server_id
                left join nodes dn on dn.id=coalesce(ds.node_id,c.node_id)
            )),
            'fleet_ready_at',null,'fleet_failed_at',null,'fleet_error_code',null
        )
        from instances i join projects p on p.id=i.project_id join nodes n on n.id=i.node_id
        where i.id=? and i.status='active'
          and not exists(select 1 from route_targets t where t.instance_id=i.id)
          and not exists(select 1 from instance_runtimes r where r.instance_id=i.id)",
    )
    .bind(auto_deploy)
    .bind(instance)
    .scalar::<String>()
    .await?
    .ok_or_else(|| crate::engine::fail("instance.registration_projection_invalid"))?;
    Ok(RawValue::from_string(data)?)
}

async fn auto_deploy(tx: &mut AnyTransaction<'_>, instance: i64) -> laravel::Result<String> {
    let settings = tx.query(
        "select (i.name='default' and
            (select group_concat(role) from node_roles where node_id=i.node_id
             and role in ('app-dev','app-prod'))='app-dev') as enabled,
            i.auto_deploy_state as state,i.auto_deploy_resumed_after as resumed,p.merge_check as gate
         from instances i join projects p on p.id=i.project_id where i.id=?",
    ).bind(instance).select_one_as::<AutoDeploySettings>().await?
        .ok_or_else(|| crate::engine::fail("instance.registration_projection_invalid"))?;
    let state: Value = settings
        .state
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or(Value::Null);
    let history = if settings.enabled {
        let data = tx.query("select json_group_array(json_object(
            'id',d.id,'instance_id',d.instance_id,'kind',d.kind,'release',d.release,'branch',d.branch,
            'commit',d.[commit],'started_at',d.started_at,'finished_at',d.finished_at,
            'duration_seconds',d.duration_seconds,'status',d.status,'failed_step',d.failed_step,
            'error_code',d.error_code,'selected_release',d.selected_release,'triggered_by',d.triggered_by,
            'caller_node_id',d.caller_node_id))
            from (select * from instance_deployments where instance_id=? order by id) d")
            .bind(instance).scalar::<String>().await?.unwrap_or_else(|| "[]".into());
        Some(RawValue::from_string(data)?)
    } else {
        None
    };
    let history_rows: Vec<Value> = history
        .as_ref()
        .map(|raw| serde_json::from_str(raw.get()))
        .transpose()?
        .unwrap_or_default();
    let mut blocked: Vec<_> = if settings.enabled {
        state["blocked"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    } else {
        Vec::new()
    };
    let mut live = None;
    for row in &history_rows {
        let commit = row["commit"].as_str();
        if row["kind"] == "rollback"
            && let Some(previous) = live
            && Some(previous) != commit
        {
            blocked.push(previous);
        }
        if row["status"] == "succeeded" && commit.is_some() {
            live = commit;
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    blocked.retain(|commit| seen.insert(*commit));

    let show = |field: &str| settings.enabled.then(|| state[field].as_str()).flatten();
    let pause = &state["pause"];
    let pause = pause["reason"]
        .as_str()
        .zip(pause["deployment_id"].as_i64())
        .zip(pause["paused_at"].as_str())
        .filter(|((_, id), _)| settings.enabled && *id > settings.resumed)
        .map(|((reason, deployment_id), paused_at)| Pause {
            reason,
            deployment_id,
            paused_at,
            commit: pause["commit"].as_str(),
        });
    let history_version = history
        .as_ref()
        .map(|raw| crate::php_json::encode_ordered(raw).map(|php| hex::encode(Sha256::digest(php))))
        .transpose()?;
    Ok(serde_json::to_string(&AutoDeploy {
        enabled: settings.enabled,
        policy_owner: "swamp",
        gate: if settings.enabled {
            None
        } else {
            settings
                .gate
                .as_deref()
                .map(str::trim)
                .filter(|gate| !gate.is_empty())
        },
        warning: None,
        result: show("result"),
        commit: show("commit"),
        head: show("head"),
        since: show("since"),
        error_code: show("error_code"),
        message: show("message"),
        pause,
        resumed_after: settings.resumed,
        blocked,
        history_version,
        eligible: false,
    })?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity_http::gateway_db;

    #[tokio::test]
    async fn record_only_registration_projects_the_host_instance_and_live_relations()
    -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();

        application.scope(async || {
            let db = gateway_db()?;
            for sql in [
                "create table instances(id,project_id,node_id,name,source_layout,checkout_path,production_user,
                    production_home,root,branch,deployment_branch,branch_override,starting_commit,registration_detached,
                    status,vite_port,ssr_port,seed_path,seed_commit,retained_git_path,retained_git_at,
                    auto_deploy_state,auto_deploy_resumed_after,registration_request_id,
                    selected_php_version,source_is_laravel,registration_source_digest,
                    registration_common_repository_path,provisioning_step,registration_completed_at,
                    first_setup_pending,failed_step,error_code,updated_at)",
                "create table projects(id,name,slug,type,root,merge_check)",
                "create table nodes(id,name)",
                "create table node_roles(node_id,role)",
                "create table route_targets(instance_id)",
                "create table instance_runtimes(instance_id)",
                "create table rust_broadcast_outbox(event,channel,snapshot)",
                "create table instance_removals(id,requested_instance_id,requested_name,force,status,current_step,total,failed_step,error_code,created_at)",
                "create table instance_removal_members(instance_removal_id,instance_id,row_deleted_at,abandoned_at)",
                "create table instance_transfers(id,instance_id,source_node_id,destination_node_id,destination_name,destination_path,
                    destination_domain,sqlite_source_path,status,current_step,cutover_at,completed_at,failed_step,error_code,recovery_evidence,created_at)",
                "create table instance_deploy_steps(instance_id,name,phase,command,timeout_seconds,required,position)",
                "create table database_connection_targets(instance_id,database_connection_id,prefix,shared,id)",
                "create table database_connections(id,slug,driver,host,port,[database],username,database_server_id,node_id)",
                "create table database_servers(id,slug,node_id)",
                "create table instance_deployments(id,instance_id,kind,release,branch,[commit],started_at,finished_at,
                    duration_seconds,status,failed_step,error_code,selected_release,triggered_by,caller_node_id)",
                "insert into nodes values(2,'development')",
                "insert into node_roles values(2,'app-dev')",
                "insert into projects values(3,'Project','project','laravel-app','public','checks')",
                "insert into instances(id,project_id,node_id,name,source_layout,checkout_path,branch,starting_commit,
                    registration_detached,status,auto_deploy_resumed_after,registration_request_id)
                 values(4,3,2,'default','checkout','/apps/site','main','commit',0,'reserved',0,'registration')",
                "insert into instance_deploy_steps values(4,'later','after_activation','echo later',8,0,0)",
                "insert into instance_deploy_steps values(4,'first','before_activation','echo first',8,1,1)",
                "insert into database_servers values(8,'postgres',2)",
                "insert into database_connections values(9,'data','pgsql','host',5432,'db','db-user',8,null)",
                "insert into database_connection_targets values(4,9,'DB',1,10)",
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            let facts = super::super::registration_checkout::Facts {
                registered: true, branch: Some("main"), commit: "commit", detached: false,
                digest: None, common: "/apps/site/.git", default_branch: Some("main"),
                inferred_slug: "project".into(), php_version: Some("8.5"), laravel: true,
            };
            let data = activate_record_only(&mut tx, 4, 2, "/apps/site", "registration", &facts).await?;
            let result: Value = serde_json::from_str(data.get())?;
            assert_eq!(result["effective_root"], "public");
            assert_eq!(result["route"], Value::Null);
            assert_eq!(result["routes"], serde_json::json!([]));
            assert_eq!(result["deploy_steps"][0]["name"], "first");
            assert_eq!(result["deploy_steps"][1]["required"], false);
            assert_eq!(result["attached_targets"][0]["server"]["name"], "postgres");
            assert_eq!(result["attached_targets"][0]["node"]["name"], "development");
            assert_eq!(result["auto_deploy"]["enabled"], true);
            assert_eq!(result["auto_deploy"]["eligible"], false);
            assert_eq!(result["auto_deploy"]["history_version"], hex::encode(Sha256::digest(b"[]")));
            stage_instance_updated(&mut tx, &data).await?;
            let staged = tx.query("select snapshot from rust_broadcast_outbox where event='instance.updated'")
                .scalar::<String>().await?.unwrap();
            assert_eq!(serde_json::from_str::<Value>(&staged)?, result);
            tx.rollback().await?;
            assert_eq!(db.query("select count(*) from rust_broadcast_outbox").scalar::<i64>().await?, Some(0));
            assert_eq!(db.query("select status from instances where id=4").scalar::<String>().await?.as_deref(), Some("reserved"));
            Ok(())
        }).await
    }
}
