//! The extension switch over the API and MCP, with the test-only extensions `probe` and `probe-dependent`.

use crate::api::tests::HubRequests;
use axum::http::{Method, StatusCode};
use laravel::Application;
use serde_json::{Map, Value, json};

use crate::api::tests::{TestState, call, state};

#[path = "extensions_tests/tasks_dependencies.rs"]
mod tasks_dependencies;

#[path = "extensions_tests/model_families.rs"]
mod model_families;

#[path = "extensions_tests/tasks_insights.rs"]
mod tasks_insights;

#[path = "extensions_tests/tasks_merge.rs"]
mod tasks_merge;

#[path = "extensions_tests/tasks_runners.rs"]
mod tasks_runners;

#[path = "extensions_tests/unconfigured.rs"]
mod unconfigured;

#[path = "extensions_tests/upcloud.rs"]
mod upcloud;

const E: &str = "/api/v1/extensions";

/// The switch of the extension `slug` in an `extension:list` answer.
fn switch_of(list: &Value, slug: &str) -> Value {
    list["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == slug)
        .map(|e| e["enabled"].clone())
        .unwrap_or_else(|| panic!("{slug} is not listed"))
}

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

async fn switch(s: &TestState, slug: &str, verb: &str) -> (StatusCode, Value) {
    call(s, Method::POST, &format!("{E}/{slug}/{verb}"), None).await
}

async fn mcp(s: &TestState, method: &str, params: Value) -> Value {
    let res = s
        .app
        .request(Method::POST, "/mcp")
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .await;
    serde_json::from_str(&res.text()).unwrap()
}

async fn tool_names(s: &TestState) -> Vec<String> {
    mcp(s, "tools/list", json!({})).await["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect()
}

/// The text of a tool result, parsed, and whether it is an error.
async fn tool(s: &TestState, name: &str, arguments: Value) -> (Value, bool) {
    let reply = mcp(
        s,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
    .await;
    let result = &reply["result"];
    (
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap(),
        result["isError"].as_bool().unwrap(),
    )
}

const AI_ROUTER_PATH: &str = "/api/v1/ai-router";
const AI_ROUTER_BUCKET: &str = "orbit_ai_router_snapshot";
const COLLECTOR_PATH: &str = "/api/v1/usage";

/// The stored AI Router snapshot: its storage version, the highest catalog revision so far and the snapshot. None before
/// the takeover from NATS has ended.
async fn stored_snapshot() -> Option<(i64, i64, Option<Value>)> {
    let row = crate::db::sql(
        "SELECT version, last_catalog_revision, payload FROM ai_router_snapshots WHERE id = 1",
    )
    .unwrap()
    .select_one()
    .await
    .unwrap()?;
    let payload: Option<String> = row.try_get(2).unwrap();
    Some((
        row.try_get(0).unwrap(),
        row.try_get(1).unwrap(),
        payload.map(|raw| serde_json::from_str(&raw).unwrap()),
    ))
}

/// The stored snapshot, once `found` holds for its storage version and its content.
async fn snapshot_when(found: impl Fn(i64, &Value) -> bool) -> (i64, Value) {
    let wait = async {
        loop {
            if let Some((version, _, Some(snapshot))) = stored_snapshot().await
                && found(version, &snapshot)
            {
                return (version, snapshot);
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), wait)
        .await
        .expect("the snapshot is stored")
}

/// Replaces the stored snapshot behind the Hub's back. The highest revision stays.
async fn replace_snapshot(snapshot: &Value) {
    let rows = crate::db::sql(
        "UPDATE ai_router_snapshots SET payload = ?1, version = version + 1 WHERE id = 1",
    )
    .unwrap()
    .bind(snapshot.to_string())
    .update()
    .await
    .unwrap();
    assert_eq!(rows, 1, "the takeover has ended");
}

async fn ai_router_taken_over() {
    let wait = async {
        while stored_snapshot().await.is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), wait)
        .await
        .expect("the takeover from NATS ends");
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn documents_storage_routes_and_tools_share_the_switch_and_redaction(app: Application) {
    const PATH: &str = "/api/v1/project-document-storage";
    const SHOW: &str = "project-document-storage-show";
    const UPDATE: &str = "project-document-storage-update";
    let s = state(&app).await;
    let names = tool_names(&s).await;
    let update = json!({
        "endpoint": "https://user:password@s3.example.test",
        "region": "us-east-1",
        "bucket": "documents",
        "access_key_id": "documents-fixture-access-key",
        "secret_access_key": "documents-fixture-secret-key"
    });
    for (method, name, arguments) in [
        (Method::GET, SHOW, json!({})),
        (Method::PUT, UPDATE, update.clone()),
    ] {
        assert!(names.iter().all(|listed| listed != name));
        let body = (method == Method::PUT).then(|| arguments.clone());
        let (status, reply) = call(&s, method, PATH, body).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code(&reply), "extension.disabled");
        let (reply, is_error) = tool(&s, name, arguments).await;
        assert!(is_error);
        assert_eq!(reply["status"], 409);
        assert_eq!(code(&reply), "extension.disabled");
    }

    assert_eq!(switch(&s, "documents", "enable").await.0, StatusCode::OK);
    let listed = mcp(&s, "tools/list", json!({})).await;
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == SHOW));
    let schema = &tools.iter().find(|tool| tool["name"] == UPDATE).unwrap()["inputSchema"];
    assert_eq!(schema["properties"].as_object().unwrap().len(), 5);
    assert_eq!(schema["properties"]["access_key_id"]["writeOnly"], true);
    assert_eq!(schema["properties"]["secret_access_key"]["writeOnly"], true);

    let (status, http) = call(&s, Method::GET, PATH, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(http["data"]["configured"], false);
    assert_eq!(http["data"]["credentials_configured"], false);
    assert_eq!(http["data"]["pending_cleanup_count"], 0);
    let (mcp, is_error) = tool(&s, SHOW, json!({})).await;
    assert!(!is_error);
    assert_eq!(mcp, http);
    let (status, mut http) = call(&s, Method::PUT, PATH, Some(update.clone())).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(code(&http), "validation.failed");
    assert!(http["error"]["details"]["endpoint"].is_array());
    let (mcp, is_error) = tool(&s, UPDATE, update).await;
    assert!(is_error);
    http["status"] = json!(422);
    assert_eq!(mcp, http);

    let assert_redacted = |result: &Value| {
        let result = result.to_string();
        assert!(!result.contains("documents-fixture-access-key"));
        assert!(!result.contains("documents-fixture-secret-key"));
    };
    assert_redacted(&mcp);
    let activities = crate::db::activities::list(
        &crate::db::activities::Filter {
            command: Some("project:document-storage:update"),
            ..Default::default()
        },
        10,
    )
    .await
    .unwrap();
    assert_eq!(activities.len(), 4);
    for activity in activities {
        assert!(activity.properties["input"].is_null());
        assert_redacted(&json!(activity));
    }
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn project_documents_routes_tools_and_destroy_share_the_tree(app: Application) {
    const PATH: &str = "/api/v1/projects/library/documents";
    let s = state(&app).await;
    let (status, project) = call(
        &s,
        Method::POST,
        "/api/v1/projects",
        Some(json!({"slug":"library", "type":"generic"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let project = project["data"]["id"].as_i64().unwrap();
    let (status, disabled) = call(&s, Method::GET, PATH, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&disabled), "extension.disabled");
    assert_eq!(switch(&s, "documents", "enable").await.0, StatusCode::OK);
    let listed = tool_names(&s).await;
    for verb in [
        "create",
        "list",
        "show",
        "read",
        "download",
        "update",
        "write",
        "version-list",
        "restore-version",
    ] {
        assert!(listed.contains(&format!("project-document-{verb}")));
    }

    let (status, root) = call(
        &s,
        Method::POST,
        PATH,
        Some(json!({"kind":"folder", "name":"notes"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{root}");
    let root = root["data"]["id"].as_i64().unwrap();
    let (child, error) = tool(
        &s,
        "project-document-create",
        json!({"project":"library", "kind":"folder", "name":"design", "parent_id":root}),
    )
    .await;
    assert!(!error, "{child}");
    let child = child["data"]["id"].as_i64().unwrap();
    let entry_path = format!("{PATH}/{child}");
    let (body, error) = tool(
        &s,
        "project-document-show",
        json!({"project":"library", "entry":child}),
    )
    .await;
    assert!(!error, "{body}");
    assert_eq!(body["data"]["path"], "notes/design");
    assert!(
        body["data"].get("link").is_none(),
        "folders omit link: {body}"
    );
    // Numeric project IDs resolve to the same project and canonical slug.
    let (status, by_id) = call(
        &s,
        Method::GET,
        &format!("/api/v1/projects/{project}/documents/{child}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{by_id}");
    assert_eq!(by_id["data"]["id"], child);
    assert_eq!(by_id["data"]["path"], "notes/design");
    let (status, body) = call(&s, Method::GET, &format!("{PATH}?parent_id={root}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (mcp, error) = tool(
        &s,
        "project-document-list",
        json!({"project":"library", "parent_id":root}),
    )
    .await;
    assert!(!error, "{mcp}");
    assert_eq!(mcp, body);
    for verb in ["read", "download", "version-list"] {
        let (body, error) = tool(
            &s,
            &format!("project-document-{verb}"),
            json!({"project":"library", "entry":child}),
        )
        .await;
        assert!(error, "{body}");
        assert_eq!(code(&body), "project_documents.not_file");
    }
    let (moved, error) = tool(
        &s,
        "project-document-update",
        json!({"project":"library", "entry":child, "expected_revision":1, "parent_id":null}),
    )
    .await;
    assert!(!error, "{moved}");
    assert_eq!(moved["data"]["path"], "design");
    assert_eq!(moved["data"]["revision"], 2);
    let (status, listed) = call(&s, Method::GET, &format!("{PATH}?limit=1"), None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["data"][0]["path"], "design");
    let cursor = listed["meta"]["next_cursor"].as_str().unwrap();
    let (status, second) = call(
        &s,
        Method::GET,
        &format!("{PATH}?limit=1&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["data"][0]["path"], "notes");
    assert!(second["meta"]["next_cursor"].is_null());

    assert_eq!(switch(&s, "documents", "disable").await.0, StatusCode::OK);
    let (status, removed) = call(&s, Method::DELETE, "/api/v1/projects/library", None).await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    let remaining =
        crate::db::sql("SELECT count(*) FROM project_document_entries WHERE project_id = ?1")
            .unwrap()
            .bind(project)
            .scalar::<i64>()
            .await
            .unwrap();
    assert_eq!(remaining, Some(0));
    assert_eq!(switch(&s, "documents", "enable").await.0, StatusCode::OK);
    let (status, missing) = call(&s, Method::GET, &entry_path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn project_document_bodies_over_two_mib_reach_the_handler(app: Application) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let s = state(&app).await;
    seed_document_versions(&s).await;
    let encoded = STANDARD.encode(vec![0; 1600 * 1024]);
    assert!(encoded.len() > 2 * 1024 * 1024);
    for (method, path, body) in [
        (
            Method::POST,
            "/api/v1/projects/library/documents",
            json!({"kind":"file", "name":"large.bin", "content_base64":encoded}),
        ),
        (
            Method::PUT,
            "/api/v1/projects/library/documents/1/content",
            json!({"expected_version":20, "content_base64":encoded}),
        ),
    ] {
        let (status, reply) = call(&s, method, path, Some(body)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}: {reply}");
        assert_eq!(code(&reply), "project_documents.storage_not_configured");
    }
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn project_document_bodies_over_max_request_are_refused_before_the_handler(app: Application) {
    let s = state(&app).await;
    seed_document_versions(&s).await;
    // 14 MiB exceeds the base64 allowance for 10 MiB plus 64 KiB of JSON metadata.
    let body = json!({"content_base64":"A".repeat(14 * 1024 * 1024)});
    for (method, path) in [
        (Method::POST, "/api/v1/projects/library/documents"),
        (Method::PUT, "/api/v1/projects/library/documents/1/content"),
    ] {
        let reply = app.request(method, path).json(&body).await;
        assert_eq!(reply.status(), StatusCode::PAYLOAD_TOO_LARGE, "{path}");
        // The Hub wraps framework errors in its generic API envelope.
        reply.assert_json(json!({"error": {"code": "bad_request"}}));
    }
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn project_documents_search_archive_restore_and_destroy_share_http_and_mcp(app: Application) {
    const PATH: &str = "/api/v1/projects/library/documents";
    let s = state(&app).await;
    let (status, project) = call(
        &s,
        Method::POST,
        "/api/v1/projects",
        Some(json!({"slug":"library", "type":"generic"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    assert_eq!(switch(&s, "documents", "enable").await.0, StatusCode::OK);
    let (status, parent) = call(
        &s,
        Method::POST,
        PATH,
        Some(json!({"kind":"folder", "name":"atlas"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{parent}");
    let parent = parent["data"]["id"].as_i64().unwrap();
    let (status, child) = call(
        &s,
        Method::POST,
        PATH,
        Some(json!({"kind":"folder", "name":"maps", "parent_id": parent})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{child}");
    let child = child["data"]["id"].as_i64().unwrap();

    let root = format!("{PATH}/{parent}");
    let (status, archived) = call(
        &s,
        Method::POST,
        &format!("{root}/archive"),
        Some(json!({"expected_revision":1})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{archived}");
    assert_eq!(archived["data"]["revision"], 2);
    assert_eq!(archived["data"]["is_archived"], true);
    for path in [
        PATH.to_owned(),
        format!("{PATH}?parent_id={parent}"),
        format!("{PATH}/search?q=maps"),
    ] {
        let (status, reply) = call(&s, Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["data"], json!([]));
    }
    let (found, error) = tool(
        &s,
        "project-document-search",
        json!({"project":"library", "q":"maps", "state":"archived"}),
    )
    .await;
    assert!(!error, "{found}");
    assert_eq!(found["data"][0]["id"], child);
    assert!(found["data"][0]["archived_at"].is_null());
    assert_eq!(found["data"][0]["is_archived"], true);

    for (entry, revision, expected) in [
        (parent, 1, "project_documents.revision_conflict"),
        (child, 1, "project_documents.archived"),
    ] {
        let (reply, error) = tool(
            &s,
            "project-document-restore",
            json!({"project":"library", "entry":entry, "expected_revision":revision}),
        )
        .await;
        assert!(error, "{reply}");
        assert_eq!(code(&reply), expected);
    }
    let (restored, error) = tool(
        &s,
        "project-document-restore",
        json!({"project":"library", "entry":parent, "expected_revision":2}),
    )
    .await;
    assert!(!error, "{restored}");
    assert_eq!(restored["data"]["revision"], 3);
    let (status, found) = call(&s, Method::GET, &format!("{PATH}/search?q=maps"), None).await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!(found["data"][0]["id"], child);
    assert_eq!(found["data"][0]["is_archived"], false);

    let (status, reply) = call(
        &s,
        Method::DELETE,
        &root,
        Some(json!({"expected_revision":3})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(code(&reply), "project_documents.folder_not_empty");
    let (removed, error) = tool(
        &s,
        "project-document-destroy",
        json!({"project":"library", "entry":parent, "expected_revision":3, "recursive":true}),
    )
    .await;
    assert!(!error, "{removed}");
    assert_eq!(
        removed["data"],
        json!({"id":parent, "removed":true, "cleanup_pending":false})
    );
    let (status, found) = call(
        &s,
        Method::GET,
        &format!("{PATH}/search?q=maps&state=all"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!(found["data"], json!([]));
}

async fn seed_document_versions(s: &TestState) {
    assert_eq!(switch(s, "documents", "enable").await.0, StatusCode::OK);
    let (status, project) = call(
        s,
        Method::POST,
        "/api/v1/projects",
        Some(json!({"slug":"library", "type":"generic"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    crate::db::transaction(async |tx| {
        tx.query(
            "INSERT INTO project_document_entries
                  (id, project_id, kind, name, revision, current_version_id, created_at, updated_at)
                  VALUES (1, ?1, 'file', 'notes.txt', 2, 20, 't', 't')",
        )
        .bind(project["data"]["id"].as_i64().unwrap())
        .insert()
        .await?;
        tx.query(
            "INSERT INTO project_document_versions
                  (id, entry_id, number, media_type, size_bytes, sha256, storage_key, created_at)
                  VALUES (10, 1, 1, 'text/plain', 0, 'old', 'old-key', 't'),
                         (20, 1, 2, 'text/plain', 0, ?1, 'current-key', 't')",
        )
        .bind("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        .insert()
        .await?;
        Ok(())
    })
    .await
    .unwrap();
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn project_documents_version_routes_share_http_and_mcp_preconditions(app: Application) {
    const ENTRY: &str = "/api/v1/projects/library/documents/1";
    let s = state(&app).await;
    seed_document_versions(&s).await;

    let history_path = format!("{ENTRY}/versions");
    let (status, history) = call(&s, Method::GET, &history_path, None).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert_eq!(history["data"][0]["id"], 20);
    assert_eq!(history["data"][1]["id"], 10);
    let (mcp, error) = tool(
        &s,
        "project-document-version-list",
        json!({"project":"library", "entry":1}),
    )
    .await;
    assert!(!error, "{mcp}");
    assert_eq!(mcp, history);

    let content_path = format!("{ENTRY}/content");
    let send = |etag: &'static str| {
        s.app
            .request(Method::PUT, &content_path)
            .header("if-match", etag)
            .json(json!({"content_text":""}))
    };
    let stale = send("\"10\"").await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let stale: Value = serde_json::from_str(&stale.text()).unwrap();
    assert_eq!(code(&stale), "project_documents.version_conflict");
    let current = send("\"20\"").await;
    assert_eq!(current.status(), StatusCode::OK, "{}", current.text());
    assert_eq!(current.header("etag"), Some("\"20\""));
    let (mcp, error) = tool(
        &s,
        "project-document-write",
        json!({"project":"library", "entry":1, "expected_version":10, "content_text":"draft"}),
    )
    .await;
    assert!(error, "{mcp}");
    assert_eq!(mcp["status"], 409);
    assert_eq!(mcp["error"], stale["error"]);

    let (mcp, error) = tool(
        &s,
        "project-document-restore-version",
        json!({"project":"library", "entry":1, "expected_revision":1, "version_id":10}),
    )
    .await;
    assert!(error, "{mcp}");
    assert_eq!(mcp["status"], 409);
    assert_eq!(code(&mcp), "project_documents.revision_conflict");
}

/// `media_type` on `project:document:create` and `:write`. Without storage a request that would store a body ends at
/// `project_documents.storage_not_configured`, past every check of its input.
#[laravel::test(app = crate::app::testing_mcp)]
async fn project_document_media_types_are_checked_before_storage(app: Application) {
    const PATH: &str = "/api/v1/projects/library/documents";
    const CONTENT: &str = "/api/v1/projects/library/documents/1/content";
    let s = state(&app).await;
    seed_document_versions(&s).await;
    let create = async |body: Value| {
        let mut body = body;
        body["kind"] = json!("file");
        body["name"] = json!("typed");
        call(&s, Method::POST, PATH, Some(body)).await
    };
    let write = async |body: Value| {
        let mut body = body;
        body["expected_version"] = json!(20);
        call(&s, Method::PUT, CONTENT, Some(body)).await
    };

    let markdown = json!({"content_text": "", "media_type": "text/markdown"});
    let image = json!({"content_base64": "AAE=", "media_type": "image/png"});
    for body in [&markdown, &image] {
        // The stored file is empty text/plain, so another type is a new version even with the same bytes.
        for (status, reply) in [create(body.clone()).await, write(body.clone()).await] {
            assert_eq!(status, StatusCode::CONFLICT, "{body}: {reply}");
            assert_eq!(code(&reply), "project_documents.storage_not_configured");
        }
    }
    // Its own type changes nothing, so the write needs no storage.
    let (status, same) = write(json!({"content_text": "", "media_type": "text/plain"})).await;
    assert_eq!(status, StatusCode::OK, "{same}");
    assert_eq!(same["data"]["current_version"]["id"], 20);
    assert_eq!(same["data"]["current_version"]["media_type"], "text/plain");

    for media_type in [
        "markdown",
        "text/",
        "Text/Markdown",
        "text/markdown; charset=utf-8",
        &format!("text/{}", "a".repeat(123)),
    ] {
        let body = json!({"content_text": "", "media_type": media_type});
        for (status, reply) in [create(body.clone()).await, write(body.clone()).await] {
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{media_type}: {reply}"
            );
            assert_eq!(code(&reply), "validation.failed", "{media_type}");
            assert!(
                reply["error"]["details"]["media_type"].is_array(),
                "{reply}"
            );
        }
    }
    // Text content takes only the types that can be edited inline.
    let body = json!({"content_text": "", "media_type": "image/png"});
    for (status, reply) in [create(body.clone()).await, write(body).await] {
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
        assert_eq!(code(&reply), "project_documents.not_editable");
    }
    let folder = json!({"kind": "folder", "name": "typed", "media_type": "text/plain"});
    let (status, reply) = call(&s, Method::POST, PATH, Some(folder)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    assert!(reply["error"]["details"]["kind"].is_array(), "{reply}");

    let (_, listed) = call(&s, Method::GET, PATH, None).await;
    assert_eq!(listed["data"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed["data"][0]["revision"], 2);
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn project_documents_http_accepts_a_project_node_grant(app: Application) {
    let s = state(&app).await;
    assert_eq!(switch(&s, "documents", "enable").await.0, StatusCode::OK);
    let (status, project) = call(
        &s,
        Method::POST,
        "/api/v1/projects",
        Some(json!({"slug":"library", "type":"generic"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let project = project["data"]["id"].as_i64().unwrap();
    let now = chrono::Utc::now();
    for node in ["operator", "alpha", "beta"] {
        crate::db::insert_node(node, "ssh.example.com", &[], now)
            .await
            .unwrap();
    }
    let peer = [10, 44, 0, 40];
    crate::db::access::set_address("operator", Some("10.44.0.40"))
        .await
        .unwrap();
    for node in ["alpha", "beta"] {
        crate::db::sql(
            "INSERT INTO instances (project_id, node, name, status, created_at, updated_at)
                        VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), ?2, 'active', ?3, ?3)",
        )
        .unwrap()
        .bind(project)
        .bind(node)
        .bind(crate::db::ts(now))
        .insert()
        .await
        .unwrap();
    }
    let request = || app.get("/api/v1/projects/library/documents").with_ip(peer);
    assert_eq!(request().await.status(), StatusCode::FORBIDDEN);
    let rpc = || {
        app.post("/mcp").with_ip(peer).json(json!({
            "jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{
                "name":"project-document-list", "arguments":{"project":"library"}
            }
        }))
    };
    assert_eq!(rpc().await.status(), StatusCode::FORBIDDEN);

    crate::db::access::add_grant("operator", "beta", now)
        .await
        .unwrap();
    assert_eq!(request().await.status(), StatusCode::OK);
    // MCP's connection still requires its usual Hub grant before dispatching tools.
    assert_eq!(rpc().await.status(), StatusCode::FORBIDDEN);
    crate::db::access::add_grant("operator", crate::api::tests::SERVING_NODE, now)
        .await
        .unwrap();
    let allowed: Value = serde_json::from_str(&rpc().await.text()).unwrap();
    assert_eq!(allowed["result"]["isError"], false, "{allowed}");
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn ai_router_routes_and_tools_refuse_while_disabled(app: Application) {
    let s = state(&app).await;
    let names = tool_names(&s).await;
    for (method, path, name, arguments) in [
        (Method::POST, AI_ROUTER_PATH, "ai-router-setup", json!({})),
        (
            Method::DELETE,
            AI_ROUTER_PATH,
            "ai-router-destroy",
            json!({}),
        ),
        (Method::GET, AI_ROUTER_PATH, "ai-router-status", json!({})),
        (
            Method::GET,
            "/api/v1/ai-router/providers",
            "ai-router-provider-list",
            json!({}),
        ),
        (
            Method::GET,
            "/api/v1/ai-router/providers/codex",
            "ai-router-provider-show",
            json!({"provider": "codex"}),
        ),
        (
            Method::GET,
            "/api/v1/ai-router/models",
            "ai-router-model-list",
            json!({}),
        ),
        (
            Method::POST,
            "/api/v1/ai-router/accounts/codex-1/enable",
            "ai-router-account-enable",
            json!({"account": "codex-1"}),
        ),
        (
            Method::POST,
            "/api/v1/ai-router/accounts/codex-1/disable",
            "ai-router-account-disable",
            json!({"account": "codex-1"}),
        ),
    ] {
        assert!(!names.iter().any(|listed| listed == name));
        let (status, body) = call(&s, method, path, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code(&body), "extension.disabled");
        let (body, is_error) = tool(&s, name, arguments).await;
        assert!(is_error);
        assert_eq!(body["status"], 409);
        assert_eq!(code(&body), "extension.disabled");
    }
    let (status, body) = call(&s, Method::GET, COLLECTOR_PATH, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "extension.disabled");
    assert_eq!(switch(&s, "ai-router", "enable").await.0, StatusCode::OK);
    let listed = mcp(&s, "tools/list", json!({})).await;
    let tools = listed["result"]["tools"].as_array().unwrap();
    // Neither the task guard nor the Hub's own model relay is served any more, whatever the switch says.
    assert!(!tools.iter().any(|t| t["name"] == "ai-router-task-guard"));
    for (method, path) in [
        (Method::POST, "/api/v1/ai-router/task-guard"),
        (Method::GET, "/__orbit/ai-router/v1/models"),
        (Method::POST, "/__orbit/ai-router/v1/messages"),
    ] {
        let (status, _) = call(&s, method, path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    let schema = &tools
        .iter()
        .find(|t| t["name"] == "ai-router-setup")
        .unwrap()["inputSchema"];
    assert_eq!(
        schema["required"],
        json!(["cliproxy_management_key", "cliproxy_url"])
    );
    assert_eq!(schema["properties"].as_object().unwrap().len(), 3);
    assert!(tools.iter().any(|t| t["name"] == "ai-router-destroy"));
    for (name, required) in [
        ("ai-router-status", json!([])),
        ("ai-router-provider-list", json!([])),
        ("ai-router-provider-show", json!(["provider"])),
        ("ai-router-model-list", json!([])),
        ("ai-router-account-enable", json!(["account"])),
        ("ai-router-account-disable", json!(["account"])),
    ] {
        let schema = &tools.iter().find(|t| t["name"] == name).unwrap()["inputSchema"];
        assert_eq!(
            schema["required"].as_array().cloned().unwrap_or_default(),
            required.as_array().unwrap().as_slice()
        );
    }
    assert!(
        tools
            .iter()
            .all(|t| t["name"] != "ai-router-collector-snapshot")
    );
    let (status, body) = call(&s, Method::GET, AI_ROUTER_PATH, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["enabled"], false);
    assert_eq!(body["data"]["collected_at"], Value::Null);
    let (status, body) = call(&s, Method::GET, "/api/v1/ai-router/models", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "ai_router.disabled");
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_ai_router_http_and_mcp_share_the_snapshot_and_refresh_after_account_switches() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use axum::{
        Json, Router,
        extract::State,
        http::HeaderMap,
        routing::{get, patch, post},
    };
    const TOKEN: &str = "fixture-account-token";
    const KEY: &str = "fixture-management-key";
    const CLIENT: &str = "fixture-client-key";
    const AUTH_FILE: &str = "nick codex.json";

    fn authorized(headers: &HeaderMap) {
        assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
    }

    fn redacted(value: &Value) {
        let raw = value.to_string();
        for secret in [TOKEN, KEY, CLIENT, AUTH_FILE] {
            assert!(!raw.contains(secret));
        }
    }

    #[derive(Default)]
    struct Mock {
        disabled: AtomicBool,
        fail: AtomicBool,
    }
    let mock = std::sync::Arc::new(Mock::default());
    let router = Router::new()
        .route("/v8/management/credentials", get(|State(mock): State<std::sync::Arc<Mock>>, headers: HeaderMap| async move {
            authorized(&headers);
            Json(json!({"files": [{
                "name": AUTH_FILE, "auth_index": "codex-1", "provider": "openai", "label": "Nick",
                "disabled": mock.disabled.load(Ordering::SeqCst), "access_token": TOKEN,
                // Fields the v8 credentials list adds; the collector must ignore them.
                "observed_at": "2026-12-17T00:00:00Z", "requires_sign_in": false,
                "renewal_state": "idle", "recovery_stage": null, "refresh_error": null,
                "access_token_expires_at": "2026-12-18T00:00:00Z"
            }]}))
        }))
        .route("/v8/management/credentials/models", get(|headers: HeaderMap| async move {
            authorized(&headers);
            Json(json!({"models": [{"id": "gpt-live", "owned_by": "OpenAI"}]}))
        }))
        .route("/v8/management/routing/model-definitions/codex", get(|headers: HeaderMap| async move {
            authorized(&headers);
            Json(json!({"channel": "codex", "models": [{
                "id": "gpt-live", "context_length": 272_000, "thinking": {"levels": ["low", "high"]},
                "config": {"override_header": {"authorization": TOKEN}}
            }]}))
        }))
        .route("/v8/management/requests/api-call", post(|headers: HeaderMap| async move {
            authorized(&headers);
            Json(json!({"status_code": 200, "body": {"rate_limit": {"primary_window": {
                "limit_window_seconds": 18_000, "used_percent": 20
            }}, "refresh_token": TOKEN}}))
        }))
        .route("/v8/management/credentials/status", patch(|State(mock): State<std::sync::Arc<Mock>>, headers: HeaderMap, Json(body): Json<Value>| async move {
            authorized(&headers);
            let disabled = body["disabled"].as_bool().unwrap();
            assert_eq!(body, json!({"name": AUTH_FILE, "disabled": disabled}));
            if mock.fail.load(Ordering::SeqCst) {
                return (StatusCode::BAD_GATEWAY, TOKEN);
            }
            mock.disabled.store(disabled, Ordering::SeqCst);
            (StatusCode::OK, TOKEN)
        }))
        .with_state(std::sync::Arc::clone(&mock));

    let server = crate::nats_auth::tests::Live::boot().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let nats = server.hub.clone();
    let app = crate::app::testing_mcp_with(move |state| state.nats = nats.clone());
    app.scope(async || {
        let s = state(&app).await;
        // Taken over already, so each collection below is one this test asked for.
        crate::db::sql("INSERT INTO ai_router_snapshots (id, taken_over_at) VALUES (1, '')")
            .unwrap()
            .statement()
            .await
            .unwrap();
        assert_eq!(switch(&s, "ai-router", "enable").await.0, StatusCode::OK);
        let (status, body) = call(
            &s,
            Method::POST,
            AI_ROUTER_PATH,
            Some(json!({
                "cliproxy_url": url, "cliproxy_management_key": KEY, "cliproxy_client_key": CLIENT
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut seen = 1;
        let mut next = async || {
            let (version, snapshot) = snapshot_when(|version, _| version > seen).await;
            seen = version;
            snapshot
        };
        let mut seed = next().await;
        seed["models"][0]["id"] = json!("gpt-seeded");
        seed["accounts"][0]["access_token"] = json!(TOKEN);
        seed["providers"][0]["accounts"][0]["access_token"] = json!(TOKEN);
        replace_snapshot(&seed).await;
        assert_eq!(next().await, seed);

        for (path, name, arguments, expected) in [
            (
                AI_ROUTER_PATH,
                "ai-router-status",
                json!({}),
                json!({
                    "enabled": true, "hostname": format!("collector.ai-router.{}", s.domain_suffix),
                    "collected_at": seed["collected_at"]
                }),
            ),
            (
                "/api/v1/ai-router/providers",
                "ai-router-provider-list",
                json!({}),
                Value::Null,
            ),
            (
                "/api/v1/ai-router/providers/OpenAI",
                "ai-router-provider-show",
                json!({"provider": "OpenAI"}),
                Value::Null,
            ),
            (
                "/api/v1/ai-router/models",
                "ai-router-model-list",
                json!({}),
                seed["models"].clone(),
            ),
        ] {
            let (status, http) = call(&s, Method::GET, path, None).await;
            assert_eq!(status, StatusCode::OK, "{http}");
            redacted(&http);
            let (mcp, is_error) = tool(&s, name, arguments).await;
            assert!(!is_error, "{mcp}");
            assert_eq!(http, mcp);
            if !expected.is_null() {
                assert_eq!(http["data"], expected);
            } else {
                let pool = if http["data"].is_array() {
                    &http["data"][0]
                } else {
                    &http["data"]
                };
                assert_eq!(pool["provider"], "codex");
                assert_eq!(pool["accounts"][0]["id"], "codex-1");
                assert_eq!(pool["windows"][0]["used_percent"], 20.);
            }
        }
        let (status, usage) = call(&s, Method::GET, COLLECTOR_PATH, None).await;
        assert_eq!(status, StatusCode::OK, "{usage}");
        assert!(usage["updatedAt"].is_number());
        assert_eq!(usage["providers"][0]["windows"][0]["usedPercent"], 20.);
        redacted(&usage);

        for (verb, via_mcp) in [
            ("disable", false),
            ("enable", true),
            ("disable", true),
            ("enable", false),
        ] {
            let disabled = verb == "disable";
            let body = if via_mcp {
                let (body, is_error) = tool(
                    &s,
                    &format!("ai-router-account-{verb}"),
                    json!({"account": "codex-1"}),
                )
                .await;
                assert!(!is_error, "{body}");
                body
            } else {
                let uri = format!("{AI_ROUTER_PATH}/accounts/codex-1/{verb}");
                let (status, body) = call(&s, Method::POST, &uri, None).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                body
            };
            assert_eq!(body["data"]["id"], "codex-1");
            assert_eq!(body["data"]["disabled"], disabled);
            redacted(&body);
            let published = next().await;
            assert!(!published.to_string().contains(TOKEN));
            assert_eq!(published["accounts"][0]["disabled"], disabled);
            assert_eq!(
                published["providers"][0]["accounts"][0]["disabled"],
                disabled
            );
            assert_eq!(published["models"][0]["id"], "gpt-live");
            let (_, usage) = call(&s, Method::GET, COLLECTOR_PATH, None).await;
            assert_eq!(usage["providers"][0]["accounts"][0]["disabled"], disabled);
        }

        for (method, path) in [
            (Method::GET, "/api/v1/ai-router/providers/missing"),
            (Method::POST, "/api/v1/ai-router/accounts/missing/disable"),
        ] {
            let (status, body) = call(&s, method, path, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(code(&body), "resource.not_found");
        }
        mock.fail.store(true, Ordering::SeqCst);
        let (failure, is_error) = tool(
            &s,
            "ai-router-account-disable",
            json!({"account": "codex-1"}),
        )
        .await;
        assert!(is_error);
        assert_eq!(failure["status"], 502);
        assert_eq!(code(&failure), "ai_router.upstream_failed");
        redacted(&failure);
        assert!(!mock.disabled.load(Ordering::SeqCst));
        for verb in ["enable", "disable"] {
            let attempts = crate::db::activities::list(
                &crate::db::activities::Filter {
                    command: Some(&format!("ai-router:account:{verb}")),
                    ..Default::default()
                },
                10,
            )
            .await
            .unwrap();
            assert!(attempts.len() >= 2);
            for attempt in attempts {
                redacted(&attempt.properties);
                assert!(attempt.properties["input"].is_null());
                assert!(attempt.message.is_none());
            }
        }
    })
    .await;
    upstream.abort();
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_ai_router_setup_and_destroy_keep_the_snapshot_in_sqlite_after_one_takeover() {
    use crate::db::{self, Encrypted};

    let server = crate::nats_auth::tests::Live::boot().await;
    let js = async_nats::jetstream::new(server.hub.clone());
    let nats = server.hub.clone();
    let app = crate::app::testing_mcp_with(move |state| state.nats = nats.clone());
    let bucket = js
        .create_key_value(async_nats::jetstream::kv::Config {
            bucket: AI_ROUTER_BUCKET.into(),
            ..Default::default()
        })
        .await
        .unwrap();
    // What a Hub stored before its catalog had revisions.
    let held = json!({
        "collected_at":"2026-12-22T00:00:00Z", "accounts":[], "providers":[],
        "models":[{"provider":"codex","id":"gpt-6.3-astra"}], "offered":{"codex":["gpt-6.3-astra"]}
    })
    .to_string();
    bucket.put("snapshot", held.clone().into()).await.unwrap();
    app.scope(async || {
        let s = state(&app).await;
        assert_eq!(switch(&s, "ai-router", "enable").await.0, StatusCode::OK);
        // Without a setup.
        ai_router_taken_over().await;
        let (status, body) = call(
            &s,
            Method::POST,
            AI_ROUTER_PATH,
            Some(json!({
                "cliproxy_url": "https://cliproxy.example.test/",
                "cliproxy_management_key": "initial-management-secret",
                "cliproxy_client_key": "initial-client-secret"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["data"],
            json!({
                "enabled": true,
                "hostname": format!("collector.ai-router.{}", s.domain_suffix),
                "collected_at": null
            })
        );
        let taken = stored_snapshot().await;
        let (_, revision, snapshot) = taken.clone().unwrap();
        assert_eq!(revision, 1);
        let snapshot = snapshot.unwrap();
        assert_eq!(snapshot["catalog"]["revision"], 1);
        assert_eq!(
            snapshot["released"],
            json!({"codex": {"astra": "gpt-6.3-astra"}})
        );

        let (repeated, is_error) = tool(
            &s,
            "ai-router-setup",
            json!({
                "cliproxy_url": "https://cliproxy.example.test/",
                "cliproxy_management_key": "replaced-management-secret"
            }),
        )
        .await;
        assert!(!is_error, "{repeated}");
        assert_eq!(repeated, body);
        assert_eq!(stored_snapshot().await, taken);

        let row = db::sql(
            "SELECT router_url, management_key, client_key FROM ai_router_setups WHERE id = 1",
        )
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            row.try_get::<String>(0).unwrap(),
            "https://cliproxy.example.test"
        );
        for (index, secret) in [
            (1, "replaced-management-secret"),
            (2, "initial-client-secret"),
        ] {
            assert_ne!(row.try_get::<String>(index).unwrap(), secret);
            assert_eq!(
                row.try_get::<Encrypted<String>>(index)
                    .unwrap()
                    .into_inner(),
                secret
            );
        }
        let attempts = db::activities::list(
            &db::activities::Filter {
                command: Some("ai-router:setup"),
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();
        assert_eq!(attempts.len(), 2);
        assert!(attempts.iter().all(|row| row.properties["input"].is_null()));

        assert_eq!(switch(&s, "ai-router", "disable").await.0, StatusCode::OK);
        assert_eq!(stored_snapshot().await, taken);
        assert_eq!(switch(&s, "ai-router", "enable").await.0, StatusCode::OK);
        let (destroyed, is_error) = tool(&s, "ai-router-destroy", json!({})).await;
        assert!(!is_error, "{destroyed}");
        assert_eq!(destroyed["data"]["enabled"], false);
        let (_, revision, snapshot) = stored_snapshot().await.expect("the marker stays");
        assert_eq!((revision, snapshot), (1, None));
        assert_eq!(
            bucket.get("snapshot").await.unwrap().unwrap(),
            held.as_bytes(),
            "the bucket stays for an earlier release"
        );
        let remaining: Option<i64> = db::sql("SELECT id FROM ai_router_setups")
            .unwrap()
            .scalar()
            .await
            .unwrap();
        assert_eq!(remaining, None);

        let (status, repeated) = call(&s, Method::DELETE, AI_ROUTER_PATH, None).await;
        assert_eq!(status, StatusCode::OK, "{repeated}");
        assert_eq!(repeated, destroyed);

        // Another setup needs no bucket and does not bring back what NATS still holds.
        js.delete_key_value(AI_ROUTER_BUCKET).await.unwrap();
        let (status, again) = call(
            &s,
            Method::POST,
            AI_ROUTER_PATH,
            Some(json!({
                "cliproxy_url": "https://cliproxy.example.test/",
                "cliproxy_management_key": "initial-management-secret"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{again}");
        let (status, models) = call(&s, Method::GET, "/api/v1/ai-router/models", None).await;
        assert_eq!(status, StatusCode::OK, "{models}");
        assert_eq!(models["released"], json!({}));
        assert!(js.get_key_value(AI_ROUTER_BUCKET).await.is_err());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_ai_router_collector_publishes_refreshes_and_cancels() {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        time::Duration,
    };

    use axum::{
        Json, Router,
        body::{Body, Bytes},
        extract::{Query, State},
        http::HeaderMap,
        response::{IntoResponse, Response},
        routing::{get, post},
    };
    use futures::stream;
    use tokio::{
        sync::{mpsc, oneshot},
        time::timeout,
    };

    const LIMIT: Duration = Duration::from_secs(5);
    const KEY: &str = "fixture-management-secret";
    const CLIENT: &str = "fixture-client-secret";
    const TOKEN: &str = "fixture-oauth-secret";

    #[derive(Clone)]
    struct Mock {
        block: Arc<AtomicBool>,
        used: Arc<AtomicU64>,
        blocked: mpsc::UnboundedSender<oneshot::Receiver<()>>,
    }

    fn authorized(headers: &HeaderMap) {
        assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
    }

    async fn auth_files(State(mock): State<Mock>, headers: HeaderMap) -> Response {
        authorized(&headers);
        if mock.block.load(Ordering::SeqCst) {
            let (closed, observe) = oneshot::channel();
            mock.blocked.send(observe).unwrap();
            return Body::from_stream(stream::once(async move {
                let _closed = closed;
                std::future::pending::<Result<Bytes, std::convert::Infallible>>().await
            }))
            .into_response();
        }
        Json(json!({"files": [{
            "name": "nick codex.json", "auth_index": "codex-1", "provider": "OpenAI",
            "email": "nick@example.test", "access_token": TOKEN, "status_message": TOKEN,
            "id_token": {"chatgpt_account_id": "codex-upstream", "private": TOKEN}
        }]}))
        .into_response()
    }

    async fn models(
        headers: HeaderMap,
        Query(query): Query<std::collections::BTreeMap<String, String>>,
    ) -> Json<Value> {
        authorized(&headers);
        assert_eq!(query["name"], "nick codex.json");
        Json(json!({"models": [{"id": "gpt-5.2", "owned_by": "OpenAI", "key": TOKEN}]}))
    }

    async fn definitions(headers: HeaderMap) -> Json<Value> {
        authorized(&headers);
        Json(json!({"channel": "codex", "models": [{
            "id": "gpt-5.2", "context_length": 272_000, "thinking": {"levels": ["low", "high"]},
            "config": {"override_header": {"authorization": TOKEN}}
        }]}))
    }

    async fn quota(
        State(mock): State<Mock>,
        headers: HeaderMap,
        Json(call): Json<Value>,
    ) -> Json<Value> {
        authorized(&headers);
        assert_eq!(call["auth_index"], "codex-1");
        assert_eq!(call["header"]["Authorization"], "Bearer $TOKEN$");
        assert_eq!(call["header"]["ChatGPT-Account-Id"], "codex-upstream");
        assert_eq!(call["url"], "https://chatgpt.com/backend-api/wham/usage");
        Json(
            json!({"status_code": 200, "body": json!({"rate_limit": {"primary_window": {
            "limit_window_seconds": 18_000, "used_percent": mock.used.load(Ordering::SeqCst)
        }}, "token": TOKEN}).to_string()}),
        )
    }

    let server = crate::nats_auth::tests::Live::boot().await;
    let (blocked, mut requests) = mpsc::unbounded_channel();
    let mock = Mock {
        block: Arc::default(),
        used: Arc::new(AtomicU64::new(25)),
        blocked,
    };
    let router = Router::new()
        .route("/proxy/v8/management/credentials", get(auth_files))
        .route("/proxy/v8/management/credentials/models", get(models))
        .route(
            "/proxy/v8/management/routing/model-definitions/codex",
            get(definitions),
        )
        .route("/proxy/v8/management/requests/api-call", post(quota))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let input = json!({
        "cliproxy_url": format!("http://{}/proxy", listener.local_addr().unwrap()),
        "cliproxy_management_key": KEY,
        "cliproxy_client_key": CLIENT,
    });
    let upstream = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let nats = server.hub.clone();
    let app = crate::app::testing_mcp_with(move |state| state.nats = nats.clone());
    app.scope(async || {
        let s = state(&app).await;
        // Taken over already, so each collection below is one this test asked for.
        crate::db::sql("INSERT INTO ai_router_snapshots (id, taken_over_at) VALUES (1, '')")
            .unwrap()
            .statement()
            .await
            .unwrap();
        let setup = async || {
            let (status, body) = call(&s, Method::POST, AI_ROUTER_PATH, Some(input.clone())).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        };
        assert_eq!(switch(&s, "ai-router", "enable").await.0, StatusCode::OK);
        setup().await;
        let snapshot = async |used: f64| {
            let (_, stored) = snapshot_when(|_, snapshot| {
                snapshot["accounts"][0]["windows"][0]["used_percent"] == used
            })
            .await;
            let raw = stored.to_string();
            for secret in [KEY, CLIENT, TOKEN, "codex-upstream"] {
                assert!(!raw.contains(secret));
            }
            stored
        };
        let first = snapshot(25.).await;
        assert_eq!(first["accounts"][0]["id"], "codex-1");
        assert_eq!(first["accounts"][0]["windows"][0]["used_percent"], 25.);
        assert_eq!(first["providers"][0]["provider"], "codex");
        assert_eq!(
            first["models"],
            json!([{"id": "gpt-5.2", "provider": "codex"}])
        );
        assert_eq!(first["offered"], json!({"codex": ["gpt-5.2"]}));
        assert!(first["collected_at"].is_string());

        mock.used.store(60, Ordering::SeqCst);
        setup().await; // Same config, so this must wake the existing worker between ticks.
        let second = snapshot(60.).await;
        assert_eq!(second["accounts"][0]["windows"][0]["used_percent"], 60.);

        mock.block.store(true, Ordering::SeqCst);
        setup().await;
        let superseded = timeout(LIMIT, requests.recv()).await.unwrap().unwrap();
        setup().await;
        assert!(
            timeout(LIMIT, superseded).await.unwrap().is_err(),
            "setup preempts the preceding refresh"
        );
        let disabled = timeout(LIMIT, requests.recv()).await.unwrap().unwrap();
        assert_eq!(
            timeout(LIMIT, switch(&s, "ai-router", "disable"))
                .await
                .unwrap()
                .0,
            StatusCode::OK
        );
        assert!(
            timeout(LIMIT, disabled).await.unwrap().is_err(),
            "disable cancels the HTTP response"
        );
        let (_, revision, retained) = stored_snapshot().await.unwrap();
        assert_eq!(retained.unwrap(), second);

        // Enabling with persisted setup starts a fresh worker without another setup call.
        assert_eq!(switch(&s, "ai-router", "enable").await.0, StatusCode::OK);
        let destroyed = timeout(LIMIT, requests.recv()).await.unwrap().unwrap();
        let (status, body) = timeout(LIMIT, call(&s, Method::DELETE, AI_ROUTER_PATH, None))
            .await
            .unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            timeout(LIMIT, destroyed).await.unwrap().is_err(),
            "destroy cancels the HTTP response"
        );
        let (_, kept, left) = stored_snapshot().await.expect("the marker stays");
        assert_eq!((kept, left), (revision, None));
    })
    .await;
    upstream.abort();
}

#[laravel::test(app = crate::app::testing)]
async fn the_list_shows_every_extension_and_a_new_install_starts_with_all_off(app: Application) {
    let s = state(&app).await;
    let (status, body) = call(&s, Method::GET, E, None).await;
    assert_eq!(status, StatusCode::OK);
    let probes: Vec<_> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["name"].as_str().unwrap().starts_with("probe"))
        .cloned()
        .collect();
    assert!(
        body["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["enabled"] == false),
        "{body}"
    );
    assert_eq!(
        Value::Array(probes),
        json!([
            {"name": "probe", "description": "A test extension that exercises the switch and Hub hooks.",
             "dependencies": [], "enabled": false},
            {"name": "probe-dependent", "description": "A test extension that needs the probe extension.",
             "dependencies": ["probe"], "enabled": false},
        ])
    );
}

#[laravel::test(app = crate::app::testing)]
async fn enable_and_disable_turn_one_extension_on_and_off(app: Application) {
    let s = state(&app).await;
    let (status, body) = switch(&s, "probe", "enable").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], json!({"name": "probe", "enabled": true}));
    // Enabling an enabled extension succeeds and leaves it on.
    assert_eq!(switch(&s, "probe", "enable").await.0, StatusCode::OK);
    let (_, list) = call(&s, Method::GET, E, None).await;
    assert_eq!(switch_of(&list, "probe"), true);
    assert_eq!(switch_of(&list, "probe-dependent"), false);

    let (status, body) = switch(&s, "probe", "disable").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], json!({"name": "probe", "enabled": false}));
    assert_eq!(switch(&s, "probe", "disable").await.0, StatusCode::OK);
    let (_, list) = call(&s, Method::GET, E, None).await;
    assert_eq!(switch_of(&list, "probe"), false);
}

#[laravel::test(app = crate::app::testing)]
async fn an_unknown_extension_is_a_validation_failure(app: Application) {
    let s = state(&app).await;
    let (status, body) = switch(&s, "nope", "enable").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(code(&body), "validation.failed");
    assert_eq!(
        switch(&s, "nope", "disable").await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[laravel::test(app = crate::app::testing)]
async fn enabling_refuses_while_a_dependency_is_off(app: Application) {
    let s = state(&app).await;
    let (status, body) = switch(&s, "probe-dependent", "enable").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "extension.dependency_disabled");
    assert_eq!(
        body["error"]["details"],
        json!({"extension": "probe-dependent", "dependency": "probe"})
    );
    let (_, list) = call(&s, Method::GET, E, None).await;
    assert_eq!(
        switch_of(&list, "probe-dependent"),
        false,
        "the switch stays off"
    );

    switch(&s, "probe", "enable").await;
    assert_eq!(
        switch(&s, "probe-dependent", "enable").await.0,
        StatusCode::OK
    );
}

#[laravel::test(app = crate::app::testing)]
async fn disabling_refuses_while_an_enabled_extension_depends_on_it(app: Application) {
    let s = state(&app).await;
    switch(&s, "probe", "enable").await;
    switch(&s, "probe-dependent", "enable").await;
    let (status, body) = switch(&s, "probe", "disable").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "extension.required");
    assert_eq!(
        body["error"]["details"],
        json!({"extension": "probe", "required_by": "probe-dependent"})
    );
    let (_, list) = call(&s, Method::GET, E, None).await;
    assert_eq!(switch_of(&list, "probe"), true, "the switch stays on");

    switch(&s, "probe-dependent", "disable").await;
    assert_eq!(switch(&s, "probe", "disable").await.0, StatusCode::OK);
}

#[laravel::test(app = crate::app::testing)]
async fn a_disabled_extensions_routes_refuse_and_stay_registered(app: Application) {
    let s = state(&app).await;
    let (status, body) = call(&s, Method::GET, "/api/v1/probe", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "extension.disabled");

    switch(&s, "probe", "enable").await;
    let (status, body) = call(&s, Method::GET, "/api/v1/probe", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], json!({"pong": true}));

    switch(&s, "probe", "disable").await;
    assert_eq!(
        call(&s, Method::GET, "/api/v1/probe", None).await.0,
        StatusCode::CONFLICT
    );
}

#[laravel::test(app = crate::app::testing)]
async fn an_extensions_routes_require_a_known_peer(app: Application) {
    let res = app.get("/api/v1/probe").with_ip([10, 44, 0, 99]).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn a_disabled_extensions_tools_leave_the_list_and_refuse(app: Application) {
    let s = state(&app).await;
    let names = tool_names(&s).await;
    assert!(names.contains(&"extension-list".to_owned()), "{names:?}");
    assert!(!names.contains(&"probe-ping".to_owned()), "{names:?}");
    let (body, is_error) = tool(&s, "probe-ping", json!({})).await;
    assert!(is_error);
    assert_eq!(body["status"], 409);
    assert_eq!(code(&body), "extension.disabled");
    let rows = crate::db::activities::list(
        &crate::db::activities::Filter {
            command: Some("probe:ping"),
            ..Default::default()
        },
        10,
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].properties["path"], "/api/v1/probe");
    assert_eq!(rows[0].error_code.as_deref(), Some("extension.disabled"));

    let (_, is_error) = tool(&s, "extension-enable", json!({"extension": "probe"})).await;
    assert!(!is_error);
    assert!(tool_names(&s).await.contains(&"probe-ping".to_owned()));
    let (body, is_error) = tool(&s, "probe-ping", json!({})).await;
    assert!(!is_error);
    assert_eq!(body["data"], json!({"pong": true}));
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn the_extension_tools_return_the_apis_answers(app: Application) {
    let s = state(&app).await;
    let (_, api) = call(&s, Method::GET, E, None).await;
    let (body, is_error) = tool(&s, "extension-list", json!({})).await;
    assert!(!is_error);
    assert_eq!(body["data"], api["data"]);
    assert_eq!(switch_of(&body, "probe"), false);
    let (body, is_error) = tool(
        &s,
        "extension-enable",
        json!({"extension": "probe-dependent"}),
    )
    .await;
    assert!(is_error);
    assert_eq!(body["status"], 409);
    assert_eq!(code(&body), "extension.dependency_disabled");
    let (body, is_error) = tool(&s, "extension-disable", json!({})).await;
    assert!(is_error);
    assert_eq!(code(&body), "validation.failed");
}

#[laravel::test(app = crate::app::testing)]
async fn mcp_answers_initialize_unknown_tools_and_methods(app: Application) {
    let s = state(&app).await;
    let reply = mcp(&s, "initialize", json!({"protocolVersion": "2025-06-18"})).await;
    assert_eq!(reply["result"]["protocolVersion"], "2025-06-18");
    let reply = mcp(&s, "tools/call", json!({"name": "nope"})).await;
    assert_eq!(reply["error"]["code"], -32602);
    let reply = mcp(&s, "nope", json!({})).await;
    assert_eq!(reply["error"]["code"], -32601);
    let res = app
        .post("/mcp")
        .with_ip([10, 44, 0, 99])
        .json(json!({}))
        .await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[laravel::test(app = crate::app::testing)]
async fn disabling_keeps_the_switch_table_free_of_the_extension(app: Application) {
    let s = state(&app).await;
    switch(&s, "probe", "enable").await;
    assert_eq!(crate::db::extensions::enabled().await.unwrap(), ["probe"]);
    switch(&s, "probe", "disable").await;
    assert!(crate::db::extensions::enabled().await.unwrap().is_empty());
}

const PROJECT: &str = "/api/v1/projects/probe-project";

async fn create_project(s: &TestState) -> i64 {
    let (status, body) = call(
        s,
        Method::POST,
        "/api/v1/projects",
        Some(json!({
            "slug": "probe-project",
            "type": "laravel-app",
            "repository_url": "https://github.com/acme/probe-project.git",
            "root": "public",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["id"].as_i64().unwrap()
}

async fn patch_project(s: &TestState, fields: Value) -> (StatusCode, Value) {
    call(s, Method::PATCH, PROJECT, Some(fields)).await
}

async fn probe_events(s: &TestState) -> Vec<(String, Value)> {
    let mut events = Vec::new();
    crate::realtime::drain(s, |subject, bytes| {
        if subject.ends_with(".probe.setting_changed") {
            events.push((subject, serde_json::from_slice(&bytes).unwrap()));
        }
        std::future::ready(true)
    })
    .await;
    events
}

#[laravel::test(app = crate::app::testing)]
async fn probe_project_settings_migrate_while_disabled_and_follow_the_switch(app: Application) {
    let s = state(&app).await;
    let id = create_project(&s).await;
    let table: i64 =
        crate::db::sql("SELECT COUNT(*) FROM probe_project_settings WHERE project_id = ?1")
            .unwrap()
            .bind(id)
            .scalar()
            .await
            .unwrap()
            .unwrap();
    assert_eq!(table, 0, "the table exists before the switch is enabled");

    let (status, body) = patch_project(&s, json!({"probe_setting": "saved"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "extension.disabled");
    assert!(body["data"].get("probe_setting").is_none());

    assert_eq!(switch(&s, "probe", "enable").await.0, StatusCode::OK);
    let (_, default) = call(&s, Method::GET, PROJECT, None).await;
    assert_eq!(default["data"].get("probe_setting"), Some(&Value::Null));

    let (status, body) =
        patch_project(&s, json!({"name": "Changed", "probe_setting": "saved"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "Changed");
    assert_eq!(body["data"]["probe_setting"], "saved");

    assert_eq!(switch(&s, "probe", "disable").await.0, StatusCode::OK);
    let (_, hidden) = call(&s, Method::GET, PROJECT, None).await;
    assert!(hidden["data"].get("probe_setting").is_none());
    assert_eq!(switch(&s, "probe", "enable").await.0, StatusCode::OK);
    let (_, restored) = call(&s, Method::GET, PROJECT, None).await;
    assert_eq!(restored["data"]["probe_setting"], "saved");
}

#[laravel::test(app = crate::app::testing)]
async fn probe_live_events_wait_for_commit_and_discard_refused_updates(app: Application) {
    let s = state(&app).await;
    let id = create_project(&s).await;
    assert_eq!(switch(&s, "probe", "enable").await.0, StatusCode::OK);

    let owner = crate::extensions::registry()
        .project_setting_owner("probe_setting")
        .unwrap();
    crate::api::transaction(async || {
        owner
            .update_project_settings(
                id,
                Map::from_iter([("probe_setting".into(), json!("saved"))]),
            )
            .await?;
        assert!(
            probe_events(&s).await.is_empty(),
            "the outbox is empty inside the transaction"
        );
        Ok(())
    })
    .await
    .unwrap();

    let mut committed = probe_events(&s).await;
    assert_eq!(committed.len(), 1);
    let (subject, event) = committed.pop().unwrap();
    assert_eq!(subject, "orbit.events.probe.setting_changed");
    assert_eq!(event["type"], "probe.setting_changed");
    assert_eq!(event["id"], id);
    assert_eq!(event["data"], json!({"value": "saved"}));
    assert!(event["at"].is_string());

    let (status, body) = patch_project(
        &s,
        json!({"name": "Should roll back", "probe_setting": "reject"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "probe.setting_refused");
    assert_eq!(body["error"]["details"], json!({"project_id": id}));
    assert!(
        probe_events(&s).await.is_empty(),
        "a rollback emits no extension event"
    );
    let (_, project) = call(&s, Method::GET, PROJECT, None).await;
    assert_ne!(project["data"]["name"], "Should roll back");
    assert_eq!(project["data"]["probe_setting"], "saved");

    assert_eq!(
        patch_project(&s, json!({"probe_setting": "profile"}))
            .await
            .0,
        StatusCode::OK
    );
    let events = probe_events(&s).await;
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].0,
        format!("orbit.profiles.{id}.probe.setting_changed")
    );
}

#[laravel::test(app = crate::app::testing)]
async fn probe_destroy_hook_runs_while_disabled_and_rolls_back_its_own_writes(app: Application) {
    let s = state(&app).await;
    let id = create_project(&s).await;
    assert_eq!(switch(&s, "probe", "enable").await.0, StatusCode::OK);
    assert_eq!(
        patch_project(&s, json!({"probe_setting": "held"})).await.0,
        StatusCode::OK
    );
    assert_eq!(switch(&s, "probe", "disable").await.0, StatusCode::OK);

    let (status, body) = call(&s, Method::DELETE, PROJECT, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "probe.project_held");
    assert_eq!(body["error"]["details"], json!({"project_id": id}));

    assert_eq!(switch(&s, "probe", "enable").await.0, StatusCode::OK);
    let (status, project) = call(&s, Method::GET, PROJECT, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(project["data"]["probe_setting"], "held");
    assert_eq!(
        patch_project(&s, json!({"probe_setting": "released"}))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(switch(&s, "probe", "disable").await.0, StatusCode::OK);
    assert_eq!(
        call(&s, Method::DELETE, PROJECT, None).await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(&s, Method::GET, PROJECT, None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn probe_http_and_mcp_get_the_same_authenticated_caller(app: Application) {
    let s = state(&app).await;
    assert_eq!(switch(&s, "probe", "enable").await.0, StatusCode::OK);
    let now = chrono::Utc::now();
    crate::db::insert_node("operator", "ssh.example.com", &[], now)
        .await
        .unwrap();
    crate::db::access::set_address("operator", Some("10.44.0.40"))
        .await
        .unwrap();
    crate::db::access::add_grant("operator", crate::api::tests::SERVING_NODE, now)
        .await
        .unwrap();

    let rpc = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "probe-caller"},
    });
    let response = app
        .get("/api/v1/probe/caller")
        .with_ip([10, 44, 0, 40])
        .await;
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
    let http: Value = serde_json::from_str(&response.text()).unwrap();
    assert_eq!(http["data"], json!({"node": "operator", "online": false}));

    let reply = app
        .post("/mcp")
        .with_ip([10, 44, 0, 40])
        .json(rpc.clone())
        .await;
    assert_eq!(reply.status(), StatusCode::OK, "{}", reply.text());
    let reply: Value = serde_json::from_str(&reply.text()).unwrap();
    assert_eq!(reply["result"]["isError"], false);
    let mcp: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(mcp, http);

    let http = app
        .get("/api/v1/probe/caller")
        .with_ip([10, 44, 0, 41])
        .await;
    let mcp = app.post("/mcp").with_ip([10, 44, 0, 41]).json(rpc).await;
    assert_eq!(http.status(), StatusCode::FORBIDDEN);
    assert_eq!(mcp.status(), StatusCode::FORBIDDEN);
    let error: Value = serde_json::from_str(&http.text()).unwrap();
    assert_eq!(code(&error), "peer.identity_unknown");
    assert_eq!(mcp.text(), http.text());
}

#[laravel::test(app = crate::app::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_probe_committed_settings_are_published_to_real_nats(app: Application) {
    use futures::StreamExt as _;

    let server = crate::nats_auth::tests::Live::start(&[]).await;
    let s = state(&app).await;
    let id = create_project(&s).await;
    assert_eq!(switch(&s, "probe", "enable").await.0, StatusCode::OK);

    let topic = "alt.events.probe.setting_changed";
    let client = server.realtime().await;
    let mut subscription = client.subscribe(topic).await.unwrap();
    client.flush().await.unwrap();

    let mut publisher = (*s).clone();
    publisher.nats = server.hub.clone();
    publisher.subject_prefix = "alt".into();
    let publisher = tokio::spawn(crate::realtime::run(publisher));

    assert_eq!(
        patch_project(&s, json!({"probe_setting": "published"}))
            .await
            .0,
        StatusCode::OK
    );
    let received = tokio::time::timeout(std::time::Duration::from_secs(5), subscription.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received.subject.as_str(), topic);
    let event: Value = serde_json::from_slice(&received.payload).unwrap();
    assert_eq!(event["id"], id);
    assert_eq!(event["data"]["value"], "published");
    publisher.abort();
    assert!(publisher.await.unwrap_err().is_cancelled());
}

#[laravel::test(app = crate::app::testing)]
async fn the_retired_tasks_switch_is_unknown(app: Application) {
    let s = state(&app).await;
    enable_tasks(&s).await;
    let (_, list) = call(&s, Method::GET, E, None).await;
    assert!(
        list["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|extension| extension["name"] != "factory"),
        "{list}"
    );
    for action in ["enable", "disable"] {
        let (status, body) = switch(&s, "factory", action).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(code(&body), "validation.failed");
    }
}

async fn enable_tasks(s: &TestState) {
    for slug in ["ai-router", "tasks"] {
        let (status, body) = switch(s, slug, "enable").await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn maintenance_project_settings_validate_persist_and_follow_the_switch(app: Application) {
    let s = state(&app).await;
    let id = create_project(&s).await;
    let (status, body) = patch_project(&s, json!({"auto_merge": "on"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "extension.disabled");
    enable_tasks(&s).await;

    let (_, defaults) = call(&s, Method::GET, PROJECT, None).await;
    assert_eq!(defaults["data"]["auto_merge"], "off");
    assert_eq!(defaults["data"]["maintenance"], "off");

    for (fields, field) in [
        (
            json!({"auto_merge": true, "maintenance": "on"}),
            "auto_merge",
        ),
        (
            json!({"auto_merge": "on", "maintenance": "ON"}),
            "maintenance",
        ),
        (json!({"maintenance": null}), "maintenance"),
        (json!({"review_and_merge": "on"}), "body"),
    ] {
        let (status, body) = patch_project(&s, fields).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(code(&body), "validation.failed");
        assert!(body["error"]["details"][field].is_array(), "{body}");
    }
    let (_, after_refusal) = call(&s, Method::GET, PROJECT, None).await;
    assert_eq!(after_refusal["data"], defaults["data"]);

    let (status, body) = patch_project(&s, json!({"auto_merge": "on", "maintenance": "on"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["auto_merge"], "on");
    assert_eq!(body["data"]["maintenance"], "on");
    let (body, is_error) = tool(
        &s,
        "project-update",
        json!({"project": "probe-project", "maintenance": "off"}),
    )
    .await;
    assert!(!is_error, "{body}");
    assert_eq!(body["data"]["auto_merge"], "on");
    assert_eq!(body["data"]["maintenance"], "off");

    assert_eq!(switch(&s, "tasks", "disable").await.0, StatusCode::OK);
    let (_, hidden) = call(&s, Method::GET, PROJECT, None).await;
    assert!(hidden["data"].get("auto_merge").is_none());
    assert!(hidden["data"].get("maintenance").is_none());
    assert_eq!(switch(&s, "tasks", "enable").await.0, StatusCode::OK);
    let (_, restored) = call(&s, Method::GET, PROJECT, None).await;
    assert_eq!(restored["data"]["auto_merge"], "on");
    assert_eq!(restored["data"]["maintenance"], "off");

    assert_eq!(switch(&s, "tasks", "disable").await.0, StatusCode::OK);
    assert_eq!(
        call(&s, Method::DELETE, PROJECT, None).await.0,
        StatusCode::OK
    );
    let settings =
        crate::db::sql("SELECT project_id FROM task_project_settings WHERE project_id = ?1")
            .unwrap()
            .bind(id)
            .scalar::<i64>()
            .await
            .unwrap();
    assert_eq!(settings, None);
}
