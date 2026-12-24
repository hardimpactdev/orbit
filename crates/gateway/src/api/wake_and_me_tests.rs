//! `instance:wake` and `conn:me` through the Gateway's real router, over HTTP and over MCP, read with the shared
//! decoders in `orbit-hub-shared-operations` and compared with the published document and frozen data.
//!
//! Both operations keep their pre-definition behavior: who may call them, every answer and code, the optional
//! `Idempotency-Key` (an HTTP header that MCP forwards from the `/mcp` request, never a tool argument), Activity
//! linkage, the `conn` extension switch and the tools' inputs. Every fixture is synthetic and in memory: no node
//! answers, so no wake reaches a container.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_gateway_core::operations as ops;
use orbit_hub_shared_operations::{
    BoundProfile, ConnMe, ErrorCode, OperationStatus, Reply, conn_me, instance_wake,
};
use serde_json::{Value, json};

use super::idempotency::{ENDPOINTS, normalize};
use super::tests::{GatewayRequests, SERVING_NODE, instance_on, operation_count, settle, state};
use crate::db::{self, activities, instances as idb};

const PHONE: &str = "phone";
const PHONE_IP: [u8; 4] = [10, 44, 0, 12];
const LAPTOP: &str = "laptop";
const TABLET: &str = "tablet";
const TABLET_IP: [u8; 4] = [10, 44, 0, 14];
const LAPTOP_IP: [u8; 4] = [10, 44, 0, 13];
const STRANGER_IP: [u8; 4] = [192, 0, 2, 31];

/// The MCP inputs `tools/list` showed for both tools before they were defined in Rust (generated from the base
/// `docs/openapi.json`): only path parameters, never the `Idempotency-Key` header.
fn frozen_wake_tool() -> Value {
    json!({
        "name": "instance-wake",
        "title": "instance:wake",
        "description": "`instance:wake` POST /api/v1/instances/{instance}/wake.",
        "inputSchema": {
            "type": "object",
            "properties": {"instance": {
                "type": "integer", "minimum": 1, "description": "Numeric Instance ID.", "example": 12,
            }},
            "required": ["instance"],
            "additionalProperties": false,
        },
        "annotations": {
            "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false,
        },
    })
}

fn frozen_me_tool() -> Value {
    json!({
        "name": "conn-me",
        "title": "conn:me",
        "description": "`conn:me` GET /api/v1/conn/me.",
        "inputSchema": {"type": "object", "properties": {}, "required": [], "additionalProperties": false},
        "annotations": {
            "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false,
        },
    })
}

/// The keys of a `202` wake answer's Operation before the definition, in the order the Gateway wrote them: the full
/// public input and no `progress`.
const FROZEN_ACCEPTED_KEYS: &[&str] = &[
    "id",
    "node",
    "kind",
    "input",
    "status",
    "result",
    "error",
    "error_code",
    "created_at",
    "finished_at",
    "poll_after_seconds",
];

/// A registered peer `node` at `ip` with a grant to each of `grants`.
async fn peer(node: &str, ip: &str, grants: &[&str]) {
    let now = Utc::now();
    assert!(
        db::access::insert_operator_node(node, ip, "macos", now)
            .await
            .unwrap()
    );
    for grant in grants {
        assert!(db::access::add_grant(node, grant, now).await.unwrap());
    }
}

/// One HTTP answer: status, raw body, parsed body.
struct Http {
    status: StatusCode,
    bytes: Vec<u8>,
    json: Value,
}

async fn http(
    app: &Application,
    method: Method,
    uri: &str,
    ip: [u8; 4],
    headers: &[(&str, &str)],
) -> Http {
    let mut request = app.request(method, uri).with_ip(ip);
    for (name, value) in headers {
        request = request.header(name, *value);
    }
    let response = request.await;
    let text = response.text();
    Http {
        status: response.status(),
        json: serde_json::from_str(&text).unwrap_or(Value::Null),
        bytes: text.into_bytes(),
    }
}

/// One MCP `tools/call`: a tool result (whether it is an error, and the API text it carries), or the `/mcp`
/// endpoint's own refusal before any tool runs. `/mcp` admits only callers with Gateway authority.
#[derive(Debug)]
enum Mcp {
    Result(bool, Value),
    Refused(StatusCode, Value),
}

