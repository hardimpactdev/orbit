use crate::{
    api::tests::{call, state},
    db::{self, Operation, Status},
};
use axum::http::{Method, StatusCode};
use chrono::{DateTime, TimeDelta, Utc};
use laravel::Application;
use serde_json::{Value, json};
use uuid::Uuid;
fn sample(kind: &str, input: Value, created_at: DateTime<Utc>, status: Status) -> Operation {
    Operation {
        id: Uuid::new_v4(),
        node: "n1".into(),
        kind: kind.into(),
        input,
        status,
        result: None,
        error: None,
        error_code: None,
        created_at,
        finished_at: (status != Status::Running).then_some(created_at),
    }
}

fn websocket_serving_app() -> Application {
    crate::app::testing_mcp_with(|s| {
        let agent = crate::bus::fake::Agent::new(|kind, params| {
            if kind == orbit_proto::action::WEBSOCKET_LISTENER {
                Ok(json!({
                    "epoch": params["snapshot"]["epoch"],
                    "revision": params["snapshot"]["revision"],
                    "listener": {"bridge_address": null},
                }))
            } else {
                Ok(json!({}))
            }
        });
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

async fn mcp_call(s: &crate::api::tests::TestState, method: &str, params: Value) -> Value {
    use crate::api::tests::HubRequests;
    let res = s
        .app
        .request(Method::POST, "/mcp")
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .await;
    assert!(res.header("x-orbit-request-id").is_some());
    serde_json::from_str(&res.text()).unwrap()
}

async fn mcp_tool(s: &crate::api::tests::TestState, name: &str, arguments: Value) -> (bool, Value) {
    let reply = mcp_call(
        s,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
    .await;
    let result = &reply["result"];
    let body: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    (result["isError"] == true, body)
}

static CANCEL_SIGNAL: tokio::sync::Notify = tokio::sync::Notify::const_new();

fn cancellation_app() -> Application {
    use orbit_proto::{
        action,
        rpc::{self, Call},
    };

    crate::app::testing_mcp_with(|s| {
        let agent = crate::bus::fake::Agent::new(|kind, _| match kind {
            action::INSTANCE_SETUP => Err(rpc::cancelled()),
            rpc::CancelOrder::KIND => {
                CANCEL_SIGNAL.notify_one();
                Ok(json!(rpc::CancelOrderReply::Signaled))
            }
            _ => panic!("unexpected action {kind}"),
        });
        agent.hold_kind(action::INSTANCE_SETUP);
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

#[laravel::test(app = cancellation_app)]
async fn cancellation_returns_before_the_agent_settles_progress_and_releases_locks(
    app: Application,
) {
    use std::time::Duration;

    use crate::operations::{self, kinds::instances::instance_key, progress};
    use orbit_proto::{
        Progress, action,
        rpc::{Call, CancelOrder},
    };

    let s = state(&app).await;
    let node = "n1";
    let instance = 17;
    let agent = s.bus.agent().unwrap();
    db::insert_node(node, "h", &[], Utc::now()).await.unwrap();
    db::record_seal_key(node, &agent.seal_key(node))
        .await
        .unwrap();
    let op = operations::start(
        &s,
        node,
        action::INSTANCE_SETUP,
        json!({"instance_id": instance}),
        |state| async move {
            operations::send_action(&state, node, action::INSTANCE_SETUP, json!({})).await
        },
    )
    .await
    .unwrap();
    agent.wait_for_held_receipt().await;
    let order = agent.runs()[0].order.clone();
    let pending = Progress {
        order: order.clone(),
        phase: "setup".into(),
        state: "running".into(),
        seconds: None,
        detail: None,
    };
    assert!(progress::record(node, &pending).await.unwrap());
    crate::realtime::drain(&s, |_, _| std::future::ready(true)).await;
    let key = instance_key(instance);
    let id = op.id;
    let path = format!("/api/v1/operations/{id}/cancel");
    let wait = Duration::from_secs(5);
    let (status, body) = tokio::time::timeout(wait, call(&s, Method::POST, &path, None))
        .await
        .expect("HTTP returns while the receipt is held");
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["id"], id.to_string());
    assert_eq!(body["data"]["status"], "running");
    assert!(body["data"]["poll_after_seconds"].as_u64().unwrap() > 0);

    let args = json!({"operation": id});
    let (error, body) = tokio::time::timeout(wait, mcp_tool(&s, "operation-cancel", args.clone()))
        .await
        .expect("MCP returns while the receipt is held");
    assert!(!error, "{body}");
    assert_eq!(body["operation"]["id"], id.to_string());
    assert_eq!(body["operation"]["status"], "running");
    assert_eq!(body["poll"]["tool"], "operation-show");
    assert_eq!(
        body["poll"]["after_seconds"],
        body["operation"]["poll_after_seconds"]
    );
    assert!(body["poll"]["after_seconds"].as_u64().unwrap() > 0);

    tokio::time::timeout(wait, CANCEL_SIGNAL.notified())
        .await
        .unwrap();
    assert!(s.locks.held(&key));
    assert_eq!(
        db::get_operation(id).await.unwrap().unwrap().status,
        Status::Running
    );
    crate::realtime::drain(&s, |subject, _| {
        assert_ne!(subject, "orbit.events.operation.updated");
        std::future::ready(true)
    })
    .await;

    s.bus.release_held();
    let _claim = s
        .locks
        .claim([key], Some(wait))
        .await
        .expect("cancellation releases the lock");
    let (status, body) = call(&s, Method::GET, &format!("/api/v1/operations/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "cancelled");
    assert_eq!(body["data"]["poll_after_seconds"], Value::Null);
    assert_eq!(body["data"]["progress"][0]["state"], "cancelled");
    assert!(!progress::record(node, &pending).await.unwrap());
    let requests = agent.runs();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].kind, CancelOrder::KIND);
    assert_eq!(
        requests[1].params,
        json!({"id": order, "kind": action::INSTANCE_SETUP})
    );

    let (_, activity) = call(
        &s,
        Method::GET,
        "/api/v1/activities?command=operation:cancel",
        None,
    )
    .await;
    assert_eq!(activity["data"][0]["target_type"], "operation");
    assert_eq!(activity["data"][0]["target_id"], id.to_string());
    assert_eq!(activity["data"][0]["operation_id"], id.to_string());
    assert_eq!(activity["data"][0]["status"], "succeeded");
    let (error, refusal) = mcp_tool(&s, "operation-cancel", args).await;
    assert!(error, "{refusal}");
    assert_eq!(refusal["status"], 409);
    assert_eq!(refusal["error"]["code"], "operation.already_finished");
}

#[laravel::test(app = websocket_serving_app)]
async fn mcp_operation_list_and_show_match_http_and_follow_websocket_sync(app: Application) {
    let s = state(&app).await;

    // 1. tools/list advertises both tools as read-only.
    let tools = mcp_call(&s, "tools/list", json!({})).await["result"]["tools"]
        .as_array()
        .unwrap()
        .clone();
    for name in ["operation-list", "operation-show"] {
        let entry = tools
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("{name} missing from tools/list"));
        assert_eq!(entry["annotations"]["readOnlyHint"], true);
    }

    // 2. Seed two Operations and compare MCP shapes to HTTP verbatim.
    let now = Utc::now();
    let op_a = sample(
        "node.role_add",
        json!({"role": "database", "secret": "Bearer secret12345678", "nested": {"x": 1}}),
        now - TimeDelta::seconds(35),
        Status::Running,
    );
    let mut op_b = sample(
        "node.action",
        json!({"kind": "ping"}),
        now - TimeDelta::seconds(5),
        Status::Succeeded,
    );
    op_b.node = "n2".into();
    for name in ["n1", "n2"] {
        orbit_hub_core::testing::ensure_node(name).await;
    }
    db::insert_operation(&op_a).await.unwrap();
    db::insert_operation(&op_b).await.unwrap();

    let (st, http_show) = call(
        &s,
        Method::GET,
        &format!("/api/v1/operations/{}", op_a.id),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{http_show}");
    let (is_err, mcp_show) = mcp_tool(&s, "operation-show", json!({"id": op_a.id})).await;
    assert!(!is_err, "{mcp_show}");
    assert_eq!(mcp_show, http_show);
    assert_eq!(
        mcp_show["data"]["input"],
        json!({"role": "database", "secret": "Bearer [REDACTED]"})
    );

    let (st, http_list) = call(
        &s,
        Method::GET,
        "/api/v1/operations?limit=1&status=running&node=n1",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{http_list}");
    let (is_err, mcp_list) = mcp_tool(
        &s,
        "operation-list",
        json!({"limit": 1, "status": "running", "node": "n1"}),
    )
    .await;
    assert!(!is_err, "{mcp_list}");
    assert_eq!(mcp_list, http_list);

    // Cursor pagination over MCP matches HTTP.
    let (is_err, page1) = mcp_tool(&s, "operation-list", json!({"limit": 1})).await;
    assert!(!is_err, "{page1}");
    let cursor = page1["meta"]["next_cursor"].as_str().unwrap().to_owned();
    let (is_err, page2) =
        mcp_tool(&s, "operation-list", json!({"limit": 1, "cursor": cursor})).await;
    assert!(!is_err, "{page2}");
    assert_eq!(page2["data"][0]["id"], op_a.id.to_string());
    assert_eq!(page2["meta"]["next_cursor"], Value::Null);

    // 3. Validation and not-found errors match HTTP envelopes with status.
    let (is_err, err_missing) = mcp_tool(&s, "operation-show", json!({})).await;
    assert!(is_err);
    assert_eq!(err_missing["status"], 422);
    assert_eq!(err_missing["error"]["code"], "validation.failed");

    let (is_err, err_missing_op) =
        mcp_tool(&s, "operation-show", json!({"id": "not-a-uuid"})).await;
    assert!(is_err);
    assert_eq!(err_missing_op["status"], 404);
    assert_eq!(err_missing_op["error"]["code"], "not_found");

    let (is_err, err_bad_status) = mcp_tool(&s, "operation-list", json!({"status": "bogus"})).await;
    assert!(is_err);
    assert_eq!(err_bad_status["status"], 422);
    assert_eq!(err_bad_status["error"]["code"], "validation.failed");

    let (is_err, err_bad_limit) = mcp_tool(&s, "operation-list", json!({"limit": 0})).await;
    assert!(is_err);
    assert_eq!(err_bad_limit["status"], 422);
    assert_eq!(err_bad_limit["error"]["code"], "validation.failed");

    // 4. Operation-starting MCP tool (`websocket-sync`) can be followed end-to-end over MCP.
    db::insert_node("ws", "10.0.0.7", &["websocket".into()], now)
        .await
        .unwrap();
    db::set_role("ws", "websocket", "active", now)
        .await
        .unwrap();
    let seal_key = s.bus.agent().unwrap().seal_key("ws");
    db::record_seal_key("ws", &seal_key).await.unwrap();
    crate::presence::test_heartbeat("ws", now).await.unwrap();

    let (is_err, started) = mcp_tool(&s, "websocket-sync", json!({})).await;
    assert!(!is_err, "{started}");
    let sync_id = started["operation"]["id"].as_str().unwrap();
    assert_eq!(started["operation"]["kind"], "websocket.sync");
    assert_eq!(
        started["poll"],
        json!({"tool": "operation-show", "after_seconds": 2})
    );
    assert_eq!(started["operation"]["poll_after_seconds"], 2);

    let (is_err, shown) = mcp_tool(&s, "operation-show", json!({"id": sync_id})).await;
    assert!(!is_err, "{shown}");
    assert_eq!(shown["data"]["id"], sync_id);

    let (is_err, synced_list) =
        mcp_tool(&s, "operation-list", json!({"kind": "websocket.sync"})).await;
    assert!(!is_err, "{synced_list}");
    assert_eq!(synced_list["data"][0]["id"], sync_id);

    // 5. MCP tool calls are audited in activities (reads under include_reads, errors always).
    let (st, failed_show) = call(
        &s,
        Method::GET,
        "/api/v1/activities?command=operation:show&status=failed",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{failed_show}");
    assert_eq!(failed_show["data"].as_array().unwrap().len(), 2);

    let (st, ok_show) = call(
        &s,
        Method::GET,
        &format!(
            "/api/v1/activities?include_reads=true&command=operation:show&target_type=operation&target_id={sync_id}"
        ),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ok_show}");
    assert_eq!(ok_show["data"].as_array().unwrap().len(), 1);
    assert_eq!(ok_show["data"][0]["target_node"], "ws");

    let (st, sync_act) = call(
        &s,
        Method::GET,
        "/api/v1/activities?command=websocket:sync",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{sync_act}");
    assert_eq!(sync_act["data"][0]["operation_id"], sync_id);
    assert_eq!(sync_act["data"][0]["target_node"], "ws");
}
