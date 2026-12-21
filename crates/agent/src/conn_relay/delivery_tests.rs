use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{Json, Router, http::HeaderMap, http::StatusCode, routing::get, routing::post};
use orbit_proto::conn::ReceiptFile;
use orbit_proto::rpc::{AnnotationDeliver, AnnotationDeliverReply};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::{Access, Instances, Relay, Session};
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

struct Station {
    origin: String,
    posts: Arc<AtomicUsize>,
}

impl Station {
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

impl Instances for Station {
    async fn session(&self, id: u64, access: Access) -> Result<Session, String> {
        assert_eq!(id, 7);
        assert!(matches!(access, Access::Prompt));
        self.prompt()
    }

    async fn receipt(&self, _: u64, _: &str) -> ReceiptFile {
        unreachable!()
    }
}

async fn station(status: StatusCode, body: Value) -> Station {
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
        .route("/.well-known/t3/environment", get(environment))
        .route("/api/orbit/annotations/deliver", post(respond));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Station { origin, posts }
}

fn no_host(_: &str) -> Result<Session, String> {
    unreachable!("an Instance delivery never falls back to the host")
}

async fn deliver(status: StatusCode, body: Value) -> Result<AnnotationDeliverReply, String> {
    Relay::new(station(status, body).await, "/srv/workspace")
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
async fn annotation_deliver_host_station_posts_without_instance_facts() {
    let host = station(StatusCode::OK, json!({"posted":true})).await;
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
        station(StatusCode::OK, json!({"posted":true})).await,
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
    let server = station(StatusCode::OK, json!({"posted":true})).await;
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

impl Instances for Absent {
    async fn session(&self, id: u64, _: Access) -> Result<Session, String> {
        match id {
            7 => Err(format!("conn.environment_asleep: {TOKEN}")),
            8 => std::future::pending().await,
            _ => unreachable!(),
        }
    }

    async fn receipt(&self, _: u64, _: &str) -> ReceiptFile {
        unreachable!()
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
