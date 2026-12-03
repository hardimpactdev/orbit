use std::time::Duration;

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use orbit_gateway::swamp_vault::VaultTransport;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    activity_http::{Answer, error, gateway_db},
    credential_admission::Replay,
    engine, public_http,
    swamp_execution_copies::{self, Copy},
};

const KIND: &str = "analytics.update";
const WORKFLOW: &str = "operation-analytics-update-direct";
const IMAGE: &str = "ghcr.io/plausible/community-edition";
const LABELS: [&str; 4] = [
    "orbit.managed",
    "orbit.container.kind",
    "orbit.process.id",
    "orbit.process.spec",
];

#[derive(laravel::db::FromRow, PartialEq, Eq)]
struct Target {
    assignment_id: i64,
    node_id: i64,
    name: String,
    platform: String,
    status: String,
    user: String,
    wireguard_ip: Option<String>,
    ssh_host_fingerprint: Option<String>,
    process_id: Option<i64>,
    desired_state: Option<String>,
    runtime_config: Option<String>,
    restart_policy: Option<String>,
    working_directory: Option<String>,
}

fn reject(status: StatusCode, code: &'static str, message: &str) -> Answer {
    error(status, code, message, json!({}))
}

async fn target(tx: &mut AnyTransaction<'_>) -> laravel::Result<Result<Target, Answer>> {
    let candidate = tx.query(r"select r.id as assignment_id,n.id as node_id,n.name,n.platform,n.status,n.user,n.wireguard_ip,n.ssh_host_fingerprint,
        p.id as process_id,p.desired_state,p.runtime_config,p.restart_policy,p.working_directory
        from node_roles r join nodes n on n.id = r.node_id
        left join processes p on p.owner_id = n.id and p.owner_type = 'App\Models\Node' and p.name = 'plausible' and p.runtime = 'docker'
        where r.role = 'analytics' and r.status = 'active' order by r.id limit 1")
        .select_one_as::<Target>().await?;
    let Some(target) = candidate else {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "analytics.role_missing",
            "No Node has an active analytics role.",
        )));
    };
    if target.process_id.is_none() {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "analytics.runtime_missing",
            "The analytics role has no Plausible Process.",
        )));
    }
    if target.desired_state.as_deref() != Some("running") {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "analytics.runtime_stopped",
            "Start the Plausible Process before updating its version.",
        )));
    }
    if target.platform != "linux" {
        return Ok(Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "process.platform_unsupported",
            &format!(
                "Processes are not supported on [{}] nodes yet.",
                target.platform
            ),
        )));
    }
    if target.status != "active" || target.wireguard_ip.as_deref().is_none_or(str::is_empty) {
        return Ok(Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "process.target_inactive",
            &format!("Node [{}] is not active.", target.name),
        )));
    }
    if !valid_user(&target.user) {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "process.target_unavailable",
            &format!("Node [{}] has no valid Process placement.", target.name),
        )));
    }
    Ok(Ok(target))
}

fn valid_user(user: &str) -> bool {
    (1..=32).contains(&user.len())
        && user
            .as_bytes()
            .first()
            .is_some_and(|c| c.is_ascii_lowercase() || *c == b'_')
        && user
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c))
}

fn string_list(value: &Value) -> Vec<&str> {
    let items = value.as_array().into_iter().flatten();
    items
        .map(Value::as_str)
        .collect::<Option<_>>()
        .unwrap_or_default()
}

fn mounts(config: &Value) -> Option<Vec<Value>> {
    config["volumes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|mount| {
            Some(json!({
                "source":mount["source"].as_str()?, "target":mount["target"].as_str()?,
                "read_only":mount["read_only"] == true,
            }))
        })
        .collect()
}

