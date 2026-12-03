//! Private worker admission for Cluster Router set and unset.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{
    admission::{self, SetTopology, UnsetTopology},
    publication, workflow,
};
use crate::{
    activity_http::{Answer, error, gateway_db},
    credential_admission::Replay,
    engine,
    firewall::{now, operation_data},
    public_http::operation_replay,
    route_publication::{
        caddy::RouteSite,
        catalog::{Config, StoredCatalog},
        contributions::Contributions,
    },
};

const MAX_CAPTURE_BYTES: usize = 8 * 1024 * 1024;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Set { cluster_id: i64, node_id: i64 },
    Unset { cluster_id: i64 },
}

#[derive(Deserialize)]
struct CaptureError {
    status: u16,
    code: String,
    message: String,
    #[serde(default)]
    details: Value,
}

#[derive(Deserialize)]
struct CaddyConfigPayload {
    gateway_checkout: String,
    gateway_web: String,
    gateway_home: String,
    gateway_release_node: Option<i64>,
    websocket_port: u16,
}

#[derive(Deserialize)]
struct CaptureReply {
    ok: Option<bool>,
    error: Option<CaptureError>,
    cluster_id: Option<i64>,
    node_id: Option<i64>,
    input: Option<Value>,
    rust_plan: Option<Map<String, Value>>,
    caddy_config: Option<CaddyConfigPayload>,
}

struct RenderedCaddy {
    before: Option<Value>,
    prepared: Option<Value>,
    after: Option<Value>,
}