async fn mcp_call(
    app: &Application,
    ip: [u8; 4],
    headers: &[(&str, &str)],
    name: &str,
    arguments: Value,
) -> Mcp {
    let mut request = app.post("/mcp").with_ip(ip);
    for (name, value) in headers {
        request = request.header(name, *value);
    }
    let response = request
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}}))
        .await;
    let reply: Value = serde_json::from_str(&response.text()).unwrap();
    if response.status() != StatusCode::OK {
        return Mcp::Refused(response.status(), reply);
    }
    let result = &reply["result"];
    Mcp::Result(
        result["isError"].as_bool().expect("a tool result"),
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap(),
    )
}

/// A tool result the call must give.
async fn tool(
    app: &Application,
    ip: [u8; 4],
    headers: &[(&str, &str)],
    name: &str,
    arguments: Value,
) -> (bool, Value) {
    match mcp_call(app, ip, headers, name, arguments).await {
        Mcp::Result(error, text) => (error, text),
        refused @ Mcp::Refused(..) => panic!("{name} reached no tool: {refused:?}"),
    }
}

async fn tools(app: &Application, ip: [u8; 4]) -> Vec<Value> {
    let reply: Value = app
        .post("/mcp")
        .with_ip(ip)
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}))
        .await
        .json();
    reply["result"]["tools"].as_array().unwrap().clone()
}

fn listed<'a>(tools: &'a [Value], name: &str) -> Option<&'a Value> {
    tools.iter().find(|tool| tool["name"] == name)
}

/// The documented refusal `body` decodes to with `decode`, which must be `expected`.
fn refusal<T: std::fmt::Debug>(
    decoded: Result<Reply<T>, orbit_hub_shared_operations::DecodeError>,
    expected: &ErrorCode,
) {
    match decoded {
        Ok(Reply::Refusal(code, body)) => {
            assert_eq!(code, expected);
            assert_eq!(body.error.code, expected.code);
        }
        other => panic!(
            "expected {} {}, got {other:?}",
            expected.status, expected.code
        ),
    }
}

fn wake_refusal(answer: &Http, expected: &ErrorCode) {
    assert_eq!(answer.status.as_u16(), expected.status, "{}", answer.json);
    refusal(
        instance_wake::decode(answer.status.as_u16(), &answer.bytes),
        expected,
    );
}

/// The MCP error text for an HTTP refusal: `{"status", "error"}` with the same code.
fn same_refusal(http: &Http, mcp: &(bool, Value)) {
    assert!(mcp.0, "{}", mcp.1);
    assert_eq!(mcp.1["status"], http.status.as_u16(), "{}", mcp.1);
    assert_eq!(
        mcp.1["error"]["code"], http.json["error"]["code"],
        "{}",
        mcp.1
    );
}

/// `/mcp` refuses a caller without Gateway authority itself, with the HTTP refusal's status and code, before any tool
/// (and so any inner admission) runs.
fn refused_at_mcp(http: &Http, mcp: &Mcp) {
    let Mcp::Refused(status, body) = mcp else {
        panic!("/mcp admitted the call: {mcp:?}");
    };
    assert_eq!(*status, http.status, "{body}");
    assert_eq!(body["error"]["code"], http.json["error"]["code"], "{body}");
}

fn wake_uri(id: impl std::fmt::Display) -> String {
    format!("/api/v1/instances/{id}/wake")
}

/// The wake as the decoder reads it, checked against the frozen keys and the Instance it names.
fn accepted_wake(answer: &Http, instance: i64) -> instance_wake::Answer {
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.json);
    let keys: Vec<&str> = answer.json["data"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, FROZEN_ACCEPTED_KEYS, "{}", answer.json);
    let Ok(Reply::Answer(op)) = instance_wake::decode(202, &answer.bytes) else {
        panic!("a 202 wake decodes: {}", answer.json);
    };
    assert_eq!(op.kind, "instance.wake");
    assert_eq!(op.input, json!({"instance_id": instance}));
    assert!(op.progress.is_none());
    op
}

