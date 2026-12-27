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