fn container(config: &Value, target: &Target, id: i64) -> Option<Value> {
    let image = config["image"].as_str()?;
    if !image.as_bytes().first()?.is_ascii_alphanumeric()
        || !image
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._/:@-".contains(&c))
    {
        return None;
    }
    let command = string_list(&config["command"]);
    if command.is_empty() {
        return None;
    }
    let restart = match target.restart_policy.as_deref()? {
        "never" => "no",
        policy @ ("on-failure" | "always" | "unless-stopped") => policy,
        _ => return None,
    };
    let spec = json!({
        "runtime_config": config, "working_directory": target.working_directory,
        "restart_policy": target.restart_policy, "node_id": target.node_id,
    });
    let spec = crate::php_json::encode(&spec).replace("\\/", "/");
    Some(json!({
        "image":image,"command":command,"restart":restart,"working_directory":target.working_directory,
        "ports":string_list(&config["ports"]),"mounts":mounts(config)?,
        "process_id":id,"container":format!("orbit-process-{id}-plausible"),
        "desired":"running","spec":hex::encode(Sha256::digest(spec)),
    }))
}

struct Intent {
    public: Value,
    environment: String,
}

fn render(target: &Target, version: &str, previous: &str) -> Option<Intent> {
    let id = target.process_id?;
    let mut config: Value = serde_json::from_str(target.runtime_config.as_ref()?).ok()?;
    let mut environment = String::new();
    let variables = config["environment"]
        .as_object()?
        .iter()
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut sorted = serde_json::Map::new();
    for (name, value) in variables {
        let value = value.as_str()?;
        if !name
            .as_bytes()
            .first()
            .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
            || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || value.contains(['\n', '\r', '\0'])
        {
            return None;
        }
        use std::fmt::Write as _;
        writeln!(environment, "{name}={value}").ok()?;
        sorted.insert(name.clone(), json!(value));
    }
    config["environment"] = if sorted.is_empty() {
        json!([])
    } else {
        Value::Object(sorted)
    };
    let before = container(&config, target, id)?;
    config["image"] = json!(format!("{IMAGE}:v{version}"));
    config["command"] = json!(["/entrypoint.sh", "run"]);
    let after_mounts: Vec<_> = before["mounts"]
        .as_array()?
        .iter()
        .filter(|mount| {
            mount["source"] != "/usr/local/bin/orbit-agent"
                && mount["target"] != "/usr/local/bin/orbit-agent"
        })
        .cloned()
        .collect();
    config["volumes"] = json!(after_mounts);
    let after = container(&config, target, id)?;
    Some(Intent {
        public: json!({
            "version":version,"assignment_id":target.assignment_id,"process_id":id,
            "before":before,"after":after,"health_url":format!("http://{}:8000/api/health",target.wireguard_ip.as_ref()?),
            "previous_version":previous,
        }),
        environment,
    })
}

async fn receipt_plan(node: i64, input: &Value) -> Option<Value> {
    tokio::time::timeout(Duration::from_secs(4), async {
        let report = engine::node_report(node).await.ok()?;
        for field in ["actions", "node_targets"] {
            let names = report[field].as_array()?;
            if !["docker.container.read", "http.probe"].iter().all(|name| names.contains(&json!(name))) {
                return None;
            }
        }
        if !report["features"].as_array()?.contains(&json!("docker.container.read_membership")) {
            return None;
        }
        let after = &input["after"];
        let read = json!({"name":after["container"],"labels":LABELS,"timeout_seconds":3});
        let line = engine::request_read(node, node, &format!("analytics-read-{}", uuid::Uuid::new_v4()),
            "docker.container.read", read.clone()).await.ok()??;
        if line["status"] != "output" {
            return None;
        }
        let live: Value = serde_json::from_str(line["stdout"].as_str()?).ok()?;
        let labels = json!({"orbit.managed":"true","orbit.container.kind":"process",
            "orbit.process.id":input["process_id"].as_i64()?.to_string(),"orbit.process.spec":after["spec"]});
        if live["labels"] != labels || live["status"] != "running" || live["image"] != after["image"] {
            return None;
        }
        Some(json!({
            "verify-container":{"node":node,"action":"docker.container.read","input":read,
                "expect":{"id":live["id"].as_str()?,"started_at":live["started_at"].as_str()?,
                    "status":"running","image":after["image"],"labels":labels}},
            "check-health":{"node":node,"action":"http.probe","input":{"url":input["health_url"],"budget_ms":15000}}
        }))
    }).await.ok().flatten()
}

