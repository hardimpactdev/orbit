//! Private Route-family admission for reads captured by Laravel and written here.
use std::net::SocketAddr;

use laravel::axum::{
    Extension, Json,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde_json::{Value, json};

use crate::{
    activity_http::{Answer, active_peer, allows_serving, error, gateway_db, request_id, respond},
    engine,
    firewall_ingress::PhpIngress,
    route_caddy, route_destroy, route_update,
    route_engine::{self, invalid},
};

pub(crate) async fn destroy(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(route): Path<i64>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    Json(capture): Json<Value>,
) -> Response {
    change("route.destroy", peer, route, ingress, headers, capture).await
}

pub(crate) async fn update(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(route): Path<i64>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    Json(capture): Json<Value>,
) -> Response {
    change("route.update", peer, route, ingress, headers, capture).await
}

async fn change(
    kind: &'static str,
    peer: SocketAddr,
    route: i64,
    ingress: PhpIngress,
    headers: HeaderMap,
    capture: Value,
) -> Response {
    let request = request_id(&headers);
    let key = headers
        .get("idempotency-key")
        .and_then(|header| header.to_str().ok());
    let keyed = key.zip(ingress.fingerprint.as_deref());
    let (status, body, _) = match change_once(kind, peer, route, capture, keyed, &request).await {
        Ok(Ok((result, operation))) => {
            if let Some(operation) = operation
                && let Err(error) = engine::publish_start(operation).await
            {
                tracing::error!(kind, operation, %error, "Route start publish was not confirmed");
            }
            (
                StatusCode::ACCEPTED,
                json!({"data":result,"meta":{"request_id":request}}),
                None,
            )
        }
        Ok(Err(answer)) => answer,
        Err(failure) => {
            tracing::warn!(kind, %failure, "Route admission failed");
            error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "route.engine_plan_unavailable",
                "The private Route plan could not be admitted.",
                json!({}),
            )
        }
    };
    respond(status, &request, body)
}

#[derive(laravel::db::FromRow)]
struct StoredStart {
    id: i64,
    idempotency_fingerprint: Option<String>,
}

async fn change_once(
    kind: &'static str,
    peer: SocketAddr,
    route: i64,
    capture: Value,
    keyed: Option<(&str, &str)>,
    request: &str,
) -> laravel::Result<Result<(Value, Option<i64>), Answer>> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(Err(answer)),
    };
    let node = capture["node_id"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("route.node_missing"))?;
    if !allows_serving(caller.id, node).await? {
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
        route_update::build_r3(&plan["route_update"]["plan"])?
    } else {
        route_destroy::build(&plan)?
    };
    let mut nodes: Vec<i64> = steps
        .iter()
        .filter(|step| step.node_id > 0)
        .map(|step| step.node_id)
        .collect();
    nodes.sort_unstable();
    nodes.dedup();
    for &target in &nodes {
        let report = match engine::node_report(target).await {
            Err(_) if kind == "route.update" => Value::Null,
            result => result?,
        };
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
        let staged_caddy = report["features"].as_array()
            .is_some_and(|values| values.iter().any(|value| value == route_caddy::FEATURE));
        if (kind == "route.update" && (!staged_caddy || !csr_input))
            || tls && !csr_input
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
    if let Some((key, fingerprint)) = keyed {
        if let Some(existing) = tx.query("select id, idempotency_fingerprint from operations where kind = ? and idempotency_key = ?")
            .bind(kind).bind(key).select_one_as::<StoredStart>().await? {
            if existing.idempotency_fingerprint.as_deref() != Some(fingerprint) {
                return Ok(Err(error(StatusCode::CONFLICT,"operation.idempotency_conflict","This operation kind already has the Idempotency-Key with another target or input.",json!({}))));
            }
            let answer = crate::firewall::operation_data(&mut tx, existing.id, true).await?;
            tx.commit().await?;
            return Ok(Ok((answer,None)));
        }
    }
    let stamp = capture["updated_at"]
        .as_str()
        .ok_or_else(|| invalid("route.capture_stale"))?;
    let retry_of = capture["retry_of"].as_i64();
    let matched = if kind == "route.update" && let Some(previous) = retry_of {
        route_update::lock_retry(&mut tx, &plan, route, node, previous, stamp).await?
    } else {
        tx.query("select id from routes where id=? and node_id=? and cluster_id is null and publication='private'
             and ((?='route.destroy' and web_root is not null) or (?='route.update' and web_root is null)) and status='active' and sites_published=1 and updated_at=?
             and replaces_route_id is null and replaced_by_route_id is null")
            .bind(route).bind(node).bind(kind).bind(kind).bind(stamp).scalar::<i64>().await?
    };
    if matched != Some(route) {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "route.publication_stale",
            "The Route changed during planning.",
            json!({}),
        )));
    }
    for &target in &nodes {
        if tx
            .query(
                "select operation_id from route_publication_holds where node_id=? union all
                     select operation_id from route_withdrawal_holds where node_id=? limit 1",
            )
            .bind(target)
            .bind(target)
            .scalar::<i64>()
            .await?
            .is_some()
        {
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "route.publication_held",
                "A serving Node has a Route publication in progress.",
                json!({}),
            )));
        }
    }
    if kind == "route.update" && retry_of.is_none() {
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
        tx.query("insert into route_publication_holds (node_id,operation_id,created_at) values (?, ?, ?)")
            .bind(target).bind(operation).bind(&at).statement().await?;
    }
    route_engine::bind(&mut tx, operation, &steps).await?;
    let answer = crate::firewall::operation_data(&mut tx, operation, false).await?;
    tx.commit().await?;
    Ok(Ok((answer, Some(operation))))
}