pub(crate) async fn admit(
    request_id: &str,
    replay: Option<&Replay>,
    request: Request,
) -> laravel::Result<Answer> {
    let cluster_id = match &request {
        Request::Set { cluster_id, .. } | Request::Unset { cluster_id } => *cluster_id,
    };
    let orbit_home = std::env::var_os("ORBIT_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/orbit"));
    let _guard =
        match admission::lock_router(&orbit_home, cluster_id, Duration::from_secs(30)).await? {
            Ok(guard) => guard,
            Err(answer) => return Ok(answer),
        };

    let capture_payload = match &request {
        Request::Set {
            cluster_id,
            node_id,
        } => json!({
            "action": "set",
            "cluster_id": cluster_id,
            "node_id": node_id,
        }),
        Request::Unset { cluster_id } => json!({
            "action": "unset",
            "cluster_id": cluster_id,
        }),
    };
    let capture = match run_capture(&capture_payload).await? {
        Ok(capture) => capture,
        Err(answer) => return Ok(answer),
    };
    let mut input = capture
        .input
        .ok_or_else(|| engine::fail("cluster router capture omitted input"))?;
    let caddy_cfg = capture
        .caddy_config
        .ok_or_else(|| engine::fail("cluster router capture omitted caddy_config"))?;

    // Fetch extension Caddy sites for every rendered participant BEFORE opening the SQLite writer.
    let render_nodes = rendered_node_ids(&input);
    let mut contributions = BTreeMap::new();
    for node_id in &render_nodes {
        contributions.insert(*node_id, Contributions::read(*node_id).await?);
    }

    let kind = match request {
        Request::Set { .. } => "cluster.router_set",
        Request::Unset { .. } => "cluster.router_unset",
    };

    let mut tx = gateway_db()?.begin().await?;
    tx.query("update clusters set id = id where id = ?")
        .bind(cluster_id)
        .statement()
        .await?;

    if let Some(replay) = replay {
        match operation_replay(&mut tx, kind, &replay.key, &replay.fingerprint).await? {
            Ok(Some(id)) => {
                let data = operation_data(&mut tx, id, true).await?;
                tx.commit().await?;
                return Ok((
                    StatusCode::ACCEPTED,
                    json!({"data": data, "meta": {"request_id": request_id}}),
                    None,
                ));
            }
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }

    let (target_node_id, candidate_role_id, unset) = match request {
        Request::Set {
            cluster_id,
            node_id,
        } => {
            let topology: SetTopology =
                match admission::claim_set(&mut tx, cluster_id, node_id).await? {
                    Ok(topology) => topology,
                    Err(answer) => return Ok(answer),
                };
            input["candidate_role_id"] = json!(topology.candidate_role_id);
            if let Some(candidate) = input["cluster_router"]["candidate"].as_object_mut() {
                candidate.insert("assignment_id".into(), json!(topology.candidate_role_id));
            }
            (topology.node_id, Some(topology.candidate_role_id), false)
        }
        Request::Unset { cluster_id } => {
            let topology: UnsetTopology =
                match admission::capture_unset(&mut tx, cluster_id).await? {
                    Ok(topology) => topology,
                    Err(answer) => return Ok(answer),
                };
            (capture.node_id.unwrap_or(topology.root_node_id), None, true)
        }
    };

    // Render every participant's before/prepared/after Caddyfile in Rust with StoredCatalog
    // and the worker-fetched extension site contributions.
    let config = Config {
        gateway_checkout: &caddy_cfg.gateway_checkout,
        gateway_web: &caddy_cfg.gateway_web,
        gateway_home: Path::new(&caddy_cfg.gateway_home),
        gateway_release_node: caddy_cfg.gateway_release_node,
        websocket_port: caddy_cfg.websocket_port,
        activation: None,
    };
    let rendered = render_participants(
        &mut tx,
        cluster_id,
        candidate_role_id,
        unset,
        &render_nodes,
        &contributions,
        config,
    )
    .await?;
    apply_rendered_caddy(&mut input, &rendered);

    let key = replay.map(|r| r.key.as_str());
    let fingerprint = replay.map(|r| r.fingerprint.as_str());
    let bound_cluster = capture.cluster_id.unwrap_or(cluster_id);

    let (operation_id, publish_engine) = if !unset && let Some(plan) = capture.rust_plan.as_ref() {
        match admit_rust_set(
            &mut tx,
            bound_cluster,
            target_node_id,
            request_id,
            key,
            fingerprint,
            &input,
            plan,
        )
        .await?
        {
            Ok(id) => (id, true),
            Err(answer) => return Ok(answer),
        }
    } else {
        match workflow::admit_native(
            &mut tx,
            &workflow::NativeAdmission {
                cluster: bound_cluster,
                node: target_node_id,
                request_id,
                key,
                fingerprint,
                input: &input,
                unset,
            },
        )
        .await?
        {
            Ok(id) => (id, false),
            Err(answer) => return Ok(answer),
        }
    };

    let data = operation_data(&mut tx, operation_id, false).await?;
    tx.commit().await?;

    if publish_engine && let Err(err) = engine::publish_start(operation_id).await {
        tracing::error!(operation = operation_id, %err, "Cluster Router engine start publish failed");
    }

    Ok((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request_id}}),
        None,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn admit_rust_set(
    tx: &mut AnyTransaction<'_>,
    cluster: i64,
    node: i64,
    request_id: &str,
    key: Option<&str>,
    fingerprint: Option<&str>,
    input: &Value,
    plan: &Map<String, Value>,
) -> laravel::Result<Result<i64, Answer>> {
    if tx
        .query("select 1 from deprecated_operation_versions where kind = 'cluster.router_set' and version = 1")
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "operation.version_deprecated",
            "This Gateway cannot admit the selected Operation version.",
            json!({}),
        )));
    }
    let at = now();
    let lock = format!("cluster_router:{cluster}");
    let id = tx
        .query(
            "insert into operations
             (operation_version,child_versions,kind,target_type,target_id,node_id,lock_key,input,state,
              status,sequence,attempts,triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
             values (1,'[]','cluster.router_set','cluster_router',?,?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?) returning id",
        )
        .bind(cluster)
        .bind(node)
        .bind(&lock)
        .bind(input.to_string())
        .bind(request_id)
        .bind(key)
        .bind(fingerprint)
        .bind(&at)
        .bind(&at)
        .insert_returning_id()
        .await?
        .ok_or_else(|| engine::fail("Cluster Router rust admission vanished"))?;

    if crate::route_publication::held(tx, node).await? {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "cluster.router_transition_conflict",
            "A Route publication owns the candidate Node.",
            json!({}),
        )));
    }
    crate::route_publication::acquire(tx, id, node, &at).await?;
    crate::firewall_notices::operation(tx, id, true, true).await?;

    let order: Vec<&str> = plan.keys().map(String::as_str).collect();
    let state = json!({
        "engine": {"owner": "rust", "plan": "receipt_plan", "order": order, "steps": plan},
        "swamp_run_id": format!("engine-{id}"),
    });
    tx.query(
        "update operations set state = ?, sequence = sequence + 1, updated_at = ? where id = ?",
    )
    .bind(state.to_string())
    .bind(&at)
    .bind(id)
    .statement()
    .await?;
    for step in &order {
        tx.query(
            "insert into operation_engine_steps (operation_id, step, node_id, status, sends, created_at, updated_at)
             values (?, ?, ?, 'pending', 0, ?, ?)",
        )
        .bind(id)
        .bind(*step)
        .bind(node)
        .bind(&at)
        .bind(&at)
        .statement()
        .await?;
    }
    Ok(Ok(id))
}

