//! Private worker admission for Tool and APT repository Operations.
use std::{collections::BTreeMap, process::Stdio, time::Duration};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::{
    activity_http::{Answer, error, gateway_db},
    credential_admission::Replay,
    engine,
    firewall::{now, operation_data},
    public_http::operation_replay,
};

const MAX_CAPTURE_BYTES: usize = 8 * 1024 * 1024;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(20);
const OPERATION_ID_PLACEHOLDER: &str = "__ORBIT_OP_ID__";

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    AptRepositoryAdd {
        node_id: i64,
        name: String,
        definition: Map<String, Value>,
    },
    Install {
        node_id: i64,
        manager: String,
        package: String,
        version_constraint: Option<String>,
        repository: Option<String>,
        desired_version: Option<String>,
    },
    Update {
        tool_id: i64,
        repository: Option<String>,
        desired_version: Option<String>,
    },
    Remove {
        tool_id: i64,
    },
    Converge {
        node_id: i64,
        tool_ids: Option<Vec<i64>>,
    },
}

impl Request {
    fn requested_kind(&self) -> &'static str {
        match self {
            Self::AptRepositoryAdd { .. } => "tool.apt_repository_add",
            Self::Install { .. } => "tool.install",
            Self::Update { .. } => "tool.update",
            Self::Remove { .. } => "tool.remove",
            Self::Converge { .. } => "tool.converge",
        }
    }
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
struct UpsertAptRepo {
    id: Option<i64>,
    node_id: i64,
    name: String,
    definition: Value,
    status: String,
    error_code: Option<String>,
}

#[derive(Deserialize)]
struct EnsureAptRepo {
    temp_id: i64,
    node_id: i64,
    name: String,
    definition: Value,
    status: String,
    error_code: Option<String>,
}

#[derive(Deserialize)]
struct CreateManager {
    node_id: i64,
    name: String,
    status: String,
}

#[derive(Deserialize)]
struct CreateTool {
    node_id: i64,
    manager_id: Option<i64>,
    package: String,
    version_constraint: Option<String>,
    desired_version: Option<String>,
    apt_repository_id: Option<i64>,
    status: String,
}

#[derive(Deserialize)]
struct UpdateTool {
    id: i64,
    desired_version: Option<String>,
    version_constraint: Option<String>,
    apt_repository_id: Option<i64>,
    status: Option<String>,
}

#[derive(Deserialize)]
struct ConnServerWithdrawn {
    node_id: i64,
    tool_withdrawn: bool,
}

#[derive(Deserialize)]
struct AdmitDesired {
    id: i64,
    desired_version: Option<String>,
    version_constraint: Option<String>,
    apt_repository_id: Option<i64>,
}

#[derive(Deserialize, Default)]
pub(super) struct CaptureMutations {
    upsert_apt_repo: Option<UpsertAptRepo>,
    #[serde(default)]
    ensure_apt_repos: Vec<EnsureAptRepo>,
    create_manager: Option<CreateManager>,
    create_tool: Option<CreateTool>,
    update_tool: Option<UpdateTool>,
    delete_tool_id: Option<i64>,
    conn_server_withdrawn: Option<ConnServerWithdrawn>,
    #[serde(default)]
    admit_desired: Vec<AdmitDesired>,
    #[serde(default)]
    claim_repo_ids: Vec<i64>,
    #[serde(default)]
    child_releases: Vec<CapturePlan>,
}

#[derive(Deserialize)]
pub(super) struct CapturePlan {
    pub(super) kind: String,
    pub(super) target_type: String,
    pub(super) target_id: i64,
    pub(super) node_id: i64,
    pub(super) lock_key: Option<String>,
    pub(super) triggered_by: String,
    pub(super) swamp_workflow: Option<String>,
    pub(super) input: Value,
    pub(super) rust_plan: Option<Map<String, Value>>,
    #[serde(default = "default_budget")]
    pub(super) budget_seconds: i64,
    pub(super) record_result: Option<Value>,
    #[serde(default)]
    pub(super) mutations: CaptureMutations,
}

