use std::net::SocketAddr;

use conn_engine::{EngineConfig, ProjectConfig, SqliteEngine, fake::FakeProvider};
use conn_provider_claude::{ClaudeConfig, ClaudeProvider};
use conn_support::time::millis_from_iso;

use super::*;

async fn get(addr: SocketAddr, route: &str, bearer: &str) -> Value {
    let head = format!("GET /api/v1/{route} HTTP/1.1\r\nauthorization: Bearer {bearer}");
    let (status, headers, body) = call_full(addr, &head, "").await;
    assert_eq!(status, 200);
    assert!(headers.contains("cache-control: no-store"));
    serde_json::from_str(&body).unwrap()
}

#[tokio::test]
async fn all_snapshots_require_a_station_reader_before_returning_any_details() {
    let (addr, auth) = serve().await;
    let other = token(&auth, &["access:read"]);
    for route in ["status", "activity", "providers"] {
        let head = format!("GET /api/v1/{route} HTTP/1.1");
        for (credentials, expected, mut error) in [
            (
                "".to_owned(),
                401,
                json!({
                    "_tag": "EnvironmentAuthInvalidError", "code": "auth_invalid",
                    "reason": "missing_credential"
                }),
            ),
            (
                "\r\nauthorization: Bearer bogus".into(),
                401,
                json!({
                    "_tag": "EnvironmentAuthInvalidError", "code": "auth_invalid",
                    "reason": "invalid_credential"
                }),
            ),
            (
                format!("\r\nauthorization: Bearer {other}"),
                403,
                json!({
                    "_tag": "EnvironmentScopeRequiredError", "code": "insufficient_scope",
                    "requiredPermission": "orchestration:read", "requiredScope": "orchestration:read"
                }),
            ),
        ] {
            let (status, body) = call(addr, &format!("{head}{credentials}"), "").await;
            assert_eq!(status, expected, "{route}");
            let actual: Value = serde_json::from_str(&body).unwrap();
            let trace = actual["traceId"].as_str().unwrap();
            assert!(trace.len() == 32 && trace.bytes().all(|b| b.is_ascii_hexdigit()));
            error["traceId"] = json!(trace);
            assert!(actual == error, "unexpected response fields on {route}");
        }
    }
}

#[tokio::test]
async fn status_uses_the_process_clock_and_the_running_binary_version() {
    let (started, utc) = crate::serve::process_start();
    assert!(utc.ends_with('Z') && millis_from_iso(utc).is_some());
    let (addr, auth) = serve().await;
    let reader = token(&auth, &["orchestration:read"]);
    let before = started.elapsed().as_secs();
    let first = get(addr, "status", &reader).await;
    let elapsed = first["uptimeSeconds"].as_u64().unwrap();
    assert!((before..=started.elapsed().as_secs()).contains(&elapsed));
    assert_eq!(
        first,
        json!({
            "status": "ok", "version": env!("CARGO_PKG_VERSION"), "environmentId": "env-test",
            "startedAt": utc, "uptimeSeconds": elapsed
        })
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    let next = get(addr, "status", &reader).await;
    assert_eq!(next["startedAt"], first["startedAt"]);
    assert!(next["uptimeSeconds"].as_u64().unwrap() > elapsed);
    let (status, body) = call(addr, "GET /health HTTP/1.1", "").await;
    assert_eq!(status, 200);
    let health: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(health["version"], first["version"]);
    assert!(health.get("environmentId").is_none() && health.get("startedAt").is_none());
}

#[tokio::test]
async fn providers_returns_only_the_public_fields_of_a_cached_entry() {
    let provider = ClaudeProvider::new(
        "claudeAgent".into(),
        ClaudeConfig {
            status_probe: false,
            ..Default::default()
        },
    );
    let deps = crate::methods::Deps {
        providers: vec![Arc::new(provider) as Arc<dyn conn_provider::Provider>].into(),
        ..Default::default()
    };
    let (addr, auth) = serve_with_deps(None, deps).await;
    let reader = token(&auth, &["orchestration:read"]);
    let body = get(addr, "providers", &reader).await;
    assert!(
        body == json!({"providers": [{
            "driver": "claudeAgent", "instanceId": "claudeAgent", "availability": "unknown",
            "installedVersion": null, "authStatus": "unknown"
        }]})
    );
}

#[tokio::test]
async fn missing_engine_is_unavailable_instead_of_idle() {
    let (addr, auth) = serve().await;
    let reader = token(&auth, &["orchestration:read"]);
    let head = format!("GET /api/v1/activity HTTP/1.1\r\nauthorization: Bearer {reader}");
    let (status, body) = call(addr, &head, "").await;
    assert_eq!(status, 503);
    assert!(body.is_empty());
}

#[tokio::test]
async fn activity_counts_a_running_turn_and_its_queue_on_one_thread() {
    let dir = std::env::temp_dir().join(format!("station-{}", conn_support::uuid_v4()));
    std::fs::create_dir(&dir).unwrap();
    let root = dir.to_string_lossy().into_owned();
    let mut config = EngineConfig::new(dir.join("engine.sqlite"));
    config.projects.push(ProjectConfig {
        title: "Test".into(),
        workspace_root: root.clone(),
    });
    config
        .providers
        .push(Arc::new(FakeProvider::new("claudeAgent")));
    let engine = Arc::new(SqliteEngine::start(config).await.unwrap());
    let (addr, auth) = serve_with(Some(engine.clone())).await;
    let reader = token(&auth, &["orchestration:read"]);
    let dispatch = async |command: Value| {
        engine
            .dispatch(conn_contract::from_json(command).unwrap())
            .await
            .unwrap();
    };
    dispatch(json!({
        "type": "thread.create", "commandId": "create", "threadId": "t1",
        "projectId": SqliteEngine::project_id_for(&root), "title": "Private thread",
        "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "branch": null, "worktreePath": null, "createdBy": "user", "creationSource": "web"
    }))
    .await;
    assert_eq!(
        get(addr, "activity", &reader).await,
        json!({
            "activeThreads": 0, "runningTurns": 0, "queuedWork": 0, "activeSessions": 0
        })
    );
    for id in ["hang", "next", "later"] {
        dispatch(json!({
            "type": "message.dispatch", "threadId": "t1", "commandId": id,
            "messageId": id, "text": id, "attachments": [], "createdBy": "user",
            "creationSource": "web", "dispatchMode": {"type": "start_immediately"}
        }))
        .await;
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let snapshot = get(addr, "activity", &reader).await;
            if snapshot["runningTurns"] == 1 {
                assert_eq!(
                    snapshot,
                    json!({
                        "activeThreads": 1, "runningTurns": 1, "queuedWork": 2, "activeSessions": 1
                    })
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    engine.shutdown().await;
    std::fs::remove_dir_all(dir).unwrap();
}
