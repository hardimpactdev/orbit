//! Admission and execution for a published private development Route's target change.
use std::net::SocketAddr;

use laravel::{
    axum::{
        Extension, Json,
        extract::{ConnectInfo, Path},
        http::{HeaderMap, StatusCode},
        response::Response,
    },
    db::AnyTransaction,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    activity_http::{Answer, active_peer, allows_serving, error, gateway_db, request_id, respond},
    engine,
    families::core_ops::route_caddy::{self, Replace},
    firewall_ingress::PhpIngress,
    route_engine::{self, Outputs, Step, invalid, observation, text},
};

pub(crate) const KIND: &str = "route.target_set";

fn list<'a>(input: &'a Value, key: &str) -> laravel::Result<&'a [Value]> {
    input[key]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| invalid("route.engine_input_invalid"))
}

fn id(input: &Value, key: &str) -> laravel::Result<i64> {
    input[key]
        .as_i64()
        .filter(|value| *value > 0)
        .ok_or_else(|| invalid("route.engine_input_invalid"))
}

fn digest(content: &str) -> String {
    hex::encode(Sha256::digest(content.as_bytes()))
}

/// Adapt the stock Target Set phase to the shared site composer. Its plan already
/// selected which leaves to install and which Nodes to hold.
fn site(input: &Value) -> laravel::Result<Value> {
    let intent = &input["route_target"];
    let plan = &intent["plan"];
    if intent["binding_only"] != true
        || intent["effectful"] != true
        || id(intent, "route_id")? != id(input, "route_id")?
        || intent["mode"] != "target"
    {
        return Err(invalid("route.engine_input_invalid"));
    }
    for key in ["probes", "dns", "cleanup", "retire_nodes", "lan_absent"] {
        if !list(plan, key)?.is_empty() {
            return Err(invalid("route.plan_outside_private_tld"));
        }
    }
    for key in ["stage", "router", "retire"] {
        if !list(&plan[key], "site_nodes")?.is_empty() {
            return Err(invalid("route.plan_outside_private_tld"));
        }
    }
    let mut site = plan["publish"].clone();
    if list(&site, "leaf_indexes")? != [json!(0)]
        || list(plan, "leaf_indexes")? != [json!(0)]
        || list(&site, "leaves")? != list(plan, "leaves")?
        || !list(&site, "acl")?.is_empty()
        || !list(&site, "env_files")?.is_empty()
    {
        return Err(invalid("route.engine_input_invalid"));
    }
    site["domain"] = json!(text(&site["leaves"][0], "domain")?);
    site["probes"] = json!([]);
    site["dns"] = json!([]);
    site["cleanup"] = json!([]);
    site["lan_absent"] = json!([]);
    for key in ["ingress_ports", "ingress", "awake"] {
        if site.get(key).is_none() {
            site[key] = json!([]);
        }
    }
    Ok(site)
}

fn build(input: &Value) -> laravel::Result<Vec<Step>> {
    crate::route_create::build_site(&site(input)?, true)
}