/// An active development Instance on node `dev`, and the peers: `phone` with Gateway authority (a grant to the
/// serving node, which MCP needs), `tablet` with a grant to `dev` only, `laptop` with a grant to another node only.
async fn wake_fixture() -> i64 {
    db::insert_node("dev", "10.0.0.9", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::insert_node("other", "10.0.0.10", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    super::tests::record_serving().await;
    peer(PHONE, "10.44.0.12", &[SERVING_NODE]).await;
    peer(TABLET, "10.44.0.14", &["dev"]).await;
    peer(LAPTOP, "10.44.0.13", &["other"]).await;
    instance_on("dev", "shop", "laravel-app", idb::status::ACTIVE).await
}

/// Waits until no Operation runs, so the next wake finds the Instance free.
async fn settle_all(app: &Application) {
    let s = state(app).await;
    let rows = db::sql("SELECT id FROM operations")
        .unwrap()
        .select()
        .await
        .unwrap();
    for row in rows {
        let id: String = row.try_get(0).unwrap();
        settle(&s, &json!({"id": id})).await;
    }
}

/// The definitions name the routes the Gateway registered before: same method, path and tool, `conn:me` behind the
/// `conn` switch, and the wake still an Operation start the idempotency middleware covers, beside instance:sleep.
#[laravel::test(app = crate::app::testing_mcp)]
async fn wake_and_me_registrations_keep_their_routes_tools_and_switch(_app: Application) {
    let catalogue = crate::api::catalogue();
    let find = |name: &str| {
        catalogue
            .iter()
            .find(|op| op.name == name)
            .unwrap_or_else(|| panic!("{name} is registered"))
    };
    for (defined, extension) in [
        (&instance_wake::OPERATION, None),
        (&conn_me::OPERATION, Some("conn")),
    ] {
        let registered = find(defined.name);
        assert_eq!(
            (registered.method.as_str(), registered.path.as_str()),
            (defined.method.as_str(), defined.path)
        );
        assert!(registered.tool, "{} stays an MCP tool", defined.name);
        assert!(!defined.auth.http_only, "{}", defined.name);
        assert_eq!(registered.extension, extension, "{}", defined.name);
        assert!(registered.audit, "{} records Activity", defined.name);
    }
    let sleep = find("instance:sleep");
    assert_eq!(
        (sleep.method.as_str(), sleep.path.as_str(), sleep.tool),
        ("POST", "/api/v1/instances/{instance}/sleep", true)
    );
    for (name, method, path) in [
        ("conn:me:profile", "PUT", "/api/v1/conn/me/profile"),
        ("conn:profile:list", "GET", "/api/v1/conn/profiles"),
    ] {
        let op = find(name);
        assert_eq!((op.method.as_str(), op.path.as_str()), (method, path));
        assert_eq!(op.extension, Some("conn"));
    }
    let session = find("conn:environment:session");
    assert!(!session.tool, "the held session stays HTTP-only");

    let wake = ENDPOINTS
        .iter()
        .find(|e| e.method == "POST" && e.path == normalize(instance_wake::OPERATION.path))
        .expect("the wake takes an Idempotency-Key");
    assert_eq!(format!("{:?}", wake.scope), "Fixed(\"instance.wake\")");
    assert!(
        !ENDPOINTS
            .iter()
            .any(|e| e.path == normalize(conn_me::OPERATION.path)),
        "a read takes no key"
    );
}

/// The published document carries each operation as the definition does, the optional key header included, and the
/// tool inputs `tools/list` shows are the frozen ones: MCP never offers the key as an argument.
#[laravel::test(app = crate::app::testing_mcp)]
async fn wake_and_me_tools_list_their_frozen_inputs(app: Application) {
    let openapi: Value =
        serde_json::from_str(include_str!("../../../../docs/openapi.json")).unwrap();
    let wake = &openapi["paths"][instance_wake::OPERATION.path]["post"];
    assert_eq!(
        wake["parameters"],
        json!([
            {"$ref": "#/components/parameters/InstanceId"},
            {"$ref": "#/components/parameters/IdempotencyKey"},
        ])
    );
    let key = &openapi["components"]["parameters"]["IdempotencyKey"];
    assert_eq!(
        (&key["name"], &key["in"], &key["required"]),
        (&json!("Idempotency-Key"), &json!("header"), &json!(false))
    );
    assert!(
        openapi["paths"][conn_me::OPERATION.path]["get"]
            .get("parameters")
            .is_none()
    );

    record_serving_and_enable(&app).await;
    let listed_tools = tools(&app, PHONE_IP).await;
    assert_eq!(
        listed(&listed_tools, "instance-wake"),
        Some(&frozen_wake_tool())
    );
    assert_eq!(listed(&listed_tools, "conn-me"), Some(&frozen_me_tool()));
}

async fn record_serving_and_enable(app: &Application) {
    super::tests::record_serving().await;
    peer(PHONE, "10.44.0.12", &[SERVING_NODE]).await;
    let s = state(app).await;
    let (status, body) =
        super::tests::call(&s, Method::POST, "/api/v1/extensions/conn/enable", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A wake over HTTP and over MCP: the same admission, `202` with the running `instance.wake` Operation, the same
/// replay of a key (across both transports, one Operation), the same refusals of a changed or invalid key, and an
/// Activity row linked to the Operation each time.
#[laravel::test(app = crate::app::testing_mcp)]
async fn instance_wake_answers_and_replays_alike_over_http_and_mcp(app: Application) {
    let id = wake_fixture().await;
    let request_id = "0d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81";

    // HTTP, keyed: one Operation, replayed byte for byte in its Operation id.
    let first = http(
        &app,
        Method::POST,
        &wake_uri(id),
        TABLET_IP,
        &[
            ("Idempotency-Key", "wake-1"),
            ("x-orbit-request-id", request_id),
        ],
    )
    .await;
    let op = accepted_wake(&first, id);
    assert_eq!(op.node, "dev");
    assert!(matches!(
        op.status,
        OperationStatus::Queued | OperationStatus::Running
    ));
    assert!(op.poll_after_seconds.is_some());
    assert_eq!(operation_count().await, 1);
    let replay = http(
        &app,
        Method::POST,
        &wake_uri(id),
        TABLET_IP,
        &[("Idempotency-Key", "wake-1")],
    )
    .await;
    assert_eq!(accepted_wake(&replay, id).id, op.id);
    assert_eq!(
        replay.json["data"]["created_at"],
        first.json["data"]["created_at"]
    );
    assert_eq!(operation_count().await, 1);

    // A grant to the Instance's node does not reach /mcp, which needs Gateway authority.
    refused_at_mcp(
        &Http {
            status: StatusCode::FORBIDDEN,
            json: json!({"error": {"code": "node_access.required"}}),
            bytes: Vec::new(),
        },
        &mcp_call(
            &app,
            TABLET_IP,
            &[("Idempotency-Key", "wake-1")],
            "instance-wake",
            json!({"instance": id}),
        )
        .await,
    );

    // Keys are scoped by caller: the HTTP wake replays over MCP (the key forwarded from the /mcp request) for the
    // same caller, one Operation.
    settle_all(&app).await;
    let phone_first = http(
        &app,
        Method::POST,
        &wake_uri(id),
        PHONE_IP,
        &[("Idempotency-Key", "wake-1")],
    )
    .await;
    let phone_op = accepted_wake(&phone_first, id);
    assert_ne!(phone_op.id, op.id);
    assert_eq!(operation_count().await, 2);
    let (error, mcp) = tool(
        &app,
        PHONE_IP,
        &[("Idempotency-Key", "wake-1")],
        "instance-wake",
        json!({"instance": id}),
    )
    .await;
    assert!(!error, "{mcp}");
    assert_eq!(mcp["operation"]["id"], phone_op.id.as_str());
    // A replay shows the Operation as it is now; the poll follows its own `poll_after_seconds`.
    assert_eq!(mcp["poll"]["tool"], "operation-show");
    assert_eq!(
        mcp["poll"]["after_seconds"],
        mcp["operation"]["poll_after_seconds"]
    );
    assert_eq!(operation_count().await, 2);

    // The key with another target conflicts on both transports, and admits nothing.
    let other = instance_on("dev", "blog", "laravel-app", idb::status::ACTIVE).await;
    let conflict = http(
        &app,
        Method::POST,
        &wake_uri(other),
        PHONE_IP,
        &[("Idempotency-Key", "wake-1")],
    )
    .await;
    wake_refusal(
        &conflict,
        &orbit_hub_shared_operations::IDEMPOTENCY_CONFLICT,
    );
    let mcp_conflict = tool(
        &app,
        PHONE_IP,
        &[("Idempotency-Key", "wake-1")],
        "instance-wake",
        json!({"instance": other}),
    )
    .await;
    same_refusal(&conflict, &mcp_conflict);

    // An invalid key is refused before the target is read, on both transports.
    let invalid = http(
        &app,
        Method::POST,
        &wake_uri(999_999),
        PHONE_IP,
        &[("Idempotency-Key", "bad key")],
    )
    .await;
    wake_refusal(&invalid, &orbit_hub_shared_operations::VALIDATION_FAILED);
    assert!(invalid.json["error"]["details"]["Idempotency-Key"][0].is_string());
    let mcp_invalid = tool(
        &app,
        PHONE_IP,
        &[("Idempotency-Key", "bad key")],
        "instance-wake",
        json!({"instance": id}),
    )
    .await;
    same_refusal(&invalid, &mcp_invalid);
    assert_eq!(operation_count().await, 2);

    // The key is no tool argument: MCP refuses it like any unknown argument and starts nothing.
    let (error, argument) = tool(
        &app,
        PHONE_IP,
        &[],
        "instance-wake",
        json!({"instance": id, "Idempotency-Key": "wake-2"}),
    )
    .await;
    assert!(error, "{argument}");
    assert_eq!(argument["status"], 422);
    assert_eq!(argument["error"]["code"], "validation.failed");
    assert_eq!(operation_count().await, 2);

    // Unkeyed, a fresh wake over MCP is a new Operation once the first has ended.
    settle_all(&app).await;
    let mcp_request_id = "1d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81";
    let (error, fresh) = tool(
        &app,
        PHONE_IP,
        &[("x-orbit-request-id", mcp_request_id)],
        "instance-wake",
        json!({"instance": id}),
    )
    .await;
    assert!(!error, "{fresh}");
    assert_eq!(fresh["operation"]["kind"], "instance.wake");
    assert_eq!(fresh["operation"]["input"], json!({"instance_id": id}));
    assert_eq!(
        fresh["poll"],
        json!({"tool": "operation-show", "after_seconds": 2})
    );
    assert_ne!(fresh["operation"]["id"], phone_op.id.as_str());
    assert_eq!(operation_count().await, 3);

    // Activity links each start to its Operation and Instance, on both transports.
    for (request, caller, operation) in [
        (request_id, TABLET, op.id.clone()),
        (
            mcp_request_id,
            PHONE,
            fresh["operation"]["id"].as_str().unwrap().to_owned(),
        ),
    ] {
        let rows = activities::list(
            &activities::Filter {
                request_id: Some(request),
                ..activities::Filter::default()
            },
            10,
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "{request}");
        let row = &rows[0];
        assert_eq!(row.command, "instance:wake");
        assert_eq!(row.status, "succeeded");
        assert_eq!(row.caller_node.as_deref(), Some(caller));
        assert_eq!(row.operation_id.as_deref(), Some(operation.as_str()));
        assert_eq!(
            (row.target_type.as_deref(), row.target_id.as_deref()),
            (Some("instance"), Some(id.to_string().as_str()))
        );
        assert_eq!(row.target_node.as_deref(), Some("dev"));
    }
}

/// Who may wake: an unknown address, a peer without a grant to the Instance's node, and (for an Instance that does not
/// exist) a peer without Gateway authority are refused before anything starts. Over MCP such a peer is refused with
/// the same status and code by `/mcp` itself, which needs Gateway authority. A caller with Gateway authority reads the
/// 404 over both.
#[laravel::test(app = crate::app::testing_mcp)]
async fn instance_wake_refuses_the_same_callers_over_http_and_mcp(app: Application) {
    let id = wake_fixture().await;

    let stranger = http(&app, Method::POST, &wake_uri(id), STRANGER_IP, &[]).await;
    wake_refusal(
        &stranger,
        &orbit_hub_shared_operations::PEER_IDENTITY_UNKNOWN,
    );

    let denied = http(&app, Method::POST, &wake_uri(id), LAPTOP_IP, &[]).await;
    wake_refusal(&denied, &orbit_hub_shared_operations::NODE_ACCESS_REQUIRED);
    assert_eq!(
        denied.json["error"]["details"]["serving_node"]["name"], "dev",
        "{}",
        denied.json
    );
    let mcp_denied = mcp_call(
        &app,
        LAPTOP_IP,
        &[],
        "instance-wake",
        json!({"instance": id}),
    )
    .await;
    refused_at_mcp(&denied, &mcp_denied);

    let hidden = http(&app, Method::POST, &wake_uri(999_999), TABLET_IP, &[]).await;
    wake_refusal(&hidden, &orbit_hub_shared_operations::NODE_ACCESS_REQUIRED);

    let missing = http(&app, Method::POST, &wake_uri(999_999), PHONE_IP, &[]).await;
    wake_refusal(&missing, &orbit_hub_shared_operations::NOT_FOUND);
    let mcp_missing = tool(
        &app,
        PHONE_IP,
        &[],
        "instance-wake",
        json!({"instance": 999_999}),
    )
    .await;
    same_refusal(&missing, &mcp_missing);
    assert_eq!(operation_count().await, 0);

    // A refused call records a failed Activity with its code and no Operation.
    let rows = activities::list(
        &activities::Filter {
            command: Some("instance:wake"),
            caller_node: Some(LAPTOP),
            ..activities::Filter::default()
        },
        10,
    )
    .await
    .unwrap();
    assert_eq!(
        rows.len(),
        2,
        "the HTTP refusal, and the tool call /mcp refused before it ran"
    );
    for row in rows {
        assert_eq!(row.status, "failed");
        assert_eq!(row.error_code.as_deref(), Some("node_access.required"));
        assert_eq!(row.operation_id, None);
    }
}

/// The lifecycle refusals: busy while another Operation holds the Instance, a conflict when it is not active, and no
/// live release for a production Instance. Each decodes as a documented `409` and MCP answers the same; none starts an
/// Operation.
#[laravel::test(app = crate::app::testing_mcp)]
async fn instance_wake_lifecycle_refusals_match_over_http_and_mcp(app: Application) {
    let id = wake_fixture().await;

    let held = ops::record("dev", "instance.sleep", json!({"instance_id": id}))
        .await
        .unwrap();
    let busy = http(&app, Method::POST, &wake_uri(id), PHONE_IP, &[]).await;
    wake_refusal(&busy, &instance_wake::LIFECYCLE_BUSY);
    same_refusal(
        &busy,
        &tool(
            &app,
            PHONE_IP,
            &[],
            "instance-wake",
            json!({"instance": id}),
        )
        .await,
    );
    let mut done = held;
    done.status = db::Status::Failed;
    done.finished_at = Some(Utc::now());
    db::finish_operation(&done).await.unwrap();

    idb::set_status(id, idb::status::FAILED, Utc::now())
        .await
        .unwrap();
    let inactive = http(&app, Method::POST, &wake_uri(id), PHONE_IP, &[]).await;
    wake_refusal(&inactive, &instance_wake::LIFECYCLE_CONFLICT);
    same_refusal(
        &inactive,
        &tool(
            &app,
            PHONE_IP,
            &[],
            "instance-wake",
            json!({"instance": id}),
        )
        .await,
    );

    let production = instance_on("dev", "store", "laravel-app", idb::status::ACTIVE).await;
    db::sql("UPDATE instances SET kind = ?1 WHERE id = ?2")
        .unwrap()
        .bind(idb::kind::PRODUCTION)
        .bind(production)
        .statement()
        .await
        .unwrap();
    let unreleased = http(&app, Method::POST, &wake_uri(production), PHONE_IP, &[]).await;
    wake_refusal(&unreleased, &instance_wake::RELEASE_UNAVAILABLE);
    same_refusal(
        &unreleased,
        &tool(
            &app,
            PHONE_IP,
            &[],
            "instance-wake",
            json!({"instance": production}),
        )
        .await,
    );

    // Only the fixture's held Operation exists: no refusal started a wake.
    assert_eq!(operation_count().await, 1);
}

/// `conn:me` over HTTP and MCP: refused with `409 extension.disabled` while the switch is off, the tool leaves
/// `tools/list` then; the unbound and bound answers are the shared fixture's and decode as `ConnMe`; a peer without
/// any grant and an unknown address are refused the same way. The bound answer stays what `PUT /conn/me/profile` says.
#[laravel::test(app = crate::app::testing_mcp)]
async fn conn_me_answers_and_refuses_alike_over_http_and_mcp(app: Application) {
    let fixture: Value =
        serde_json::from_str(include_str!("../../../../contracts/conn-me.json")).unwrap();
    super::tests::record_serving().await;
    db::insert_node("dev", "10.0.0.9", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    peer(TABLET, "10.44.0.14", &["dev"]).await;
    peer(PHONE, "10.44.0.12", &[SERVING_NODE]).await;
    peer(LAPTOP, "10.44.0.13", &[]).await;

    let off = http(&app, Method::GET, "/api/v1/conn/me", PHONE_IP, &[]).await;
    assert_eq!(off.status, StatusCode::CONFLICT, "{}", off.json);
    refusal(
        conn_me::decode(409, &off.bytes),
        &orbit_hub_shared_operations::EXTENSION_DISABLED,
    );
    same_refusal(&off, &tool(&app, PHONE_IP, &[], "conn-me", json!({})).await);
    let listed_tools = tools(&app, PHONE_IP).await;
    assert!(listed(&listed_tools, "conn-me").is_none());
    assert!(listed(&listed_tools, "instance-wake").is_some());

    let s = state(&app).await;
    let (status, body) =
        super::tests::call(&s, Method::POST, "/api/v1/extensions/conn/enable", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(listed(&tools(&app, PHONE_IP).await, "conn-me").is_some());

    let unbound = http(&app, Method::GET, "/api/v1/conn/me", PHONE_IP, &[]).await;
    assert_eq!(unbound.status, StatusCode::OK);
    assert_eq!(unbound.json, fixture["unbound"]);
    let Ok(Reply::Answer(me)) = conn_me::decode(200, &unbound.bytes) else {
        panic!("unbound conn:me decodes: {}", unbound.json);
    };
    assert_eq!(
        me,
        ConnMe {
            name: PHONE.into(),
            profile: None
        }
    );
    assert_eq!(conn_me::to_body(&me), unbound.json);
    let (error, mcp) = tool(&app, PHONE_IP, &[], "conn-me", json!({})).await;
    assert!(!error, "{mcp}");
    assert_eq!(mcp, unbound.json);

    let (status, created) = super::tests::call(
        &s,
        Method::POST,
        "/api/v1/conn/profiles",
        Some(json!({"name": "home"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let bind = app
        .request(Method::PUT, "/api/v1/conn/me/profile")
        .with_ip(PHONE_IP)
        .json(json!({"profile_id": created["data"]["id"]}))
        .await;
    assert_eq!(bind.status(), StatusCode::OK);
    let bound_by_put: Value = bind.json();

    let bound = http(&app, Method::GET, "/api/v1/conn/me", PHONE_IP, &[]).await;
    assert_eq!(bound.status, StatusCode::OK);
    assert_eq!(bound.json, bound_by_put, "PUT answers what GET reads");
    let Ok(Reply::Answer(me)) = conn_me::decode(200, &bound.bytes) else {
        panic!("bound conn:me decodes: {}", bound.json);
    };
    let profile: &BoundProfile = me.profile.as_ref().expect("bound");
    let frozen = &fixture["bound"]["data"]["profile"];
    assert_eq!(
        (profile.id, profile.name.as_str(), profile.settings_version),
        (
            frozen["id"].as_i64().unwrap(),
            frozen["name"].as_str().unwrap(),
            frozen["settings_version"].as_i64().unwrap()
        )
    );
    let mut pinned = bound.json.clone();
    pinned["data"]["profile"]["updated_at"] = frozen["updated_at"].clone();
    assert_eq!(pinned, fixture["bound"]);
    let (error, mcp) = tool(&app, PHONE_IP, &[], "conn-me", json!({})).await;
    assert!(!error, "{mcp}");
    assert_eq!(mcp, bound.json);

    let denied = http(&app, Method::GET, "/api/v1/conn/me", LAPTOP_IP, &[]).await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.json);
    refusal(
        conn_me::decode(403, &denied.bytes),
        &orbit_hub_shared_operations::NODE_ACCESS_REQUIRED,
    );
    refused_at_mcp(
        &denied,
        &mcp_call(&app, LAPTOP_IP, &[], "conn-me", json!({})).await,
    );

    // Any one grant admits a device to its own conn:me over HTTP; /mcp still needs Gateway authority.
    let tablet = http(&app, Method::GET, "/api/v1/conn/me", TABLET_IP, &[]).await;
    assert_eq!(tablet.status, StatusCode::OK, "{}", tablet.json);
    assert_eq!(
        tablet.json,
        json!({"data": {"name": TABLET, "profile": null}})
    );
    refused_at_mcp(
        &denied,
        &mcp_call(&app, TABLET_IP, &[], "conn-me", json!({})).await,
    );

    let stranger = http(&app, Method::GET, "/api/v1/conn/me", STRANGER_IP, &[]).await;
    assert_eq!(stranger.status, StatusCode::FORBIDDEN);
    refusal(
        conn_me::decode(403, &stranger.bytes),
        &orbit_hub_shared_operations::PEER_IDENTITY_UNKNOWN,
    );
}