async fn ensure_available(
    tx: &mut AnyTransaction<'_>,
    target: &Target,
    process: i64,
) -> laravel::Result<bool> {
    tx.query(
        "select id from operations where status in ('queued','running','waiting') and
         ((target_type='process' and target_id=?) or
          (node_id=? and (kind='node.remove' or
          (kind in ('node.role_add','node.role_converge','node.role_remove','node.role_relocate')
           and json_extract(input,'$.role')='analytics'))) or lock_key = ?) limit 1",
    )
    .bind(process)
    .bind(target.node_id)
    .bind(format!("process:{process}"))
    .scalar::<i64>()
    .await
    .map(|row| row.is_none())
}

pub(crate) async fn admit(
    version: &str,
    request_id: &str,
    identity: Option<Replay>,
) -> laravel::Result<Answer> {
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    if let Some(identity) = &identity
        && let Some(reply) =
            public_http::operation_replay_receipt(&mut tx, KIND, identity, request_id).await?
    {
        return Ok(reply);
    }
    let initial = match target(&mut tx).await? {
        Ok(target) => target,
        Err(answer) => return Ok(answer),
    };
    let process = initial
        .process_id
        .ok_or_else(|| engine::fail("analytics.runtime_missing"))?;
    if !ensure_available(&mut tx, &initial, process).await? {
        return Ok(busy());
    }
    let previous = tx.query("select value from settings where scope_type = 'node' and scope_id = ? and key = 'analytics.plausible_version' and is_secret = 0")
        .bind(initial.node_id).scalar::<String>().await?
        .unwrap_or_else(|| crate::var("ORBIT_ANALYTICS_PLAUSIBLE_VERSION", "3.2.1"));
    let Some(mut intent) = render(&initial, version, &previous) else {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "analytics.runtime_invalid",
            "The Plausible Process configuration is invalid.",
        ));
    };
    tx.rollback().await?;
    let plan = if initial
        .ssh_host_fingerprint
        .as_deref()
        .is_some_and(|pin| !pin.is_empty())
        && crate::var("ORBIT_RUST_RECEIPT_PLANS", "")
            .split(',')
            .any(|kind| kind == KIND)
    {
        receipt_plan(initial.node_id, &intent.public).await
    } else {
        None
    };
    if plan.is_none() && laravel::resolve::<VaultTransport>().await.is_err() {
        return Ok(reject(
            StatusCode::SERVICE_UNAVAILABLE,
            "swamp.vault_sync_unavailable",
            "The Swamp execution copy could not be stored.",
        ));
    }

    let writer = engine::WRITER.lock().await;
    let mut tx = db.begin().await?;
    tx.query("update operations set sequence = sequence where 0")
        .statement()
        .await?;
    if let Some(identity) = &identity
        && let Some(reply) =
            public_http::operation_replay_receipt(&mut tx, KIND, identity, request_id).await?
    {
        return Ok(reply);
    }
    match target(&mut tx).await? {
        Ok(current)
            if current == initial && ensure_available(&mut tx, &current, process).await? => {}
        Ok(_) => return Ok(busy()),
        Err(answer) => return Ok(answer),
    }
    if plan.is_none() {
        intent.public["ssh_execution"] =
            match crate::firewall_swamp::ssh_input(&mut tx, initial.node_id).await? {
                Ok(ssh) => ssh,
                Err(answer) => return Ok(answer),
            };
    }
    let lock = format!("process:{process}");
    let now = engine::now();
    let id = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,triggered_by,
            request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
        values (1,?,'node',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
        .bind(KIND).bind(initial.node_id).bind(initial.node_id).bind(intent.public.to_string()).bind(request_id)
        .bind(identity.as_ref().map(|value| &value.key)).bind(identity.as_ref().map(|value| &value.fingerprint))
        .bind(&lock).bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| engine::fail("analytics.operation_missing"))?;
    let engine_owned = plan.is_some();
    if let Some(plan) = plan {
        bind(&mut tx, id, initial.node_id, &lock, plan).await?;
    } else {
        let key = format!("process-create-operation-{id}");
        intent.public["execution_secrets"] =
            json!({"environment":{"vault":"orbit-control-inputs","key":key}});
        tx.query("update operations set input = ? where id = ?")
            .bind(intent.public.to_string())
            .bind(id)
            .statement()
            .await?;
        swamp_execution_copies::stage(
            &mut tx,
            id,
            WORKFLOW,
            &[Copy::new(key, &intent.environment)?],
        )
        .await?;
    }
    crate::firewall_notices::operation(&mut tx, id, true, true).await?;
    let response = public_http::operation_receipt(&mut tx, id, request_id).await?;
    tx.commit().await?;
    drop(writer);
    if engine_owned && engine::publish_start(id).await.is_err() {
        tracing::warn!(operation = id, "Analytics update start remains pending");
    }
    Ok(response)
}