fn default_budget() -> i64 {
    1500
}

#[derive(Deserialize)]
struct CaptureReply {
    ok: Option<bool>,
    error: Option<CaptureError>,
    #[serde(flatten)]
    plan: Option<CapturePlan>,
}

pub(crate) async fn admit(
    request_id: &str,
    replay: Option<&Replay>,
    request: Request,
) -> laravel::Result<Answer> {
    let requested_kind = request.requested_kind();
    let payload = serde_json::to_value(&request)?;
    let capture = match run_capture(&payload).await? {
        Ok(capture) => capture,
        Err(answer) => return Ok(answer),
    };
    admit_captured(requested_kind, request_id, replay, capture).await
}

pub(super) async fn admit_captured(
    requested_kind: &str,
    request_id: &str,
    replay: Option<&Replay>,
    capture: CapturePlan,
) -> laravel::Result<Answer> {
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update nodes set id = id where id = ?")
        .bind(capture.node_id)
        .statement()
        .await?;

    if let Some(replay) = replay {
        match operation_replay(&mut tx, requested_kind, &replay.key, &replay.fingerprint).await? {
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
        if requested_kind != capture.kind {
            let scoped_key = format!("{requested_kind}:{}", replay.key);
            match operation_replay(&mut tx, &capture.kind, &scoped_key, &replay.fingerprint).await?
            {
                Ok(Some(id)) => {
                    tx.query(
                        "insert or ignore into operation_idempotency_aliases
                         (kind, key, fingerprint, operation_id)
                         values (?, ?, ?, ?)",
                    )
                    .bind(requested_kind)
                    .bind(&replay.key)
                    .bind(&replay.fingerprint)
                    .bind(id)
                    .statement()
                    .await?;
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
    }

    let mut publish_engine_ids = Vec::new();
    let op_id = match commit_plan(
        &mut tx,
        capture,
        request_id,
        Some(requested_kind),
        replay,
        &mut publish_engine_ids,
    )
    .await?
    {
        Ok(id) => id,
        Err(answer) => return Ok(answer),
    };

    let data = operation_data(&mut tx, op_id, false).await?;
    tx.commit().await?;

    for id in publish_engine_ids {
        if let Err(err) = engine::publish_start(id).await {
            tracing::error!(operation = id, %err, "Tool engine start publish failed");
        }
    }

    Ok((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request_id}}),
        None,
    ))
}

async fn commit_plan(
    tx: &mut AnyTransaction<'_>,
    mut plan: CapturePlan,
    request_id: &str,
    requested_kind: Option<&str>,
    replay: Option<&Replay>,
    publish_engine_ids: &mut Vec<i64>,
) -> laravel::Result<Result<i64, Answer>> {
    if !(plan.kind == "tool.converge" && plan.record_result.is_some()) {
        let scopes = super::manager_scope::scopes(
            &plan.kind,
            &plan.input,
            plan.lock_key.as_deref(),
            plan.node_id,
        );
        if let Some(answer) = super::manager_scope::conflict(tx, plan.node_id, &scopes).await? {
            return Ok(Err(answer));
        }
    }
    if tx
        .query("select 1 from deprecated_operation_versions where kind = ? and version = 1")
        .bind(&plan.kind)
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
    let mut repo_remap: BTreeMap<i64, i64> = BTreeMap::new();
    for repo in &plan.mutations.ensure_apt_repos {
        let existing = tx
            .query("select id from apt_repositories where node_id = ? and name = ?")
            .bind(repo.node_id)
            .bind(&repo.name)
            .scalar::<i64>()
            .await?;
        let real_id = match existing {
            Some(id) => id,
            None => tx
                .query(
                    "insert into apt_repositories (node_id, name, definition, status, error_code, created_at, updated_at)
                     values (?, ?, ?, ?, ?, ?, ?) returning id",
                )
                .bind(repo.node_id)
                .bind(&repo.name)
                .bind(crate::php_json::encode(&repo.definition))
                .bind(&repo.status)
                .bind(&repo.error_code)
                .bind(&at)
                .bind(&at)
                .insert_returning_id()
                .await?
                .ok_or_else(|| engine::fail("apt_repositories insert returned no ID"))?,
        };
        repo_remap.insert(repo.temp_id, real_id);
    }

    let mut claim_repo_ids: Vec<i64> = plan
        .mutations
        .claim_repo_ids
        .iter()
        .map(|id| *repo_remap.get(id).unwrap_or(id))
        .collect();

    if !repo_remap.is_empty() {
        remap_repo_ids_in_input(&mut plan.input, &repo_remap);
    }

    if let Some(repo) = &plan.mutations.upsert_apt_repo {
        let real_id = match repo.id {
            Some(id) => {
                tx.query(
                    "update apt_repositories set definition = ?, status = ?, error_code = ?, updated_at = ? where id = ?",
                )
                .bind(crate::php_json::encode(&repo.definition))
                .bind(&repo.status)
                .bind(&repo.error_code)
                .bind(&at)
                .bind(id)
                .statement()
                .await?;
                id
            }
            None => {
                let inserted = tx
                    .query(
                        "insert into apt_repositories (node_id, name, definition, status, error_code, created_at, updated_at)
                         values (?, ?, ?, ?, ?, ?, ?) returning id",
                    )
                    .bind(repo.node_id)
                    .bind(&repo.name)
                    .bind(crate::php_json::encode(&repo.definition))
                    .bind(&repo.status)
                    .bind(&repo.error_code)
                    .bind(&at)
                    .bind(&at)
                    .insert_returning_id()
                    .await?
                    .ok_or_else(|| engine::fail("apt_repositories upsert returned no ID"))?;
                plan.input["repository_id"] = json!(inserted);
                if let Some(repos) = plan.input["intent"]["repositories"].as_array_mut()
                    && let Some(first) = repos.first_mut()
                {
                    first["id"] = json!(inserted);
                }
                if !claim_repo_ids.contains(&inserted) {
                    claim_repo_ids.push(inserted);
                }
                inserted
            }
        };
        if !claim_repo_ids.contains(&real_id) {
            claim_repo_ids.push(real_id);
        }
    }

    let mut created_manager_id: Option<i64> = None;
    if let Some(manager) = &plan.mutations.create_manager {
        let existing = tx
            .query("select id from tool_managers where node_id = ? and name = ?")
            .bind(manager.node_id)
            .bind(&manager.name)
            .scalar::<i64>()
            .await?;
        let manager_id = match existing {
            Some(id) => id,
            None => tx
                .query(
                    "insert into tool_managers (node_id, name, status, created_at, updated_at)
                     values (?, ?, ?, ?, ?) returning id",
                )
                .bind(manager.node_id)
                .bind(&manager.name)
                .bind(&manager.status)
                .bind(&at)
                .bind(&at)
                .insert_returning_id()
                .await?
                .ok_or_else(|| engine::fail("tool_managers insert returned no ID"))?,
        };
        created_manager_id = Some(manager_id);
    }

    let is_conn_server = plan.input["manager"].as_str() == Some("conn-server");
    let mut created_tool_id: Option<i64> = None;
    if let Some(tool) = &plan.mutations.create_tool {
        let manager_id = tool
            .manager_id
            .or(created_manager_id)
            .ok_or_else(|| engine::fail("create_tool missing manager_id"))?;
        let repo_id = tool
            .apt_repository_id
            .map(|id| *repo_remap.get(&id).unwrap_or(&id));
        let tool_id = tx
            .query(
                "insert into tools (node_id, tool_manager_id, package, version_constraint, desired_version, apt_repository_id, status, created_at, updated_at)
                 values (?, ?, ?, ?, ?, ?, ?, ?, ?) returning id",
            )
            .bind(tool.node_id)
            .bind(manager_id)
            .bind(&tool.package)
            .bind(&tool.version_constraint)
            .bind(&tool.desired_version)
            .bind(repo_id)
            .bind(&tool.status)
            .bind(&at)
            .bind(&at)
            .insert_returning_id()
            .await?
            .ok_or_else(|| engine::fail("tools insert returned no ID"))?;
        created_tool_id = Some(tool_id);
        if !is_conn_server {
            plan.input["tool_id"] = json!(tool_id);
            plan.input["manager_id"] = json!(manager_id);
        }
    }

    let child_releases = std::mem::take(&mut plan.mutations.child_releases);
    let mut child_release_ids = Vec::new();
    for child in child_releases {
        match Box::pin(commit_plan(
            tx,
            child,
            request_id,
            None,
            None,
            publish_engine_ids,
        ))
        .await?
        {
            Ok(id) => child_release_ids.push(id),
            Err((_, _, Some("operation.target_busy"))) => continue,
            Err(answer) => return Ok(Err(answer)),
        }
    }
    if plan.kind == "tool.converge" {
        if plan.input.get("release_operations").is_some() {
            plan.input["release_operations"] = json!(child_release_ids);
        }
        if let Some(result) = plan.record_result.as_mut()
            && result.get("release_operations").is_some()
        {
            result["release_operations"] = json!(child_release_ids);
            result["outcome"] = json!(if child_release_ids.is_empty() {
                "unchanged"
            } else {
                "applied"
            });
        }
    }

    let aliased_kind = requested_kind.filter(|&requested| requested != plan.kind);
    let stored_key = replay.map(|r| match aliased_kind {
        Some(requested) => format!("{requested}:{}", r.key),
        None => r.key.clone(),
    });

    let op_id = tx
        .query(
            "insert into operations
             (operation_version, child_versions, kind, target_type, target_id, node_id, lock_key, input, state,
              status, sequence, attempts, triggered_by, request_id, idempotency_key, idempotency_fingerprint, created_at, updated_at)
             values (1, '[]', ?, ?, ?, ?, ?, ?, '[]', 'queued', 1, 0, ?, ?, ?, ?, ?, ?) returning id",
        )
        .bind(&plan.kind)
        .bind(&plan.target_type)
        .bind(plan.target_id)
        .bind(plan.node_id)
        .bind(&plan.lock_key)
        .bind(crate::php_json::encode(&plan.input))
        .bind(&plan.triggered_by)
        .bind(request_id)
        .bind(stored_key.as_deref())
        .bind(replay.map(|r| r.fingerprint.as_str()))
        .bind(&at)
        .bind(&at)
        .insert_returning_id()
        .await?
        .ok_or_else(|| engine::fail("tool operation insert returned no ID"))?;

    if let (Some(requested), Some(replay)) = (aliased_kind, replay) {
        tx.query(
            "insert or ignore into operation_idempotency_aliases
             (kind, key, fingerprint, operation_id)
             values (?, ?, ?, ?)",
        )
        .bind(requested)
        .bind(&replay.key)
        .bind(&replay.fingerprint)
        .bind(op_id)
        .statement()
        .await?;
    }

    if let Some(tool) = &plan.mutations.update_tool {
        let repo_id = tool
            .apt_repository_id
            .map(|id| *repo_remap.get(&id).unwrap_or(&id));
        if let Some(status) = &tool.status {
            tx.query(
                "update tools set desired_version = ?, version_constraint = ?, apt_repository_id = ?, status = ?, updated_at = ? where id = ?",
            )
            .bind(&tool.desired_version)
            .bind(&tool.version_constraint)
            .bind(repo_id)
            .bind(status)
            .bind(&at)
            .bind(tool.id)
            .statement()
            .await?;
        } else {
            tx.query(
                "update tools set desired_version = ?, version_constraint = ?, apt_repository_id = ?, updated_at = ? where id = ?",
            )
            .bind(&tool.desired_version)
            .bind(&tool.version_constraint)
            .bind(repo_id)
            .bind(&at)
            .bind(tool.id)
            .statement()
            .await?;
        }
    }

    if let Some(tool_id) = plan.mutations.delete_tool_id {
        tx.query("delete from tools where id = ?")
            .bind(tool_id)
            .statement()
            .await?;
    }

    if let Some(cs) = &plan.mutations.conn_server_withdrawn {
        tx.query(
            "update conn_server_nodes set tool_withdrawn = ?, updated_at = ? where node_id = ?",
        )
        .bind(if cs.tool_withdrawn { 1 } else { 0 })
        .bind(&at)
        .bind(cs.node_id)
        .statement()
        .await?;
    }

    for item in &plan.mutations.admit_desired {
        let repo_id = item
            .apt_repository_id
            .map(|id| *repo_remap.get(&id).unwrap_or(&id));
        tx.query(
            "update tools set desired_version = ?, version_constraint = ?, apt_repository_id = ?, updated_at = ? where id = ?",
        )
        .bind(&item.desired_version)
        .bind(&item.version_constraint)
        .bind(repo_id)
        .bind(&at)
        .bind(item.id)
        .statement()
        .await?;
    }

    for repo_id in &claim_repo_ids {
        tx.query("update apt_repositories set operation_id = ?, updated_at = ? where id = ?")
            .bind(op_id)
            .bind(&at)
            .bind(*repo_id)
            .statement()
            .await?;
    }

    crate::firewall_notices::operation(tx, op_id, true, true).await?;

    if let Some(mut result) = plan.record_result {
        if is_conn_server {
            let final_tool_id = created_tool_id
                .or_else(|| plan.mutations.update_tool.as_ref().map(|t| t.id))
                .or(plan.mutations.delete_tool_id)
                .or_else(|| plan.input["tool_id"].as_i64());
            result["tool_id"] = match final_tool_id {
                Some(id) => json!(id),
                None => Value::Null,
            };
        }
        tx.query(
            "update operations set status='succeeded', sequence=2, result=?, started_at=?, finished_at=?, lock_key=null, updated_at=? where id=?",
        )
        .bind(crate::php_json::encode(&result))
        .bind(&at)
        .bind(&at)
        .bind(&at)
        .bind(op_id)
        .statement()
        .await?;
        crate::firewall_notices::operation(tx, op_id, false, true).await?;
    } else if let Some(steps) = plan.rust_plan {
        bind_receipt_plan(
            tx,
            op_id,
            plan.node_id,
            &plan.kind,
            plan.lock_key.as_deref(),
            plan.budget_seconds,
            &at,
            steps,
        )
        .await?;
        publish_engine_ids.push(op_id);
    } else {
        crate::firewall_swamp::start(tx, op_id, plan.node_id, plan.swamp_workflow.as_deref())
            .await?;
    }

    Ok(Ok(op_id))
}

#[allow(clippy::too_many_arguments)]
async fn bind_receipt_plan(
    tx: &mut AnyTransaction<'_>,
    op_id: i64,
    node_id: i64,
    kind: &str,
    lock_key: Option<&str>,
    budget_seconds: i64,
    at: &str,
    steps: Map<String, Value>,
) -> laravel::Result<()> {
    let mut all = Map::new();
    let mut after = json!([]);
    let op_str = op_id.to_string();
    for (name, raw_spec) in steps {
        let mut spec = substitute_op_id(raw_spec, &op_str);
        let step_node = spec["node"].as_i64().unwrap_or(node_id);
        spec["node"] = json!(step_node);
        let action = spec["action"]
            .as_str()
            .ok_or_else(|| engine::fail("receipt step missing action"))?;
        let target = spec["target"]
            .as_str()
            .map_or_else(|| step_node.to_string(), str::to_owned);
        let step_after = spec.get("after").cloned().unwrap_or_else(|| after.clone());
        let budget_ms = spec["budget_ms"].as_i64().unwrap_or(180_000);
        let resend_ms = spec["resend_ms"].as_i64().unwrap_or(10_000);
        let optional = i64::from(spec["optional"].as_bool().unwrap_or(false));
        let success = if !spec["expect"].is_null() || !spec["receipt_expect"].is_null() {
            "output"
        } else {
            "applied"
        };
        tx.query(
            "insert into operation_engine_steps
             (operation_id, name, node_id, action, target, after, status, sends, budget_ms, resend_ms, optional, success, created_at, updated_at)
             values (?, ?, ?, ?, ?, ?, 'pending', 0, ?, ?, ?, ?, ?, ?)",
        )
        .bind(op_id)
        .bind(&name)
        .bind(step_node)
        .bind(action)
        .bind(&target)
        .bind(step_after.to_string())
        .bind(budget_ms)
        .bind(resend_ms)
        .bind(optional)
        .bind(success)
        .bind(at)
        .bind(at)
        .statement()
        .await?;
        all.insert(name.clone(), spec);
        after = json!([name]);
    }
    let now_ms = engine::now_ms();
    let state = json!({
        "swamp_run_id": format!("engine-{op_id}"),
        "engine": {
            "owner": "rust",
            "start_pending": true,
            "admitted_ms": now_ms,
            "budget_seconds": budget_seconds,
            "deadline_ms": now_ms + budget_seconds * 1000,
            "receipt_plan": {
                "kind": kind,
                "fence": lock_key,
                "steps": all,
            }
        }
    });
    tx.query(
        "update operations set sequence = sequence + 1, state = ?, updated_at = ? where id = ?",
    )
    .bind(crate::php_json::encode(&state))
    .bind(at)
    .bind(op_id)
    .statement()
    .await?;
    crate::firewall_notices::operation(tx, op_id, false, false).await?;
    Ok(())
}

fn substitute_op_id(value: Value, op_id: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace(OPERATION_ID_PLACEHOLDER, op_id)),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| substitute_op_id(item, op_id))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, val)| (key, substitute_op_id(val, op_id)))
                .collect(),
        ),
        other => other,
    }
}

