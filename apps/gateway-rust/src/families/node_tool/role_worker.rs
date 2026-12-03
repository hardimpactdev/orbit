//! Private worker admission for host-backed Node role mutations.
//! Fetches extension Caddy contributions and renders every Caddy publication with StoredCatalog.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    process::Stdio,
    time::Duration,
};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{
    role_claim::{self, RemovalClaim},
    role_publication,
    role_workflow::{self, Identity, Kind},
};
use crate::{
    activity_http::{Answer, error, gateway_db},
    credential_admission::Replay,
    engine,
    firewall::{now, operation_data},
    public_http::operation_replay,
    route_publication::{
        caddy::ActivationOrigin,
        catalog::Config,
        certificates::{RoleCertificatePlan, capture_role_plan},
        contributions::Contributions,
    },
};

const MAX_CAPTURE_BYTES: usize = 8 * 1024 * 1024;
const VALID_HOST_ROLES: &[&str] = &[
    "gateway",
    "vpn",
    "router",
    "ingress",
    "app-dev",
    "app-prod",
    "metrics",
    "database",
    "websocket",
    "analytics",
    "ci-runner",
    "swamp",
];

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AnalyticsInput {
    pub(crate) postgres_process_id: i64,
    pub(crate) clickhouse_process_id: i64,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Add {
        node_id: i64,
        role: String,
        converge: bool,
        full: bool,
        analytics: Option<AnalyticsInput>,
    },
    Remove {
        node_id: i64,
        role: String,
        force: bool,
        purge_data: bool,
        offline: bool,
    },
    Relocate {
        node_id: i64,
        role: String,
        force: bool,
        from: Option<i64>,
    },
}

#[derive(Deserialize)]
struct CaddyConfigPayload {
    gateway_checkout: String,
    gateway_web: String,
    gateway_home: String,
    gateway_release_node: Option<i64>,
    websocket_port: u16,
}

impl CaddyConfigPayload {
    fn as_config(&self) -> Config<'_> {
        Config {
            gateway_checkout: &self.gateway_checkout,
            gateway_web: &self.gateway_web,
            gateway_home: Path::new(&self.gateway_home),
            gateway_release_node: self.gateway_release_node,
            websocket_port: self.websocket_port,
            activation: Some(ActivationOrigin {
                origin: "https://gateway.orbit",
                host: "gateway.orbit",
            }),
        }
    }
}

