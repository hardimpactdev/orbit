//! Admission of a qualified Route publication plan.
pub mod access;
pub mod request;
pub(crate) use crate::families::core_ops::route_target_set::admit_target_set;

use laravel::axum::http::StatusCode;
use serde_json::{Value, json};

use crate::{
    activity_http::{Answer, allows_serving, error, gateway_db},
    engine,
    route_create::number,
    route_engine::{self, invalid, text},
};

#[derive(laravel::db::FromRow)]
struct Placement {
    project: i64,
    node: i64,
    updated_at: Option<String>,
    domain_suffix: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct ExistingStart {
    id: i64,
    idempotency_fingerprint: Option<String>,
}

/// Admit an already captured private Route for an authenticated caller.
/// Publish the returned start ID after admission succeeds.
pub(crate) async fn admit_create(
    caller: i64,
    capture: &Value,
    keyed: Option<(&str, &str)>,
    request: &str,
) -> laravel::Result<Result<(Value, Option<i64>), Answer>> {
    let instance = number(&capture["instance_id"])?;
    let node = number(&capture["node_id"])?;
    if !allows_serving(caller, node).await? {
        return Ok(Err(error(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "Node access is required.",
            json!({}),
        )));
    }
    let project = number(&capture["project_id"])?;
    let domain = text(capture, "domain")?;
    if !crate::route_engine::valid_domain(domain) {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "route.domain_invalid",
            "The Route domain is invalid.",
            json!({}),
        )));
    }
    let mut payload = capture["plan"].clone();
    let plan = &payload["route_create"];
    if plan["domain"] != domain
        || plan["site_nodes"] != json!([node])
        || payload["execution_secrets"] != json!([])
    {
        return Err(invalid("route.engine_input_invalid"));
    }
    let steps = crate::route_create::build(plan)?;
    let report = engine::node_report(node).await?;
    let has = |key: &str, value: &str| {
        report[key]
            .as_array()
            .is_some_and(|values| values.iter().any(|entry| entry == value))
    };
    let acl = steps.iter().any(|step| step.action == "posix.acl.ensure");
    if !has("features", "tls.csr_input")
        || acl
            && [
                "posix.acl.tree",
                "posix.acl.tree_options",
                "posix.acl.tree_hard_links",
            ]
            .iter()
            .any(|value| !has("features", value))
        || steps
            .iter()
            .filter(|step| step.node_id != 0)
            .any(|step| !has("actions", &step.action))
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "route.executor_unavailable",
            "The Node has not reported the required Route actions.",
            json!({}),
        )));
    }

    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    // Get SQLite's write reservation before rechecking the mutable catalog.
    tx.query("update instances set id = id where id = ?")
        .bind(instance)
        .statement()
        .await?;
    let placement = tx.query(
        "select i.project_id as project, i.node_id as node, i.updated_at, n.tld as domain_suffix
         from instances i join nodes n on n.id = i.node_id
         where i.id = ? and i.status = 'active' and n.status = 'active' and n.platform = 'linux' and n.cluster_id is null
         and exists (select 1 from node_roles r where r.node_id = n.id and r.role = 'app-dev' and r.status = 'active')"
    ).bind(instance).select_one_as::<Placement>().await?;
    if !placement.is_some_and(|p| {
        p.node == node
            && p.project == project
            && p.updated_at.as_deref() == capture["instance_updated_at"].as_str()
            && p.domain_suffix
                .is_some_and(|suffix| domain.ends_with(&format!(".{suffix}")))
    }) {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "route.publication_stale",
            "The Route target changed during planning.",
            json!({}),
        )));
    }

    if let Some((key, fingerprint)) = keyed
        && let Some(existing) = tx.query("select id, idempotency_fingerprint from operations where kind = 'route.create' and idempotency_key = ?")
            .bind(key).select_one_as::<ExistingStart>().await? {
            if existing.idempotency_fingerprint.as_deref() != Some(fingerprint) {
                return Ok(Err(error(StatusCode::CONFLICT, "operation.idempotency_conflict",
                    "This operation kind already has the Idempotency-Key with another target or input.", json!({}))));
            }
            let answer = crate::firewall::operation_data(&mut tx, existing.id, true).await?;
            tx.commit().await?;
            return Ok(Ok((answer,None)));
        }

    let domain_used = tx
        .query("select id from routes where domain = ?")
        .bind(domain)
        .scalar::<i64>()
        .await?;
    let target_used = tx.query("select r.id from routes r join route_targets t on t.route_id = r.id where t.instance_id = ? and r.web_root is null limit 1")
        .bind(instance).scalar::<i64>().await?;
    if domain_used.is_some() || target_used.is_some() {
        let code = if domain_used.is_some() {
            "route.domain_conflict"
        } else {
            "route.target_conflict"
        };
        return Ok(Err(error(
            StatusCode::CONFLICT,
            code,
            "The Route hostname or Instance is already assigned.",
            json!({}),
        )));
    }
    if crate::route_publication::held(&mut tx, node).await? {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "route.publication_held",
            "The serving Node has a Route publication in progress.",
            json!({}),
        )));
    }

    let at = laravel::time::Timestamp::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string();
    let route = tx.query("insert into routes (project_id,node_id,domain,provenance,publication,status,kind,sites_published,created_at,updated_at)
                          values (?, ?, ?, 'explicit', 'private', 'pending', 'app', 0, ?, ?) returning id")
        .bind(project).bind(node).bind(domain).bind(&at).bind(&at).insert_returning_id().await?
        .ok_or_else(|| invalid("route.reserve_failed"))?;
    tx.query("insert into route_targets (route_id,instance_id,position,created_at,updated_at) values (?, ?, 0, ?, ?)")
        .bind(route).bind(instance).bind(&at).bind(&at).statement().await?;
    payload["route_create"]["route_id"] = json!(route);
    payload["route_create"]["catalog_caddy_sha256"] = json!(text(capture, "catalog_caddy_sha256")?);
    payload["route_lifecycle"]["route_id"] = json!(route);
    payload["route_lifecycle"]["result_route_id"] = json!(route);
    for (field, value) in [
        ("route_id", json!(route)),
        ("node_ids", json!([node])),
        ("access_node_ids", json!([node])),
        ("caller_node_id", json!(caller)),
        ("instance_id", json!(instance)),
        ("created", json!(true)),
        ("mode", json!("converge")),
        ("target_instance_ids", json!([instance])),
        ("previous_target_instance_ids", json!([instance])),
        (
            "instance_placements",
            json!([{"instance_id":instance,"node_id":node,"production":false}]),
        ),
        ("removed_instance_ids", json!([])),
        ("public_process", json!(false)),
        ("detached_instances", json!([])),
    ] {
        payload[field] = value;
    }
    crate::route_publication::stage_record(&mut tx, route, true).await?;
    let operation = tx.query("insert into operations (operation_version,kind,target_type,target_id,node_id,lock_key,input,state,status,sequence,attempts,
                              triggered_by,request_id,idempotency_key,idempotency_fingerprint,write_nodes,created_at,updated_at)
                              values (1,'route.create','route',?,?,?,?, '[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
        .bind(route).bind(node).bind(format!("route:{route}")).bind(payload.to_string())
        .bind(request).bind(keyed.map(|(key,_)| key)).bind(keyed.map(|(_,fingerprint)| fingerprint))
        .bind(json!([node]).to_string()).bind(&at).bind(&at).insert_returning_id().await?
        .ok_or_else(|| invalid("route.operation_reserve_failed"))?;
    crate::route_publication::acquire(&mut tx, operation, node, &at).await?;
    crate::route_engine::bind(&mut tx, operation, &steps).await?;
    let answer = crate::firewall::operation_data(&mut tx, operation, false).await?;
    tx.commit().await?;
    Ok(Ok((answer, Some(operation))))
}

#[derive(Clone, Copy)]
pub(crate) enum RouteMutation {
    Update,
    Destroy,
}

impl RouteMutation {
    pub(crate) fn kind(self) -> &'static str {
        match self {
            Self::Update => "route.update",
            Self::Destroy => "route.destroy",
        }
    }
}

