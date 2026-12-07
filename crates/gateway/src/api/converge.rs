//! `node:converge`: one node (`POST /nodes/{node}/converge`), or a list of nodes or every node
//! (`POST /nodes/converge`).
//!
//! Both admit from recorded state only (no live preflight), hold the target nodes and start one
//! `node.converge` Operation that converges every target at once ([`crate::operations::converge`]).

use axum::{body::Bytes, extract::Path, response::Response};
use laravel::{container::Inject, routing::Router};
use serde::Deserialize;
use serde_json::json;

use super::{ApiError, ApiResult, accepted, nodes::check_role};
use crate::{
    AppState, db,
    operations::{self, converge::Target, kind},
};

/// The `node` an Operation over several nodes records; no node can have this name.
pub const MANY: &str = "*";

pub fn routes(route: &mut Router) {
    route.post("/nodes/{node}/converge", node_converge);
    route.post("/nodes/converge", many_converge);
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct NodeBody {
    /// Converge only these assigned roles (and no Tools).
    roles: Option<Vec<String>>,
    /// Run every item, even one the node reports in sync.
    #[serde(default)]
    full: bool,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ManyBody {
    /// The nodes to converge; every node when absent.
    nodes: Option<Vec<String>>,
    #[serde(default)]
    full: bool,
}

/// An optional JSON body: empty means every default.
fn body<T: for<'de> Deserialize<'de> + Default>(bytes: &Bytes) -> ApiResult<T> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(bytes).map_err(|e| ApiError::validation(format!("invalid body: {e}")))
}

/// What converging `node` would converge: its assigned roles and its Tools, or only the roles in
/// `scope` when given.
fn admit(node: &db::Node, scope: Option<&[String]>) -> ApiResult<Target> {
    if let Some(r) = node
        .roles
        .iter()
        .find(|r| matches!(r.status.as_str(), "pending" | "removing"))
    {
        return Err(ApiError::conflict(
            "node.busy",
            format!("role {} on node {} is changing", r.role, node.name),
        ));
    }
    if let Some(scope) = scope {
        for role in scope {
            check_role(role)?;
            if !node.roles.iter().any(|r| &r.role == role) {
                return Err(ApiError::validation(format!(
                    "node {} has no role {role}",
                    node.name
                )));
            }
        }
    }
    Ok(Target::of(node, scope))
}

async fn start(
    state: &AppState,
    op_node: &str,
    op_kind: &str,
    input: serde_json::Value,
    targets: Vec<Target>,
    full: bool,
) -> ApiResult<Response> {
    let names: Vec<String> = targets.iter().map(|t| t.node.clone()).collect();
    let claim = state.node_locks.claim(&names).map_err(|busy| {
        ApiError::conflict("node.busy", format!("another Operation holds node {busy}"))
    })?;
    let op = operations::start(state, op_node, op_kind, input, move |s| {
        operations::converge::run(s, targets, full, false, claim)
    })
    .await?;
    Ok(accepted(op))
}

async fn node_converge(
    state: Inject<AppState>,
    Path(node): Path<String>,
    bytes: Bytes,
) -> ApiResult<Response> {
    let b: NodeBody = body(&bytes)?;
    let n = db::get_node(&node)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("node {node} not found")))?;
    let target = admit(&n, b.roles.as_deref())?;
    let input = json!({"roles": b.roles, "full": b.full});
    start(
        &state,
        &node,
        kind::NODE_CONVERGE,
        input,
        vec![target],
        b.full,
    )
    .await
}