fn rendered_node_ids(input: &Value) -> Vec<i64> {
    let mut ids = Vec::new();
    let Some(renders) = input["renders"].as_object() else {
        return ids;
    };
    for (key, row) in renders {
        if let Ok(id) = key.parse::<i64>()
            && (row["before"].is_string()
                || row["prepared"].is_string()
                || row["caddy"].is_string())
        {
            ids.push(id);
        }
    }
    ids.sort_unstable();
    ids
}

async fn render_participants(
    tx: &mut AnyTransaction<'_>,
    cluster_id: i64,
    candidate_role_id: Option<i64>,
    unset: bool,
    node_ids: &[i64],
    contributions: &BTreeMap<i64, Contributions>,
    config: Config<'_>,
) -> laravel::Result<BTreeMap<i64, RenderedCaddy>> {
    let mut before_catalogs = BTreeMap::new();
    for &node_id in node_ids {
        let Some(contribs) = contributions.get(&node_id).cloned() else {
            continue;
        };
        before_catalogs.insert(
            node_id,
            publication::catalog(tx, node_id, config, contribs).await?,
        );
    }

    tx.query("SAVEPOINT rust_cluster_router_after")
        .statement()
        .await?;
    let after_result: laravel::Result<BTreeMap<i64, StoredCatalog<'_>>> = async {
        if unset {
            tx.query("delete from node_roles where cluster_id = ? and role = 'router'")
                .bind(cluster_id)
                .statement()
                .await?;
        } else if let Some(candidate_id) = candidate_role_id {
            tx.query("delete from node_roles where cluster_id = ? and role = 'router' and id != ?")
                .bind(cluster_id)
                .bind(candidate_id)
                .statement()
                .await?;
            tx.query(
                "update node_roles set status = 'active', failed_step = null, error_code = null where id = ?",
            )
            .bind(candidate_id)
            .statement()
            .await?;
        }
        let mut catalogs = BTreeMap::new();
        for &node_id in node_ids {
            let Some(contribs) = contributions.get(&node_id).cloned() else {
                continue;
            };
            catalogs.insert(
                node_id,
                publication::catalog(tx, node_id, config, contribs).await?,
            );
        }
        Ok(catalogs)
    }
    .await;
    tx.query("ROLLBACK TO SAVEPOINT rust_cluster_router_after")
        .statement()
        .await?;
    tx.query("RELEASE SAVEPOINT rust_cluster_router_after")
        .statement()
        .await?;
    let after_catalogs = after_result?;

    let mut out = BTreeMap::new();
    for &node_id in node_ids {
        let Some(before_cat) = before_catalogs.get(&node_id) else {
            continue;
        };
        let Some(after_cat) = after_catalogs.get(&node_id) else {
            continue;
        };
        let prepared_routes = merge_prepared_routes(before_cat.routes(), after_cat.routes());
        let before_val = before_cat.render_stored()?;
        let after_val = after_cat.render_stored()?;
        let prepared_val = if unset {
            before_cat.render(&prepared_routes, &before_cat.certificates)?
        } else {
            after_cat.render(&prepared_routes, &after_cat.certificates)?
        };
        let _ = (
            before_val["content"].as_str(),
            after_val["content"].as_str(),
        );
        out.insert(
            node_id,
            RenderedCaddy {
                before: before_val["content"].is_string().then_some(before_val),
                prepared: prepared_val["content"].is_string().then_some(prepared_val),
                after: after_val["content"].is_string().then_some(after_val),
            },
        );
    }
    Ok(out)
}

fn merge_prepared_routes(before: &[RouteSite], after: &[RouteSite]) -> Vec<RouteSite> {
    let mut merged: Vec<RouteSite> = before.to_vec();
    for site in after {
        let key = (site.node_id, site.domain.as_str(), site.public_listener);
        if let Some(slot) = merged.iter_mut().find(|existing| {
            (
                existing.node_id,
                existing.domain.as_str(),
                existing.public_listener,
            ) == key
        }) {
            *slot = site.clone();
        } else {
            merged.push(site.clone());
        }
    }
    merged
}