pub(crate) fn input(
    plan: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<Value>> {
    let site = site(plan)?;
    let prefix = format!("site-{}", step.node_id);
    if step.name == format!("{prefix}-read-caddy") {
        return Ok(Some(route_caddy::read_input()));
    }
    if step.name == format!("{prefix}-caddy") {
        let observed = observation(outputs, &format!("{prefix}-read-caddy"))?;
        let desired = text(&site["caddy"][0], "content")?;
        if observed["type"] == "file" {
            let seen = text(&observed, "sha256")?;
            if seen != text(plan, "catalog_caddy_sha256")?
                && plan["retry_catalog_caddy_sha256"] != seen
                && seen != digest(desired)
            {
                return Err(invalid("route.publication_stale"));
            }
        }
        return route_caddy::publish_input(desired, &observed, Replace::IfDifferent).map(Some);
    }
    crate::route_create::input_with_numeric_gid(&site, step, outputs)
}

pub(crate) async fn local_step(
    plan: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<String>> {
    route_engine::local_step("route.create", &site(plan)?, step, outputs).await
}

pub(crate) fn failure(step: &Step) -> (&'static str, &'static str) {
    match step.action.as_str() {
        "tls.ensure_csr" => (
            "Make CSRs on new Nodes",
            "app-dev.certificate_request_failed",
        ),
        "certificate.sign" => ("Sign the CSRs", "app-dev.certificate_sign_failed"),
        _ => ("Install cert, publish site", "route.publish_failed"),
    }
}

pub(crate) async fn project_success(
    _tx: &mut AnyTransaction<'_>,
    plan: &Value,
) -> laravel::Result<Value> {
    Ok(json!({"ready": true, "route_id": id(plan, "route_id")?}))
}

/// A timed-out execution can still own the Node until a stop is confirmed.
/// Gateway's hold sweeper applies the existing unconfirmed-timeout grace period.
pub(crate) fn retain_publication_hold(status: &str, code: Option<&str>, state: &Value) -> bool {
    status == "failed"
        && code == Some("operation.timed_out")
        && state["native_cancel_confirmed_at"].is_null()
}

fn conflict(code: &'static str, message: &str) -> Answer {
    error(StatusCode::CONFLICT, code, message, json!({}))
}

fn now() -> String {
    laravel::time::Timestamp::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

pub(crate) async fn admit(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(route): Path<i64>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    Json(capture): Json<Value>,
) -> Response {
    let request = request_id(&headers);
    let key = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok());
    let keyed = key.zip(ingress.fingerprint.as_deref());
    let (status, body, _) = match admit_once(peer, route, capture, keyed, &request).await {
        Ok(Ok((result, operation))) => {
            if let Some(operation) = operation {
                publish_start(operation).await;
            }
            (
                StatusCode::ACCEPTED,
                json!({"data": result, "meta": {"request_id": request}}),
                None,
            )
        }
        Ok(Err(answer)) => answer,
        Err(failure) => {
            tracing::warn!(route, %failure, "Target Set admission failed");
            error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "route.engine_plan_unavailable",
                "The private Route target plan could not be admitted.",
                json!({}),
            )
        }
    };
    respond(status, &request, body)
}

async fn publish_start(operation: i64) {
    if let Err(error) = engine::publish_start(operation).await {
        tracing::error!(operation, %error, "Target Set start publish was not confirmed");
    }
}

#[derive(laravel::db::FromRow)]
struct StoredStart {
    id: i64,
    idempotency_fingerprint: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct StoredRoute {
    project_id: i64,
    domain: String,
    status: String,
    updated_at: String,
    web_root: String,
}

#[derive(laravel::db::FromRow)]
struct Checkout {
    project_id: i64,
    status: String,
    updated_at: String,
    checkout_path: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Association {
    instance_id: i64,
    position: i64,
    status: String,
}

async fn admit_once(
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
    let node = id(&capture, "node_id")?;
    let version = id(&capture, "operation_version")?;
    if !allows_serving(caller.id, node).await? {
        return Ok(Err(error(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "Node access is required.",
            json!({}),
        )));
    }
    let mut plan = capture["plan"].clone();
    let candidate = id(&plan, "instance_id")?;
    if route != id(&capture, "route_id")?
        || route != id(&plan, "route_id")?
        || plan["execution_secrets"] != json!([])
        || plan["route_target"]["plan"]["publish"]["site_nodes"] != json!([node])
    {
        return Err(invalid("route.engine_input_invalid"));
    }
    let steps = build(&plan)?;
    let desired_domain = text(&site(&plan)?["leaves"][0], "domain")?.to_owned();
    let captured_prior = text(&plan, "catalog_caddy_sha256")?;
    if captured_prior.len() != 64
        || !captured_prior
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(invalid("route.engine_input_invalid"));
    }
    let report = engine::node_report(node).await?;
    if !supported(&report, &steps) {
        return Ok(Err(conflict(
            "route.executor_unavailable",
            "The Node has not reported the required Route actions and features.",
        )));
    }

    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    // SQLite's write reservation serializes both environment owners, the Route,
    // the freshly rechecked associations, and the publication hold.
    tx.query("update routes set id=id where id=?")
        .bind(route)
        .statement()
        .await?;
    if let Some((key, fingerprint)) = keyed
        && let Some(existing) = tx
            .query("select id,idempotency_fingerprint from operations where kind=? and idempotency_key=?")
            .bind(KIND).bind(key).select_one_as::<StoredStart>().await?
    {
        if existing.idempotency_fingerprint.as_deref() != Some(fingerprint) {
            return Ok(Err(conflict("operation.idempotency_conflict",
                "This operation kind already has the Idempotency-Key with another target or input.")));
        }
        let answer = crate::firewall::operation_data(&mut tx, existing.id, true).await?;
        tx.commit().await?;
        return Ok(Ok((answer, None)));
    }
    let stored = tx
        .query(
            "select project_id,domain,status,updated_at,web_root from routes
         where id=? and node_id=? and kind='app' and provenance='explicit' and publication='private'
           and cluster_id is null and sites_published=1 and web_root is not null
           and replaces_route_id is null and replaced_by_route_id is null",
        )
        .bind(route)
        .bind(node)
        .select_one_as::<StoredRoute>()
        .await?;
    let Some(stored) = stored else {
        return Ok(Err(conflict(
            "route.publication_stale",
            "The Route changed during planning.",
        )));
    };
    if stored.status == "active" {
        return Ok(Err(conflict(
            "route.reconciliation_required",
            "The active Route cannot change until coordinated reconciliation is available.",
        )));
    }
    if stored.updated_at != text(&capture, "updated_at")?
        || stored.domain != desired_domain
        || !route_engine::valid_domain(&stored.domain)
        || capture
            .get("web_root")
            .is_some_and(|root| root != &stored.web_root)
    {
        return Ok(Err(conflict(
            "route.publication_stale",
            "The Route changed during planning.",
        )));
    }
    let target = tx.query(
        "select i.project_id,i.status,i.updated_at,i.checkout_path from instances i join nodes n on n.id=i.node_id
         where i.id=? and i.node_id=? and n.status='active' and n.platform='linux' and n.cluster_id is null
           and substr(?, -(length(n.tld)+1))='.'||n.tld
           and exists (select 1 from node_roles r where r.node_id=n.id and r.role='app-dev' and r.status='active')
           and not exists (select 1 from node_roles r where r.node_id=n.id and r.role='app-prod' and r.status='active')",
    ).bind(candidate).bind(node).bind(&stored.domain).select_one_as::<Checkout>().await?;
    let Some(target) = target else {
        return Ok(Err(conflict(
            "route.web_root_unsupported",
            "The checkout is outside the Route's development Node.",
        )));
    };
    if target.project_id != stored.project_id {
        return Ok(Err(conflict(
            "route.target_app_conflict",
            "The Route target must belong to the Route Project.",
        )));
    }
    if target.status != "active" {
        return Ok(Err(conflict(
            "route.target_inactive",
            "The Route target must be active.",
        )));
    }
    if !target
        .checkout_path
        .as_deref()
        .is_some_and(|path| path.starts_with('/'))
        || text(&plan, "instance_updated_at")? != target.updated_at
        || Some(text(&plan, "checkout_path")?) != target.checkout_path.as_deref()
    {
        return Ok(Err(conflict(
            "route.publication_stale",
            "The target checkout changed during planning.",
        )));
    }

    let prior = tx.query(
        "select t.instance_id,t.position,i.status from route_targets t join instances i on i.id=t.instance_id
         where t.route_id=? order by t.position,t.id",
    ).bind(route).select_as::<Association>().await?;
    let [old] = prior.as_slice() else {
        return Ok(Err(conflict(
            "env.owner_changed",
            "The Instance environment owner changed during the operation.",
        )));
    };
    if old.position != 0 || plan["previous_target_instance_ids"] != json!([old.instance_id]) {
        return Ok(Err(conflict(
            "env.owner_changed",
            "The Instance environment owner changed during the operation.",
        )));
    }
    if old.instance_id != candidate && old.status == "active" {
        return Ok(Err(conflict(
            "route.target_conflict",
            "The active prior Instance must remain associated with the Route.",
        )));
    }
    if tx
        .query("select id from operations where lock_key=?")
        .bind(format!("route:{route}"))
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Err(conflict(
            "operation.conflict",
            "An operation already holds the Route.",
        )));
    }

    if old.instance_id == candidate {
        // After a publish failure PHP leaves B bound. A may still serve, so carry
        // the previously admitted source revision into a retry of the same binding.
        let previous_guard: Option<String> = tx.query(
            "select json_extract(input,'$.retry_catalog_caddy_sha256') from operations
             where kind=? and target_id=? and status='failed' and json_extract(input,'$.instance_id')=?
             order by id desc limit 1",
        ).bind(KIND).bind(route).bind(candidate).scalar().await?;
        if let Some(digest) = previous_guard {
            plan["retry_catalog_caddy_sha256"] = json!(digest);
        }
    } else {
        plan["retry_catalog_caddy_sha256"] = json!(captured_prior);
    }
    let at = now();
    if old.instance_id != candidate {
        tx.query("delete from route_targets where route_id=?")
            .bind(route)
            .statement()
            .await?;
        tx.query("insert into route_targets (route_id,instance_id,position,created_at,updated_at) values (?,?,0,?,?)")
            .bind(route).bind(candidate).bind(&at).bind(&at).statement().await?;
        tx.query("update routes set updated_at=? where id=?")
            .bind(&at)
            .bind(route)
            .statement()
            .await?;
    }
    plan["caller_node_id"] = json!(caller.id);
    plan["write_nodes"] = json!([node]);
    let operation = tx.query(
        "insert into operations (operation_version,kind,target_type,target_id,node_id,lock_key,input,state,status,sequence,attempts,
          triggered_by,request_id,idempotency_key,idempotency_fingerprint,write_nodes,created_at,updated_at)
         values (?,?,'route',?,?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id",
    ).bind(version).bind(KIND).bind(route).bind(node).bind(format!("route:{route}")).bind(plan.to_string())
        .bind(request).bind(keyed.map(|(key,_)| key)).bind(keyed.map(|(_,fingerprint)| fingerprint))
        .bind(json!([node]).to_string()).bind(&at).bind(&at).insert_returning_id().await?
        .ok_or_else(|| invalid("route.operation_reserve_failed"))?;
    route_engine::bind(&mut tx, operation, &steps).await?;
    let wait = hold_conflict(&mut tx, operation, node).await?;
    if let Some(reason) = wait {
        // The owner and graph survive selection changes. The bound run ID is
        // published when the serving Node is acquired, so shared waiters see us.
        tx.query(
            "update operations set status='waiting', state=json_set(json_remove(state,'$.swamp_run_id'),
               '$.hold_nodes',json(?),'$.hold_wait_reason',?) where id=?",
        ).bind(json!([node]).to_string()).bind(reason).bind(operation).statement().await?;
    } else {
        take(&mut tx, operation, node, &at).await?;
    }
    let answer = crate::firewall::operation_data(&mut tx, operation, false).await?;
    tx.commit().await?;
    Ok(Ok((answer, wait.is_none().then_some(operation))))
}

