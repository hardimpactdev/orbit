//! Nightly and on-demand node maintenance share one Operation and the node write lock.

use axum::{extract::Path, response::Response};
use chrono::{DateTime, Days, NaiveTime, Utc};
use laravel::container::Inject;
use orbit_hub_tools::operations::tools::{waits_for_login, write_held};
use orbit_proto::{action, maintenance::AptUpgrade, rpc, state::KernelObservation};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    api::{Api, ApiError, ApiResult, accepted, data},
    converge,
    db::{
        self,
        tools::{Change, Packages, Tool},
    },
    locks::Key,
    operations::{self, JobResult, db_err},
};

pub(crate) const KIND: &str = "node.maintenance";
const WINDOW: &str = "ORBIT_NODE_MAINTENANCE_UTC";

#[derive(Debug, Serialize)]
struct Receipt {
    id: Uuid,
    node_id: String,
    started_at: DateTime<Utc>,
    completed_at: Option<DateTime<Utc>>,
    status: Status,
    os_status: Status,
    items: Vec<Item>,
    doctor_status: Status,
    reboot_required: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kernel: Option<KernelObservation>,
    /// What a scan after the pass found different from one before it, whoever manages the package. None unless both
    /// scans answered.
    changes: Option<Vec<Change>>,
    /// The managers left out of `changes`, because one of the scans did not read them whole.
    changes_unverified: Vec<String>,
    /// When the scan after the pass began.
    changes_observed_at: Option<DateTime<Utc>>,
    errors: Vec<Failure>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Running,
    Succeeded,
    Failed,
    Skipped,
}

#[derive(Debug, Serialize)]
struct Failure {
    phase: &'static str,
    code: String,
}

#[derive(Debug, Serialize)]
struct Item {
    manager: String,
    package: String,
    old_version: Option<String>,
    new_version: Option<String>,
    status: String,
    error_code: Option<String>,
}

pub(crate) fn routes(api: &mut Api<'_>) {
    api.post("node:maintenance:run", "/nodes/{node}/maintenance/run", run);
    api.get(
        "node:maintenance:receipts",
        "/nodes/{node}/maintenance/receipts",
        receipts,
    );
}

async fn find_node(name: &str) -> ApiResult<db::Node> {
    db::get_node(name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("node {name} not found")))
}

fn managed(node: &db::Node) -> bool {
    node.agent && matches!(node.platform.as_str(), "linux" | "macos")
}

async fn run(state: Inject<AppState>, Path(node): Path<String>) -> ApiResult<Response> {
    if !managed(&find_node(&node).await?) {
        return Err(ApiError::conflict(
            "node.maintenance_unmanaged",
            "Node maintenance requires a managed Linux or macOS node",
        ));
    }
    Ok(accepted(start(&state, &node, "manual").await?))
}

async fn receipts(Path(node): Path<String>) -> ApiResult {
    find_node(&node).await?;
    let rows = db::sql("SELECT receipt FROM node_maintenance_receipts WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND completed_at IS NOT NULL ORDER BY completed_at DESC, id DESC LIMIT 100")?
        .bind(&node)
        .select()
        .await?;
    let results = rows
        .iter()
        .map(|row| db::json::<Value>(row, 0))
        .collect::<db::Result<Vec<_>>>()?;
    Ok(data(results))
}

async fn start(state: &AppState, node: &str, trigger: &str) -> db::Result<db::Operation> {
    let op = operations::record(node, KIND, json!({"trigger": trigger})).await?;
    let (id, name) = (op.id, node.to_owned());
    operations::run(state, op.clone(), move |state| execute(state, name, id));
    Ok(op)
}

async fn execute(state: AppState, name: String, id: Uuid) -> JobResult {
    let key = Key::node(
        db::node_ids::require(&name)
            .await
            .map_err(operations::db_err)?,
    );
    let claim = state
        .locks
        .claim([key], None)
        .await
        .map_err(|_| "could not claim the node")?;
    let now = Utc::now();
    let mut receipt = Receipt {
        id,
        node_id: name,
        started_at: now,
        completed_at: None,
        status: Status::Running,
        os_status: Status::Skipped,
        items: Vec::new(),
        doctor_status: Status::Skipped,
        reboot_required: None,
        kernel: None,
        changes: None,
        changes_unverified: Vec::new(),
        changes_observed_at: None,
        errors: Vec::new(),
    };
    store(&receipt).await?;
    if let Err(error) = pass(&state, &claim, &mut receipt).await {
        receipt.errors.push(Failure {
            phase: "prepare",
            code: error.code().into(),
        });
    }
    receipt.status = if receipt.errors.is_empty()
        && receipt.items.iter().all(|item| item.error_code.is_none())
    {
        Status::Succeeded
    } else {
        Status::Failed
    };
    receipt.completed_at = Some(Utc::now());
    let document = store(&receipt).await?;
    drop(claim);
    if receipt.status == Status::Failed {
        return Err(operations::JobError::coded(
            "node.maintenance_failed",
            format!("Node maintenance failed. See receipt {id}."),
        ));
    }
    Ok(document)
}