fn apply_rendered_caddy(input: &mut Value, rendered: &BTreeMap<i64, RenderedCaddy>) {
    let mut artifact_updates: BTreeMap<usize, Value> = BTreeMap::new();
    if let Some(publications) = input["route_mutations"]["forward"]["publications"].as_array() {
        for pub_row in publications {
            let Some(node_id) = pub_row["node_id"].as_i64() else {
                continue;
            };
            let Some(node_rendered) = rendered.get(&node_id) else {
                continue;
            };
            for (state_key, value) in [
                ("before", &node_rendered.before),
                ("prepared", &node_rendered.prepared),
                ("withdrawn", &node_rendered.after),
                ("after", &node_rendered.after),
            ] {
                if let (Some(idx), Some(val)) = (
                    pub_row[state_key]["caddy"].as_u64().map(|v| v as usize),
                    value.as_ref(),
                ) {
                    artifact_updates.insert(idx, val.clone());
                }
            }
        }
    }
    if let Some(artifacts) = input["route_mutations"]["artifacts"]["caddy"].as_array_mut() {
        for (idx, val) in artifact_updates {
            if let Some(slot) = artifacts.get_mut(idx) {
                *slot = val;
            }
        }
    }
    if let Some(renders) = input["renders"].as_object_mut() {
        for (&node_id, node_rendered) in rendered {
            let Some(row) = renders
                .get_mut(&node_id.to_string())
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            if row.get("before").is_some_and(Value::is_string)
                && let Some(content) = node_rendered
                    .before
                    .as_ref()
                    .and_then(|v| v["content"].as_str())
            {
                row.insert("before".into(), json!(content));
            }
            if row.get("prepared").is_some_and(Value::is_string)
                && let Some(content) = node_rendered
                    .prepared
                    .as_ref()
                    .and_then(|v| v["content"].as_str())
            {
                row.insert("prepared".into(), json!(content));
            }
            if row.get("caddy").is_some_and(Value::is_string)
                && let Some(content) = node_rendered
                    .after
                    .as_ref()
                    .and_then(|v| v["content"].as_str())
            {
                row.insert("caddy".into(), json!(content));
            }
        }
    }
    for (phase, pick) in [("publish", 1usize), ("retire", 2usize), ("restore", 0usize)] {
        if let Some(entries) = input["cluster_router_plan"][phase]["caddy"].as_array_mut() {
            for entry in entries {
                let Some(node_id) = entry["node_id"].as_i64() else {
                    continue;
                };
                let Some(node_rendered) = rendered.get(&node_id) else {
                    continue;
                };
                let chosen = match pick {
                    0 => node_rendered.before.as_ref(),
                    1 => node_rendered.prepared.as_ref(),
                    _ => node_rendered.after.as_ref(),
                };
                if let Some(content) = chosen.and_then(|v| v["content"].as_str()) {
                    entry["content"] = json!(content);
                }
            }
        }
    }
}

async fn run_capture(payload: &Value) -> laravel::Result<Result<CaptureReply, Answer>> {
    let provider = std::env::var_os("ORBIT_RUST_CADDY_PROVIDER")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| engine::fail("ORBIT_RUST_CADDY_PROVIDER is not configured"))?;
    let php = std::env::var_os("ORBIT_RUST_CADDY_PHP")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from("/usr/bin/php"));
    let mut command = tokio::process::Command::new(php);
    command
        .arg(provider)
        .arg("cluster-router-capture")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(checkout) = std::env::var_os("ORBIT_GATEWAY_CHECKOUT").filter(|v| !v.is_empty()) {
        command.current_dir(checkout);
    }
    let mut child = command.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&serde_json::to_vec(payload)?).await?;
        stdin.shutdown().await?;
    }
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| engine::fail("cluster-router-capture stdout unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| engine::fail("cluster-router-capture stderr unavailable"))?;
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut stdout_take = stdout.take(MAX_CAPTURE_BYTES as u64 + 1);
    let mut stderr_take = stderr.take(65536);
    let status = tokio::time::timeout(CAPTURE_TIMEOUT, async {
        let (_, _, status) = tokio::try_join!(
            stdout_take.read_to_end(&mut out),
            stderr_take.read_to_end(&mut err),
            child.wait()
        )?;
        Ok::<_, std::io::Error>(status)
    })
    .await
    .map_err(|_| engine::fail("cluster-router-capture timed out"))??;
    if !status.success() || out.len() > MAX_CAPTURE_BYTES {
        let msg = String::from_utf8_lossy(&err);
        tracing::error!(status = %status, stderr = %msg, "cluster-router-capture failed");
        return Err(engine::fail("cluster-router-capture failed"));
    }
    let reply: CaptureReply = serde_json::from_slice(&out)?;
    if let Some(err) = reply.error {
        let code = StatusCode::from_u16(err.status).unwrap_or(StatusCode::CONFLICT);
        let details = if err.details.is_null() {
            json!({})
        } else {
            err.details
        };
        return Ok(Err((
            code,
            json!({"error": {"code": err.code, "message": err.message, "details": details}}),
            None,
        )));
    }
    if reply.ok != Some(true) {
        return Err(engine::fail(
            "cluster-router-capture returned unexpected shape",
        ));
    }
    Ok(Ok(reply))
}