fn supported(report: &Value, steps: &[Step]) -> bool {
    let has = |key: &str, value: &str| {
        report[key]
            .as_array()
            .is_some_and(|values| values.iter().any(|entry| entry == value))
    };
    has("features", "tls.csr_input")
        && has("features", route_caddy::FEATURE)
        && steps
            .iter()
            .filter(|step| step.node_id != 0)
            .all(|step| has("actions", &step.action))
}

async fn hold_conflict(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    node: i64,
) -> laravel::Result<Option<&'static str>> {
    let older = tx
        .query(
            "select id from operations where id < ? and status='waiting' and
          json_extract(state,'$.swamp_run_id') is null and
          exists (select 1 from json_each(state,'$.hold_nodes') where value=?) order by id limit 1",
        )
        .bind(operation)
        .bind(node)
        .scalar::<i64>()
        .await?;
    if older.is_some() {
        return Ok(Some("older_waiter"));
    }
    let held = tx
        .query(
            "select operation_id from route_publication_holds where node_id=? union all
         select operation_id from route_withdrawal_holds where node_id=? limit 1",
        )
        .bind(node)
        .bind(node)
        .scalar::<i64>()
        .await?;
    Ok(held.map(|_| "node_held"))
}

async fn take(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    node: i64,
    at: &str,
) -> laravel::Result<()> {
    tx.query(
        "insert into route_publication_holds (node_id,operation_id,created_at) values (?,?,?)",
    )
    .bind(node)
    .bind(operation)
    .bind(at)
    .statement()
    .await?;
    Ok(())
}

