use super::*;
use conn_provider::{BoxFuture, OpenSessionInput, OpenedSession, Provider, ProviderResult};

pub(super) const PATH: &str = "/api/orbit/tasks/owner-thread";
const ID: &str = "orbit-task-owner:550e8400-e29b-41d4-a716-446655440000";

struct Catalog {
    id: conn_contract::ProviderInstanceId,
    enabled: bool,
}

impl Provider for Catalog {
    fn instance_id(&self) -> &conn_contract::ProviderInstanceId {
        &self.id
    }
    fn driver(&self) -> &str {
        "codex"
    }
    fn capabilities(&self) -> BoxFuture<'_, ProviderResult<conn_contract::ProviderCapabilities>> {
        unreachable!("an idle owner needs no session")
    }
    fn open_session(&self, _: OpenSessionInput) -> BoxFuture<'_, ProviderResult<OpenedSession>> {
        unreachable!("an idle owner must not start a session")
    }
    fn server_provider_entry(&self, _: &str) -> Option<Value> {
        Some(json!({
            "instanceId": self.id, "enabled": self.enabled, "driver": self.driver(),
            "models": [{"slug":"gpt-5.4", "capabilities":{"optionDescriptors":[
                {"type":"select","id":"reasoningEffort","options":[{"id":"high"}]}
            ]}}]
        }))
    }
}

async fn setup() -> (Rig, Value) {
    let rig = Rig::open_with_providers(
        TempDir::new(),
        false,
        vec![
            Arc::new(Catalog {
                id: "codex".into(),
                enabled: true,
            }),
            Arc::new(Catalog {
                id: "off".into(),
                enabled: false,
            }),
        ],
    )
    .await;
    let body = json!({
        "environmentId": rig.body["environmentId"], "requestId":"550E8400-E29B-41D4-A716-446655440000",
        "title":"  ACME-3: Fix the menu  ", "model":{"instanceId":"codex","model":"gpt-5.4","effort":"high"}
    });
    (rig, body)
}

impl Rig {
    async fn owner(&self, body: &Value) -> (u16, Value) {
        self.post_body(PATH, SUBJECT, OPERATE, body).await
    }
}

#[tokio::test]
async fn requires_the_agent_prompt_session_for_this_environment() {
    let (rig, mut body) = setup().await;
    assert_eq!(rig.post_token(PATH, Some("wrong"), &body).await.0, 401);
    for (subject, scope, status) in [
        ("", OPERATE, 401),
        ("orbit-agent-conn-observe", OPERATE, 403),
        (SUBJECT, "orchestration:read", 403),
    ] {
        assert_eq!(rig.post_body(PATH, subject, scope, &body).await.0, status);
    }
    body["environmentId"] = json!("foreign");
    assert_eq!(
        rig.owner(&body).await,
        (409, json!({"reason":"environment_mismatch"}))
    );
}

