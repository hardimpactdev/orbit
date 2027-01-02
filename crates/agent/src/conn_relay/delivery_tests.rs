use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{Json, Router, http::HeaderMap, http::StatusCode, routing::get, routing::post};
use orbit_proto::rpc::{AnnotationDeliver, AnnotationDeliverReply};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::{Access, AnnotationSessions, Relay, Session};
use crate::conn_guest;

const TOKEN: &str = "fake-prompt-secret";

fn delivery() -> AnnotationDeliver {
    AnnotationDeliver {
        instance_id: Some(7),
        environment_id: "env-1".into(),
        thread_id: "t1".into(),
        annotation_id: 17,
        revision: 3,
    }
}

struct ConnServer {
    origin: String,
    posts: Arc<AtomicUsize>,
}

impl ConnServer {
    fn prompt(&self) -> Result<Session, String> {
        conn_guest::relay_session(
            &|args| {
                assert!(args.contains(&"orchestration:operate"));
                assert!(args.iter().all(|arg| !arg.contains(TOKEN)));
                Ok(Zeroizing::new(
                    json!({
                        "sessionId":"0b6f1f0e-3c2a-4b8e-9d4f-2a1b3c4d5e6f", "token":TOKEN
                    })
                    .to_string(),
                ))
            },
            self.origin.clone(),
            Access::Prompt,
        )
    }
}

impl AnnotationSessions for ConnServer {
    async fn annotation_session(&self, id: u64) -> Result<Session, String> {
        assert_eq!(id, 7);
        self.prompt()
    }
}

async fn conn_server(status: StatusCode, body: Value) -> ConnServer {
    let posts = Arc::new(AtomicUsize::new(0));
    let count = posts.clone();
    let environment = |headers: HeaderMap| async move {
        assert!(!headers.contains_key("authorization"));
        Json(json!({"environmentId":"env-1"}))
    };
    let respond = move |headers: HeaderMap, Json(request): Json<Value>| async move {
        let previous = count.fetch_add(1, Ordering::SeqCst);
        assert!(headers["authorization"] == format!("Bearer {TOKEN}"));
        assert_eq!(
            request,
            json!({"environmentId":"env-1","threadId":"t1","annotationId":17,"revision":3})
        );
        let answer = if previous == 0 {
            body
        } else {
            json!({"posted":false})
        };
        (status, Json(answer))
    };
    let router = Router::new()
        .route("/.well-known/conn/environment", get(environment))
        .route("/api/orbit/annotations/deliver", post(respond));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    ConnServer { origin, posts }
}

fn no_host(_: &str) -> Result<Session, String> {
    unreachable!("an Instance delivery never falls back to the host")
}

async fn deliver(status: StatusCode, body: Value) -> Result<AnnotationDeliverReply, String> {
    Relay::new(conn_server(status, body).await, "/srv/workspace")
        .unwrap()
        .annotation_deliver(delivery(), no_host)
        .await
}

#[tokio::test]
async fn annotation_deliver_instance_posts_and_returns_posted() {
    assert!(
        deliver(StatusCode::OK, json!({"posted":true}))
            .await
            .unwrap()
            .posted
    );
}

#[tokio::test]
async fn annotation_deliver_host_conn_server_posts_without_instance_facts() {
    let host = conn_server(StatusCode::OK, json!({"posted":true})).await;
    let relay = Relay::new(Absent, "/srv/workspace").unwrap();
    let call = AnnotationDeliver {
        instance_id: None,
        ..delivery()
    };
    assert!(
        relay
            .annotation_deliver(call, move |environment| {
                assert_eq!(environment, "env-1");
                host.prompt()
            })
            .await
            .unwrap()
            .posted
    );
}

#[tokio::test]
async fn annotation_deliver_repeat_returns_posted_false() {
    let relay = Relay::new(
        conn_server(StatusCode::OK, json!({"posted":true})).await,
        "/srv/workspace",
    )
    .unwrap();
    let send = || relay.annotation_deliver(delivery(), no_host);
    assert!(send().await.unwrap().posted);
    assert!(!send().await.unwrap().posted);
}

#[tokio::test]
async fn annotation_deliver_thread_not_found_is_thread_missing() {
    let error = deliver(StatusCode::NOT_FOUND, json!({"reason":"thread_not_found"}))
        .await
        .unwrap_err();
    assert!(error.starts_with("conn.thread_missing:"));
}