async fn store(receipt: &Receipt) -> JobResult {
    let document = serde_json::to_value(receipt).map_err(|error| error.to_string())?;
    db::sql(
        "INSERT INTO node_maintenance_receipts (id, node, completed_at, receipt)
        VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), ?3, ?4) ON CONFLICT(id) DO UPDATE SET
        completed_at = excluded.completed_at, receipt = excluded.receipt",
    )
    .map_err(db_err)?
    .bind(receipt.id.to_string())
    .bind(&receipt.node_id)
    .bind(receipt.completed_at.map(db::ts))
    .bind(document.to_string())
    .statement()
    .await
    .map_err(db_err)?;
    Ok(document)
}

/// Closes receipts whose Operations ended when the Hub stopped.
pub(crate) async fn recover_receipts() -> db::Result<()> {
    let now = Utc::now();
    db::sql(
        "UPDATE node_maintenance_receipts SET completed_at = ?1, receipt = json_insert(
        json_set(receipt, '$.completed_at', ?2, '$.status', 'failed'),
        '$.errors[#]', json_object('phase', 'interrupted', 'code', 'operation.interrupted'))
        WHERE completed_at IS NULL",
    )?
    .bind(db::ts(now))
    .bind(now.to_rfc3339())
    .statement()
    .await?;
    Ok(())
}

async fn pass(
    state: &AppState,
    claim: &crate::locks::Claim,
    receipt: &mut Receipt,
) -> Result<(), operations::JobError> {
    let name = &receipt.node_id;
    let node = db::get_node(name)
        .await
        .map_err(db_err)?
        .ok_or("node was removed")?;
    if !managed(&node) {
        return Err(operations::JobError::coded(
            "node.maintenance_unmanaged",
            "node is no longer managed",
        ));
    }
    operations::require_online(state, name).await?;
    let before = scan(state, name).await;
    let tools = db::tools::list(name).await.map_err(db_err)?;
    if node.platform == "linux" {
        let input = AptUpgrade {
            managed_packages: tools
                .iter()
                .filter(|tool| tool.manager == "apt")
                .map(|tool| tool.package.clone())
                .collect(),
        };
        let result =
            operations::send_action(state, name, action::NODE_APT_UPGRADE, json!(input)).await;
        receipt.os_status = stage("os", result, &mut receipt.errors);
    }
    for tool in tools.iter().filter(|tool| !tool.resting) {
        receipt.items.push(update(state, tool, claim).await);
    }
    if let (Some((before, _)), Some((after, at))) = (before, scan(state, name).await) {
        receipt.changes = Some(after.changes_since(&before));
        receipt.changes_unverified = after.unverified_since(&before);
        receipt.changes_observed_at = Some(at);
    }
    let verified = verify(state, &node, receipt).await;
    receipt.doctor_status = stage("doctor", verified, &mut receipt.errors);
    Ok(())
}

/// Reads the node's packages and keeps what it says of them. It is evidence only: without an answer the pass goes on, the
/// last evidence stays as old as it is, and the receipt claims no change.
async fn scan(state: &AppState, node: &str) -> Option<(Packages, DateTime<Utc>)> {
    let at = Utc::now();
    let mut reply = match operations::call(state, node, &rpc::ToolScan {}).await {
        Ok(reply) => reply,
        Err(error) => {
            tracing::warn!(%error, node, "scan packages for maintenance");
            return None;
        }
    };
    match db::tools::record_scan(node, &mut reply.managers, at).await {
        Ok(packages) => Some((packages, at)),
        Err(error) => {
            tracing::error!(%error, node, "keep the package scan of maintenance");
            None
        }
    }
}

fn stage(phase: &'static str, result: JobResult, errors: &mut Vec<Failure>) -> Status {
    match result {
        Ok(_) => Status::Succeeded,
        Err(error) => {
            errors.push(Failure {
                phase,
                code: error.code().into(),
            });
            Status::Failed
        }
    }
}

async fn update(state: &AppState, tool: &Tool, claim: &crate::locks::Claim) -> Item {
    let mut item = Item {
        manager: tool.manager.clone(),
        package: tool.package.clone(),
        old_version: tool.installed_version.clone(),
        new_version: tool.installed_version.clone(),
        status: "skipped_pinned".into(),
        error_code: None,
    };
    if tool.pinned {
        return item;
    }
    // The Agent and Orbit's apps follow their releases, and the AI Router follows the provider rollout.
    let released = tool.is_core()
        || crate::db::tools::is_orbit_or_agent_manager(&tool.manager)
        || crate::provider_rollout::is_ai_router(tool);
    if released || tool.is_removing() {
        item.status = if released {
            "skipped_core"
        } else {
            "skipped_removing"
        }
        .into();
        return item;
    }
    if !tool.owned || !matches!(tool.status.as_str(), "installed" | "failed") {
        item.status = "failed".into();
        item.error_code = Some("tool.state_invalid".into());
        return item;
    }
    match write_held(state, tool, "update", claim.keys()).await {
        // Nobody is logged in for the Mac's Simulators. The Mac updates their Node itself after the login.
        Ok(result) if waits_for_login(&result) => item.status = "waiting_for_login".into(),
        Ok(result) => {
            item.new_version = result["installed_version"].as_str().map(str::to_owned);
            item.status = match result["outcome"].as_str() {
                Some("blocked_by_constraint") => "blocked_by_constraint",
                _ if item.new_version == item.old_version => "unchanged",
                _ => "updated",
            }
            .into();
        }
        Err(error) => {
            item.new_version = None;
            item.status = "failed".into();
            item.error_code = Some(error.code().into());
        }
    }
    item
}

