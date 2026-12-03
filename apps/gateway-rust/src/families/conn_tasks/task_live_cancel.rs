//! Prepare an owned task copy for its existing native Instance destroy workflow.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::{
    activity_http::{Answer, error, gateway_db},
    firewall_swamp,
    route_publication::{
        catalog::Config,
        catalog_routes,
        certificates::{CertificateNode, route_scope},
        dns,
    },
};

use super::{
    instance_admission::CopyOwner,
    task_copy_cancel::{self, Cancellation, CopyCancellation},
    task_copy_removal::{self, ContainerRemoval, DatabaseRemoval, RouteWithdrawal},
};
use crate::families::instance::alias_intents::withdrawal::{self, Capture};

pub(super) struct LiveCancel {
    pub owner: CopyOwner,
    pub container: ContainerRemoval,
    pub workspace: Value,
}

impl LiveCancel {
    pub async fn read(group: i64, project: i64, instance: i64) -> laravel::Result<Option<Self>> {
        let owner = CopyOwner {
            task: group,
            project,
        };
        let mut tx = gateway_db()?.begin().await?;
        let Some(container) = task_copy_removal::capture(&mut tx, owner, instance).await? else {
            return Ok(None);
        };
        tx.commit().await?;
        let workspace = task_copy_cancel::workspace(group, instance).await?;
        Ok(Some(Self {
            owner,
            container,
            workspace,
        }))
    }

    pub async fn preflight(&self, discard: bool) -> laravel::Result<Option<Answer>> {
        let mut tx = gateway_db()?.begin().await?;
        let refusal = occupied(&mut tx, self.container.instance_id).await?;
        Ok(refusal.or_else(|| task_copy_cancel::refuse_discard(&self.workspace, discard)))
    }

