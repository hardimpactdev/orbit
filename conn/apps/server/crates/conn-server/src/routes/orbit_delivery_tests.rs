//! Exercise the router in memory, with a real engine, attachment store and fake Hub.
use std::sync::Mutex;

use axum::{body::Body, http::Request};
use hyper::service::Service;
use hyper_util::service::TowerToHyperService;

use super::*;
use crate::{
    environment::Environment,
    host::Host,
    orbit_link::{HubAnnotationClient, HubTransport, json_reply},
    services::http_client::HttpResponse,
};

const SUBJECT: &str = "orbit-agent-conn-prompt";
const OPERATE: &str = "orchestration:operate";

#[derive(Clone, Copy)]
enum Download {
    Stored,
    Reassigned,
    Unavailable,
    Removed,
    Completed,
}

impl Download {
    fn respond(self, row: &mut Value) -> HttpResponse {
        match self {
            Self::Reassigned => row["owner"]["thread_id"] = json!("t2"),
            Self::Removed => {
                *row = Value::Null;
                return json_reply((409, json!({"error":{"code":"annotation.removed"}})));
            }
            Self::Unavailable | Self::Completed => {
                if matches!(self, Self::Completed) {
                    row["status"] = json!("done");
                }
                return json_reply((
                    404,
                    json!({"error":{"code":"annotation_asset.unavailable"}}),
                ));
            }
            Self::Stored => {}
        }
        HttpResponse {
            status: 200,
            headers: vec![("content-type".into(), "image/png".into())],
            body: screenshot(),
            truncated: false,
        }
    }
}

struct Rig {
    state: AppState,
    body: Value,
    row: Arc<Mutex<Value>>,
    download: Arc<Mutex<Download>>,
    dir: TempDir,
}

fn screenshot() -> Vec<u8> {
    // A one-pixel PNG with a private ancillary chunk padded to the Hub limit.
    let mut png =
        conn_support::base64::decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAH//r25wQWQ=")
            .unwrap();
    let end =
        conn_support::base64::decode("JgjHWgAAAAxJREFUeJxjYGBgAAAABAAB9hc4VQAAAABJRU5ErkJggg==")
            .unwrap();
    png.resize(8 * 1024 * 1024 - end.len(), 0xa5);
    png.extend(end);
    png
}

impl Rig {
    async fn new() -> Self {
        Self::open(TempDir::new(), true).await
    }

    async fn open(dir: TempDir, create: bool) -> Self {
        let root = dir.0.join("project");
        std::fs::create_dir_all(&root).unwrap();
        let mut env = Environment::load(&dir.0, None, root.clone(), Default::default()).unwrap();
        env.set_orbit_instance_file(dir.0.join("instance"));
        let env = Arc::new(env);
        let files = Arc::new(conn_files::Files::open(&dir.0).unwrap());
        let host = Host::new(
            env.clone(),
            Some(files.clone()),
            Default::default(),
            crate::methods::terminal::manager(Some(&env)),
        );
        let mut config = EngineConfig::new(dir.0.join("engine.sqlite"));
        config.host = Some(Arc::new(host));
        let root = root.to_string_lossy().into_owned();
        config.projects = vec![ProjectConfig {
            title: "Test".into(),
            workspace_root: root.clone(),
        }];
        config.providers = vec![Arc::new(conn_engine::fake::FakeProvider::new(
            "claudeAgent",
        ))];
        let engine = Arc::new(SqliteEngine::open(config).unwrap());
        if create {
            engine
                .dispatch(
                    from_json(json!({
                        "type":"thread.create","commandId":"create","threadId":"t1",
                        "projectId":SqliteEngine::project_id_for(&root),"title":"Test",
                        "modelSelection":{"instanceId":"claudeAgent","model":"claude-haiku-4-5"},
                        "runtimeMode":"full-access","interactionMode":"default",
                        "branch":null,"worktreePath":null,"createdBy":"user","creationSource":"web"
                    }))
                    .unwrap(),
                )
                .await
                .unwrap();
        }
        let environment = env.environment_id();
        let body =
            json!({"environmentId":environment,"threadId":"t1","annotationId":42,"revision":3});
        let row = Arc::new(Mutex::new(json!({
            "id":42,"number":7,"revision":3,"status":"open","comment":"Fix the menu",
            "owner":{"environment_id":environment,"thread_id":"t1"},
            "capture":{"details":{"url":"https://example.test/menu"}},"screenshot_state":"none"
        })));
        let hub = row.clone();
        let download = Arc::new(Mutex::new(Download::Stored));
        let response = download.clone();
        let query = format!("environment_id={environment}&thread_id=t1");
        let transport: HubTransport = Arc::new(move |request| {
            assert_eq!(request.method, "GET");
            let reply = if request.path == format!("/api/v1/annotations/42/screenshot?{query}") {
                Ok(response.lock().unwrap().respond(&mut hub.lock().unwrap()))
            } else {
                assert_eq!(request.path, format!("/api/v1/annotations?{query}"));
                let row = hub.lock().unwrap();
                if row.is_null() {
                    Ok(json_reply((200, json!({"data":[]}))))
                } else if *row == "offline" {
                    Err("offline".into())
                } else {
                    Ok(json_reply((200, json!({"data":[{"id":17},*row]}))))
                }
            };
            Box::pin(async move { reply })
        });
        let mut state = AppState {
            table: Arc::new(MethodTable::new()),
            auth: auth::AuthStore::in_memory(),
            descriptor: env.subscribe_descriptor(),
            engine: Some(engine),
            deps: Default::default(),
        };
        state.deps.environment = Some(env);
        state.deps.files = Some(files);
        state.deps.features.annotation_delivery = Some(HubAnnotationClient::new(transport));
        Self {
            state,
            body,
            row,
            download,
            dir,
        }
    }