#[tokio::test]
async fn creates_one_idle_scratch_owner_and_replays_without_the_original_catalog() {
    let (rig, mut body) = setup().await;
    assert_eq!(
        rig.owner(&body).await,
        (200, json!({"threadId": ID, "created":true}))
    );
    rig.state.deps.providers.replace(vec![]);
    body["requestId"] = json!("550e8400-e29b-41d4-a716-446655440000");
    assert_eq!(
        rig.owner(&body).await,
        (200, json!({"threadId": ID, "created":false}))
    );
    let shell = rig.engine().shell_snapshot().await.unwrap();
    assert_eq!(shell["threads"].as_array().unwrap().len(), 1);
    let projection = rig.engine().get_thread_projection(ID.into()).await.unwrap();
    let thread = &projection["thread"];
    let scratch = rig
        .engine()
        .call("projects.ensureScratch", json!({}))
        .await
        .unwrap();
    assert_eq!(thread["projectId"], scratch["projectId"]);
    assert!(
        shell["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == thread["projectId"] && p["title"] == "No project")
    );
    assert_eq!(thread["title"], "ACME-3: Fix the menu");
    assert_eq!(thread["runtimeMode"], "full-access");
    assert_eq!(thread["interactionMode"], "default");
    assert_eq!(
        thread["modelSelection"],
        json!({
            "instanceId":"codex", "model":"gpt-5.4","options":[{"id":"reasoningEffort","value":"high"}]
        })
    );
    for field in ["messages", "runs", "turnItems"] {
        assert_eq!(projection[field], json!([]), "{field}");
    }
}

#[tokio::test]
async fn simultaneous_creates_return_one_receipt_and_respect_explicit_modes() {
    let (rig, mut body) = setup().await;
    body["runtimeMode"] = json!("auto");
    body["interactionMode"] = json!("plan");
    body["model"].as_object_mut().unwrap().remove("effort");
    let (a, b) = tokio::join!(rig.owner(&body), rig.owner(&body));
    let replies = [a, b];
    for created in [true, false] {
        assert!(
            replies.contains(&(200, json!({"threadId":ID,"created":created}))),
            "{replies:?}"
        );
    }
    let projection = rig.engine().get_thread_projection(ID.into()).await.unwrap();
    assert_eq!(projection["thread"]["runtimeMode"], "auto");
    assert_eq!(projection["thread"]["interactionMode"], "plan");
    assert!(projection["thread"]["modelSelection"]["options"].is_null());
}

#[tokio::test]
async fn refuses_invalid_fields_or_unavailable_selections_before_creation() {
    let (rig, body) = setup().await;
    for (pointer, value, reason) in [
        ("/requestId", json!(""), "invalid_request"),
        (
            "/requestId",
            json!("550e8400e29b41d4a716446655440000"),
            "invalid_request",
        ),
        (
            "/requestId",
            json!("550e8400-e29b-41d4-a716-44665544000z"),
            "invalid_request",
        ),
        ("/requestId", json!("x".repeat(512)), "invalid_request"),
        ("/title", json!("   "), "invalid_request"),
        ("/title", json!("x".repeat(257)), "invalid_request"),
        ("/title", json!("title\n"), "invalid_request"),
        ("/runtimeMode", json!("invalid"), "invalid_request"),
        ("/interactionMode", json!("invalid"), "invalid_request"),
        ("/model/instanceId", json!(" codex"), "invalid_request"),
        ("/model/model", json!(""), "invalid_request"),
        ("/model/model", json!("gpt\t5"), "invalid_request"),
        ("/model/model", json!("unlisted"), "model_refused"),
        ("/model/instanceId", json!("off"), "model_refused"),
        ("/model/effort", json!("extreme"), "effort_refused"),
    ] {
        let mut request = body.clone();
        let (parent, field) = pointer.rsplit_once('/').unwrap();
        request.pointer_mut(parent).unwrap()[field] = value;
        let (status, reply) = rig.owner(&request).await;
        assert_eq!(status, 400, "{pointer} {reply}");
        assert_eq!(reply["reason"], reason, "{pointer}");
        assert!(!reply["message"].as_str().unwrap().is_empty());
    }
    assert_eq!(
        rig.engine().shell_snapshot().await.unwrap()["threads"],
        json!([])
    );
}

#[tokio::test]
async fn scratch_policy_can_refuse_a_listed_instance() {
    let (rig, body) = setup().await;
    let scratch = rig
        .engine()
        .call("projects.ensureScratch", json!({}))
        .await
        .unwrap();
    let project = scratch["projectId"].as_str().unwrap();
    rig.state.deps.environment.as_ref().unwrap().settings.update_server(json!({
        "projectSettingsOverrides": {project: {"providerInstances": {"codex": {"enabled":false}}}}
    })).unwrap();
    let (status, reply) = rig.owner(&body).await;
    assert_eq!(status, 400);
    assert_eq!(reply["reason"], "model_refused");
    assert_eq!(
        rig.engine().shell_snapshot().await.unwrap()["threads"],
        json!([])
    );
}

#[tokio::test]
async fn a_deleted_owner_is_not_a_successful_replay() {
    let (rig, body) = setup().await;
    assert_eq!(rig.owner(&body).await.0, 200);
    rig.engine()
        .dispatch(
            from_json(json!({
                "type":"thread.delete","commandId":"delete","threadId":ID
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    rig.state.deps.providers.replace(vec![]);
    let (status, reply) = rig.owner(&body).await;
    assert_eq!(status, 400);
    assert_eq!(reply["reason"], "model_refused");
}

#[tokio::test]
async fn an_archived_owner_refuses_replay_with_thread_archived() {
    let (rig, body) = setup().await;
    assert_eq!(
        rig.owner(&body).await,
        (200, json!({"threadId": ID, "created": true}))
    );
    rig.engine()
        .dispatch(
            from_json(json!({
                "type": "thread.archive",
                "commandId": "archive",
                "threadId": ID
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    rig.state.deps.providers.replace(vec![]);
    let (status, reply) = rig.owner(&body).await;
    assert_eq!(status, 409);
    assert_eq!(reply["reason"], "thread_archived");
    assert!(!reply["message"].as_str().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn a_temporary_settings_load_failure_is_retryable_not_model_refused() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new();
    let settings_path = dir.0.join("settings.json");
    std::fs::write(&settings_path, "{}").unwrap();
    std::fs::set_permissions(&settings_path, std::fs::Permissions::from_mode(0o000)).unwrap();

    let rig = Rig::open_with_providers(
        dir,
        false,
        vec![Arc::new(Catalog {
            id: "codex".into(),
            enabled: true,
        })],
    )
    .await;
    let body = json!({
        "environmentId": rig.body["environmentId"],
        "requestId": "550E8400-E29B-41D4-A716-446655440000",
        "title": "ACME-3: Fix the menu",
        "model": {"instanceId": "codex", "model": "gpt-5.4", "effort": "high"}
    });
    assert!(
        rig.state
            .deps
            .environment
            .as_ref()
            .unwrap()
            .settings
            .needs_reload()
    );

    let (status, reply) = rig.owner(&body).await;
    assert_eq!(status, 500, "{reply}");
    assert_eq!(reply["reason"], "owner_thread_failed");
    assert_eq!(
        rig.engine().shell_snapshot().await.unwrap()["threads"],
        json!([])
    );

    std::fs::set_permissions(&settings_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        rig.owner(&body).await,
        (200, json!({"threadId": ID, "created": true}))
    );
}