    pub async fn prepare(
        &self,
        caller: i64,
        request: &str,
    ) -> laravel::Result<Result<Prepared, Answer>> {
        let mut tx = gateway_db()?.begin().await?;
        if let Some(refusal) = occupied(&mut tx, self.container.instance_id).await? {
            return Ok(Err(refusal));
        }
        let retained = match task_copy_removal::retained_intent(
            &mut tx,
            self.container.instance_id,
            self.container.node,
            self.owner.project,
        )
        .await
        {
            Ok(retained) => retained,
            Err(err) => return Ok(Err(abort_answer(err)?)),
        };
        if let Some(intent) = retained {
            return Ok(Ok(Prepared::Retained(intent)));
        }
        let (envelope, routes) = match envelope(&mut tx, &self.container).await? {
            Ok(envelope) => envelope,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let ssh = match firewall_swamp::ssh_input(&mut tx, self.container.node).await? {
            Ok(ssh) => ssh,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let withdrawal = match route_withdrawal(&mut tx, &routes, caller, request).await {
            Ok(Ok(withdrawal)) => withdrawal,
            Ok(Err(refusal)) => return Ok(Err(refusal)),
            Err(err) => return Ok(Err(abort_answer(err)?)),
        };
        tx.commit().await?;
        let databases = match task_copy_removal::prepare_teardown(&self.container).await {
            Ok(Ok(databases)) => databases,
            Ok(Err(refusal)) => return Ok(Err(refusal)),
            Err(err) => return Ok(Err(abort_answer(err)?)),
        };
        Ok(Ok(Prepared::Fresh(Box::new(Fresh {
            envelope,
            ssh,
            withdrawal,
            databases,
        }))))
    }

    pub async fn record(
        &self,
        tx: &mut AnyTransaction<'_>,
        prepared: Prepared,
        cancel: CopyCancellation<'_>,
    ) -> laravel::Result<Result<Cancellation, Answer>> {
        let mut tx = tx.begin().await?;
        if let Some(refusal) = occupied(&mut tx, self.container.instance_id).await? {
            tx.rollback().await?;
            return Ok(Err(refusal));
        }
        let intent = match prepared {
            Prepared::Retained(intent) => intent,
            Prepared::Fresh(fresh) => {
                let Fresh {
                    envelope,
                    ssh,
                    withdrawal,
                    databases,
                } = *fresh;
                match task_copy_removal::record_intent(
                    &mut tx,
                    &self.container,
                    envelope,
                    ssh,
                    withdrawal,
                    &databases,
                )
                .await
                {
                    Ok(intent) => intent,
                    Err(err) => {
                        tx.rollback().await?;
                        return Ok(Err(abort_answer(err)?));
                    }
                }
            }
        };
        let result = match cancel.record_native(&mut tx, &intent).await {
            Ok(result) => result,
            Err(err) => {
                tx.rollback().await?;
                return Ok(Err(abort_answer(err)?));
            }
        };
        if matches!(result, Cancellation::Admitted { .. }) {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok(Ok(result))
    }

    pub async fn record_standalone_destroy(
        &self,
        tx: &mut AnyTransaction<'_>,
        prepared: Prepared,
        caller: &str,
        request_id: Option<&str>,
    ) -> laravel::Result<Result<i64, Answer>> {
        let mut tx = tx.begin().await?;
        if let Some(refusal) = occupied(&mut tx, self.container.instance_id).await? {
            tx.rollback().await?;
            return Ok(Err(refusal));
        }
        let intent = match prepared {
            Prepared::Retained(intent) => intent,
            Prepared::Fresh(fresh) => {
                let Fresh {
                    envelope,
                    ssh,
                    withdrawal,
                    databases,
                } = *fresh;
                match task_copy_removal::record_intent(
                    &mut tx,
                    &self.container,
                    envelope,
                    ssh,
                    withdrawal,
                    &databases,
                )
                .await
                {
                    Ok(intent) => intent,
                    Err(err) => {
                        tx.rollback().await?;
                        return Ok(Err(abort_answer(err)?));
                    }
                }
            }
        };
        let retained = match task_copy_removal::retained_intent(
            &mut tx,
            self.container.instance_id,
            self.container.node,
            self.owner.project,
        )
        .await
        {
            Ok(retained) => retained,
            Err(err) => {
                tx.rollback().await?;
                return Ok(Err(abort_answer(err)?));
            }
        };
        let operation = match super::super::instance::admission::record_native_destroy(
            &mut tx,
            retained.as_ref().unwrap_or(&intent),
            caller,
            request_id,
        )
        .await
        {
            Ok(operation) => operation,
            Err(err) => {
                tx.rollback().await?;
                return Ok(Err(abort_answer(err)?));
            }
        };
        tx.commit().await?;
        Ok(Ok(operation))
    }
}

pub(super) enum Prepared {
    Retained(Value),
    Fresh(Box<Fresh>),
}

pub(super) struct Fresh {
    envelope: Value,
    ssh: Value,
    withdrawal: RouteWithdrawal,
    databases: DatabaseRemoval,
}

async fn occupied(tx: &mut AnyTransaction<'_>, instance: i64) -> laravel::Result<Option<Answer>> {
    let owner = tx.query(
        "select id from operations where target_type='instance' and target_id=? and kind<>'instance.fleet'
         and status not in ('succeeded','failed','cancelled','interrupted') order by id limit 1",
    ).bind(instance).scalar::<i64>().await?;
    if let Some(operation) = owner {
        return Ok(Some(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "An Operation still holds the task copy. Retry this request when it has ended.",
            json!({"operation_id":operation}),
        )));
    }
    let lock = format!("instance:{instance}");
    let sync_held = tx
        .query(
            "select 1 from operations where kind='tasks.sync'
             and status not in ('succeeded','failed','cancelled','interrupted')
             and lock_key=? limit 1",
        )
        .bind(&lock)
        .scalar::<i64>()
        .await?
        .is_some();
    if sync_held {
        return Ok(Some(refuse(
            "operation.target_busy",
            "A sync of the task copy holds the Instance.",
        )));
    }
    let restore_held = tx
        .query("select 1 from operations where kind='instance.restore' and lock_key=? limit 1")
        .bind(&lock)
        .scalar::<i64>()
        .await?
        .is_some();
    if restore_held {
        return Ok(Some(refuse(
            "operation.target_busy",
            "A restore owns this Instance.",
        )));
    }
    let process_held = tx
        .query(
            r"select 1 from operations o
              join processes p on o.lock_key = 'process:' || p.id
              where p.owner_type in ('instance','App\Models\Instance') and p.owner_id=?
                and o.status in ('queued','running','waiting')
              limit 1",
        )
        .bind(instance)
        .scalar::<i64>()
        .await?
        .is_some();
    if process_held {
        return Ok(Some(refuse(
            "operation.target_busy",
            "An engine run holds a Process this removal would delete.",
        )));
    }
    Ok(None)
}

fn abort_answer(err: laravel::Error) -> laravel::Result<Answer> {
    let status = err.status();
    if !matches!(
        status,
        StatusCode::CONFLICT | StatusCode::UNPROCESSABLE_ENTITY | StatusCode::SERVICE_UNAVAILABLE
    ) {
        return Err(err);
    }
    let code = err.to_string();
    let message = match code.as_str() {
        "database.connection_attached" => {
            "A database owned by this Instance is still attached to another Instance."
        }
        "database.removal_conflict" => "The owned database inventory changed before removal.",
        "database.server_in_use" => "Another Operation is modifying this database server.",
        "database.ownership_unproven" => "Database ownership could not be verified before removal.",
        "database.server_required" => "A managed database server is required.",
        "instance.removal_conflict" => "The admitted removal set changed.",
        "instance.destroy_unsupported" => {
            "Direct development removal requires its recorded source Node."
        }
        "operation.target_busy" => "Another Operation owns this target.",
        "route.withdrawal_node_unavailable" => "A Route withdrawal Node is unavailable.",
        "route.lan_unreachable" => "A Route LAN source Node has no LAN address.",
        "schedule.platform_unsupported" => "This Schedule platform is not supported.",
        "schedule.target_unavailable" => "The Schedule target Node is unavailable.",
        "caddy.contributions_unavailable" => "Caddy extension contributions are unavailable.",
        "private_dns.contributions_unavailable" => {
            "Private DNS extension contributions are unavailable."
        }
        _ => return Err(err),
    };
    Ok((
        status,
        json!({"status":status.as_u16(),"error":{"code":code,"message":message,"details":[]}}),
        None,
    ))
}

#[derive(laravel::db::FromRow)]
struct Member {
    project: i64,
    name: String,
    status: String,
    source_layout: String,
    repository: Option<String>,
    repository_identity: Option<String>,
    project_slug: String,
    development: bool,
    recorded_failure: bool,
    seeded: bool,
    task_workspace_routed: Option<bool>,
    checkout_path: Option<String>,
    root: Option<String>,
    branch: Option<String>,
    starting_commit: Option<String>,
    source_prepare_id: Option<String>,
    registration_request_id: Option<String>,
    user: String,
}

impl Member {
    /// InstanceCreationRecovery::isPreActivation at first destroy admission.
    fn failed_creation(&self) -> bool {
        if !self.development
            || !matches!(
                self.status.as_str(),
                "reserved" | "checkout_prepared" | "source_resolved"
            )
        {
            return false;
        }
        if self.recorded_failure {
            return true;
        }
        if self.registration_request_id.is_some()
            || (self.task_workspace_routed == Some(false) && self.starting_commit.is_some())
        {
            return false;
        }
        match self.source_layout.as_str() {
            "checkout" => self.source_prepare_id.is_some(),
            "worktree" if self.starting_commit.is_none() => {
                let prepared = self.source_prepare_id.is_some()
                    && self.seeded
                    && matches!(self.status.as_str(), "reserved" | "checkout_prepared");
                prepared || (self.status == "reserved" && self.task_workspace_routed.is_some())
            }
            _ => false,
        }
    }
}

#[derive(laravel::db::FromRow)]
struct Route {
    id: i64,
    domain: String,
    project_id: Option<i64>,
    node_id: Option<i64>,
    cluster_id: Option<i64>,
    status: String,
    web_root: Option<String>,
    replaces_route_id: Option<i64>,
    transition_node_id: Option<i64>,
    transition_cluster_id: Option<i64>,
    generation_basis_node_id: Option<i64>,
    targets: i64,
}

async fn envelope(
    tx: &mut AnyTransaction<'_>,
    container: &ContainerRemoval,
) -> laravel::Result<Result<(Value, Vec<Route>), Answer>> {
    let id = container.instance_id;
    let node = container.node;
    let member = tx.query(
        "select i.project_id as project,i.name,i.status,i.source_layout,p.repository_url as repository,
         p.repository_identity,p.slug as project_slug,i.checkout_path,coalesce(i.root,p.root) as root,
         i.branch,i.starting_commit,i.source_prepare_id,i.registration_request_id,n.user,
         not exists(select 1 from node_roles where node_id=n.id and role='app-prod') and
           (exists(select 1 from node_roles where node_id=n.id and role='app-dev')
            or (json_type(n.settings,'$.ci.places')='integer' and json_extract(n.settings,'$.ci.places')>0
                and exists(select 1 from node_roles where node_id=n.id and role='ci-runner' and status<>'removing')))
           is true as development,
         i.failed_step is not null and i.error_code is not null as recorded_failure,
         i.seed_repository is not null and i.seed_commit is not null as seeded,
         i.task_workspace_routed
         from instances i join projects p on p.id=i.project_id join nodes n on n.id=i.node_id
         where i.id=? and i.node_id=?",
    ).bind(id).bind(node).select_one_as::<Member>().await?
        .ok_or_else(|| crate::engine::fail("instance.removal_conflict"))?;
    if let Some(refusal) = removal_refusal(tx, container, &member.name).await? {
        return Ok(Err(refusal));
    }
    let failed_creation = member.failed_creation();
    if member.status != "active" && !failed_creation {
        return Ok(Err(refuse(
            "instance.remove_refused",
            &format!("Instance [{}] is not active.", member.name),
        )));
    }
    if !member.development {
        return Ok(Err(refuse(
            "instance.remove_refused",
            "The Instance environment cannot be removed.",
        )));
    }
    if !matches!(member.source_layout.as_str(), "checkout" | "worktree") {
        return Ok(Err(refuse(
            "instance.remove_refused",
            "Instance source layout is not removable.",
        )));
    }
    let Some(repository) = member.repository.as_deref() else {
        return Ok(Err(refuse(
            "project.repository_required",
            &format!(
                "Project [{}] is generic and has no repository.",
                member.project_slug
            ),
        )));
    };
    let routes = tx.query(
        "select r.id,r.domain,r.project_id,r.node_id,r.cluster_id,r.status,r.web_root,r.replaces_route_id,
         r.transition_node_id,r.transition_cluster_id,r.generation_basis_node_id,
         (select count(*) from route_targets where route_id=r.id) as targets
         from routes r where exists(select 1 from route_targets t where t.route_id=r.id and t.instance_id=?)
         order by r.id",
    ).bind(id).select_as::<Route>().await?;
    let mut own = routes
        .iter()
        .filter(|route| route.web_root.is_none() && route.replaces_route_id.is_none());
    let route = own.next();
    if own.next().is_some() {
        return Ok(Err(refuse(
            "instance.remove_refused",
            &format!(
                "Instance [{}] does not have one removable Route.",
                member.name
            ),
        )));
    }
    if route.is_some_and(|route| {
        route.project_id != Some(member.project)
            || route.targets != 1
            || !matches!(route.status.as_str(), "active" | "pending" | "failed")
    }) {
        return Ok(Err(refuse(
            "instance.remove_refused",
            &format!("Instance [{}] Route is not safe to remove.", member.name),
        )));
    }
    let steps = tx.query("select name,command,timeout_seconds from project_lifecycle_steps where project_id=? and phase='teardown' order by position")
        .bind(member.project).select_as::<(String,String,i64)>().await?;
    let teardown = steps.into_iter().map(|(name,command,timeout)| json!({"name":name,"command":command,"timeoutSeconds":timeout})).collect::<Vec<_>>();
    let digest = |value: &Value| hex::encode(Sha256::digest(crate::php_json::encode(value)));
    let parent = Path::new(member.checkout_path.as_deref().unwrap_or_default())
        .parent()
        .and_then(Path::to_str)
        .filter(|path| !path.is_empty())
        .unwrap_or(".");
    let route_node = match route {
        Some(route) => serving_node(tx, route).await?,
        None => None,
    };
    let snapshots = json!([{
        "position":0,"instance_id":id,"project_id":member.project,"node_id":node,
        "route_id":route.map(|route|route.id),"route_node_id":route_node,
        "name":member.name,"environment":"development","source_layout":member.source_layout,
        "repository_identity":member.repository_identity,"checkout_path":member.checkout_path,
        "root":member.root,"branch":member.branch,"starting_commit":member.starting_commit,
        "source_commit":member.starting_commit.as_deref().unwrap_or_default(),
        "common_repository_path":parent,"source_identity":"pending","linked_worktree_paths":[],
        "source_digest":"0".repeat(64),"runtime_published":member.status == "active","source_root":null,
        "user":member.user,"group":null,"run_teardown":false,"teardown_digest":digest(&json!(teardown)),
        "worktree_inventory":null,"origin":null,"source_prepare_id":member.source_prepare_id,
        "registration_request_id":member.registration_request_id,"stored_status":member.status,
        "failed_creation":failed_creation,"row_deleted_at":null,
    }]);
    let mut additional = Vec::new();
    for extra in routes
        .iter()
        .filter(|extra| Some(extra.id) != route.map(|route| route.id))
    {
        additional.push(json!({"route_id":extra.id,"node_id":serving_node(tx,extra).await?}));
    }
    Ok(Ok((
        json!({
            "instance_id":id,"node_id":node,"project_id":member.project,"name":member.name,
            "force":true,"removal_id":uuid::Uuid::new_v4().to_string(),"inventory_digest":digest(&snapshots),
            "source_pending":true,"protected_source_roots":["/boot","/dev","/etc","/proc","/run","/sys","/usr","/opt/orbit","/var/lib/orbit","/var/www"],"repository":repository,
            "repository_identity":member.repository_identity,"members":snapshots,
            "additional_route_ids":additional.iter().map(|row| row["route_id"].clone()).collect::<Vec<_>>(),
            "additional_routes":additional,
        }),
        routes,
    )))
}

async fn removal_refusal(
    tx: &mut AnyTransaction<'_>,
    container: &ContainerRemoval,
    name: &str,
) -> laravel::Result<Option<Answer>> {
    let (transfer, clone, reverb, analytics) = tx.query(
        "select
         exists(select 1 from instance_transfers where instance_id=? and status<>'completed'
            and not (status='failed' and cutover_at is null and current_step='reserved'
                     and recovery_evidence is null and (imported_environment_keys is null or imported_environment_keys='[]'))),
         exists(select 1 from instances where clone_candidate_id=? and clone_completed_at is null),
         exists(select 1 from websocket_app_targets where instance_id=? and route_id is not null),
         exists(select 1 from route_analytics_trackings where instance_id=?)",
    ).bind(container.instance_id).bind(container.instance_id).bind(container.instance_id)
        .bind(container.instance_id).select_one_as::<(bool,bool,bool,bool)>().await?
        .ok_or_else(|| crate::engine::fail("instance.removal_conflict"))?;
    Ok(if transfer {
        Some(refuse(
            "instance.transfer_incomplete",
            &format!(
                "Instance [{name}] has an incomplete or failed transfer that must be recovered before removal."
            ),
        ))
    } else if clone {
        Some(refuse(
            "instance.clone_in_progress",
            &format!("Instance [{name}] is the candidate for an incomplete clone."),
        ))
    } else if reverb {
        Some(refuse(
            "websocket.route_in_use",
            "Remove the public Reverb attachment before removing this Instance.",
        ))
    } else if analytics {
        Some(refuse(
            "analytics.tracking_hosts_exist",
            &format!(
                "Instance [{name}] still publishes a tracking host. Disable its analytics first."
            ),
        ))
    } else {
        None
    })
}

async fn serving_node(tx: &mut AnyTransaction<'_>, route: &Route) -> laravel::Result<Option<i64>> {
    if route.node_id.is_some() {
        return Ok(route.node_id);
    }
    tx.query("select node_id from node_roles where cluster_id=? and role='router' and status='active' order by id limit 1")
        .bind(route.cluster_id).scalar().await
}

async fn route_withdrawal(
    tx: &mut AnyTransaction<'_>,
    routes: &[Route],
    caller: i64,
    request: &str,
) -> laravel::Result<Result<RouteWithdrawal, Answer>> {
    let removing = routes.iter().map(|route| route.id).collect::<BTreeSet<_>>();
    let mut serving = BTreeSet::new();
    let mut restore_routes = Vec::new();

    for route in routes {
        let placements = tx.query(
            "select i.node_id from route_targets t join instances i on i.id=t.instance_id where t.route_id=?
             union select node_id from route_custom_proxies where route_id=? and node_id is not null",
        ).bind(route.id).bind(route.id).select_as::<(i64,)>().await?;
        let mut nodes = placements
            .into_iter()
            .map(|(node,)| node)
            .collect::<BTreeSet<_>>();
        let assignment = serving_node(tx, route).await?;
        nodes.extend(
            [
                route.node_id,
                route.transition_node_id,
                route.generation_basis_node_id,
                assignment,
            ]
            .into_iter()
            .flatten(),
        );
        let roles = tx.query(
            "select node_id from node_roles where cluster_id in (?,?) and role in ('router','ingress') and status='active'",
        ).bind(route.cluster_id).bind(route.transition_cluster_id).select_as::<(i64,)>().await?;
        nodes.extend(roles.into_iter().map(|(node,)| node));
        serving.extend(nodes.iter().copied());
        restore_routes.push(json!({"route_id":route.id,"domain":route.domain,"node_ids":nodes,"certificate_scopes":[]}));
    }
    let mut participants = serving.clone();
    participants.extend(
        tx.query(
            "select n.id from nodes n join node_roles r on r.node_id=n.id
         where n.status='active' and r.role='vpn' and r.status='active'",
        )
        .select_as::<(i64,)>()
        .await?
        .into_iter()
        .map(|(node,)| node),
    );

    let mut prior = BTreeMap::<i64, BTreeSet<(i64, String)>>::new();
    let mut retained = BTreeSet::new();
    for &node in &serving {
        for (route, site) in catalog_routes::capture_tagged(tx, node).await? {
            if site.public_listener {
                continue;
            }
            let scope = site.certificate_scope.unwrap_or(site.scope);
            if removing.contains(&route) {
                prior.entry(route).or_default().insert((node, scope));
            } else {
                retained.insert((node, scope));
            }
        }
    }
    let leaves = prior.values().flatten().cloned().collect::<BTreeSet<_>>();
    let mut restore_leaves = Vec::new();
    let mut cleanup_leaves = Vec::new();
    let checkout = std::env::var("ORBIT_GATEWAY_CHECKOUT")
        .unwrap_or_else(|_| "/home/orbit/orbit/apps/gateway".into());
    if !leaves.is_empty() {
        let path = std::env::var("ORBIT_AGENT_DELIVERY").unwrap_or_else(|_| {
            let relative = Path::new("../agent/delivery/manifest.json");
            if relative.is_file() {
                relative.to_string_lossy().into_owned()
            } else {
                Path::new(&checkout)
                    .join("../agent/delivery/manifest.json")
                    .to_string_lossy()
                    .into_owned()
            }
        });
        let manifest: Value = serde_json::from_slice(&tokio::fs::read(path).await?)?;
        for (node, scope) in leaves {
            let (user, platform, architecture) = tx
                .query("select user,platform,architecture from nodes where id=?")
                .bind(node)
                .select_one_as::<(String, String, String)>()
                .await?
                .ok_or_else(|| crate::engine::fail("caddy.node_missing"))?;
            let architecture = match architecture.as_str() {
                "amd64" | "x86_64" => "x86_64",
                other => other,
            };
            let key = format!("{platform}-{architecture}");
            let digest = manifest["artifacts"][key]["sha256"]
                .as_str()
                .unwrap_or_default();
            let leaf = serde_json::to_value(route_scope(
                &CertificateNode {
                    id: node,
                    user: &user,
                    platform: &platform,
                    agent_sha256: digest,
                },
                &scope,
            )?)?;
            if !retained.contains(&(node, scope)) {
                let mut cleanup = leaf.clone();
                cleanup["in_use"] = json!(false);
                cleanup_leaves.push(cleanup);
            }
            restore_leaves.push(leaf);
        }
    }
    for route in &mut restore_routes {
        let id = route["route_id"].as_i64().unwrap_or_default();
        route["certificate_scopes"] = json!(
            prior
                .get(&id)
                .into_iter()
                .flatten()
                .map(|(node, scope)| json!({"node_id":node,"scope":scope}))
                .collect::<Vec<_>>()
        );
    }
    let mut captures = Capture {
        publications: Vec::new(),
        forward: stage(json!([])),
        restore: stage(json!(restore_routes)),
    };
    captures
        .restore
        .insert("certificates".into(), json!(restore_leaves));
    captures
        .forward
        .insert("cleanup".into(), json!(cleanup_leaves));
    for (index, node) in participants.iter().enumerate() {
        let ssh = match firewall_swamp::ssh_input(tx, *node).await? {
            Ok(ssh) => ssh,
            Err(answer) => return Ok(Err(answer)),
        };
        let connection = json!({
            "nodeHost":ssh["target"]["host"],"nodeUser":ssh["target"]["user"],
            "nodePort":ssh["target"]["port"],"nodeIdentityFile":ssh["identity_file"],"become":true,
        });
        captures.publications.push(json!({
            "index":index,"node_id":node,"user":ssh["target"]["user"],"serves_routes":serving.contains(node),
            "control_node_id":ssh["control_node_id"],"host_keys":ssh["target"]["host_keys"],
            "connection":connection,"restore_connection":connection,
            "before":{"caddy":null,"php":null,"dns":null},
            "prepared":{"caddy":null,"php":null,"dns":null},
            "withdrawn":{"caddy":null,"php":null,"dns":null},
            "after":{"caddy":null,"php":null,"dns":null},
        }));
    }
    let home =
        std::env::var("ORBIT_HOME").map_err(|_| crate::engine::fail("tasks.home_missing"))?;
    let web = format!("{}/public", checkout.trim_end_matches('/'));
    let config = Config {
        gateway_checkout: &checkout,
        gateway_web: &web,
        gateway_home: Path::new(&home),
        gateway_release_node: None,
        websocket_port: std::env::var("ORBIT_WEBSOCKET_PORT")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|port| *port > 0)
            .unwrap_or(8790),
        activation: None,
    };
    withdrawal::capture_caddy_and_policy(tx, &mut captures, config, &removing).await?;
    let dns_rows = tx.query(
        "select r.id,r.domain,coalesce(r.node_id,(select node_id from node_roles
                where cluster_id=r.cluster_id and role='router' and status='active' order by id limit 1)),
                r.kind='custom_proxy',r.web_root is not null from routes r
         where r.sites_published=1 and r.status in ('active','activating','pending','failed','retiring')
         order by r.id",
    ).select_as::<(i64,String,Option<i64>,bool,bool)>().await?;
    fn make_site(
        (_, domain, node, proxy, secondary): &(i64, String, Option<i64>, bool, bool),
    ) -> Option<dns::Site<'_>> {
        node.map(|node| dns::Site {
            domain,
            node,
            proxy: *proxy,
            secondary: *secondary,
        })
    }
    let before = dns_rows.iter().filter_map(make_site).collect::<Vec<_>>();
    let after = dns_rows
        .iter()
        .filter(|(route, ..)| !removing.contains(route))
        .filter_map(make_site)
        .collect::<Vec<_>>();
    withdrawal::capture_dns(
        tx,
        &mut captures,
        &removing,
        &before,
        &after,
        request,
        caller,
    )
    .await?;
    for row in &captures.publications {
        if let Some(control) = row["control_node_id"].as_i64() {
            participants.insert(control);
        }
    }
    Ok(Ok(RouteWithdrawal {
        capture: captures,
        execution_secrets: json!([]),
        publication_nodes: participants.into_iter().collect(),
    }))
}

fn stage(routes: Value) -> Map<String, Value> {
    json!({"routes":routes,"certificates":[],"prepare_certificates":[],"url_writes":[],
        "cleanup":[],"lan":[],"retire_lan":[],"ingress":[],"retire_ingress":[]})
    .as_object()
    .cloned()
    .unwrap_or_default()
}

fn refuse(code: &'static str, message: &str) -> Answer {
    error(StatusCode::CONFLICT, code, message, json!([]))
}
