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
        Self::open_with_provider(
            dir,
            create,
            Arc::new(conn_engine::fake::FakeProvider::new("claudeAgent")),
        )
        .await
    }

    async fn open_with_provider(
        dir: TempDir,
        create: bool,
        provider: Arc<conn_engine::fake::FakeProvider>,
    ) -> Self {
        Self::open_with_providers(dir, create, vec![provider]).await
    }

    async fn open_with_providers(
        dir: TempDir,
        create: bool,
        providers: Vec<Arc<dyn conn_provider::Provider>>,
    ) -> Self {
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
        let providers = conn_provider::ProviderSet::from(providers);
        config.provider_set = Some(providers.clone());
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
        state.deps.providers = providers;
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
        self.post_token(path, (!subject.is_empty()).then_some(&session.token), body)
            .await
    }

    async fn post_token(&self, path: &str, token: Option<&str>, body: &Value) -> (u16, Value) {
        let mut request = Request::post(path);
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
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
        if path == owner_thread::PATH {
            assert_eq!(response.headers()["cache-control"], "no-store");
        }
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
async fn deliver_route_host_conn_server_without_instance_facts_posts() {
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
        rig.state.deps.model_manifest = Default::default();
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
    let mut table = MethodTable::new();
    crate::methods::server::register(&mut table, &rig.state.deps);
    let crate::table::Handler::Stream(stream) = table.get("subscribeServerConfig").unwrap() else {
        panic!("stream")
    };
    let mut stream = stream(Default::default(), json!({})).await.unwrap();
    let snapshot = stream.recv().await.unwrap().unwrap();
    assert_eq!(snapshot["config"]["providers"][0]["models"], json!([]));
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
    assert!(!path.exists());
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
    assert_eq!(cached["catalog"], body["catalog"]);
    assert_eq!(cached["revision"], 7);
    let mut restarted = Rig::new().await;
    restarted.state.deps.environment = rig.state.deps.environment.clone();
    restarted.state.descriptor = rig.state.descriptor.clone();
    restarted.state.deps.model_manifest = Default::default();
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

/// `POST /api/orbit/tasks/deliver` on the same rig.
mod tasks {
    use super::*;

    impl Rig {
        fn event(&self, key: &str, kind: &str, wake: bool) -> Value {
            json!({
                "environmentId": self.body["environmentId"], "threadId": "t1",
                "eventKey": key, "eventKind": kind, "wake": wake, "sequence": 1,
                "task": {
                    "taskId": 987_654, "taskKey": "ACME-3", "projectSlug": "acme",
                    "title": "Fix the menu", "mode": "manual", "status": "reviewing",
                    "stage": "reviewing", "gate": "review_finished", "chainIndex": 1,
                    "chainTotal": 2, "chainComplete": false, "needsAttention": false,
                    "taskInstanceEnvironmentId": "env-task",
                    "taskInstanceProjectId": "project:697001a97dde0d09",
                    "pullRequest": {"number": 7, "url": "https://github.com/acme/app/pull/7", "head": "abc123"},
                    "nextTaskKey": "ACME-4", "summary": "The review approved it.",
                    "updatedAt": "2026-01-01T00:00:00Z"
                }
            })
        }

        fn merged(&self, key: &str, wake: bool) -> Value {
            let mut event = self.event(key, "merged", wake);
            event["task"]["chainComplete"] = json!(true);
            event["task"]["gate"] = Value::Null;
            event
        }

        async fn on_thread(&self, kind: &str, id: &str, extra: Value) {
            let mut command = json!({"type": kind, "commandId": id, "threadId": "t1"});
            let fields = extra.as_object().unwrap().clone();
            command.as_object_mut().unwrap().extend(fields);
            let command = from_json(command).unwrap();
            self.engine().dispatch(command).await.unwrap();
        }

        async fn deliver(&self, event: &Value) -> (u16, Value) {
            self.post_body("/api/orbit/tasks/deliver", SUBJECT, OPERATE, event)
                .await
        }

        async fn shell_tasks(&self) -> Value {
            let mut shell = self
                .engine()
                .subscribe_shell(from_json(json!({})).unwrap())
                .await
                .unwrap();
            let snapshot = conn_contract::to_json(&shell.recv().await.unwrap().unwrap());
            snapshot["snapshot"]["threads"][0]["orbitTasks"].clone()
        }

        async fn settled(&self) -> bool {
            self.projection().await["thread"]["settledOverride"] == "settled"
        }

        async fn wait_kept(&self, key: &str) {
            let completion = conn_engine::OrbitCompletion {
                thread_id: "t1".into(),
                task_id: 987_654,
                event_key: key.into(),
            };
            for _ in 0..200 {
                if self
                    .engine()
                    .orbit_settle_target(&completion)
                    .await
                    .unwrap()
                    .is_none()
                {
                    assert!(!self.settled().await);
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("completion {key} did not end as kept");
        }

        async fn wait_settled(&self) {
            for _ in 0..200 {
                if self.settled().await {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("the thread did not settle: {}", self.projection().await);
        }

        fn with_mcp(mut self) -> Self {
            self.state.deps.engine = self.state.engine.clone();
            self.state.deps.mcp =
                crate::routes::mcp::service(&self.state.deps, "127.0.0.1:4711".parse().unwrap());
            assert!(self.state.deps.mcp.is_some());
            self
        }
    }

    fn sequenced(mut event: Value, sequence: u64) -> Value {
        event["sequence"] = json!(sequence);
        event
    }

    const DROPPED: &str = r#"{"posted":false,"synced":false}"#;

    fn answer(posted: bool) -> (u16, Value) {
        (200, json!({"posted": posted, "synced": true}))
    }

    #[tokio::test]
    async fn a_wake_posts_once_and_names_the_task_by_key() {
        let rig = Rig::new().await;
        let event = rig.event("gate:1", "gate_reached", true);
        assert_eq!(rig.deliver(&event).await, answer(true));
        assert_eq!(rig.deliver(&event).await, answer(false));
        let messages = rig.messages().await;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["createdBy"], "user");
        let text = messages[0]["text"].as_str().unwrap();
        for part in [
            "ACME-3",
            "gate_reached",
            "The review approved it.",
            "https://github.com/acme/app/pull/7",
            "env-task",
            "project:697001a97dde0d09",
            "ACME-4",
            "task:step",
            "task:park",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(!text.contains("987654"), "{text}");

        let stalled = rig.event("stall:1", "turn_stalled", true);
        assert_eq!(rig.deliver(&stalled).await, answer(true));
        let text = rig.messages().await[1]["text"].to_string();
        assert!(text.contains("conn_thread_read"), "{text}");
    }

    #[tokio::test]
    async fn the_shell_follows_the_task_and_keeps_it_over_a_restart() {
        let rig = Rig::new().await;
        let mut shell = rig
            .engine()
            .subscribe_shell(from_json(json!({})).unwrap())
            .await
            .unwrap();
        shell.recv().await.unwrap().unwrap();
        let before = rig.projection().await["thread"]["updatedAt"].clone();
        let mut event = rig.event("s:1", "state_changed", false);
        event["task"]["needsAttention"] = json!(true);
        event["task"]["attentionReason"] = json!("check_failed");
        event["task"]["pullRequest"] = Value::Null;
        assert_eq!(rig.deliver(&event).await, answer(false));
        let live = tokio::time::timeout(Duration::from_secs(5), shell.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let expected = json!([{
            "taskId": 987_654, "taskKey": "ACME-3", "projectSlug": "acme", "title": "Fix the menu",
            "stage": "reviewing", "gate": "review_finished", "chainIndex": 1, "chainTotal": 2,
            "needsAttention": true, "attentionReason": "check_failed",
            "updatedAt": "2026-01-01T00:00:00Z"
        }]);
        assert_eq!(
            conn_contract::to_json(&live)["thread"]["orbitTasks"],
            expected
        );
        assert!(rig.messages().await.is_empty());
        assert_eq!(rig.projection().await["thread"]["updatedAt"], before);

        drop((shell, rig.state));
        let rig = Rig::open(rig.dir, false).await;
        assert_eq!(rig.shell_tasks().await, expected);
        for (n, kind) in ["owner_unbound", "merged", "cancelled"]
            .into_iter()
            .enumerate()
        {
            let sequence = 10 * (n as u64 + 1);
            rig.deliver(&sequenced(event.clone(), sequence)).await;
            assert_eq!(rig.shell_tasks().await, expected, "{kind}");
            let removed = sequenced(rig.event(kind, kind, false), sequence + 1);
            assert_eq!(rig.deliver(&removed).await, answer(false));
            assert!(rig.shell_tasks().await.is_null(), "{kind}");
            // An older delivery that comes late brings nothing back and wakes nobody.
            let mut late = sequenced(rig.event("late", "gate_reached", true), sequence);
            late["task"]["updatedAt"] = json!("2030-01-01T00:00:00Z");
            let dropped = serde_json::from_str(DROPPED).unwrap();
            assert_eq!(rig.deliver(&late).await, (200, dropped));
            assert!(rig.shell_tasks().await.is_null(), "{kind}");
        }
        assert!(rig.messages().await.is_empty());
        assert!(!rig.settled().await, "the chain is not complete");
    }

    /// Both events removed the task, and the older one comes last.
    #[tokio::test]
    async fn a_late_merge_after_the_owner_was_unbound_wakes_nobody() {
        let rig = Rig::new().await.with_mcp();
        let mut unbound = sequenced(rig.event("u:1", "owner_unbound", false), 2);
        unbound["task"]["pullRequest"] = Value::Null;
        assert_eq!(rig.deliver(&unbound).await, answer(false));
        let dropped = (200, serde_json::from_str(DROPPED).unwrap());
        assert_eq!(rig.deliver(&rig.merged("m:1", true)).await, dropped);
        assert!(rig.messages().await.is_empty());
        let thread = rig.projection().await["thread"].clone();
        assert_eq!(thread["pullRequests"], json!([]));
        assert!(!rig.settled().await);
    }

    #[tokio::test]
    async fn a_wake_posts_once_also_after_every_receipt_expired() {
        let rig = Rig::new().await;
        let event = rig.event("gate:1", "gate_reached", true);
        assert_eq!(rig.deliver(&event).await, answer(true));
        let db = rusqlite::Connection::open(rig.dir.0.join("engine.sqlite")).unwrap();
        assert!(db.execute("DELETE FROM receipts", []).unwrap() > 0);
        drop(db);
        assert_eq!(rig.deliver(&event).await, answer(false));
        assert_eq!(rig.messages().await.len(), 1);
    }

    #[tokio::test]
    async fn the_pull_request_is_linked_once_and_a_bad_url_is_ignored() {
        let rig = Rig::new().await;
        let links = async || rig.projection().await["thread"]["pullRequests"].clone();
        let mut bad = rig.event("pr:0", "pr_published", false);
        bad["task"]["pullRequest"]["url"] = json!("not a url");
        assert_eq!(rig.deliver(&bad).await, answer(false));
        assert_eq!(links().await, json!([]));

        let event = rig.event("pr:1", "pr_published", false);
        assert_eq!(rig.deliver(&event).await, answer(false));
        assert_eq!(rig.deliver(&event).await, answer(false));
        let linked = links().await;
        assert_eq!(linked.as_array().unwrap().len(), 1);
        assert_eq!(linked[0]["repository"], "acme/app");
        assert_eq!(linked[0]["number"], 7);

        // A link the user removes stays removed.
        rig.engine()
            .dispatch(
                from_json(json!({
                    "type": "thread.pull-request.unlink", "commandId": "unlink", "threadId": "t1",
                    "host": "github.com", "repository": "acme/app", "number": 7
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        rig.deliver(&rig.event("s:2", "state_changed", false)).await;
        assert_eq!(links().await, json!([]));

        // Also once every command receipt has expired.
        let db = rusqlite::Connection::open(rig.dir.0.join("engine.sqlite")).unwrap();
        assert!(db.execute("DELETE FROM receipts", []).unwrap() > 0);
        drop(db);
        let late = sequenced(rig.event("s:3", "state_changed", false), 2);
        assert_eq!(rig.deliver(&late).await, answer(false));
        assert_eq!(links().await, json!([]));
    }

    #[tokio::test]
    async fn a_wake_never_shows_the_task_id_in_a_generated_branch_name() {
        let rig = Rig::new().await;
        let mut event = rig.event("gate:1", "gate_reached", true);
        event["task"]["taskId"] = json!(42);
        event["task"]["branch"] = json!("task-42-abcd1234");
        assert_eq!(rig.deliver(&event).await, answer(true));
        let messages = rig.messages().await;
        let text = messages[0]["text"].as_str().unwrap();
        assert!(text.contains("ACME-3"), "{text}");
        assert!(!text.contains("42"), "{text}");
    }

    #[tokio::test]
    async fn a_finished_chain_settles_after_its_wake_ran() {
        let rig = Rig::new().await.with_mcp();
        rig.deliver(&rig.event("s:1", "state_changed", false)).await;
        assert_eq!(rig.deliver(&rig.merged("m:1", true)).await, answer(true));
        rig.wait_settled().await;
        let projection = rig.projection().await;
        assert_eq!(projection["runs"].as_array().unwrap().len(), 1);
        assert_eq!(projection["runs"][0]["status"], "completed");
        assert!(projection["thread"].get("orbitTasks").is_none());

        // A repeat does not settle a thread the user took up again.
        rig.engine()
            .dispatch(
                from_json(json!({"type": "thread.unsettle", "commandId": "back", "threadId": "t1", "reason": "user"}))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rig.deliver(&rig.merged("m:1", true)).await, answer(false));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!rig.settled().await);
    }

    #[tokio::test]
    async fn a_finished_chain_settles_an_idle_thread_at_once() {
        let rig = Rig::new().await;
        assert_eq!(rig.deliver(&rig.merged("m:1", false)).await, answer(false));
        assert!(rig.settled().await);
    }

    /// Receipts share one key space: a task that moves to another thread, and an event key that
    /// ends as an internal id once did, each still wake their thread.
    #[tokio::test]
    async fn the_same_event_wakes_another_thread_and_a_settle_suffix_is_only_a_key() {
        let rig = Rig::new().await;
        let root = rig.dir.0.join("project").to_string_lossy().into_owned();
        let create = json!({
            "type": "thread.create", "commandId": "create-2", "threadId": "t2",
            "projectId": SqliteEngine::project_id_for(&root), "title": "Other",
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
            "runtimeMode": "full-access", "interactionMode": "default", "branch": null,
            "worktreePath": null, "createdBy": "user", "creationSource": "web"
        });
        let create = from_json(create).unwrap();
        rig.engine().dispatch(create).await.unwrap();
        // This settles t1 at once, under an id of its own.
        assert_eq!(rig.deliver(&rig.merged("m", false)).await, answer(false));
        assert!(rig.settled().await);
        let event = sequenced(rig.event("m:settle", "gate_reached", true), 2);
        assert_eq!(rig.deliver(&event).await, answer(true));
        let mut moved = event.clone();
        moved["threadId"] = json!("t2");
        assert_eq!(rig.deliver(&moved).await, answer(true));
        assert_eq!(rig.deliver(&moved).await, answer(false));
        assert_eq!(rig.deliver(&event).await, answer(false));
        assert_eq!(rig.messages().await.len(), 1);
    }

    #[tokio::test]
    async fn a_repeated_merge_without_a_wake_leaves_later_work_alone() {
        let rig = Rig::new().await.with_mcp();
        let merged = rig.merged("m:1", false);
        assert_eq!(rig.deliver(&merged).await, answer(false));
        assert!(rig.settled().await);
        rig.on_thread("thread.unsettle", "back", json!({"reason": "user"}))
            .await;
        assert_eq!(rig.deliver(&merged).await, answer(false));
        rig.send_user_message("later", "hello").await;
        assert_eq!(rig.deliver(&merged).await, answer(false));
        for _ in 0..200 {
            if rig.projection().await["runs"][0]["status"] == "completed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(rig.projection().await["runs"][0]["status"], "completed");
        assert_eq!(rig.deliver(&merged).await, answer(false));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!rig.settled().await);
    }

    /// The pin lands while the wake still waits for its turn.
    #[tokio::test]
    async fn a_pin_during_the_wakes_turn_keeps_the_thread_but_not_from_its_user() {
        let rig = Rig::new().await.with_mcp();
        rig.send_user_message("active", "hang").await;
        assert_eq!(rig.deliver(&rig.merged("m:1", true)).await, answer(true));
        rig.on_thread("thread.pin", "pin", json!({})).await;
        rig.on_thread("run.interrupt", "stop", json!({"runId": "run:t1:1"}))
            .await;
        rig.on_thread("queue.resume", "go", json!({})).await;
        for _ in 0..200 {
            if rig.projection().await["runs"][1]["status"] == "completed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(rig.projection().await["runs"][1]["status"], "completed");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!rig.settled().await);
        rig.on_thread("thread.settle", "mine", json!({})).await;
        assert!(rig.settled().await);
    }

    #[tokio::test]
    async fn another_task_a_running_turn_or_a_pin_keeps_the_thread() {
        let rig = Rig::new().await;
        let mut other = rig.event("o:1", "state_changed", false);
        other["task"]["taskId"] = json!(5);
        rig.deliver(&other).await;
        rig.deliver(&rig.merged("m:1", false)).await;
        assert!(!rig.settled().await, "it owns another task");

        let rig = Rig::new().await;
        rig.engine()
            .dispatch(
                from_json(json!({"type": "thread.pin", "commandId": "pin", "threadId": "t1"}))
                    .unwrap(),
            )
            .await
            .unwrap();
        rig.deliver(&rig.merged("m:1", false)).await;
        assert!(!rig.settled().await, "it is pinned");

        let rig = Rig::new().await.with_mcp();
        rig.send_user_message("active", "hang").await;
        assert_eq!(rig.deliver(&rig.merged("m:1", true)).await, answer(true));
        let runs = rig.projection().await["runs"].clone();
        assert_eq!(runs[1]["status"], "queued", "the wake is not cancelled");
        assert!(!rig.settled().await);
    }

    #[tokio::test]
    async fn refusals_name_their_reason() {
        let rig = Rig::new().await;
        let event = rig.event("e", "state_changed", true);
        let with = |path: &str, value: Value| {
            let mut event = event.clone();
            event[path] = value;
            event
        };
        for (body, status, reason) in [
            (
                with("threadId", json!("no-thread")),
                404,
                "thread_not_found",
            ),
            (
                with("environmentId", json!("elsewhere")),
                409,
                "environment_mismatch",
            ),
            (with("eventKey", json!("")), 400, "invalid_event"),
            (with("sequence", json!(0)), 400, "invalid_event"),
            (with("sequence", json!(u64::MAX)), 400, "invalid_event"),
        ] {
            assert_eq!(
                rig.deliver(&body).await,
                (status, json!({ "reason": reason }))
            );
        }
        for at in [
            "",
            "yesterday",
            "2026-01-01 00:00:00Z",
            "2026-13-01T00:00:00Z",
        ] {
            let mut body = event.clone();
            body["task"]["updatedAt"] = json!(at);
            let refusal = (400, json!({"reason": "invalid_event"}));
            assert_eq!(rig.deliver(&body).await, refusal, "{at}");
        }
        let path = "/api/orbit/tasks/deliver";
        let mut unsequenced = event.clone();
        unsequenced.as_object_mut().unwrap().remove("sequence");
        assert_eq!(rig.deliver(&unsequenced).await.0, 422);
        assert_eq!(
            rig.post_body(path, "orbit-agent-conn-observe", OPERATE, &event)
                .await
                .0,
            403
        );
        assert_eq!(
            rig.post_body(path, SUBJECT, "orchestration:read", &event)
                .await
                .0,
            403
        );
        assert!(rig.shell_tasks().await.is_null());

        rig.engine()
            .dispatch(
                from_json(json!({"type": "thread.archive", "commandId": "a", "threadId": "t1"}))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            rig.deliver(&event).await,
            (409, json!({"reason": "thread_archived"}))
        );
        assert!(rig.messages().await.is_empty());
        let tasks = rig.projection().await["thread"]["orbitTasks"].clone();
        assert_eq!(tasks[0]["taskKey"], "ACME-3", "the state is synced");
        rig.on_thread("thread.unarchive", "b", json!({})).await;
        assert_eq!(rig.deliver(&event).await, answer(true));
    }

    impl Rig {
        async fn wait_provider_turn_running(&self) {
            for _ in 0..200 {
                let proj = self.projection().await;
                if proj["runs"]
                    .as_array()
                    .is_some_and(|runs| runs.iter().any(|r| r["status"] == "running"))
                    && proj["providerTurns"]
                        .as_array()
                        .is_some_and(|turns| turns.iter().any(|t| t["status"] == "running"))
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("provider turn did not start: {}", self.projection().await);
        }
    }

    #[tokio::test]
    async fn steered_wake_reaches_running_turn_and_settles_when_it_completes() {
        let provider = Arc::new(
            conn_engine::fake::FakeProvider::new("claudeAgent").with_non_interrupting_steering(),
        );
        let rig = Rig::open_with_provider(TempDir::new(), true, provider)
            .await
            .with_mcp();
        rig.send_user_message("active", "hang").await;
        rig.wait_provider_turn_running().await;

        assert_eq!(rig.deliver(&rig.merged("m:1", true)).await, answer(true));
        rig.wait_settled().await;

        let proj = rig.projection().await;
        assert_eq!(
            proj["runs"].as_array().unwrap().len(),
            1,
            "the wake steered into run 1 without queueing a second run"
        );
        assert!(
            proj["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["text"]
                    .as_str()
                    .is_some_and(|t| t.starts_with("steered:") && t.contains("ACME-3"))),
            "{proj}"
        );
    }

    #[tokio::test]
    async fn declined_steered_wake_settles_after_its_follow_up_run() {
        let provider = Arc::new(
            conn_engine::fake::FakeProvider::new("claudeAgent")
                .with_non_interrupting_steering()
                .declining_steers_late(),
        );
        let rig = Rig::open_with_provider(TempDir::new(), true, provider)
            .await
            .with_mcp();
        rig.send_user_message("active", "hang").await;
        rig.wait_provider_turn_running().await;

        assert_eq!(rig.deliver(&rig.merged("m:1", true)).await, answer(true));
        for _ in 0..200 {
            if rig.projection().await["runs"].as_array().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(rig.projection().await["runs"][1]["status"], "queued");

        // Interrupt run 1 and release the held queue: settlement must follow the rebound run 2
        // instead of abandoning when run 1 interrupts.
        rig.on_thread("run.interrupt", "stop", json!({"runId": "run:t1:1"}))
            .await;
        for _ in 0..200 {
            if rig.projection().await["runs"][0]["status"] == "interrupted" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!rig.settled().await);
        rig.on_thread("queue.resume", "go", json!({})).await;
        rig.wait_settled().await;
        assert_eq!(rig.projection().await["runs"][1]["status"], "completed");
    }

    #[tokio::test]
    async fn edited_wake_survives_a_new_delivery_and_blocks_its_automatic_settlement() {
        let rig = Rig::new().await.with_mcp();
        rig.send_user_message("active", "hang").await;
        rig.wait_provider_turn_running().await;
        let stalled = rig.event("first", "turn_stalled", true);
        assert_eq!(rig.deliver(&stalled).await, answer(true));
        rig.on_thread(
            "queued-run.edit",
            "edit",
            json!({"runId":"run:t1:2","text":"Review the results"}),
        )
        .await;
        assert_eq!(rig.deliver(&stalled).await, answer(false));
        assert_eq!(
            rig.deliver(&sequenced(rig.merged("last", true), 2)).await,
            answer(true)
        );
        let p = rig.projection().await;
        assert_eq!(p["runs"][1]["status"], "queued");
        let edited = p["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == p["runs"][1]["userMessageId"])
            .unwrap();
        assert_eq!(edited["text"], "Review the results");
        assert_ne!(edited["activeWake"], true);
        assert_eq!(edited["creationSource"], "web");
        rig.on_thread(
            "queued-message.promote-to-steer",
            "promote",
            json!({"queuedRunId":"run:t1:3","targetRunId":"run:t1:1"}),
        )
        .await;
        rig.wait_kept("last").await;
        assert_eq!(rig.projection().await["runs"][0]["status"], "completed");
    }

    #[tokio::test]
    async fn restart_restores_queued_and_already_completed_merge_watchers_without_a_retry() {
        for queued in [true, false] {
            // No watcher survives the first process. The route has already acknowledged the wake.
            let rig = Rig::new().await;
            if queued {
                rig.send_user_message("active", "hang").await;
                rig.wait_provider_turn_running().await;
            }
            assert_eq!(rig.deliver(&rig.merged("last", true)).await, answer(true));
            let index = usize::from(queued);
            let status = if queued { "queued" } else { "completed" };
            for _ in 0..200 {
                if rig.projection().await["runs"][index]["status"] == status {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(rig.projection().await["runs"][index]["status"], status);
            assert!(!rig.settled().await);
            rig.engine().shutdown().await;
            drop(rig.state);
            let rig = Rig::open(rig.dir, false).await.with_mcp();
            assert_eq!(
                rig.engine()
                    .pending_orbit_settlements()
                    .await
                    .unwrap()
                    .len(),
                1
            );
            rig.state
                .deps
                .mcp
                .as_ref()
                .unwrap()
                .restore_orbit_settlements()
                .await
                .unwrap();
            if queued {
                assert_eq!(rig.projection().await["runs"][index]["queueHeld"], true);
                rig.on_thread("queue.resume", "resume", json!({})).await;
            }
            rig.wait_settled().await;
            assert_eq!(rig.projection().await["runs"][index]["status"], "completed");
            assert!(
                rig.engine()
                    .pending_orbit_settlements()
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn cancelling_a_queued_merge_ends_the_completion_without_settling() {
        let rig = Rig::new().await.with_mcp();
        rig.send_user_message("active", "hang").await;
        rig.wait_provider_turn_running().await;
        let event = rig.merged("m:1", true);
        assert_eq!(rig.deliver(&event).await, answer(true));
        rig.on_thread("queued-run.cancel", "cancel", json!({"runId":"run:t1:2"}))
            .await;
        rig.wait_kept("m:1").await;
        assert_eq!(rig.deliver(&event).await, answer(false));
        assert_eq!(rig.projection().await["runs"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn superseded_queued_wake_does_not_block_a_promoted_merge_from_settling() {
        let rig = Rig::new().await.with_mcp();
        rig.send_user_message("active", "hang").await;
        rig.wait_provider_turn_running().await;
        let stalled = rig.event("first", "turn_stalled", true);
        assert_eq!(rig.deliver(&stalled).await, answer(true));
        let merged = sequenced(rig.merged("last", true), 2);
        assert_eq!(rig.deliver(&merged).await, answer(true));
        assert_eq!(rig.projection().await["runs"][1]["status"], "cancelled");
        rig.on_thread(
            "queued-message.promote-to-steer",
            "promote",
            json!({"queuedRunId": "run:t1:3", "targetRunId": "run:t1:1"}),
        )
        .await;
        rig.wait_settled().await;
    }

    #[tokio::test]
    async fn promoted_orbit_wake_settles_when_target_run_completes() {
        // Default FakeProvider has interrupting steering, so the wake queues as run 2 while run 1
        // is active, then gets promoted into run 1.
        let rig = Rig::new().await.with_mcp();
        rig.send_user_message("active", "hang").await;
        rig.wait_provider_turn_running().await;

        assert_eq!(rig.deliver(&rig.merged("m:1", true)).await, answer(true));
        assert_eq!(rig.projection().await["runs"][1]["status"], "queued");

        rig.on_thread(
            "queued-message.promote-to-steer",
            "promote",
            json!({"queuedRunId": "run:t1:2", "targetRunId": "run:t1:1"}),
        )
        .await;
        rig.wait_settled().await;

        let proj = rig.projection().await;
        assert_eq!(proj["runs"][0]["status"], "completed");
        assert_eq!(proj["runs"][1]["status"], "cancelled");

        // A real subsequent user run still keeps the thread active after promotion.
        let rig = Rig::new().await.with_mcp();
        rig.send_user_message("active", "hang").await;
        rig.wait_provider_turn_running().await;
        assert_eq!(rig.deliver(&rig.merged("m:1", true)).await, answer(true));
        rig.send_user_message("later", "hello").await;
        rig.on_thread(
            "queued-message.promote-to-steer",
            "promote",
            json!({"queuedRunId": "run:t1:2", "targetRunId": "run:t1:1"}),
        )
        .await;
        for _ in 0..200 {
            let runs = rig.projection().await["runs"].clone();
            if runs[0]["status"] == "completed" && runs[2]["status"] == "completed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let proj = rig.projection().await;
        assert_eq!(proj["runs"][0]["status"], "completed");
        assert_eq!(proj["runs"][1]["status"], "cancelled");
        assert_eq!(proj["runs"][2]["status"], "completed");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!rig.settled().await);
    }

    #[tokio::test]
    async fn unread_steered_wake_rebinds_without_premature_settlement() {
        let answer_gate = Arc::new(tokio::sync::Semaphore::new(0));
        let provider = Arc::new(
            conn_engine::fake::FakeProvider::new("claudeAgent")
                .with_non_interrupting_steering()
                .leaving_steers_unread()
                .with_answer_gate(answer_gate.clone()),
        );
        let rig = Rig::open_with_provider(TempDir::new(), true, provider.clone())
            .await
            .with_mcp();
        rig.send_user_message("active", "hang-complete").await;
        rig.wait_provider_turn_running().await;

        assert_eq!(rig.deliver(&rig.merged("m:1", true)).await, answer(true));
        let completion = conn_engine::OrbitCompletion {
            thread_id: "t1".into(),
            task_id: 987_654,
            event_key: "m:1".into(),
        };
        // Wait until `steer_turn` succeeded, its outbox row settled, and the event pump recorded
        // the steer item as `pending` (unread).
        let wake_item_id = format!("turn-item:{}", completion.wake_id());
        for _ in 0..200 {
            let proj = rig.projection().await;
            if provider
                .steer_calls
                .load(std::sync::atomic::Ordering::SeqCst)
                == 1
                && proj["turnItems"]
                    .as_array()
                    .and_then(|items| items.iter().find(|i| i["id"] == wake_item_id))
                    .is_some_and(|item| item["status"] == "pending")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            rig.engine()
                .await_orbit_settle_target(&completion)
                .await
                .unwrap(),
            Some(conn_engine::OrbitSettleTarget::AfterRun("run:t1:1".into()))
        );

        // Complete run 1 while the steer is still unread: `end_run` must atomically queue and
        // start run 2 and rebind completion so the watcher does not settle prematurely on run 1.
        provider.finish_turn.notify_waiters();
        for _ in 0..200 {
            let runs = rig.projection().await["runs"].clone();
            if runs.as_array().is_some_and(|r| {
                r.len() == 2 && r[0]["status"] == "completed" && r[1]["status"] == "running"
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !rig.settled().await,
            "unread steer must not settle prematurely when run 1 completes"
        );

        // Letting run 2 finish now settles the thread.
        answer_gate.add_permits(1);
        rig.wait_settled().await;
        assert_eq!(rig.projection().await["runs"][1]["status"], "completed");
    }

    #[tokio::test]
    async fn cross_provider_promoted_orbit_wake_rebinds_and_settles() {
        let rig = Rig::open_with_providers(
            TempDir::new(),
            true,
            vec![
                Arc::new(
                    conn_engine::fake::FakeProvider::new("claudeAgent")
                        .with_non_interrupting_steering(),
                ),
                Arc::new(
                    conn_engine::fake::FakeProvider::new("codex").with_non_interrupting_steering(),
                ),
            ],
        )
        .await
        .with_mcp();
        // Configure the thread on `codex`, then run turn 1 explicitly on `claudeAgent` so the
        // Orbit wake queues on `codex` as run 2 while run 1 is running on `claudeAgent`.
        rig.on_thread(
            "thread.model-selection.set",
            "switch-provider",
            json!({"modelSelection": {"instanceId": "codex", "model": "gpt-5.4"}}),
        )
        .await;
        rig.engine()
            .dispatch(
                from_json(json!({
                    "type": "message.dispatch",
                    "commandId": "active",
                    "threadId": "t1",
                    "messageId": "active",
                    "text": "hang",
                    "attachments": [],
                    "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
                    "dispatchMode": {"type": "queue_after_active"},
                    "createdBy": "user",
                    "creationSource": "web",
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        rig.wait_provider_turn_running().await;

        assert_eq!(rig.deliver(&rig.merged("m:1", true)).await, answer(true));
        let proj = rig.projection().await;
        assert_eq!(proj["runs"][0]["providerInstanceId"], "claudeAgent");
        assert_eq!(proj["runs"][1]["status"], "queued");
        assert_eq!(proj["runs"][1]["providerInstanceId"], "codex");

        // Promote run 2: cancels run 2, dispatches run 3 on `codex`, interrupts run 1, and
        // rebinds completion to run 3 so settlement fires once run 3 completes.
        rig.on_thread(
            "queued-message.promote-to-steer",
            "promote-cross",
            json!({"queuedRunId": "run:t1:2", "targetRunId": "run:t1:1"}),
        )
        .await;
        rig.wait_settled().await;

        let proj = rig.projection().await;
        assert_eq!(proj["runs"][1]["status"], "cancelled");
        assert_eq!(proj["runs"][2]["status"], "completed");
        assert_eq!(proj["runs"][2]["providerInstanceId"], "codex");
    }

    #[tokio::test]
    async fn unread_steered_wake_does_not_settle_after_intervening_user_follow_up() {
        let provider = Arc::new(
            conn_engine::fake::FakeProvider::new("claudeAgent")
                .with_non_interrupting_steering()
                .leaving_steers_unread(),
        );
        let rig = Rig::open_with_provider(TempDir::new(), true, provider.clone())
            .await
            .with_mcp();
        rig.send_user_message("active", "hang-complete").await;
        rig.wait_provider_turn_running().await;

        assert_eq!(rig.deliver(&rig.merged("m:1", true)).await, answer(true));
        let completion = conn_engine::OrbitCompletion {
            thread_id: "t1".into(),
            task_id: 987_654,
            event_key: "m:1".into(),
        };
        let wake_item_id = format!("turn-item:{}", completion.wake_id());
        for _ in 0..200 {
            let proj = rig.projection().await;
            if provider
                .steer_calls
                .load(std::sync::atomic::Ordering::SeqCst)
                == 1
                && proj["turnItems"]
                    .as_array()
                    .and_then(|items| items.iter().find(|i| i["id"] == wake_item_id))
                    .is_some_and(|item| item["status"] == "pending")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // User queues run 2 after the wake steered into run 1.
        rig.send_user_message("user-follow-up", "still working here")
            .await;

        // Finishing run 1 with the wake unread creates run 3 and rebinds completion to run 3.
        provider.finish_turn.notify_waiters();
        for _ in 0..200 {
            let runs = rig.projection().await["runs"].clone();
            if runs.as_array().is_some_and(|r| {
                r.len() == 3
                    && r[0]["status"] == "completed"
                    && r[1]["status"] == "completed"
                    && r[2]["status"] == "completed"
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let proj = rig.projection().await;
        assert_eq!(proj["runs"].as_array().map(Vec::len), Some(3));
        assert_eq!(proj["runs"][1]["status"], "completed");
        assert_eq!(proj["runs"][2]["status"], "completed");
        rig.wait_kept("m:1").await;
        assert!(
            !rig.settled().await,
            "intervening user run 2 must prevent auto-settle after unread-steer rebind to run 3"
        );
    }

    #[tokio::test]
    async fn cross_provider_promoted_orbit_wake_does_not_settle_after_intervening_user_follow_up() {
        let rig = Rig::open_with_providers(
            TempDir::new(),
            true,
            vec![
                Arc::new(
                    conn_engine::fake::FakeProvider::new("claudeAgent")
                        .with_non_interrupting_steering(),
                ),
                Arc::new(
                    conn_engine::fake::FakeProvider::new("codex").with_non_interrupting_steering(),
                ),
            ],
        )
        .await
        .with_mcp();
        rig.on_thread(
            "thread.model-selection.set",
            "switch-provider",
            json!({"modelSelection": {"instanceId": "codex", "model": "gpt-5.4"}}),
        )
        .await;
        rig.engine()
            .dispatch(
                from_json(json!({
                    "type": "message.dispatch",
                    "commandId": "active",
                    "threadId": "t1",
                    "messageId": "active",
                    "text": "hang",
                    "attachments": [],
                    "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
                    "dispatchMode": {"type": "queue_after_active"},
                    "createdBy": "user",
                    "creationSource": "web",
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        rig.wait_provider_turn_running().await;

        assert_eq!(rig.deliver(&rig.merged("m:1", true)).await, answer(true));
        // User queues run 3 behind the queued wake (run 2).
        rig.send_user_message("user-follow-up", "keep going").await;

        // Cross-provider promotion cancels run 2 and creates run 4 on `codex`, rebinding
        // completion to run 4. User run 3 between them must still prevent auto-settlement.
        rig.on_thread(
            "queued-message.promote-to-steer",
            "promote-cross-user",
            json!({"queuedRunId": "run:t1:2", "targetRunId": "run:t1:1"}),
        )
        .await;
        for _ in 0..200 {
            let runs = rig.projection().await["runs"].clone();
            if runs.as_array().is_some_and(|r| {
                r.len() == 4
                    && r[1]["status"] == "cancelled"
                    && r[2]["status"] == "completed"
                    && r[3]["status"] == "completed"
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let proj = rig.projection().await;
        assert_eq!(proj["runs"].as_array().map(Vec::len), Some(4));
        assert_eq!(proj["runs"][1]["status"], "cancelled");
        assert_eq!(proj["runs"][2]["status"], "completed");
        assert_eq!(proj["runs"][3]["status"], "completed");
        rig.wait_kept("m:1").await;
        assert!(
            !rig.settled().await,
            "intervening user run 3 must prevent auto-settle after cross-provider promotion to run 4"
        );
    }

    /// The task instance's Conn Server: one agent thread, whose runs end as `ended` lets them.
    struct TaskInstance {
        calls: Mutex<Vec<String>>,
        ended: tokio::sync::Semaphore,
        /// The task is parked: its Conn Server answers nobody.
        asleep: std::sync::atomic::AtomicBool,
        /// Orbit does not list its environments now.
        unlisted: std::sync::atomic::AtomicBool,
        /// The task instance is gone: Orbit knows no such environment and opens no session on it.
        removed: std::sync::atomic::AtomicBool,
        /// The sessions Orbit refused since then.
        refused: std::sync::atomic::AtomicUsize,
    }

    impl TaskInstance {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::default(),
                ended: tokio::sync::Semaphore::new(0),
                asleep: Default::default(),
                unlisted: Default::default(),
                removed: Default::default(),
                refused: Default::default(),
            })
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl conn_mcp::Peers for TaskInstance {
        fn list(&self) -> conn_engine::BoxFuture<'_, Result<Vec<Value>, String>> {
            Box::pin(async { Ok(vec![]) })
        }

        fn get(
            &self,
            environment_id: &str,
        ) -> conn_engine::BoxFuture<'_, Result<Option<conn_mcp::LinkInfo>, String>> {
            let removed = self.removed.load(std::sync::atomic::Ordering::SeqCst);
            let known = environment_id == "env-task" && !removed;
            let unlisted = self.unlisted.load(std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if unlisted {
                    return Err("Orbit does not answer.".into());
                }
                Ok(known.then(|| conn_mcp::LinkInfo {
                    label: "Task copy".into(),
                    access: "full-access".into(),
                    expired: false,
                }))
            })
        }

        fn call(
            &self,
            call: conn_mcp::PeerCall,
        ) -> conn_engine::BoxFuture<'_, Result<Value, conn_mcp::PeerFailure>> {
            if self.removed.load(std::sync::atomic::Ordering::SeqCst) {
                self.refused
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Box::pin(async {
                    Err(conn_mcp::PeerFailure {
                        code: "invalid_request".into(),
                        message: "Neither a link here nor Orbit knows env-task.".into(),
                    })
                });
            }
            self.calls.lock().unwrap().push(call.tool.clone());
            let asleep = self.asleep.load(std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if asleep {
                    return Err(conn_mcp::PeerFailure {
                        code: "orchestration_error".into(),
                        message: "The Orbit Instance is asleep.".into(),
                    });
                }
                let run = call.arguments.get("runId").cloned();
                Ok(match call.tool.as_str() {
                    "conn_thread_wait" => {
                        self.ended.acquire().await.unwrap().forget();
                        json!({"threadId": "agent", "runId": run, "status": "completed",
                            "timedOut": false, "resultRun": {"runId": run, "status": "completed"}})
                    }
                    "conn_thread_read" => {
                        let items = [1, 2].map(|n| {
                            json!({"itemId": format!("i{n}"), "type": "assistant_message",
                                "runId": format!("run:agent:{n}"), "text": format!("Summary of turn {n}.")})
                        });
                        json!({"thread": {"threadId": "agent"}, "recentRuns": [],
                            "hasMore": false, "items": items})
                    }
                    tool => panic!("unexpected call {tool}"),
                })
            })
        }
    }

    impl Rig {
        fn with_instance(mut self, instance: &Arc<TaskInstance>) -> Self {
            self.state.deps.engine = self.state.engine.clone();
            let listen = "127.0.0.1:4711".parse().unwrap();
            let mut config = crate::routes::mcp::config(&self.state.deps, listen).unwrap();
            config.peers = Some(instance.clone());
            self.state.deps.mcp = Some(conn_mcp::McpService::new(config));
            self
        }

        /// The event `key` while the agent works at its run `run`.
        fn turn_event(&self, key: &str, kind: &str, wake: bool, sequence: u64, run: u32) -> Value {
            let mut event = sequenced(self.event(key, kind, wake), sequence);
            event["task"]["gate"] = Value::Null;
            event["task"]["pullRequest"] = Value::Null;
            event["task"]["activeAgent"] = json!({
                "environmentId": "env-task", "threadId": "agent", "runId": format!("run:agent:{run}"),
                "role": "implementer", "title": "Implementer agent · Fix the menu"
            });
            event
        }

        async fn subagents(&self) -> Vec<Value> {
            self.engine().subagent_rows("t1").await.unwrap()
        }

        /// How many messages that woke the thread hold `text`.
        async fn heard(&self, text: &str) -> usize {
            self.messages()
                .await
                .iter()
                .filter(|m| m["text"].as_str().is_some_and(|t| t.contains(text)))
                .count()
        }

        async fn until_heard(&self, text: &str) {
            for _ in 0..500 {
                if self.heard(text).await > 0 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("{text:?} woke nobody: {}", self.projection().await);
        }

        async fn until_idle(&self) {
            for _ in 0..500 {
                let runs = self.projection().await["runs"].clone();
                if runs
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|run| run["status"] == "completed")
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("still at work: {}", self.projection().await);
        }
    }

    fn attached(posted: bool, attached: bool) -> (u16, Value) {
        (
            200,
            json!({"posted": posted, "synced": true, "attached": attached}),
        )
    }

    /// A brand-new owner gets its wake first, whose run holds the subagent. Later turns are
    /// attached to the idle thread, and each one's end wakes it once.
    #[tokio::test]
    async fn orbit_agent_turns_become_subagents_of_an_idle_owner_and_wake_it_once() {
        let instance = TaskInstance::new();
        let rig = Rig::new().await.with_instance(&instance);
        let ready = rig.turn_event("ready:1", "instance_ready", true, 1, 1);
        assert_eq!(rig.deliver(&ready).await, attached(true, true));
        assert_eq!(rig.deliver(&ready).await, attached(false, true));
        let rows = rig.subagents().await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["runId"], "run:t1:1");
        assert_eq!(rows[0]["completionWake"], "always");
        assert_eq!(rows[0]["remoteChild"]["label"], "Task copy");
        rig.until_idle().await;

        instance.ended.add_permits(1);
        rig.until_heard("Summary of turn 1.").await;
        rig.until_idle().await;

        // The Hub starts a correction while the owner is idle, and tells it without a wake.
        let correction = rig.turn_event("turn:2", "state_changed", false, 2, 2);
        let runs = rig.projection().await["runs"].as_array().unwrap().len();
        for _ in 0..2 {
            assert_eq!(rig.deliver(&correction).await, attached(false, true));
        }
        // The first turn's event comes once more, late.
        rig.deliver(&ready).await;
        assert_eq!(rig.subagents().await.len(), 2);
        assert_eq!(
            rig.projection().await["runs"].as_array().unwrap().len(),
            runs,
            "attaching wakes nobody"
        );
        instance.ended.add_permits(1);
        rig.until_heard("Summary of turn 2.").await;
        rig.until_idle().await;
        for n in 1..=2 {
            assert_eq!(rig.heard(&format!("Summary of turn {n}.")).await, 1);
        }
        let calls = instance.calls();
        assert!(
            calls
                .iter()
                .all(|tool| ["conn_thread_read", "conn_thread_wait"].contains(&tool.as_str())),
            "{calls:?}"
        );
    }

    /// The Hub heard late that Conn had taken a prompt, and the turn is over when it tells it. The
    /// owner gets the turn with its summary once, and the check's outcome besides.
    #[tokio::test]
    async fn a_turn_told_only_after_its_end_wakes_its_owner_once_besides_the_check() {
        let instance = TaskInstance::new();
        let rig = Rig::new().await.with_instance(&instance);
        rig.send_user_message("earlier", "hello").await;
        rig.until_idle().await;
        instance.ended.add_permits(1);
        let accepted = rig.turn_event("turn:1", "state_changed", false, 1, 1);
        let mut checked = sequenced(rig.event("check:1", "implement_finished", true), 2);
        checked["task"]["pullRequest"] = Value::Null;
        assert_eq!(rig.deliver(&accepted).await, attached(false, true));
        assert_eq!(rig.deliver(&checked).await, answer(true));
        rig.until_heard("Summary of turn 1.").await;
        assert_eq!(rig.deliver(&accepted).await, attached(false, true));
        assert_eq!(rig.deliver(&checked).await, answer(false));
        rig.until_idle().await;
        assert_eq!(rig.heard("Summary of turn 1.").await, 1);
        assert_eq!(rig.heard("implement_finished").await, 1);
        let rows = rig.subagents().await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["status"], "completed");
    }

    /// The review's end reaches the owner as the reviewer's summary, and its gate's event says
    /// nothing. Once the parked gate wakes again, the Hub's event is posted, once.
    #[tokio::test]
    async fn a_review_gate_that_wakes_again_is_posted_once_besides_the_summary() {
        let instance = TaskInstance::new();
        let rig = Rig::new().await.with_instance(&instance);
        rig.send_user_message("earlier", "hello").await;
        rig.until_idle().await;
        let accepted = rig.turn_event("turn:1", "state_changed", false, 1, 1);
        assert_eq!(rig.deliver(&accepted).await, attached(false, true));
        instance.ended.add_permits(1);
        let event = |key: &str, wake: bool, sequence: u64, summary: &str| {
            let mut event = sequenced(rig.event(key, "review_finished", wake), sequence);
            event["task"]["pullRequest"] = Value::Null;
            event["task"]["gate"] = json!("review_finished");
            event["task"]["summary"] = json!(summary);
            event
        };
        let over = event("gate:1", false, 2, "The reviewer asks for changes.");
        assert_eq!(rig.deliver(&over).await, answer(false));
        rig.until_heard("Summary of turn 1.").await;
        rig.until_idle().await;
        assert_eq!(rig.heard("The reviewer asks for changes.").await, 0);
        let ready = event("gate:1:awake", true, 3, "It is ready for task:step.");
        assert_eq!(rig.deliver(&ready).await, answer(true));
        assert_eq!(rig.deliver(&ready).await, answer(false));
        rig.until_idle().await;
        assert_eq!(rig.heard("It is ready for task:step.").await, 1);
        assert_eq!(rig.heard("Summary of turn 1.").await, 1);
    }

    /// The server restarts in the middle of a turn.
    #[tokio::test]
    async fn an_orbit_agent_turn_is_followed_over_a_restart() {
        let instance = TaskInstance::new();
        let rig = Rig::new().await.with_instance(&instance);
        let ready = rig.turn_event("ready:1", "instance_ready", true, 1, 1);
        assert_eq!(rig.deliver(&ready).await, attached(true, true));
        rig.until_idle().await;
        let mcp = rig.state.deps.mcp.clone().unwrap();
        mcp.stop_remote_tasks().await;
        rig.engine().shutdown().await;
        drop((mcp, rig.state));

        let rig = Rig::open(rig.dir, false).await.with_instance(&instance);
        rig.state.deps.mcp.as_ref().unwrap().start_remote_tasks();
        instance.ended.add_permits(1);
        rig.until_heard("Summary of turn 1.").await;
        rig.until_idle().await;
        assert_eq!(rig.heard("Summary of turn 1.").await, 1);
        assert_eq!(rig.subagents().await[0]["status"], "completed");
    }

    /// The task leaves the thread, or is cancelled, during a turn.
    #[tokio::test]
    async fn a_removed_task_lets_its_orbit_agent_go_without_a_call_or_a_wake() {
        for (kind, wake) in [("owner_unbound", false), ("cancelled", true)] {
            let instance = TaskInstance::new();
            let rig = Rig::new().await.with_instance(&instance);
            let ready = rig.turn_event("ready:1", "instance_ready", true, 1, 1);
            assert_eq!(rig.deliver(&ready).await, attached(true, true));
            rig.until_idle().await;
            for _ in 0..500 {
                if instance
                    .calls()
                    .iter()
                    .any(|tool| tool == "conn_thread_wait")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let calls = instance.calls();
            let mut over = sequenced(rig.event("over:1", kind, wake), 2);
            over["task"]["pullRequest"] = Value::Null;
            assert_eq!(rig.deliver(&over).await, answer(wake));
            let row = &rig.subagents().await[0];
            assert_eq!(row["status"], "interrupted", "{kind}");
            let open = rig.engine().open_remote_tasks(10).await.unwrap();
            assert!(open.is_empty(), "{kind}");
            // Nothing the run does now reaches the thread, and no late event brings it back.
            instance.ended.add_permits(1);
            rig.deliver(&ready).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(rig.heard("Summary of turn 1.").await, 0, "{kind}");
            assert_eq!(rig.subagents().await.len(), 1);
            assert_eq!(instance.calls(), calls, "{kind}");
        }
    }

    /// The Hub wakes the thread itself when Conn cannot follow the turn.
    #[tokio::test]
    async fn an_orbit_agent_that_cannot_be_followed_is_answered_as_not_attached() {
        let instance = TaskInstance::new();
        let rig = Rig::new().await.with_instance(&instance);
        let mut unknown = rig.turn_event("ready:1", "instance_ready", true, 2, 1);
        unknown["task"]["activeAgent"]["environmentId"] = json!("env-gone");
        assert_eq!(rig.deliver(&unknown).await, attached(true, false));
        assert!(rig.subagents().await.is_empty());
        // The next event about the same turn names the environment it runs in.
        let again = rig.turn_event("turn:2", "state_changed", false, 3, 1);
        assert_eq!(rig.deliver(&again).await, attached(false, true));

        let mut invalid = rig.turn_event("turn:3", "state_changed", false, 4, 1);
        invalid["task"]["activeAgent"]["runId"] = json!("");
        assert_eq!(
            rig.deliver(&invalid).await,
            (400, json!({"reason": "invalid_event"}))
        );
    }

    /// The result of the agent's run `run`, as the Hub read it before the task instance slept.
    fn finished(rig: &Rig, key: &str, sequence: u64, run: u32, status: &str) -> Value {
        let mut event = rig.turn_event(key, "state_changed", false, sequence, run);
        let mut ended = event["task"]["activeAgent"].take();
        ended["status"] = json!(status);
        ended["summary"] = json!(format!("Summary of turn {run}."));
        ended["attach"] = json!(false);
        event["task"]["finishedAgent"] = ended;
        event
    }

    /// The turn ends and the task parks while this server is away, so nothing can read the
    /// agent's thread any more. The Hub's result wakes the owner, once, whether this server had
    /// the subagent before the outage or hears of the turn only afterwards.
    #[tokio::test]
    async fn a_turn_that_ended_during_an_outage_wakes_the_owner_from_the_hubs_result() {
        for known_before in [true, false] {
            let instance = TaskInstance::new();
            let mut rig = Rig::new().await.with_instance(&instance);
            let mut ready = rig.turn_event("ready:1", "instance_ready", true, 1, 1);
            if !known_before {
                ready["task"]["activeAgent"] = Value::Null;
            }
            rig.deliver(&ready).await;
            rig.until_idle().await;
            let mcp = rig.state.deps.mcp.clone().unwrap();
            mcp.stop_remote_tasks().await;
            rig.engine().shutdown().await;
            drop((mcp, rig.state));

            instance
                .asleep
                .store(true, std::sync::atomic::Ordering::SeqCst);
            rig = Rig::open(rig.dir, false).await.with_instance(&instance);
            rig.state.deps.mcp.as_ref().unwrap().start_remote_tasks();
            let accepted = rig.turn_event("turn:1", "state_changed", false, 2, 1);
            assert_eq!(rig.deliver(&accepted).await, attached(false, true));
            assert_eq!(rig.heard("Summary of turn 1.").await, 0);
            let ended = finished(&rig, "turn:1:end", 3, 1, "completed");
            for _ in 0..2 {
                assert_eq!(rig.deliver(&ended).await, answer(false));
            }
            rig.until_heard("Summary of turn 1.").await;
            // The task merges at once. What the turn said still reaches its owner.
            let mut merged = sequenced(rig.event("m:1", "merged", true), 4);
            merged["task"]["pullRequest"] = Value::Null;
            assert_eq!(rig.deliver(&merged).await, answer(true));
            rig.until_idle().await;
            assert_eq!(
                rig.heard("Summary of turn 1.").await,
                1,
                "known before: {known_before}"
            );
            let rows = rig.subagents().await;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["status"], "completed");
            assert!(
                instance.calls().iter().all(|tool| {
                    ["conn_thread_read", "conn_thread_wait"].contains(&tool.as_str())
                }),
                "nothing woke or stopped the task instance"
            );
        }
    }

    /// The owner had the turn, but the Hub never heard so, and the task parks, merges and loses its
    /// instance while this server is away. Its scan looks for the turn before the Hub sends the turn
    /// and its result again. An environment that is gone says nothing of how the turn ended: only
    /// the Hub's result does, once.
    #[tokio::test]
    async fn a_scan_that_finds_the_instance_gone_leaves_the_end_to_the_hubs_result() {
        use std::sync::atomic::Ordering::SeqCst;
        for finishes in [true, false] {
            let instance = TaskInstance::new();
            let mut rig = Rig::new().await.with_instance(&instance);
            rig.send_user_message("earlier", "hello").await;
            rig.until_idle().await;
            let accepted = rig.turn_event("turn:1", "state_changed", false, 1, 1);
            assert_eq!(rig.deliver(&accepted).await, attached(false, true));
            let mcp = rig.state.deps.mcp.clone().unwrap();
            mcp.stop_remote_tasks().await;
            rig.engine().shutdown().await;
            drop((mcp, rig.state));

            instance.removed.store(true, SeqCst);
            let calls = instance.calls();
            rig = Rig::open(rig.dir, false).await.with_instance(&instance);
            rig.state.deps.mcp.as_ref().unwrap().start_remote_tasks();
            for _ in 0..500 {
                if instance.refused.load(SeqCst) >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            let row = rig.subagents().await.remove(0);
            assert!(row["result"].is_null(), "{row}");

            assert_eq!(rig.deliver(&accepted).await, attached(false, true));
            if finishes {
                let mut ended = finished(&rig, "turn:1:end", 2, 1, "completed");
                ended["task"]["finishedAgent"]["attach"] = json!(true);
                for _ in 0..2 {
                    assert_eq!(rig.deliver(&ended).await, answer(false));
                }
            }
            let mut merged = sequenced(rig.merged("m:1", true), 3);
            merged["task"]["pullRequest"] = Value::Null;
            assert_eq!(rig.deliver(&merged).await, answer(true));
            rig.wait_settled().await;
            let rows = rig.subagents().await;
            assert_eq!(rows.len(), 1);
            let status = if finishes { "completed" } else { "interrupted" };
            assert_eq!(rows[0]["status"], status);
            let heard = usize::from(finishes);
            assert_eq!(rig.heard("Summary of turn 1.").await, heard);
            assert_eq!(rig.heard("Delegated task").await, heard, "no other wake");
            assert_eq!(rig.heard("Neither a link here").await, 0);
            assert!(rig.engine().open_remote_tasks(10).await.unwrap().is_empty());
            assert_eq!(instance.calls(), calls, "nothing reached the instance");
        }
    }

    /// The follower told the end already, or the thread never had the turn: a result changes
    /// nothing. One that names no status is refused.
    #[tokio::test]
    async fn a_result_the_thread_has_already_or_never_asked_for_wakes_nobody() {
        let instance = TaskInstance::new();
        let rig = Rig::new().await.with_instance(&instance);
        let ready = rig.turn_event("ready:1", "instance_ready", true, 1, 1);
        rig.deliver(&ready).await;
        instance.ended.add_permits(1);
        rig.until_heard("Summary of turn 1.").await;
        rig.until_idle().await;
        for (sequence, run) in [(2, 1), (3, 2)] {
            let event = finished(&rig, &format!("end:{run}"), sequence, run, "completed");
            assert_eq!(rig.deliver(&event).await, answer(false));
        }
        assert_eq!(rig.heard("Summary of turn").await, 1);
        assert_eq!(rig.subagents().await.len(), 1);
        let odd = finished(&rig, "end:3", 4, 1, "asleep");
        assert_eq!(
            rig.deliver(&odd).await,
            (400, json!({"reason": "invalid_event"}))
        );
    }

    /// Orbit does not list its environments when the turn is told. The delivery fails, so the
    /// Hub sends it again, and the wake it carried is not posted twice.
    #[tokio::test]
    async fn a_turn_told_while_orbit_lists_nothing_is_attached_by_the_retry() {
        use std::sync::atomic::Ordering::SeqCst;
        let instance = TaskInstance::new();
        let rig = Rig::new().await.with_instance(&instance);
        instance.unlisted.store(true, SeqCst);
        let ready = rig.turn_event("ready:1", "instance_ready", true, 1, 1);
        assert_eq!(rig.deliver(&ready).await.0, 500);
        assert!(rig.subagents().await.is_empty());
        instance.unlisted.store(false, SeqCst);
        assert_eq!(rig.deliver(&ready).await, attached(false, true));
        instance.unlisted.store(true, SeqCst);
        let again = rig.turn_event("s:2", "state_changed", false, 2, 1);
        assert_eq!(rig.deliver(&again).await, attached(false, true));
        assert_eq!(rig.subagents().await.len(), 1);
        assert_eq!(rig.heard("instance_ready").await, 1);
    }

    /// The outage began before the owner's first wake, and that wake is no longer due. The thread
    /// has no run, but it gets the turn, and the turn's summary starts its first one.
    #[tokio::test]
    async fn a_new_owner_without_a_run_still_gets_the_turn_and_its_summary() {
        let instance = TaskInstance::new();
        let rig = Rig::new().await.with_instance(&instance);
        let accepted = rig.turn_event("turn:1", "state_changed", false, 1, 1);
        for _ in 0..2 {
            assert_eq!(rig.deliver(&accepted).await, attached(false, true));
        }
        assert!(
            rig.projection().await["runs"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let rows = rig.subagents().await;
        assert_eq!(rows.len(), 1);
        assert!(rows[0]["runId"].is_null());
        // The Hub's outcome follows at once, and its wake starts a run of its own.
        let mut checked = sequenced(rig.event("check:1", "implement_finished", true), 2);
        checked["task"]["gate"] = Value::Null;
        checked["task"]["pullRequest"] = Value::Null;
        assert_eq!(rig.deliver(&checked).await, answer(true));
        instance.ended.add_permits(1);
        rig.until_heard("Summary of turn 1.").await;
        rig.until_idle().await;
        assert_eq!(rig.heard("Summary of turn 1.").await, 1);
        assert_eq!(rig.heard("implement_finished").await, 1);
        let rows = rig.subagents().await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["status"], "completed");
    }

    /// The owner works when the Hub's outcomes come in. None takes back another that still holds.
    /// A newer one of its kind does, and a gate that is over is replaced as before.
    #[tokio::test]
    async fn outcomes_that_still_hold_wait_side_by_side_behind_a_busy_owner() {
        let rig = Rig::new().await.with_mcp();
        rig.send_user_message("active", "hang").await;
        rig.wait_provider_turn_running().await;
        let event = |key: &str, kind: &str, sequence: u64, gate: Value| {
            let mut event = sequenced(rig.event(key, kind, true), sequence);
            event["task"]["gate"] = gate;
            event["task"]["pullRequest"] = Value::Null;
            event
        };
        let outcomes = [
            ("gate:1", "review_finished", json!("review_finished")),
            ("check:1", "implement_finished", Value::Null),
            ("pr:1", "pr_published", Value::Null),
            ("pr:2", "pr_published", Value::Null),
            (
                "gate:2",
                "post_publish_attention",
                json!("post_publish_attention"),
            ),
        ];
        for (sequence, (key, kind, gate)) in (1..).zip(outcomes) {
            let event = event(key, kind, sequence, gate);
            assert_eq!(rig.deliver(&event).await, answer(true), "{key}");
        }
        let projection = rig.projection().await;
        let waiting: Vec<String> = projection["runs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|run| run["status"] == "queued")
            .map(|run| {
                let messages = projection["messages"].as_array().unwrap();
                let message = messages.iter().find(|m| m["id"] == run["userMessageId"]);
                let text = message.unwrap()["text"].as_str().unwrap();
                text.lines().next().unwrap().to_owned()
            })
            .collect();
        assert_eq!(
            waiting,
            [
                "Orbit task ACME-3 · implement_finished",
                "Orbit task ACME-3 · pr_published",
                "Orbit task ACME-3 · post_publish_attention"
            ]
        );
        // The task leaves the thread: nothing about it waits any more.
        let mut over = sequenced(rig.event("over", "owner_unbound", false), 9);
        over["task"]["pullRequest"] = Value::Null;
        rig.deliver(&over).await;
        let runs = rig.projection().await["runs"].clone();
        let mut runs = runs.as_array().unwrap().iter();
        assert!(runs.all(|run| run["status"] != "queued"));
    }

    /// The outage covers the review, the park and the merge, and the task instance is gone when
    /// the owner's server is back. The turn and its result arrive all the same, before the thread
    /// settles. Nothing is asked of an environment that is not there, and one that the Hub only
    /// says is at work stays refused.
    #[tokio::test]
    async fn a_result_arrives_after_its_task_instance_is_gone() {
        for busy in [false, true] {
            let instance = TaskInstance::new();
            let rig = Rig::new().await.with_instance(&instance);
            let text = if busy { "hang" } else { "hello" };
            rig.send_user_message("earlier", text).await;
            if busy {
                rig.wait_provider_turn_running().await;
            } else {
                rig.until_idle().await;
            }
            let gone = |mut event: Value| {
                for field in ["activeAgent", "finishedAgent"] {
                    if event["task"][field].is_object() {
                        event["task"][field]["environmentId"] = json!("env-gone");
                    }
                }
                event
            };
            let accepted = gone(rig.turn_event("turn:1", "state_changed", false, 1, 1));
            assert_eq!(rig.deliver(&accepted).await, attached(false, false));
            assert!(rig.subagents().await.is_empty(), "it cannot be followed");
            let mut ended = gone(finished(&rig, "turn:1:end", 2, 1, "completed"));
            ended["task"]["finishedAgent"]["attach"] = json!(true);
            for _ in 0..2 {
                assert_eq!(rig.deliver(&ended).await, answer(false));
            }
            let mut merged = sequenced(rig.merged("m:1", true), 3);
            merged["task"]["pullRequest"] = Value::Null;
            assert_eq!(rig.deliver(&merged).await, answer(true));
            let rows = rig.subagents().await;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["status"], "completed");
            assert_eq!(rows[0]["result"], "Summary of turn 1.");
            assert!(rig.engine().open_remote_tasks(10).await.unwrap().is_empty());
            if busy {
                rig.on_thread("run.interrupt", "free", json!({"runId": "run:t1:1"}))
                    .await;
            }
            rig.wait_settled().await;
            assert_eq!(rig.heard("Summary of turn 1.").await, 1, "busy: {busy}");
            assert!(instance.calls().is_empty(), "{:?}", instance.calls());
        }
    }
}

#[path = "orbit_owner_thread_tests.rs"]
mod owner_thread;