pub(crate) async fn commit(
    request_id: &str,
    _caller: i64,
    replay: Option<Replay>,
    input: Request,
) -> laravel::Result<Answer> {
    let (node_id, role, kind_name) = match &input {
        Request::Add {
            node_id,
            role,
            converge,
            ..
        } => (
            *node_id,
            role.as_str(),
            if *converge {
                "node.role_converge"
            } else {
                "node.role_add"
            },
        ),
        Request::Remove { node_id, role, .. } => (*node_id, role.as_str(), "node.role_remove"),
        Request::Relocate { node_id, role, .. } => (*node_id, role.as_str(), "node.role_relocate"),
    };
    if node_id < 1 || !VALID_HOST_ROLES.contains(&role) {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            "operation.admission_invalid",
            "The worker admission request is invalid.",
            json!({}),
        ));
    }

    if let Some(replay) = &replay {
        let mut tx = gateway_db()?.begin().await?;
        match operation_replay(&mut tx, kind_name, &replay.key, &replay.fingerprint).await? {
            Ok(Some(id)) => return accepted(&mut tx, id, true, request_id).await,
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
        tx.commit().await?;
    }

    // Stale router role removal coordinates with Cluster Router operations via the shared file lock.
    let _router_lock = if matches!(&input, Request::Remove { role, .. } if role == "router") {
        let cluster = gateway_db()?
            .query(
                "select cluster_id from node_roles where node_id = ? and role = 'router' limit 1",
            )
            .bind(node_id)
            .scalar::<Option<i64>>()
            .await?
            .flatten();
        if let Some(cluster_id) = cluster {
            let home = std::env::var_os("ORBIT_HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from("/var/lib/orbit"));
            match crate::families::cluster::lock_router(&home, cluster_id, Duration::from_secs(30))
                .await?
            {
                Ok(guard) => Some(guard),
                Err(answer) => return Ok(answer),
            }
        } else {
            None
        }
    } else {
        None
    };

    let capture = run_capture(&serde_json::to_value(&input)?).await?;
    if let Some(err) = capture.get("error").filter(|v| v.is_object()) {
        return Ok(parse_capture_error(err));
    }
    if capture["ok"] != true {
        return Ok(unavailable());
    }
    let caddy_config: CaddyConfigPayload =
        serde_json::from_value(capture["caddy_config"].clone()).map_err(|_| unavailable_err())?;

    let mut pub_nodes = BTreeSet::new();
    match &input {
        Request::Add { .. } => {
            collect_caddy_nodes(
                &capture["input"]["native_role"]["publications"],
                &mut pub_nodes,
            );
        }
        Request::Remove { .. } => {
            collect_caddy_nodes(&capture["input"]["intent"]["publications"], &mut pub_nodes);
        }
        Request::Relocate { .. } => {
            collect_caddy_nodes(&capture["input"]["intent"]["publications"], &mut pub_nodes);
            collect_caddy_nodes(
                &capture["input"]["intent"]["ingress"]["publications"],
                &mut pub_nodes,
            );
            collect_caddy_nodes(
                &capture["input"]["intent"]["source"]["publications"],
                &mut pub_nodes,
            );
        }
    }
    let mut contributions_by_node = BTreeMap::new();
    for pub_node in pub_nodes {
        let site_contributions = Contributions::read(pub_node).await?;
        contributions_by_node.insert(pub_node, site_contributions);
    }

    match input {
        Request::Add {
            node_id,
            role,
            converge,
            ..
        } => {
            commit_add(
                request_id,
                replay.as_ref(),
                node_id,
                &role,
                converge,
                capture,
                &caddy_config,
                &contributions_by_node,
            )
            .await
        }
        Request::Remove {
            node_id,
            role,
            purge_data,
            offline,
            ..
        } => {
            commit_remove(
                request_id,
                replay.as_ref(),
                node_id,
                &role,
                purge_data,
                offline,
                capture,
                &caddy_config,
                &contributions_by_node,
            )
            .await
        }
        Request::Relocate { node_id, role, .. } => {
            commit_relocate(
                request_id,
                replay.as_ref(),
                node_id,
                &role,
                capture,
                &caddy_config,
                &contributions_by_node,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn commit_add(
    request_id: &str,
    replay: Option<&Replay>,
    node_id: i64,
    role: &str,
    converge: bool,
    capture: Value,
    caddy_config: &CaddyConfigPayload,
    contributions: &BTreeMap<i64, Contributions>,
) -> laravel::Result<Answer> {
    let kind = if converge { Kind::Converge } else { Kind::Add };
    let cluster_id = capture["cluster_id"].as_i64();
    let placeholder_op = capture["placeholder_operation_id"]
        .as_i64()
        .unwrap_or(999_999_999);
    let mut full_input = capture["input"].clone();

    let mut tx = gateway_db()?.begin().await?;
    tx.query("update operations set sequence = sequence where 0")
        .statement()
        .await?;
    if let Some(replay) = replay {
        match operation_replay(&mut tx, kind.name(), &replay.key, &replay.fingerprint).await? {
            Ok(Some(id)) => return accepted(&mut tx, id, true, request_id).await,
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }

    let claim = match role_claim::claim_add(&mut tx, node_id, cluster_id, role, converge).await? {
        Ok(claim) => claim,
        Err(answer) => return Ok(answer),
    };
    let public_input = json!({"node_id": node_id, "role": role, "converge": converge});
    let reserved = match role_workflow::reserve(
        &mut tx,
        Identity {
            kind,
            node_id,
            request_id,
            key: replay.map(|r| r.key.as_str()),
            fingerprint: replay.map(|r| r.fingerprint.as_str()),
        },
        &public_input,
    )
    .await?
    {
        Ok(reserved) => reserved,
        Err(answer) => return Ok(answer),
    };

    full_input["_role"]["assignment_id"] = json!(claim.assignment_id);
    full_input["_role"]["created"] = json!(claim.created);
    full_input["native_role"]["assignment_id"] = json!(claim.assignment_id);
    if let Some(runtime) = full_input["_role"]["runtime"].as_object_mut()
        && runtime.contains_key("assignment_id")
    {
        runtime.insert("assignment_id".into(), json!(claim.assignment_id));
    }
    if let Some(candidate) = full_input["native_role"]["prometheus"]["candidate"].as_str() {
        let updated = candidate.replace(&placeholder_op.to_string(), &reserved.id.to_string());
        full_input["native_role"]["prometheus"]["candidate"] = json!(updated);
    }

    let certs = role_publication::RoleChange {
        node_id,
        role,
        removing: false,
    }
    .certificates(&mut tx, Path::new(&caddy_config.gateway_home))
    .await?;
    render_publications_caddy(
        &mut tx,
        &mut full_input["native_role"]["publications"],
        caddy_config.as_config(),
        &certs,
        contributions,
    )
    .await?;

    let id = reserved.bind(&mut tx, &full_input).await?;
    let reply = accepted(&mut tx, id, false, request_id).await?;
    tx.commit().await?;
    Ok(reply)
}

#[allow(clippy::too_many_arguments)]
async fn commit_remove(
    request_id: &str,
    replay: Option<&Replay>,
    node_id: i64,
    role: &str,
    purge_data: bool,
    offline: bool,
    capture: Value,
    caddy_config: &CaddyConfigPayload,
    contributions: &BTreeMap<i64, Contributions>,
) -> laravel::Result<Answer> {
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update operations set sequence = sequence where 0")
        .statement()
        .await?;
    if let Some(replay) = replay {
        match operation_replay(
            &mut tx,
            Kind::Remove.name(),
            &replay.key,
            &replay.fingerprint,
        )
        .await?
        {
            Ok(Some(id)) => return accepted(&mut tx, id, true, request_id).await,
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }

    let claim = match role_claim::claim_remove(&mut tx, node_id, role).await? {
        Ok(claim) => claim,
        Err(answer) => return Ok(answer),
    };
    let public_input =
        json!({"node_id": node_id, "role": role, "purge_data": purge_data, "offline": offline});

    if let RemovalClaim::RecordOnly { assignment_id } = claim {
        let hold = format!("node:{node_id}");
        if tx
            .query("select id from operations where lock_key = ? limit 1")
            .bind(&hold)
            .scalar::<i64>()
            .await?
            .is_some()
        {
            return Ok(error(
                StatusCode::CONFLICT,
                "operation.target_busy",
                "Another Operation owns this target.",
                json!({}),
            ));
        }
        if tx
            .query("select 1 from deprecated_operation_versions where kind=? and version=1")
            .bind(Kind::Remove.name())
            .scalar::<i64>()
            .await?
            .is_some()
        {
            return Ok(error(
                StatusCode::CONFLICT,
                "operation.version_deprecated",
                "This Gateway cannot admit the selected Operation version.",
                json!({}),
            ));
        }
        let at = now();
        let id = tx.query("insert into operations (operation_version,child_versions,kind,target_type,target_id,node_id,lock_key,input,state,
            status,sequence,attempts,triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
            values (1,'[]',?,'node',?,?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?) returning id")
            .bind(Kind::Remove.name()).bind(node_id).bind(node_id).bind(&hold)
            .bind(public_input.to_string()).bind(request_id)
            .bind(replay.map(|r| r.key.as_str())).bind(replay.map(|r| r.fingerprint.as_str()))
            .bind(&at).bind(&at)
            .insert_returning_id().await?.ok_or_else(|| engine::fail("Node role removal vanished"))?;
        crate::firewall_notices::operation(&mut tx, id, true, true).await?;
        tx.query("update nodes set converge_digests = null, converge_digests_full = 0, updated_at = ? where id = ?")
            .bind(&at).bind(node_id).statement().await?;
        tx.query("delete from node_roles where id = ?")
            .bind(assignment_id)
            .statement()
            .await?;
        let result = json!({"node_id": node_id, "assignment_id": assignment_id, "role": role, "role_removed": true, "offline": false});
        tx.query("update operations set status='succeeded', sequence=2, result=?, lock_key=null, started_at=?, finished_at=?, updated_at=? where id=?")
            .bind(result.to_string()).bind(&at).bind(&at).bind(&at).bind(id)
            .statement().await?;
        crate::firewall_notices::operation(&mut tx, id, false, true).await?;
        emit_node_updated(&mut tx, node_id).await?;
        let reply = accepted(&mut tx, id, false, request_id).await?;
        tx.commit().await?;
        return Ok(reply);
    }

    let RemovalClaim::Native { assignment_id } = claim else {
        unreachable!("RecordOnly returned above");
    };
    let mut full_input = capture["input"].clone();
    full_input["_role_remove"]["assignment_id"] = json!(assignment_id);
    full_input["intent"]["assignment_id"] = json!(assignment_id);
    let reserved = match role_workflow::reserve(
        &mut tx,
        Identity {
            kind: Kind::Remove,
            node_id,
            request_id,
            key: replay.map(|r| r.key.as_str()),
            fingerprint: replay.map(|r| r.fingerprint.as_str()),
        },
        &public_input,
    )
    .await?
    {
        Ok(reserved) => reserved,
        Err(answer) => return Ok(answer),
    };

    let certs = role_publication::RoleChange {
        node_id,
        role,
        removing: true,
    }
    .certificates(&mut tx, Path::new(&caddy_config.gateway_home))
    .await?;
    render_publications_caddy(
        &mut tx,
        &mut full_input["intent"]["publications"],
        caddy_config.as_config(),
        &certs,
        contributions,
    )
    .await?;

    let id = reserved.bind(&mut tx, &full_input).await?;
    let reply = accepted(&mut tx, id, false, request_id).await?;
    tx.commit().await?;
    Ok(reply)
}

async fn commit_relocate(
    request_id: &str,
    replay: Option<&Replay>,
    target_id: i64,
    role: &str,
    capture: Value,
    caddy_config: &CaddyConfigPayload,
    contributions: &BTreeMap<i64, Contributions>,
) -> laravel::Result<Answer> {
    let assignment_id = capture["assignment_id"]
        .as_i64()
        .ok_or_else(unavailable_err)?;
    let source_id = capture["source_node_id"]
        .as_i64()
        .ok_or_else(unavailable_err)?;
    let elect = capture["elect"] == true;
    let source_has_router = capture["source_has_router"] == true;
    let held_nodes: Vec<i64> = capture["held_nodes"]
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let mut full_input = capture["input"].clone();

    let mut tx = gateway_db()?.begin().await?;
    tx.query("update operations set sequence = sequence where 0")
        .statement()
        .await?;
    if let Some(replay) = replay {
        match operation_replay(
            &mut tx,
            "node.role_relocate",
            &replay.key,
            &replay.fingerprint,
        )
        .await?
        {
            Ok(Some(id)) => return accepted(&mut tx, id, true, request_id).await,
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }
    if tx
        .query("select 1 from deprecated_operation_versions where kind='node.role_relocate' and version=1")
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(error(
            StatusCode::CONFLICT,
            "operation.version_deprecated",
            "This Gateway cannot admit the selected Operation version.",
            json!({}),
        ));
    }
    if elect {
        let beside = tx
            .query(
                "select id from operations where kind in ('route.update','route.destroy')
                 and status in ('queued','running','waiting')
                 and json_extract(state,'$.engine.owner') = 'rust'
                 and json_extract(state,'$.swamp_run_id') = 'engine-' || id
                 order by id limit 1",
            )
            .scalar::<i64>()
            .await?;
        if let Some(id) = beside {
            return Ok(error(
                StatusCode::CONFLICT,
                "route.publication_held",
                "An engine-run Route update writes a Node of this Route write.",
                json!({"operation_id": id}),
            ));
        }
    }

    let at = now();
    let public_input = json!({"node_id": target_id, "role": role, "source_node_id": source_id});
    let id = tx.query("insert into operations
        (operation_version,child_versions,kind,target_type,target_id,node_id,lock_key,input,state,
         status,sequence,attempts,triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (1,'[]','node.role_relocate','node',?,?,null,?,'[]','queued',1,0,'operator',?,?,?,?,?) returning id")
        .bind(target_id).bind(target_id).bind(public_input.to_string())
        .bind(request_id)
        .bind(replay.map(|r| r.key.as_str())).bind(replay.map(|r| r.fingerprint.as_str()))
        .bind(&at).bind(&at)
        .insert_returning_id().await?.ok_or_else(|| engine::fail("Role relocation admission vanished"))?;
    crate::firewall_notices::operation(&mut tx, id, true, true).await?;

    if role == "ingress" && !held_nodes.is_empty() {
        for &held_node in &held_nodes {
            if crate::route_publication::held(&mut tx, held_node).await? {
                return Ok(error(
                    StatusCode::CONFLICT,
                    "route.publication_held",
                    "A Route write holds a Node needed for Ingress relocation. Run the move again once it ends.",
                    json!({}),
                ));
            }
        }
        for &held_node in &held_nodes {
            crate::route_publication::acquire(&mut tx, id, held_node, &at).await?;
        }
    }

    let current_status = tx
        .query("select status from node_roles where id = ?")
        .bind(assignment_id)
        .scalar::<String>()
        .await?;
    if current_status.as_deref() == Some("active") {
        tx.query("update node_roles set node_id = ?, updated_at = ? where id = ?")
            .bind(target_id)
            .bind(&at)
            .bind(assignment_id)
            .statement()
            .await?;
    } else {
        tx.query("update node_roles set node_id = ?, status = 'provisioning', failed_step = null, error_code = null, updated_at = ? where id = ?")
            .bind(target_id)
            .bind(&at)
            .bind(assignment_id)
            .statement()
            .await?;
    }

    let certs = capture_role_plan(
        &mut tx,
        Path::new(&caddy_config.gateway_home),
        target_id,
        role,
        Some(source_id),
        false,
    )
    .await?;
    let cfg = caddy_config.as_config();
    render_publications_caddy(
        &mut tx,
        &mut full_input["intent"]["publications"],
        cfg,
        &certs,
        contributions,
    )
    .await?;
    if full_input["intent"]["ingress"].is_object() {
        render_publications_caddy(
            &mut tx,
            &mut full_input["intent"]["ingress"]["publications"],
            cfg,
            &certs,
            contributions,
        )
        .await?;
    }
    if full_input["intent"]["source"].is_object() {
        render_publications_caddy(
            &mut tx,
            &mut full_input["intent"]["source"]["publications"],
            cfg,
            &certs,
            contributions,
        )
        .await?;
    }

    tx.query("update operations set input=?, sequence=sequence+1, updated_at=? where id=?")
        .bind(full_input.to_string())
        .bind(&at)
        .bind(id)
        .statement()
        .await?;
    crate::firewall_notices::operation(&mut tx, id, false, false).await?;

    let mut rust_bound = false;
    if elect
        && !source_has_router
        && let Some(address) = capture["target_address"].as_str()
    {
        rust_bound =
            try_bind_rust_relocate(&mut tx, id, &mut full_input, address, &held_nodes, &at).await?;
    }
    if !rust_bound {
        crate::firewall_swamp::start(&mut tx, id, target_id, Some("operation-node-role-relocate"))
            .await?;
    }

    let reply = accepted(&mut tx, id, false, request_id).await?;
    tx.commit().await?;
    if rust_bound && let Err(error) = engine::publish_start(id).await {
        tracing::error!(operation = id, %error, "Role relocation start was not confirmed");
    }
    Ok(reply)
}

async fn try_bind_rust_relocate(
    tx: &mut AnyTransaction<'_>,
    operation_id: i64,
    full_input: &mut Value,
    address: &str,
    held_nodes: &[i64],
    at: &str,
) -> laravel::Result<bool> {
    let manifest_input = json!({"intent": full_input["intent"], "address": address});
    let Ok(laravel::axum::Json(manifest)) =
        super::role_relocate::worker::describe(laravel::axum::Json(manifest_input)).await
    else {
        return Ok(false);
    };
    let Some(steps) = manifest["steps"].as_array().filter(|s| !s.is_empty()) else {
        return Ok(false);
    };

    let mut reqs: BTreeMap<i64, (BTreeSet<String>, BTreeSet<String>)> = BTreeMap::new();
    for step in steps {
        let Some(node) = step["node"].as_i64() else {
            return Ok(false);
        };
        if node == 0 {
            continue;
        }
        if !held_nodes.contains(&node) {
            return Ok(false);
        }
        let entry = reqs.entry(node).or_default();
        if let Some(action) = step["action"].as_str() {
            entry.0.insert(action.to_owned());
        }
        if let Some(features) = step["features"].as_array() {
            for feature in features.iter().filter_map(Value::as_str) {
                entry.1.insert(feature.to_owned());
            }
        }
    }
    if let Some(pubs) = full_input["intent"]["publications"].as_array() {
        for publication in pubs {
            let Some(node) = publication["node_id"].as_i64() else {
                return Ok(false);
            };
            let Some(entry) = reqs.get_mut(&node) else {
                return Ok(false);
            };
            entry.1.insert("file.read_content".to_owned());
        }
    }
    for (node, (actions, features)) in &reqs {
        let Ok(report) = engine::node_report(*node).await else {
            return Ok(false);
        };
        let node_actions = report["actions"].as_array();
        let node_features = report["features"].as_array();
        if !actions
            .iter()
            .all(|a| node_actions.is_some_and(|list| list.contains(&json!(a))))
            || !features
                .iter()
                .all(|f| node_features.is_some_and(|list| list.contains(&json!(f))))
        {
            return Ok(false);
        }
    }

    let Some(assignment_id) = full_input["intent"]["assignment_id"].as_i64() else {
        return Ok(false);
    };
    let fence = format!("node_role_relocate:{assignment_id}");
    if tx
        .query("select id from operations where lock_key = ? limit 1")
        .bind(&fence)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(false);
    }

    full_input["_relocate"]["target_address"] = json!(address);
    let now_ms = laravel::time::Timestamp::now().as_millisecond();
    let budget_seconds: i64 = 1800;
    let state = json!({
        "swamp_run_id": format!("engine-{operation_id}"),
        "engine": {
            "owner": "rust",
            "start_pending": true,
            "admitted_ms": now_ms,
            "budget_seconds": budget_seconds,
            "deadline_ms": now_ms + 1000 * budget_seconds,
            "receipt_plan": {
                "kind": "node.role_relocate",
                "revision": super::role_relocate::worker::PLAN,
                "fence": fence,
                "holds": held_nodes,
            }
        }
    });
    tx.query("update operations set lock_key=?, input=?, state=?, sequence=sequence+1, updated_at=? where id=?")
        .bind(&fence).bind(full_input.to_string()).bind(state.to_string()).bind(at).bind(operation_id)
        .statement().await?;
    crate::firewall_notices::operation(tx, operation_id, false, false).await?;
    for step in steps {
        tx.query("insert into operation_engine_steps
            (operation_id,name,node_id,target,action,after,budget_ms,resend_ms,success,status,sends,created_at,updated_at)
            values (?,?,?,?,?,?,?,?,?,'pending',0,?,?)")
            .bind(operation_id)
            .bind(step["name"].as_str().unwrap_or_default())
            .bind(step["node"].as_i64().unwrap_or(0))
            .bind(step["target"].as_str().unwrap_or("host"))
            .bind(step["action"].as_str().unwrap_or_default())
            .bind(step["after"].to_string())
            .bind(step["budget_ms"].as_i64().unwrap_or(60_000))
            .bind(step["resend_ms"].as_i64().unwrap_or(15_000))
            .bind(step["success"].as_str().unwrap_or("applied"))
            .bind(at).bind(at)
            .statement().await?;
    }
    Ok(true)
}

fn collect_caddy_nodes(publications: &Value, nodes: &mut BTreeSet<i64>) {
    let Some(entries) = publications.as_array() else {
        return;
    };
    for entry in entries {
        if !entry["after"]["caddy"].is_null()
            && let Some(node_id) = entry["node_id"].as_i64()
            && node_id > 0
        {
            nodes.insert(node_id);
        }
    }
}

async fn render_publications_caddy(
    tx: &mut AnyTransaction<'_>,
    publications: &mut Value,
    config: Config<'_>,
    certs: &RoleCertificatePlan,
    contributions: &BTreeMap<i64, Contributions>,
) -> laravel::Result<()> {
    let Some(entries) = publications.as_array_mut() else {
        return Ok(());
    };
    for entry in entries {
        if entry["after"]["caddy"].is_null() {
            continue;
        }
        let Some(pub_node) = entry["node_id"].as_i64() else {
            continue;
        };
        let Some(site_contributions) = contributions.get(&pub_node) else {
            return Err(unavailable_err());
        };
        let cloned = Contributions::from_provider(
            pub_node,
            &serde_json::to_vec(site_contributions).map_err(|_| unavailable_err())?,
        )?;
        let catalog = role_publication::catalog(tx, pub_node, config, cloned).await?;
        let rendered =
            catalog.render(catalog.routes(), &catalog.certificates.prospective(certs))?;
        entry["after"]["caddy"] = rendered;
    }
    Ok(())
}

async fn emit_node_updated(tx: &mut AnyTransaction<'_>, node_id: i64) -> laravel::Result<()> {
    let snapshot = tx
        .query(
            "select json_object('id', nodes.id, 'primary_agent', primary_agent,
                'assignments', json((select json_group_array(json_object(
                    'id', id, 'role', role, 'status', status, 'failed_step', failed_step, 'error_code', error_code))
                    from node_roles where node_id = nodes.id)))
            from nodes where id = ?",
        )
        .bind(node_id)
        .scalar::<String>()
        .await?
        .ok_or_else(|| engine::fail("Node snapshot vanished"))?;
    if crate::broadcast_stage::enabled() {
        tx.query(
            "insert into rust_broadcast_outbox (event, channel, snapshot) values ('node.updated', 'orbit', ?)",
        )
        .bind(snapshot)
        .statement()
        .await?;
    } else {
        tx.query(
            "insert into rust_firewall_notices (type, fleet, notice) values ('node.updated', 1, ?)",
        )
        .bind(snapshot)
        .statement()
        .await?;
    }
    Ok(())
}

async fn run_capture(payload: &Value) -> laravel::Result<Value> {
    let path = std::env::var_os("ORBIT_RUST_CADDY_PROVIDER").ok_or_else(unavailable_err)?;
    let php = std::env::var_os("ORBIT_RUST_CADDY_PHP").ok_or_else(unavailable_err)?;
    let mut child = tokio::process::Command::new(php)
        .arg(path)
        .arg("node-role-capture")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| unavailable_err())?;
    let body = serde_json::to_vec(payload)?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&body)
            .await
            .map_err(|_| unavailable_err())?;
    }
    let stdout = child.stdout.take().ok_or_else(unavailable_err)?;
    let bytes = tokio::time::timeout(Duration::from_secs(15), async {
        let mut out = Vec::new();
        stdout
            .take(MAX_CAPTURE_BYTES as u64 + 1)
            .read_to_end(&mut out)
            .await?;
        if out.len() > MAX_CAPTURE_BYTES || !child.wait().await?.success() {
            return Err(std::io::Error::other("Node role capture failed"));
        }
        Ok(out)
    })
    .await
    .map_err(|_| unavailable_err())?
    .map_err(|_| unavailable_err())?;
    serde_json::from_slice(&bytes).map_err(|_| unavailable_err())
}

fn parse_capture_error(err: &Value) -> Answer {
    let status = err["status"]
        .as_u64()
        .and_then(|s| u16::try_from(s).ok())
        .and_then(|s| StatusCode::from_u16(s).ok())
        .unwrap_or(StatusCode::UNPROCESSABLE_ENTITY);
    let code = err["code"].as_str().unwrap_or("validation.failed");
    let message = err["message"]
        .as_str()
        .unwrap_or("The request could not be admitted.");
    let details = err
        .get("details")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| json!({}));
    (
        status,
        json!({"error": {"code": code, "message": message, "details": details}}),
        None,
    )
}

async fn accepted(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    replay: bool,
    request_id: &str,
) -> laravel::Result<Answer> {
    let data = operation_data(tx, id, replay).await?;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request_id}}),
        None,
    ))
}

fn unavailable() -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "node_roles.gateway_unavailable",
        "The Gateway could not reach the handler for this family.",
        json!({}),
    )
}

fn unavailable_err() -> laravel::Error {
    laravel::abort_with(503, "node_roles.gateway_unavailable")
}