fn busy() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "operation.target_busy",
        "Another Operation owns the Plausible Process or Analytics role.",
    )
}

async fn bind(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    node: i64,
    lock: &str,
    plan: Value,
) -> laravel::Result<()> {
    for (name, action, after, success) in [
        ("verify-container", "docker.container.read", "[]", "output"),
        (
            "check-health",
            "http.probe",
            "[\"verify-container\"]",
            "applied",
        ),
    ] {
        tx.query(
            "insert into operation_engine_steps (operation_id,name,node_id,action,target,\"after\",
                status,sends,budget_ms,resend_ms,success,created_at,updated_at)
            values (?,?,?,?,?,?,'pending',0,180000,10000,?,datetime('now'),datetime('now'))",
        )
        .bind(id)
        .bind(name)
        .bind(node)
        .bind(action)
        .bind(node.to_string())
        .bind(after)
        .bind(success)
        .statement()
        .await?;
    }
    let now = engine::now_ms();
    let state = json!({"swamp_run_id":format!("engine-{id}"),"engine":{
        "owner":"rust","start_pending":true,"admitted_ms":now,"budget_seconds":1800,
        "deadline_ms":now+1_800_000,"receipt_plan":{"kind":KIND,"fence":lock,"steps":plan}
    }});
    tx.query("update operations set state = ? where id = ?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_process_matches_php_spec_and_keeps_environment_out_of_intent() {
        let target = Target {
            assignment_id: 8,
            node_id: 7,
            name: "analytics".into(),
            platform: "linux".into(),
            status: "active".into(),
            user: "orbit".into(),
            wireguard_ip: Some("10.0.0.7".into()),
            ssh_host_fingerprint: None,
            process_id: Some(12),
            desired_state: Some("running".into()),
            runtime_config: Some(
                r#"{"image":"ghcr.io/plausible/community-edition:v3.2.0","command":["/entrypoint.sh","run"],"environment":{"SECRET_KEY_BASE":"fixture","BASE_URL":"https://analytics.orbit"},"ports":[],"volumes":[]}"#.into(),
            ),
            restart_policy: Some("unless-stopped".into()),
            working_directory: None,
        };
        let intent = render(&target, "3.2.1", "3.2.0").unwrap();
        assert_eq!(
            intent.public["after"]["spec"],
            "9f4879e91750ca9f1b2dbb9f7948b6159f883751db2a861c46a8205558d71129"
        );
        assert_eq!(
            intent.environment,
            "BASE_URL=https://analytics.orbit\nSECRET_KEY_BASE=fixture\n"
        );
        assert!(!intent.public.to_string().contains("SECRET_KEY_BASE"));
        assert!(!intent.public.to_string().contains("fixture"));
    }
}