async fn verify(state: &AppState, node: &db::Node, receipt: &mut Receipt) -> JobResult {
    let report = operations::call(state, &node.name, &rpc::NodeDoctor {}).await?;
    receipt.reboot_required = Some(report.reboot_required);
    receipt.kernel = converge::kernel_observation(node, &report).cloned();
    state.node_states.record_receipt(report, Utc::now());
    if let Err(error) = crate::realtime::updated(crate::realtime::Record::Node(&node.name)).await {
        tracing::error!(%error, node = node.name, "queue node status after maintenance");
    }

    let tools = db::tools::list(&node.name).await.map_err(db_err)?;
    let liveness = state.presence.of(node);
    let newest = liveness
        .is_online()
        .then(|| state.node_states.newest(&node.name))
        .flatten();
    let agent = state.presence.online_agent(&node.name);
    let fleet_root_ca = db::pki::root_certificate().await.map_err(db_err)?;
    let approved = db::provider_approval::of(&node.name)
        .await
        .map_err(db_err)?;
    let mut desired = converge::desired(node, &tools, fleet_root_ca.as_deref(), approved.as_ref());
    desired.runtimes = converge::runtimes_digest(node).await.map_err(db_err)?;
    // The node's firewall can have changed since the maintenance read its record.
    if let Some(node) = db::get_node(&node.name).await.map_err(db_err)? {
        desired.firewall = node.firewall.wanted;
        desired.firewall_stale = node.firewall.stale;
        desired.firewall_conflict = node.firewall.conflict;
    }
    let items = converge::items(
        &desired,
        newest.as_ref().map(|(report, _)| report),
        agent.as_ref(),
    );
    let health = converge::health(liveness, &items);
    if health != "healthy" || newest.is_none() {
        return Err(operations::JobError::coded(
            "node.doctor_unhealthy",
            format!("node health is {health}"),
        ));
    }
    Ok(Value::Null)
}

fn next_window(now: DateTime<Utc>, time: NaiveTime) -> DateTime<Utc> {
    let date = now.date_naive();
    let today = date.and_time(time).and_utc();
    if today > now {
        today
    } else {
        (date + Days::new(1)).and_time(time).and_utc()
    }
}

/// The configured UTC window, if any.
pub(crate) fn window() -> Option<NaiveTime> {
    let value = std::env::var(WINDOW).ok()?;
    NaiveTime::parse_from_str(&value, "%H:%M")
        .inspect_err(|_| tracing::error!("{WINDOW} must be a UTC time in HH:MM format"))
        .ok()
}

/// Starts the schedule once a UTC window has been configured for the cutover.
pub(crate) async fn schedule(state: AppState) {
    let Some(time) = window() else {
        return;
    };
    loop {
        let now = Utc::now();
        let wait = (next_window(now, time) - now).to_std().unwrap_or_default();
        tokio::time::sleep(wait).await;
        if let Err(error) = start_fleet(&state).await {
            tracing::error!(%error, "could not read the node maintenance fleet");
        }
    }
}

fn nightly_eligible(state: &AppState, node: &db::Node) -> bool {
    managed(node)
        && state.serving_node.as_deref() != Some(node.name.as_str())
        && state.presence.is_online(&node.name)
}