#[derive(laravel::db::FromRow)]
struct Waiter {
    id: i64,
    input: String,
}

/// Called by the Rust worker/reconciler. An older PHP waiter stays ahead and
/// a PHP promoter must leave a Rust-owned waiter to this worker.
pub(crate) async fn promote_waiters() -> laravel::Result<()> {
    let mut ready = vec![];
    {
        let _writer = engine::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        tx.query("update operations set id=id where kind=? and status='waiting'")
            .bind(KIND)
            .statement()
            .await?;
        let waiters = tx
            .query(
                "select id,input from operations where kind=? and status='waiting'
             and json_extract(state,'$.engine.owner')='rust' order by id",
            )
            .bind(KIND)
            .select_as::<Waiter>()
            .await?;
        for waiter in waiters {
            let input: Value = serde_json::from_str(&waiter.input)
                .map_err(|_| invalid("route.engine_input_invalid"))?;
            let [node] = list(&input["route_target"]["plan"]["publish"], "site_nodes")? else {
                return Err(invalid("route.single_node_required"));
            };
            let node = node
                .as_i64()
                .ok_or_else(|| invalid("route.engine_input_invalid"))?;
            if hold_conflict(&mut tx, waiter.id, node).await?.is_some() {
                continue;
            }
            let at = now();
            take(&mut tx, waiter.id, node, &at).await?;
            tx.query(
                "update operations set status='queued', sequence=sequence+1, updated_at=?,
                   state=json_set(json_remove(state,'$.hold_wait_reason'),'$.swamp_run_id',?)
                 where id=?",
            )
            .bind(&at)
            .bind(format!("engine-{}", waiter.id))
            .bind(waiter.id)
            .statement()
            .await?;
            ready.push(waiter.id);
        }
        tx.commit().await?;
    }
    for operation in ready {
        publish_start(operation).await;
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../tests/route_target_set/operation.rs"]
mod tests;