    async fn send_user_message(&self, id: &str, text: &str) {
        self.engine().dispatch(from_json(json!({
            "type":"message.dispatch","commandId":id,"threadId":"t1","messageId":id,"text":text,
            "attachments":[],"dispatchMode":{"type":"queue_after_active"},"createdBy":"user","creationSource":"web"
        })).unwrap()).await.unwrap();
    }

    async fn request(&self, subject: &str, scope: &str) -> (u16, Value) {
        self.post_body("/api/orbit/annotations/deliver", subject, scope, &self.body)
            .await
    }

    async fn post_body(
        &self,
        path: &str,
        subject: &str,
        scope: &str,
        body: &Value,
    ) -> (u16, Value) {
        let session = self
            .state
            .auth
            .issue_session(auth::SessionRequest {
                scopes: vec![scope.into()],
                label: None,
                subject: Some(subject.to_owned()),
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .unwrap();
        let mut request = Request::post(path);
        if !subject.is_empty() {
            request = request.header("authorization", format!("Bearer {}", session.token));
        }
        let request = request
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let router = crate::routes::router().with_state(self.state.clone());
        let response = TowerToHyperService::new(router)
            .call(request)
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("synthetic-private-value"));
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn post(&self) -> (u16, Value) {
        self.request(SUBJECT, OPERATE).await
    }

    fn engine(&self) -> &dyn Engine {
        self.state.engine.as_deref().unwrap()
    }

    async fn projection(&self) -> Value {
        self.engine()
            .thread_snapshot("t1".into())
            .await
            .unwrap()
            .unwrap()["projection"]
            .take()
    }

    async fn messages(&self) -> Vec<Value> {
        self.projection().await["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user")
            .cloned()
            .collect()
    }
}

fn posted(value: bool) -> (u16, Value) {
    (200, json!({"posted":value}))
}

#[tokio::test]
async fn deliver_route_posts_one_message_with_comment_and_claim_line() {
    let rig = Rig::new().await;
    assert_eq!(rig.post().await, posted(true));
    let messages = rig.messages().await;
    assert_eq!(messages.len(), 1);
    let message = &messages[0];
    assert_eq!(message["createdBy"], "user");
    let text = message["text"].as_str().unwrap();
    for field in [
        "#7",
        "id 42",
        "open",
        "Fix the menu",
        "https://example.test/menu",
    ] {
        assert!(text.contains(field), "{text}");
    }
    assert_eq!(
        text.lines().last(),
        Some("Claim it with annotations_claim and finish with annotations_complete.")
    );
}

#[tokio::test]
async fn deliver_route_attaches_a_real_8_mib_screenshot() {
    let rig = Rig::new().await;
    rig.row.lock().unwrap()["screenshot_state"] = json!("stored");
    assert_eq!(rig.post().await, posted(true));
    let image = &rig.messages().await[0]["attachments"][0];
    assert_eq!(image["type"], "image");
    assert_eq!(image["mimeType"], "image/png");
    assert_eq!(image["sizeBytes"], 8 * 1024 * 1024);
    let files = rig.state.deps.files.as_ref().unwrap();
    let file = files
        .attachments
        .resolve(image["id"].as_str().unwrap())
        .unwrap();
    assert!(std::fs::read(file.path).unwrap() == screenshot());
    assert_eq!(
        std::fs::read_dir(files.attachments.dir()).unwrap().count(),
        1
    );
}

#[tokio::test]
async fn deliver_route_missing_screenshot_adds_the_note() {
    let rig = Rig::new().await;
    rig.row.lock().unwrap()["screenshot_state"] = json!("missing");
    assert_eq!(rig.post().await, posted(true));
    let message = &rig.messages().await[0];
    assert_eq!(message["attachments"], json!([]));
    assert!(
        message["text"]
            .as_str()
            .unwrap()
            .contains("\nThe screenshot could not be uploaded.\n")
    );
}

#[tokio::test]
async fn deliver_route_repeat_answers_posted_false() {
    let mut rig = Rig::new().await;
    assert_eq!(rig.post().await, posted(true));
    assert_eq!(rig.post().await, posted(false));
    assert_eq!(rig.messages().await.len(), 1);
    rig.body["revision"] = json!(4);
    rig.row.lock().unwrap()["revision"] = json!(4);
    assert_eq!(rig.post().await, posted(true));
    assert_eq!(rig.messages().await.len(), 2);
}

#[tokio::test]
async fn deliver_route_concurrent_calls_post_once() {
    let rig = Rig::new().await;
    let (a, b) = tokio::join!(rig.post(), rig.post());
    assert!(
        (a == posted(true) && b == posted(false)) || (a == posted(false) && b == posted(true)),
        "{a:?} {b:?}"
    );
    assert_eq!(rig.messages().await.len(), 1);
}

#[tokio::test]
async fn deliver_route_dedupe_survives_restart() {
    let rig = Rig::new().await;
    assert_eq!(rig.post().await, posted(true));
    drop(rig.state);
    let restarted = Rig::open(rig.dir, false).await;
    *restarted.row.lock().unwrap() = json!("offline");
    assert_eq!(restarted.post().await, posted(false));
    assert_eq!(restarted.messages().await.len(), 1);
}

#[tokio::test]
async fn deliver_route_busy_thread_queues_after_active() {
    let rig = Rig::new().await;
    rig.send_user_message("active", "hang").await;
    assert_eq!(rig.post().await, posted(true));
    let projection = rig.projection().await;
    let runs = projection["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1]["status"], "queued");
}

#[tokio::test]
async fn deliver_route_done_annotation_is_not_posted() {
    let rig = Rig::new().await;
    rig.row.lock().unwrap()["status"] = json!("done");
    assert_eq!(rig.post().await, posted(false));
    assert!(rig.messages().await.is_empty());
}

#[tokio::test]
async fn deliver_route_stale_owner_is_annotation_not_found() {
    let rig = Rig::new().await;
    rig.row.lock().unwrap()["owner"]["thread_id"] = json!("t2");
    assert_eq!(
        rig.post().await,
        (404, json!({"reason":"annotation_not_found"}))
    );
    rig.row.lock().unwrap()["id"] = json!(99);
    assert_eq!(
        rig.post().await,
        (404, json!({"reason":"annotation_not_found"}))
    );
    assert!(rig.messages().await.is_empty());
}

#[tokio::test]
async fn deliver_route_missing_thread_is_thread_not_found() {
    let mut rig = Rig::new().await;
    rig.body["threadId"] = json!("no-thread");
    assert_eq!(
        rig.post().await,
        (404, json!({"reason":"thread_not_found"}))
    );
    rig.engine()
        .dispatch(
            from_json(json!({"type":"thread.delete","commandId":"delete","threadId":"t1"}))
                .unwrap(),
        )
        .await
        .unwrap();
    rig.body["threadId"] = json!("t1");
    assert_eq!(
        rig.post().await,
        (404, json!({"reason":"thread_not_found"}))
    );
}

#[tokio::test]
async fn deliver_route_other_environment_is_mismatch() {
    let mut rig = Rig::new().await;
    rig.body["environmentId"] = json!("elsewhere");
    assert_eq!(
        rig.post().await,
        (409, json!({"reason":"environment_mismatch"}))
    );
    assert!(rig.messages().await.is_empty());
}

#[tokio::test]
async fn deliver_route_hub_down_is_hub_unavailable() {
    let rig = Rig::new().await;
    *rig.row.lock().unwrap() = json!("offline");
    assert_eq!(rig.post().await, (502, json!({"reason":"hub_unavailable"})));
    assert!(rig.messages().await.is_empty());
}

#[tokio::test]
async fn deliver_route_host_station_without_instance_facts_posts() {
    let rig = Rig::new().await;
    assert!(rig.state.descriptor.borrow()["orbitInstance"].is_null());
    rig.row.lock().unwrap()["capture"] = json!({"app_bundle_id":"org.example.App"});
    assert_eq!(rig.post().await, posted(true));
    assert!(
        rig.messages().await[0]["text"]
            .as_str()
            .unwrap()
            .contains("org.example.App")
    );
}

#[tokio::test]
async fn deliver_route_local_annotations_unchanged() {
    use crate::services::{
        annotations::{Annotations, EngineProjects},
        clock::SystemClock,
    };
    let mut rig = Rig::new().await;
    let app = crate::laravel_app::AppHandle::boot_with_options(&rig.dir.0, None, None)
        .await
        .unwrap();
    let projects = EngineProjects::new(rig.state.engine.clone().unwrap());
    let annotations = Annotations::new(app, &rig.dir.0, Arc::new(SystemClock), Arc::new(projects));
    let project = SqliteEngine::project_id_for(&rig.dir.0.join("project").to_string_lossy());
    annotations
        .create(
            &project,
            from_json(json!({"id":"42","comment":"Local only","url":"https://example.test"}))
                .unwrap(),
        )
        .await
        .unwrap();
    let before = annotations.list(&project).await.unwrap();
    rig.state.deps.features.annotations = Some(annotations.clone());
    rig.row.lock().unwrap()["screenshot_state"] = json!("stored");
    assert_eq!(rig.post().await, posted(true));
    assert_eq!(annotations.list(&project).await.unwrap(), before);
    assert!(
        !rig.messages().await[0]["text"]
            .as_str()
            .unwrap()
            .contains("Local only")
    );
}

#[tokio::test]
async fn deliver_route_requires_orbit_prompt_subject_and_operate_scope() {
    let rig = Rig::new().await;
    assert_eq!(rig.request("ordinary", OPERATE).await.0, 403);
    assert_eq!(rig.request(SUBJECT, "orchestration:read").await.0, 403);
    assert!(rig.messages().await.is_empty());
}

#[tokio::test]
async fn deliver_route_reassignment_during_download_does_not_post() {
    let rig = Rig::new().await;
    rig.row.lock().unwrap()["screenshot_state"] = json!("stored");
    *rig.download.lock().unwrap() = Download::Reassigned;
    assert_eq!(
        rig.post().await,
        (404, json!({"reason":"annotation_not_found"}))
    );
    assert!(rig.messages().await.is_empty());
    let files = rig.state.deps.files.as_ref().unwrap();
    assert_eq!(
        std::fs::read_dir(files.attachments.dir()).unwrap().count(),
        0
    );
}

#[tokio::test]
async fn deliver_route_instance_posts_by_owner() {
    let dir = TempDir::new();
    std::fs::write(
        dir.0.join("instance"),
        "ORBIT_PROJECT_ID=7\nORBIT_INSTANCE_ID=41\n",
    )
    .unwrap();
    let rig = Rig::open(dir, true).await;
    assert_eq!(
        rig.state.descriptor.borrow()["orbitInstance"]["projectId"],
        7
    );
    assert_eq!(rig.post().await, posted(true));
    assert_eq!(rig.messages().await.len(), 1);
}

#[tokio::test]
async fn deliver_route_screenshot_404_for_visible_annotation_is_retryable() {
    let rig = Rig::new().await;
    rig.row.lock().unwrap()["screenshot_state"] = json!("stored");
    *rig.download.lock().unwrap() = Download::Unavailable;
    assert_eq!(rig.post().await, (502, json!({"reason":"hub_unavailable"})));
    assert!(rig.messages().await.is_empty());
    *rig.download.lock().unwrap() = Download::Stored;
    assert_eq!(rig.post().await, posted(true));
}

#[tokio::test]
async fn deliver_route_screenshot_409_after_removal_is_annotation_not_found() {
    let rig = Rig::new().await;
    rig.row.lock().unwrap()["screenshot_state"] = json!("stored");
    *rig.download.lock().unwrap() = Download::Removed;
    assert_eq!(
        rig.post().await,
        (404, json!({"reason":"annotation_not_found"}))
    );
    assert!(rig.messages().await.is_empty());
}

#[tokio::test]
async fn deliver_route_completion_during_failed_download_is_not_posted() {
    let rig = Rig::new().await;
    rig.row.lock().unwrap()["screenshot_state"] = json!("stored");
    *rig.download.lock().unwrap() = Download::Completed;
    assert_eq!(rig.post().await, posted(false));
    assert!(rig.messages().await.is_empty());
}

#[tokio::test]
async fn deliver_route_leaves_stopped_user_work_held() {
    let rig = Rig::new().await;
    rig.send_user_message("active", "hang").await;
    rig.send_user_message("later", "Wait for my review").await;
    rig.engine()
        .dispatch(
            from_json(json!({
                "type":"thread.stop", "commandId":"stop", "threadId":"t1"
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let before = rig.projection().await;
    assert_eq!(before["runs"][1]["queueHeld"], true);
    assert_eq!(rig.post().await, posted(true));
    let after = rig.projection().await;
    let held = &after["runs"][1];
    assert_eq!(held["id"], before["runs"][1]["id"]);
    assert_eq!(held["status"], "queued");
    assert_eq!(held["queueHeld"], true);
}

const CATALOG: &str = "/api/orbit/model-catalog";

impl Rig {
    async fn catalog_rig() -> Self {
        let mut rig = Self::new().await;
        rig.state.deps.model_manifest = crate::model_manifest::live();
        let live = rig.state.deps.model_manifest.clone();
        assert!(crate::model_manifest::restore(&rig.dir.0, live.clone()).await);
        let provider = conn_provider_claude::ClaudeProvider::new(
            "claudeAgent".into(),
            conn_provider_claude::ClaudeConfig {
                model_manifest: live,
                status_probe: false,
                ..Default::default()
            },
        );
        rig.state.deps.providers =
            vec![Arc::new(provider) as Arc<dyn conn_provider::Provider>].into();
        rig
    }

    fn catalog_body(&self, case: &str) -> Value {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../../../../contracts/ai-router-models.json"
        ))
        .unwrap();
        let catalog = &fixture[case]["answer"]["catalog"];
        json!({"environmentId": self.body["environmentId"], "revision":catalog["revision"],"catalog":catalog})
    }

    async fn catalog_post(&self, body: &Value) -> (u16, Value) {
        self.post_body(CATALOG, SUBJECT, OPERATE, body).await
    }
}

#[tokio::test]
async fn model_family_authenticated_delivery_refreshes_stream_and_restores_revision() {
    let rig = Rig::catalog_rig().await;
    let path = rig.dir.0.join(crate::model_manifest::FILE_NAME);
    let initial = std::fs::read(&path).unwrap();
    let mut table = MethodTable::new();
    crate::methods::server::register(&mut table, &rig.state.deps);
    let crate::table::Handler::Stream(stream) = table.get("subscribeServerConfig").unwrap() else {
        panic!("stream")
    };
    let mut stream = stream(Default::default(), json!({})).await.unwrap();
    let snapshot = stream.recv().await.unwrap().unwrap();
    let models = &snapshot["config"]["providers"][0]["models"];
    assert!(
        models
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["capabilities"]["family"]["key"] == "sonnet")
    );
    let body = rig.catalog_body("list");
    let changes = rig.state.deps.provider_status.subscribe();
    for (subject, scope, status) in [
        ("", OPERATE, 401),
        ("orbit-agent-conn-observe", OPERATE, 403),
        (SUBJECT, "orchestration:read", 403),
    ] {
        assert_eq!(
            rig.post_body(CATALOG, subject, scope, &body).await.0,
            status
        );
    }
    let mut foreign = body.clone();
    foreign["environmentId"] = json!("foreign");
    assert_eq!(rig.catalog_post(&foreign).await.0, 409);
    for (pointer, value) in [
        ("/catalog/models/0/id", json!("")),
        (
            "/catalog/families/0/effective",
            json!("synthetic-private-value"),
        ),
        ("/revision", json!(6)),
        ("/catalog/models/0/legacy", json!(true)),
        ("/catalog/models/0/provider", json!("codex")),
        ("/catalog/models/0/effort_levels/1", json!("low")),
        (
            "/catalog/models/0/effort_levels/0",
            json!("Bearer synthetic"),
        ),
        ("/catalog/models/0/context_window", json!(0)),
    ] {
        let mut invalid = body.clone();
        *invalid.pointer_mut(pointer).unwrap() = value;
        assert_eq!(rig.catalog_post(&invalid).await.0, 400, "{pointer}");
    }
    let mut extra = body.clone();
    extra["catalog"]["credentials"] = json!("synthetic-private-value");
    assert_eq!(rig.catalog_post(&extra).await.0, 400);
    assert!(!changes.has_changed().unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), initial);
    assert_eq!(
        rig.catalog_post(&body).await,
        (200, json!({"revision":7,"applied":true}))
    );
    let event = tokio::time::timeout(Duration::from_secs(3), stream.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(event["type"], "providerStatuses");
    let models = event["payload"]["providers"][0]["models"]
        .as_array()
        .unwrap();
    assert!(
        models
            .iter()
            .all(|m| m["capabilities"]["family"]["key"] != "sonnet")
    );
    assert!(
        models
            .iter()
            .any(|m| m["capabilities"]["family"]["key"] == "opus")
    );
    let saved = std::fs::read(&path).unwrap();
    let cached: Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(
        cached["manifest"],
        serde_json::from_slice::<Value>(&initial).unwrap()["manifest"]
    );
    assert_eq!(cached["catalog"], body["catalog"]);
    assert_eq!(cached["revision"], 7);
    let mut restarted = Rig::new().await;
    restarted.state.deps.environment = rig.state.deps.environment.clone();
    restarted.state.descriptor = rig.state.descriptor.clone();
    restarted.state.deps.model_manifest = crate::model_manifest::live();
    assert!(
        crate::model_manifest::restore(&rig.dir.0, restarted.state.deps.model_manifest.clone())
            .await
    );
    let changes = restarted.state.deps.provider_status.subscribe();
    assert_eq!(
        restarted.catalog_post(&body).await,
        (200, json!({"revision":7,"applied":false}))
    );
    let mut conflict = body.clone();
    conflict["catalog"]["models"][0]["display_name"] = json!("Conflict");
    assert_eq!(restarted.catalog_post(&conflict).await.0, 409);
    let mut stale = body;
    stale["revision"] = json!(6);
    stale["catalog"]["revision"] = json!(6);
    assert_eq!(restarted.catalog_post(&stale).await.0, 409);
    assert!(!changes.has_changed().unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), saved);
}

#[tokio::test]
async fn model_family_concurrent_updates_and_failed_write_keep_one_snapshot() {
    let rig = Rig::catalog_rig().await;
    let pin = rig.catalog_body("pin");
    let missing = rig.catalog_body("unavailable");
    let (a, b) = tokio::join!(rig.catalog_post(&pin), rig.catalog_post(&missing));
    assert!(matches!(a.0, 200 | 409));
    assert_eq!(b, (200, json!({"revision":13,"applied":true})));
    let path = rig.dir.0.join(crate::model_manifest::FILE_NAME);
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["catalog"], missing["catalog"]);
    let changes = rig.state.deps.provider_status.subscribe();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_eq!(rig.catalog_post(&rig.catalog_body("clear")).await.0, 500);
    assert!(!changes.has_changed().unwrap());
    assert_eq!(
        rig.catalog_post(&missing).await,
        (200, json!({"revision":13,"applied":false}))
    );
}