#[derive(laravel::db::FromRow)]
struct StoredStart {
    id: i64,
    idempotency_fingerprint: Option<String>,
}

/// Admit an already captured update or withdrawal for an authenticated caller.
pub(crate) async fn admit_change(
    mutation: RouteMutation,
    caller: i64,
    route: i64,
    capture: Value,
    keyed: Option<(&str, &str)>,
    request: &str,
) -> laravel::Result<Result<(Value, Option<i64>), Answer>> {
    let kind = mutation.kind();
    let node = capture["node_id"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("route.node_missing"))?;
    if !allows_serving(caller, node).await? {
        return Ok(Err(error(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "Node access is required.",
            json!({}),
        )));
    }
    let mut plan = capture["plan"].clone();
    if route <= 0
        || capture["route_id"] != route
        || plan["route_id"] != route
        || plan["execution_secrets"] != json!([])
    {
        return Err(invalid("route.engine_input_invalid"));
    }
    let steps = if kind == "route.update" {
        crate::route_update::build(&plan["route_update"]["plan"])?
    } else {
        crate::route_destroy::build(&plan)?
    };
    let mut nodes: Vec<i64> = steps
        .iter()
        .filter(|step| step.node_id > 0)
        .map(|step| step.node_id)
        .collect();
    nodes.sort_unstable();
    nodes.dedup();
    for &target in &nodes {
        let report = engine::node_report(target).await?;
        let has_action = |action: &str| {
            report["actions"]
                .as_array()
                .is_some_and(|values| values.iter().any(|value| value == action))
        };
        let tls = steps
            .iter()
            .any(|step| step.node_id == target && step.action == "tls.ensure_csr");
        let csr_input = report["features"]
            .as_array()
            .is_some_and(|values| values.iter().any(|value| value == "tls.csr_input"));
        if tls && !csr_input
            || steps
                .iter()
                .any(|step| step.node_id == target && !has_action(&step.action))
        {
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "route.executor_unavailable",
                "A Node has not reported the required Route actions.",
                json!({}),
            )));
        }
    }
    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update routes set id=id where id=?")
        .bind(route)
        .statement()
        .await?;
    if let Some((key, fingerprint)) = keyed
        && let Some(existing) = tx.query("select id, idempotency_fingerprint from operations where kind = ? and idempotency_key = ?")
            .bind(kind).bind(key).select_one_as::<StoredStart>().await? {
            if existing.idempotency_fingerprint.as_deref() != Some(fingerprint) {
                return Ok(Err(error(StatusCode::CONFLICT,"operation.idempotency_conflict","This operation kind already has the Idempotency-Key with another target or input.",json!({}))));
            }
            let answer = crate::firewall::operation_data(&mut tx, existing.id, true).await?;
            tx.commit().await?;
            return Ok(Ok((answer,None)));
        }
    let stamp = capture["updated_at"]
        .as_str()
        .ok_or_else(|| invalid("route.capture_stale"))?;
    let matched = tx.query("select id from routes where id=? and node_id=? and cluster_id is null and publication='private'
             and ((?='route.destroy' and web_root is not null) or (?='route.update' and web_root is null)) and status='active' and sites_published=1 and updated_at=?
             and replaces_route_id is null and replaced_by_route_id is null")
        .bind(route).bind(node).bind(kind).bind(kind).bind(stamp).scalar::<i64>().await?;
    if matched != Some(route) {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "route.publication_stale",
            "The Route changed during planning.",
            json!({}),
        )));
    }
    for &target in &nodes {
        if crate::route_publication::held(&mut tx, target).await? {
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "route.publication_held",
                "A serving Node has a Route publication in progress.",
                json!({}),
            )));
        }
    }
    if kind == "route.update" {
        let domain = route_engine::text(&plan, "domain")?.to_owned();
        let replacement = crate::route_update::reserve(&mut tx, route, &domain).await?;
        if plan["candidate_route_id"] != replacement
            || plan["route_update"]["result_route_id"] != replacement
        {
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "route.publication_stale",
                "The Route catalog changed during planning.",
                json!({}),
            )));
        }
    }
    let at = laravel::time::Timestamp::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string();
    let operation = tx.query("insert into operations (operation_version,kind,target_type,target_id,node_id,lock_key,input,state,status,sequence,attempts,
                              triggered_by,request_id,idempotency_key,idempotency_fingerprint,write_nodes,created_at,updated_at)
                              values (1,?,'route',?,?,?,?, '[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
        .bind(kind).bind(route).bind(node).bind(format!("route:{route}")).bind(plan.to_string())
        .bind(request).bind(keyed.map(|(key,_)| key)).bind(keyed.map(|(_,fingerprint)| fingerprint))
        .bind(json!(nodes).to_string()).bind(&at).bind(&at).insert_returning_id().await?
        .ok_or_else(|| invalid("route.operation_reserve_failed"))?;
    plan["operation_id"] = json!(operation);
    tx.query("update operations set input=? where id=?")
        .bind(plan.to_string())
        .bind(operation)
        .statement()
        .await?;
    for target in nodes {
        crate::route_publication::acquire(&mut tx, operation, target, &at).await?;
    }
    route_engine::bind(&mut tx, operation, &steps).await?;
    let answer = crate::firewall::operation_data(&mut tx, operation, false).await?;
    tx.commit().await?;
    Ok(Ok((answer, Some(operation))))
}