#[tokio::test]
async fn annotation_deliver_annotation_not_found_is_annotation_missing() {
    let error = deliver(
        StatusCode::NOT_FOUND,
        json!({"reason":"annotation_not_found"}),
    )
    .await
    .unwrap_err();
    assert!(error.starts_with("conn.annotation_missing:"));
}

#[tokio::test]
async fn annotation_deliver_environment_mismatch_is_refused_before_calling() {
    let server = conn_server(StatusCode::OK, json!({"posted":true})).await;
    let posts = server.posts.clone();
    let relay = Relay::new(server, "/srv/workspace").unwrap();
    let call = AnnotationDeliver {
        environment_id: "env-2".into(),
        ..delivery()
    };
    let error = relay.annotation_deliver(call, no_host).await.unwrap_err();
    assert!(error.starts_with("conn.environment_mismatch:"));
    assert_eq!(posts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn annotation_deliver_missing_route_is_unavailable() {
    for body in [
        json!({"error":"not found"}),
        json!({"error":{"reason":"thread_not_found"}}),
        json!(["annotation_not_found"]),
    ] {
        let error = deliver(StatusCode::NOT_FOUND, body).await.unwrap_err();
        assert!(error.starts_with("conn.unavailable:"));
    }
}

struct Absent;

impl AnnotationSessions for Absent {
    async fn annotation_session(&self, id: u64) -> Result<Session, String> {
        match id {
            7 => Err(format!("conn.environment_asleep: {TOKEN}")),
            8 => std::future::pending().await,
            _ => unreachable!(),
        }
    }
}

#[tokio::test]
async fn annotation_deliver_asleep_instance_is_unavailable_and_not_woken() {
    let relay = Relay::new(Absent, "/srv/workspace").unwrap();
    let error = relay
        .annotation_deliver(delivery(), no_host)
        .await
        .unwrap_err();
    assert!(error.starts_with("conn.unavailable:"));
    assert!(!error.contains(TOKEN));
}

#[tokio::test(start_paused = true)]
async fn annotation_deliver_timeout_is_unavailable() {
    let relay = Relay::new(Absent, "/srv/workspace").unwrap();
    let call = AnnotationDeliver {
        instance_id: Some(8),
        ..delivery()
    };
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(45),
        relay.annotation_deliver(call, no_host),
    )
    .await
    .expect("reply within Hub's deadline")
    .unwrap_err();
    assert!(error.starts_with("conn.unavailable:"));
}

#[tokio::test]
async fn annotation_deliver_token_never_in_errors() {
    for (status, body, code) in [
        (
            StatusCode::BAD_GATEWAY,
            json!({"reason":"hub_unavailable","message":TOKEN}),
            "conn.unavailable:",
        ),
        (
            StatusCode::CONFLICT,
            json!({"reason":"environment_mismatch","message":TOKEN}),
            "conn.environment_mismatch:",
        ),
        (StatusCode::OK, json!({"posted":TOKEN}), "conn.unavailable:"),
    ] {
        let error = deliver(status, body).await.unwrap_err();
        assert!(error.starts_with(code));
        assert!(!error.contains(TOKEN));
    }
}

/// The shared catalog, with a model carrying both optional fields, one, and none.
fn catalog_wire() -> Value {
    let fixture: Value =
        serde_json::from_str(include_str!("../../../../contracts/ai-router-models.json")).unwrap();
    fixture["list"]["answer"]["catalog"].clone()
}

fn catalog_call(instance_id: Option<u64>) -> orbit_proto::rpc::ModelCatalogDeliver {
    orbit_proto::rpc::ModelCatalogDeliver {
        instance_id,
        environment_id: "env-1".into(),
        catalog: serde_json::from_value(catalog_wire()).unwrap(),
    }
}

#[test]
fn model_family_relay_reads_optional_fields_and_refuses_unknown_ones() {
    let wire = catalog_wire();
    let fields = |id: &str| {
        let row = wire["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .unwrap();
        (
            row.get("effort_levels").is_some(),
            row.get("context_window").is_some(),
        )
    };
    assert_eq!(fields("grok-4.7"), (true, true));
    assert_eq!(fields("gpt-6.3-astra"), (true, false));
    assert_eq!(fields("gemini-helium"), (false, true));
    assert_eq!(fields("gpt-image-1"), (false, false));
    let call = serde_json::to_value(catalog_call(None)).unwrap();
    assert_eq!(call["catalog"], wire);
    let mut unknown = call.clone();
    unknown["catalog"]["models"][0]["thinking_budget"] = json!(1024);
    assert!(serde_json::from_value::<orbit_proto::rpc::ModelCatalogDeliver>(unknown).is_err());
}

async fn catalog_server(status: StatusCode, body: Value) -> ConnServer {
    let posts = Arc::new(AtomicUsize::new(0));
    let count = posts.clone();
    let router = Router::new()
        .route(
            "/.well-known/conn/environment",
            get(|headers: HeaderMap| async move {
                assert!(!headers.contains_key("authorization"));
                Json(json!({"environmentId":"env-1"}))
            }),
        )
        .route(
            "/api/orbit/model-catalog",
            post(
                move |headers: HeaderMap, Json(request): Json<Value>| async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    assert!(headers["authorization"] == format!("Bearer {TOKEN}"));
                    assert_eq!(
                        request,
                        json!({"environmentId":"env-1","revision":7,"catalog":catalog_wire()})
                    );
                    (status, Json(body))
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    ConnServer { origin, posts }
}

#[tokio::test]
async fn host_conn_server_replay_authenticated_endpoint_rejects_stale_and_transient_errors() {
    let relay = Relay::new(Absent, "/srv/workspace").unwrap();
    for status in [
        StatusCode::NOT_FOUND,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::OK,
    ] {
        let body = if status == StatusCode::OK {
            json!({"revision":7,"applied":true})
        } else {
            json!({"error":TOKEN})
        };
        let host = catalog_server(status, body).await;
        let posts = host.posts.clone();
        let reply = relay
            .model_catalog_deliver(catalog_call(None), move |_| host.prompt())
            .await;
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        if status == StatusCode::OK {
            assert_eq!(reply.unwrap().revision, 7);
        } else {
            assert_eq!(reply.unwrap_err(), super::CATALOG_UNAVAILABLE);
        }
    }
}

#[tokio::test]
async fn model_family_relay_scoped_host_and_guest_verify_before_post_and_accept_replay() {
    let host = catalog_server(StatusCode::OK, json!({"revision":7,"applied":true})).await;
    let guest = catalog_server(StatusCode::OK, json!({"revision":7,"applied":false})).await;
    let posts = guest.posts.clone();
    let relay = Relay::new(guest, "/srv/workspace").unwrap();
    let ack = relay
        .model_catalog_deliver(catalog_call(None), move |environment| {
            assert_eq!(environment, "env-1");
            host.prompt()
        })
        .await
        .unwrap();
    assert!(ack.applied);
    let mut wrong = catalog_call(Some(7));
    wrong.environment_id = "foreign".into();
    assert_eq!(
        relay
            .model_catalog_deliver(wrong, no_host)
            .await
            .unwrap_err(),
        super::ENVIRONMENT_MISMATCH
    );
    assert_eq!(posts.load(Ordering::SeqCst), 0);
    let ack = relay
        .model_catalog_deliver(catalog_call(Some(7)), no_host)
        .await
        .unwrap();
    assert!(!ack.applied);
    assert_eq!(ack.revision, 7);
    assert_eq!(posts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn model_family_relay_rejects_stale_denied_and_unsafe_replies_without_echoing_them() {
    for (status, body) in [
        (StatusCode::FORBIDDEN, json!({"error":TOKEN})),
        (StatusCode::NOT_FOUND, json!({"revision":7,"applied":true})),
        (
            StatusCode::CONFLICT,
            json!({"reason":"stale","detail":TOKEN}),
        ),
        (StatusCode::OK, json!({"revision":6,"applied":true})),
        (
            StatusCode::OK,
            json!({"revision":7,"applied":false,"token":TOKEN}),
        ),
        (StatusCode::OK, json!([7, true])),
        (
            StatusCode::OK,
            json!({"revision":7,"applied":TOKEN.repeat(1024)}),
        ),
    ] {
        let server = catalog_server(status, body).await;
        let posts = server.posts.clone();
        let relay = Relay::new(server, "/srv/workspace").unwrap();
        let error = relay
            .model_catalog_deliver(catalog_call(Some(7)), no_host)
            .await
            .unwrap_err();
        assert_eq!(error, super::CATALOG_UNAVAILABLE);
        assert_eq!(posts.load(Ordering::SeqCst), 1);
    }
    let relay = Relay::new(Absent, "/srv/workspace").unwrap();
    assert_eq!(
        relay
            .model_catalog_deliver(catalog_call(Some(7)), no_host)
            .await
            .unwrap_err(),
        super::CATALOG_UNAVAILABLE
    );
}

/// Only a message that went out and got no reply says something about the versions a rollout tests.
#[tokio::test]
async fn a_rollout_message_tells_a_failed_reply_from_one_never_sent() {
    use orbit_proto::conn::{MESSAGE_FAILED, MESSAGE_UNAVAILABLE};
    let http = orbit_http::hardened_client(
        std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(5),
    )
    .build()
    .unwrap();
    let ask = async |status: StatusCode, body: Value| {
        let router = Router::new().route(
            "/api/orbit/message",
            post(
                move |headers: HeaderMap, Json(request): Json<Value>| async move {
                    assert!(headers["authorization"] == format!("Bearer {TOKEN}"));
                    assert_eq!(
                        request,
                        json!({"environmentId":"env-1","driver":"codex","model":"gpt-6.2-sol","router":"http://router.test"})
                    );
                    (status, Json(body))
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let host = ConnServer {
            origin,
            posts: Arc::default(),
        };
        host.prompt()
            .unwrap()
            .message(&http, "env-1", "codex", "gpt-6.2-sol", "http://router.test")
            .await
    };
    ask(StatusCode::OK, json!({"answered":true})).await.unwrap();
    for (status, body, code) in [
        (
            StatusCode::OK,
            json!({"answered":false,"reason":format!("refused Bearer {TOKEN}")}),
            MESSAGE_FAILED,
        ),
        (
            StatusCode::OK,
            json!({"answered":false,"sent":true,"reason":"no reply"}),
            MESSAGE_FAILED,
        ),
        (
            StatusCode::OK,
            json!({"answered":false,"sent":false,"reason":"turned off"}),
            MESSAGE_UNAVAILABLE,
        ),
        (StatusCode::OK, json!({}), MESSAGE_FAILED),
        (StatusCode::INTERNAL_SERVER_ERROR, json!({}), MESSAGE_FAILED),
        (StatusCode::NOT_FOUND, json!({}), MESSAGE_UNAVAILABLE),
        (StatusCode::CONFLICT, json!({}), MESSAGE_UNAVAILABLE),
    ] {
        let error = ask(status, body).await.unwrap_err();
        assert_eq!(error.code(), code, "{status}");
        assert!(!error.message().contains(TOKEN));
    }
    let gone = Session::new(
        "http://127.0.0.1:9".into(),
        zeroize::Zeroizing::new(TOKEN.into()),
    );
    let error = gone
        .message(&http, "env-1", "codex", "gpt-6.2-sol", "http://router.test")
        .await
        .unwrap_err();
    assert_eq!(error.code(), MESSAGE_UNAVAILABLE);
}

fn task_event() -> orbit_proto::rpc::TaskDeliver {
    let event = json!({
        "environmentId": "env-1", "threadId": "t1", "eventKey": "task:41:seq:9:review_finished", "sequence": 9,
        "eventKind": "review_finished", "wake": true,
        "task": {"taskId": 41, "taskKey": "ACME-3", "projectSlug": "acme", "title": "Fix the menu",
            "mode": "manual", "status": "reviewing", "stage": "reviewing", "gate": "review_finished",
            "queuePosition": null, "chainIndex": null, "chainTotal": null, "chainComplete": false,
            "needsAttention": false, "attentionReason": null, "taskInstanceEnvironmentId": null,
            "taskInstanceProjectId": null, "branch": null, "commit": null, "pullRequest": null,
            "nextTaskKey": null, "summary": "ACME-3 was reviewed.",
            "activeAgent": {"environmentId": "env-7", "threadId": "t7", "runId": "run:t7:1", "role": "implementer",
                "title": "Implementer agent · Fix the menu"}, "updatedAt": "2026-01-01T00:00:00.000000001Z"}
    });
    orbit_proto::rpc::TaskDeliver {
        instance_id: Some(7),
        event: serde_json::from_value(event).unwrap(),
    }
}

/// A Conn Server that answers each task event with `status` and `body`, and how many it got.
async fn task_server(status: StatusCode, body: String) -> ConnServer {
    task_endpoint(
        "/api/orbit/tasks/deliver",
        serde_json::to_value(task_event().event).unwrap(),
        status,
        body,
    )
    .await
}

async fn task_endpoint(
    path: &str,
    expected: Value,
    status: StatusCode,
    body: String,
) -> ConnServer {
    let posts = Arc::new(AtomicUsize::new(0));
    let count = posts.clone();
    let verified = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let checked = verified.clone();
    let respond = move |headers: HeaderMap, Json(request): Json<Value>| async move {
        count.fetch_add(1, Ordering::SeqCst);
        assert!(checked.load(Ordering::SeqCst));
        assert!(headers["authorization"] == format!("Bearer {TOKEN}"));
        assert_eq!(request, expected);
        (status, [("content-type", "application/json")], body)
    };
    let router = Router::new()
        .route(
            "/.well-known/conn/environment",
            get(move |headers: HeaderMap| async move {
                assert!(!headers.contains_key("authorization"));
                verified.store(true, Ordering::SeqCst);
                Json(json!({"environmentId":"env-1"}))
            }),
        )
        .route(path, post(respond));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    ConnServer { origin, posts }
}

#[tokio::test]
async fn task_deliver_tells_a_refusal_for_good_from_one_to_try_again() {
    use orbit_proto::rpc::TaskDeliverReply as Reply;
    for (status, body, expected) in [
        (
            200,
            r#"{"posted":false,"synced":true,"attached":true}"#,
            "delivered false true true",
        ),
        // A Conn Server that attaches no subagents never says so.
        (
            200,
            r#"{"posted":true,"synced":true}"#,
            "delivered true true false",
        ),
        (
            200,
            r#"{"posted":false,"synced":false}"#,
            "delivered false false false",
        ),
        (200, r#"{"posted":true}"#, "retryable conn.unavailable"),
        (
            400,
            r#"{"reason":"invalid_event"}"#,
            "permanent conn.invalid_event",
        ),
        (422, "missing field `task`", "permanent conn.invalid_event"),
        (
            404,
            r#"{"reason":"thread_not_found"}"#,
            "permanent conn.thread_missing",
        ),
        // A Conn Server without the route.
        (
            404,
            r#"{"error":"not found"}"#,
            "retryable conn.unavailable",
        ),
        (
            409,
            r#"{"reason":"thread_archived"}"#,
            "permanent conn.thread_archived",
        ),
        (
            409,
            r#"{"reason":"environment_mismatch"}"#,
            "permanent conn.environment_mismatch",
        ),
        (
            401,
            r#"{"reason":"unauthorized"}"#,
            "retryable conn.unavailable",
        ),
        (
            500,
            r#"{"reason":"task_delivery_failed"}"#,
            "retryable conn.unavailable",
        ),
        (502, "fake-prompt-secret", "retryable conn.unavailable"),
    ] {
        let server = task_server(StatusCode::from_u16(status).unwrap(), body.into()).await;
        let posts = server.posts.clone();
        let relay = Relay::new(server, "/srv/workspace").unwrap();
        let reply = relay.task_deliver(task_event(), no_host).await;
        assert!(!format!("{reply:?}").contains(TOKEN));
        let told = match reply {
            Reply::Delivered {
                posted,
                synced,
                attached,
            } => format!("delivered {posted} {synced} {attached}"),
            Reply::Permanent { code, .. } => format!("permanent {code}"),
            Reply::Retryable { code, .. } => format!("retryable {code}"),
        };
        assert_eq!(told, expected, "{status} {body}");
        assert_eq!(posts.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn host_delivery_classifies_discovery_errors_without_exposing_session_output() {
    use orbit_proto::rpc::TaskDeliverReply as Reply;
    let relay = Relay::new(Absent, "/srv/workspace").unwrap();
    for error in [
        "Operation not permitted (os error 1)",
        "EACCES",
        "EPERM",
        "PermissionDenied",
        "Permission denied (os error 13)",
    ] {
        let mut call = task_event();
        call.instance_id = None;
        let reply = relay
            .task_deliver(call, move |_| {
                Err(format!("conn.host_conn_server_missing: {TOKEN} {error}"))
            })
            .await;
        let Reply::Retryable { code, message } = reply else {
            panic!("permission errors must retry")
        };
        assert_eq!(code, "conn.unavailable");
        assert!(message.contains("permission_denied") && message.contains("Full Disk Access"));
        assert!(!message.contains(TOKEN));
    }
    let mut call = task_event();
    call.instance_id = None;
    let reply = relay
        .task_deliver(call, |_| Err(format!("conn.environment_mismatch: {TOKEN}")))
        .await;
    assert!(
        matches!(reply, Reply::Permanent { code, message } if code == "conn.environment_mismatch" && !message.contains(TOKEN))
    );
}

#[tokio::test]
async fn task_deliver_reaches_the_nodes_own_conn_server_and_no_other_environment() {
    use orbit_proto::rpc::TaskDeliverReply as Reply;
    let relay = Relay::new(Absent, "/srv/workspace").unwrap();
    let ok = || task_server(StatusCode::OK, r#"{"posted":true,"synced":true}"#.into());
    let host = ok().await;
    let mut call = task_event();
    call.instance_id = None;
    let reply = relay
        .task_deliver(call, move |environment| {
            assert_eq!(environment, "env-1");
            host.prompt()
        })
        .await;
    let delivered = Reply::Delivered {
        posted: true,
        synced: true,
        attached: false,
    };
    assert_eq!(reply, delivered);

    let server = ok().await;
    let posts = server.posts.clone();
    let mut call = task_event();
    call.event.environment_id = "env-2".into();
    let relay = Relay::new(server, "/srv/workspace").unwrap();
    let reply = relay.task_deliver(call, no_host).await;
    assert!(
        matches!(&reply, Reply::Permanent { code, .. } if code == "conn.environment_mismatch"),
        "{reply:?}"
    );
    assert_eq!(posts.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn task_deliver_to_an_asleep_or_silent_instance_can_be_sent_again() {
    use orbit_proto::rpc::TaskDeliverReply as Reply;
    for instance in [7, 8] {
        let relay = Relay::new(Absent, "/srv/workspace").unwrap();
        let mut call = task_event();
        call.instance_id = Some(instance);
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(45),
            relay.task_deliver(call, no_host),
        )
        .await
        .expect("reply within Hub's deadline");
        assert!(
            matches!(&reply, Reply::Retryable { code, .. } if code == "conn.unavailable"),
            "{reply:?}"
        );
    }
}

mod owner_thread {
    use super::*;
    use orbit_proto::rpc::{TaskOwnerThread, TaskOwnerThreadReply as Reply, TaskTurnModel};

    fn owner() -> TaskOwnerThread {
        TaskOwnerThread {
            instance_id: Some(7),
            environment_id: "env-1".into(),
            request_id: "550e8400-e29b-41d4-a716-446655440000".parse().unwrap(),
            title: "ACME-3: Fix the menu".into(),
            model: TaskTurnModel {
                instance_id: "codex".into(),
                model: "gpt-5.4".into(),
                effort: Some("high".into()),
            },
        }
    }

    async fn server(status: u16, body: String) -> ConnServer {
        task_endpoint("/api/orbit/tasks/owner-thread", json!({
            "environmentId":"env-1", "requestId":"550e8400-e29b-41d4-a716-446655440000",
            "title":"ACME-3: Fix the menu","model":{"instanceId":"codex","model":"gpt-5.4","effort":"high"}
        }), StatusCode::from_u16(status).unwrap(), body).await
    }

    async fn send(status: u16, body: String) -> Reply {
        let server = server(status, body).await;
        let posts = server.posts.clone();
        let reply = Relay::new(server, "/srv/workspace")
            .unwrap()
            .task_owner_thread(owner(), no_host)
            .await;
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        assert!(!format!("{reply:?}").contains(TOKEN));
        reply
    }

    const OWNER_THREAD_ID: &str = "orbit-task-owner:550e8400-e29b-41d4-a716-446655440000";

    #[tokio::test]
    async fn routes_creation_and_replay_only_to_the_verified_environment() {
        let result = |created| json!({"threadId":OWNER_THREAD_ID,"created":created}).to_string();
        assert_eq!(
            send(200, result(true)).await,
            Reply::Created {
                thread_id: OWNER_THREAD_ID.into(),
                created: true
            }
        );
        let host = server(200, result(false)).await;
        let mut call = owner();
        call.instance_id = None;
        let relay = Relay::new(Absent, "/srv/workspace").unwrap();
        let reply = relay
            .task_owner_thread(call, move |environment| {
                assert_eq!(environment, "env-1");
                host.prompt()
            })
            .await;
        assert_eq!(
            reply,
            Reply::Created {
                thread_id: OWNER_THREAD_ID.into(),
                created: false
            }
        );

        let server = server(200, result(true)).await;
        let posts = server.posts.clone();
        let relay = Relay::new(server, "/srv/workspace").unwrap();
        let mut call = owner();
        call.environment_id = "env-2".into();
        let reply = relay.task_owner_thread(call, no_host).await;
        assert!(matches!(reply,Reply::Permanent{code,..} if code == "conn.environment_mismatch"));
        assert_eq!(posts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn classifies_permanent_refusals_with_fixed_agent_text() {
        for (status, reason, expected, expected_message) in [
            (
                400,
                "model_refused",
                "tasks.model_refused",
                "Conn refused the task owner model",
            ),
            (
                400,
                "effort_refused",
                "tasks.effort_refused",
                "Conn refused the task owner effort",
            ),
            (
                400,
                "invalid_request",
                "conn.invalid_request",
                "Conn refused the task owner request",
            ),
            (
                400,
                "other",
                "conn.invalid_request",
                "Conn refused the task owner request",
            ),
            (
                422,
                "model_refused",
                "conn.invalid_request",
                "Conn refused the task owner request",
            ),
            (
                409,
                "environment_mismatch",
                "conn.environment_mismatch",
                "Conn serves another environment",
            ),
            (
                409,
                "thread_archived",
                "conn.thread_archived",
                "The task owner thread is archived",
            ),
        ] {
            for untrusted in [
                format!("Bearer {TOKEN}"),
                "bare-secret-api-key-123456".to_owned(),
                "Unknown model".to_owned(),
            ] {
                let body = json!({"reason":reason,"message":untrusted});
                let reply = send(status, body.to_string()).await;
                assert_eq!(
                    reply,
                    Reply::Permanent {
                        code: expected.into(),
                        message: expected_message.into(),
                    }
                );
            }
        }
        for status in [400, 422] {
            let reply = send(status, format!("bad input {TOKEN}")).await;
            assert_eq!(
                reply,
                Reply::Permanent {
                    code: "conn.invalid_request".into(),
                    message: "Conn refused the task owner request".into(),
                }
            );
        }
    }

    #[tokio::test]
    async fn retries_unavailable_servers_and_malformed_success_without_leaking_bodies() {
        for status in [401, 403, 404, 405, 409, 500, 503] {
            let reply = send(
                status,
                json!({"reason":"model_refused","message":TOKEN}).to_string(),
            )
            .await;
            assert!(matches!(reply, Reply::Retryable{code,..} if code == "conn.unavailable"));
        }
        for body in [
            TOKEN.to_owned(),
            json!({"threadId":" ","created":true}).to_string(),
            json!({"threadId":"t1","created":true}).to_string(),
            json!({"threadId":TOKEN,"created":true}).to_string(),
            json!({"threadId":"orbit-task-owner:550e8400-e29b-41d4-a716-446655440001","created":true}).to_string(),
            json!({"threadId":OWNER_THREAD_ID,"created":1}).to_string(),
            json!({"created":false}).to_string(),
            "x".repeat(65537),
        ] {
            assert!(
                matches!(send(200,body).await,Reply::Retryable{code,..} if code == "conn.unavailable")
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retries_unreachable_and_timed_out_sessions() {
        let relay = Relay::new(Absent, "/srv/workspace").unwrap();
        for id in [7, 8] {
            let mut call = owner();
            call.instance_id = Some(id);
            let reply = relay.task_owner_thread(call, no_host).await;
            assert!(
                matches!(reply,Reply::Retryable{code,message} if code == "conn.unavailable" && !message.contains(TOKEN))
            );
        }
    }
}