async fn many_converge(state: Inject<AppState>, bytes: Bytes) -> ApiResult<Response> {
    let b: ManyBody = body(&bytes)?;
    let all = db::list_nodes(None, i64::MAX as usize).await?;
    let chosen: Vec<&db::Node> = match &b.nodes {
        None => all.iter().collect(),
        Some(names) => {
            let mut chosen = Vec::new();
            for name in names {
                chosen.push(
                    all.iter()
                        .find(|n| &n.name == name)
                        .ok_or_else(|| ApiError::not_found(format!("node {name} not found")))?,
                );
            }
            chosen
        }
    };
    if chosen.is_empty() {
        return Err(ApiError::validation("there is no node to converge"));
    }
    let targets = chosen
        .into_iter()
        .map(|n| admit(n, None))
        .collect::<ApiResult<Vec<_>>>()?;
    let input = json!({
        "nodes": targets.iter().map(|t| &t.node).collect::<Vec<_>>(),
        "full": b.full,
    });
    start(&state, MANY, kind::NODE_CONVERGE, input, targets, b.full).await
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use axum::http::{Method, StatusCode};
    use chrono::Utc;
    use laravel::Application;
    use orbit_proto::state::{NodeState, RoleState};
    use serde_json::{Value, json};

    use crate::api::tests::{TestState, call, finished, state};
    use crate::db;

    /// A node with `roles` at the given statuses.
    async fn node(name: &str, roles: &[(&str, &str)]) {
        db::insert_node(name, "h", &[], Utc::now()).await.unwrap();
        for (role, status) in roles {
            db::set_role(name, role, status, Utc::now()).await.unwrap();
        }
        // A websocket node in sync holds the current app registry.
        if roles.iter().any(|(role, _)| *role == "websocket") {
            let v = crate::db::websockets::version().await.unwrap();
            crate::db::websockets::record_node(&crate::db::websockets::NodeRecord {
                node: name.into(),
                epoch: v.epoch,
                revision: v.revision,
                address: "10.0.0.7".into(),
                bridge_address: None,
                certificate: "PEM".into(),
                applied_at: Utc::now(),
            })
            .await
            .unwrap();
        }
    }

    /// The node reports `roles` installed, each in sync or not.
    fn report(state: &TestState, name: &str, roles: &[(&str, bool)]) {
        let roles = roles
            .iter()
            .map(|(r, in_sync)| {
                let applied = if *in_sync { "p" } else { "old" };
                let state = RoleState {
                    planned: "p".into(),
                    applied: Some(applied.into()),
                    drift: vec![],
                };
                (r.to_string(), state)
            })
            .collect();
        state.node_states.record(
            NodeState {
                node: name.into(),
                observed_at: Utc::now(),
                roles,
                tools: BTreeMap::new(),
                settings: "s".into(),
                reserved: BTreeMap::new(),
            },
            Utc::now(),
        );
    }

    async fn post(state: &TestState, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        call(state, Method::POST, uri, body).await
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_node_in_sync_gets_no_work_and_its_failed_role_becomes_active(app: Application) {
        let state = state(&app).await;
        node("n1", &[("websocket", "active"), ("database", "failed")]).await;
        report(&state, "n1", &[("websocket", true), ("database", true)]);
        // The node is offline: any request to it would fail, so success proves none was sent.
        let (status, body) = post(&state, "/api/v1/nodes/n1/converge", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["data"]["kind"], "node.converge");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let n1 = &done["result"]["nodes"]["n1"];
        assert_eq!(n1["status"], "unchanged");
        assert_eq!(n1["unchanged"], json!(["role:database", "role:websocket"]));
        let roles = db::list_roles("n1").await.unwrap();
        assert!(roles.iter().all(|r| r.status == "active"), "{roles:?}");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_node_that_differs_gets_work_and_full_ignores_the_state(app: Application) {
        let state = state(&app).await;
        node("n1", &[("websocket", "active")]).await;
        report(&state, "n1", &[("websocket", false)]);
        let (_, body) = post(&state, "/api/v1/nodes/n1/converge", None).await;
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed");
        assert_eq!(done["error"], "n1: node is offline");

        report(&state, "n1", &[("websocket", true)]);
        let (_, body) = post(
            &state,
            "/api/v1/nodes/n1/converge",
            Some(json!({"full": true})),
        )
        .await;
        assert_eq!(body["data"]["input"], json!({"roles": null, "full": true}));
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["error"], "n1: node is offline");
        // A failed converge keeps an active role active.
        let roles = db::list_roles("n1").await.unwrap();
        assert_eq!(roles[0].status, "active");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_node_without_a_fresh_state_gets_work(app: Application) {
        let state = state(&app).await;
        node("n1", &[("websocket", "active")]).await;
        let (_, body) = post(&state, "/api/v1/nodes/n1/converge", None).await;
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["error"], "n1: node is offline");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn admission_refuses_bad_scope_body_and_busy_nodes(app: Application) {
        let state = state(&app).await;
        node("n1", &[("websocket", "active")]).await;
        node("n2", &[("database", "pending")]).await;

        let (status, body) = post(&state, "/api/v1/nodes/nope/converge", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, body) = post(
            &state,
            "/api/v1/nodes/n1/converge",
            Some(json!({"roles": ["database"]})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, body) = post(
            &state,
            "/api/v1/nodes/n1/converge",
            Some(json!({"roles": ["nope"]})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, body) = post(
            &state,
            "/api/v1/nodes/n1/converge",
            Some(json!({"base": true})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        // A role change in progress holds the node.
        let (status, body) = post(&state, "/api/v1/nodes/n2/converge", None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "node.busy");

        // While a converge holds n1, neither another converge nor a role change starts.
        let claim = state.node_locks.claim(&["n1".into()]).unwrap();
        let (status, body) = post(&state, "/api/v1/nodes/n1/converge", None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = post(
            &state,
            "/api/v1/nodes/n1/roles",
            Some(json!({"role": "database"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "node.busy");
        let (status, body) = post(
            &state,
            "/api/v1/nodes/converge",
            Some(json!({"nodes": ["n1"]})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        drop(claim);
        let roles = db::list_roles("n1").await.unwrap();
        assert_eq!(roles.len(), 1, "the refused role add recorded nothing");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn node_reads_show_health_and_the_drift_record_from_each_report(app: Application) {
        let state = state(&app).await;
        node("n1", &[("websocket", "active"), ("database", "active")]).await;
        db::record_heartbeat("n1", "0.1.0", Utc::now())
            .await
            .unwrap();
        let health = |state: &TestState| {
            let state = state.clone();
            async move {
                let (_, list) = call(&state, Method::GET, "/api/v1/nodes", None).await;
                list["data"][0]["health"].clone()
            }
        };
        // No report yet: nothing can be checked.
        assert_eq!(health(&state).await, "unverified");
        let (_, show) = call(&state, Method::GET, "/api/v1/nodes/n1", None).await;
        assert_eq!(show["data"]["drift"]["reported_at"], Value::Null);
        assert_eq!(show["data"]["drift"]["items"][0]["unverifiable"], true);

        // A report where database drifted; the record follows it without any converge.
        report(&state, "n1", &[("websocket", true), ("database", false)]);
        assert_eq!(health(&state).await, "drifted");
        let (_, show) = call(&state, Method::GET, "/api/v1/nodes/n1", None).await;
        assert_eq!(
            show["data"]["drift"]["items"],
            json!([
                {"family": "role", "resource": "database", "expected": "in_sync",
                 "observed": "changed", "matches": false, "unverifiable": false},
                {"family": "role", "resource": "websocket", "expected": "in_sync",
                 "observed": "in_sync", "matches": true, "unverifiable": false},
            ])
        );
        report(&state, "n1", &[("websocket", true), ("database", true)]);
        assert_eq!(health(&state).await, "healthy");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn converging_many_nodes_skips_matching_nodes_and_reports_each(app: Application) {
        let state = state(&app).await;
        node("n1", &[("websocket", "active")]).await;
        node("n2", &[("websocket", "active"), ("database", "active")]).await;
        node("n3", &[("database", "active")]).await;
        report(&state, "n1", &[("websocket", true)]);
        report(&state, "n2", &[("websocket", true), ("database", true)]);

        let (status, body) = post(
            &state,
            "/api/v1/nodes/converge",
            Some(json!({"nodes": ["n1", "n2"]})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["data"]["node"], "*");
        assert_eq!(body["data"]["kind"], "node.converge");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["nodes"]["n1"]["status"], "unchanged");
        assert_eq!(done["result"]["nodes"]["n2"]["status"], "unchanged");

        // Every node by default; n3 reports no state, so it needs work, and it is offline.
        let (_, body) = post(&state, "/api/v1/nodes/converge", None).await;
        assert_eq!(body["data"]["input"]["nodes"], json!(["n1", "n2", "n3"]));
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed");
        assert_eq!(done["error"], "n3: node is offline");

        let (status, _) = post(
            &state,
            "/api/v1/nodes/converge",
            Some(json!({"nodes": ["nope"]})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    fn report_with_tools(
        state: &TestState,
        name: &str,
        roles: &[(&str, bool)],
        tools: &[(&str, &str, &str)],
    ) {
        let roles = roles
            .iter()
            .map(|(r, in_sync)| {
                let applied = if *in_sync { "p" } else { "old" };
                let state = RoleState {
                    planned: "p".into(),
                    applied: Some(applied.into()),
                    drift: vec![],
                };
                (r.to_string(), state)
            })
            .collect();
        let mut by_manager: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        for (manager, package, version) in tools {
            by_manager
                .entry((*manager).into())
                .or_default()
                .insert((*package).into(), (*version).into());
        }
        state.node_states.record(
            NodeState {
                node: name.into(),
                observed_at: Utc::now(),
                roles,
                tools: by_manager,
                settings: "s".into(),
                reserved: BTreeMap::new(),
            },
            Utc::now(),
        );
    }

    fn pin() -> db::tools::Release {
        db::tools::Release {
            url: "https://example.com/orbit.tar.gz".into(),
            sha256: "a".repeat(64),
            source: "bin/orbit".into(),
            unit: None,
        }
    }

    #[test]
    fn tool_only_converge_records_unchanged_failed_roles_as_active() {
        use std::sync::Arc;

        use laravel::crypt::{Cipher, Encrypter};
        use orbit_proto::action;

        use crate::bus::fake::Agent;
        use crate::db::tools as tdb;

        let dir = tempfile::tempdir().unwrap();
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let agent = Agent::new(|kind, params| match kind {
            action::TOOL_CONVERGE => Ok(json!({
                "tools": params["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| json!({"id": t["id"], "status": "installed", "installed_version": "14.1.0"}))
                    .collect::<Vec<_>>()
            })),
            other => Err(format!("unexpected action {other}")),
        });
        let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&app).await;
            let now = Utc::now();
            node("n1", &[("websocket", "active"), ("database", "failed")]).await;
            db::record_seal_key("n1", &agent.seal_key("n1"))
                .await
                .unwrap();
            db::record_heartbeat("n1", "0.1.0", now).await.unwrap();
            let rg = tdb::insert(
                &tdb::NewTool {
                    node: "n1",
                    manager: "apt",
                    package: "ripgrep",
                    desired_version: None,
                    version_constraint: None,
                    apt_repository_id: None,
                    release: None,
                    status: "installed",
                    installed_version: Some("14.1.0"),
                    owned: true,
                },
                now,
            )
            .await
            .unwrap();
            // Roles are in sync, ripgrep is missing: only tool.converge runs.
            report_with_tools(&s, "n1", &[("websocket", true), ("database", true)], &[]);
            let (status, body) = post(&s, "/api/v1/nodes/n1/converge", None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
            assert_eq!(done["result"]["nodes"]["n1"]["status"], "converged");
            assert_eq!(
                done["result"]["nodes"]["n1"]["unchanged"],
                json!(["role:database", "role:websocket"])
            );
            let runs = agent.runs();
            assert!(
                runs.iter().all(|r| r.kind == action::TOOL_CONVERGE),
                "{runs:?}"
            );
            let roles = db::list_roles("n1").await.unwrap();
            assert!(roles.iter().all(|r| r.status == "active"), "{roles:?}");
            assert_eq!(tdb::get(rg.id).await.unwrap().unwrap().status, "installed");
        }));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn converge_settles_failed_met_tools_and_clears_failure(app: Application) {
        use crate::db::tools as tdb;

        let s = state(&app).await;
        let now = Utc::now();
        node("n1", &[("websocket", "active")]).await;
        // Agent Tool whose update timed out on swap heartbeat while the node actually finished v2.
        let agent = tdb::find("n1", "agent", "orbit-agent")
            .await
            .unwrap()
            .unwrap();
        let release = pin();
        tdb::set_intent(agent.id, Some("v2"), None, Some(&release), "updating", now)
            .await
            .unwrap();
        tdb::set_installed(agent.id, Some("v1"), now).await.unwrap();
        tdb::set_failed(agent.id, "update", "tool.agent_swap_unconfirmed", now)
            .await
            .unwrap();
        // A rolled-back Tool already installed at its restored version keeps its rollback code.
        let rolled = tdb::insert(
            &tdb::NewTool {
                node: "n1",
                manager: "release",
                package: "conn-server",
                desired_version: Some("1.0"),
                version_constraint: None,
                apt_repository_id: None,
                release: Some(&release),
                status: "installed",
                installed_version: Some("1.0"),
                owned: true,
            },
            now,
        )
        .await
        .unwrap();
        tdb::restore(
            rolled.id,
            &rolled.intent(),
            crate::operations::tools::ROLLED_BACK,
            now,
        )
        .await
        .unwrap();

        report_with_tools(
            &s,
            "n1",
            &[("websocket", true)],
            &[
                ("agent", "orbit-agent", "v2"),
                ("release", "conn-server", "1.0"),
            ],
        );
        // Node is offline: proves converge sent no tool.converge order and settled from observation.
        let (status, body) = post(&s, "/api/v1/nodes/n1/converge", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["nodes"]["n1"]["status"], "unchanged");

        let (_, show) = call(
            &s,
            Method::GET,
            &format!("/api/v1/tools/{}", agent.id),
            None,
        )
        .await;
        assert_eq!(show["data"]["status"], "installed", "{show}");
        assert_eq!(show["data"]["installed_version"], "v2", "{show}");
        assert_eq!(show["data"]["failed_operation"], Value::Null, "{show}");
        assert_eq!(show["data"]["error_code"], Value::Null, "{show}");

        let kept = tdb::get(rolled.id).await.unwrap().unwrap();
        assert_eq!(kept.status, "installed");
        assert_eq!(
            kept.error_code.as_deref(),
            Some(crate::operations::tools::ROLLED_BACK)
        );
    }

    #[test]
    fn converge_settles_met_owned_tool_with_other_work_and_never_takes_over_unowned() {
        use std::sync::Arc;

        use laravel::crypt::{Cipher, Encrypter};
        use orbit_proto::action;

        use crate::bus::fake::Agent;
        use crate::db::tools as tdb;

        let dir = tempfile::tempdir().unwrap();
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let agent = Agent::new(|kind, params| match kind {
            action::TOOL_CONVERGE => {
                let mut results = Vec::new();
                for t in params["tools"].as_array().unwrap() {
                    if t["package"] == "jq" && t["package_owned"] == false {
                        results.push(json!({
                            "id": t["id"],
                            "status": "failed",
                            "error_code": "tool.package_already_installed",
                            "error": "jq 1.7 is installed and Orbit does not own it; adopt it first",
                        }));
                    } else {
                        results.push(json!({
                            "id": t["id"],
                            "status": "installed",
                            "installed_version": "14.1.0",
                        }));
                    }
                }
                Ok(json!({"tools": results}))
            }
            other => Err(format!("unexpected action {other}")),
        });
        let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&app).await;
            let now = Utc::now();
            node("n1", &[("database", "failed")]).await;
            db::record_seal_key("n1", &agent.seal_key("n1"))
                .await
                .unwrap();
            db::record_heartbeat("n1", "0.1.0", now).await.unwrap();

            // Owned release Tool whose update timed out after the node reached 2.0.0.
            let release = pin();
            let conn = tdb::insert(
                &tdb::NewTool {
                    node: "n1",
                    manager: "release",
                    package: "conn-server",
                    desired_version: Some("2.0.0"),
                    version_constraint: None,
                    apt_repository_id: None,
                    release: Some(&release),
                    status: "installed",
                    installed_version: Some("1.0.0"),
                    owned: true,
                },
                now,
            )
            .await
            .unwrap();
            tdb::set_failed(conn.id, "update", "tool.manager_failed", now)
                .await
                .unwrap();

            // Unowned apt Tool whose first install failed because the host already had jq.
            let jq = tdb::insert(
                &tdb::NewTool {
                    node: "n1",
                    manager: "apt",
                    package: "jq",
                    desired_version: None,
                    version_constraint: None,
                    apt_repository_id: None,
                    release: None,
                    status: "installing",
                    installed_version: None,
                    owned: false,
                },
                now,
            )
            .await
            .unwrap();
            tdb::set_failed(jq.id, "install", "tool.package_already_installed", now)
                .await
                .unwrap();

            report_with_tools(
                &s,
                "n1",
                &[("database", true)],
                &[("release", "conn-server", "2.0.0"), ("apt", "jq", "1.7")],
            );

            let (_, body) = post(&s, "/api/v1/nodes/n1/converge", None).await;
            let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
            // Unowned jq went to the agent and was refused; it was never silently taken over.
            assert_eq!(done["status"], "failed", "{done}");
            assert!(
                done["error"]
                    .as_str()
                    .unwrap()
                    .contains("tool.package_already_installed"),
                "{done}"
            );
            let runs = agent.runs();
            assert_eq!(runs.len(), 1);
            let sent_ids: Vec<i64> = runs[0].params["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["id"].as_i64().unwrap())
                .collect();
            assert_eq!(sent_ids, vec![jq.id]);

            // Even though jq failed, unchanged role database became active and met conn-server settled.
            assert_eq!(
                db::get_role("n1", "database")
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "active"
            );
            let conn = tdb::get(conn.id).await.unwrap().unwrap();
            assert_eq!(conn.status, "installed");
            assert_eq!(conn.installed_version.as_deref(), Some("2.0.0"));
            assert_eq!(conn.failed_operation, None);
            assert_eq!(conn.error_code, None);

            let jq = tdb::get(jq.id).await.unwrap().unwrap();
            assert_eq!(jq.status, "failed");
            assert!(!jq.owned);
            assert_eq!(
                jq.error_code.as_deref(),
                Some("tool.package_already_installed")
            );
        }));
    }

    #[test]
    fn converge_and_role_add_surface_prerequisite_conflict() {
        use std::sync::Arc;

        use laravel::crypt::{Cipher, Encrypter};
        use orbit_proto::action;

        use crate::bus::fake::Agent;

        let dir = tempfile::tempdir().unwrap();
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let agent = Agent::new(|kind, _params| match kind {
            action::NODE_CONVERGE => Ok(json!({
                "roles": {
                    "websocket": {
                        "status": "failed",
                        "error_code": "role.prerequisite_conflict",
                        "error": "/etc/orbit/caddy/Caddyfile is not a regular file",
                        "duration_ms": 1,
                    }
                }
            })),
            action::ROLE_ADD => {
                Err("role.prerequisite_conflict: /etc/orbit/caddy is not a directory".into())
            }
            other => Err(format!("unexpected action {other}")),
        });
        let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&app).await;
            let now = Utc::now();
            node("n1", &[("database", "failed"), ("websocket", "failed")]).await;
            db::record_seal_key("n1", &agent.seal_key("n1"))
                .await
                .unwrap();
            db::record_heartbeat("n1", "0.1.0", now).await.unwrap();
            report(&s, "n1", &[("database", true), ("websocket", false)]);

            let (_, body) = post(&s, "/api/v1/nodes/n1/converge", None).await;
            let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "failed", "{done}");
            assert_eq!(
                done["error"],
                "n1: role websocket: role.prerequisite_conflict: /etc/orbit/caddy/Caddyfile is not a regular file"
            );
            assert_eq!(
                db::get_role("n1", "database").await.unwrap().unwrap().status,
                "active"
            );
            assert_eq!(
                db::get_role("n1", "websocket").await.unwrap().unwrap().status,
                "failed"
            );

            let (status, body) = post(
                &s,
                "/api/v1/nodes/n1/roles",
                Some(json!({"role": "ingress"})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "failed", "{done}");
            assert_eq!(
                done["error"],
                "role ingress: role.prerequisite_conflict: /etc/orbit/caddy is not a directory"
            );
            assert_eq!(
                db::get_role("n1", "ingress").await.unwrap().unwrap().status,
                "failed"
            );
        }));
    }
}