fn remap_repo_ids_in_input(input: &mut Value, remap: &BTreeMap<i64, i64>) {
    if let Some(tools) = input["intent"]["tools"].as_array_mut() {
        for tool in tools {
            if let Some(old) = tool["repository_id"].as_i64()
                && let Some(&real) = remap.get(&old)
            {
                tool["repository_id"] = json!(real);
            }
        }
    }
    if let Some(repos) = input["intent"]["repositories"].as_array_mut() {
        for repo in repos {
            if let Some(old) = repo["id"].as_i64()
                && let Some(&real) = remap.get(&old)
            {
                repo["id"] = json!(real);
            }
        }
    }
}

async fn run_capture(payload: &Value) -> laravel::Result<Result<CapturePlan, Answer>> {
    let provider = std::env::var_os("ORBIT_RUST_CADDY_PROVIDER")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| engine::fail("ORBIT_RUST_CADDY_PROVIDER is not configured"))?;
    let php = std::env::var_os("ORBIT_RUST_CADDY_PHP")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from("/usr/bin/php"));
    let mut command = tokio::process::Command::new(php);
    command
        .arg(provider)
        .arg("tool-capture")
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
        .ok_or_else(|| engine::fail("tool-capture stdout unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| engine::fail("tool-capture stderr unavailable"))?;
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
    .map_err(|_| engine::fail("tool-capture timed out"))??;
    if !status.success() || out.len() > MAX_CAPTURE_BYTES {
        let msg = String::from_utf8_lossy(&err);
        tracing::error!(status = %status, stderr = %msg, "tool-capture failed");
        return Err(engine::fail("tool-capture failed"));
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
        return Err(engine::fail("tool-capture returned unexpected shape"));
    }
    let plan = reply
        .plan
        .ok_or_else(|| engine::fail("tool-capture returned no plan"))?;
    Ok(Ok(plan))
}