async fn start_fleet(state: &AppState) -> db::Result<()> {
    let mut cursor = None;
    const BATCH: usize = 100;
    loop {
        let nodes = db::list_nodes(cursor.as_deref(), BATCH).await?;
        for node in nodes.iter().filter(|node| nightly_eligible(state, node)) {
            if let Err(error) = start(state, &node.name, "nightly").await {
                tracing::error!(%error, node = %node.name, "could not start node maintenance");
            }
        }
        if nodes.len() < BATCH {
            return Ok(());
        }
        cursor = nodes.last().map(|node| node.name.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{Method, StatusCode};
    use laravel::crypt::{Cipher, Encrypter};
    use std::sync::Arc;

    use crate::{
        api::tests::{TestState, call, finished, state},
        bus::fake::Agent,
    };
    use db::tools::NewTool;

    async fn node(agent: &Agent, name: &str, platform: &str) {
        db::insert_node(name, "host", &[], Utc::now())
            .await
            .unwrap();
        db::sql("UPDATE nodes SET platform = ?2 WHERE name = ?1")
            .unwrap()
            .bind(name)
            .bind(platform)
            .statement()
            .await
            .unwrap();
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        crate::presence::test_seen(name, "test", Utc::now())
            .await
            .unwrap();
    }

    async fn start_manual(s: &TestState, name: &str) -> String {
        let path = format!("/api/v1/nodes/{name}/maintenance/run");
        let (status, response) = call(s, Method::POST, &path, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{response}");
        response["data"]["id"].as_str().unwrap().into()
    }

    async fn query(s: &TestState, name: &str) -> Value {
        let path = format!("/api/v1/nodes/{name}/maintenance/receipts");
        let (status, response) = call(s, Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        response["data"].clone()
    }

    fn report(name: &str, reboot_required: bool, tools: Value) -> Value {
        json!({
            "node": name,
            "observed_at": Utc::now(),
            "roles": {},
            "tools": tools,
            "settings": "",
            "reboot_required": reboot_required,
            "apt_auto_upgrades_disabled": (name == "linux").then_some(true)
        })
    }

    /// A scan that finds each of `packages` (name, architecture, version) with apt.
    fn packages(packages: &[(&str, &str, &str)]) -> Value {
        let rows: Vec<Value> = packages
            .iter()
            .map(|(name, arch, version)| {
                json!({"name": name, "version": version, "installed": [{"version": version, "architecture": arch}]})
            })
            .collect();
        json!({"managers": [{"manager": "apt", "scan_state": "complete", "packages": rows}]})
    }

    fn silent_agent() -> laravel::Application {
        crate::app::testing_with(|s| {
            let agent = Agent::new(|kind, _| panic!("unexpected order {kind}"));
            s.bus =
                Arc::new(crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
        })
    }

    #[laravel::test(app = silent_agent)]
    async fn maintenance_refuses_an_unmanaged_node_and_orders_nothing(app: laravel::Application) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap().clone();
        // An operator device has no agent; an iPad has no maintenance even with one.
        db::access::insert_operator_node("phone", "10.44.0.40", "ios", Utc::now())
            .await
            .unwrap();
        node(&agent, "ipad", "ipados").await;
        for name in ["phone", "ipad"] {
            let path = format!("/api/v1/nodes/{name}/maintenance/run");
            let (status, response) = call(&s, Method::POST, &path, None).await;
            assert_eq!(status, StatusCode::CONFLICT, "{name}: {response}");
            assert_eq!(response["error"]["code"], "node.maintenance_unmanaged");
            assert_eq!(query(&s, name).await, json!([]));
        }
        for (method, action) in [(Method::POST, "run"), (Method::GET, "receipts")] {
            let path = format!("/api/v1/nodes/no-such-node/maintenance/{action}");
            let (status, response) = call(&s, method, &path, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{action}: {response}");
            assert_eq!(response["error"]["code"], "not_found");
        }
        assert_eq!(crate::api::tests::operation_count().await, 0);
        assert!(agent.runs().is_empty());
    }

    #[test]
    fn maintenance_serializes_each_node_and_keeps_pinned_tools_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("hub.db");
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        // `openssl` is only observed: the OS upgrade moves it, and no Tool order names it.
        let scans = std::sync::atomic::AtomicUsize::new(0);
        let agent = Agent::new(move |kind, params| match kind {
            rpc::kind::TOOL_SCAN => {
                let upgraded = scans.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0;
                let (ripgrep, openssl) = if upgraded {
                    ("2.0", "3.1")
                } else {
                    ("1.0", "3.0")
                };
                Ok(packages(&[
                    ("jq", "amd64", "1.0"),
                    ("openssl", "amd64", openssl),
                    ("ripgrep", "amd64", ripgrep),
                ]))
            }
            action::NODE_APT_UPGRADE => {
                assert_eq!(params["managed_packages"], json!(["jq", "ripgrep"]));
                Ok(Value::Null)
            }
            action::TOOL_UPDATE => {
                assert_eq!(params["package"], "ripgrep");
                Ok(json!({"installed_version":"2.0", "outcome": "applied"}))
            }
            rpc::kind::NODE_DOCTOR => {
                let mut facts = report(
                    "linux",
                    true,
                    json!({"apt": {"jq": "1.0", "ripgrep": "2.0"}}),
                );
                facts["kernel"] = json!({"running_release": "6.8.0-85-generic"});
                Ok(facts)
            }
            other => panic!("unexpected action {other}"),
        });
        let app = crate::app::testing_on(&db_path, &key, Arc::clone(&agent));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&app).await;
            node(&agent, "linux", "linux").await;
            for name in ["jq", "ripgrep"] {
                let t = db::tools::insert(
                    &NewTool {
                        node: "linux",
                        manager: "apt",
                        package: name,
                        desired_version: None,
                        version_constraint: None,
                        apt_repository_id: None,
                        release: None,
                        status: "installed",
                        installed_version: Some("1.0"),
                        owned: true,
                    },
                    Utc::now(),
                )
                .await
                .unwrap();
                assert!(!t.pinned);
                if name == "jq" {
                    let (status, reply) = call(
                        &s,
                        Method::PATCH,
                        &format!("/api/v1/tools/{}", t.id),
                        Some(json!({"pinned": true})),
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{reply}");
                    assert_eq!(reply["data"]["pinned"], true);
                }
            }

            agent.hold_nth_kind(action::NODE_APT_UPGRADE, 1);
            let first = start_manual(&s, "linux").await;
            agent.wait_for_held_receipt().await;
            let second = start_manual(&s, "linux").await;
            assert!(
                s.locks
                    .held(&orbit_hub_core::testing::node_lock("linux").await)
            );
            assert_eq!(agent.runs().len(), 2);
            agent.hold(false);
            s.bus.release_held();
            assert_eq!(finished(&s, &first).await["status"], "succeeded");
            assert_eq!(finished(&s, &second).await["status"], "succeeded");

            let kinds: Vec<_> = agent
                .wire_orders()
                .into_iter()
                .map(|run| run.order.kind)
                .collect();
            assert_eq!(
                kinds,
                [
                    rpc::kind::TOOL_SCAN,
                    action::NODE_APT_UPGRADE,
                    action::TOOL_UPDATE,
                    rpc::kind::TOOL_SCAN,
                    rpc::kind::NODE_DOCTOR
                ]
                .repeat(2)
            );
            let receipts = query(&s, "linux").await;
            assert_eq!(receipts[0]["id"], second);
            assert_eq!(receipts[1]["id"], first);
            assert_eq!(receipts[1]["doctor_status"], "succeeded");
            assert_eq!(receipts[1]["reboot_required"], true);
            assert_eq!(receipts[1]["kernel"]["running_release"], "6.8.0-85-generic");
            assert_eq!(
                receipts[1]["kernel"].get("security_update_available"),
                Some(&Value::Null)
            );
            assert_eq!(receipts[1]["items"][1]["status"], "skipped_pinned");
            assert_eq!(receipts[1]["items"][1]["new_version"], "1.0");
            assert_eq!(receipts[1]["items"][2]["old_version"], "1.0");
            assert_eq!(receipts[1]["items"][2]["new_version"], "2.0");
            assert_eq!(receipts[0]["items"][2]["old_version"], "2.0");
            let (_, doctor) = call(&s, Method::GET, "/api/v1/nodes/linux/doctor", None).await;
            assert_eq!(doctor["data"]["reboot_required"], true);
            assert_eq!(doctor["data"]["kernel"], receipts[0]["kernel"]);
            s.node_states.forget("linux");
            assert_eq!(query(&s, "linux").await, receipts);

            // Each receipt names what both of its scans prove, for Tools and other packages alike.
            let change = |package: &str, old: &str, new: &str| {
                json!({"manager": "apt", "package": package, "architecture": "amd64",
                    "old_version": old, "new_version": new})
            };
            assert_eq!(
                receipts[1]["changes"],
                json!([
                    change("openssl", "3.0", "3.1"),
                    change("ripgrep", "1.0", "2.0")
                ])
            );
            assert!(receipts[1]["changes_observed_at"].is_string());
            assert_eq!(receipts[0]["changes"], json!([]));
            assert_eq!(receipts[1]["changes_unverified"], json!([]));
            let records = async || db::tools::list_all("linux").await.unwrap();
            let before = records().await;
            assert_eq!(before.len(), 4, "the agent, two Tools and openssl once");
            let of = |name: &str| before.iter().find(|tool| tool.package == name).unwrap();
            assert!(!of("openssl").managed && !of("openssl").owned);
            assert_eq!(of("openssl").installed_version.as_deref(), Some("3.1"));
            assert!(of("jq").pinned && of("jq").managed);
            assert_eq!(of("jq").installed_version.as_deref(), Some("1.0"));

            // The Hub stops in the middle of a third pass: its receipt fails and claims no change, and no record moved.
            agent.hold_nth_kind(action::NODE_APT_UPGRADE, 3);
            let third = start_manual(&s, "linux").await;
            agent.wait_for_held_receipt().await;
            recover_receipts().await.unwrap();
            let interrupted = &query(&s, "linux").await[0];
            assert_eq!(interrupted["id"], third);
            assert_eq!(interrupted["status"], "failed");
            assert_eq!(interrupted["errors"][0]["code"], "operation.interrupted");
            assert_eq!(interrupted["changes"], Value::Null);
            assert_eq!(interrupted["changes_observed_at"], Value::Null);
            assert_eq!(interrupted["items"], json!([]));
            let kept = |tools: Vec<Tool>| -> Vec<Tool> {
                let aside = |tool| Tool {
                    observation: None,
                    updated_at: DateTime::UNIX_EPOCH,
                    ..tool
                };
                tools.into_iter().map(aside).collect()
            };
            assert_eq!(kept(records().await), kept(before));
        }));
    }

    /// The scan after the pass cannot read apt: no package was removed as far as anyone knows, and the receipt says so.
    #[test]
    fn a_manager_that_cannot_be_read_after_the_pass_claims_no_change() {
        let dir = tempfile::tempdir().unwrap();
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let scans = std::sync::atomic::AtomicUsize::new(0);
        let agent = Agent::new(move |kind, _| match kind {
            rpc::kind::TOOL_SCAN => Ok(
                if scans.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    packages(&[("openssl", "amd64", "3.0")])
                } else {
                    json!({"managers": [{"manager": "apt", "scan_state": "incomplete"}]})
                },
            ),
            action::NODE_APT_UPGRADE => Ok(Value::Null),
            rpc::kind::NODE_DOCTOR => Ok(report("linux", false, json!({}))),
            other => panic!("unexpected action {other}"),
        });
        let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&app).await;
            node(&agent, "linux", "linux").await;
            let op = start_manual(&s, "linux").await;
            assert_eq!(finished(&s, &op).await["status"], "succeeded");
            let receipt = &query(&s, "linux").await[0];
            assert_eq!(receipt["changes"], json!([]));
            assert_eq!(receipt["changes_unverified"], json!(["apt"]));
            let kept = db::tools::list_all("linux").await.unwrap();
            let openssl = kept.iter().find(|tool| tool.package == "openssl").unwrap();
            let seen = openssl.observation.as_ref().unwrap();
            assert_eq!(seen.installed[0].version, "3.0");
            assert!(
                seen.observed_at
                    < receipt["changes_observed_at"]
                        .as_str()
                        .unwrap()
                        .parse::<DateTime<Utc>>()
                        .unwrap()
            );
        }));
    }

    #[test]
    fn nightly_fleet_completes_macos_while_linux_is_blocked_then_records_failure() {
        let dir = tempfile::tempdir().unwrap();
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let agent = Agent::new(|kind, _| match kind {
            rpc::kind::TOOL_SCAN => Err(operations::JobError::coded(
                "tool.scan_failed",
                "test failure",
            )),
            action::NODE_APT_UPGRADE => Err(operations::JobError::coded(
                "apt.test_failed",
                "test failure",
            )),
            rpc::kind::NODE_DOCTOR => {
                let mut facts = report("mac", false, json!({}));
                facts["kernel"] = json!({"running_release": "another-node"});
                Ok(facts)
            }
            other => panic!("unexpected action {other}"),
        });
        let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&app).await;
            node(&agent, "bad-linux", "linux").await;
            node(&agent, "mac", "macos").await;
            agent.hold_kind(action::NODE_APT_UPGRADE);
            start_fleet(&s).await.unwrap();
            agent.wait_for_held_receipt().await;
            let op_id = |name| async move {
                db::sql("SELECT id FROM operations WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND kind = 'node.maintenance'")
                    .unwrap()
                    .bind(name)
                    .scalar::<String>()
                    .await
                    .unwrap()
                    .unwrap()
            };
            assert_eq!(
                finished(&s, &op_id("mac").await).await["status"],
                "succeeded"
            );
            assert_eq!(query(&s, "mac").await[0]["os_status"], "skipped");
            assert_eq!(query(&s, "mac").await[0]["reboot_required"], false);
            // A scan that fails does not fail the pass, and proves no change.
            assert_eq!(query(&s, "mac").await[0]["changes"], Value::Null);
            assert!(query(&s, "mac").await[0].get("kernel").is_none());
            assert_eq!(query(&s, "bad-linux").await, json!([]));
            agent.hold(false);
            s.bus.release_held();
            assert_eq!(
                finished(&s, &op_id("bad-linux").await).await["status"],
                "failed"
            );
            let failed = &query(&s, "bad-linux").await[0];
            assert_eq!(failed["errors"][0]["code"], "apt.test_failed");
            assert_eq!(failed["doctor_status"], "failed");
            assert!(failed["kernel"].is_null());
            assert!(failed["reboot_required"].is_null());
            assert!(
                agent
                    .wire_orders()
                    .iter()
                    .filter(|run| run.node == "mac")
                    .all(|run| [rpc::kind::TOOL_SCAN, rpc::kind::NODE_DOCTOR]
                        .contains(&run.order.kind.as_str()))
            );
        }));
    }

    /// A Mac whose Orbit user is not logged in postpones the Node it has only for Simulators. A caller's own Node is
    /// updated either way.
    #[test]
    fn maintenance_waits_for_the_login_only_with_a_device_node() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let logged_in = Arc::new(AtomicBool::new(false));
        let session = Arc::clone(&logged_in);
        let agent = Agent::new_with_node(move |name, kind, params| {
            let device_only = name == "mini";
            let write = |tool: &Value| {
                assert_eq!(tool["package"], "node");
                assert_eq!(tool["devices"] == true, device_only, "{name}: {tool}");
                if device_only && !session.load(Ordering::Acquire) {
                    json!({"id": tool["id"], "status": "waiting"})
                } else {
                    json!({"id": tool["id"], "status": "installed", "outcome": "applied", "installed_version": "26.0.0"})
                }
            };
            Ok(match kind {
                action::TOOL_UPDATE => write(params),
                action::TOOL_CONVERGE => {
                    json!({"repositories": [], "tools": [write(&params["tools"][0])]})
                }
                rpc::kind::NODE_DOCTOR => report(name, false, json!({"brew": {"node": "25.2.1"}})),
                rpc::kind::TOOL_SCAN => json!({"managers": []}),
                other => panic!("unexpected action {other}"),
            })
        });
        let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&app).await;
            for name in ["mini", "studio"] {
                node(&agent, name, "macos").await;
                let on = orbit_proto::RoleSettings {
                    devices: Some(true),
                    ..Default::default()
                };
                db::node_settings::set_settings(name, &on).await.unwrap();
                let tool = db::tools::insert(
                    &NewTool {
                        node: name,
                        manager: "brew",
                        package: "node",
                        desired_version: None,
                        version_constraint: None,
                        apt_repository_id: None,
                        release: None,
                        status: "installed",
                        installed_version: Some("25.2.1"),
                        owned: true,
                    },
                    Utc::now(),
                )
                .await
                .unwrap();
                db::tools::set_for_devices(tool.id, name == "mini")
                    .await
                    .unwrap();
            }
            let recorded = async |name: &str| {
                db::tools::find(name, "brew", "node")
                    .await
                    .unwrap()
                    .unwrap()
            };
            let maintained = async |name: &str| {
                let op = start_manual(&s, name).await;
                let done = finished(&s, &op).await;
                assert_eq!(done["status"], "succeeded", "{done}");
                let receipt = query(&s, name).await[0].clone();
                let items = receipt["items"].as_array().unwrap();
                items
                    .iter()
                    .find(|i| i["package"] == "node")
                    .unwrap()
                    .clone()
            };

            let before = recorded("mini").await;
            let waiting = maintained("mini").await;
            assert_eq!(waiting["status"], "waiting_for_login");
            assert_eq!(waiting["new_version"], "25.2.1");
            assert_eq!(waiting["error_code"], Value::Null);
            assert_eq!(recorded("mini").await, before);
            let updated = maintained("studio").await;
            assert_eq!(
                (&updated["status"], &updated["new_version"]),
                (&json!("updated"), &json!("26.0.0"))
            );

            // A converge that includes it leaves the record as it was too.
            let path = "/api/v1/nodes/mini/tools/converge";
            let (status, response) = call(
                &s,
                Method::POST,
                path,
                Some(json!({"tool_ids": [before.id]})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{response}");
            let op = response["data"]["id"].as_str().unwrap();
            assert_eq!(finished(&s, op).await["status"], "succeeded");
            let after = recorded("mini").await;
            assert_eq!(
                (after.status, after.installed_version),
                (before.status, before.installed_version)
            );

            logged_in.store(true, Ordering::Release);
            assert_eq!(maintained("mini").await["status"], "updated");
            let updated = recorded("mini").await;
            assert_eq!(updated.installed_version.as_deref(), Some("26.0.0"));
            assert!(updated.for_devices);
        }));
    }

    /// Only the provider rollout changes the AI Router: a nightly update would undo a restore or skip its message.
    #[laravel::test(app = crate::app::testing)]
    async fn maintenance_leaves_the_ai_router_to_its_rollout(app: laravel::Application) {
        let s = state(&app).await;
        db::insert_node("services", "host", &[], Utc::now())
            .await
            .unwrap();
        let tool = db::tools::insert(
            &NewTool {
                node: "services",
                manager: "release",
                package: "cli-proxy-api",
                desired_version: Some("0.0.1"),
                version_constraint: None,
                apt_repository_id: None,
                release: Some(&db::tools::Release {
                    url: orbit_core_yaml::approved::ai_router_url("0.0.1"),
                    sha256: "ab".repeat(32),
                    source: "cli-proxy-api".into(),
                    unit: None,
                    manifest: None,
                }),
                status: "installed",
                installed_version: Some("0.0.1"),
                owned: true,
            },
            Utc::now(),
        )
        .await
        .unwrap();
        let key = orbit_hub_core::testing::node_lock("services").await;
        let claim = s.locks.claim([key], None).await.unwrap();
        let item = update(&s, &tool, &claim).await;
        assert_eq!(
            (item.status.as_str(), item.error_code),
            ("skipped_core", None)
        );
        assert_eq!(item.new_version.as_deref(), Some("0.0.1"));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn an_interrupted_maintenance_keeps_a_failed_receipt(app: laravel::Application) {
        let s = state(&app).await;
        db::insert_node("interrupted", "host", &[], Utc::now())
            .await
            .unwrap();
        let receipt = Receipt {
            id: Uuid::new_v4(),
            node_id: "interrupted".into(),
            started_at: Utc::now(),
            completed_at: None,
            status: Status::Running,
            os_status: Status::Skipped,
            items: Vec::new(),
            doctor_status: Status::Skipped,
            reboot_required: None,
            kernel: None,
            changes: None,
            changes_unverified: Vec::new(),
            changes_observed_at: None,
            errors: Vec::new(),
        };
        store(&receipt).await.unwrap();
        assert_eq!(query(&s, "interrupted").await, json!([]));
        recover_receipts().await.unwrap();

        let saved = query(&s, "interrupted").await;
        assert_eq!(saved[0]["id"], receipt.id.to_string());
        assert_eq!(saved[0]["status"], "failed");
        assert!(saved[0].get("kernel").is_none());
        assert_eq!(saved[0]["errors"][0]["code"], "operation.interrupted");
        assert!(saved[0]["completed_at"].is_string());
    }

    #[test]
    fn nightly_fleet_skips_serving_host_while_manual_run_still_works() {
        let dir = tempfile::tempdir().unwrap();
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let serving = crate::api::tests::SERVING_NODE;
        let agent = Agent::new_with_node(move |node_name, kind, _| match kind {
            rpc::kind::TOOL_SCAN => Ok(json!({"managers": []})),
            action::NODE_APT_UPGRADE => Ok(Value::Null),
            rpc::kind::NODE_DOCTOR => {
                let mut facts = report(node_name, false, json!({}));
                facts["apt_auto_upgrades_disabled"] = json!(true);
                Ok(facts)
            }
            other => panic!("unexpected action {other}"),
        });
        let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&app).await;
            // Adopt the pre-seeded serving host as an online managed Linux node while keeping its
            // WireGuard IP so test HTTP requests continue to authenticate as the serving host.
            db::sql("UPDATE nodes SET agent = 1, platform = 'linux' WHERE name = ?1")
                .unwrap()
                .bind(serving)
                .statement()
                .await
                .unwrap();
            db::record_seal_key(serving, &agent.seal_key(serving))
                .await
                .unwrap();
            crate::presence::test_seen(serving, "test", Utc::now())
                .await
                .unwrap();
            node(&agent, "worker", "linux").await;

            start_fleet(&s).await.unwrap();

            let worker_op: String =
                db::sql("SELECT id FROM operations WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND kind = 'node.maintenance'")
                    .unwrap()
                    .bind("worker")
                    .scalar::<String>()
                    .await
                    .unwrap()
                    .expect("ordinary node should get a nightly maintenance Operation");
            assert_eq!(finished(&s, &worker_op).await["status"], "succeeded");

            let serving_ops: i64 = db::sql(
                "SELECT COUNT(*) FROM operations WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND kind = 'node.maintenance'",
            )
            .unwrap()
            .bind(serving)
            .scalar::<i64>()
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                serving_ops, 0,
                "nightly maintenance must exclude the serving host"
            );
            assert_eq!(query(&s, serving).await, json!([]));

            // Explicit on-demand maintenance on the serving host is still allowed.
            let manual_op = start_manual(&s, serving).await;
            let done = finished(&s, &manual_op).await;
            assert_eq!(done["node"], serving);
            assert_eq!(done["status"], "succeeded");
        }));
    }

    #[test]
    fn verify_accepts_quiet_online_state_past_75s_and_rejects_offline_node() {
        let dir = tempfile::tempdir().unwrap();
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let old_at = Utc::now() - chrono::TimeDelta::minutes(10);
        let agent = Agent::new(move |kind, _| match kind {
            rpc::kind::NODE_DOCTOR => {
                let mut facts = report("linux", false, json!({}));
                facts["observed_at"] = json!(old_at);
                Ok(facts)
            }
            other => panic!("unexpected action {other}"),
        });
        let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&app).await;
            node(&agent, "linux", "linux").await;
            let n = db::get_node("linux").await.unwrap().unwrap();

            let blank_receipt = || Receipt {
                id: Uuid::new_v4(),
                node_id: "linux".into(),
                started_at: Utc::now(),
                completed_at: None,
                status: Status::Running,
                os_status: Status::Succeeded,
                items: Vec::new(),
                doctor_status: Status::Running,
                reboot_required: None,
                kernel: None,
                changes: None,
                changes_unverified: Vec::new(),
                changes_observed_at: None,
                errors: Vec::new(),
            };

            // Online node whose doctor report has observed_at > 75 s ago still verifies healthy.
            let mut receipt = blank_receipt();
            verify(&s, &n, &mut receipt)
                .await
                .expect("quiet online node past 75 s must verify healthy");

            // Offline node fails verification even with a cached healthy state.
            crate::presence::test_seen("linux", "0.1.0", old_at)
                .await
                .unwrap();
            let mut offline_receipt = blank_receipt();
            let err = verify(&s, &n, &mut offline_receipt)
                .await
                .expect_err("offline node must fail maintenance verification");
            assert_eq!(err.code(), "node.doctor_unhealthy");
        }));
    }

    #[test]
    fn window_advances_to_the_next_utc_day_after_the_tick() {
        let window = NaiveTime::from_hms_opt(3, 0, 0).unwrap();
        let now = |hour| {
            DateTime::parse_from_rfc3339(&format!("2026-12-09T{hour:02}:00:00Z"))
                .unwrap()
                .to_utc()
        };
        assert_eq!(next_window(now(2), window), now(3));
        assert_eq!(next_window(now(3), window), now(3) + Days::new(1));
    }
}
